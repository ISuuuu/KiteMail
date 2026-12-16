use std::cell::{RefCell, RefMut};
use std::path::Path;

use rusqlite::{params, Connection};

use super::{c_from, AccountDb};
use crate::cache::global_db::ensure_column;

const CURRENT_MAIL_SCHEMA_VERSION: i32 = 3;

pub(super) fn ensure_pop3_uidls_schema(mail_conn: &Connection) -> Result<(), String> {
    mail_conn
        .execute_batch(
            "
            CREATE TABLE IF NOT EXISTS pop3_uidls (
                pop3_uidl TEXT PRIMARY KEY,
                first_seen_ts INTEGER NOT NULL,
                deleted_on_server INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_pop3_uidls_pending_delete
                ON pop3_uidls(deleted_on_server, first_seen_ts);
            ",
        )
        .map_err(|e| format!("初始化 POP3 UIDL 游标表失败: {e}"))
}

pub(super) fn ensure_pending_tag_transfers_schema(mail_conn: &Connection) -> Result<(), String> {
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

impl AccountDb {
    pub(super) fn configure_and_migrate_mail(&self, enable_wal: bool) -> Result<(), String> {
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
    pub(super) fn migrate_mail_schema(mail_conn: &Connection) -> Result<(), String> {
        ensure_pending_tag_transfers_schema(mail_conn)?;
        ensure_pop3_uidls_schema(mail_conn)?;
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
    pub(super) fn open_existing_content_conn(
        &self,
    ) -> Result<Option<RefMut<'_, Connection>>, String> {
        Self::open_existing_content_conn_from(
            self.dir.as_deref(),
            self.read_only,
            &self.content_conn,
        )
    }

    pub(super) fn open_existing_content_conn_from<'a>(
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
}
