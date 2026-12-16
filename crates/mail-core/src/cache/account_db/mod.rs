//! Per-account storage engine:
//! - `<account_dir>/mail.db`: hot index & headers (`folders`, `messages`, `attachments` metadata, `message_rfc_refs`, FTS5)
//! - `<account_dir>/content.db`: cold message bodies (`message_bodies`), opened lazily on demand
//! - `<account_dir>/attachments/<00..ff>/<local_att_id>.bin`: 256-bucket sharded attachment blobs
//!
//! Zero external `account_id` or `slot` values are stored inside `mail.db` or `content.db`,
//! allowing installed and portable Hylki instances to mount the exact same account folder seamlessly.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::Connection;

use super::id_codec::decode_scoped_id;
use super::types::CachedHeaderInput;
use crate::cache::id_codec::encode_scoped_id;
use crate::cache::merge::ContactAgg;
use crate::cache::StorageCoordinator;
use crate::search_query::SearchQuery;
use crate::{FetchedMessageBody, FolderSummary, MessageSort, MessageSummary, QuickFilterSet};

mod attachments;
mod bodies;
mod contacts;
mod folders;
mod messages;
mod schema;
mod search;
mod tags_rules;
mod threads;

#[cfg(test)]
mod tests;

pub(crate) use attachments::{
    delete_attachment_files, resolve_attachment_disk_path, write_attachment_file,
};
use tags_rules::parse_tags_csv;
use threads::CollapsedLruCache;

pub(crate) fn checkpoint_conn(conn: &Connection) -> Result<(), String> {
    let (busy, log, checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| format!("执行 WAL checkpoint 失败: {e}"))?;
    if busy != 0 || (log >= 0 && log != checkpointed) {
        return Err(format!(
            "WAL checkpoint 未完全落盘 (busy={busy}, log={log}, checkpointed={checkpointed})"
        ));
    }
    Ok(())
}

pub(super) fn escape_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

pub(super) struct ReadTxGuard<'a> {
    conn: &'a Connection,
    committed: bool,
}

impl<'a> ReadTxGuard<'a> {
    pub(super) fn begin(conn: &'a Connection) -> Result<Self, String> {
        conn.execute_batch("BEGIN;")
            .map_err(|e| format!("开启只读快照事务失败: {e}"))?;
        Ok(Self {
            conn,
            committed: false,
        })
    }

    pub(super) fn commit(mut self) -> Result<(), String> {
        self.conn
            .execute_batch("COMMIT;")
            .map_err(|e| format!("提交只读快照事务失败: {e}"))?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for ReadTxGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute_batch("ROLLBACK;");
        }
    }
}

pub(crate) struct SearchFilterInput<'a> {
    pub parsed: &'a SearchQuery,
    pub quick_filters: QuickFilterSet,
    pub today_start_ts: i64,
    pub own_emails: &'a [String],
    pub contact_emails_lower: &'a [String],
}

pub(crate) struct FolderPageRequest<'a> {
    pub query: &'a str,
    pub quick_filters: QuickFilterSet,
    pub sort: MessageSort,
    pub own_emails: &'a [String],
    pub contact_emails_lower: &'a [String],
    pub offset: usize,
    pub limit: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum PgpStatusUpdate<'a> {
    Keep,
    Replace(Option<&'a crate::pgp::PgpInboundStatus>),
}

pub(crate) struct MessageBodyMeta<'a> {
    pub unsubscribe_url: Option<&'a str>,
    pub unsubscribe_one_click: bool,
    pub auth_results: Option<&'a str>,
    pub receipt: Option<&'a crate::receipt::ReceiptRequest>,
    pub sender_check: Option<&'a crate::verify::SenderCheck>,
    pub pgp_status: PgpStatusUpdate<'a>,
}

pub(in crate::cache::account_db) type ContactsCacheEntry = (i64, u64, String, Arc<ContactAgg>);

pub(crate) struct AccountDb {
    pub(crate) account_id: u32,
    pub(crate) slot: u8,
    pub(crate) dir: Option<PathBuf>,
    pub(crate) attachments_dir: Option<PathBuf>,
    pub(crate) mail_conn: Connection,
    pub(in crate::cache::account_db) content_conn: RefCell<Option<Connection>>,
    pub(in crate::cache::account_db) read_only: bool,
    pub(crate) dir_generation: u64,
    pub(in crate::cache::account_db) collapsed_cache: RefCell<CollapsedLruCache>,
    pub(in crate::cache::account_db) contacts_cache: RefCell<Option<ContactsCacheEntry>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FolderRoleKind {
    Sent,
    Drafts,
    Archive,
    Trash,
    Junk,
}

/// Extracted local message row used both for direct single-account pages and cross-account merges.
#[derive(Clone, Debug)]
pub(crate) struct MergedMessageCandidate {
    pub(crate) summary: MessageSummary,
    pub(crate) rfc_message_id: String,
    /// `0` Inbox, `1` normal folder, `2` Archive, `3` Trash/Junk (mirrors SQLite dedup priority).
    pub(crate) folder_priority: u8,
}

impl AccountDb {
    pub(crate) fn mail_db_path_in(dir: &Path) -> PathBuf {
        dir.join("mail.db")
    }

    pub(crate) fn content_db_path_in(dir: &Path) -> PathBuf {
        dir.join("content.db")
    }

    pub(crate) fn open_in_dir(account_id: u32, slot: u8, dir: &Path) -> Result<Self, String> {
        let _lease = StorageCoordinator::global().acquire_write(dir)?;
        let dir_generation = _lease.generation();
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("创建账号邮件目录失败 ({}): {e}", dir.display()))?;
        let mail_path = Self::mail_db_path_in(dir);
        let mail_conn = Connection::open(&mail_path)
            .map_err(|e| format!("打开账号索引库失败 ({}): {e}", mail_path.display()))?;
        let db = Self {
            account_id,
            slot,
            dir: Some(dir.to_path_buf()),
            attachments_dir: Some(dir.join("attachments")),
            mail_conn,
            content_conn: RefCell::new(None),
            read_only: false,
            dir_generation,
            collapsed_cache: RefCell::new(CollapsedLruCache::default()),
            contacts_cache: RefCell::new(None),
        };
        db.configure_and_migrate_mail(true)?;
        Ok(db)
    }

    pub(crate) fn open_existing_in_dir(
        account_id: u32,
        slot: u8,
        dir: &Path,
    ) -> Result<Self, String> {
        let _lease = StorageCoordinator::global().acquire_write(dir)?;
        let dir_generation = _lease.generation();
        let mail_path = Self::mail_db_path_in(dir);
        if !mail_path.exists() {
            return Self::open_in_dir(account_id, slot, dir);
        }
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mail_conn = Connection::open_with_flags(&mail_path, flags)
            .map_err(|e| format!("打开已有账号索引库失败 ({}): {e}", mail_path.display()))?;
        mail_conn
            .execute_batch(
                "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;",
            )
            .map_err(|e| format!("配置已有账号索引库失败: {e}"))?;
        Self::migrate_mail_schema(&mail_conn)?;
        Ok(Self {
            account_id,
            slot,
            dir: Some(dir.to_path_buf()),
            attachments_dir: Some(dir.join("attachments")),
            mail_conn,
            content_conn: RefCell::new(None),
            read_only: false,
            dir_generation,
            collapsed_cache: RefCell::new(CollapsedLruCache::default()),
            contacts_cache: RefCell::new(None),
        })
    }

    pub(crate) fn open_read_only_in_dir(
        account_id: u32,
        slot: u8,
        dir: &Path,
    ) -> Result<Option<Self>, String> {
        let _lease = StorageCoordinator::global().acquire_read(dir)?;
        let dir_generation = _lease.generation();
        let mail_path = Self::mail_db_path_in(dir);
        if !mail_path.exists() {
            return Ok(None);
        }
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mail_conn = Connection::open_with_flags(&mail_path, flags).map_err(|e| {
            format!(
                "以只读方式打开账号索引库失败 ({}): {e}",
                mail_path.display()
            )
        })?;
        mail_conn
            .execute_batch("PRAGMA busy_timeout = 2000; PRAGMA query_only = ON;")
            .map_err(|e| format!("配置只读账号索引库失败: {e}"))?;
        Ok(Some(Self {
            account_id,
            slot,
            dir: Some(dir.to_path_buf()),
            attachments_dir: Some(dir.join("attachments")),
            mail_conn,
            content_conn: RefCell::new(None),
            read_only: true,
            dir_generation,
            collapsed_cache: RefCell::new(CollapsedLruCache::default()),
            contacts_cache: RefCell::new(None),
        }))
    }

    pub(crate) fn open_in_memory(account_id: u32, slot: u8) -> Result<Self, String> {
        let mail_conn = Connection::open_in_memory()
            .map_err(|e| format!("打开账号内存索引库失败 ({account_id}): {e}"))?;
        let db = Self {
            account_id,
            slot,
            dir: None,
            attachments_dir: None,
            mail_conn,
            content_conn: RefCell::new(None),
            read_only: false,
            dir_generation: 0,
            collapsed_cache: RefCell::new(CollapsedLruCache::default()),
            contacts_cache: RefCell::new(None),
        };
        db.configure_and_migrate_mail(false)?;
        Ok(db)
    }

    pub(crate) fn checkpoint(&self) -> Result<(), String> {
        if self.read_only {
            return Ok(());
        }
        checkpoint_conn(&self.mail_conn)?;
        if let Some(ref conn) = *self.content_conn.borrow() {
            checkpoint_conn(conn)?;
        }
        Ok(())
    }

    pub(super) fn encode(&self, local_id: u32) -> Result<u32, String> {
        encode_scoped_id(self.slot, local_id)
    }

    pub(super) fn map_local_summary_row(
        &self,
        row: &rusqlite::Row<'_>,
    ) -> rusqlite::Result<MessageSummary> {
        let local_id: u32 = row.get(0)?;
        let local_folder_id: u32 = row.get(1)?;
        let tags_raw: String = row.get(14)?;
        let tags = parse_tags_csv(&tags_raw);
        let ext_id = encode_scoped_id(self.slot, local_id).map_err(|e| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e)))
        })?;
        let ext_folder_id = encode_scoped_id(self.slot, local_folder_id).map_err(|e| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e)))
        })?;
        Ok(MessageSummary {
            id: ext_id,
            account_id: self.account_id,
            folder_id: ext_folder_id,
            folder_path: row.get(2)?,
            uid: row.get(3)?,
            sender: row.get(4)?,
            subject: row.get(5)?,
            preview: row.get(6)?,
            date_ts: row.get(7)?,
            date_display: row.get(8)?,
            unread: row.get::<_, i32>(9)? != 0,
            flagged: row.get::<_, i32>(10)? != 0,
            has_attachment: row.get::<_, i32>(11)? != 0,
            recipients: row.get(12)?,
            thread_count: 1,
            importance: row.get::<_, i32>(13)?.clamp(-1, 1) as i8,
            tags,
            answered: row.get::<_, i32>(15)? != 0,
            forwarded: row.get::<_, i32>(16)? != 0,
            snoozed_until_ts: row.get(17)?,
        })
    }
}

#[inline]
pub(super) fn c_from(c: Connection) -> Connection {
    c
}

/// 缓存里的回执请求（空串表示该邮件没有请求，旧数据缺失该列时同样为空）。
pub(super) fn decode_receipt_request(raw: &str) -> Option<crate::receipt::ReceiptRequest> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

/// 旧缓存 / 未抓取正文的行没有结构化 SenderCheck，返回 `None`（UI 显示「未核验」）。
pub(super) fn decode_sender_check(raw: &str) -> Option<crate::verify::SenderCheck> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

/// 旧缓存 / 未命中 OpenPGP 的邮件行没有 PgpInboundStatus，返回 `None`。
pub(super) fn decode_pgp_status(raw: &str) -> Option<crate::pgp::PgpInboundStatus> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

pub(in crate::cache) fn is_sqlite_corruption_error(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

pub(super) struct SqliteOpError {
    pub(super) message: String,
    pub(super) corrupt: bool,
}

impl SqliteOpError {
    pub(super) fn from_sqlite(context: &str, err: rusqlite::Error) -> Self {
        let corrupt = is_sqlite_corruption_error(&err);
        Self {
            message: format!("{context}: {err}"),
            corrupt,
        }
    }

    pub(super) fn msg(message: String) -> Self {
        Self {
            message,
            corrupt: false,
        }
    }
}

impl crate::cache::CacheStore {
    pub fn record_pending_tag_transfer(
        &mut self,
        account_id: u32,
        dest_folder_path: &str,
        rfc_message_id: &str,
        tags_raw: &str,
    ) -> Result<(), String> {
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.record_pending_tag_transfer(dest_folder_path, rfc_message_id, tags_raw)
    }

    pub fn preserve_message_tags_for_move(
        &mut self,
        message_id: u32,
        dest_folder_path: &str,
    ) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        if self.open_existing_account_for_read(account_id)?.is_none() {
            return Ok(());
        }
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.record_pending_tag_transfer_from_message(local_msg_id, dest_folder_path)
    }

    pub fn ensure_pop3_standard_folders(
        &mut self,
        account_id: u32,
    ) -> Result<Vec<FolderSummary>, String> {
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.ensure_pop3_standard_folders()
    }

    pub fn create_local_folder(
        &mut self,
        account_id: u32,
        folder_path: &str,
    ) -> Result<Vec<FolderSummary>, String> {
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.create_local_folder(folder_path)
    }

    pub fn list_seen_pop3_uidls(&self, account_id: u32) -> Result<HashSet<String>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(HashSet::new());
        };
        db.list_seen_pop3_uidls()
    }

    pub fn list_pending_delete_pop3_uidls(
        &self,
        account_id: u32,
    ) -> Result<HashSet<String>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(HashSet::new());
        };
        db.list_pending_delete_pop3_uidls()
    }

    pub fn record_pop3_uidls(
        &mut self,
        account_id: u32,
        uidls: &[&str],
        first_seen_ts: i64,
        deleted_on_server: bool,
    ) -> Result<(), String> {
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.record_pop3_uidls(uidls, first_seen_ts, deleted_on_server)
    }

    pub fn list_pop3_uidls_due_for_delete(
        &self,
        account_id: u32,
        cutoff_ts: i64,
    ) -> Result<Vec<String>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.list_pop3_uidls_due_for_delete(cutoff_ts)
    }

    pub fn mark_pop3_uidls_deleted_on_server(
        &mut self,
        account_id: u32,
        uidls: &[String],
    ) -> Result<(), String> {
        if uidls.is_empty() {
            return Ok(());
        }
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.mark_pop3_uidls_deleted_on_server(uidls)
    }

    pub fn commit_pop3_message(
        &mut self,
        account_id: u32,
        folder_id: u32,
        header: CachedHeaderInput,
        body: &FetchedMessageBody,
        pop3_uidl: &str,
        first_seen_ts: i64,
    ) -> Result<u32, String> {
        let Some((_, local_fid)) = decode_scoped_id(folder_id) else {
            return Err("无效的文件夹 ID".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.commit_pop3_message(local_fid, header, body, pop3_uidl, first_seen_ts)
    }

    pub fn save_local_sent_message(
        &mut self,
        account_id: u32,
        folder_id: u32,
        header: CachedHeaderInput,
        body: &FetchedMessageBody,
        entered_at: i64,
    ) -> Result<u32, String> {
        let Some((_, local_fid)) = decode_scoped_id(folder_id) else {
            return Err("无效的文件夹 ID".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.save_local_sent_message(local_fid, header, body, entered_at)
    }

    pub fn move_message_within_account(
        &mut self,
        message_id: u32,
        target_folder_path: &str,
    ) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Err("本地缓存中未找到该邮件，无法移动或删除".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.move_message_within_account(local_msg_id, target_folder_path)
    }

    pub fn find_message_by_rfc_id_in_folder(
        &self,
        account_id: u32,
        folder_path: &str,
        rfc_message_id: &str,
    ) -> Result<Option<u32>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.find_message_by_rfc_id_in_folder(folder_path, rfc_message_id)
    }
}
