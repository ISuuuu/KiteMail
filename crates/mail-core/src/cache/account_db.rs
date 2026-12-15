//! Per-account storage engine:
//! - `<account_dir>/mail.db`: hot index & headers (`folders`, `messages`, `attachments` metadata, `message_rfc_refs`, FTS5)
//! - `<account_dir>/content.db`: cold message bodies (`message_bodies`), opened lazily on demand
//! - `<account_dir>/attachments/<00..ff>/<local_att_id>.bin`: 256-bucket sharded attachment blobs
//!
//! Zero external `account_id` or `slot` values are stored inside `mail.db` or `content.db`,
//! allowing installed and portable Hylki instances to mount the exact same account folder seamlessly.

use std::cell::{RefCell, RefMut};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};

use super::global_db::ensure_column;
use super::id_codec::{decode_scoped_id, encode_scoped_id};
use super::merge::ContactAgg;
use super::{
    collect_attachment_paths, deduplicate_filename, extract_rfc_message_ids, is_junk_folder,
    is_trash_folder, normalize_thread_subject, sanitize_attachment_filename, sync_message_rfc_refs,
    AttachmentRecord, CachedAttachment, CachedAttachmentInput, CachedHeaderInput, RemoteFolder,
    StorageCoordinator, ARCHIVE_FOLDER_MATCH, JUNK_FOLDER_MATCH, SENT_FOLDER_MATCH,
    SPAM_FOLDER_MATCH, TRASH_FOLDER_MATCH,
};
use crate::config::SpecialFoldersConfig;
use crate::search_query::SearchQuery;
use crate::{
    start_of_today_ts, AttachmentMeta, FolderSummary, MailPage, MessageDetail, MessageSort,
    MessageSummary, QuickFilterSet, ThreadMessage,
};

const CURRENT_MAIL_SCHEMA_VERSION: i32 = 3;
const PENDING_TAG_TRANSFER_TTL_SECS: i64 = 7 * 24 * 60 * 60;
static ATTACHMENT_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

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

fn escape_like(raw: &str) -> String {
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

struct ReadTxGuard<'a> {
    conn: &'a Connection,
    committed: bool,
}

impl<'a> ReadTxGuard<'a> {
    fn begin(conn: &'a Connection) -> Result<Self, String> {
        conn.execute_batch("BEGIN;")
            .map_err(|e| format!("开启只读快照事务失败: {e}"))?;
        Ok(Self {
            conn,
            committed: false,
        })
    }

    fn commit(mut self) -> Result<(), String> {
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

type ContactsCacheEntry = (i64, u64, String, Arc<ContactAgg>);

pub(crate) struct AccountDb {
    pub(crate) account_id: u32,
    pub(crate) slot: u8,
    pub(crate) dir: Option<PathBuf>,
    pub(crate) attachments_dir: Option<PathBuf>,
    pub(crate) mail_conn: Connection,
    content_conn: RefCell<Option<Connection>>,
    read_only: bool,
    pub(crate) dir_generation: u64,
    collapsed_cache: RefCell<CollapsedLruCache>,
    contacts_cache: RefCell<Option<ContactsCacheEntry>>,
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

const MAX_THREAD_BFS_HOPS: usize = 8;
const MAX_THREAD_BFS_ROWS: usize = 200;
const MAX_THREAD_SUBJECT_ROWS: usize = 60;
const MAX_THREAD_MESSAGES: usize = 40;

struct AnchorThreadMeta {
    id: u32,
    folder_id: u32,
    rfc_message_id: String,
    in_reply_to: String,
    references_header: String,
    sender: String,
    date_ts: i64,
    thread_subject: String,
}

#[derive(Clone)]
struct ThreadCountRow {
    id: u32,
    folder_id: u32,
    rfc_message_id: String,
    sender: String,
    date_ts: i64,
}

fn collect_anchor_rfc_seeds(
    rfc_message_id: &str,
    in_reply_to: &str,
    references_header: &str,
) -> (HashSet<String>, bool) {
    let mut seed_ids: HashSet<String> = HashSet::new();
    for tok in extract_rfc_message_ids(rfc_message_id) {
        seed_ids.insert(tok);
    }
    let irt_ids = extract_rfc_message_ids(in_reply_to);
    let ref_ids = extract_rfc_message_ids(references_header);
    let anchor_has_reply_headers = !irt_ids.is_empty() || !ref_ids.is_empty();
    for tok in irt_ids.into_iter().chain(ref_ids) {
        seed_ids.insert(tok);
    }
    (seed_ids, anchor_has_reply_headers)
}

fn count_distinct_thread_rows(
    rows: &[ThreadCountRow],
    extra_anchor: Option<&ThreadCountRow>,
    local_anchor_id: u32,
    anchor_in_trash_or_junk: bool,
    trash_or_junk_folders: &HashMap<u32, bool>,
) -> u32 {
    let mut distinct: u32 = 0;
    let mut seen_keys: HashSet<(String, String, i64)> = HashSet::new();
    for row in rows.iter().chain(extra_anchor) {
        if !anchor_in_trash_or_junk
            && !(local_anchor_id != 0 && row.id == local_anchor_id)
            && trash_or_junk_folders
                .get(&row.folder_id)
                .copied()
                .unwrap_or(false)
        {
            continue;
        }
        let norm_mid = extract_rfc_message_ids(&row.rfc_message_id)
            .into_iter()
            .next()
            .unwrap_or_default();
        if !norm_mid.is_empty() && !seen_keys.insert((norm_mid, row.sender.clone(), row.date_ts)) {
            continue;
        }
        distinct += 1;
        if distinct as usize >= MAX_THREAD_MESSAGES {
            return MAX_THREAD_MESSAGES as u32;
        }
    }
    distinct.max(1)
}

/// 账号内全库 `message_rfc_refs` 连通分量并查集：把共享任意 RFC token
/// （`Message-ID` / `In-Reply-To` / `References` / Graph `conversationId`）
/// 的邮件行归入同一连通分量（包含通过 Sent 等其它文件夹桥接的收件箱邮件）。
struct RfcThreadDsu {
    parent: HashMap<u32, u32>,
}

impl RfcThreadDsu {
    fn load(conn: &Connection) -> Result<Self, String> {
        let mut dsu = Self {
            parent: HashMap::new(),
        };
        let mut stmt = conn
            .prepare("SELECT token, message_row_id FROM message_rfc_refs ORDER BY token")
            .map_err(|e| format!("查询 RFC 会话引用索引失败: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("读取 RFC 会话引用索引失败: {e}"))?;
        let mut prev_token = String::new();
        let mut prev_row_id: Option<u32> = None;
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("遍历 RFC 会话引用索引失败: {e}"))?
        {
            let token = row
                .get_ref(0)
                .map_err(|e| format!("读取 RFC token 失败: {e}"))?
                .as_str()
                .map_err(|e| format!("解析 RFC token 失败: {e}"))?;
            let row_id: u32 = row
                .get(1)
                .map_err(|e| format!("读取 RFC message_row_id 失败: {e}"))?;
            if let Some(first) = prev_row_id.filter(|_| token == prev_token) {
                if first != row_id {
                    dsu.union(first, row_id);
                }
            } else {
                prev_token.clear();
                prev_token.push_str(token);
                prev_row_id = Some(row_id);
            }
        }
        Ok(dsu)
    }

    fn find(&mut self, id: u32) -> Option<u32> {
        if !self.parent.contains_key(&id) {
            return None;
        }
        let mut cur = id;
        while let Some(&p) = self.parent.get(&cur) {
            if p == cur {
                break;
            }
            cur = p;
        }
        let root = cur;
        let mut node = id;
        while let Some(&p) = self.parent.get(&node) {
            if p == root {
                break;
            }
            self.parent.insert(node, root);
            node = p;
        }
        Some(root)
    }

    fn union(&mut self, a: u32, b: u32) {
        self.parent.entry(a).or_insert(a);
        self.parent.entry(b).or_insert(b);
        let ra = self.find(a).unwrap_or(a);
        let rb = self.find(b).unwrap_or(b);
        if ra != rb {
            if ra < rb {
                self.parent.insert(rb, ra);
            } else {
                self.parent.insert(ra, rb);
            }
        }
    }
}

#[derive(Hash, PartialEq, Eq)]
enum ListThreadKey {
    Rfc(u32),
    Subject(String),
    Singleton(u32),
}

#[derive(Clone)]
struct CollapsedThreadEntry {
    rep_local_id: u32,
    unread: bool,
    flagged: bool,
    has_attachment: bool,
    importance: i8,
    tags: Vec<String>,
}

const COLLAPSED_CACHE_CAPACITY: usize = 8;

struct CollapsedCacheEntry {
    where_sql: String,
    args: Vec<rusqlite::types::Value>,
    order_sql: String,
    entries: Arc<Vec<CollapsedThreadEntry>>,
}

#[derive(Default)]
struct CollapsedLruCache {
    version: i64,
    changes: u64,
    items: VecDeque<CollapsedCacheEntry>,
}

impl CollapsedLruCache {
    fn sync_epoch(&mut self, version: i64, changes: u64) {
        if self.version != version || self.changes != changes {
            self.items.clear();
            self.version = version;
            self.changes = changes;
        }
    }

    fn get(
        &mut self,
        version: i64,
        changes: u64,
        where_sql: &str,
        args: &[rusqlite::types::Value],
        order_sql: &str,
    ) -> Option<Arc<Vec<CollapsedThreadEntry>>> {
        self.sync_epoch(version, changes);
        let pos = self
            .items
            .iter()
            .position(|c| c.where_sql == where_sql && c.args == args && c.order_sql == order_sql)?;
        let entry = self.items.remove(pos)?;
        let result = entry.entries.clone();
        self.items.push_back(entry);
        Some(result)
    }

    fn insert(
        &mut self,
        version: i64,
        changes: u64,
        where_sql: &str,
        args: &[rusqlite::types::Value],
        order_sql: &str,
        entries: Arc<Vec<CollapsedThreadEntry>>,
    ) {
        self.sync_epoch(version, changes);
        if let Some(pos) = self
            .items
            .iter()
            .position(|c| c.where_sql == where_sql && c.args == args && c.order_sql == order_sql)
        {
            self.items.remove(pos);
        } else if self.items.len() >= COLLAPSED_CACHE_CAPACITY {
            self.items.pop_front();
        }
        self.items.push_back(CollapsedCacheEntry {
            where_sql: where_sql.to_string(),
            args: args.to_vec(),
            order_sql: order_sql.to_string(),
            entries,
        });
    }
}

fn parse_tags_csv(tags_raw: &str) -> Vec<String> {
    tags_raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn rewrite_tags_csv(tags_raw: &str, target_name: &str, replacement: Option<&str>) -> String {
    let mut deduped: Vec<String> = Vec::new();
    for tag in parse_tags_csv(tags_raw) {
        let mapped = if tag.eq_ignore_ascii_case(target_name) {
            let Some(rep) = replacement else {
                continue;
            };
            rep.to_string()
        } else {
            tag
        };
        if !deduped
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&mapped))
        {
            deduped.push(mapped);
        }
    }
    deduped.join(",")
}

fn normalize_pending_rfc_id(raw: &str) -> Option<String> {
    extract_rfc_message_ids(raw).into_iter().next()
}

fn merge_tags_csv(existing_raw: &str, incoming_raw: &str) -> String {
    let mut deduped: Vec<String> = Vec::new();
    for tag in parse_tags_csv(existing_raw)
        .into_iter()
        .chain(parse_tags_csv(incoming_raw))
    {
        if !deduped
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&tag))
        {
            deduped.push(tag);
        }
    }
    deduped.join(",")
}

fn ensure_pending_tag_transfers_schema(mail_conn: &Connection) -> Result<(), String> {
    mail_conn
        .execute_batch(
            "
            CREATE TABLE IF NOT EXISTS pending_tag_transfers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                dest_folder_path TEXT NOT NULL,
                rfc_message_id TEXT NOT NULL,
                tags TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_pending_tag_transfers_lookup
                ON pending_tag_transfers(dest_folder_path, rfc_message_id);
            CREATE INDEX IF NOT EXISTS idx_pending_tag_transfers_created
                ON pending_tag_transfers(created_at);
            ",
        )
        .map_err(|e| format!("初始化标签迁移暂存表失败: {e}"))
}

#[cfg(test)]
fn infer_folder_role(name: &str, path: &str, is_inbox: bool) -> Option<String> {
    infer_folder_role_with_special(name, path, is_inbox, None)
}

fn infer_folder_role_with_special(
    name: &str,
    path: &str,
    is_inbox: bool,
    special: Option<&SpecialFoldersConfig>,
) -> Option<String> {
    if let Some(sf) = special {
        let matches = |configured: &str| {
            let custom = configured.trim();
            !custom.is_empty() && path.eq_ignore_ascii_case(custom)
        };
        if matches(&sf.sent) {
            return Some("sent".to_string());
        }
        if matches(&sf.drafts) {
            return Some("drafts".to_string());
        }
        if matches(&sf.trash) {
            return Some("trash".to_string());
        }
        if matches(&sf.junk) {
            return Some("junk".to_string());
        }
        if matches(&sf.archive) {
            return Some("archive".to_string());
        }
    }
    if is_inbox || path.eq_ignore_ascii_case("INBOX") {
        return Some("inbox".to_string());
    }
    if is_trash_folder(name, path) {
        return Some("trash".to_string());
    }
    if is_junk_folder(name, path) {
        return Some("junk".to_string());
    }
    let upper_path = path.to_ascii_uppercase();
    let upper_name = name.to_ascii_uppercase();
    if name.contains("归档")
        || upper_name.contains("ARCHIVE")
        || upper_path.contains("ARCHIVE")
        || upper_path == "[GMAIL]/ALL MAIL"
        || upper_path == "[GMAIL].ALL MAIL"
        || path.eq_ignore_ascii_case("[Gmail]/所有邮件")
        || path.eq_ignore_ascii_case("[Gmail].所有邮件")
        || name == "所有邮件"
    {
        return Some("archive".to_string());
    }
    if name == "已发送" || upper_path.contains("SENT") {
        return Some("sent".to_string());
    }
    if name == "草稿" || name == "草稿箱" || upper_path.contains("DRAFT") {
        return Some("drafts".to_string());
    }
    None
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

    fn configure_and_migrate_mail(&self, enable_wal: bool) -> Result<(), String> {
        self.mail_conn
            .execute_batch(
                "
                PRAGMA busy_timeout = 5000;
                PRAGMA foreign_keys = ON;
                PRAGMA synchronous = NORMAL;
                ",
            )
            .map_err(|e| format!("配置账号索引库参数失败: {e}"))?;
        if enable_wal {
            self.mail_conn
                .execute_batch("PRAGMA journal_mode = WAL;")
                .map_err(|e| format!("启用账号索引库 WAL 失败: {e}"))?;
        }
        Self::migrate_mail_schema(&self.mail_conn)
    }

    /// 幂等创建与升级账号 `mail.db` 的表结构、新增列、索引与 FTS5 触发器。
    fn migrate_mail_schema(mail_conn: &Connection) -> Result<(), String> {
        ensure_pending_tag_transfers_schema(mail_conn)?;
        let schema_version: i32 = mail_conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap_or(0);
        if schema_version >= CURRENT_MAIL_SCHEMA_VERSION {
            return Ok(());
        }

        mail_conn
            .execute_batch(
                "

                CREATE TABLE IF NOT EXISTS folders (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL,
                    path TEXT NOT NULL UNIQUE,
                    uid_validity INTEGER NOT NULL DEFAULT 0,
                    unread_count INTEGER NOT NULL DEFAULT 0,
                    total_count INTEGER NOT NULL DEFAULT 0,
                    is_inbox INTEGER NOT NULL DEFAULT 0,
                    has_more_remote INTEGER NOT NULL DEFAULT 0,
                    remote_next_link TEXT NOT NULL DEFAULT ''
                );

                CREATE TABLE IF NOT EXISTS messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
                    uid INTEGER NOT NULL,
                    remote_id TEXT NOT NULL DEFAULT '',
                    message_id TEXT NOT NULL DEFAULT '',
                    in_reply_to TEXT NOT NULL DEFAULT '',
                    references_header TEXT NOT NULL DEFAULT '',
                    sender TEXT NOT NULL,
                    recipients TEXT NOT NULL DEFAULT '',
                    cc TEXT NOT NULL DEFAULT '',
                    subject TEXT NOT NULL,
                    thread_subject TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    date_ts INTEGER NOT NULL DEFAULT 0,
                    date_display TEXT NOT NULL DEFAULT '',
                    unread INTEGER NOT NULL DEFAULT 1,
                    flagged INTEGER NOT NULL DEFAULT 0,
                    has_attachment INTEGER NOT NULL DEFAULT 0,
                    body_loaded INTEGER NOT NULL DEFAULT 0,
                    body_cached_at INTEGER NOT NULL DEFAULT 0,
                    index_text TEXT,
                    list_unsubscribe TEXT NOT NULL DEFAULT '',
                    list_unsubscribe_post INTEGER NOT NULL DEFAULT 0,
                    auth_results TEXT NOT NULL DEFAULT '',
                    importance INTEGER NOT NULL DEFAULT 0,
                    tags TEXT NOT NULL DEFAULT '',
                    answered INTEGER NOT NULL DEFAULT 0,
                    forwarded INTEGER NOT NULL DEFAULT 0,
                    snoozed_until_ts INTEGER NOT NULL DEFAULT 0,
                    receipt_request TEXT NOT NULL DEFAULT '',
                    sender_check TEXT NOT NULL DEFAULT '',
                    pgp_status TEXT NOT NULL DEFAULT '',
                    entered_folder_at INTEGER NOT NULL DEFAULT 0,
                    UNIQUE(folder_id, uid)
                );

                CREATE INDEX IF NOT EXISTS idx_messages_folder_date
                    ON messages(folder_id, date_ts DESC, uid DESC);
                CREATE INDEX IF NOT EXISTS idx_messages_msgid
                    ON messages(message_id);

                CREATE TABLE IF NOT EXISTS receipt_answers (
                    message_key TEXT PRIMARY KEY,
                    state TEXT NOT NULL DEFAULT '',
                    at INTEGER NOT NULL DEFAULT 0
                );

                CREATE TABLE IF NOT EXISTS attachments (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
                    filename TEXT NOT NULL,
                    mime_type TEXT NOT NULL,
                    size_bytes INTEGER NOT NULL,
                    content BLOB NOT NULL DEFAULT X'',
                    storage_path TEXT NOT NULL DEFAULT '',
                    downloaded INTEGER NOT NULL DEFAULT 1,
                    remote_part TEXT NOT NULL DEFAULT '',
                    transfer_encoding TEXT NOT NULL DEFAULT ''
                );

                CREATE INDEX IF NOT EXISTS idx_attachments_message_id
                    ON attachments(message_id);

                CREATE TABLE IF NOT EXISTS message_rfc_refs (
                    message_row_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
                    token TEXT NOT NULL,
                    PRIMARY KEY (token, message_row_id)
                );
                CREATE INDEX IF NOT EXISTS idx_message_rfc_refs_row
                    ON message_rfc_refs(message_row_id);
                ",
            )
            .map_err(|e| format!("初始化账号索引库表结构失败: {e}"))?;

        for (table, col, def) in [
            ("folders", "is_inbox", "INTEGER NOT NULL DEFAULT 0"),
            ("folders", "has_more_remote", "INTEGER NOT NULL DEFAULT 0"),
            ("folders", "remote_next_link", "TEXT NOT NULL DEFAULT ''"),
            ("messages", "remote_id", "TEXT NOT NULL DEFAULT ''"),
            ("messages", "cc", "TEXT NOT NULL DEFAULT ''"),
            ("messages", "body_loaded", "INTEGER NOT NULL DEFAULT 0"),
            ("messages", "body_cached_at", "INTEGER NOT NULL DEFAULT 0"),
            ("messages", "index_text", "TEXT"),
            ("messages", "list_unsubscribe", "TEXT NOT NULL DEFAULT ''"),
            (
                "messages",
                "list_unsubscribe_post",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("messages", "auth_results", "TEXT NOT NULL DEFAULT ''"),
            ("messages", "importance", "INTEGER NOT NULL DEFAULT 0"),
            ("messages", "tags", "TEXT NOT NULL DEFAULT ''"),
            ("messages", "answered", "INTEGER NOT NULL DEFAULT 0"),
            ("messages", "forwarded", "INTEGER NOT NULL DEFAULT 0"),
            ("messages", "snoozed_until_ts", "INTEGER NOT NULL DEFAULT 0"),
            ("messages", "thread_subject", "TEXT NOT NULL DEFAULT ''"),
            ("messages", "receipt_request", "TEXT NOT NULL DEFAULT ''"),
            ("messages", "sender_check", "TEXT NOT NULL DEFAULT ''"),
            ("messages", "pgp_status", "TEXT NOT NULL DEFAULT ''"),
            (
                "messages",
                "entered_folder_at",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("attachments", "storage_path", "TEXT NOT NULL DEFAULT ''"),
            ("attachments", "downloaded", "INTEGER NOT NULL DEFAULT 1"),
            ("attachments", "remote_part", "TEXT NOT NULL DEFAULT ''"),
            (
                "attachments",
                "transfer_encoding",
                "TEXT NOT NULL DEFAULT ''",
            ),
        ] {
            ensure_column(mail_conn, table, col, def)?;
        }

        mail_conn
            .execute_batch(
                "
                CREATE INDEX IF NOT EXISTS idx_messages_thread_subj
                    ON messages(thread_subject, date_ts DESC, uid DESC);
                CREATE INDEX IF NOT EXISTS idx_messages_folder_remote_id
                    ON messages(folder_id, remote_id);
                CREATE INDEX IF NOT EXISTS idx_messages_needing_index
                    ON messages(folder_id, id) WHERE body_loaded = 0 AND index_text IS NULL;
                CREATE INDEX IF NOT EXISTS idx_messages_snoozed
                    ON messages(snoozed_until_ts) WHERE snoozed_until_ts > 0;
                CREATE INDEX IF NOT EXISTS idx_messages_flagged
                    ON messages(date_ts DESC, uid DESC) WHERE flagged = 1;
                CREATE INDEX IF NOT EXISTS idx_messages_unread_folder
                    ON messages(folder_id) WHERE unread = 1;
                CREATE INDEX IF NOT EXISTS idx_messages_date_ts
                    ON messages(date_ts);
                CREATE INDEX IF NOT EXISTS idx_messages_auto_empty
                    ON messages(folder_id, entered_folder_at, uid);

                CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                    subject,
                    sender,
                    recipients,
                    preview,
                    content='messages',
                    content_rowid='id',
                    tokenize='unicode61 remove_diacritics 2'
                );

                CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_fts(rowid, subject, sender, recipients, preview)
                    VALUES (new.id, new.subject, new.sender, new.recipients, new.preview);
                END;

                CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, subject, sender, recipients, preview)
                    VALUES ('delete', old.id, old.subject, old.sender, old.recipients, old.preview);
                END;

                CREATE TRIGGER IF NOT EXISTS messages_au
                AFTER UPDATE OF subject, sender, recipients, preview ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, subject, sender, recipients, preview)
                    VALUES ('delete', old.id, old.subject, old.sender, old.recipients, old.preview);
                    INSERT INTO messages_fts(rowid, subject, sender, recipients, preview)
                    VALUES (new.id, new.subject, new.sender, new.recipients, new.preview);
                END;

                CREATE VIRTUAL TABLE IF NOT EXISTS messages_index_fts USING fts5(
                    index_text,
                    content='',
                    contentless_delete=1,
                    tokenize='unicode61 remove_diacritics 2'
                );

                CREATE TRIGGER IF NOT EXISTS messages_index_ad AFTER DELETE ON messages BEGIN
                    DELETE FROM messages_index_fts WHERE rowid = old.id;
                END;
                ",
            )
            .map_err(|e| format!("初始化账号 FTS5 索引失败: {e}"))?;

        if schema_version < 1 {
            mail_conn
                .execute(
                    "INSERT INTO messages_fts(messages_fts) VALUES('rebuild')",
                    [],
                )
                .map_err(|e| format!("重建账号 FTS5 索引失败: {e}"))?;
            mail_conn
                .execute("PRAGMA user_version = 1", [])
                .map_err(|e| format!("更新账号索引库版本失败: {e}"))?;
        }
        if schema_version < 2 {
            // 历史消息迁移到「按移入废纸篓/垃圾邮件时间清理」时，给存量行补齐当前时间戳，
            // 避免旧版本升级后立即可按旧收信时间误删刚移入不久的邮件。
            let now_ts = chrono::Utc::now().timestamp().max(1);
            mail_conn
                .execute(
                    "UPDATE messages SET entered_folder_at = ?1 WHERE entered_folder_at <= 0",
                    params![now_ts],
                )
                .map_err(|e| format!("初始化历史邮件入夹时间失败: {e}"))?;
            mail_conn
                .execute("PRAGMA user_version = 2", [])
                .map_err(|e| format!("更新账号索引库版本失败: {e}"))?;
        }
        if schema_version < CURRENT_MAIL_SCHEMA_VERSION {
            mail_conn
                .execute(
                    &format!("PRAGMA user_version = {CURRENT_MAIL_SCHEMA_VERSION}"),
                    [],
                )
                .map_err(|e| format!("更新账号索引库版本失败: {e}"))?;
        }
        Ok(())
    }

    pub(crate) fn ensure_content_conn(&self) -> Result<Option<RefMut<'_, Connection>>, String> {
        if self.content_conn.borrow().is_none() {
            let conn = match (&self.dir, self.read_only) {
                (None, true) => return Ok(None),
                (None, false) => {
                    let c = Connection::open_in_memory()
                        .map_err(|e| format!("打开内存正文库失败: {e}"))?;
                    Self::configure_content_db(&c, false)?;
                    c
                }
                (Some(dir), true) => {
                    let path = Self::content_db_path_in(dir);
                    if !path.exists() {
                        return Ok(None);
                    }
                    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
                    let c = Connection::open_with_flags(&path, flags)
                        .map_err(|e| format!("只读打开正文库失败 ({}): {e}", path.display()))?;
                    c.execute_batch("PRAGMA busy_timeout = 2000; PRAGMA query_only = ON;")
                        .map_err(|e| format!("配置只读正文库失败: {e}"))?;
                    c
                }
                (Some(dir), false) => {
                    std::fs::create_dir_all(dir)
                        .map_err(|e| format!("创建正文库目录失败 ({}): {e}", dir.display()))?;
                    let path = Self::content_db_path_in(dir);
                    let c = Connection::open(&path)
                        .map_err(|e| format!("打开正文库失败 ({}): {e}", path.display()))?;
                    Self::configure_content_db(&c, true)?;
                    c
                }
            };
            *self.content_conn.borrow_mut() = Some(c_from(conn));
        }
        let guard = self.content_conn.borrow_mut();
        Ok(Some(RefMut::map(guard, |opt| opt.as_mut().unwrap())))
    }

    /// Open existing `content.db` without creating an empty database file when absent.
    /// Respects `self.read_only` (read-write when writable, query-only when read-only).
    fn open_existing_content_conn(&self) -> Result<Option<RefMut<'_, Connection>>, String> {
        Self::open_existing_content_conn_from(
            self.dir.as_deref(),
            self.read_only,
            &self.content_conn,
        )
    }

    fn open_existing_content_conn_from<'a>(
        dir: Option<&Path>,
        read_only: bool,
        slot: &'a RefCell<Option<Connection>>,
    ) -> Result<Option<RefMut<'a, Connection>>, String> {
        if slot.borrow().is_none() {
            let conn = match (dir, read_only) {
                (None, _) => return Ok(None),
                (Some(dir), true) => {
                    let path = Self::content_db_path_in(dir);
                    if !path.exists() {
                        return Ok(None);
                    }
                    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
                    let c = Connection::open_with_flags(&path, flags)
                        .map_err(|e| format!("只读打开正文库失败 ({}): {e}", path.display()))?;
                    c.execute_batch("PRAGMA busy_timeout = 2000; PRAGMA query_only = ON;")
                        .map_err(|e| format!("配置只读正文库失败: {e}"))?;
                    c
                }
                (Some(dir), false) => {
                    let path = Self::content_db_path_in(dir);
                    if !path.exists() {
                        return Ok(None);
                    }
                    let c = Connection::open(&path)
                        .map_err(|e| format!("打开正文库失败 ({}): {e}", path.display()))?;
                    Self::configure_content_db(&c, true)?;
                    c
                }
            };
            *slot.borrow_mut() = Some(conn);
        }
        let guard = slot.borrow_mut();
        Ok(Some(RefMut::map(guard, |opt| opt.as_mut().unwrap())))
    }

    fn configure_content_db(conn: &Connection, enable_wal: bool) -> Result<(), String> {
        conn.execute_batch(
            "
            PRAGMA busy_timeout = 5000;
            PRAGMA synchronous = NORMAL;
            ",
        )
        .map_err(|e| format!("配置正文库参数失败: {e}"))?;
        if enable_wal {
            conn.execute_batch("PRAGMA journal_mode = WAL;")
                .map_err(|e| format!("启用正文库 WAL 失败: {e}"))?;
        }
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS message_bodies (
                message_id INTEGER PRIMARY KEY,
                body_text TEXT NOT NULL DEFAULT '',
                body_html TEXT
            );
            ",
        )
        .map_err(|e| format!("初始化正文库表结构失败: {e}"))?;
        Ok(())
    }

    fn encode(&self, local_id: u32) -> Result<u32, String> {
        encode_scoped_id(self.slot, local_id)
    }

    pub(crate) fn sync_folders_with_flags(
        &mut self,
        remote_folders: &[(RemoteFolder, bool)],
    ) -> Result<Vec<FolderSummary>, String> {
        if remote_folders.is_empty() {
            return self.list_folders();
        }
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启文件夹同步事务失败: {e}"))?;

        for (folder, is_inbox) in remote_folders {
            // 已存在的文件夹本地 unread_count / total_count 由邮件头提交与已读/移动/删除等
            // 本地写入实时维护；若在此处被远端列表覆盖（IMAP 为 0、Graph 为服务端全量），
            // 在收件箱邮件头尚未提交或同步失败的窗口内会短暂暴露失真未读数，导致桌面通知重复触发。
            tx.execute(
                "
                INSERT INTO folders (name, path, unread_count, total_count, is_inbox)
                VALUES (?1, ?2, ?3, ?4, ?5)
                ON CONFLICT(path) DO UPDATE SET
                    name = excluded.name,
                    is_inbox = excluded.is_inbox
                ",
                params![
                    folder.name,
                    folder.path,
                    folder.unread_count,
                    folder.total_count as i64,
                    *is_inbox as i32
                ],
            )
            .map_err(|e| format!("写入文件夹失败 ({}): {e}", folder.path))?;
        }

        let live_paths: HashSet<&str> = remote_folders
            .iter()
            .map(|(f, _)| f.path.as_str())
            .collect();
        let stale_ids: Vec<u32> = {
            let mut stmt = tx
                .prepare("SELECT id, path FROM folders")
                .map_err(|e| format!("查询本地文件夹失败: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| format!("遍历本地文件夹失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("收集本地文件夹失败: {e}"))?;
            rows.into_iter()
                .filter_map(|(id, path)| (!live_paths.contains(path.as_str())).then_some(id))
                .collect()
        };

        let mut deleted_msg_ids: Vec<u32> = Vec::new();
        let mut old_attachment_paths: Vec<String> = Vec::new();
        for stale_id in stale_ids {
            let mut stmt = tx
                .prepare("SELECT id FROM messages WHERE folder_id = ?1")
                .map_err(|e| format!("查询待清理文件夹邮件失败: {e}"))?;
            let ids = stmt
                .query_map(params![stale_id], |r| r.get::<_, u32>(0))
                .map_err(|e| format!("遍历待清理文件夹邮件失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("收集待清理文件夹邮件失败: {e}"))?;
            drop(stmt);
            deleted_msg_ids.extend(ids);
            old_attachment_paths.extend(collect_attachment_paths(
                &tx,
                "SELECT a.storage_path FROM attachments a
                 JOIN messages m ON m.id = a.message_id
                 WHERE m.folder_id = ?1 AND a.storage_path != ''",
                params![stale_id],
            )?);
            tx.execute("DELETE FROM folders WHERE id = ?1", params![stale_id])
                .map_err(|e| format!("清理已删除远端文件夹缓存失败: {e}"))?;
        }

        tx.commit()
            .map_err(|e| format!("提交文件夹事务失败: {e}"))?;

        if !deleted_msg_ids.is_empty() {
            self.delete_content_bodies_for_ids(&deleted_msg_ids);
        }
        if !old_attachment_paths.is_empty() {
            delete_attachment_files(self.attachments_dir.as_deref(), &old_attachment_paths);
        }
        self.list_folders()
    }

    pub(crate) fn rename_folder_entry(
        &mut self,
        local_folder_id: u32,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        delimiter: Option<&str>,
    ) -> Result<Vec<FolderSummary>, String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("创建文件夹事务失败: {e}"))?;
        if let Some(delimiter) = delimiter.filter(|d| !d.is_empty()) {
            let prefix = format!("{old_path}{delimiter}");
            let descendants = {
                let mut stmt = tx
                    .prepare("SELECT id, path FROM folders")
                    .map_err(|e| format!("查询文件夹失败: {e}"))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| format!("查询文件夹失败: {e}"))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读取文件夹失败: {e}"))?
            };
            for (id, path) in descendants {
                if let Some(suffix) = path.strip_prefix(&prefix) {
                    tx.execute(
                        "UPDATE folders SET path = ?1 WHERE id = ?2",
                        params![format!("{new_path}{delimiter}{suffix}"), id],
                    )
                    .map_err(|e| format!("更新子文件夹失败: {e}"))?;
                }
            }
        }
        tx.execute(
            "UPDATE folders SET path = ?1, name = ?2 WHERE id = ?3",
            params![new_path, new_name, local_folder_id],
        )
        .map_err(|e| format!("更新文件夹名称失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交文件夹事务失败: {e}"))?;
        self.list_folders()
    }

    pub(crate) fn delete_folder_entry(
        &mut self,
        local_folder_id: u32,
    ) -> Result<Vec<FolderSummary>, String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启删除文件夹缓存事务失败: {e}"))?;
        let deleted_msg_ids: Vec<u32> = {
            let mut stmt = tx
                .prepare("SELECT id FROM messages WHERE folder_id = ?1")
                .map_err(|e| format!("查询待删邮件失败: {e}"))?;
            let collected = stmt
                .query_map(params![local_folder_id], |r| r.get::<_, u32>(0))
                .map_err(|e| format!("遍历待删邮件失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("收集待删邮件失败: {e}"))?;
            collected
        };
        let old_paths = collect_attachment_paths(
            &tx,
            "SELECT a.storage_path FROM attachments a
             JOIN messages m ON m.id = a.message_id
             WHERE m.folder_id = ?1 AND a.storage_path != ''",
            params![local_folder_id],
        )?;
        tx.execute(
            "DELETE FROM folders WHERE id = ?1",
            params![local_folder_id],
        )
        .map_err(|e| format!("删除本地文件夹缓存失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交删除文件夹缓存事务失败: {e}"))?;

        self.delete_content_bodies_for_ids(&deleted_msg_ids);
        delete_attachment_files(self.attachments_dir.as_deref(), &old_paths);
        self.list_folders()
    }

    pub(crate) fn list_folders(&self) -> Result<Vec<FolderSummary>, String> {
        let mut stmt = self
            .mail_conn
            .prepare(
                "
                SELECT id, name, path, unread_count, total_count, has_more_remote
                FROM folders
                ORDER BY CASE WHEN UPPER(path) = 'INBOX' OR is_inbox = 1 THEN 0 ELSE 1 END, id ASC
                ",
            )
            .map_err(|e| format!("查询文件夹失败: {e}"))?;

        let raw_rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, u32>(3)?,
                    row.get::<_, i64>(4)?.max(0) as usize,
                    row.get::<_, i32>(5)? != 0,
                ))
            })
            .map_err(|e| format!("读取文件夹列表失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析文件夹行失败: {e}"))?;

        let mut out = Vec::with_capacity(raw_rows.len());
        for (local_id, name, path, unread_count, total_count, has_more_remote) in raw_rows {
            out.push(FolderSummary {
                id: self.encode(local_id)?,
                account_id: self.account_id,
                name,
                path,
                unread_count,
                total_count,
                has_more_remote,
            });
        }
        Ok(out)
    }

    pub(crate) fn folder_remote_cursor(
        &self,
        local_folder_id: u32,
    ) -> Result<Option<super::FolderRemoteCursor>, String> {
        let row = self
            .mail_conn
            .query_row(
                "
                SELECT
                    f.path,
                    f.has_more_remote,
                    f.remote_next_link,
                    (SELECT MIN(m.uid) FROM messages m WHERE m.folder_id = f.id),
                    (SELECT COUNT(*) FROM messages m WHERE m.folder_id = f.id)
                FROM folders f
                WHERE f.id = ?1
                ",
                params![local_folder_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i32>(1)? != 0,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<u32>>(3)?,
                        row.get::<_, i64>(4)?.max(0) as usize,
                    ))
                },
            )
            .optional()
            .map_err(|e| format!("读取文件夹增量游标失败: {e}"))?;
        Ok(row.map(|(path, has_more, next_link, min_uid, count)| {
            (self.account_id, path, has_more, next_link, min_uid, count)
        }))
    }

    pub(crate) fn list_inbox_folders_with_more_remote(
        &self,
    ) -> Result<Vec<(u32, u32, String)>, String> {
        let mut stmt = self
            .mail_conn
            .prepare(
                "
                SELECT id, path
                FROM folders
                WHERE (UPPER(path) = 'INBOX' OR is_inbox = 1) AND has_more_remote = 1
                ORDER BY id ASC
                ",
            )
            .map_err(|e| format!("查询待加载历史邮件的收件箱失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("遍历待加载历史邮件的收件箱失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析待加载历史邮件的收件箱失败: {e}"))?;
        let mut out = Vec::with_capacity(rows.len());
        for (local_fid, path) in rows {
            out.push((self.encode(local_fid)?, self.account_id, path));
        }
        Ok(out)
    }

    pub(crate) fn list_backfill_folders(
        &self,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<Vec<(u32, u32, String, bool)>, String> {
        let (trash_sql, trash_args) =
            self.resolve_role_predicate(FolderRoleKind::Trash, special)?;
        let (junk_sql, junk_args) = self.resolve_role_predicate(FolderRoleKind::Junk, special)?;
        let (drafts_sql, drafts_args) =
            self.resolve_role_predicate(FolderRoleKind::Drafts, special)?;
        let mut args = Vec::new();
        args.extend(trash_args);
        args.extend(junk_args);
        args.extend(drafts_args);
        let mut stmt = self
            .mail_conn
            .prepare(&format!(
                "SELECT f.id, f.path, f.uid_validity = 0
                 FROM folders f
                 WHERE (
                     f.has_more_remote = 1 OR f.uid_validity = 0 OR EXISTS (
                         SELECT 1 FROM messages m
                         WHERE m.folder_id = f.id AND m.body_loaded = 0 AND m.index_text IS NULL
                     )
                 )
                 AND NOT ({trash_sql} OR {junk_sql}
                     OR {drafts_sql}
                     OR f.name = '模板' OR UPPER(f.path) LIKE '%TEMPLATE%')
                 ORDER BY (f.is_inbox = 1 OR UPPER(f.path) = 'INBOX') DESC, f.id"
            ))
            .map_err(|e| format!("查询后台索引文件夹失败: {e}"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })
            .map_err(|e| format!("读取后台索引文件夹失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析后台索引文件夹失败: {e}"))?;
        let mut out = Vec::with_capacity(rows.len());
        for (local_fid, path, needs_sync) in rows {
            out.push((self.encode(local_fid)?, self.account_id, path, needs_sync));
        }
        Ok(out)
    }

    pub(crate) fn list_unindexed_messages(
        &self,
        local_folder_id: u32,
        limit: usize,
        since_ts: Option<i64>,
    ) -> Result<Vec<(u32, u32, String)>, String> {
        let mut stmt = self
            .mail_conn
            .prepare(
                // `since_ts` 是历史下载窗口（审计第 6 项）的下限：只预取窗口内的正文，
                // `None` 时不加限制（全部缓存）。
                "SELECT id, uid, remote_id FROM messages
                 WHERE folder_id = ?1 AND body_loaded = 0 AND index_text IS NULL
                   AND date_ts >= COALESCE(?3, date_ts)
                 ORDER BY id LIMIT ?2",
            )
            .map_err(|e| format!("查询待索引邮件失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_folder_id, limit as i64, since_ts], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| format!("读取待索引邮件失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析待索引邮件失败: {e}"))?;
        let mut out = Vec::with_capacity(rows.len());
        for (local_msg_id, uid, remote_id) in rows {
            out.push((self.encode(local_msg_id)?, uid, remote_id));
        }
        Ok(out)
    }

    /// 该文件夹已缓存邮件里最早的 `date_ts`（Unix 秒）。历史下载窗口（审计
    /// 第 6 项）用它判断后台历史索引是否已经走到窗口下限：已经缓存了比下限
    /// 更早的邮件，就不必再向更早分页。
    pub(crate) fn folder_oldest_received_ts(
        &self,
        local_folder_id: u32,
    ) -> Result<Option<i64>, String> {
        self.mail_conn
            .query_row(
                "SELECT MIN(date_ts) FROM messages WHERE folder_id = ?1 AND date_ts > 0",
                params![local_folder_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map_err(|e| format!("读取文件夹最早邮件时间失败: {e}"))
    }

    pub(crate) fn store_index_text(&mut self, local_msg_id: u32, text: &str) -> Result<(), String> {
        if self.read_only {
            return Err("只读缓存连接不允许写入搜索正文".to_string());
        }
        let err = match store_index_text_step(&mut self.mail_conn, local_msg_id, text) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        if !err.corrupt {
            return Err(err.message);
        }
        eprintln!(
            "[account_db] 写入搜索正文时 FTS 索引损坏，尝试自动修复重建 (msg={}): {}",
            local_msg_id, err.message
        );
        self.repair_mail_index_fts()?;
        store_index_text_step(&mut self.mail_conn, local_msg_id, text).map_err(|retry_err| {
            format!(
                "更新 FTS 搜索正文失败（自动修复后仍失败）: {}",
                retry_err.message
            )
        })
    }

    pub(crate) fn set_folder_remote_cursor(
        &mut self,
        local_folder_id: u32,
        has_more_remote: bool,
        remote_next_link: &str,
    ) -> Result<(), String> {
        if self.read_only {
            return Err("只读缓存连接不允许更新文件夹远程游标".to_string());
        }
        self.mail_conn
            .execute(
                "
                UPDATE folders
                SET has_more_remote = ?1, remote_next_link = ?2
                WHERE id = ?3
                ",
                params![has_more_remote as i32, remote_next_link, local_folder_id],
            )
            .map_err(|e| format!("更新文件夹远程游标失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn folder_meta(
        &self,
        local_folder_id: u32,
    ) -> Result<Option<(String, u32)>, String> {
        self.mail_conn
            .query_row(
                "SELECT path, uid_validity FROM folders WHERE id = ?1",
                params![local_folder_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?)),
            )
            .optional()
            .map_err(|e| format!("读取文件夹元数据失败: {e}"))
    }

    pub(crate) fn folder_cached_uids(&self, local_folder_id: u32) -> Result<HashSet<u32>, String> {
        let mut stmt = self
            .mail_conn
            .prepare("SELECT uid FROM messages WHERE folder_id = ?1")
            .map_err(|e| format!("读取缓存 UID 失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_folder_id], |row| row.get(0))
            .map_err(|e| format!("读取缓存 UID 失败: {e}"))?;
        rows.collect::<Result<HashSet<u32>, _>>()
            .map_err(|e| format!("读取缓存 UID 失败: {e}"))
    }

    /// 列出本账号某文件夹内已缓存邮件的 `(邮件 ID, 发件人)`，供屏蔽名单存量扫描使用。
    pub(crate) fn folder_message_senders(
        &self,
        local_folder_id: u32,
    ) -> Result<Vec<(u32, String)>, String> {
        let mut stmt = self
            .mail_conn
            .prepare("SELECT id, sender FROM messages WHERE folder_id = ?1")
            .map_err(|e| format!("读取缓存发件人失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_folder_id], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("读取缓存发件人失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析缓存发件人失败: {e}"))?;
        rows.into_iter()
            .map(|(local_id, sender)| Ok((self.encode(local_id)?, sender)))
            .collect()
    }

    /// 自动清空候选邮件：只取定位远端与判定入夹期限必需的列。
    pub(crate) fn folder_auto_empty_candidates(
        &self,
        local_folder_id: u32,
        folder_path: &str,
    ) -> Result<Vec<crate::auto_empty::AutoEmptyCandidate>, String> {
        let mut stmt = self
            .mail_conn
            .prepare(
                "
                SELECT id, uid, remote_id, entered_folder_at
                FROM messages
                WHERE folder_id = ?1
                ORDER BY entered_folder_at ASC, uid ASC
                ",
            )
            .map_err(|e| format!("查询自动清空候选邮件失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_folder_id], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| format!("遍历自动清空候选邮件失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析自动清空候选邮件失败: {e}"))?;
        rows.into_iter()
            .map(|(local_id, uid, remote_id, entered_folder_at)| {
                Ok(crate::auto_empty::AutoEmptyCandidate {
                    message_id: self.encode(local_id)?,
                    uid,
                    remote_id,
                    folder_path: folder_path.to_string(),
                    entered_folder_at,
                })
            })
            .collect()
    }

    /// 过滤规则候选邮件：只带出匹配与动作判定需要的列（正文另走
    /// [`Self::message_body_texts`]，避免一次把所有正文读进内存）。
    pub(crate) fn folder_filter_candidates(
        &self,
        local_folder_id: u32,
        folder_path: &str,
    ) -> Result<Vec<super::FilterCandidateRow>, String> {
        let mut stmt = self
            .mail_conn
            .prepare(
                "
                SELECT id, uid, sender, recipients, cc, subject, preview, tags,
                       message_id, date_ts, unread, flagged, body_loaded
                FROM messages
                WHERE folder_id = ?1
                ORDER BY date_ts DESC, uid DESC
                ",
            )
            .map_err(|e| format!("查询过滤规则候选邮件失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_folder_id], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    super::FilterCandidateRow {
                        message_id: 0,
                        uid: row.get::<_, u32>(1)?,
                        sender: row.get::<_, String>(2)?,
                        recipients: row.get::<_, String>(3)?,
                        cc: row.get::<_, String>(4)?,
                        subject: row.get::<_, String>(5)?,
                        preview: row.get::<_, String>(6)?,
                        tags: row.get::<_, String>(7)?,
                        rfc_message_id: row.get::<_, String>(8)?,
                        date_ts: row.get::<_, i64>(9)?,
                        unread: row.get::<_, i64>(10)? != 0,
                        flagged: row.get::<_, i64>(11)? != 0,
                        body_loaded: row.get::<_, i64>(12)? != 0,
                        folder_path: folder_path.to_string(),
                    },
                ))
            })
            .map_err(|e| format!("遍历过滤规则候选邮件失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析过滤规则候选邮件失败: {e}"))?;
        rows.into_iter()
            .map(|(local_id, mut row)| {
                row.message_id = self.encode(local_id)?;
                Ok(row)
            })
            .collect()
    }

    /// 读取指定邮件已缓存的正文纯文本（只含 `message_bodies` 里已有的行）。
    pub(crate) fn message_body_texts(
        &self,
        local_msg_ids: &[u32],
    ) -> Result<HashMap<u32, String>, String> {
        Ok(self
            .load_content_bodies_map(local_msg_ids)?
            .into_iter()
            .map(|(id, (text, _html))| (id, text))
            .collect())
    }

    pub(crate) fn commit_folder_headers_with_remote(
        &mut self,
        local_folder_id: u32,
        uid_validity: u32,
        headers: &[(CachedHeaderInput, String)],
        prune_missing_uids: Option<&[u32]>,
    ) -> Result<(), String> {
        let entered_at = chrono::Utc::now().timestamp().max(1);
        self.commit_folder_headers_with_remote_at(
            local_folder_id,
            uid_validity,
            headers,
            prune_missing_uids,
            entered_at,
        )
    }

    pub(crate) fn commit_folder_headers_with_remote_at(
        &mut self,
        local_folder_id: u32,
        uid_validity: u32,
        headers: &[(CachedHeaderInput, String)],
        prune_missing_uids: Option<&[u32]>,
        entered_at: i64,
    ) -> Result<(), String> {
        let entered_at = entered_at.max(1);
        let (deleted_msg_ids, old_attachment_paths) = match commit_folder_headers_step(
            &mut self.mail_conn,
            local_folder_id,
            uid_validity,
            headers,
            prune_missing_uids,
            entered_at,
        ) {
            Ok(res) => res,
            Err(err) if err.corrupt => {
                eprintln!(
                    "[account_db] 同步邮件头时 FTS 索引损坏，尝试自动修复重建 (folder={}): {}",
                    local_folder_id, err.message
                );
                self.repair_mail_index_fts()?;
                commit_folder_headers_step(
                    &mut self.mail_conn,
                    local_folder_id,
                    uid_validity,
                    headers,
                    prune_missing_uids,
                    entered_at,
                )
                .map_err(|retry| {
                    format!(
                        "提交邮件同步事务失败（自动修复后仍失败）: {}",
                        retry.message
                    )
                })?
            }
            Err(err) => return Err(err.message),
        };

        self.delete_content_bodies_for_ids(&deleted_msg_ids);
        delete_attachment_files(self.attachments_dir.as_deref(), &old_attachment_paths);
        Ok(())
    }

    pub(crate) fn reconcile_folder_flags(
        &mut self,
        local_folder_id: u32,
        flagged_uids: &HashSet<u32>,
        unseen_uids: &HashSet<u32>,
    ) -> Result<usize, String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启状态位对账事务失败: {e}"))?;

        let rows: Vec<(u32, u32, bool, bool)> = {
            let mut stmt = tx
                .prepare("SELECT id, uid, unread, flagged FROM messages WHERE folder_id = ?1")
                .map_err(|e| format!("读取本地状态位失败: {e}"))?;
            let collected = stmt
                .query_map(params![local_folder_id], |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, u32>(1)?,
                        row.get::<_, i32>(2)? != 0,
                        row.get::<_, i32>(3)? != 0,
                    ))
                })
                .map_err(|e| format!("遍历本地状态位失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("收集本地状态位失败: {e}"))?;
            collected
        };

        let mut updated = 0usize;
        for (msg_id, uid, was_unread, was_flagged) in rows {
            let now_unread = unseen_uids.contains(&uid);
            let now_flagged = flagged_uids.contains(&uid);
            if now_unread != was_unread || now_flagged != was_flagged {
                tx.execute(
                    "UPDATE messages SET unread = ?1, flagged = ?2 WHERE id = ?3",
                    params![now_unread as i32, now_flagged as i32, msg_id],
                )
                .map_err(|e| format!("更新邮件状态位失败 (UID {uid}): {e}"))?;
                updated += 1;
            }
        }

        if updated > 0 {
            let unread_count: u32 = tx
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND unread = 1",
                    params![local_folder_id],
                    |row| row.get(0),
                )
                .map_err(|e| format!("统计未读数失败: {e}"))?;
            tx.execute(
                "UPDATE folders SET unread_count = ?1 WHERE id = ?2",
                params![unread_count, local_folder_id],
            )
            .map_err(|e| format!("更新文件夹未读数失败: {e}"))?;
        }

        tx.commit()
            .map_err(|e| format!("提交状态位对账事务失败: {e}"))?;
        Ok(updated)
    }

    pub(crate) fn fts5_term(term: &str) -> Option<String> {
        if !term.is_ascii() || !term.chars().any(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        if !term
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c.is_whitespace())
        {
            return None;
        }
        let escaped = term.replace('"', "\"\"");
        if term.contains(char::is_whitespace) {
            Some(format!("\"{escaped}\""))
        } else {
            Some(format!("\"{escaped}\"*"))
        }
    }

    pub(crate) fn sort_sql_prefixed(sort: MessageSort) -> &'static str {
        match sort {
            MessageSort::DateNewest => "m.date_ts DESC, m.uid DESC",
            MessageSort::DateOldest => "m.date_ts ASC, m.uid ASC",
            MessageSort::SenderAsc => "LOWER(m.sender) ASC, m.date_ts DESC, m.uid DESC",
            MessageSort::SenderDesc => "LOWER(m.sender) DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::SubjectAsc => "LOWER(m.subject) ASC, m.date_ts DESC, m.uid DESC",
            MessageSort::SubjectDesc => "LOWER(m.subject) DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::UnreadFirst => "m.unread DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::StarredFirst => "m.flagged DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::AccountAsc | MessageSort::AccountDesc => "m.date_ts DESC, m.uid DESC",
            MessageSort::AttachmentFirst => "m.has_attachment DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::ImportanceFirst => "m.importance DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::TagsAsc => "LOWER(m.tags) ASC, m.date_ts DESC, m.uid DESC",
            MessageSort::DueAsc => {
                "CASE WHEN m.snoozed_until_ts > 0 THEN 0 ELSE 1 END ASC, m.snoozed_until_ts ASC, m.date_ts DESC, m.uid DESC"
            }
            MessageSort::DueDesc => "m.snoozed_until_ts DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::RecipientsAsc => "LOWER(m.recipients) ASC, m.date_ts DESC, m.uid DESC",
            MessageSort::RecipientsDesc => "LOWER(m.recipients) DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::RepliedFirst => {
                "m.answered DESC, m.forwarded DESC, m.date_ts DESC, m.uid DESC"
            }
        }
    }

    pub(crate) fn sort_sql_bare(sort: MessageSort) -> &'static str {
        match sort {
            MessageSort::DateNewest => "date_ts DESC, uid DESC",
            MessageSort::DateOldest => "date_ts ASC, uid ASC",
            MessageSort::SenderAsc => "LOWER(sender) ASC, date_ts DESC, uid DESC",
            MessageSort::SenderDesc => "LOWER(sender) DESC, date_ts DESC, uid DESC",
            MessageSort::SubjectAsc => "LOWER(subject) ASC, date_ts DESC, uid DESC",
            MessageSort::SubjectDesc => "LOWER(subject) DESC, date_ts DESC, uid DESC",
            MessageSort::UnreadFirst => "unread DESC, date_ts DESC, uid DESC",
            MessageSort::StarredFirst => "flagged DESC, date_ts DESC, uid DESC",
            MessageSort::AccountAsc | MessageSort::AccountDesc => "date_ts DESC, uid DESC",
            MessageSort::AttachmentFirst => "has_attachment DESC, date_ts DESC, uid DESC",
            MessageSort::ImportanceFirst => "importance DESC, date_ts DESC, uid DESC",
            MessageSort::TagsAsc => "LOWER(tags) ASC, date_ts DESC, uid DESC",
            MessageSort::DueAsc => {
                "CASE WHEN snoozed_until_ts > 0 THEN 0 ELSE 1 END ASC, snoozed_until_ts ASC, date_ts DESC, uid DESC"
            }
            MessageSort::DueDesc => "snoozed_until_ts DESC, date_ts DESC, uid DESC",
            MessageSort::RecipientsAsc => "LOWER(recipients) ASC, date_ts DESC, uid DESC",
            MessageSort::RecipientsDesc => "LOWER(recipients) DESC, date_ts DESC, uid DESC",
            MessageSort::RepliedFirst => "answered DESC, forwarded DESC, date_ts DESC, uid DESC",
        }
    }

    /// Find local `message_id`s in `content.db` matching `LOWER(body_text) LIKE %term%`
    /// (only invoked for non-ASCII / punctuation LIKE search terms).
    fn find_content_body_hits(&self, term_lower: &str) -> Result<Vec<u32>, String> {
        let Some(conn) = self.open_existing_content_conn()? else {
            return Ok(Vec::new());
        };
        let pattern = format!("%{}%", escape_like(term_lower));
        let mut stmt = conn
            .prepare(
                "SELECT message_id FROM message_bodies WHERE LOWER(body_text) LIKE ?1 ESCAPE '\\'",
            )
            .map_err(|e| format!("查询正文检索条件失败: {e}"))?;
        let rows = stmt
            .query_map(params![pattern], |row| row.get::<_, u32>(0))
            .map_err(|e| format!("遍历正文检索结果失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("收集正文检索结果失败: {e}"))?;
        Ok(rows)
    }

    pub(crate) fn append_search_and_filter_clauses(
        &self,
        input: &SearchFilterInput<'_>,
        clauses: &mut Vec<String>,
        args: &mut Vec<rusqlite::types::Value>,
    ) -> Result<(), String> {
        let SearchFilterInput {
            parsed,
            quick_filters,
            today_start_ts,
            own_emails,
            contact_emails_lower,
        } = *input;
        if quick_filters.unread {
            clauses.push("m.unread = 1".to_string());
        }
        if quick_filters.starred {
            clauses.push("m.flagged = 1".to_string());
        }
        if quick_filters.has_attachment {
            clauses.push("m.has_attachment = 1".to_string());
        }
        if quick_filters.today {
            clauses.push("m.date_ts >= ?".to_string());
            args.push(today_start_ts.into());
        }
        if quick_filters.to_me {
            if own_emails.is_empty() {
                clauses.push("1 = 0".to_string());
            } else {
                let patterns: Vec<String> = own_emails
                    .iter()
                    .map(|email| format!("%{}%", escape_like(email)))
                    .collect();
                let json = serde_json::to_string(&patterns)
                    .map_err(|e| format!("序列化本机邮箱过滤条件失败: {e}"))?;
                clauses.push(
                    "EXISTS (SELECT 1 FROM json_each(?) AS e WHERE LOWER(m.recipients) LIKE e.value ESCAPE '\\')"
                        .to_string(),
                );
                args.push(json.into());
            }
        }
        if quick_filters.from_contacts {
            if contact_emails_lower.is_empty() {
                clauses.push("1 = 0".to_string());
            } else {
                let patterns: Vec<String> = contact_emails_lower
                    .iter()
                    .map(|email| format!("%{}%", escape_like(email)))
                    .collect();
                let json = serde_json::to_string(&patterns)
                    .map_err(|e| format!("序列化联系人过滤条件失败: {e}"))?;
                clauses.push(
                    "EXISTS (SELECT 1 FROM json_each(?) AS c WHERE LOWER(m.sender) LIKE c.value ESCAPE '\\')"
                        .to_string(),
                );
                args.push(json.into());
            }
        }
        if quick_filters.high_importance {
            clauses.push("m.importance > 0".to_string());
        }
        if quick_filters.tagged {
            clauses.push("TRIM(COALESCE(m.tags, '')) != ''".to_string());
        }
        if let Some(from_ts) = quick_filters.date_from_ts {
            clauses.push("m.date_ts >= ?".to_string());
            args.push(from_ts.into());
        }
        if let Some(to_ts) = quick_filters.date_to_ts {
            clauses.push("m.date_ts < ?".to_string());
            args.push(to_ts.into());
        }

        if parsed.attachment {
            clauses.push("m.has_attachment = 1".to_string());
        }
        if let Some(want_unread) = parsed.unread {
            clauses.push("m.unread = ?".to_string());
            args.push(i64::from(want_unread).into());
        }
        if parsed.starred {
            clauses.push("m.flagged = 1".to_string());
        }
        for val in &parsed.from {
            clauses.push("LOWER(m.sender) LIKE ? ESCAPE '\\'".to_string());
            args.push(format!("%{}%", escape_like(val)).into());
        }
        for val in &parsed.to {
            clauses.push(
                "(LOWER(m.recipients) LIKE ? ESCAPE '\\' OR LOWER(m.cc) LIKE ? ESCAPE '\\')"
                    .to_string(),
            );
            let pat = format!("%{}%", escape_like(val));
            args.push(pat.clone().into());
            args.push(pat.into());
        }
        for val in &parsed.subject {
            clauses.push("LOWER(m.subject) LIKE ? ESCAPE '\\'".to_string());
            args.push(format!("%{}%", escape_like(val)).into());
        }
        for val in &parsed.folder {
            clauses.push(
                "(LOWER(f.name) LIKE ? ESCAPE '\\' OR LOWER(f.path) LIKE ? ESCAPE '\\')"
                    .to_string(),
            );
            let pat = format!("%{}%", escape_like(val));
            args.push(pat.clone().into());
            args.push(pat.into());
        }
        for val in &parsed.tags {
            clauses.push(
                "(',' || REPLACE(LOWER(COALESCE(m.tags, '')), ', ', ',') || ',') LIKE ? ESCAPE '\\'"
                    .to_string(),
            );
            args.push(format!("%,{},%", escape_like(val)).into());
        }
        for term in &parsed.terms {
            if let Some(fts_q) = Self::fts5_term(term) {
                clauses.push(
                    "m.id IN (
                        SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?
                        UNION ALL
                        SELECT rowid FROM messages_index_fts WHERE messages_index_fts MATCH ?
                    )"
                    .to_string(),
                );
                args.push(fts_q.clone().into());
                args.push(fts_q.into());
            } else {
                let term_lower = term.to_lowercase();
                let body_hits = self.find_content_body_hits(&term_lower)?;
                let pat = format!("%{}%", escape_like(&term_lower));
                if body_hits.is_empty() {
                    clauses.push(
                        "(LOWER(m.subject) LIKE ? ESCAPE '\\' OR LOWER(m.sender) LIKE ? ESCAPE '\\' OR LOWER(m.recipients) LIKE ? ESCAPE '\\' OR LOWER(m.preview) LIKE ? ESCAPE '\\' OR LOWER(COALESCE(m.index_text, '')) LIKE ? ESCAPE '\\')"
                            .to_string(),
                    );
                    for _ in 0..5 {
                        args.push(pat.clone().into());
                    }
                } else {
                    let body_hits_json = serde_json::to_string(&body_hits)
                        .map_err(|e| format!("序列化正文命中列表失败: {e}"))?;
                    clauses.push(
                        "(LOWER(m.subject) LIKE ? ESCAPE '\\' OR LOWER(m.sender) LIKE ? ESCAPE '\\' OR LOWER(m.recipients) LIKE ? ESCAPE '\\' OR LOWER(m.preview) LIKE ? ESCAPE '\\' OR LOWER(COALESCE(m.index_text, '')) LIKE ? ESCAPE '\\' OR m.id IN (SELECT value FROM json_each(?)))"
                            .to_string(),
                    );
                    for _ in 0..5 {
                        args.push(pat.clone().into());
                    }
                    args.push(body_hits_json.into());
                }
            }
        }
        Ok(())
    }

    fn folder_is_inbox(&self, local_folder_id: u32) -> Result<bool, String> {
        self.mail_conn
            .query_row(
                "SELECT (UPPER(path) = 'INBOX' OR is_inbox = 1) FROM folders WHERE id = ?1",
                params![local_folder_id],
                |row| Ok(row.get::<_, i64>(0)? != 0),
            )
            .optional()
            .map_err(|e| format!("查询文件夹收件箱属性失败: {e}"))
            .map(|opt| opt.unwrap_or(false))
    }

    fn query_collapsed_thread_page(
        &self,
        where_sql: &str,
        args: &[rusqlite::types::Value],
        order_sql: &str,
        label: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(usize, Vec<MessageSummary>), String> {
        let read_tx = ReadTxGuard::begin(&self.mail_conn)?;
        let version: i64 = self
            .mail_conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .map_err(|e| format!("读取缓存版本失败: {e}"))?;
        let changes = self.mail_conn.total_changes();
        let cached = self
            .collapsed_cache
            .borrow_mut()
            .get(version, changes, where_sql, args, order_sql);
        let entries = if let Some(entries) = cached {
            entries
        } else {
            let mut dsu = RfcThreadDsu::load(&self.mail_conn)?;
            let mut stmt = self
                .mail_conn
                .prepare(&format!(
                    "
                SELECT m.id, m.in_reply_to, m.references_header, m.thread_subject, m.subject,
                       m.unread, m.flagged, m.has_attachment, m.importance, m.tags
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE {where_sql}
                ORDER BY {order_sql}
                "
                ))
                .map_err(|e| format!("准备{label}会话折叠查询失败: {e}"))?;

            let mut entries: Vec<CollapsedThreadEntry> = Vec::new();
            let mut index_by_key: HashMap<ListThreadKey, usize> = HashMap::new();
            let mut rows = stmt
                .query(rusqlite::params_from_iter(args.iter()))
                .map_err(|e| format!("执行{label}会话折叠查询失败: {e}"))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| format!("遍历{label}会话折叠行失败: {e}"))?
            {
                let local_id: u32 = row
                    .get(0)
                    .map_err(|e| format!("读取{label}邮件 ID 失败: {e}"))?;
                let in_reply_to: String = row
                    .get(1)
                    .map_err(|e| format!("读取{label}回复头失败: {e}"))?;
                let references_header: String = row
                    .get(2)
                    .map_err(|e| format!("读取{label}引用头失败: {e}"))?;
                let thread_subject: String = row
                    .get(3)
                    .map_err(|e| format!("读取{label}归并主题失败: {e}"))?;
                let subject: String = row
                    .get(4)
                    .map_err(|e| format!("读取{label}主题失败: {e}"))?;
                let unread = row
                    .get::<_, i32>(5)
                    .map_err(|e| format!("读取{label}未读态失败: {e}"))?
                    != 0;
                let flagged = row
                    .get::<_, i32>(6)
                    .map_err(|e| format!("读取{label}星标态失败: {e}"))?
                    != 0;
                let has_attachment = row
                    .get::<_, i32>(7)
                    .map_err(|e| format!("读取{label}附件态失败: {e}"))?
                    != 0;
                let importance = row
                    .get::<_, i32>(8)
                    .map_err(|e| format!("读取{label}重要性失败: {e}"))?
                    .clamp(-1, 1) as i8;
                let tags_raw: String = row
                    .get(9)
                    .map_err(|e| format!("读取{label}标签失败: {e}"))?;

                let key = if let Some(root) = dsu.find(local_id) {
                    ListThreadKey::Rfc(root)
                } else {
                    let has_reply_headers = (!in_reply_to.trim().is_empty()
                        && !extract_rfc_message_ids(&in_reply_to).is_empty())
                        || (!references_header.trim().is_empty()
                            && !extract_rfc_message_ids(&references_header).is_empty());
                    if has_reply_headers {
                        ListThreadKey::Singleton(local_id)
                    } else {
                        let norm = if !thread_subject.is_empty() {
                            thread_subject
                        } else {
                            normalize_thread_subject(&subject)
                        };
                        if norm.is_empty() {
                            ListThreadKey::Singleton(local_id)
                        } else {
                            ListThreadKey::Subject(norm)
                        }
                    }
                };

                if let Some(&idx) = index_by_key.get(&key) {
                    let entry = &mut entries[idx];
                    entry.unread |= unread;
                    entry.flagged |= flagged;
                    entry.has_attachment |= has_attachment;
                    entry.importance = entry.importance.max(importance);
                    for tag in parse_tags_csv(&tags_raw) {
                        if !entry.tags.contains(&tag) {
                            entry.tags.push(tag);
                        }
                    }
                } else {
                    let idx = entries.len();
                    index_by_key.insert(key, idx);
                    entries.push(CollapsedThreadEntry {
                        rep_local_id: local_id,
                        unread,
                        flagged,
                        has_attachment,
                        importance,
                        tags: parse_tags_csv(&tags_raw),
                    });
                }
            }
            drop(rows);
            drop(stmt);
            let end_version: i64 = self
                .mail_conn
                .query_row("PRAGMA data_version", [], |row| row.get(0))
                .map_err(|e| format!("读取缓存版本失败: {e}"))?;
            let entries = std::sync::Arc::new(entries);
            if end_version == version && self.mail_conn.total_changes() == changes {
                self.collapsed_cache.borrow_mut().insert(
                    version,
                    changes,
                    where_sql,
                    args,
                    order_sql,
                    entries.clone(),
                );
            }
            entries
        };

        let total = entries.len();
        let start = offset.min(total);
        let end = offset.saturating_add(limit).min(total);
        let page_entries = &entries[start..end];
        if page_entries.is_empty() {
            read_tx.commit()?;
            return Ok((total, Vec::new()));
        }

        let mut summary_by_local_id: HashMap<u32, MessageSummary> =
            HashMap::with_capacity(page_entries.len());
        let rep_ids: Vec<u32> = page_entries.iter().map(|e| e.rep_local_id).collect();
        for chunk in rep_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "
                SELECT m.id, m.folder_id, f.path, m.uid, m.sender, m.subject,
                       m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                       m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE m.id IN ({placeholders})
                "
            );
            let id_args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|&id| i64::from(id).into()).collect();
            let mut detail_stmt = self
                .mail_conn
                .prepare(&sql)
                .map_err(|e| format!("准备{label}折叠会话详情查询失败: {e}"))?;
            let rows = detail_stmt
                .query_map(rusqlite::params_from_iter(id_args.iter()), |row| {
                    let local_id: u32 = row.get(0)?;
                    let summary = self.map_local_summary_row(row)?;
                    Ok((local_id, summary))
                })
                .map_err(|e| format!("执行{label}折叠会话详情查询失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析{label}折叠会话详情失败: {e}"))?;
            for (local_id, summary) in rows {
                summary_by_local_id.insert(local_id, summary);
            }
        }

        let mut items = Vec::with_capacity(page_entries.len());
        for entry in page_entries {
            if let Some(mut summary) = summary_by_local_id.remove(&entry.rep_local_id) {
                summary.unread = entry.unread;
                summary.flagged = entry.flagged;
                summary.has_attachment = entry.has_attachment;
                summary.importance = entry.importance;
                summary.tags = entry.tags.clone();
                items.push(summary);
            }
        }
        read_tx.commit()?;
        Ok((total, items))
    }

    pub(crate) fn list_messages_page_with_options(
        &self,
        local_folder_id: u32,
        external_folder_id: u32,
        req: &FolderPageRequest<'_>,
    ) -> Result<MailPage, String> {
        let parsed = SearchQuery::parse(req.query);
        let mut clauses = vec!["m.folder_id = ?".to_string()];
        let mut args: Vec<rusqlite::types::Value> = vec![i64::from(local_folder_id).into()];
        let filter_input = SearchFilterInput {
            parsed: &parsed,
            quick_filters: req.quick_filters,
            today_start_ts: start_of_today_ts(),
            own_emails: req.own_emails,
            contact_emails_lower: req.contact_emails_lower,
        };
        self.append_search_and_filter_clauses(&filter_input, &mut clauses, &mut args)?;
        let where_sql = clauses.join(" AND ");
        let order_sql = Self::sort_sql_prefixed(req.sort);

        if self.folder_is_inbox(local_folder_id)? {
            let (total, mut items) = self.query_collapsed_thread_page(
                &where_sql,
                &args,
                order_sql,
                "收件箱",
                req.offset,
                req.limit,
            )?;
            self.fill_thread_counts(&mut items);
            return Ok(MailPage {
                folder_id: external_folder_id,
                offset: req.offset,
                total,
                items,
            });
        }

        let total: i64 = self
            .mail_conn
            .query_row(
                &format!(
                    "
                    SELECT COUNT(*)
                    FROM messages m
                    JOIN folders f ON f.id = m.folder_id
                    WHERE {where_sql}
                    "
                ),
                rusqlite::params_from_iter(args.iter()),
                |row| row.get(0),
            )
            .map_err(|e| format!("统计邮件分页总数失败: {e}"))?;

        let mut page_args = args;
        page_args.push((req.limit as i64).into());
        page_args.push((req.offset as i64).into());

        let mut stmt = self
            .mail_conn
            .prepare(&format!(
                "
                SELECT m.id, m.folder_id, f.path, m.uid, m.sender, m.subject,
                       m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                       m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE {where_sql}
                ORDER BY {order_sql}
                LIMIT ? OFFSET ?
                "
            ))
            .map_err(|e| format!("准备分页查询失败: {e}"))?;

        let mut items = stmt
            .query_map(rusqlite::params_from_iter(page_args.iter()), |row| {
                self.map_local_summary_row(row)
            })
            .map_err(|e| format!("执行分页查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析分页结果失败: {e}"))?;
        self.fill_thread_counts(&mut items);

        Ok(MailPage {
            folder_id: external_folder_id,
            offset: req.offset,
            total: total.max(0) as usize,
            items,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn query_role_candidates(
        &self,
        predicate: &str,
        predicate_args: &[rusqlite::types::Value],
        label: &str,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        own_emails: &[String],
        contact_emails_lower: &[String],
        fetch_limit: usize,
        collapse_threads: bool,
    ) -> Result<(usize, Vec<MessageSummary>), String> {
        let parsed = SearchQuery::parse(query);
        let mut clauses = vec![predicate.to_string()];
        let mut args: Vec<rusqlite::types::Value> = predicate_args.to_vec();
        let filter_input = SearchFilterInput {
            parsed: &parsed,
            quick_filters,
            today_start_ts: start_of_today_ts(),
            own_emails,
            contact_emails_lower,
        };
        self.append_search_and_filter_clauses(&filter_input, &mut clauses, &mut args)?;
        let where_sql = clauses.join(" AND ");
        let order_sql = Self::sort_sql_prefixed(sort);

        if collapse_threads {
            return self.query_collapsed_thread_page(
                &where_sql,
                &args,
                order_sql,
                label,
                0,
                fetch_limit,
            );
        }

        let total: i64 = self
            .mail_conn
            .query_row(
                &format!(
                    "
                    SELECT COUNT(*)
                    FROM messages m
                    JOIN folders f ON f.id = m.folder_id
                    WHERE {where_sql}
                    "
                ),
                rusqlite::params_from_iter(args.iter()),
                |row| row.get(0),
            )
            .map_err(|e| format!("统计{label}总数失败: {e}"))?;

        if fetch_limit == 0 || total <= 0 {
            return Ok((total.max(0) as usize, Vec::new()));
        }

        let mut page_args = args;
        page_args.push((fetch_limit as i64).into());

        let mut stmt = self
            .mail_conn
            .prepare(&format!(
                "
                SELECT m.id, m.folder_id, f.path, m.uid, m.sender, m.subject,
                       m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                       m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE {where_sql}
                ORDER BY {order_sql}
                LIMIT ?
                "
            ))
            .map_err(|e| format!("准备{label}分页查询失败: {e}"))?;

        let items = stmt
            .query_map(rusqlite::params_from_iter(page_args.iter()), |row| {
                self.map_local_summary_row(row)
            })
            .map_err(|e| format!("执行{label}分页查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析{label}结果失败: {e}"))?;

        Ok((total.max(0) as usize, items))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn query_search_candidates(
        &self,
        parsed: &SearchQuery,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        own_emails: &[String],
        contact_emails_lower: &[String],
        fetch_limit: usize,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<(usize, Vec<MergedMessageCandidate>), String> {
        let (trash_sql, trash_args) =
            self.resolve_role_predicate(FolderRoleKind::Trash, special)?;
        let (junk_sql, junk_args) = self.resolve_role_predicate(FolderRoleKind::Junk, special)?;
        let (archive_sql, archive_args) =
            self.resolve_role_predicate(FolderRoleKind::Archive, special)?;

        let mut clauses: Vec<String> = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if parsed.folder.is_empty() {
            clauses.push(format!("NOT ({trash_sql} OR {junk_sql})"));
            args.extend(trash_args.clone());
            args.extend(junk_args.clone());
        }
        let filter_input = SearchFilterInput {
            parsed,
            quick_filters,
            today_start_ts: start_of_today_ts(),
            own_emails,
            contact_emails_lower,
        };
        self.append_search_and_filter_clauses(&filter_input, &mut clauses, &mut args)?;
        let where_sql = if clauses.is_empty() {
            "1 = 1".to_string()
        } else {
            clauses.join(" AND ")
        };
        let count_sql = format!(
            "
            SELECT COUNT(DISTINCT CASE
                WHEN m.message_id != '' THEN m.message_id
                ELSE 'id:' || CAST(m.id AS TEXT)
            END)
            FROM messages m
            JOIN folders f ON f.id = m.folder_id
            WHERE {where_sql}
            "
        );
        let acc_total: usize = self
            .mail_conn
            .query_row(&count_sql, rusqlite::params_from_iter(args.iter()), |row| {
                row.get::<_, i64>(0)
            })
            .map(|n| n.max(0) as usize)
            .map_err(|e| format!("统计跨文件夹搜索总数失败: {e}"))?;

        if acc_total == 0 || fetch_limit == 0 {
            return Ok((acc_total, Vec::new()));
        }

        let order_sql = Self::sort_sql_bare(sort);
        let sql_limit = i64::try_from(fetch_limit).unwrap_or(i64::MAX);
        let mut query_args = Vec::with_capacity(
            trash_args.len() + junk_args.len() + archive_args.len() + args.len() + 1,
        );
        query_args.extend(trash_args);
        query_args.extend(junk_args);
        query_args.extend(archive_args);
        query_args.extend(args);
        query_args.push(sql_limit.into());
        let sql = format!(
            "
            WITH folder_prio_map AS (
                SELECT f.id,
                       CASE
                           WHEN UPPER(f.path) = 'INBOX' OR f.is_inbox = 1 THEN 0
                           WHEN {trash_sql} OR {junk_sql} THEN 3
                           WHEN {archive_sql} THEN 2
                           ELSE 1
                       END AS prio
                FROM folders f
            ),
            ranked AS (
                SELECT m.id, m.folder_id, f.path AS folder_path, m.uid, m.sender, m.subject,
                       m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                       m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts,
                       m.message_id,
                       fp.prio AS folder_prio,
                       ROW_NUMBER() OVER (
                           PARTITION BY CASE
                               WHEN m.message_id != '' THEN m.message_id
                               ELSE 'id:' || CAST(m.id AS TEXT)
                           END
                           ORDER BY fp.prio ASC, m.id ASC
                       ) AS rn
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                JOIN folder_prio_map fp ON fp.id = f.id
                WHERE {where_sql}
            )
            SELECT id, folder_id, folder_path, uid, sender, subject,
                   preview, date_ts, date_display, unread, flagged, has_attachment,
                   recipients, importance, tags, answered, forwarded, snoozed_until_ts,
                   message_id, folder_prio
            FROM ranked
            WHERE rn = 1
            ORDER BY {order_sql}
            LIMIT ?
            "
        );
        let mut stmt = self
            .mail_conn
            .prepare(&sql)
            .map_err(|e| format!("准备跨文件夹搜索查询失败: {e}"))?;

        let rows = stmt
            .query_map(rusqlite::params_from_iter(query_args.iter()), |row| {
                let summary = self.map_local_summary_row(row)?;
                let rfc_message_id: String = row.get(18)?;
                let folder_prio: i64 = row.get(19)?;
                Ok(MergedMessageCandidate {
                    summary,
                    rfc_message_id,
                    folder_priority: folder_prio.clamp(0, 3) as u8,
                })
            })
            .map_err(|e| format!("执行跨文件夹搜索查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析跨文件夹搜索结果失败: {e}"))?;
        Ok((acc_total, rows))
    }

    fn load_trash_or_junk_folders(
        &self,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<HashMap<u32, bool>, String> {
        let trash_override = special
            .map(|s| s.trash.trim())
            .filter(|s| !s.is_empty())
            .and_then(|p| self.resolve_folder_path_ci(p).ok().flatten());
        let junk_override = special
            .map(|s| s.junk.trim())
            .filter(|s| !s.is_empty())
            .and_then(|p| self.resolve_folder_path_ci(p).ok().flatten());
        let mut stmt = self
            .mail_conn
            .prepare("SELECT id, name, path FROM folders")
            .map_err(|e| format!("查询文件夹属性失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let id: u32 = row.get(0)?;
                let name: String = row.get(1)?;
                let path: String = row.get(2)?;
                let is_trash = match trash_override.as_deref() {
                    Some(custom) => path == custom,
                    None => is_trash_folder(&name, &path),
                };
                let is_junk = match junk_override.as_deref() {
                    Some(custom) => path == custom,
                    None => is_junk_folder(&name, &path),
                };
                Ok((id, is_trash || is_junk))
            })
            .map_err(|e| format!("读取文件夹属性失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析文件夹属性失败: {e}"))?;
        Ok(rows.into_iter().collect())
    }

    fn load_thread_count_rows(&self, local_ids: &[u32]) -> Result<Vec<ThreadCountRow>, String> {
        let mut out = Vec::new();
        for chunk in local_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT id, folder_id, message_id, sender, date_ts
                 FROM messages
                 WHERE id IN ({placeholders})"
            );
            let args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|&id| i64::from(id).into()).collect();
            let mut stmt = self
                .mail_conn
                .prepare(&sql)
                .map_err(|e| format!("准备会话计数行查询失败: {e}"))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    Ok(ThreadCountRow {
                        id: row.get(0)?,
                        folder_id: row.get(1)?,
                        rfc_message_id: row.get(2)?,
                        sender: row.get(3)?,
                        date_ts: row.get(4)?,
                    })
                })
                .map_err(|e| format!("读取会话计数行失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析会话计数行失败: {e}"))?;
            out.extend(rows);
        }
        Ok(out)
    }

    fn bfs_rfc_thread_ids(
        &self,
        local_anchor_id: u32,
        anchor_exists: bool,
        seed_ids: HashSet<String>,
    ) -> Result<(HashSet<u32>, bool), String> {
        let mut matched_ids: HashSet<u32> = HashSet::new();
        let mut complete = true;
        if !seed_ids.is_empty() {
            let mut frontier: Vec<String> = seed_ids.iter().cloned().collect();
            let mut seen_tokens: HashSet<String> = seed_ids;

            for hop in 0..MAX_THREAD_BFS_HOPS {
                if frontier.is_empty() || matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                    if matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                        complete = false;
                    }
                    break;
                }
                let mut new_rows: Vec<u32> = Vec::new();
                for chunk in frontier.chunks(200) {
                    let placeholders = vec!["?"; chunk.len()].join(", ");
                    let sql = format!(
                        "SELECT DISTINCT message_row_id
                         FROM message_rfc_refs
                         WHERE token IN ({placeholders})"
                    );
                    let args: Vec<rusqlite::types::Value> =
                        chunk.iter().map(|tok| tok.clone().into()).collect();
                    let mut stmt = self
                        .mail_conn
                        .prepare(&sql)
                        .map_err(|e| format!("准备 RFC 会话索引查询失败: {e}"))?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                            row.get::<_, u32>(0)
                        })
                        .map_err(|e| format!("执行 RFC 会话索引查询失败: {e}"))?;
                    for row_res in rows {
                        let rid = row_res.map_err(|e| format!("解析 RFC 会话索引失败: {e}"))?;
                        if matched_ids.insert(rid) {
                            new_rows.push(rid);
                            if matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                                complete = false;
                                break;
                            }
                        }
                    }
                    if matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                        complete = false;
                        break;
                    }
                }
                if new_rows.is_empty() || matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                    if matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                        complete = false;
                    }
                    break;
                }
                let mut next_frontier: Vec<String> = Vec::new();
                for chunk in new_rows.chunks(200) {
                    let placeholders = vec!["?"; chunk.len()].join(", ");
                    let sql = format!(
                        "SELECT token FROM message_rfc_refs WHERE message_row_id IN ({placeholders})"
                    );
                    let args: Vec<rusqlite::types::Value> =
                        chunk.iter().map(|&id| i64::from(id).into()).collect();
                    let mut stmt = self
                        .mail_conn
                        .prepare(&sql)
                        .map_err(|e| format!("准备 RFC 会话关联查询失败: {e}"))?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                            row.get::<_, String>(0)
                        })
                        .map_err(|e| format!("执行 RFC 会话关联查询失败: {e}"))?;
                    for tok_res in rows {
                        let tok = tok_res.map_err(|e| format!("解析 RFC 会话关联失败: {e}"))?;
                        if seen_tokens.insert(tok.clone()) {
                            next_frontier.push(tok);
                        }
                    }
                }
                frontier = next_frontier;
                if hop + 1 == MAX_THREAD_BFS_HOPS && !frontier.is_empty() {
                    complete = false;
                }
            }
            if local_anchor_id != 0 && anchor_exists {
                matched_ids.insert(local_anchor_id);
            }
        }
        Ok((matched_ids, complete))
    }

    pub(crate) fn fill_thread_counts(&self, items: &mut [MessageSummary]) {
        self.fill_thread_counts_with_special(items, None);
    }

    pub(crate) fn fill_thread_counts_with_special(
        &self,
        items: &mut [MessageSummary],
        special: Option<&SpecialFoldersConfig>,
    ) {
        if items.is_empty() {
            return;
        }
        for m in items.iter_mut() {
            m.thread_count = 1;
        }

        let item_local_ids: Vec<Option<u32>> = items
            .iter()
            .map(|m| decode_scoped_id(m.id).map(|(_, lid)| lid))
            .collect();
        let mut local_ids: Vec<u32> = item_local_ids.iter().flatten().copied().collect();
        if local_ids.is_empty() {
            return;
        }
        local_ids.sort_unstable();
        local_ids.dedup();

        let Ok(trash_or_junk_folders) = self.load_trash_or_junk_folders(special) else {
            return;
        };

        let mut anchors: HashMap<u32, AnchorThreadMeta> = HashMap::with_capacity(local_ids.len());
        for chunk in local_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT id, folder_id, message_id, in_reply_to, references_header, sender, date_ts, thread_subject
                 FROM messages
                 WHERE id IN ({placeholders})"
            );
            let args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|&id| i64::from(id).into()).collect();
            let Ok(mut stmt) = self.mail_conn.prepare(&sql) else {
                continue;
            };
            let Ok(rows) = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    Ok(AnchorThreadMeta {
                        id: row.get(0)?,
                        folder_id: row.get(1)?,
                        rfc_message_id: row.get(2)?,
                        in_reply_to: row.get(3)?,
                        references_header: row.get(4)?,
                        sender: row.get(5)?,
                        date_ts: row.get(6)?,
                        thread_subject: row.get(7)?,
                    })
                })
                .map(|iter| iter.collect::<Result<Vec<_>, _>>())
            else {
                continue;
            };
            if let Ok(rows) = rows {
                for meta in rows {
                    anchors.insert(meta.id, meta);
                }
            }
        }
        if anchors.is_empty() {
            return;
        }

        let mut anchor_seeds: HashMap<u32, (HashSet<String>, bool)> =
            HashMap::with_capacity(anchors.len());
        let mut all_tokens_set: HashSet<String> = HashSet::new();
        for (&local_id, meta) in &anchors {
            let (seeds, has_reply) = collect_anchor_rfc_seeds(
                &meta.rfc_message_id,
                &meta.in_reply_to,
                &meta.references_header,
            );
            for tok in &seeds {
                all_tokens_set.insert(tok.clone());
            }
            anchor_seeds.insert(local_id, (seeds, has_reply));
        }

        let mut token_to_rows: HashMap<String, Vec<u32>> = HashMap::new();
        if !all_tokens_set.is_empty() {
            let all_tokens: Vec<String> = all_tokens_set.into_iter().collect();
            for chunk in all_tokens.chunks(200) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT token, message_row_id
                     FROM message_rfc_refs
                     WHERE token IN ({placeholders})"
                );
                let args: Vec<rusqlite::types::Value> =
                    chunk.iter().map(|tok| tok.clone().into()).collect();
                let Ok(mut stmt) = self.mail_conn.prepare(&sql) else {
                    continue;
                };
                let Ok(rows) = stmt
                    .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
                    })
                    .map(|iter| iter.collect::<Result<Vec<_>, _>>())
                else {
                    continue;
                };
                if let Ok(rows) = rows {
                    for (tok, rid) in rows {
                        token_to_rows.entry(tok).or_default().push(rid);
                    }
                }
            }
        }

        let mut rfc_count_cache: HashMap<(u32, bool), u32> = HashMap::new();
        let mut subject_fallback_items: HashMap<String, Vec<(usize, u32, bool)>> = HashMap::new();

        for (idx, item) in items.iter_mut().enumerate() {
            let Some(local_id) = item_local_ids[idx] else {
                continue;
            };
            let Some(meta) = anchors.get(&local_id) else {
                continue;
            };
            let anchor_in_trash_or_junk = trash_or_junk_folders
                .get(&meta.folder_id)
                .copied()
                .unwrap_or(false);
            let Some((seeds, anchor_has_reply_headers)) = anchor_seeds.get(&local_id) else {
                continue;
            };
            let has_rfc_peer = seeds.iter().any(|tok| {
                token_to_rows
                    .get(tok)
                    .is_some_and(|rows| rows.iter().any(|&rid| rid != local_id))
            });

            if has_rfc_peer {
                if let Some(&cached) = rfc_count_cache.get(&(local_id, anchor_in_trash_or_junk)) {
                    item.thread_count = cached;
                    continue;
                }
                if let Ok((matched_ids, complete)) =
                    self.bfs_rfc_thread_ids(local_id, true, seeds.clone())
                {
                    let ids_vec: Vec<u32> = matched_ids.into_iter().collect();
                    if let Ok(rows) = self.load_thread_count_rows(&ids_vec) {
                        let count = count_distinct_thread_rows(
                            &rows,
                            None,
                            local_id,
                            anchor_in_trash_or_junk,
                            &trash_or_junk_folders,
                        );
                        item.thread_count = count;
                        rfc_count_cache.insert((local_id, anchor_in_trash_or_junk), count);
                        if complete {
                            for r in &rows {
                                let r_in_trash_or_junk = trash_or_junk_folders
                                    .get(&r.folder_id)
                                    .copied()
                                    .unwrap_or(false);
                                if r_in_trash_or_junk == anchor_in_trash_or_junk {
                                    rfc_count_cache.insert((r.id, anchor_in_trash_or_junk), count);
                                }
                            }
                        }
                    }
                }
            } else if *anchor_has_reply_headers {
                item.thread_count = 1;
            } else {
                let key = normalize_thread_subject(&item.subject);
                if key.is_empty() {
                    continue;
                }
                subject_fallback_items.entry(key).or_default().push((
                    idx,
                    local_id,
                    anchor_in_trash_or_junk,
                ));
            }
        }

        if subject_fallback_items.is_empty() {
            return;
        }

        let keys: Vec<String> = subject_fallback_items.keys().cloned().collect();
        let mut multi_keys: HashSet<String> = HashSet::new();
        for chunk in keys.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT thread_subject, COUNT(*)
                 FROM messages
                 WHERE thread_subject IN ({placeholders})
                 GROUP BY thread_subject"
            );
            let args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|k| k.clone().into()).collect();
            let Ok(mut stmt) = self.mail_conn.prepare(&sql) else {
                continue;
            };
            let Ok(rows) = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map(|iter| iter.collect::<Result<Vec<_>, _>>())
            else {
                continue;
            };
            if let Ok(rows) = rows {
                for (key, count) in rows {
                    if count > 1 {
                        multi_keys.insert(key);
                    }
                }
            }
        }

        let Ok(mut subj_stmt) = self.mail_conn.prepare(&format!(
            "SELECT id, folder_id, message_id, sender, date_ts
             FROM messages
             WHERE thread_subject = ?1
             ORDER BY date_ts DESC, uid DESC
             LIMIT {MAX_THREAD_SUBJECT_ROWS}"
        )) else {
            return;
        };

        for (key, entries) in subject_fallback_items {
            if !multi_keys.contains(&key) {
                continue;
            }
            let Ok(rows) = subj_stmt
                .query_map(params![&key], |row| {
                    Ok(ThreadCountRow {
                        id: row.get(0)?,
                        folder_id: row.get(1)?,
                        rfc_message_id: row.get(2)?,
                        sender: row.get(3)?,
                        date_ts: row.get(4)?,
                    })
                })
                .map(|iter| iter.collect::<Result<Vec<_>, _>>())
            else {
                continue;
            };
            let Ok(rows) = rows else {
                continue;
            };
            let mut key_cache: [Option<u32>; 2] = [None, None];
            for (idx, local_id, anchor_in_trash_or_junk) in entries {
                let anchor_in_rows = rows.iter().any(|r| r.id == local_id);
                if anchor_in_rows {
                    let cache_slot = anchor_in_trash_or_junk as usize;
                    let count = match key_cache[cache_slot] {
                        Some(c) => c,
                        None => {
                            let c = count_distinct_thread_rows(
                                &rows,
                                None,
                                local_id,
                                anchor_in_trash_or_junk,
                                &trash_or_junk_folders,
                            );
                            key_cache[cache_slot] = Some(c);
                            c
                        }
                    };
                    items[idx].thread_count = count;
                } else {
                    let extra_anchor = anchors.get(&local_id).and_then(|meta| {
                        (meta.thread_subject == key).then(|| ThreadCountRow {
                            id: meta.id,
                            folder_id: meta.folder_id,
                            rfc_message_id: meta.rfc_message_id.clone(),
                            sender: meta.sender.clone(),
                            date_ts: meta.date_ts,
                        })
                    });
                    items[idx].thread_count = count_distinct_thread_rows(
                        &rows,
                        extra_anchor.as_ref(),
                        local_id,
                        anchor_in_trash_or_junk,
                        &trash_or_junk_folders,
                    );
                }
            }
        }
    }

    pub(crate) fn list_summaries_by_uids(
        &self,
        local_folder_id: u32,
        uids: &[u32],
    ) -> Result<Vec<MessageSummary>, String> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows = Vec::new();
        for chunk in uids.chunks(200) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let mut args: Vec<rusqlite::types::Value> = vec![i64::from(local_folder_id).into()];
            args.extend(chunk.iter().map(|u| i64::from(*u).into()));
            let mut stmt = self
                .mail_conn
                .prepare(&format!(
                    "
                    SELECT m.id, m.folder_id, f.path, m.uid, m.sender, m.subject,
                           m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                           m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts
                    FROM messages m
                    JOIN folders f ON f.id = m.folder_id
                    WHERE m.folder_id = ? AND m.uid IN ({marks})
                    "
                ))
                .map_err(|e| format!("准备按 UID 查询邮件摘要失败: {e}"))?;
            let chunk_rows = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    self.map_local_summary_row(row)
                })
                .map_err(|e| format!("执行按 UID 查询邮件摘要失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析按 UID 查询邮件摘要失败: {e}"))?;
            rows.extend(chunk_rows);
        }
        rows.sort_by(|a, b| b.date_ts.cmp(&a.date_ts).then_with(|| b.uid.cmp(&a.uid)));
        self.fill_thread_counts(&mut rows);
        Ok(rows)
    }

    fn load_content_bodies_map(
        &self,
        local_msg_ids: &[u32],
    ) -> Result<HashMap<u32, (String, Option<String>)>, String> {
        let mut out = HashMap::new();
        if local_msg_ids.is_empty() {
            return Ok(out);
        }
        let Some(conn) = self.open_existing_content_conn()? else {
            return Ok(out);
        };
        for chunk in local_msg_ids.chunks(200) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT message_id, body_text, body_html FROM message_bodies WHERE message_id IN ({marks})"
            );
            let args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|id| i64::from(*id).into()).collect();
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| format!("查询正文内容失败: {e}"))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(|e| format!("读取正文内容失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析正文内容失败: {e}"))?;
            for (mid, text, html) in rows {
                out.insert(mid, (text, html));
            }
        }
        Ok(out)
    }

    /// 按持久化键精确查询单封邮件的回执处理状态。
    pub(crate) fn receipt_answer_for_key(
        &self,
        key: &str,
    ) -> Option<crate::receipt::ReceiptAnswer> {
        if key.trim().is_empty() {
            return None;
        }
        self.mail_conn
            .query_row(
                "SELECT state FROM receipt_answers WHERE message_key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|state| crate::receipt::ReceiptAnswer::parse(&state))
    }

    /// 全部回执处理状态（键见 [`crate::receipt::answer_key`]）。
    pub(crate) fn receipt_answers(&self) -> HashMap<String, crate::receipt::ReceiptAnswer> {
        let mut out: HashMap<String, crate::receipt::ReceiptAnswer> = HashMap::new();
        let Ok(mut stmt) = self
            .mail_conn
            .prepare("SELECT message_key, state FROM receipt_answers")
        else {
            return out;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) else {
            return out;
        };
        for (key, state) in rows.flatten() {
            if let Some(state) = crate::receipt::ReceiptAnswer::parse(&state) {
                out.insert(key, state);
            }
        }
        out
    }

    /// 记录一封邮件的回执处理结果：账号由账号库本身限定，键是稳定的 RFC Message-ID。
    pub(crate) fn set_receipt_answer(
        &mut self,
        key: &str,
        state: crate::receipt::ReceiptAnswer,
    ) -> Result<(), String> {
        if key.trim().is_empty() {
            return Err("缺少稳定邮件标识，无法记录回执状态".to_string());
        }
        self.mail_conn
            .execute(
                "
                INSERT INTO receipt_answers (message_key, state, at) VALUES (?1, ?2, ?3)
                ON CONFLICT(message_key) DO UPDATE SET
                    state = excluded.state,
                    at = excluded.at
                ",
                params![key, state.as_str(), chrono::Utc::now().timestamp()],
            )
            .map_err(|e| format!("保存回执处理状态失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn get_message_detail_ordered(
        &self,
        local_msg_id: u32,
        newest_first: bool,
    ) -> Result<Option<(MessageDetail, u32, bool)>, String> {
        let row = self
            .mail_conn
            .query_row(
                "
                SELECT m.id, m.folder_id, m.uid, m.message_id, m.sender, m.recipients,
                       m.subject, m.date_ts, m.date_display, m.body_loaded, m.flagged, f.path,
                       m.list_unsubscribe, m.list_unsubscribe_post, m.auth_results, m.cc,
                       m.receipt_request, m.sender_check, m.pgp_status
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE m.id = ?1
                ",
                params![local_msg_id],
                |row| {
                    let unsub: String = row.get(12)?;
                    let auth_results: String = row.get(14)?;
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, u32>(1)?,
                        row.get::<_, u32>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, i64>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, i32>(9)? != 0,
                        row.get::<_, i32>(10)? != 0,
                        row.get::<_, String>(11)?,
                        (!unsub.trim().is_empty()).then_some(unsub),
                        row.get::<_, i32>(13)? != 0,
                        (!auth_results.trim().is_empty()).then_some(auth_results),
                        row.get::<_, String>(15)?,
                        row.get::<_, String>(16)?,
                        row.get::<_, String>(17)?,
                        row.get::<_, String>(18)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| format!("查询邮件详情失败: {e}"))?;

        let Some((
            local_id,
            local_folder_id,
            uid,
            rfc_message_id,
            sender,
            recipients,
            subject,
            date_ts,
            date_display,
            body_loaded,
            flagged,
            folder_path,
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            cc,
            receipt_request,
            sender_check_raw,
            pgp_status_raw,
        )) = row
        else {
            return Ok(None);
        };

        let (body_text, body_html) = if body_loaded {
            let map = self.load_content_bodies_map(&[local_id])?;
            map.get(&local_id).cloned().unwrap_or_default()
        } else {
            (String::new(), None)
        };

        let attachments = self.list_attachments(local_id)?;
        let thread_messages = self
            .list_thread_messages(local_id, &subject, newest_first)
            .unwrap_or_default();
        let ext_id = self.encode(local_id)?;
        let ext_folder_id = self.encode(local_folder_id)?;
        let receipt = decode_receipt_request(&receipt_request);
        let receipt_answer = receipt.as_ref().and_then(|r| {
            let key_mid = if r.message_id.trim().is_empty() {
                rfc_message_id.as_str()
            } else {
                r.message_id.as_str()
            };
            self.receipt_answer_for_key(&crate::receipt::answer_key(key_mid, local_id))
        });
        let detail = MessageDetail {
            id: ext_id,
            account_id: self.account_id,
            folder_id: ext_folder_id,
            folder_path,
            uid,
            rfc_message_id,
            sender,
            recipients,
            cc,
            subject,
            date_ts,
            date_display,
            body_text,
            body_html,
            flagged,
            attachments,
            thread_messages,
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            receipt_answer,
            sender_check: decode_sender_check(&sender_check_raw),
            pgp_status: decode_pgp_status(&pgp_status_raw),
        };
        Ok(Some((detail, uid, body_loaded)))
    }

    fn resolve_folder_path_ci(&self, target_path: &str) -> Result<Option<String>, String> {
        let trimmed = target_path.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if let Some(exact) = self
            .mail_conn
            .query_row(
                "SELECT path FROM folders WHERE path = ?1 ORDER BY id ASC LIMIT 1",
                params![trimmed],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("按路径查找文件夹失败: {e}"))?
        {
            return Ok(Some(exact));
        }
        self.mail_conn
            .query_row(
                "SELECT path FROM folders WHERE LOWER(path) = LOWER(?1) ORDER BY id ASC LIMIT 1",
                params![trimmed],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("按路径查找文件夹失败: {e}"))
    }

    pub(crate) fn resolve_role_predicate(
        &self,
        role: FolderRoleKind,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<(String, Vec<rusqlite::types::Value>), String> {
        let configured = special.and_then(|sf| {
            let raw = match role {
                FolderRoleKind::Sent => sf.sent.trim(),
                FolderRoleKind::Drafts => sf.drafts.trim(),
                FolderRoleKind::Archive => sf.archive.trim(),
                FolderRoleKind::Trash => sf.trash.trim(),
                FolderRoleKind::Junk => sf.junk.trim(),
            };
            (!raw.is_empty()).then_some(raw)
        });
        if let Some(custom) = configured {
            if let Some(resolved) = self.resolve_folder_path_ci(custom)? {
                return Ok((
                    "(f.path = ?)".to_string(),
                    vec![rusqlite::types::Value::Text(resolved)],
                ));
            }
        }
        let fallback = match role {
            FolderRoleKind::Sent => SENT_FOLDER_MATCH,
            FolderRoleKind::Drafts => {
                "(f.name = '草稿' OR f.name = '草稿箱' OR UPPER(f.path) LIKE '%DRAFT%')"
            }
            FolderRoleKind::Archive => ARCHIVE_FOLDER_MATCH,
            FolderRoleKind::Trash => TRASH_FOLDER_MATCH,
            FolderRoleKind::Junk => JUNK_FOLDER_MATCH,
        };
        Ok((fallback.to_string(), Vec::new()))
    }

    pub(crate) fn find_role_folder_with_override(
        &self,
        configured_path: Option<&str>,
        fallback_predicate: &str,
    ) -> Result<Option<(u32, String)>, String> {
        if let Some(custom) = configured_path.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(resolved) = self.resolve_folder_path_ci(custom)? {
                if let Some(local_fid) = self
                    .mail_conn
                    .query_row(
                        "SELECT id FROM folders WHERE path = ?1 ORDER BY id ASC LIMIT 1",
                        params![resolved],
                        |row| row.get::<_, u32>(0),
                    )
                    .optional()
                    .map_err(|e| format!("按路径查找角色文件夹失败: {e}"))?
                {
                    return Ok(Some((self.encode(local_fid)?, resolved)));
                }
            }
        }
        self.find_role_folder(fallback_predicate)
    }

    pub(crate) fn find_role_folder(
        &self,
        predicate: &str,
    ) -> Result<Option<(u32, String)>, String> {
        let row = self
            .mail_conn
            .query_row(
                &format!(
                    "
                    SELECT f.id, f.path FROM folders f
                    WHERE {predicate}
                    ORDER BY f.id ASC LIMIT 1
                    "
                ),
                [],
                |row| Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| format!("查找角色文件夹失败: {e}"))?;
        match row {
            Some((local_fid, path)) => Ok(Some((self.encode(local_fid)?, path))),
            None => Ok(None),
        }
    }

    pub(crate) fn find_inbox_folder(&self) -> Result<Option<(u32, String)>, String> {
        self.find_role_folder("(UPPER(f.path) = 'INBOX' OR f.is_inbox = 1)")
    }

    pub(crate) fn find_sent_folder(
        &self,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<Option<(u32, String)>, String> {
        self.find_role_folder_with_override(special.map(|s| s.sent.as_str()), SENT_FOLDER_MATCH)
    }

    pub(crate) fn find_archive_folder(
        &self,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<Option<(u32, String)>, String> {
        self.find_role_folder_with_override(
            special.map(|s| s.archive.as_str()),
            ARCHIVE_FOLDER_MATCH,
        )
    }

    pub(crate) fn find_trash_folder(
        &self,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<Option<(u32, String)>, String> {
        self.find_role_folder_with_override(special.map(|s| s.trash.as_str()), TRASH_FOLDER_MATCH)
    }

    pub(crate) fn find_spam_folder(
        &self,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<Option<(u32, String)>, String> {
        self.find_role_folder_with_override(special.map(|s| s.junk.as_str()), SPAM_FOLDER_MATCH)
    }

    pub(crate) fn list_thread_messages(
        &self,
        local_anchor_id: u32,
        subject: &str,
        newest_first: bool,
    ) -> Result<Vec<ThreadMessage>, String> {
        struct RawRow {
            id: u32,
            folder_id: u32,
            folder_name: String,
            folder_path: String,
            uid: u32,
            rfc_message_id: String,
            in_reply_to: String,
            references_header: String,
            sender: String,
            recipients: String,
            cc: String,
            subject: String,
            date_ts: i64,
            date_display: String,
            body_loaded: bool,
            preview: String,
            unread: bool,
            flagged: bool,
            receipt_request: String,
            pgp_status: String,
        }

        let anchor_info: Option<(u32, String, String, String)> = if local_anchor_id != 0 {
            self.mail_conn
                .query_row(
                    "
                    SELECT folder_id, message_id, in_reply_to, references_header
                    FROM messages
                    WHERE id = ?1
                    ",
                    params![local_anchor_id],
                    |row| {
                        Ok((
                            row.get::<_, u32>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| format!("查询会话锚点邮件失败: {e}"))?
        } else {
            None
        };

        let anchor_folder_id = anchor_info.as_ref().map(|(fid, _, _, _)| *fid);
        let (seed_ids, anchor_has_reply_headers) = match anchor_info {
            Some((_, ref mid, ref irt, ref refs)) => collect_anchor_rfc_seeds(mid, irt, refs),
            None => (HashSet::new(), false),
        };

        let map_raw_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<RawRow> {
            Ok(RawRow {
                id: row.get(0)?,
                folder_id: row.get(1)?,
                folder_name: row.get(2)?,
                folder_path: row.get(3)?,
                uid: row.get(4)?,
                rfc_message_id: row.get(5)?,
                in_reply_to: row.get(6)?,
                references_header: row.get(7)?,
                sender: row.get(8)?,
                recipients: row.get(9)?,
                subject: row.get(10)?,
                date_ts: row.get(11)?,
                date_display: row.get(12)?,
                body_loaded: row.get::<_, i32>(13)? != 0,
                preview: row.get(14)?,
                unread: row.get::<_, i32>(15)? != 0,
                flagged: row.get::<_, i32>(16)? != 0,
                cc: row.get(17)?,
                receipt_request: row.get(18)?,
                pgp_status: row.get(19)?,
            })
        };

        let (matched_ids, _) =
            self.bfs_rfc_thread_ids(local_anchor_id, anchor_info.is_some(), seed_ids)?;

        let use_rfc =
            matched_ids.len() >= 2 || (anchor_has_reply_headers && !matched_ids.is_empty());

        let mut raw_rows: Vec<RawRow> = Vec::new();
        if use_rfc {
            let ids_vec: Vec<u32> = matched_ids.into_iter().collect();
            for chunk in ids_vec.chunks(200) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "
                    SELECT m.id, m.folder_id, f.name, f.path, m.uid, m.message_id,
                           m.in_reply_to, m.references_header, m.sender, m.recipients,
                           m.subject, m.date_ts, m.date_display, m.body_loaded,
                           m.preview, m.unread, m.flagged, m.cc, m.receipt_request, m.pgp_status
                    FROM messages m
                    JOIN folders f ON f.id = m.folder_id
                    WHERE m.id IN ({placeholders})
                    "
                );
                let args: Vec<rusqlite::types::Value> =
                    chunk.iter().map(|&id| i64::from(id).into()).collect();
                let mut stmt = self
                    .mail_conn
                    .prepare(&sql)
                    .map_err(|e| format!("准备 RFC 会话详情查询失败: {e}"))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(args.iter()), map_raw_row)
                    .map_err(|e| format!("读取 RFC 会话行失败: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("解析 RFC 会话行失败: {e}"))?;
                for row in rows {
                    let _ = (&row.in_reply_to, &row.references_header);
                    raw_rows.push(row);
                }
            }
        } else {
            let key = normalize_thread_subject(subject);
            if key.is_empty() {
                return Ok(Vec::new());
            }
            let order_sql = if newest_first {
                "m.date_ts DESC, m.uid DESC"
            } else {
                "m.date_ts ASC, m.uid ASC"
            };
            let mut stmt = self
                .mail_conn
                .prepare(&format!(
                    "
                    SELECT m.id, m.folder_id, f.name, f.path, m.uid, m.message_id,
                           m.in_reply_to, m.references_header, m.sender, m.recipients,
                           m.subject, m.date_ts, m.date_display, m.body_loaded,
                           m.preview, m.unread, m.flagged, m.cc, m.receipt_request, m.pgp_status
                    FROM messages m
                    JOIN folders f ON f.id = m.folder_id
                    WHERE m.thread_subject = ?1
                    ORDER BY {order_sql}
                    LIMIT {MAX_THREAD_SUBJECT_ROWS}
                    "
                ))
                .map_err(|e| format!("准备会话查询失败: {e}"))?;

            let rows = stmt
                .query_map(params![key], map_raw_row)
                .map_err(|e| format!("执行会话查询失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析会话结果失败: {e}"))?;

            for row in rows {
                let _ = (&row.in_reply_to, &row.references_header);
                raw_rows.push(row);
            }
            if local_anchor_id != 0 && !raw_rows.iter().any(|r| r.id == local_anchor_id) {
                if let Some(anchor_row) = self
                    .mail_conn
                    .query_row(
                        "
                        SELECT m.id, m.folder_id, f.name, f.path, m.uid, m.message_id,
                               m.in_reply_to, m.references_header, m.sender, m.recipients,
                               m.subject, m.date_ts, m.date_display, m.body_loaded,
                               m.preview, m.unread, m.flagged, m.cc, m.receipt_request, m.pgp_status
                        FROM messages m
                        JOIN folders f ON f.id = m.folder_id
                        WHERE m.id = ?1 AND m.thread_subject = ?2
                        ",
                        params![local_anchor_id, key],
                        map_raw_row,
                    )
                    .optional()
                    .map_err(|e| format!("补查会话锚点邮件失败: {e}"))?
                {
                    let _ = (&anchor_row.in_reply_to, &anchor_row.references_header);
                    raw_rows.push(anchor_row);
                }
            }
        }

        let anchor_in_trash_or_junk = anchor_folder_id
            .and_then(|fid| {
                raw_rows.iter().find(|r| r.folder_id == fid).map(|r| {
                    is_trash_folder(&r.folder_name, &r.folder_path)
                        || is_junk_folder(&r.folder_name, &r.folder_path)
                })
            })
            .unwrap_or(false);

        if !anchor_in_trash_or_junk {
            raw_rows.retain(|r| {
                (local_anchor_id != 0 && r.id == local_anchor_id)
                    || (!is_trash_folder(&r.folder_name, &r.folder_path)
                        && !is_junk_folder(&r.folder_name, &r.folder_path))
            });
        }

        let copy_priority = |r: &RawRow| -> u8 {
            if local_anchor_id != 0 && r.id == local_anchor_id {
                3
            } else if anchor_folder_id == Some(r.folder_id) {
                2
            } else if !is_trash_folder(&r.folder_name, &r.folder_path)
                && !is_junk_folder(&r.folder_name, &r.folder_path)
            {
                1
            } else {
                0
            }
        };

        let mut deduped: Vec<RawRow> = Vec::with_capacity(raw_rows.len());
        let mut by_key: HashMap<(String, String, i64), usize> = HashMap::new();
        for row in raw_rows {
            let norm_mid = extract_rfc_message_ids(&row.rfc_message_id)
                .into_iter()
                .next()
                .unwrap_or_default();
            if norm_mid.is_empty() {
                deduped.push(row);
                continue;
            }
            let key = (norm_mid, row.sender.clone(), row.date_ts);
            if let Some(&existing_idx) = by_key.get(&key) {
                if copy_priority(&row) > copy_priority(&deduped[existing_idx]) {
                    deduped[existing_idx] = row;
                }
            } else {
                let idx = deduped.len();
                deduped.push(row);
                by_key.insert(key, idx);
            }
        }

        if newest_first {
            deduped.sort_by(|a, b| {
                b.date_ts
                    .cmp(&a.date_ts)
                    .then_with(|| b.uid.cmp(&a.uid))
                    .then_with(|| b.id.cmp(&a.id))
            });
        } else {
            deduped.sort_by(|a, b| {
                a.date_ts
                    .cmp(&b.date_ts)
                    .then_with(|| a.uid.cmp(&b.uid))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        if deduped.len() > MAX_THREAD_MESSAGES {
            if local_anchor_id != 0 {
                if let Some(anchor_pos) = deduped.iter().position(|r| r.id == local_anchor_id) {
                    if anchor_pos >= MAX_THREAD_MESSAGES {
                        let anchor = deduped.remove(anchor_pos);
                        deduped.truncate(MAX_THREAD_MESSAGES - 1);
                        deduped.push(anchor);
                    } else {
                        deduped.truncate(MAX_THREAD_MESSAGES);
                    }
                } else {
                    deduped.truncate(MAX_THREAD_MESSAGES);
                }
            } else {
                deduped.truncate(MAX_THREAD_MESSAGES);
            }
        }

        let body_ids: Vec<u32> = deduped
            .iter()
            .filter(|r| r.body_loaded)
            .map(|r| r.id)
            .collect();
        let bodies_map = self.load_content_bodies_map(&body_ids)?;
        let msg_ids: Vec<u32> = deduped.iter().map(|r| r.id).collect();
        let mut attachments_map = self.list_attachments_for_messages(&msg_ids)?;
        let receipt_answers = if deduped.iter().any(|r| !r.receipt_request.trim().is_empty()) {
            self.receipt_answers()
        } else {
            HashMap::new()
        };

        let mut out = Vec::with_capacity(deduped.len());
        for row in deduped {
            let (body_text, body_html) = if row.body_loaded {
                bodies_map
                    .get(&row.id)
                    .cloned()
                    .unwrap_or_else(|| (row.preview.clone(), None))
            } else {
                (row.preview, None)
            };
            let attachments = attachments_map.remove(&row.id).unwrap_or_default();
            let receipt = decode_receipt_request(&row.receipt_request);
            let receipt_answer = receipt.as_ref().and_then(|r| {
                let key_mid = if r.message_id.trim().is_empty() {
                    row.rfc_message_id.as_str()
                } else {
                    r.message_id.as_str()
                };
                receipt_answers
                    .get(&crate::receipt::answer_key(key_mid, row.id))
                    .copied()
            });
            out.push(ThreadMessage {
                id: self.encode(row.id)?,
                rfc_message_id: row.rfc_message_id,
                subject: row.subject,
                sender: row.sender,
                recipients: row.recipients,
                cc: row.cc,
                date_ts: row.date_ts,
                date_display: row.date_display,
                body_text,
                body_html,
                body_loaded: row.body_loaded,
                unread: row.unread,
                flagged: row.flagged,
                attachments,
                uid: row.uid,
                folder_path: row.folder_path,
                receipt,
                receipt_answer,
                pgp_status: decode_pgp_status(&row.pgp_status),
            });
        }
        Ok(out)
    }

    fn list_attachments_for_messages(
        &self,
        local_msg_ids: &[u32],
    ) -> Result<HashMap<u32, Vec<AttachmentMeta>>, String> {
        let mut out: HashMap<u32, Vec<AttachmentMeta>> = HashMap::new();
        if local_msg_ids.is_empty() {
            return Ok(out);
        }
        for chunk in local_msg_ids.chunks(200) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "
                SELECT message_id, id, filename, mime_type, size_bytes, downloaded
                FROM attachments
                WHERE message_id IN ({marks})
                ORDER BY message_id ASC, id ASC
                "
            );
            let args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|&id| i64::from(id).into()).collect();
            let mut stmt = self
                .mail_conn
                .prepare(&sql)
                .map_err(|e| format!("批量查询附件列表失败: {e}"))?;
            let raw_rows = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, u32>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?.max(0) as usize,
                        row.get::<_, i32>(5)? != 0,
                    ))
                })
                .map_err(|e| format!("批量读取附件记录失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("批量解析附件记录失败: {e}"))?;
            for (local_msg_id, local_att_id, filename, mime_type, size_bytes, downloaded) in
                raw_rows
            {
                out.entry(local_msg_id).or_default().push(AttachmentMeta {
                    id: self.encode(local_att_id)?,
                    filename,
                    mime_type,
                    size_bytes,
                    downloaded,
                });
            }
        }
        Ok(out)
    }

    pub(crate) fn list_attachments(
        &self,
        local_msg_id: u32,
    ) -> Result<Vec<AttachmentMeta>, String> {
        let mut stmt = self
            .mail_conn
            .prepare(
                "
                SELECT id, filename, mime_type, size_bytes, downloaded
                FROM attachments
                WHERE message_id = ?1
                ORDER BY id ASC
                ",
            )
            .map_err(|e| format!("查询附件列表失败: {e}"))?;

        let raw_rows = stmt
            .query_map(params![local_msg_id], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?.max(0) as usize,
                    row.get::<_, i32>(4)? != 0,
                ))
            })
            .map_err(|e| format!("读取附件记录失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析附件记录失败: {e}"))?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for (local_att_id, filename, mime_type, size_bytes, downloaded) in raw_rows {
            out.push(AttachmentMeta {
                id: self.encode(local_att_id)?,
                filename,
                mime_type,
                size_bytes,
                downloaded,
            });
        }
        Ok(out)
    }

    pub(crate) fn store_message_body_with_html(
        &mut self,
        local_msg_id: u32,
        body_text: &str,
        body_html: Option<&str>,
        attachments: &[CachedAttachmentInput],
        meta: &MessageBodyMeta<'_>,
    ) -> Result<(), String> {
        let MessageBodyMeta {
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check,
            pgp_status,
        } = *meta;
        // Step 1: commit body into lazy content.db first so mail.db never flags body_loaded=1 before body is durable.
        {
            let content_conn = self
                .ensure_content_conn()?
                .ok_or_else(|| "无法以可写方式打开正文库".to_string())?;
            content_conn
                .execute(
                    "
                    INSERT INTO message_bodies (message_id, body_text, body_html)
                    VALUES (?1, ?2, ?3)
                    ON CONFLICT(message_id) DO UPDATE SET
                        body_text = excluded.body_text,
                        body_html = excluded.body_html
                    ",
                    params![local_msg_id, body_text, body_html],
                )
                .map_err(|e| format!("写入邮件正文库失败: {e}"))?;
        }

        // Step 2: update hot index metadata, FTS5 index, and sharded attachments in mail.db.
        // On FTS/B-tree corruption errors (`malformed` / `corrupt`), repair the FTS index and retry once.
        let now_ts = chrono::Utc::now().timestamp();
        let step2_err = match store_body_step2(
            &mut self.mail_conn,
            local_msg_id,
            body_text,
            attachments,
            self.attachments_dir.as_deref(),
            now_ts,
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check,
            pgp_status,
        ) {
            Ok(old_paths) => {
                delete_attachment_files(self.attachments_dir.as_deref(), &old_paths);
                return Ok(());
            }
            Err(e) => e,
        };

        if !step2_err.corrupt {
            return Err(step2_err.message);
        }

        eprintln!(
            "[account_db] mail.db FTS 索引损坏，尝试自动修复重建 (msg={}): {}",
            local_msg_id, step2_err.message
        );
        self.repair_mail_index_fts()?;

        match store_body_step2(
            &mut self.mail_conn,
            local_msg_id,
            body_text,
            attachments,
            self.attachments_dir.as_deref(),
            now_ts,
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check,
            pgp_status,
        ) {
            Ok(old_paths) => {
                delete_attachment_files(self.attachments_dir.as_deref(), &old_paths);
                Ok(())
            }
            Err(retry_err) => Err(format!(
                "提交正文缓存事务失败（自动修复后仍失败）: {}",
                retry_err.message
            )),
        }
    }

    /// 记录一封邮件的 OpenPGP 收件处理状态（`None` 语义用空 JSON / 不写实现）。
    pub(crate) fn store_message_pgp_status(
        &self,
        local_msg_id: u32,
        status: &crate::pgp::PgpInboundStatus,
    ) -> Result<(), String> {
        let json =
            serde_json::to_string(status).map_err(|e| format!("序列化 OpenPGP 状态失败: {e}"))?;
        self.mail_conn
            .execute(
                "UPDATE messages SET pgp_status = ?2 WHERE id = ?1",
                params![local_msg_id, json],
            )
            .map_err(|e| format!("保存 OpenPGP 状态失败: {e}"))?;
        Ok(())
    }

    /// Rebuild `messages_index_fts` (and repair B-tree indexes / `messages_fts` if needed)
    /// when SQLite reports FTS5 or index corruption on `mail.db`.
    fn repair_mail_index_fts(&mut self) -> Result<(), String> {
        // `messages_index_fts` uses `content=''` (contentless), so FTS5 `'rebuild'` is rejected
        // by SQLite; drop and recreate the virtual table and its delete trigger inside a
        // single transaction so a partial failure cannot leave triggers or tables missing.
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启重建 FTS 索引事务失败: {e}"))?;
        tx.execute_batch(
            "
            DROP TRIGGER IF EXISTS messages_index_ad;
            DROP TABLE IF EXISTS messages_index_fts;
            CREATE VIRTUAL TABLE IF NOT EXISTS messages_index_fts USING fts5(
                index_text,
                content='',
                contentless_delete=1,
                tokenize='unicode61 remove_diacritics 2'
            );
            CREATE TRIGGER IF NOT EXISTS messages_index_ad AFTER DELETE ON messages BEGIN
                DELETE FROM messages_index_fts WHERE rowid = old.id;
            END;
            ",
        )
        .map_err(|e| format!("重建正文 FTS5 表失败: {e}"))?;

        if let Err(err) = tx.execute_batch("REINDEX;") {
            if !is_sqlite_corruption_error(&err) {
                return Err(format!("整理账号索引库失败: {err}"));
            }
            // If `messages_fts` (header FTS) was also corrupted and blocked REINDEX, drop and rebuild it too.
            tx.execute_batch(
                "
                DROP TRIGGER IF EXISTS messages_ai;
                DROP TRIGGER IF EXISTS messages_ad;
                DROP TRIGGER IF EXISTS messages_au;
                DROP TABLE IF EXISTS messages_fts;
                CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                    subject,
                    sender,
                    recipients,
                    preview,
                    content='messages',
                    content_rowid='id',
                    tokenize='unicode61 remove_diacritics 2'
                );
                CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_fts(rowid, subject, sender, recipients, preview)
                    VALUES (new.id, new.subject, new.sender, new.recipients, new.preview);
                END;
                CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, subject, sender, recipients, preview)
                    VALUES ('delete', old.id, old.subject, old.sender, old.recipients, old.preview);
                END;
                CREATE TRIGGER IF NOT EXISTS messages_au
                AFTER UPDATE OF subject, sender, recipients, preview ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, subject, sender, recipients, preview)
                    VALUES ('delete', old.id, old.subject, old.sender, old.recipients, old.preview);
                    INSERT INTO messages_fts(rowid, subject, sender, recipients, preview)
                    VALUES (new.id, new.subject, new.sender, new.recipients, new.preview);
                END;
                REINDEX;
                INSERT INTO messages_fts(messages_fts) VALUES('rebuild');
                ",
            )
            .map_err(|e| format!("重建邮件头 FTS5 索引失败: {e}"))?;
        }

        // Repopulate `messages_index_fts` from header-indexed rows (`messages.index_text`,
        // restricted to `body_loaded = 0` so dirty rows cannot collide on `rowid`)
        // and stream cached cold bodies from `content.db` in batches by `message_id`.
        tx.execute(
            "INSERT INTO messages_index_fts(rowid, index_text)
             SELECT id, index_text FROM messages
             WHERE body_loaded = 0 AND index_text IS NOT NULL AND index_text != ''",
            [],
        )
        .map_err(|e| format!("回填搜索摘要索引失败: {e}"))?;
        if let Some(content_conn) = Self::open_existing_content_conn_from(
            self.dir.as_deref(),
            self.read_only,
            &self.content_conn,
        )? {
            let mut select_stmt = content_conn
                .prepare(
                    "SELECT message_id, body_text FROM message_bodies
                     WHERE message_id > ?1 AND body_text != ''
                     ORDER BY message_id ASC
                     LIMIT ?2",
                )
                .map_err(|e| format!("读取正文缓存以重建索引失败: {e}"))?;
            let mut ins = tx
                .prepare(
                    "INSERT INTO messages_index_fts(rowid, index_text)
                     SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM messages WHERE id = ?1 AND body_loaded = 1)",
                )
                .map_err(|e| format!("准备回填正文索引失败: {e}"))?;
            let mut last_msg_id: i64 = 0;
            const BODY_BACKFILL_BATCH: i64 = 200;
            loop {
                let batch: Vec<(i64, String)> = select_stmt
                    .query_map(params![last_msg_id, BODY_BACKFILL_BATCH], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| format!("遍历正文缓存以重建索引失败: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("解析正文缓存行失败: {e}"))?;
                if batch.is_empty() {
                    break;
                }
                last_msg_id = batch.last().expect("non-empty batch").0;
                for (msg_id, text) in batch {
                    ins.execute(params![msg_id, text])
                        .map_err(|e| format!("回填正文 FTS5 索引失败: {e}"))?;
                }
            }
        }
        tx.commit()
            .map_err(|e| format!("提交重建 FTS 索引事务失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn clear_message_bodies(&mut self) -> Result<usize, String> {
        let cleared: usize = self
            .mail_conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE body_loaded != 0 OR (index_text IS NOT NULL AND index_text != '')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n.max(0) as usize)
            .map_err(|e| format!("统计已缓存正文数失败: {e}"))?;

        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启正文缓存清理事务失败: {e}"))?;
        let old_paths = collect_attachment_paths(
            &tx,
            "SELECT storage_path FROM attachments WHERE storage_path != ''",
            [],
        )?;
        tx.execute(
            "UPDATE messages SET body_loaded = 0, body_cached_at = 0, index_text = NULL
             WHERE body_loaded != 0 OR index_text IS NOT NULL",
            [],
        )
        .map_err(|e| format!("清空邮件正文标记失败: {e}"))?;
        tx.execute(
            "INSERT INTO messages_index_fts(messages_index_fts) VALUES('delete-all')",
            [],
        )
        .map_err(|e| format!("清空正文 FTS5 索引失败: {e}"))?;
        tx.execute("DELETE FROM attachments", [])
            .map_err(|e| format!("清空附件缓存失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交正文缓存清理事务失败: {e}"))?;

        if let Some(content_conn) = self.open_existing_content_conn()? {
            let _ = content_conn.execute("DELETE FROM message_bodies", []);
            let _ = content_conn.execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
            );
        }
        delete_attachment_files(self.attachments_dir.as_deref(), &old_paths);
        let _ = self.mail_conn.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
        );
        Ok(cleared)
    }

    pub(crate) fn prune_expired_downloads(
        &mut self,
        keep_days: u32,
        now_ts: i64,
    ) -> Result<usize, String> {
        if keep_days == 0 {
            return Ok(0);
        }
        let cutoff = now_ts.saturating_sub(i64::from(keep_days) * 86_400);
        let (pruned, target_ids, old_paths) =
            match prune_expired_downloads_step(&mut self.mail_conn, cutoff) {
                Ok(res) => res,
                Err(err) if err.corrupt => {
                    eprintln!(
                        "[account_db] 清理过期缓存时 FTS 索引损坏，尝试自动修复重建: {}",
                        err.message
                    );
                    self.repair_mail_index_fts()?;
                    prune_expired_downloads_step(&mut self.mail_conn, cutoff).map_err(|retry| {
                        format!("清理过期缓存失败（自动修复后仍失败）: {}", retry.message)
                    })?
                }
                Err(err) => return Err(err.message),
            };

        self.delete_content_bodies_for_ids(&target_ids);
        delete_attachment_files(self.attachments_dir.as_deref(), &old_paths);
        if pruned > 0 || !old_paths.is_empty() {
            if let Ok(Some(content_conn)) = self.open_existing_content_conn() {
                let _ = content_conn.execute_batch(
                    "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
                );
            }
            let _ = self.mail_conn.execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
            );
        }
        Ok(pruned)
    }

    fn delete_content_bodies_for_ids(&self, local_msg_ids: &[u32]) {
        if local_msg_ids.is_empty() || self.read_only {
            return;
        }
        let Ok(Some(conn)) = self.open_existing_content_conn() else {
            return;
        };
        for chunk in local_msg_ids.chunks(200) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|id| i64::from(*id).into()).collect();
            let _ = conn.execute(
                &format!("DELETE FROM message_bodies WHERE message_id IN ({marks})"),
                rusqlite::params_from_iter(args.iter()),
            );
        }
    }

    pub(crate) fn get_message_remote_id(
        &self,
        local_msg_id: u32,
    ) -> Result<Option<String>, String> {
        self.mail_conn
            .query_row(
                "SELECT remote_id FROM messages WHERE id = ?1",
                params![local_msg_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map(|opt| opt.filter(|s| !s.is_empty()))
            .map_err(|e| format!("读取邮件远端 ID 失败: {e}"))
    }

    pub(crate) fn list_cached_attachments(
        &self,
        query: &str,
        fetch_limit: usize,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<Vec<CachedAttachment>, String> {
        let trimmed = query.trim();
        let (where_clause, pattern) = if trimmed.is_empty() {
            ("", String::new())
        } else {
            (
                "WHERE (a.filename LIKE ?1 ESCAPE '\\' OR m.sender LIKE ?1 ESCAPE '\\' OR m.subject LIKE ?1 ESCAPE '\\')",
                format!("%{}%", escape_like(trimmed)),
            )
        };
        let limit_param = if trimmed.is_empty() { "?1" } else { "?2" };
        let sql = format!(
            "
            SELECT a.id, a.message_id, a.filename, a.mime_type, a.size_bytes,
                   m.sender, m.subject, m.date_display, m.date_ts, a.downloaded,
                   f.path, f.name, f.is_inbox
            FROM attachments a
            JOIN messages m ON m.id = a.message_id
            JOIN folders f ON f.id = m.folder_id
            {where_clause}
            ORDER BY m.date_ts DESC, a.id ASC
            LIMIT {limit_param}
            "
        );
        let mut stmt = self
            .mail_conn
            .prepare(&sql)
            .map_err(|e| format!("准备附件总览查询失败: {e}"))?;
        let limit_val = fetch_limit as i64;
        let query_params: Vec<rusqlite::types::Value> = if trimmed.is_empty() {
            vec![limit_val.into()]
        } else {
            vec![pattern.into(), limit_val.into()]
        };
        let raw_rows = stmt
            .query_map(rusqlite::params_from_iter(query_params.iter()), |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?.max(0) as usize,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i32>(9)? != 0,
                    row.get::<_, String>(10)?,
                    row.get::<_, String>(11)?,
                    row.get::<_, i32>(12)? != 0,
                ))
            })
            .map_err(|e| format!("执行附件总览查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析附件总览结果失败: {e}"))?;

        let mut out = Vec::with_capacity(raw_rows.len());
        for (
            local_att_id,
            local_msg_id,
            filename,
            mime_type,
            size_bytes,
            sender,
            subject,
            date_display,
            date_ts,
            downloaded,
            folder_path,
            folder_name,
            is_inbox,
        ) in raw_rows
        {
            let folder_role =
                infer_folder_role_with_special(&folder_name, &folder_path, is_inbox, special);
            out.push(CachedAttachment {
                id: self.encode(local_att_id)?,
                message_id: self.encode(local_msg_id)?,
                account_id: self.account_id,
                filename,
                mime_type,
                size_bytes,
                sender,
                subject,
                date_display,
                date_ts,
                downloaded,
                folder_path,
                folder_role,
            });
        }
        Ok(out)
    }

    pub(crate) fn aggregate_contacts(
        &self,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<Arc<ContactAgg>, String> {
        let (sent_sql, sent_args) = self.resolve_role_predicate(FolderRoleKind::Sent, special)?;
        let sent_key = sent_args
            .first()
            .and_then(|v| match v {
                rusqlite::types::Value::Text(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let version: i64 = self
            .mail_conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .map_err(|e| format!("读取联系人缓存版本失败: {e}"))?;
        let changes = self.mail_conn.total_changes();
        if let Some((cached_ver, cached_changes, ref cached_sent_key, ref cached_agg)) =
            *self.contacts_cache.borrow()
        {
            if cached_ver == version && cached_changes == changes && cached_sent_key == &sent_key {
                return Ok(Arc::clone(cached_agg));
            }
        }

        let mut stmt = self
            .mail_conn
            .prepare(&format!(
                "
                SELECT m.sender, m.recipients,
                       CASE WHEN {sent_sql} THEN 1 ELSE 0 END AS is_sent,
                       COUNT(*) AS msg_cnt
                FROM messages m
                LEFT JOIN folders f ON f.id = m.folder_id
                GROUP BY m.sender, m.recipients, is_sent
                "
            ))
            .map_err(|e| format!("查询联系人来源失败: {e}"))?;
        let mut agg = ContactAgg::default();
        let mut rows = stmt
            .query(rusqlite::params_from_iter(sent_args.iter()))
            .map_err(|e| format!("读取联系人来源失败: {e}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("遍历联系人来源失败: {e}"))?
        {
            let sender = row
                .get_ref(0)
                .map_err(|e| format!("读取联系人发件人失败: {e}"))?
                .as_str()
                .map_err(|e| format!("解析联系人发件人失败: {e}"))?;
            let recipients = row
                .get_ref(1)
                .map_err(|e| format!("读取联系人收件人失败: {e}"))?
                .as_str()
                .map_err(|e| format!("解析联系人收件人失败: {e}"))?;
            let is_sent = row
                .get::<_, i64>(2)
                .map_err(|e| format!("解析联系人发件箱标记失败: {e}"))?
                != 0;
            let count = row
                .get::<_, i64>(3)
                .map_err(|e| format!("解析联系人计数失败: {e}"))?
                .max(0) as usize;
            agg.add_message_group(sender, recipients, is_sent, count);
        }
        drop(rows);
        drop(stmt);

        let arc = Arc::new(agg);
        let end_version: i64 = self
            .mail_conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .map_err(|e| format!("读取联系人缓存版本失败: {e}"))?;
        if end_version == version && self.mail_conn.total_changes() == changes {
            *self.contacts_cache.borrow_mut() =
                Some((version, changes, sent_key, Arc::clone(&arc)));
        }
        Ok(arc)
    }

    pub(crate) fn remove_message(&mut self, local_msg_id: u32) -> Result<Option<u32>, String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启邮件清理事务失败: {e}"))?;
        let local_folder_id: Option<u32> = tx
            .query_row(
                "SELECT folder_id FROM messages WHERE id = ?1",
                params![local_msg_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("查询邮件所在文件夹失败: {e}"))?;
        let Some(local_folder_id) = local_folder_id else {
            return Ok(None);
        };
        let old_paths = collect_attachment_paths(
            &tx,
            "SELECT storage_path FROM attachments WHERE message_id = ?1 AND storage_path != ''",
            params![local_msg_id],
        )?;
        tx.execute("DELETE FROM messages WHERE id = ?1", params![local_msg_id])
            .map_err(|e| format!("移除缓存邮件失败: {e}"))?;
        tx.execute(
            "
            UPDATE folders
            SET unread_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND unread = 1),
                total_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1)
            WHERE id = ?1
            ",
            params![local_folder_id],
        )
        .map_err(|e| format!("更新文件夹计数失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交邮件清理事务失败: {e}"))?;

        self.delete_content_bodies_for_ids(&[local_msg_id]);
        delete_attachment_files(self.attachments_dir.as_deref(), &old_paths);
        Ok(Some(self.encode(local_folder_id)?))
    }

    pub(crate) fn get_attachment_record(
        &self,
        local_att_id: u32,
    ) -> Result<Option<AttachmentRecord>, String> {
        let row = self
            .mail_conn
            .query_row(
                "
                SELECT a.message_id, f.path, m.uid, m.remote_id,
                       a.filename, a.mime_type, a.size_bytes, a.content,
                       a.storage_path, a.downloaded, a.remote_part, a.transfer_encoding
                FROM attachments a
                JOIN messages m ON m.id = a.message_id
                JOIN folders f ON f.id = m.folder_id
                WHERE a.id = ?1
                ",
                params![local_att_id],
                |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, u32>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?.max(0) as usize,
                        row.get::<_, Vec<u8>>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, i32>(9)? != 0,
                        row.get::<_, String>(10)?,
                        row.get::<_, String>(11)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| format!("读取附件记录失败: {e}"))?;

        let Some((
            local_msg_id,
            folder_path,
            uid,
            remote_msg_id,
            filename,
            mime_type,
            size_bytes,
            content,
            storage_path,
            downloaded,
            remote_part,
            transfer_encoding,
        )) = row
        else {
            return Ok(None);
        };

        let ext_msg_id = self.encode(local_msg_id)?;

        if downloaded {
            if !storage_path.is_empty() {
                if let (Some(dir), Some(resolved)) = (
                    self.attachments_dir.as_deref(),
                    resolve_attachment_disk_path(self.attachments_dir.as_deref(), &storage_path),
                ) {
                    let _ = dir;
                    if let Ok(bytes) = std::fs::read(resolved) {
                        return Ok(Some(AttachmentRecord::Local {
                            message_id: ext_msg_id,
                            filename,
                            mime_type,
                            bytes,
                        }));
                    }
                }
            } else {
                return Ok(Some(AttachmentRecord::Local {
                    message_id: ext_msg_id,
                    filename,
                    mime_type,
                    bytes: content,
                }));
            }
        }

        Ok(Some(AttachmentRecord::PendingRemote {
            message_id: ext_msg_id,
            account_id: self.account_id,
            folder_path,
            uid,
            remote_msg_id,
            filename,
            mime_type,
            size_bytes,
            remote_part,
            transfer_encoding,
        }))
    }

    pub(crate) fn store_downloaded_attachment_bytes(
        &mut self,
        local_att_id: u32,
        bytes: &[u8],
    ) -> Result<usize, String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启附件落盘事务失败: {e}"))?;
        let old_path: Option<String> = tx
            .query_row(
                "SELECT storage_path FROM attachments WHERE id = ?1",
                params![local_att_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("查询目标附件失败: {e}"))?;
        let Some(old_path) = old_path else {
            return Err("目标附件记录不存在".to_string());
        };

        let mut new_path = String::new();
        let blob: &[u8] = if let Some(dir) = self.attachments_dir.as_deref() {
            new_path = write_attachment_file(dir, local_att_id, bytes)?;
            &[]
        } else {
            bytes
        };

        if let Err(err) = tx.execute(
            "
            UPDATE attachments
            SET size_bytes = ?1,
                content = ?2,
                storage_path = ?3,
                downloaded = 1
            WHERE id = ?4
            ",
            params![bytes.len() as i64, blob, new_path, local_att_id],
        ) {
            if !new_path.is_empty() && new_path != old_path {
                delete_attachment_files(self.attachments_dir.as_deref(), &[new_path]);
            }
            return Err(format!("更新已下载附件状态失败: {err}"));
        }

        if let Err(err) = tx.commit() {
            if !new_path.is_empty() && new_path != old_path {
                delete_attachment_files(self.attachments_dir.as_deref(), &[new_path]);
            }
            return Err(format!("提交附件落盘事务失败: {err}"));
        }

        if !old_path.is_empty() && old_path != new_path {
            delete_attachment_files(self.attachments_dir.as_deref(), &[old_path]);
        }
        Ok(bytes.len())
    }

    pub(crate) fn list_message_attachment_ids(
        &self,
        local_msg_id: u32,
    ) -> Result<Vec<u32>, String> {
        let mut stmt = self
            .mail_conn
            .prepare("SELECT id FROM attachments WHERE message_id = ?1 ORDER BY id ASC")
            .map_err(|e| format!("查询邮件附件 ID 列表失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_msg_id], |row| row.get::<_, u32>(0))
            .map_err(|e| format!("读取邮件附件 ID 列表失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析邮件附件 ID 列表失败: {e}"))?;
        let mut out = Vec::with_capacity(rows.len());
        for local_id in rows {
            out.push(self.encode(local_id)?);
        }
        Ok(out)
    }

    pub(crate) fn get_attachment_bytes(
        &self,
        local_att_id: u32,
    ) -> Result<Option<(String, String, Vec<u8>)>, String> {
        match self.get_attachment_record(local_att_id)? {
            Some(AttachmentRecord::Local {
                filename,
                mime_type,
                bytes,
                ..
            }) => Ok(Some((filename, mime_type, bytes))),
            _ => Ok(None),
        }
    }

    pub(crate) fn get_message_location(
        &self,
        local_msg_id: u32,
    ) -> Result<Option<(String, u32)>, String> {
        self.mail_conn
            .query_row(
                "SELECT f.path, m.uid FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.id = ?1",
                params![local_msg_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?)),
            )
            .optional()
            .map_err(|e| format!("查询邮件位置失败: {e}"))
    }

    pub(crate) fn delete_attachment_and_update_uid(
        &mut self,
        local_msg_id: u32,
        local_att_id: u32,
        new_uid: Option<u32>,
    ) -> Result<Vec<AttachmentMeta>, String> {
        if self.read_only {
            return Err("只读缓存连接不允许删除附件缓存".to_string());
        }
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启删除本地附件事务失败: {e}"))?;
        let old_paths = collect_attachment_paths(
            &tx,
            "SELECT storage_path FROM attachments WHERE id = ?1 AND message_id = ?2 AND storage_path != ''",
            params![local_att_id, local_msg_id],
        )?;
        tx.execute(
            "DELETE FROM attachments WHERE id = ?1 AND message_id = ?2",
            params![local_att_id, local_msg_id],
        )
        .map_err(|e| format!("删除本地附件缓存失败: {e}"))?;
        let remaining_count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM attachments WHERE message_id = ?1",
                params![local_msg_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let has_att = if remaining_count == 0 { 0i64 } else { 1i64 };
        if let Some(uid) = new_uid {
            tx.execute(
                "UPDATE messages SET has_attachment = ?1, uid = ?2 WHERE id = ?3",
                params![has_att, uid, local_msg_id],
            )
            .map_err(|e| format!("更新邮件附件状态失败: {e}"))?;
        } else {
            tx.execute(
                "UPDATE messages SET has_attachment = ?1 WHERE id = ?2",
                params![has_att, local_msg_id],
            )
            .map_err(|e| format!("更新邮件附件状态失败: {e}"))?;
        }
        tx.commit()
            .map_err(|e| format!("提交删除本地附件事务失败: {e}"))?;
        delete_attachment_files(self.attachments_dir.as_deref(), &old_paths);
        self.list_attachments(local_msg_id)
    }

    pub(crate) fn export_message_attachments(
        &self,
        local_msg_id: u32,
        dest_dir: &Path,
    ) -> Result<Vec<PathBuf>, String> {
        let meta_rows: Vec<(u32, String, String)> = {
            let mut stmt = self
                .mail_conn
                .prepare(
                    "SELECT id, filename, storage_path
                     FROM attachments
                     WHERE message_id = ?1 AND downloaded != 0
                     ORDER BY id ASC",
                )
                .map_err(|e| format!("查询邮件附件列表失败: {e}"))?;
            let collected = stmt
                .query_map(params![local_msg_id], |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| format!("读取邮件附件列表失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析邮件附件列表失败: {e}"))?;
            collected
        };

        if meta_rows.is_empty() {
            return Ok(Vec::new());
        }

        let mut dir_created = false;
        let mut used_names: HashSet<String> = HashSet::new();
        let mut exported = Vec::with_capacity(meta_rows.len());
        let mut blob_stmt = self
            .mail_conn
            .prepare_cached("SELECT content FROM attachments WHERE id = ?1")
            .map_err(|e| format!("准备读取内联附件语句失败: {e}"))?;

        for (local_att_id, raw_name, storage_path) in meta_rows {
            if !storage_path.is_empty() {
                let Some(resolved) =
                    resolve_attachment_disk_path(self.attachments_dir.as_deref(), &storage_path)
                else {
                    continue;
                };
                let mut src_file = match std::fs::File::open(&resolved) {
                    Ok(f) => f,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(format!(
                            "读取缓存附件文件失败 ({}): {e}",
                            resolved.display()
                        ));
                    }
                };
                if !dir_created {
                    std::fs::create_dir_all(dest_dir).map_err(|e| {
                        format!("创建转发附件临时目录失败 ({}): {e}", dest_dir.display())
                    })?;
                    dir_created = true;
                }
                let safe = sanitize_attachment_filename(&raw_name);
                let unique = deduplicate_filename(&safe, &mut used_names);
                let path = dest_dir.join(unique);
                super::write_exported_attachment_from_reader(&path, &mut src_file)
                    .map_err(|e| format!("写入转发附件失败 ({}): {e}", path.display()))?;
                exported.push(path);
            } else {
                let bytes: Vec<u8> = match blob_stmt
                    .query_row(params![local_att_id], |row| row.get(0))
                    .optional()
                    .map_err(|e| format!("读取内联附件数据失败: {e}"))?
                {
                    Some(b) => b,
                    None => continue,
                };
                if !dir_created {
                    std::fs::create_dir_all(dest_dir).map_err(|e| {
                        format!("创建转发附件临时目录失败 ({}): {e}", dest_dir.display())
                    })?;
                    dir_created = true;
                }
                let safe = sanitize_attachment_filename(&raw_name);
                let unique = deduplicate_filename(&safe, &mut used_names);
                let path = dest_dir.join(unique);
                super::write_exported_attachment(&path, &bytes)
                    .map_err(|e| format!("写入转发附件失败 ({}): {e}", path.display()))?;
                exported.push(path);
            }
        }
        Ok(exported)
    }

    pub(crate) fn set_message_seen(&mut self, local_msg_id: u32, seen: bool) -> Result<(), String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启已读状态事务失败: {e}"))?;
        let folder_id: Option<u32> = tx
            .query_row(
                "SELECT folder_id FROM messages WHERE id = ?1",
                params![local_msg_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("查询邮件所在文件夹失败: {e}"))?;
        let Some(folder_id) = folder_id else {
            return Ok(());
        };
        tx.execute(
            "UPDATE messages SET unread = ?1 WHERE id = ?2",
            params![(!seen) as i32, local_msg_id],
        )
        .map_err(|e| format!("更新已读状态失败: {e}"))?;
        tx.execute(
            "
            UPDATE folders
            SET unread_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND unread = 1)
            WHERE id = ?1
            ",
            params![folder_id],
        )
        .map_err(|e| format!("更新文件夹未读数失败: {e}"))?;
        tx.commit().map_err(|e| format!("提交已读状态失败: {e}"))
    }

    pub(crate) fn set_folder_all_seen(&mut self, local_folder_id: u32) -> Result<(), String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启批量已读事务失败: {e}"))?;
        tx.execute(
            "UPDATE messages SET unread = 0 WHERE folder_id = ?1",
            params![local_folder_id],
        )
        .map_err(|e| format!("批量更新已读状态失败: {e}"))?;
        tx.execute(
            "
            UPDATE folders
            SET unread_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND unread = 1)
            WHERE id = ?1
            ",
            params![local_folder_id],
        )
        .map_err(|e| format!("更新文件夹未读数失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交批量已读事务失败: {e}"))
    }

    pub(crate) fn clear_folder(&mut self, local_folder_id: u32) -> Result<(), String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启清空文件夹事务失败: {e}"))?;
        let deleted_msg_ids: Vec<u32> = {
            let mut stmt = tx
                .prepare("SELECT id FROM messages WHERE folder_id = ?1")
                .map_err(|e| format!("查询待清空邮件失败: {e}"))?;
            let collected = stmt
                .query_map(params![local_folder_id], |r| r.get::<_, u32>(0))
                .map_err(|e| format!("遍历待清空邮件失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("收集待清空邮件失败: {e}"))?;
            collected
        };
        let old_paths = collect_attachment_paths(
            &tx,
            "SELECT a.storage_path FROM attachments a
             JOIN messages m ON m.id = a.message_id
             WHERE m.folder_id = ?1 AND a.storage_path != ''",
            params![local_folder_id],
        )?;
        tx.execute(
            "DELETE FROM messages WHERE folder_id = ?1",
            params![local_folder_id],
        )
        .map_err(|e| format!("清空文件夹缓存失败: {e}"))?;
        tx.execute(
            "
            UPDATE folders
            SET unread_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND unread = 1),
                total_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1)
            WHERE id = ?1
            ",
            params![local_folder_id],
        )
        .map_err(|e| format!("更新文件夹计数失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交清空文件夹事务失败: {e}"))?;

        self.delete_content_bodies_for_ids(&deleted_msg_ids);
        delete_attachment_files(self.attachments_dir.as_deref(), &old_paths);
        Ok(())
    }

    pub(crate) fn folder_unread_remote_ids(
        &self,
        local_folder_id: u32,
    ) -> Result<Vec<(u32, String)>, String> {
        let mut stmt = self
            .mail_conn
            .prepare(
                "
                SELECT id, remote_id
                FROM messages
                WHERE folder_id = ?1 AND unread = 1 AND remote_id != ''
                ORDER BY id ASC
                ",
            )
            .map_err(|e| format!("查询文件夹未读邮件失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_folder_id], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("读取文件夹未读邮件失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析文件夹未读邮件失败: {e}"))?;
        let mut out = Vec::with_capacity(rows.len());
        for (local_id, remote_id) in rows {
            out.push((self.encode(local_id)?, remote_id));
        }
        Ok(out)
    }

    pub(crate) fn set_message_flagged(
        &mut self,
        local_msg_id: u32,
        flagged: bool,
    ) -> Result<(), String> {
        self.mail_conn
            .execute(
                "UPDATE messages SET flagged = ?1 WHERE id = ?2",
                params![flagged as i32, local_msg_id],
            )
            .map_err(|e| format!("更新星标状态失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn list_thread_summaries(
        &self,
        local_head_id: u32,
        subject: &str,
    ) -> Result<Vec<MessageSummary>, String> {
        let thread = self.list_thread_messages(local_head_id, subject, true)?;
        let mut local_ids: Vec<u32> = Vec::new();
        for m in thread {
            if let Some((_, lid)) = decode_scoped_id(m.id) {
                if lid != local_head_id {
                    local_ids.push(lid);
                }
            }
        }
        if local_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; local_ids.len()].join(", ");
        let args: Vec<rusqlite::types::Value> =
            local_ids.iter().map(|&id| i64::from(id).into()).collect();
        let mut stmt = self
            .mail_conn
            .prepare(&format!(
                "
                SELECT m.id, m.folder_id, f.path, m.uid, m.sender, m.subject,
                       m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                       m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE m.id IN ({placeholders})
                ORDER BY m.date_ts DESC, m.uid DESC, m.id DESC
                "
            ))
            .map_err(|e| format!("准备会话子邮件查询失败: {e}"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                self.map_local_summary_row(row)
            })
            .map_err(|e| format!("执行会话子邮件查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析会话子邮件失败: {e}"))?;
        Ok(rows)
    }

    pub(crate) fn set_message_tags(
        &mut self,
        local_msg_id: u32,
        tags: &[String],
    ) -> Result<(), String> {
        let joined = tags
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        self.mail_conn
            .execute(
                "UPDATE messages SET tags = ?1 WHERE id = ?2",
                params![joined, local_msg_id],
            )
            .map_err(|e| format!("更新邮件标签失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn record_pending_tag_transfer(
        &mut self,
        dest_folder_path: &str,
        rfc_message_id: &str,
        tags_raw: &str,
    ) -> Result<(), String> {
        let now_ts = chrono::Utc::now().timestamp().max(1);
        self.record_pending_tag_transfer_at(dest_folder_path, rfc_message_id, tags_raw, now_ts)
    }

    pub(crate) fn record_pending_tag_transfer_at(
        &mut self,
        dest_folder_path: &str,
        rfc_message_id: &str,
        tags_raw: &str,
        now_ts: i64,
    ) -> Result<(), String> {
        let now_ts = now_ts.max(1);
        self.cleanup_expired_pending_tag_transfers_at(now_ts)?;

        let dest = dest_folder_path.trim();
        let Some(norm_mid) = normalize_pending_rfc_id(rfc_message_id) else {
            return Ok(());
        };
        let cleaned_tags = merge_tags_csv("", tags_raw);
        if dest.is_empty() || cleaned_tags.is_empty() {
            return Ok(());
        }
        self.mail_conn
            .execute(
                "
                INSERT INTO pending_tag_transfers (dest_folder_path, rfc_message_id, tags, created_at)
                VALUES (?1, ?2, ?3, ?4)
                ",
                params![dest, norm_mid, cleaned_tags, now_ts],
            )
            .map_err(|e| format!("暂存移动邮件标签失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn record_pending_tag_transfer_from_message(
        &mut self,
        local_msg_id: u32,
        dest_folder_path: &str,
    ) -> Result<(), String> {
        let row: Option<(String, String)> = self
            .mail_conn
            .query_row(
                "SELECT message_id, tags FROM messages WHERE id = ?1",
                params![local_msg_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("读取待迁移邮件标签失败: {e}"))?;
        let Some((rfc_mid, tags)) = row else {
            return Ok(());
        };
        if rfc_mid.trim().is_empty() || tags.trim().is_empty() {
            return Ok(());
        }
        self.record_pending_tag_transfer(dest_folder_path, &rfc_mid, &tags)
    }

    pub(crate) fn cleanup_expired_pending_tag_transfers_at(
        &mut self,
        now_ts: i64,
    ) -> Result<usize, String> {
        let expired_before = now_ts.max(1) - PENDING_TAG_TRANSFER_TTL_SECS;
        self.mail_conn
            .execute(
                "DELETE FROM pending_tag_transfers WHERE created_at <= ?1",
                params![expired_before],
            )
            .map_err(|e| format!("清理过期标签迁移暂存失败: {e}"))
    }

    pub(crate) fn rename_message_tag(
        &mut self,
        old_name: &str,
        new_name: &str,
    ) -> Result<usize, String> {
        let old_clean = old_name.trim();
        let new_clean = new_name.trim();
        if old_clean.is_empty() || new_clean.is_empty() {
            return Ok(0);
        }
        self.rewrite_message_tags_in_tx(old_clean, Some(new_clean), "重命名邮件标签")
    }

    pub(crate) fn remove_message_tag(&mut self, tag_name: &str) -> Result<usize, String> {
        let clean_name = tag_name.trim();
        if clean_name.is_empty() {
            return Ok(0);
        }
        self.rewrite_message_tags_in_tx(clean_name, None, "清理已删除邮件标签")
    }

    fn rewrite_message_tags_in_tx(
        &mut self,
        target_name: &str,
        replacement: Option<&str>,
        op_label: &str,
    ) -> Result<usize, String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启{op_label}事务失败: {e}"))?;
        let updates: Vec<(i64, String)> = {
            let mut stmt = tx
                .prepare("SELECT id, tags FROM messages WHERE tags != ''")
                .map_err(|e| format!("准备{op_label}查询失败: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| format!("执行{op_label}查询失败: {e}"))?;
            let mut pending = Vec::new();
            for row in rows {
                let (id, raw_tags) = row.map_err(|e| format!("读取{op_label}行失败: {e}"))?;
                let next_tags = rewrite_tags_csv(&raw_tags, target_name, replacement);
                if next_tags != raw_tags {
                    pending.push((id, next_tags));
                }
            }
            pending
        };
        let mut updated = 0usize;
        if !updates.is_empty() {
            let mut update_stmt = tx
                .prepare("UPDATE messages SET tags = ?1 WHERE id = ?2")
                .map_err(|e| format!("准备{op_label}更新失败: {e}"))?;
            for (id, next_tags) in updates {
                update_stmt
                    .execute(params![next_tags, id])
                    .map_err(|e| format!("执行{op_label}更新失败: {e}"))?;
                updated += 1;
            }
        }
        tx.commit()
            .map_err(|e| format!("提交{op_label}事务失败: {e}"))?;
        Ok(updated)
    }

    pub(crate) fn snooze_message(
        &mut self,
        local_msg_id: u32,
        until_ts: i64,
    ) -> Result<(), String> {
        self.mail_conn
            .execute(
                "UPDATE messages SET snoozed_until_ts = ?1 WHERE id = ?2",
                params![until_ts, local_msg_id],
            )
            .map_err(|e| format!("更新稍后提醒失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn wake_due_snoozed(
        &mut self,
        now_ts: i64,
    ) -> Result<Vec<(u32, u32, String)>, String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启唤醒稍后提醒事务失败: {e}"))?;
        let due_raw: Vec<(u32, u32, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, folder_id, subject FROM messages
                     WHERE snoozed_until_ts > 0 AND snoozed_until_ts <= ?1",
                )
                .map_err(|e| format!("查询到期稍后提醒失败: {e}"))?;
            let rows = stmt
                .query_map(params![now_ts], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(|e| format!("读取到期稍后提醒失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析到期稍后提醒失败: {e}"))?;
            rows
        };
        if !due_raw.is_empty() {
            tx.execute(
                "UPDATE messages SET snoozed_until_ts = 0, unread = 1
                 WHERE snoozed_until_ts > 0 AND snoozed_until_ts <= ?1",
                params![now_ts],
            )
            .map_err(|e| format!("唤醒稍后提醒邮件失败: {e}"))?;

            let mut affected_folders: Vec<u32> = due_raw.iter().map(|(_, fid, _)| *fid).collect();
            affected_folders.sort_unstable();
            affected_folders.dedup();
            let mut upd_folder = tx
                .prepare(
                    "
                    UPDATE folders
                    SET unread_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND unread = 1)
                    WHERE id = ?1
                    ",
                )
                .map_err(|e| format!("准备更新唤醒文件夹未读数失败: {e}"))?;
            for folder_id in affected_folders {
                upd_folder
                    .execute(params![folder_id])
                    .map_err(|e| format!("更新唤醒文件夹未读数失败: {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("提交唤醒稍后提醒事务失败: {e}"))?;
        let mut out = Vec::with_capacity(due_raw.len());
        for (local_id, _, subject) in due_raw {
            out.push((self.encode(local_id)?, self.account_id, subject));
        }
        Ok(out)
    }

    pub(crate) fn copy_message_within_same_account(
        &mut self,
        local_msg_id: u32,
        target_folder_path: &str,
    ) -> Result<(), String> {
        let src_body = self
            .load_content_bodies_map(&[local_msg_id])?
            .remove(&local_msg_id);
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启复制邮件事务失败: {e}"))?;
        let target_folder_id: u32 = tx
            .query_row(
                "SELECT id FROM folders WHERE path = ?1",
                params![target_folder_path],
                |row| row.get(0),
            )
            .map_err(|e| format!("未找到目标文件夹 {target_folder_path}: {e}"))?;
        let next_uid: u32 = tx
            .query_row(
                "SELECT COALESCE(MAX(uid), 0) + 1 FROM messages WHERE folder_id = ?1",
                params![target_folder_id],
                |row| row.get(0),
            )
            .unwrap_or(1);
        let entered_at = chrono::Utc::now().timestamp().max(1);
        let inserted = tx
            .execute(
                "
                INSERT INTO messages (
                    folder_id, uid, remote_id, message_id, in_reply_to, references_header,
                    sender, recipients, cc, subject, thread_subject, preview, date_ts, date_display,
                    unread, flagged, has_attachment, body_loaded, body_cached_at, index_text,
                    list_unsubscribe, list_unsubscribe_post, auth_results,
                    importance, tags, answered, forwarded, snoozed_until_ts, entered_folder_at
                )
                SELECT
                    ?1, ?2, '', message_id, in_reply_to, references_header,
                    sender, recipients, cc, subject, thread_subject, preview, date_ts, date_display,
                    unread, flagged, has_attachment, 0, 0, index_text,
                    list_unsubscribe, list_unsubscribe_post, auth_results,
                    importance, tags, answered, forwarded, snoozed_until_ts, ?4
                FROM messages
                WHERE id = ?3
                ",
                params![target_folder_id, next_uid, local_msg_id, entered_at],
            )
            .map_err(|e| format!("复制邮件到本地缓存失败: {e}"))?;

        let new_local_id = if inserted > 0 {
            let new_row_id = u32::try_from(tx.last_insert_rowid())
                .map_err(|_| "复制邮件行 ID 超出范围".to_string())?;
            let (msg_id, irt, refs, index_text): (String, String, String, Option<String>) = tx
                .query_row(
                    "SELECT message_id, in_reply_to, references_header, index_text FROM messages WHERE id = ?1",
                    params![new_row_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .map_err(|e| format!("读取复制邮件索引失败: {e}"))?;
            sync_message_rfc_refs(&tx, new_row_id, &msg_id, &irt, &refs)?;
            if src_body.is_none() {
                if let Some(txt) = index_text.filter(|s| !s.is_empty()) {
                    tx.execute(
                        "DELETE FROM messages_index_fts WHERE rowid = ?1",
                        params![new_row_id],
                    )
                    .map_err(|e| format!("清理复制邮件搜索索引失败: {e}"))?;
                    tx.execute(
                        "INSERT INTO messages_index_fts(rowid, index_text) VALUES (?1, ?2)",
                        params![new_row_id, txt],
                    )
                    .map_err(|e| format!("写入复制邮件搜索索引失败: {e}"))?;
                }
            }
            tx.execute(
                "
                UPDATE folders
                SET unread_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND unread = 1),
                    total_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1)
                WHERE id = ?1
                ",
                params![target_folder_id],
            )
            .map_err(|e| format!("更新目标文件夹计数失败: {e}"))?;
            Some(new_row_id)
        } else {
            None
        };
        tx.commit()
            .map_err(|e| format!("提交复制邮件事务失败: {e}"))?;

        if let (Some(new_id), Some((text, html))) = (new_local_id, src_body) {
            {
                let content_conn = self
                    .ensure_content_conn()?
                    .ok_or_else(|| "无法以可写方式打开正文库".to_string())?;
                content_conn
                    .execute(
                        "
                        INSERT INTO message_bodies (message_id, body_text, body_html)
                        VALUES (?1, ?2, ?3)
                        ON CONFLICT(message_id) DO UPDATE SET
                            body_text = excluded.body_text,
                            body_html = excluded.body_html
                        ",
                        params![new_id, text, html],
                    )
                    .map_err(|e| format!("写入复制邮件正文库失败: {e}"))?;
            }
            let tx2 = self
                .mail_conn
                .transaction()
                .map_err(|e| format!("开启更新复制邮件正文标记事务失败: {e}"))?;
            tx2.execute(
                "UPDATE messages SET body_loaded = 1, body_cached_at = ?1, index_text = NULL WHERE id = ?2",
                params![entered_at, new_id],
            )
            .map_err(|e| format!("更新复制邮件正文标记失败: {e}"))?;
            tx2.execute(
                "DELETE FROM messages_index_fts WHERE rowid = ?1",
                params![new_id],
            )
            .map_err(|e| format!("清理复制邮件旧 FTS5 索引失败: {e}"))?;
            if !text.is_empty() {
                tx2.execute(
                    "INSERT INTO messages_index_fts(rowid, index_text) VALUES (?1, ?2)",
                    params![new_id, text],
                )
                .map_err(|e| format!("写入复制邮件正文 FTS5 索引失败: {e}"))?;
            }
            tx2.commit()
                .map_err(|e| format!("提交复制邮件正文标记事务失败: {e}"))?;
        }
        Ok(())
    }

    pub(crate) fn export_message_for_cross_account_copy(
        &self,
        local_msg_id: u32,
    ) -> Result<Option<CopiedMessagePayload>, String> {
        let row = self
            .mail_conn
            .query_row(
                "
                SELECT message_id, in_reply_to, references_header, sender, recipients, cc,
                       subject, thread_subject, preview, date_ts, date_display,
                       unread, flagged, has_attachment, body_loaded, body_cached_at, index_text,
                       list_unsubscribe, list_unsubscribe_post, auth_results,
                       importance, tags, answered, forwarded, snoozed_until_ts
                FROM messages WHERE id = ?1
                ",
                params![local_msg_id],
                |r| {
                    Ok(CopiedMessagePayload {
                        message_id: r.get(0)?,
                        in_reply_to: r.get(1)?,
                        references_header: r.get(2)?,
                        sender: r.get(3)?,
                        recipients: r.get(4)?,
                        cc: r.get(5)?,
                        subject: r.get(6)?,
                        thread_subject: r.get(7)?,
                        preview: r.get(8)?,
                        date_ts: r.get(9)?,
                        date_display: r.get(10)?,
                        unread: r.get(11)?,
                        flagged: r.get(12)?,
                        has_attachment: r.get(13)?,
                        body_loaded: r.get(14)?,
                        body_cached_at: r.get(15)?,
                        index_text: r.get(16)?,
                        list_unsubscribe: r.get(17)?,
                        list_unsubscribe_post: r.get(18)?,
                        auth_results: r.get(19)?,
                        importance: r.get(20)?,
                        tags: r.get(21)?,
                        answered: r.get(22)?,
                        forwarded: r.get(23)?,
                        snoozed_until_ts: r.get(24)?,
                        body: None,
                    })
                },
            )
            .optional()
            .map_err(|e| format!("读取跨账号待复制邮件失败: {e}"))?;

        let Some(mut payload) = row else {
            return Ok(None);
        };
        if payload.body_loaded != 0 {
            let bodies = self.load_content_bodies_map(&[local_msg_id])?;
            payload.body = bodies.get(&local_msg_id).cloned();
        }
        Ok(Some(payload))
    }

    pub(crate) fn insert_copied_message(
        &mut self,
        target_folder_path: &str,
        payload: &CopiedMessagePayload,
    ) -> Result<(), String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启跨账号复制事务失败: {e}"))?;
        let target_folder_id: u32 = tx
            .query_row(
                "SELECT id FROM folders WHERE path = ?1",
                params![target_folder_path],
                |row| row.get(0),
            )
            .map_err(|e| format!("未找到目标文件夹 {target_folder_path}: {e}"))?;
        let next_uid: u32 = tx
            .query_row(
                "SELECT COALESCE(MAX(uid), 0) + 1 FROM messages WHERE folder_id = ?1",
                params![target_folder_id],
                |row| row.get(0),
            )
            .unwrap_or(1);

        let entered_at = chrono::Utc::now().timestamp().max(1);
        let has_body = payload.body.is_some();
        tx.execute(
            "
            INSERT INTO messages (
                folder_id, uid, remote_id, message_id, in_reply_to, references_header,
                sender, recipients, cc, subject, thread_subject, preview, date_ts, date_display,
                unread, flagged, has_attachment, body_loaded, body_cached_at, index_text,
                list_unsubscribe, list_unsubscribe_post, auth_results,
                importance, tags, answered, forwarded, snoozed_until_ts, entered_folder_at
            )
            VALUES (
                ?1, ?2, '', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, 0, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27
            )
            ",
            params![
                target_folder_id,
                next_uid,
                payload.message_id,
                payload.in_reply_to,
                payload.references_header,
                payload.sender,
                payload.recipients,
                payload.cc,
                payload.subject,
                payload.thread_subject,
                payload.preview,
                payload.date_ts,
                payload.date_display,
                payload.unread,
                payload.flagged,
                payload.has_attachment,
                if has_body { 0 } else { payload.body_cached_at },
                payload.index_text,
                payload.list_unsubscribe,
                payload.list_unsubscribe_post,
                payload.auth_results,
                payload.importance,
                payload.tags,
                payload.answered,
                payload.forwarded,
                payload.snoozed_until_ts,
                entered_at,
            ],
        )
        .map_err(|e| format!("写入跨账号复制邮件失败: {e}"))?;
        let new_row_id = u32::try_from(tx.last_insert_rowid())
            .map_err(|_| "复制邮件行 ID 超出范围".to_string())?;
        sync_message_rfc_refs(
            &tx,
            new_row_id,
            &payload.message_id,
            &payload.in_reply_to,
            &payload.references_header,
        )?;
        if !has_body {
            if let Some(txt) = payload.index_text.as_deref().filter(|s| !s.is_empty()) {
                tx.execute(
                    "DELETE FROM messages_index_fts WHERE rowid = ?1",
                    params![new_row_id],
                )
                .map_err(|e| format!("清理跨账号复制搜索索引失败: {e}"))?;
                tx.execute(
                    "INSERT INTO messages_index_fts(rowid, index_text) VALUES (?1, ?2)",
                    params![new_row_id, txt],
                )
                .map_err(|e| format!("写入跨账号复制搜索索引失败: {e}"))?;
            }
        }
        tx.execute(
            "
            UPDATE folders
            SET unread_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND unread = 1),
                total_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1)
            WHERE id = ?1
            ",
            params![target_folder_id],
        )
        .map_err(|e| format!("更新跨账号复制目标文件夹计数失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交跨账号复制事务失败: {e}"))?;

        if let Some((ref text, ref html)) = payload.body {
            {
                let content_conn = self
                    .ensure_content_conn()?
                    .ok_or_else(|| "无法以可写方式打开正文库".to_string())?;
                content_conn
                    .execute(
                        "
                        INSERT INTO message_bodies (message_id, body_text, body_html)
                        VALUES (?1, ?2, ?3)
                        ON CONFLICT(message_id) DO UPDATE SET
                            body_text = excluded.body_text,
                            body_html = excluded.body_html
                        ",
                        params![new_row_id, text, html],
                    )
                    .map_err(|e| format!("写入跨账号复制正文库失败: {e}"))?;
            }
            let tx2 = self
                .mail_conn
                .transaction()
                .map_err(|e| format!("开启更新跨账号复制正文标记事务失败: {e}"))?;
            let loaded_flag = if payload.body_loaded != 0 {
                payload.body_loaded
            } else {
                1
            };
            tx2.execute(
                "UPDATE messages SET body_loaded = ?1, body_cached_at = ?2, index_text = NULL WHERE id = ?3",
                params![loaded_flag, payload.body_cached_at, new_row_id],
            )
            .map_err(|e| format!("更新跨账号复制正文标记失败: {e}"))?;
            tx2.execute(
                "DELETE FROM messages_index_fts WHERE rowid = ?1",
                params![new_row_id],
            )
            .map_err(|e| format!("清理跨账号复制旧 FTS5 索引失败: {e}"))?;
            let fts_text = if !text.is_empty() {
                text.as_str()
            } else {
                payload.index_text.as_deref().unwrap_or("")
            };
            if !fts_text.is_empty() {
                tx2.execute(
                    "INSERT INTO messages_index_fts(rowid, index_text) VALUES (?1, ?2)",
                    params![new_row_id, fts_text],
                )
                .map_err(|e| format!("写入跨账号复制正文 FTS5 索引失败: {e}"))?;
            }
            tx2.commit()
                .map_err(|e| format!("提交跨账号复制正文标记事务失败: {e}"))?;
        }
        Ok(())
    }

    fn map_local_summary_row(&self, row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageSummary> {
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
fn c_from(c: Connection) -> Connection {
    c
}

/// 缓存里的回执请求（空串表示该邮件没有请求，旧数据缺失该列时同样为空）。
fn decode_receipt_request(raw: &str) -> Option<crate::receipt::ReceiptRequest> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

/// 旧缓存 / 未抓取正文的行没有结构化 SenderCheck，返回 `None`（UI 显示「未核验」）。
fn decode_sender_check(raw: &str) -> Option<crate::verify::SenderCheck> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

/// 旧缓存 / 未命中 OpenPGP 的邮件行没有 PgpInboundStatus，返回 `None`。
fn decode_pgp_status(raw: &str) -> Option<crate::pgp::PgpInboundStatus> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

pub(crate) struct CopiedMessagePayload {
    message_id: String,
    in_reply_to: String,
    references_header: String,
    sender: String,
    recipients: String,
    cc: String,
    subject: String,
    thread_subject: String,
    preview: String,
    date_ts: i64,
    date_display: String,
    unread: i32,
    flagged: i32,
    has_attachment: i32,
    body_loaded: i32,
    body_cached_at: i64,
    index_text: Option<String>,
    list_unsubscribe: String,
    list_unsubscribe_post: i32,
    auth_results: String,
    importance: i32,
    tags: String,
    answered: i32,
    forwarded: i32,
    snoozed_until_ts: i64,
    body: Option<(String, Option<String>)>,
}

/// Format relative path inside account's `attachments/` using 256 two-hex-digit buckets.
pub(crate) fn sharded_attachment_rel_path(local_att_id: u32) -> String {
    format!("{:02x}/{local_att_id}.bin", local_att_id & 0xff)
}

/// Safely resolve either sharded (`<xx>/<id>.bin`) or flat (`<id>.bin`) relative attachment path.
pub(crate) fn resolve_attachment_disk_path(
    attachments_dir: Option<&Path>,
    storage_path: &str,
) -> Option<PathBuf> {
    let dir = attachments_dir?;
    let trimmed = storage_path.trim().trim_start_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let rel = Path::new(trimmed);
    let mut comps = rel.components();
    let valid = matches!(
        (comps.next(), comps.next(), comps.next()),
        (Some(std::path::Component::Normal(_)), None, None)
            | (
                Some(std::path::Component::Normal(_)),
                Some(std::path::Component::Normal(_)),
                None
            )
    );
    valid.then(|| dir.join(rel))
}

pub(crate) fn delete_attachment_files(attachments_dir: Option<&Path>, paths: &[String]) {
    for rel in paths {
        if let Some(full) = resolve_attachment_disk_path(attachments_dir, rel) {
            let _ = std::fs::remove_file(full);
        }
    }
}

pub(crate) fn write_attachment_file(
    dir: &Path,
    local_att_id: u32,
    bytes: &[u8],
) -> Result<String, String> {
    let bucket_dir = dir.join(format!("{:02x}", local_att_id & 0xff));
    std::fs::create_dir_all(&bucket_dir)
        .map_err(|e| format!("创建附件分桶目录失败 ({}): {e}", bucket_dir.display()))?;
    let rel = sharded_attachment_rel_path(local_att_id);
    let target = dir.join(&rel);
    let pid = std::process::id();
    let (tmp, mut file) = loop {
        let seq = ATTACHMENT_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = bucket_dir.join(format!(".{local_att_id}.{pid}.{seq}.bin.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "写入临时附件文件失败 ({}): {e}",
                    candidate.display()
                ));
            }
        }
    };
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入临时附件文件失败 ({}): {e}", tmp.display()));
    }
    drop(file);

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
        let mut last_err = None;
        for attempt in 0..8 {
            if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), flags) } != 0 {
                last_err = None;
                break;
            }
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or_default() as u32;
            if (raw == ERROR_SHARING_VIOLATION || raw == ERROR_ACCESS_DENIED) && attempt < 7 {
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(10 * (attempt as u64 + 1)));
                continue;
            }
            last_err = Some(err);
            break;
        }
        if let Some(err) = last_err {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("提交附件文件失败 ({}): {err}", target.display()));
        }
    }

    #[cfg(not(windows))]
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("提交附件文件失败 ({}): {err}", target.display()));
    }

    Ok(rel)
}

pub(super) fn is_sqlite_corruption_error(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

struct SqliteOpError {
    message: String,
    corrupt: bool,
}

impl SqliteOpError {
    fn from_sqlite(context: &str, err: rusqlite::Error) -> Self {
        let corrupt = is_sqlite_corruption_error(&err);
        Self {
            message: format!("{context}: {err}"),
            corrupt,
        }
    }

    fn msg(message: String) -> Self {
        Self {
            message,
            corrupt: false,
        }
    }
}

fn commit_folder_headers_step(
    mail_conn: &mut Connection,
    local_folder_id: u32,
    uid_validity: u32,
    headers: &[(CachedHeaderInput, String)],
    prune_missing_uids: Option<&[u32]>,
    entered_at: i64,
) -> Result<(Vec<u32>, Vec<String>), SqliteOpError> {
    let tx = mail_conn
        .transaction()
        .map_err(|e| SqliteOpError::from_sqlite("开启邮件同步事务失败", e))?;

    let mut deleted_msg_ids: Vec<u32> = Vec::new();
    let mut old_attachment_paths: Vec<String> = Vec::new();
    let (previous_validity, folder_path): (u32, String) = tx
        .query_row(
            "SELECT uid_validity, path FROM folders WHERE id = ?1",
            params![local_folder_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| SqliteOpError::from_sqlite("读取文件夹 UIDVALIDITY 失败", e))?;

    let expired_before = entered_at - PENDING_TAG_TRANSFER_TTL_SECS;
    tx.execute(
        "DELETE FROM pending_tag_transfers WHERE created_at <= ?1",
        params![expired_before],
    )
    .map_err(|e| SqliteOpError::from_sqlite("清理过期标签迁移暂存失败", e))?;

    let mut pending_transfers: HashMap<String, Vec<(i64, String)>> = HashMap::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT id, rfc_message_id, tags FROM pending_tag_transfers
                 WHERE dest_folder_path = ?1 ORDER BY id ASC",
            )
            .map_err(|e| SqliteOpError::from_sqlite("读取待恢复标签暂存失败", e))?;
        let rows = stmt
            .query_map(params![folder_path], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| SqliteOpError::from_sqlite("遍历待恢复标签暂存失败", e))?;
        for row in rows {
            let (transfer_id, rfc_id, tags) =
                row.map_err(|e| SqliteOpError::from_sqlite("解析待恢复标签暂存失败", e))?;
            if let Some(norm_mid) = normalize_pending_rfc_id(&rfc_id) {
                pending_transfers
                    .entry(norm_mid)
                    .or_default()
                    .push((transfer_id, tags));
            }
        }
    }

    if previous_validity != 0 && previous_validity != uid_validity {
        let mut stmt = tx
            .prepare("SELECT id FROM messages WHERE folder_id = ?1")
            .map_err(|e| SqliteOpError::from_sqlite("读取旧纪元邮件失败", e))?;
        let ids = stmt
            .query_map(params![local_folder_id], |r| r.get::<_, u32>(0))
            .map_err(|e| SqliteOpError::from_sqlite("遍历旧纪元邮件失败", e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqliteOpError::from_sqlite("收集旧纪元邮件失败", e))?;
        deleted_msg_ids.extend(ids);
        drop(stmt);

        old_attachment_paths.extend(
            collect_attachment_paths(
                &tx,
                "SELECT a.storage_path FROM attachments a
                 JOIN messages m ON m.id = a.message_id
                 WHERE m.folder_id = ?1 AND a.storage_path != ''",
                params![local_folder_id],
            )
            .map_err(SqliteOpError::msg)?,
        );
        tx.execute(
            "DELETE FROM messages WHERE folder_id = ?1",
            params![local_folder_id],
        )
        .map_err(|e| SqliteOpError::from_sqlite("UIDVALIDITY 变化后清理旧消息失败", e))?;
    }

    if let Some(live_uids) = prune_missing_uids {
        let mut stmt = tx
            .prepare("SELECT id, uid FROM messages WHERE folder_id = ?1")
            .map_err(|e| SqliteOpError::from_sqlite("读取现有 UID 失败", e))?;
        let existing: Vec<(u32, u32)> = stmt
            .query_map(params![local_folder_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(|e| SqliteOpError::from_sqlite("遍历现有 UID 失败", e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqliteOpError::from_sqlite("收集现有 UID 失败", e))?;
        drop(stmt);

        let live_set: HashSet<u32> = live_uids.iter().copied().collect();
        for (msg_id, uid) in existing {
            if !live_set.contains(&uid) {
                deleted_msg_ids.push(msg_id);
                old_attachment_paths.extend(
                    collect_attachment_paths(
                        &tx,
                        "SELECT storage_path FROM attachments WHERE message_id = ?1 AND storage_path != ''",
                        params![msg_id],
                    )
                    .map_err(SqliteOpError::msg)?,
                );
                tx.execute("DELETE FROM messages WHERE id = ?1", params![msg_id])
                    .map_err(|e| SqliteOpError::from_sqlite("清理服务端已删除邮件失败", e))?;
            }
        }
    }

    {
        let mut select_remote_stmt = tx
            .prepare_cached(
                "SELECT uid FROM messages WHERE folder_id = ?1 AND remote_id = ?2 LIMIT 1",
            )
            .map_err(|e| SqliteOpError::from_sqlite("准备读取远程邮件标识语句失败", e))?;
        let mut uid_exists_stmt = tx
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE folder_id = ?1 AND uid = ?2)",
            )
            .map_err(|e| SqliteOpError::from_sqlite("准备检查邮件 UID 语句失败", e))?;
        let mut upsert_stmt = tx
            .prepare_cached(
                "
                INSERT INTO messages (
                    folder_id, uid, remote_id, message_id, in_reply_to, references_header,
                    sender, recipients, cc, subject, thread_subject, preview, date_ts, date_display,
                    unread, flagged, has_attachment, entered_folder_at
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
                ON CONFLICT(folder_id, uid) DO UPDATE SET
                    remote_id = CASE
                        WHEN excluded.remote_id = '' THEN messages.remote_id
                        ELSE excluded.remote_id
                    END,
                    message_id = excluded.message_id,
                    in_reply_to = CASE
                        WHEN excluded.in_reply_to = '' THEN messages.in_reply_to
                        ELSE excluded.in_reply_to
                    END,
                    references_header = CASE
                        WHEN excluded.references_header = '' THEN messages.references_header
                        ELSE excluded.references_header
                    END,
                    sender = excluded.sender,
                    recipients = excluded.recipients,
                    cc = excluded.cc,
                    subject = excluded.subject,
                    thread_subject = excluded.thread_subject,
                    preview = CASE
                        WHEN messages.body_loaded = 0 THEN excluded.preview
                        ELSE messages.preview
                    END,
                    date_ts = excluded.date_ts,
                    date_display = excluded.date_display,
                    unread = excluded.unread,
                    flagged = excluded.flagged,
                    has_attachment = excluded.has_attachment,
                    entered_folder_at = CASE
                        WHEN messages.entered_folder_at <= 0 THEN excluded.entered_folder_at
                        ELSE messages.entered_folder_at
                    END
                RETURNING id, message_id, in_reply_to, references_header
                ",
            )
            .map_err(|e| SqliteOpError::from_sqlite("准备写入邮件头语句失败", e))?;

        for (item, remote_id) in headers {
            let uid = if remote_id.is_empty() {
                item.uid
            } else {
                let existing: Option<u32> = select_remote_stmt
                    .query_row(params![local_folder_id, remote_id], |row| row.get(0))
                    .optional()
                    .map_err(|e| SqliteOpError::from_sqlite("读取远程邮件标识失败", e))?;
                if let Some(uid) = existing {
                    uid
                } else {
                    let mut candidate = item.uid.max(1);
                    loop {
                        let occupied: bool = uid_exists_stmt
                            .query_row(params![local_folder_id, candidate], |row| row.get(0))
                            .map_err(|e| SqliteOpError::from_sqlite("检查邮件 UID 失败", e))?;
                        if !occupied {
                            break candidate;
                        }
                        candidate = candidate.wrapping_add(1).max(1);
                        if candidate == item.uid.max(1) {
                            return Err(SqliteOpError::msg("邮件 UID 空间已满".to_string()));
                        }
                    }
                }
            };
            let thread_subj = normalize_thread_subject(&item.subject);
            let (msg_row_id, stored_mid, stored_irt, stored_refs): (u32, String, String, String) =
                upsert_stmt
                    .query_row(
                        params![
                            local_folder_id,
                            uid,
                            remote_id,
                            item.message_id,
                            item.in_reply_to,
                            item.references_header,
                            item.sender,
                            item.recipients,
                            item.cc,
                            item.subject,
                            thread_subj,
                            item.preview,
                            item.date_ts,
                            item.date_display,
                            item.unread as i32,
                            item.flagged as i32,
                            item.has_attachment as i32,
                            entered_at,
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .map_err(|e| {
                        SqliteOpError::from_sqlite(&format!("写入邮件头失败 (UID {})", item.uid), e)
                    })?;
            sync_message_rfc_refs(&tx, msg_row_id, &stored_mid, &stored_irt, &stored_refs)
                .map_err(SqliteOpError::msg)?;
            if !pending_transfers.is_empty() {
                if let Some(norm_mid) = normalize_pending_rfc_id(&stored_mid) {
                    if let Some(entries) = pending_transfers.remove(&norm_mid) {
                        let existing_tags: String = tx
                            .query_row(
                                "SELECT tags FROM messages WHERE id = ?1",
                                params![msg_row_id],
                                |row| row.get(0),
                            )
                            .map_err(|e| {
                                SqliteOpError::from_sqlite("读取目标邮件现有标签失败", e)
                            })?;
                        let mut merged_tags = existing_tags.clone();
                        for (transfer_id, pending_tags) in entries {
                            merged_tags = merge_tags_csv(&merged_tags, &pending_tags);
                            tx.execute(
                                "DELETE FROM pending_tag_transfers WHERE id = ?1",
                                params![transfer_id],
                            )
                            .map_err(|e| {
                                SqliteOpError::from_sqlite("清理已恢复标签迁移暂存失败", e)
                            })?;
                        }
                        if merged_tags != existing_tags {
                            tx.execute(
                                "UPDATE messages SET tags = ?1 WHERE id = ?2",
                                params![merged_tags, msg_row_id],
                            )
                            .map_err(|e| SqliteOpError::from_sqlite("恢复目标邮件标签失败", e))?;
                        }
                    }
                }
            }
        }
    }

    let unread_count: u32 = tx
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND unread = 1",
            params![local_folder_id],
            |row| row.get(0),
        )
        .map_err(|e| SqliteOpError::from_sqlite("统计未读数失败", e))?;
    let total_count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE folder_id = ?1",
            params![local_folder_id],
            |row| row.get(0),
        )
        .map_err(|e| SqliteOpError::from_sqlite("统计总数失败", e))?;

    tx.execute(
        "
        UPDATE folders
        SET uid_validity = ?1, unread_count = ?2, total_count = ?3
        WHERE id = ?4
        ",
        params![uid_validity, unread_count, total_count, local_folder_id],
    )
    .map_err(|e| SqliteOpError::from_sqlite("更新文件夹同步进度失败", e))?;

    tx.commit()
        .map_err(|e| SqliteOpError::from_sqlite("提交邮件同步事务失败", e))?;
    Ok((deleted_msg_ids, old_attachment_paths))
}

fn prune_expired_downloads_step(
    mail_conn: &mut Connection,
    cutoff: i64,
) -> Result<(usize, Vec<u32>, Vec<String>), SqliteOpError> {
    let tx = mail_conn
        .transaction()
        .map_err(|e| SqliteOpError::from_sqlite("开启过期缓存清理事务失败", e))?;

    let target_rows: Vec<(u32, bool, bool)> = {
        let mut stmt = tx
            .prepare(
                "SELECT id, body_loaded != 0, COALESCE(index_text, '') != ''
                 FROM messages
                 WHERE date_ts > 0
                   AND date_ts < ?1
                   AND (
                       body_loaded != 0
                       OR EXISTS (SELECT 1 FROM attachments a WHERE a.message_id = messages.id)
                   )",
            )
            .map_err(|e| SqliteOpError::from_sqlite("查询过期缓存邮件失败", e))?;
        let collected = stmt
            .query_map(params![cutoff], |r| {
                Ok((
                    r.get::<_, u32>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, i64>(2)? != 0,
                ))
            })
            .map_err(|e| SqliteOpError::from_sqlite("遍历过期缓存邮件失败", e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqliteOpError::from_sqlite("收集过期缓存邮件失败", e))?;
        collected
    };
    let target_ids: Vec<u32> = target_rows.iter().map(|(id, _, _)| *id).collect();

    let old_paths = collect_attachment_paths(
        &tx,
        "SELECT a.storage_path
         FROM attachments a
         JOIN messages m ON m.id = a.message_id
         WHERE m.date_ts > 0 AND m.date_ts < ?1 AND a.storage_path != ''",
        params![cutoff],
    )
    .map_err(SqliteOpError::msg)?;

    let pruned = tx
        .execute(
            "UPDATE messages
             SET body_loaded = 0,
                 body_cached_at = 0,
                 index_text = COALESCE(index_text, '')
             WHERE date_ts > 0
               AND date_ts < ?1
               AND (
                   body_loaded != 0
                   OR EXISTS (SELECT 1 FROM attachments a WHERE a.message_id = messages.id)
               )",
            params![cutoff],
        )
        .map_err(|e| SqliteOpError::from_sqlite("清理过期正文缓存失败", e))?;

    {
        let mut fts_del = tx
            .prepare_cached("DELETE FROM messages_index_fts WHERE rowid = ?1")
            .map_err(|e| SqliteOpError::from_sqlite("准备清理过期正文 FTS 语句失败", e))?;
        for (msg_id, body_loaded, has_index_text) in &target_rows {
            // 当 body_loaded == 0 且保留了非空 index_text 时，messages_index_fts 行对应的是 index_text，不得误删。
            if !*body_loaded && *has_index_text {
                continue;
            }
            fts_del
                .execute(params![msg_id])
                .map_err(|e| SqliteOpError::from_sqlite("清理过期正文 FTS 索引失败", e))?;
        }
    }

    tx.execute(
        "DELETE FROM attachments
         WHERE message_id IN (
             SELECT id FROM messages WHERE date_ts > 0 AND date_ts < ?1
         )",
        params![cutoff],
    )
    .map_err(|e| SqliteOpError::from_sqlite("清理过期附件缓存失败", e))?;

    tx.commit()
        .map_err(|e| SqliteOpError::from_sqlite("提交过期缓存清理事务失败", e))?;
    Ok((pruned, target_ids, old_paths))
}

fn store_index_text_step(
    mail_conn: &mut Connection,
    local_msg_id: u32,
    text: &str,
) -> Result<(), SqliteOpError> {
    let tx = mail_conn
        .transaction()
        .map_err(|e| SqliteOpError::from_sqlite("开启搜索正文事务失败", e))?;
    let updated = tx
        .execute(
            "UPDATE messages SET index_text = ?1
             WHERE id = ?2 AND body_loaded = 0 AND index_text IS NULL",
            params![text, local_msg_id],
        )
        .map_err(|e| SqliteOpError::from_sqlite("写入邮件搜索正文失败", e))?;
    if updated > 0 && !text.is_empty() {
        tx.execute(
            "DELETE FROM messages_index_fts WHERE rowid = ?1",
            params![local_msg_id],
        )
        .map_err(|e| SqliteOpError::from_sqlite("清理旧搜索正文 FTS 失败", e))?;
        tx.execute(
            "INSERT INTO messages_index_fts(rowid, index_text) VALUES (?1, ?2)",
            params![local_msg_id, text],
        )
        .map_err(|e| SqliteOpError::from_sqlite("更新 FTS 搜索正文失败", e))?;
    }
    tx.commit()
        .map_err(|e| SqliteOpError::from_sqlite("提交搜索正文事务失败", e))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn store_body_step2(
    mail_conn: &mut Connection,
    local_msg_id: u32,
    body_text: &str,
    attachments: &[CachedAttachmentInput],
    attachments_dir: Option<&Path>,
    now_ts: i64,
    unsubscribe_url: Option<&str>,
    unsubscribe_one_click: bool,
    auth_results: Option<&str>,
    receipt: Option<&crate::receipt::ReceiptRequest>,
    sender_check: Option<&crate::verify::SenderCheck>,
    pgp_status: PgpStatusUpdate<'_>,
) -> Result<Vec<String>, SqliteOpError> {
    let pgp_status_param: Option<String> = match pgp_status {
        PgpStatusUpdate::Keep => None,
        PgpStatusUpdate::Replace(Some(status)) => Some(
            serde_json::to_string(status)
                .map_err(|e| SqliteOpError::msg(format!("序列化 OpenPGP 状态失败: {e}")))?,
        ),
        PgpStatusUpdate::Replace(None) => Some(String::new()),
    };

    let tx = mail_conn
        .transaction()
        .map_err(|e| SqliteOpError::from_sqlite("开启正文缓存事务失败", e))?;

    let receipt_json = receipt
        .and_then(|r| serde_json::to_string(r).ok())
        .unwrap_or_default();
    let sender_check_json = sender_check
        .and_then(|c| serde_json::to_string(c).ok())
        .unwrap_or_default();

    tx.execute(
        "
        UPDATE messages
        SET body_loaded = 1,
            body_cached_at = ?1,
            index_text = NULL,
            has_attachment = CASE WHEN ?2 > 0 THEN 1 ELSE has_attachment END,
            list_unsubscribe = ?4,
            list_unsubscribe_post = ?5,
            auth_results = ?6,
            receipt_request = ?7,
            sender_check = ?8,
            pgp_status = COALESCE(?9, pgp_status)
        WHERE id = ?3
        ",
        params![
            now_ts,
            attachments.len() as i64,
            local_msg_id,
            unsubscribe_url.unwrap_or_default(),
            unsubscribe_one_click as i64,
            auth_results.unwrap_or_default(),
            receipt_json,
            sender_check_json,
            pgp_status_param,
        ],
    )
    .map_err(|e| SqliteOpError::from_sqlite("保存邮件正文索引失败", e))?;

    tx.execute(
        "DELETE FROM messages_index_fts WHERE rowid = ?1",
        params![local_msg_id],
    )
    .map_err(|e| SqliteOpError::from_sqlite("清理旧搜索正文索引失败", e))?;
    if !body_text.is_empty() {
        tx.execute(
            "INSERT INTO messages_index_fts(rowid, index_text) VALUES (?1, ?2)",
            params![local_msg_id, body_text],
        )
        .map_err(|e| SqliteOpError::from_sqlite("写入正文 FTS5 索引失败", e))?;
    }

    let old_paths = collect_attachment_paths(
        &tx,
        "SELECT storage_path FROM attachments WHERE message_id = ?1 AND storage_path != ''",
        params![local_msg_id],
    )
    .map_err(SqliteOpError::msg)?;

    tx.execute(
        "DELETE FROM attachments WHERE message_id = ?1",
        params![local_msg_id],
    )
    .map_err(|e| SqliteOpError::from_sqlite("清理旧附件缓存失败", e))?;

    let mut written_files: Vec<String> = Vec::new();
    for att in attachments {
        let downloaded = att.content.is_some();
        let stored_size = att.content.as_ref().map_or(att.size_bytes, Vec::len);
        let initial_blob: &[u8] = match (attachments_dir, att.content.as_deref()) {
            (None, Some(bytes)) => bytes,
            _ => &[],
        };
        if let Err(err) = tx.execute(
            "
            INSERT INTO attachments (
                message_id, filename, mime_type, size_bytes, content,
                storage_path, downloaded, remote_part, transfer_encoding
            )
            VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, ?7, ?8)
            ",
            params![
                local_msg_id,
                att.filename,
                att.mime_type,
                stored_size as i64,
                initial_blob,
                downloaded as i32,
                att.remote_part,
                att.transfer_encoding,
            ],
        ) {
            delete_attachment_files(attachments_dir, &written_files);
            return Err(SqliteOpError::from_sqlite(
                &format!("保存附件失败 ({})", att.filename),
                err,
            ));
        }

        if let (Some(dir), Some(bytes)) = (attachments_dir, att.content.as_deref()) {
            let att_id = match u32::try_from(tx.last_insert_rowid()) {
                Ok(id) => id,
                Err(_) => {
                    delete_attachment_files(Some(dir), &written_files);
                    return Err(SqliteOpError::msg("附件行 ID 超出范围".to_string()));
                }
            };
            let rel_path = match write_attachment_file(dir, att_id, bytes) {
                Ok(p) => p,
                Err(err) => {
                    delete_attachment_files(Some(dir), &written_files);
                    return Err(SqliteOpError::msg(err));
                }
            };
            if let Err(err) = tx.execute(
                "UPDATE attachments SET storage_path = ?1, content = X'' WHERE id = ?2",
                params![rel_path, att_id],
            ) {
                delete_attachment_files(Some(dir), &[rel_path]);
                delete_attachment_files(Some(dir), &written_files);
                return Err(SqliteOpError::from_sqlite("更新附件磁盘路径失败", err));
            }
            written_files.push(rel_path);
        }
    }

    if let Err(err) = tx.commit() {
        delete_attachment_files(attachments_dir, &written_files);
        return Err(SqliteOpError::from_sqlite("提交正文缓存事务失败", err));
    }
    Ok(old_paths)
}

impl super::CacheStore {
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
}

#[cfg(test)]
mod tests {
    use super::super::id_codec::decode_scoped_id;
    use super::{infer_folder_role, AccountDb, PENDING_TAG_TRANSFER_TTL_SECS};
    use crate::cache::{CachedHeaderInput, RemoteFolder};
    use rusqlite::params;

    fn mk_header(uid: u32, message_id: &str, subject: &str) -> CachedHeaderInput {
        CachedHeaderInput {
            uid,
            message_id: message_id.to_string(),
            in_reply_to: String::new(),
            references_header: String::new(),
            sender: "Alice <alice@example.com>".to_string(),
            recipients: "bob@example.com".to_string(),
            cc: String::new(),
            subject: subject.to_string(),
            preview: "preview".to_string(),
            date_ts: 1_700_000_000 + i64::from(uid),
            date_display: "10:00".to_string(),
            unread: false,
            flagged: false,
            has_attachment: false,
        }
    }

    #[test]
    fn infer_folder_role_detects_archive_variants() {
        assert_eq!(
            infer_folder_role("本地归档", "Custom/Archive-CN", false).as_deref(),
            Some("archive")
        );
        assert_eq!(
            infer_folder_role("归档文件夹", "Folder123", false).as_deref(),
            Some("archive")
        );
        assert_eq!(
            infer_folder_role("Archive", "INBOX.Archive", false).as_deref(),
            Some("archive")
        );
        assert_eq!(
            infer_folder_role("All Mail", "[Gmail]/All Mail", false).as_deref(),
            Some("archive")
        );
        assert_eq!(
            infer_folder_role("所有邮件", "[Gmail]/所有邮件", false).as_deref(),
            Some("archive")
        );
        assert_eq!(infer_folder_role("工作", "Work", false), None);
    }

    #[test]
    fn pending_tag_transfers_restore_and_consume_on_target_sync() {
        let mut db = AccountDb::open_in_memory(1, 1).unwrap();
        let folders = db
            .sync_folders_with_flags(&[
                (
                    RemoteFolder {
                        name: "收件箱".to_string(),
                        path: "INBOX".to_string(),
                        unread_count: 0,
                        total_count: 0,
                    },
                    true,
                ),
                (
                    RemoteFolder {
                        name: "归档".to_string(),
                        path: "Archive".to_string(),
                        unread_count: 0,
                        total_count: 0,
                    },
                    false,
                ),
            ])
            .unwrap();
        let (_, inbox_local_id) = decode_scoped_id(folders[0].id).unwrap();
        let (_, archive_local_id) = decode_scoped_id(folders[1].id).unwrap();

        let src_header = mk_header(10, "<Move-Tag-1@Example.COM>", "重要邮件");
        db.commit_folder_headers_with_remote_at(
            inbox_local_id,
            1,
            &[(src_header, String::new())],
            None,
            1_700_000_100,
        )
        .unwrap();
        let src_local_id: u32 = db
            .mail_conn
            .query_row(
                "SELECT id FROM messages WHERE folder_id = ?1 AND uid = 10",
                params![inbox_local_id],
                |r| r.get(0),
            )
            .unwrap();
        db.set_message_tags(src_local_id, &["重要".to_string(), "待办".to_string()])
            .unwrap();

        // 模拟移动成功清理旧行前暂存标签并删除源行。
        db.record_pending_tag_transfer_from_message(src_local_id, "Archive")
            .unwrap();
        db.remove_message(src_local_id).unwrap();

        let pending_count: i64 = db
            .mail_conn
            .query_row("SELECT COUNT(*) FROM pending_tag_transfers", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(pending_count, 1);

        // 同步目标文件夹（不同 UID，大小写不同的 Message-ID）。
        let dst_header = mk_header(99, "<move-tag-1@example.com>", "重要邮件");
        db.commit_folder_headers_with_remote_at(
            archive_local_id,
            2,
            &[(dst_header, "remote-99".to_string())],
            None,
            1_700_000_200,
        )
        .unwrap();

        let restored_tags: String = db
            .mail_conn
            .query_row(
                "SELECT tags FROM messages WHERE folder_id = ?1 AND uid = 99",
                params![archive_local_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(restored_tags, "重要,待办");

        // 消费后暂存行必须被删除。
        let pending_after: i64 = db
            .mail_conn
            .query_row("SELECT COUNT(*) FROM pending_tag_transfers", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(pending_after, 0);
    }

    #[test]
    fn pending_tag_transfers_merges_existing_tags_and_prunes_expired() {
        let mut db = AccountDb::open_in_memory(1, 1).unwrap();
        let folders = db
            .sync_folders_with_flags(&[(
                RemoteFolder {
                    name: "归档".to_string(),
                    path: "Archive".to_string(),
                    unread_count: 0,
                    total_count: 0,
                },
                false,
            )])
            .unwrap();
        let (_, archive_local_id) = decode_scoped_id(folders[0].id).unwrap();

        // 目标文件夹已有该邮件并带有一个已有标签。
        let existing_header = mk_header(50, "<merge@example.com>", "合并标签测试");
        db.commit_folder_headers_with_remote_at(
            archive_local_id,
            1,
            &[(existing_header.clone(), String::new())],
            None,
            1_700_000_100,
        )
        .unwrap();
        let existing_local_id: u32 = db
            .mail_conn
            .query_row(
                "SELECT id FROM messages WHERE folder_id = ?1 AND uid = 50",
                params![archive_local_id],
                |r| r.get(0),
            )
            .unwrap();
        db.set_message_tags(existing_local_id, &["已有标签".to_string()])
            .unwrap();

        // 一条过期暂存 + 一条有效暂存（包含重复标签）。
        db.record_pending_tag_transfer_at("Archive", "<expired@example.com>", "旧标签", 1_000)
            .unwrap();
        let now_ts = 1_000 + PENDING_TAG_TRANSFER_TTL_SECS + 100;
        db.record_pending_tag_transfer_at(
            "Archive",
            "<MERGE@example.com>",
            "已有标签,迁移标签",
            now_ts,
        )
        .unwrap();

        let remaining_before_sync: i64 = db
            .mail_conn
            .query_row("SELECT COUNT(*) FROM pending_tag_transfers", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(remaining_before_sync, 1);

        // 同步目标文件夹应保留已有标签并合并迁移标签。
        db.commit_folder_headers_with_remote_at(
            archive_local_id,
            1,
            &[(existing_header, String::new())],
            None,
            now_ts + 5,
        )
        .unwrap();

        let merged_tags: String = db
            .mail_conn
            .query_row(
                "SELECT tags FROM messages WHERE id = ?1",
                params![existing_local_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(merged_tags, "已有标签,迁移标签");

        // 单独验证清理过期接口。
        db.record_pending_tag_transfer_at("Archive", "<stale@example.com>", "待清理", 500)
            .unwrap();
        let pruned = db
            .cleanup_expired_pending_tag_transfers_at(500 + PENDING_TAG_TRANSFER_TTL_SECS)
            .unwrap();
        assert_eq!(pruned, 1);
    }

    #[test]
    fn sort_sql_orders_due_recipients_and_replied_correctly() {
        let mut db = AccountDb::open_in_memory(1, 1).unwrap();
        let folders = db
            .sync_folders_with_flags(&[(
                RemoteFolder {
                    name: "收件箱".to_string(),
                    path: "INBOX".to_string(),
                    unread_count: 0,
                    total_count: 0,
                },
                false,
            )])
            .unwrap();
        let inbox_ext_id = folders[0].id;
        let (_, inbox_local_id) = decode_scoped_id(inbox_ext_id).unwrap();

        let mut h1 = mk_header(1, "<m1@x.com>", "S1");
        h1.recipients = "zoe@x.com".to_string();
        h1.date_ts = 100;
        let mut h2 = mk_header(2, "<m2@x.com>", "S2");
        h2.recipients = "alice@x.com".to_string();
        h2.date_ts = 200;
        let mut h3 = mk_header(3, "<m3@x.com>", "S3");
        h3.recipients = "bob@x.com".to_string();
        h3.date_ts = 300;
        db.commit_folder_headers_with_remote_at(
            inbox_local_id,
            1,
            &[
                (h1, String::new()),
                (h2, String::new()),
                (h3, String::new()),
            ],
            None,
            1_700_000_100,
        )
        .unwrap();

        let id_for_uid = |uid: u32| -> u32 {
            db.mail_conn
                .query_row(
                    "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
                    params![inbox_local_id, uid],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let id1 = id_for_uid(1);
        let id2 = id_for_uid(2);
        let id3 = id_for_uid(3);
        db.snooze_message(id1, 2_000_000_000).unwrap();
        db.snooze_message(id3, 1_800_000_000).unwrap();
        db.mail_conn
            .execute(
                "UPDATE messages SET answered = 1 WHERE id = ?1",
                params![id2],
            )
            .unwrap();

        let uids_for = |sort| -> Vec<u32> {
            let req = super::FolderPageRequest {
                query: "",
                quick_filters: crate::QuickFilterSet::default(),
                sort,
                own_emails: &[],
                contact_emails_lower: &[],
                offset: 0,
                limit: 10,
            };
            db.list_messages_page_with_options(inbox_local_id, inbox_ext_id, &req)
                .unwrap()
                .items
                .into_iter()
                .map(|m| m.uid)
                .collect()
        };

        assert_eq!(uids_for(crate::MessageSort::DueAsc), vec![3, 1, 2]);
        assert_eq!(uids_for(crate::MessageSort::DueDesc), vec![1, 3, 2]);
        assert_eq!(uids_for(crate::MessageSort::RecipientsAsc), vec![2, 3, 1]);
        assert_eq!(uids_for(crate::MessageSort::RecipientsDesc), vec![1, 3, 2]);
        assert_eq!(uids_for(crate::MessageSort::RepliedFirst), vec![2, 3, 1]);
    }

    #[test]
    fn search_cc_and_bcc_match_cc_column() {
        let mut db = AccountDb::open_in_memory(1, 1).unwrap();
        let folders = db
            .sync_folders_with_flags(&[(
                RemoteFolder {
                    name: "收件箱".to_string(),
                    path: "INBOX".to_string(),
                    unread_count: 0,
                    total_count: 0,
                },
                false,
            )])
            .unwrap();
        let inbox_ext_id = folders[0].id;
        let (_, inbox_local_id) = decode_scoped_id(inbox_ext_id).unwrap();

        let mut h1 = mk_header(1, "<cc1@x.com>", "CC Test");
        h1.recipients = "a@x.com".to_string();
        h1.cc = "boss@x.com".to_string();
        let mut h2 = mk_header(2, "<cc2@x.com>", "Other");
        h2.recipients = "a@x.com".to_string();
        h2.cc = "other@x.com".to_string();
        db.commit_folder_headers_with_remote_at(
            inbox_local_id,
            1,
            &[(h1, String::new()), (h2, String::new())],
            None,
            1_700_000_100,
        )
        .unwrap();

        for query in [
            "cc:boss@x.com",
            "bcc:boss@x.com",
            "to:a@x.com cc:boss@x.com",
        ] {
            let req = super::FolderPageRequest {
                query,
                quick_filters: crate::QuickFilterSet::default(),
                sort: crate::MessageSort::DateNewest,
                own_emails: &[],
                contact_emails_lower: &[],
                offset: 0,
                limit: 10,
            };
            let page = db
                .list_messages_page_with_options(inbox_local_id, inbox_ext_id, &req)
                .unwrap();
            assert_eq!(page.total, 1, "query={query}");
            assert_eq!(page.items[0].uid, 1, "query={query}");
        }
    }

    #[test]
    fn clear_message_bodies_and_prune_vacuum_reclaim_space() {
        let dir = std::env::temp_dir().join(format!(
            "kitemail-vacuum-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut db = AccountDb::open_in_dir(1, 1, &dir).unwrap();
        let folders = db
            .sync_folders_with_flags(&[(
                RemoteFolder {
                    name: "收件箱".to_string(),
                    path: "INBOX".to_string(),
                    unread_count: 0,
                    total_count: 0,
                },
                false,
            )])
            .unwrap();
        let inbox_ext_id = folders[0].id;
        let (_, inbox_local_id) = decode_scoped_id(inbox_ext_id).unwrap();

        let h1 = mk_header(1, "<v1@x.com>", "Vacuum Test 1");
        let h2 = mk_header(2, "<v2@x.com>", "Vacuum Test 2");
        db.commit_folder_headers_with_remote_at(
            inbox_local_id,
            1,
            &[(h1, String::new()), (h2, String::new())],
            None,
            1_700_000_100,
        )
        .unwrap();

        let req = super::FolderPageRequest {
            query: "",
            quick_filters: crate::QuickFilterSet::default(),
            sort: crate::MessageSort::DateNewest,
            own_emails: &[],
            contact_emails_lower: &[],
            offset: 0,
            limit: 10,
        };
        let page = db
            .list_messages_page_with_options(inbox_local_id, inbox_ext_id, &req)
            .unwrap();
        let (_, m1) = decode_scoped_id(page.items[0].id).unwrap();
        let (_, m2) = decode_scoped_id(page.items[1].id).unwrap();

        let empty_meta = super::MessageBodyMeta {
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            receipt: None,
            sender_check: None,
            pgp_status: super::PgpStatusUpdate::Keep,
        };
        let big_text = "A".repeat(160 * 1024);
        db.store_message_body_with_html(m1, &big_text, None, &[], &empty_meta)
            .unwrap();
        db.store_message_body_with_html(m2, &big_text, None, &[], &empty_meta)
            .unwrap();

        let content_db_total_bytes = || {
            let main = std::fs::metadata(dir.join("content.db"))
                .map(|m| m.len())
                .unwrap_or(0);
            let wal = std::fs::metadata(dir.join("content.db-wal"))
                .map(|m| m.len())
                .unwrap_or(0);
            main + wal
        };
        let size_before = content_db_total_bytes();
        assert!(size_before > 100 * 1024, "size_before={size_before}");

        let cleared = db.clear_message_bodies().unwrap();
        assert_eq!(cleared, 2);

        let size_after_clear = content_db_total_bytes();
        assert!(
            size_after_clear < size_before / 2,
            "expected VACUUM after clear_message_bodies to shrink content.db: before={size_before}, after={size_after_clear}"
        );
        let mail_freelist: i64 = db
            .mail_conn
            .query_row("PRAGMA freelist_count;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mail_freelist, 0);

        // 再写入一条并标记为 40 天前缓存，验证 prune_expired_downloads 同样执行 VACUUM 收缩
        db.store_message_body_with_html(m1, &big_text, None, &[], &empty_meta)
            .unwrap();
        let size_before_prune = content_db_total_bytes();
        assert!(
            size_before_prune > 100 * 1024,
            "size_before_prune={size_before_prune}"
        );

        let now_ts = chrono::Utc::now().timestamp();
        let old_ts = now_ts - 40 * 86_400;
        db.mail_conn
            .execute(
                "UPDATE messages SET body_cached_at = ?1 WHERE id = ?2",
                params![old_ts, m1],
            )
            .unwrap();

        let pruned = db.prune_expired_downloads(30, now_ts).unwrap();
        assert_eq!(pruned, 1);
        let size_after_prune = content_db_total_bytes();
        assert!(
            size_after_prune < size_before_prune / 2,
            "expected VACUUM after prune_expired_downloads to shrink content.db: before={size_before_prune}, after={size_after_prune}"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
