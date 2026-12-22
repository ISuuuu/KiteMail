//! Global SQLite store (`global.db`) shared across all accounts:
//! `account_slots`, `store_meta`, `tags`, `user_contacts`, `templates`, `outbox`, `drafts`.

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use super::id_codec::MAX_SLOT;
use super::{StorageCoordinator, TagItem};
use crate::{LocalDraft, MailTemplate, OutboxItem, OutboxStatus, UserContact};

const CURRENT_GLOBAL_SCHEMA_VERSION: i32 = 2;

struct ImmediateTxGuard<'a> {
    conn: &'a Connection,
    committed: bool,
}

impl<'a> ImmediateTxGuard<'a> {
    fn begin(conn: &'a Connection) -> Result<Self, String> {
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| format!("开启全局库立即事务失败: {e}"))?;
        Ok(Self {
            conn,
            committed: false,
        })
    }

    fn commit(mut self) -> Result<(), String> {
        self.conn
            .execute_batch("COMMIT;")
            .map_err(|e| format!("提交全局库立即事务失败: {e}"))?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for ImmediateTxGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute_batch("ROLLBACK;");
        }
    }
}

pub(crate) struct GlobalDb {
    pub(crate) conn: Connection,
    read_only: bool,
}

impl GlobalDb {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let _lease = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| StorageCoordinator::global().acquire_write(p))
            .transpose()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建全局数据库目录失败 ({}): {e}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .map_err(|e| format!("打开全局数据库失败 ({}): {e}", path.display()))?;
        let db = Self {
            conn,
            read_only: false,
        };
        db.configure_and_migrate(true)?;
        Ok(db)
    }

    pub(crate) fn open_existing(path: &Path) -> Result<Self, String> {
        let _lease = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| StorageCoordinator::global().acquire_write(p))
            .transpose()?;
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)
            .map_err(|e| format!("打开已有全局数据库失败 ({}): {e}", path.display()))?;
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;",
        )
        .map_err(|e| format!("配置已有全局数据库失败: {e}"))?;
        let db = Self {
            conn,
            read_only: false,
        };
        db.migrate_schema()?;
        Ok(db)
    }

    pub(crate) fn open_read_only(path: &Path) -> Result<Self, String> {
        let _lease = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| StorageCoordinator::global().acquire_read(p))
            .transpose()?;
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)
            .map_err(|e| format!("以只读方式打开全局数据库失败 ({}): {e}", path.display()))?;
        conn.execute_batch("PRAGMA busy_timeout = 2000; PRAGMA query_only = ON;")
            .map_err(|e| format!("配置只读全局数据库失败: {e}"))?;
        Ok(Self {
            conn,
            read_only: true,
        })
    }

    pub(crate) fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("打开内存全局库失败: {e}"))?;
        let db = Self {
            conn,
            read_only: false,
        };
        db.configure_and_migrate(false)?;
        Ok(db)
    }

    fn configure_and_migrate(&self, enable_wal: bool) -> Result<(), String> {
        self.conn
            .execute_batch(
                "
                PRAGMA busy_timeout = 5000;
                PRAGMA foreign_keys = ON;
                PRAGMA synchronous = NORMAL;
                ",
            )
            .map_err(|e| format!("配置全局数据库参数失败: {e}"))?;
        if enable_wal {
            self.conn
                .execute_batch("PRAGMA journal_mode = WAL;")
                .map_err(|e| format!("启用全局库 WAL 模式失败: {e}"))?;
        }
        self.migrate_schema()
    }

    /// 幂等创建与升级 `global.db` 的全部表和新增列（新库建库与旧库重开共用）。
    fn migrate_schema(&self) -> Result<(), String> {
        let schema_version: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap_or(0);
        if schema_version >= CURRENT_GLOBAL_SCHEMA_VERSION {
            return Ok(());
        }

        self.conn
            .execute_batch(
                "

                CREATE TABLE IF NOT EXISTS store_meta (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS account_slots (
                    account_id INTEGER PRIMARY KEY,
                    slot INTEGER NOT NULL UNIQUE CHECK(slot BETWEEN 1 AND 254),
                    storage_dir TEXT NOT NULL DEFAULT ''
                );

                CREATE TABLE IF NOT EXISTS outbox (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    account_id INTEGER NOT NULL,
                    to_addr TEXT NOT NULL,
                    cc_addr TEXT NOT NULL DEFAULT '',
                    bcc_addr TEXT NOT NULL DEFAULT '',
                    subject TEXT NOT NULL,
                    body_text TEXT NOT NULL,
                    in_reply_to TEXT NOT NULL DEFAULT '',
                    attachment_paths_json TEXT NOT NULL DEFAULT '[]',
                    status TEXT NOT NULL DEFAULT 'queued',
                    last_error TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS drafts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    account_id INTEGER NOT NULL,
                    to_addr TEXT NOT NULL,
                    cc_addr TEXT NOT NULL DEFAULT '',
                    bcc_addr TEXT NOT NULL DEFAULT '',
                    subject TEXT NOT NULL,
                    body_text TEXT NOT NULL,
                    in_reply_to TEXT NOT NULL DEFAULT '',
                    attachment_paths_json TEXT NOT NULL DEFAULT '[]',
                    updated_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS user_contacts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    email TEXT NOT NULL UNIQUE,
                    display_name TEXT NOT NULL DEFAULT '',
                    notes TEXT NOT NULL DEFAULT '',
                    phone TEXT NOT NULL DEFAULT '',
                    organization TEXT NOT NULL DEFAULT '',
                    job_title TEXT NOT NULL DEFAULT '',
                    birthday TEXT NOT NULL DEFAULT '',
                    groups_json TEXT NOT NULL DEFAULT '[]',
                    created_at INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL DEFAULT 0
                );

                CREATE TABLE IF NOT EXISTS tags (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL UNIQUE,
                    color TEXT NOT NULL DEFAULT '#3584e4',
                    shortcut INTEGER
                );

                CREATE TABLE IF NOT EXISTS templates (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL,
                    to_addr TEXT NOT NULL DEFAULT '',
                    cc_addr TEXT NOT NULL DEFAULT '',
                    bcc_addr TEXT NOT NULL DEFAULT '',
                    subject TEXT NOT NULL DEFAULT '',
                    body_text TEXT NOT NULL DEFAULT '',
                    body_format TEXT NOT NULL DEFAULT '',
                    attachment_paths_json TEXT NOT NULL DEFAULT '[]',
                    created_at INTEGER NOT NULL
                );

                -- 过滤规则的自动转发去重：键为「账号 + 稳定邮件标识 + 规则 + 目标」。
                CREATE TABLE IF NOT EXISTS filter_forwards (
                    key TEXT PRIMARY KEY,
                    account_id INTEGER NOT NULL,
                    message_ref TEXT NOT NULL,
                    rule_key TEXT NOT NULL,
                    targets TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT 'queued',
                    outbox_id INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );

                -- 转发规则的起算时间：新加的转发只处理此后到达的邮件。
                CREATE TABLE IF NOT EXISTS filter_forward_starts (
                    rule_key TEXT PRIMARY KEY,
                    started_at INTEGER NOT NULL
                );

                -- 审计第 20 项：CardDAV 远端联系人缓存（按来源 ID 分组，远端 UID 定位）。
                CREATE TABLE IF NOT EXISTS remote_contacts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    source_id INTEGER NOT NULL,
                    remote_uid TEXT NOT NULL,
                    href TEXT NOT NULL DEFAULT '',
                    etag TEXT NOT NULL DEFAULT '',
                    display_name TEXT NOT NULL DEFAULT '',
                    email TEXT NOT NULL DEFAULT '',
                    phone TEXT NOT NULL DEFAULT '',
                    notes TEXT NOT NULL DEFAULT '',
                    organization TEXT NOT NULL DEFAULT '',
                    job_title TEXT NOT NULL DEFAULT '',
                    birthday TEXT NOT NULL DEFAULT '',
                    updated_at INTEGER NOT NULL DEFAULT 0,
                    UNIQUE(source_id, remote_uid, email)
                );
                ",
            )
            .map_err(|e| format!("初始化全局库表结构失败: {e}"))?;

        for (table, col, def) in [
            ("outbox", "cc_addr", "TEXT NOT NULL DEFAULT ''"),
            ("outbox", "bcc_addr", "TEXT NOT NULL DEFAULT ''"),
            ("outbox", "send_at", "INTEGER"),
            ("outbox", "from_addr", "TEXT NOT NULL DEFAULT ''"),
            ("outbox", "reply_to", "TEXT NOT NULL DEFAULT ''"),
            ("outbox", "body_format", "TEXT NOT NULL DEFAULT ''"),
            ("outbox", "body_html", "TEXT"),
            ("drafts", "cc_addr", "TEXT NOT NULL DEFAULT ''"),
            ("drafts", "bcc_addr", "TEXT NOT NULL DEFAULT ''"),
            ("drafts", "from_addr", "TEXT NOT NULL DEFAULT ''"),
            ("drafts", "reply_to", "TEXT NOT NULL DEFAULT ''"),
            ("drafts", "body_format", "TEXT NOT NULL DEFAULT ''"),
            ("user_contacts", "phone", "TEXT NOT NULL DEFAULT ''"),
            ("user_contacts", "organization", "TEXT NOT NULL DEFAULT ''"),
            ("user_contacts", "job_title", "TEXT NOT NULL DEFAULT ''"),
            ("user_contacts", "birthday", "TEXT NOT NULL DEFAULT ''"),
            ("user_contacts", "groups_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("remote_contacts", "href", "TEXT NOT NULL DEFAULT ''"),
            ("remote_contacts", "etag", "TEXT NOT NULL DEFAULT ''"),
            ("remote_contacts", "notes", "TEXT NOT NULL DEFAULT ''"),
            (
                "remote_contacts",
                "organization",
                "TEXT NOT NULL DEFAULT ''",
            ),
            ("remote_contacts", "job_title", "TEXT NOT NULL DEFAULT ''"),
            ("remote_contacts", "birthday", "TEXT NOT NULL DEFAULT ''"),
        ] {
            ensure_column(&self.conn, table, col, def)?;
        }

        self.conn
            .execute_batch(
                "
                CREATE INDEX IF NOT EXISTS idx_outbox_status_send_at
                    ON outbox(status, send_at);
                CREATE INDEX IF NOT EXISTS idx_outbox_account_id
                    ON outbox(account_id);
                CREATE INDEX IF NOT EXISTS idx_drafts_account_id
                    ON drafts(account_id);
                CREATE INDEX IF NOT EXISTS idx_filter_forwards_account_id
                    ON filter_forwards(account_id);
                ",
            )
            .map_err(|e| format!("创建全局库索引失败: {e}"))?;

        self.conn
            .execute(
                &format!("PRAGMA user_version = {CURRENT_GLOBAL_SCHEMA_VERSION}"),
                [],
            )
            .map_err(|e| format!("更新全局库版本失败: {e}"))?;

        Ok(())
    }

    pub(crate) fn checkpoint(&self) {
        if !self.read_only {
            let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }

    pub(crate) fn get_meta(&self, key: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT value FROM store_meta WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("读取全局元数据失败 ({key}): {e}"))
    }

    pub(crate) fn set_meta(&self, key: &str, value: &str) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO store_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|e| format!("写入全局元数据失败 ({key}): {e}"))?;
        Ok(())
    }

    pub(crate) fn list_account_slots(&self) -> Result<Vec<(u32, u8, String)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT account_id, slot, storage_dir FROM account_slots ORDER BY account_id ASC",
            )
            .map_err(|e| format!("查询账号槽位列表失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u8>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| format!("读取账号槽位列表失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析账号槽位列表失败: {e}"))?;
        Ok(rows)
    }

    pub(crate) fn ensure_account_slot(
        &self,
        account_id: u32,
        preferred_dir: Option<&str>,
    ) -> Result<(u8, String), String> {
        let _tx = if self.read_only {
            None
        } else {
            Some(ImmediateTxGuard::begin(&self.conn)?)
        };

        if let Some((slot, existing_dir)) = self
            .conn
            .query_row(
                "SELECT slot, storage_dir FROM account_slots WHERE account_id = ?1",
                params![account_id],
                |r| Ok((r.get::<_, u8>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| format!("查询账号槽位失败: {e}"))?
        {
            let dir = match preferred_dir.map(str::trim).filter(|s| !s.is_empty()) {
                Some(pref)
                    if existing_dir.is_empty()
                        || (existing_dir != pref
                            && existing_dir == format!("account_{account_id}")) =>
                {
                    if !self.read_only {
                        let _ = self.conn.execute(
                            "UPDATE account_slots SET storage_dir = ?1 WHERE account_id = ?2",
                            params![pref, account_id],
                        );
                    }
                    pref.to_string()
                }
                _ if !existing_dir.is_empty() => existing_dir,
                _ => preferred_dir
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("account_{account_id}")),
            };
            if let Some(tx) = _tx {
                tx.commit()?;
            }
            return Ok((slot, dir));
        }

        if self.read_only {
            return Err(format!("只读模式下找不到账号 #{account_id} 的存储槽位"));
        }

        let used_slots: Vec<u8> = {
            let mut stmt = self
                .conn
                .prepare("SELECT slot FROM account_slots ORDER BY slot ASC")
                .map_err(|e| format!("读取已占槽位失败: {e}"))?;
            let collected = stmt
                .query_map([], |r| r.get::<_, u8>(0))
                .map_err(|e| format!("遍历已占槽位失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("收集已占槽位失败: {e}"))?;
            collected
        };
        let next_slot = (1..=MAX_SLOT)
            .find(|s| !used_slots.contains(s))
            .ok_or_else(|| format!("本地账号槽位已满（最多支持 {MAX_SLOT} 个账号）"))?;
        let dir = preferred_dir
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("account_{account_id}"));

        self.conn
            .execute(
                "INSERT INTO account_slots (account_id, slot, storage_dir) VALUES (?1, ?2, ?3)",
                params![account_id, next_slot, dir],
            )
            .map_err(|e| format!("分配账号存储槽位失败: {e}"))?;

        if let Some(tx) = _tx {
            tx.commit()?;
        }

        Ok((next_slot, dir))
    }

    pub(crate) fn update_account_storage_dir(
        &self,
        account_id: u32,
        storage_dir: &str,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE account_slots SET storage_dir = ?1 WHERE account_id = ?2",
                params![storage_dir, account_id],
            )
            .map_err(|e| format!("更新账号存储目录失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn remove_account_records(
        &mut self,
        account_id: u32,
    ) -> Result<Option<String>, String> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("开启全局账号清理事务失败: {e}"))?;
        let storage_dir: Option<String> = tx
            .query_row(
                "SELECT storage_dir FROM account_slots WHERE account_id = ?1",
                params![account_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("查询账号存储目录失败: {e}"))?;
        tx.execute(
            "DELETE FROM outbox WHERE account_id = ?1",
            params![account_id],
        )
        .map_err(|e| format!("清理账号发件箱失败: {e}"))?;
        tx.execute(
            "DELETE FROM drafts WHERE account_id = ?1",
            params![account_id],
        )
        .map_err(|e| format!("清理账号草稿失败: {e}"))?;
        tx.execute(
            "DELETE FROM filter_forwards WHERE account_id = ?1",
            params![account_id],
        )
        .map_err(|e| format!("清理账号自动转发记录失败: {e}"))?;
        tx.execute(
            "DELETE FROM store_meta WHERE key LIKE ?1",
            params![format!("filter_state:{account_id}:%")],
        )
        .map_err(|e| format!("清理账号过滤水位失败: {e}"))?;
        tx.execute(
            "DELETE FROM account_slots WHERE account_id = ?1",
            params![account_id],
        )
        .map_err(|e| format!("清理账号槽位失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交全局账号清理事务失败: {e}"))?;
        Ok(storage_dir.filter(|s| !s.trim().is_empty()))
    }

    pub(crate) fn list_user_contacts(&self) -> Result<Vec<UserContact>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT id, email, display_name, notes, phone, organization, job_title, birthday, groups_json
                FROM user_contacts
                ORDER BY id ASC
                ",
            )
            .map_err(|e| format!("查询用户联系人失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let groups_json: String = row.get(8)?;
                let groups: Vec<String> = serde_json::from_str(&groups_json).unwrap_or_default();
                Ok(UserContact {
                    id: row.get::<_, i64>(0)? as u32,
                    email: row.get(1)?,
                    display_name: row.get(2)?,
                    notes: row.get(3)?,
                    phone: row.get(4)?,
                    organization: row.get(5)?,
                    job_title: row.get(6)?,
                    birthday: row.get(7)?,
                    groups,
                })
            })
            .map_err(|e| format!("读取用户联系人失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析用户联系人失败: {e}"))?;
        Ok(rows)
    }

    pub(crate) fn list_user_contact_emails_lower(&self) -> Vec<String> {
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT LOWER(TRIM(email)) FROM user_contacts WHERE TRIM(email) != ''")
        else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.filter_map(Result::ok).collect()
    }

    pub(crate) fn upsert_user_contact(&mut self, contact: &UserContact) -> Result<u32, String> {
        let email = contact.email.trim().to_string();
        if !email.contains('@') {
            return Err("邮箱地址不合法".to_string());
        }
        let now = chrono::Utc::now().timestamp();
        let display_name = contact.display_name.trim().to_string();
        let notes = contact.notes.clone();
        let phone = contact.phone.trim().to_string();
        let organization = contact.organization.trim().to_string();
        let job_title = contact.job_title.trim().to_string();
        let birthday = contact.birthday.trim().to_string();
        let groups_json =
            serde_json::to_string(&contact.groups).unwrap_or_else(|_| "[]".to_string());
        if contact.id == 0 {
            self.conn
                .execute(
                    "
                    INSERT INTO user_contacts (
                        email, display_name, notes, phone, organization, job_title, birthday, groups_json,
                        created_at, updated_at
                    )
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
                    ",
                    params![
                        email,
                        display_name,
                        notes,
                        phone,
                        organization,
                        job_title,
                        birthday,
                        groups_json,
                        now
                    ],
                )
                .map_err(|e| {
                    if format!("{e}").contains("UNIQUE") {
                        format!("已存在邮箱为 {email} 的联系人")
                    } else {
                        format!("保存联系人失败: {e}")
                    }
                })?;
            Ok(self.conn.last_insert_rowid() as u32)
        } else {
            self.conn
                .execute(
                    "
                    UPDATE user_contacts
                    SET email = ?1, display_name = ?2, notes = ?3,
                        phone = ?4, organization = ?5, job_title = ?6, birthday = ?7, groups_json = ?8,
                        updated_at = ?9
                    WHERE id = ?10
                    ",
                    params![
                        email,
                        display_name,
                        notes,
                        phone,
                        organization,
                        job_title,
                        birthday,
                        groups_json,
                        now,
                        contact.id
                    ],
                )
                .map_err(|e| {
                    if format!("{e}").contains("UNIQUE") {
                        format!("已存在邮箱为 {email} 的联系人")
                    } else {
                        format!("更新联系人失败: {e}")
                    }
                })?;
            Ok(contact.id)
        }
    }

    pub(crate) fn delete_user_contact(&mut self, contact_id: u32) -> Result<bool, String> {
        let affected = self
            .conn
            .execute(
                "DELETE FROM user_contacts WHERE id = ?1",
                params![contact_id],
            )
            .map_err(|e| format!("删除联系人失败: {e}"))?;
        Ok(affected > 0)
    }

    pub(crate) fn import_user_contacts(
        &mut self,
        contacts: &[UserContact],
    ) -> Result<(usize, usize), String> {
        if contacts.is_empty() {
            return Ok((0, 0));
        }
        let now = chrono::Utc::now().timestamp();
        let mut added = 0usize;
        let mut skipped = 0usize;
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("开启批量导入联系人事务失败: {e}"))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "
                    INSERT OR IGNORE INTO user_contacts (
                        email, display_name, notes, phone, organization, job_title, birthday, groups_json,
                        created_at, updated_at
                    )
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
                    ",
                )
                .map_err(|e| format!("准备批量导入联系人语句失败: {e}"))?;
            for contact in contacts {
                let email = contact.email.trim();
                if !email.contains('@') {
                    skipped += 1;
                    continue;
                }
                let groups_json =
                    serde_json::to_string(&contact.groups).unwrap_or_else(|_| "[]".to_string());
                let affected = stmt
                    .execute(params![
                        email,
                        contact.display_name.trim(),
                        contact.notes,
                        contact.phone.trim(),
                        contact.organization.trim(),
                        contact.job_title.trim(),
                        contact.birthday.trim(),
                        groups_json,
                        now
                    ])
                    .map_err(|e| format!("导入联系人失败: {e}"))?;
                if affected > 0 {
                    added += 1;
                } else {
                    skipped += 1;
                }
            }
        }
        tx.commit()
            .map_err(|e| format!("提交批量导入联系人事务失败: {e}"))?;
        Ok((added, skipped))
    }

    pub(crate) fn list_tags(&self) -> Result<Vec<TagItem>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT id, name, color, shortcut
                FROM tags
                ORDER BY CASE WHEN shortcut IS NULL THEN 1 ELSE 0 END, shortcut ASC, name COLLATE NOCASE ASC
                ",
            )
            .map_err(|e| format!("查询标签失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let id: i64 = row.get(0)?;
                let name: String = row.get(1)?;
                let color: String = row.get(2)?;
                let shortcut: Option<i64> = row.get(3)?;
                Ok(TagItem {
                    id: id.max(0) as u32,
                    name,
                    color,
                    shortcut: shortcut
                        .and_then(|s| u8::try_from(s).ok())
                        .filter(|s| (1..=9).contains(s)),
                })
            })
            .map_err(|e| format!("读取标签失败: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| format!("解析标签行失败: {e}"))?);
        }
        Ok(out)
    }

    pub(crate) fn upsert_tag(
        &mut self,
        id: Option<u32>,
        name: &str,
        color: &str,
        shortcut: Option<u8>,
    ) -> Result<(TagItem, Option<String>), String> {
        let clean_name = name.trim();
        if clean_name.is_empty() {
            return Err("标签名称不能为空".to_string());
        }
        if clean_name.contains(',') || clean_name.contains('"') {
            return Err("标签名称不能包含英文逗号或双引号".to_string());
        }
        let clean_color = if color.trim().starts_with('#') && color.trim().len() == 7 {
            color.trim().to_ascii_lowercase()
        } else {
            "#3584e4".to_string()
        };
        let clean_shortcut = shortcut.filter(|s| (1..=9).contains(s));
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("开启更新标签事务失败: {e}"))?;
        if let Some(sc) = clean_shortcut {
            tx.execute(
                "UPDATE tags SET shortcut = NULL WHERE shortcut = ?1 AND (?2 IS NULL OR id != ?2)",
                params![i64::from(sc), id.map(i64::from)],
            )
            .map_err(|e| format!("更新标签快捷键失败: {e}"))?;
        }
        let (tag_id, renamed_from) = match id {
            Some(existing_id) => {
                let old_name: String = tx
                    .query_row(
                        "SELECT name FROM tags WHERE id = ?1",
                        params![existing_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| format!("查询原标签失败: {e}"))?
                    .ok_or_else(|| "未找到要更新的标签".to_string())?;
                tx.execute(
                    "UPDATE tags SET name = ?1, color = ?2, shortcut = ?3 WHERE id = ?4",
                    params![
                        clean_name,
                        clean_color,
                        clean_shortcut.map(i64::from),
                        existing_id
                    ],
                )
                .map_err(|e| {
                    if format!("{e}").contains("UNIQUE") {
                        format!("已存在名为「{clean_name}」的标签")
                    } else {
                        format!("更新标签失败: {e}")
                    }
                })?;
                let renamed_from = (old_name != clean_name).then_some(old_name);
                (existing_id, renamed_from)
            }
            None => {
                tx.execute(
                    "INSERT INTO tags (name, color, shortcut) VALUES (?1, ?2, ?3)",
                    params![clean_name, clean_color, clean_shortcut.map(i64::from)],
                )
                .map_err(|e| {
                    if format!("{e}").contains("UNIQUE") {
                        format!("已存在名为「{clean_name}」的标签")
                    } else {
                        format!("创建标签失败: {e}")
                    }
                })?;
                (tx.last_insert_rowid().max(0) as u32, None)
            }
        };
        tx.commit()
            .map_err(|e| format!("提交更新标签事务失败: {e}"))?;
        Ok((
            TagItem {
                id: tag_id,
                name: clean_name.to_string(),
                color: clean_color,
                shortcut: clean_shortcut,
            },
            renamed_from,
        ))
    }

    pub(crate) fn delete_tag(&mut self, tag_id: u32) -> Result<Option<String>, String> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("开启删除标签事务失败: {e}"))?;
        let old_name: Option<String> = tx
            .query_row(
                "SELECT name FROM tags WHERE id = ?1",
                params![tag_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("查询待删除标签失败: {e}"))?;
        let Some(old_name) = old_name else {
            return Ok(None);
        };
        tx.execute("DELETE FROM tags WHERE id = ?1", params![tag_id])
            .map_err(|e| format!("删除标签失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交删除标签事务失败: {e}"))?;
        Ok(Some(old_name))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enqueue_outbox_from_draft(
        &mut self,
        account_id: u32,
        to_addr: &str,
        cc_addr: &str,
        bcc_addr: &str,
        subject: &str,
        body_text: &str,
        in_reply_to: &str,
        from_addr: &str,
        reply_to: &str,
        body_format: &str,
        body_html: Option<&str>,
        attachment_paths: &[String],
        created_at: i64,
        send_at: Option<i64>,
        local_draft_id: Option<u32>,
    ) -> Result<u32, String> {
        let paths_json = serde_json::to_string(attachment_paths)
            .map_err(|e| format!("序列化附件路径失败: {e}"))?;
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("启动发件事务失败: {e}"))?;
        tx.execute(
            "
            INSERT INTO outbox (
                account_id, to_addr, cc_addr, bcc_addr, subject, body_text, in_reply_to,
                from_addr, reply_to, body_format, body_html, attachment_paths_json, status, last_error,
                created_at, send_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'queued', '', ?13, ?14)
            ",
            params![
                account_id,
                to_addr,
                cc_addr,
                bcc_addr,
                subject,
                body_text,
                in_reply_to,
                from_addr,
                reply_to,
                body_format,
                body_html,
                paths_json,
                created_at,
                send_at
            ],
        )
        .map_err(|e| format!("写入发件箱持久化记录失败: {e}"))?;
        let id = tx.last_insert_rowid() as u32;
        if let Some(draft_id) = local_draft_id {
            tx.execute(
                "DELETE FROM drafts WHERE id = ?1 AND account_id = ?2",
                params![draft_id, account_id],
            )
            .map_err(|e| format!("交接草稿失败: {e}"))?;
        }
        tx.commit().map_err(|e| format!("提交发件事务失败: {e}"))?;
        Ok(id)
    }

    pub(crate) fn update_outbox_status(
        &mut self,
        outbox_id: u32,
        status: OutboxStatus,
        last_error: &str,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE outbox SET status = ?1, last_error = ?2 WHERE id = ?3",
                params![status.as_str(), last_error, outbox_id],
            )
            .map_err(|e| format!("更新发件箱状态失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn delete_outbox(&mut self, outbox_id: u32) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM outbox WHERE id = ?1", params![outbox_id])
            .map_err(|e| format!("删除发件箱记录失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn recover_interrupted_outbox(&self) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE outbox SET status = 'uncertain', last_error = ?1 WHERE status = 'sending'",
                ["发送期间客户端已退出，请先检查已发送邮件再决定是否重试"],
            )
            .map_err(|e| format!("恢复中断的发件箱记录失败: {e}"))?;
        Ok(())
    }

    /// 已记录的自动转发（去重键 → 状态）。`status` 取 `queued` / `sent` / `failed` / `uncertain`。
    pub(crate) fn filter_forwards(&self) -> Result<Vec<(String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, status FROM filter_forwards")
            .map_err(|e| format!("查询转发去重记录失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("遍历转发去重记录失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析转发去重记录失败: {e}"))?;
        Ok(rows)
    }

    /// 按去重键查询单条转发记录的 `(status, outbox_id)`。
    pub(crate) fn filter_forward_entry(&self, key: &str) -> Result<Option<(String, u32)>, String> {
        self.conn
            .query_row(
                "SELECT status, outbox_id FROM filter_forwards WHERE key = ?1",
                params![key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?)),
            )
            .optional()
            .map_err(|e| format!("查询转发去重状态失败: {e}"))
    }

    /// 记下一条自动转发（同一去重键只保留一条，状态更新为最新）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_filter_forward(
        &mut self,
        key: &str,
        account_id: u32,
        message_ref: &str,
        rule_key: &str,
        targets: &str,
        status: &str,
        outbox_id: u32,
        now: i64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "
                INSERT INTO filter_forwards (
                    key, account_id, message_ref, rule_key, targets, status, outbox_id,
                    created_at, updated_at
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
                ON CONFLICT(key) DO UPDATE SET
                    status = excluded.status,
                    outbox_id = excluded.outbox_id,
                    updated_at = excluded.updated_at
                ",
                params![
                    key,
                    account_id,
                    message_ref,
                    rule_key,
                    targets,
                    status,
                    outbox_id,
                    now
                ],
            )
            .map_err(|e| format!("写入转发去重记录失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn update_filter_forward_status(
        &mut self,
        key: &str,
        status: &str,
        now: i64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE filter_forwards SET status = ?1, updated_at = ?2 WHERE key = ?3",
                params![status, now, key],
            )
            .map_err(|e| format!("更新转发去重记录失败: {e}"))?;
        Ok(())
    }

    /// 转发规则的起算时间表。
    pub(crate) fn filter_forward_starts(&self) -> Result<Vec<(String, i64)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT rule_key, started_at FROM filter_forward_starts")
            .map_err(|e| format!("查询转发起算时间失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| format!("遍历转发起算时间失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析转发起算时间失败: {e}"))?;
        Ok(rows)
    }

    /// 为转发规则固定起算时间；已有记录保持不变并原样返回。
    pub(crate) fn ensure_filter_forward_start(
        &mut self,
        rule_key: &str,
        now: i64,
    ) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO filter_forward_starts (rule_key, started_at) VALUES (?1, ?2)",
                params![rule_key, now],
            )
            .map_err(|e| format!("写入转发起算时间失败: {e}"))?;
        self.conn
            .query_row(
                "SELECT started_at FROM filter_forward_starts WHERE rule_key = ?1",
                params![rule_key],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map_err(|e| format!("读取转发起算时间失败: {e}"))?
            .ok_or_else(|| "转发起算时间写入后仍缺失".to_string())
    }

    pub(crate) fn claim_outbox_for_delivery(
        &mut self,
        outbox_id: u32,
        now: i64,
    ) -> Result<Option<OutboxItem>, String> {
        let claimed = self
            .conn
            .execute(
                "
                UPDATE outbox SET status = 'sending', last_error = ''
                WHERE id = ?1 AND status = 'queued'
                  AND (send_at IS NULL OR send_at <= ?2)
                ",
                params![outbox_id, now],
            )
            .map_err(|e| format!("领取发件箱记录失败: {e}"))?;
        if claimed == 0 {
            return Ok(None);
        }
        self.load_outbox_row(outbox_id)
    }

    pub(crate) fn claim_outbox_for_retry(
        &mut self,
        outbox_id: u32,
    ) -> Result<Option<OutboxItem>, String> {
        let claimed = self
            .conn
            .execute(
                "
                UPDATE outbox SET status = 'sending', last_error = ''
                WHERE id = ?1 AND status IN ('queued', 'failed')
                ",
                params![outbox_id],
            )
            .map_err(|e| format!("领取发件箱记录失败: {e}"))?;
        if claimed == 0 {
            return Ok(None);
        }
        self.load_outbox_row(outbox_id)
    }

    fn load_outbox_row(&self, outbox_id: u32) -> Result<Option<OutboxItem>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT id, account_id, to_addr, cc_addr, bcc_addr, subject, body_text,
                       in_reply_to, from_addr, reply_to, attachment_paths_json, status, last_error,
                       body_html, body_format, send_at
                FROM outbox
                WHERE id = ?1
                ",
            )
            .map_err(|e| format!("查询发件箱失败: {e}"))?;
        let rows = stmt
            .query_map(params![outbox_id], |row| {
                let paths_json: String = row.get(10)?;
                let attachment_paths: Vec<String> =
                    serde_json::from_str(&paths_json).unwrap_or_default();
                let status_str: String = row.get(11)?;
                Ok(OutboxItem {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    to_addr: row.get(2)?,
                    cc_addr: row.get(3)?,
                    bcc_addr: row.get(4)?,
                    subject: row.get(5)?,
                    body_text: row.get(6)?,
                    in_reply_to: row.get(7)?,
                    from_addr: row.get(8)?,
                    reply_to: row.get(9)?,
                    body_format: row.get(14)?,
                    attachment_paths,
                    status: OutboxStatus::from_str(&status_str),
                    last_error: row.get(12)?,
                    body_html: row.get(13)?,
                    send_at: row.get(15)?,
                })
            })
            .map_err(|e| format!("读取发件箱失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析发件箱行失败: {e}"))?;
        Ok(rows.into_iter().next())
    }

    pub(crate) fn load_outbox_status(
        &self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<Option<OutboxStatus>, String> {
        self.conn
            .query_row(
                "SELECT status FROM outbox WHERE id = ?1 AND account_id = ?2",
                params![outbox_id, account_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map(|opt| opt.map(|s| OutboxStatus::from_str(&s)))
            .map_err(|e| format!("查询发件箱状态失败: {e}"))
    }

    pub(crate) fn list_due_queued_ids(
        &self,
        account_id: Option<u32>,
        now: i64,
    ) -> Result<Vec<(u32, u32)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT account_id, id
                FROM outbox
                WHERE status = 'queued'
                  AND (send_at IS NULL OR send_at <= ?1)
                  AND (?2 IS NULL OR account_id = ?2)
                ORDER BY id ASC
                ",
            )
            .map_err(|e| format!("查询到期发件箱失败: {e}"))?;
        let rows = stmt
            .query_map(params![now, account_id], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?))
            })
            .map_err(|e| format!("读取到期发件箱失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析到期发件箱行失败: {e}"))?;
        Ok(rows)
    }

    pub(crate) fn next_queued_send_at(&self, now: i64) -> Result<Option<i64>, String> {
        self.conn
            .query_row(
                "
                SELECT MIN(send_at)
                FROM outbox
                WHERE status = 'queued' AND send_at IS NOT NULL AND send_at > ?1
                ",
                params![now],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map_err(|e| format!("查询下一个定时发送时间失败: {e}"))
    }

    pub(crate) fn undo_queued_outbox(
        &mut self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<Option<u32>, String> {
        self.restore_outbox_to_draft_inner(account_id, outbox_id, false)
    }

    pub(crate) fn restore_outbox_to_draft(
        &mut self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<Option<u32>, String> {
        self.restore_outbox_to_draft_inner(account_id, outbox_id, true)
    }

    fn restore_outbox_to_draft_inner(
        &mut self,
        account_id: u32,
        outbox_id: u32,
        include_failed: bool,
    ) -> Result<Option<u32>, String> {
        let status_filter = if include_failed {
            "status IN ('queued', 'failed')"
        } else {
            "status = 'queued'"
        };
        let insert_sql = format!(
            "INSERT INTO drafts (account_id, to_addr, cc_addr, bcc_addr, subject, body_text, in_reply_to, from_addr, reply_to, body_format, attachment_paths_json, updated_at)
             SELECT account_id, to_addr, cc_addr, bcc_addr, subject, body_text, in_reply_to, from_addr, reply_to, body_format, attachment_paths_json, ?3
             FROM outbox WHERE id = ?1 AND account_id = ?2 AND {status_filter}"
        );
        let delete_sql =
            format!("DELETE FROM outbox WHERE id = ?1 AND account_id = ?2 AND {status_filter}");
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("撤销发送事务失败: {e}"))?;
        let inserted = tx
            .execute(
                &insert_sql,
                params![outbox_id, account_id, chrono::Utc::now().timestamp()],
            )
            .map_err(|e| format!("恢复草稿失败: {e}"))?;
        if inserted == 0 {
            return Ok(None);
        }
        let draft_id = tx.last_insert_rowid() as u32;
        tx.execute(&delete_sql, params![outbox_id, account_id])
            .map_err(|e| format!("撤销发件箱记录失败: {e}"))?;
        tx.commit().map_err(|e| format!("提交撤销发送失败: {e}"))?;
        Ok(Some(draft_id))
    }

    pub(crate) fn delete_queued_outbox(&mut self, outbox_id: u32) -> Result<bool, String> {
        let deleted = self
            .conn
            .execute(
                "DELETE FROM outbox WHERE id = ?1 AND status = 'queued'",
                params![outbox_id],
            )
            .map_err(|e| format!("删除发件箱记录失败: {e}"))?;
        Ok(deleted > 0)
    }

    pub(crate) fn delete_removable_outbox(
        &mut self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<bool, String> {
        let deleted = self
            .conn
            .execute(
                "DELETE FROM outbox WHERE id = ?1 AND account_id = ?2 AND status IN ('queued', 'failed', 'uncertain')",
                params![outbox_id, account_id],
            )
            .map_err(|e| format!("删除发件箱记录失败: {e}"))?;
        Ok(deleted > 0)
    }

    pub(crate) fn list_outbox(&self, account_id: u32) -> Result<Vec<OutboxItem>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT id, account_id, to_addr, cc_addr, bcc_addr, subject, body_text,
                       in_reply_to, from_addr, reply_to, attachment_paths_json, status, last_error,
                       body_html, body_format, send_at
                FROM outbox
                WHERE account_id = ?1
                ORDER BY id DESC
                ",
            )
            .map_err(|e| format!("查询发件箱失败: {e}"))?;

        let rows = stmt
            .query_map(params![account_id], |row| {
                let paths_json: String = row.get(10)?;
                let attachment_paths: Vec<String> =
                    serde_json::from_str(&paths_json).unwrap_or_default();
                let status_str: String = row.get(11)?;
                Ok(OutboxItem {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    to_addr: row.get(2)?,
                    cc_addr: row.get(3)?,
                    bcc_addr: row.get(4)?,
                    subject: row.get(5)?,
                    body_text: row.get(6)?,
                    in_reply_to: row.get(7)?,
                    from_addr: row.get(8)?,
                    reply_to: row.get(9)?,
                    body_format: row.get(14)?,
                    attachment_paths,
                    status: OutboxStatus::from_str(&status_str),
                    last_error: row.get(12)?,
                    body_html: row.get(13)?,
                    send_at: row.get(15)?,
                })
            })
            .map_err(|e| format!("读取发件箱失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析发件箱行失败: {e}"))?;
        Ok(rows)
    }

    pub(crate) fn upsert_draft(&mut self, draft: &LocalDraft) -> Result<u32, String> {
        let paths_json = serde_json::to_string(&draft.attachment_paths)
            .map_err(|e| format!("序列化草稿附件路径失败: {e}"))?;
        if draft.id == 0 {
            self.conn
                .execute(
                    "
                    INSERT INTO drafts (
                        account_id, to_addr, cc_addr, bcc_addr, subject, body_text,
                        in_reply_to, from_addr, reply_to, body_format,
                        attachment_paths_json, updated_at
                    )
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                    ",
                    params![
                        draft.account_id,
                        draft.to_addr,
                        draft.cc_addr,
                        draft.bcc_addr,
                        draft.subject,
                        draft.body_text,
                        draft.in_reply_to,
                        draft.from_addr,
                        draft.reply_to,
                        draft.body_format,
                        paths_json,
                        draft.updated_at
                    ],
                )
                .map_err(|e| format!("保存草稿失败: {e}"))?;
            Ok(self.conn.last_insert_rowid() as u32)
        } else {
            self.conn
                .execute(
                    "
                    UPDATE drafts
                    SET account_id = ?1, to_addr = ?2, cc_addr = ?3, bcc_addr = ?4,
                        subject = ?5, body_text = ?6, in_reply_to = ?7,
                        from_addr = ?8, reply_to = ?9, body_format = ?10,
                        attachment_paths_json = ?11, updated_at = ?12
                    WHERE id = ?13
                    ",
                    params![
                        draft.account_id,
                        draft.to_addr,
                        draft.cc_addr,
                        draft.bcc_addr,
                        draft.subject,
                        draft.body_text,
                        draft.in_reply_to,
                        draft.from_addr,
                        draft.reply_to,
                        draft.body_format,
                        paths_json,
                        draft.updated_at,
                        draft.id
                    ],
                )
                .map_err(|e| format!("更新草稿失败: {e}"))?;
            Ok(draft.id)
        }
    }

    pub(crate) fn referenced_attachment_paths(&self) -> Result<Vec<String>, String> {
        let mut stmt = self.conn.prepare(
            "SELECT attachment_paths_json FROM drafts UNION ALL SELECT attachment_paths_json FROM outbox UNION ALL SELECT attachment_paths_json FROM templates"
        ).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        let mut paths = Vec::new();
        for row in rows {
            let json = row.map_err(|e| e.to_string())?;
            let parsed: Vec<String> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
            paths.extend(parsed);
        }
        Ok(paths)
    }

    pub(crate) fn list_drafts(&self) -> Result<Vec<LocalDraft>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT id, account_id, to_addr, cc_addr, bcc_addr, subject, body_text,
                       in_reply_to, from_addr, reply_to, attachment_paths_json, updated_at,
                       body_format
                FROM drafts
                ORDER BY updated_at DESC, id DESC
                ",
            )
            .map_err(|e| format!("查询本地草稿失败: {e}"))?;

        let rows = stmt
            .query_map([], |row| {
                let paths_json: String = row.get(10)?;
                let attachment_paths: Vec<String> =
                    serde_json::from_str(&paths_json).unwrap_or_default();
                Ok(LocalDraft {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    to_addr: row.get(2)?,
                    cc_addr: row.get(3)?,
                    bcc_addr: row.get(4)?,
                    subject: row.get(5)?,
                    body_text: row.get(6)?,
                    in_reply_to: row.get(7)?,
                    from_addr: row.get(8)?,
                    reply_to: row.get(9)?,
                    attachment_paths,
                    updated_at: row.get(11)?,
                    body_format: row.get(12)?,
                })
            })
            .map_err(|e| format!("读取本地草稿失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析本地草稿失败: {e}"))?;
        Ok(rows)
    }

    pub(crate) fn load_draft(&self, draft_id: u32) -> Result<Option<LocalDraft>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT id, account_id, to_addr, cc_addr, bcc_addr, subject, body_text,
                       in_reply_to, from_addr, reply_to, attachment_paths_json, updated_at,
                       body_format
                FROM drafts
                WHERE id = ?1
                ",
            )
            .map_err(|e| format!("查询本地草稿失败: {e}"))?;
        let rows = stmt
            .query_map(params![draft_id], |row| {
                let paths_json: String = row.get(10)?;
                let attachment_paths: Vec<String> =
                    serde_json::from_str(&paths_json).unwrap_or_default();
                Ok(LocalDraft {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    to_addr: row.get(2)?,
                    cc_addr: row.get(3)?,
                    bcc_addr: row.get(4)?,
                    subject: row.get(5)?,
                    body_text: row.get(6)?,
                    in_reply_to: row.get(7)?,
                    from_addr: row.get(8)?,
                    reply_to: row.get(9)?,
                    attachment_paths,
                    updated_at: row.get(11)?,
                    body_format: row.get(12)?,
                })
            })
            .map_err(|e| format!("读取本地草稿失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析本地草稿失败: {e}"))?;
        Ok(rows.into_iter().next())
    }

    pub(crate) fn list_templates(&self) -> Result<Vec<MailTemplate>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT id, name, to_addr, cc_addr, bcc_addr, subject, body_text,
                       body_format, attachment_paths_json, created_at
                FROM templates
                ORDER BY created_at DESC, id DESC
                ",
            )
            .map_err(|e| format!("查询写信模板失败: {e}"))?;

        let rows = stmt
            .query_map([], |row| {
                let paths_json: String = row.get(8)?;
                let attachment_paths: Vec<String> =
                    serde_json::from_str(&paths_json).unwrap_or_default();
                Ok(MailTemplate {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    to_addr: row.get(2)?,
                    cc_addr: row.get(3)?,
                    bcc_addr: row.get(4)?,
                    subject: row.get(5)?,
                    body_text: row.get(6)?,
                    body_format: row.get(7)?,
                    attachment_paths,
                    created_at: row.get(9)?,
                })
            })
            .map_err(|e| format!("读取写信模板失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析写信模板失败: {e}"))?;
        Ok(rows)
    }

    pub(crate) fn upsert_template(&mut self, template: &MailTemplate) -> Result<u32, String> {
        let paths_json =
            serde_json::to_string(&template.attachment_paths).unwrap_or_else(|_| "[]".to_string());
        if template.id == 0 {
            self.conn
                .execute(
                    "
                    INSERT INTO templates (
                        name, to_addr, cc_addr, bcc_addr, subject, body_text,
                        body_format, attachment_paths_json, created_at
                    )
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                    ",
                    params![
                        template.name,
                        template.to_addr,
                        template.cc_addr,
                        template.bcc_addr,
                        template.subject,
                        template.body_text,
                        template.body_format,
                        paths_json,
                        template.created_at
                    ],
                )
                .map_err(|e| format!("保存写信模板失败: {e}"))?;
            return Ok(self.conn.last_insert_rowid() as u32);
        }
        self.conn
            .execute(
                "
                UPDATE templates
                SET name = ?2, to_addr = ?3, cc_addr = ?4, bcc_addr = ?5, subject = ?6,
                    body_text = ?7, body_format = ?8, attachment_paths_json = ?9,
                    created_at = ?10
                WHERE id = ?1
                ",
                params![
                    template.id,
                    template.name,
                    template.to_addr,
                    template.cc_addr,
                    template.bcc_addr,
                    template.subject,
                    template.body_text,
                    template.body_format,
                    paths_json,
                    template.created_at
                ],
            )
            .map_err(|e| format!("更新写信模板失败: {e}"))?;
        Ok(template.id)
    }

    pub(crate) fn delete_template(&mut self, template_id: u32) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM templates WHERE id = ?1", params![template_id])
            .map_err(|e| format!("删除写信模板失败: {e}"))?;
        Ok(())
    }

    pub(crate) fn delete_draft(&mut self, draft_id: u32) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM drafts WHERE id = ?1", params![draft_id])
            .map_err(|e| format!("删除草稿失败: {e}"))?;
        Ok(())
    }
}

/// 一条待写入 `remote_contacts` 的远端联系人（`remote_uid` 为 CardDAV vCard UID 或资源地址）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteContactRow {
    pub remote_uid: String,
    pub href: String,
    pub etag: String,
    pub display_name: String,
    pub email: String,
    pub phone: String,
    pub notes: String,
    pub organization: String,
    pub job_title: String,
    pub birthday: String,
}

/// 从 `remote_contacts` 读取的完整远端联系人记录（含来源 ID 与同步元数据）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteContactRecord {
    pub source_id: u32,
    pub remote_uid: String,
    pub href: String,
    pub etag: String,
    pub display_name: String,
    pub email: String,
    pub phone: String,
    pub notes: String,
    pub organization: String,
    pub job_title: String,
    pub birthday: String,
}

impl GlobalDb {
    /// 整体替换某个 CardDAV 来源的远端联系人缓存（事务内先删后插）。
    pub(crate) fn replace_remote_contacts(
        &mut self,
        source_id: u32,
        rows: &[RemoteContactRow],
    ) -> Result<usize, String> {
        let now = chrono::Utc::now().timestamp();
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("开启远端联系人替换事务失败: {e}"))?;
        tx.execute(
            "DELETE FROM remote_contacts WHERE source_id = ?1",
            params![source_id],
        )
        .map_err(|e| format!("清理旧远端联系人失败: {e}"))?;
        let mut inserted = 0usize;
        for row in rows {
            let email = row.email.trim().to_string();
            if !email.contains('@') {
                continue;
            }
            let affected = tx
                .execute(
                    "
                    INSERT OR IGNORE INTO remote_contacts (
                        source_id, remote_uid, href, etag, display_name, email, phone,
                        notes, organization, job_title, birthday, updated_at
                    )
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                    ",
                    params![
                        source_id,
                        row.remote_uid.trim(),
                        row.href.trim(),
                        row.etag.trim(),
                        row.display_name.trim(),
                        email,
                        row.phone.trim(),
                        row.notes.trim(),
                        row.organization.trim(),
                        row.job_title.trim(),
                        row.birthday.trim(),
                        now
                    ],
                )
                .map_err(|e| format!("写入远端联系人失败: {e}"))?;
            inserted += usize::from(affected > 0);
        }
        tx.commit()
            .map_err(|e| format!("提交远端联系人替换事务失败: {e}"))?;
        Ok(inserted)
    }

    /// 读取给定启用来源集合的远端联系人（按来源 + UID + 邮箱排序保证稳定）。
    #[cfg(test)]
    pub(crate) fn list_remote_contacts(
        &self,
        enabled_source_ids: &[u32],
    ) -> Result<Vec<UserContact>, String> {
        if enabled_source_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique_ids: Vec<u32> = enabled_source_ids.to_vec();
        unique_ids.sort_unstable();
        unique_ids.dedup();
        let placeholders = vec!["?"; unique_ids.len()].join(", ");
        let sql = format!(
            "
            SELECT display_name, email, phone
            FROM remote_contacts
            WHERE source_id IN ({placeholders})
            ORDER BY source_id ASC, remote_uid ASC, email ASC
            "
        );
        let args: Vec<rusqlite::types::Value> = unique_ids
            .into_iter()
            .map(|id| i64::from(id).into())
            .collect();
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("查询远端联系人失败: {e}"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                Ok(UserContact {
                    id: 0,
                    display_name: row.get::<_, String>(0)?,
                    email: row.get::<_, String>(1)?,
                    phone: row.get::<_, String>(2)?,
                    ..UserContact::default()
                })
            })
            .map_err(|e| format!("读取远端联系人失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析远端联系人失败: {e}"))?;
        Ok(rows)
    }

    /// 读取给定启用来源集合的完整远端联系人记录（含 `href` / `etag` 等同步元数据）。
    pub(crate) fn list_remote_contact_records(
        &self,
        enabled_source_ids: &[u32],
    ) -> Result<Vec<RemoteContactRecord>, String> {
        if enabled_source_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique_ids: Vec<u32> = enabled_source_ids.to_vec();
        unique_ids.sort_unstable();
        unique_ids.dedup();
        let placeholders = vec!["?"; unique_ids.len()].join(", ");
        let sql = format!(
            "
            SELECT source_id, remote_uid, href, etag, display_name, email, phone,
                   notes, organization, job_title, birthday
            FROM remote_contacts
            WHERE source_id IN ({placeholders})
            ORDER BY source_id ASC, remote_uid ASC, email ASC
            "
        );
        let args: Vec<rusqlite::types::Value> = unique_ids
            .into_iter()
            .map(|id| i64::from(id).into())
            .collect();
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("查询远端联系人记录失败: {e}"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                Ok(RemoteContactRecord {
                    source_id: row.get::<_, i64>(0)?.max(0) as u32,
                    remote_uid: row.get::<_, String>(1)?,
                    href: row.get::<_, String>(2)?,
                    etag: row.get::<_, String>(3)?,
                    display_name: row.get::<_, String>(4)?,
                    email: row.get::<_, String>(5)?,
                    phone: row.get::<_, String>(6)?,
                    notes: row.get::<_, String>(7)?,
                    organization: row.get::<_, String>(8)?,
                    job_title: row.get::<_, String>(9)?,
                    birthday: row.get::<_, String>(10)?,
                })
            })
            .map_err(|e| format!("读取远端联系人记录失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析远端联系人记录失败: {e}"))?;
        Ok(rows)
    }

    /// 按 `(source_id, remote_uid)` 或 `(source_id, href)` 更新/替换单条远端联系人记录。
    pub(crate) fn upsert_remote_contact_row(
        &mut self,
        source_id: u32,
        row: &RemoteContactRow,
    ) -> Result<(), String> {
        let email = row.email.trim();
        if !email.contains('@') {
            return Err("邮箱地址不合法".to_string());
        }
        let remote_uid = row.remote_uid.trim();
        let href = row.href.trim();
        let now = chrono::Utc::now().timestamp();
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("开启更新远端联系人事务失败: {e}"))?;
        if !href.is_empty() || !remote_uid.is_empty() {
            tx.execute(
                "
                DELETE FROM remote_contacts
                WHERE source_id = ?1
                  AND ((?2 != '' AND href = ?2) OR (?3 != '' AND remote_uid = ?3))
                ",
                params![source_id, href, remote_uid],
            )
            .map_err(|e| format!("清理旧远端联系人记录失败: {e}"))?;
        }
        tx.execute(
            "
            INSERT OR REPLACE INTO remote_contacts (
                source_id, remote_uid, href, etag, display_name, email, phone,
                notes, organization, job_title, birthday, updated_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
            ",
            params![
                source_id,
                remote_uid,
                href,
                row.etag.trim(),
                row.display_name.trim(),
                email,
                row.phone.trim(),
                row.notes.trim(),
                row.organization.trim(),
                row.job_title.trim(),
                row.birthday.trim(),
                now
            ],
        )
        .map_err(|e| format!("写入远端联系人记录失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交更新远端联系人事务失败: {e}"))?;
        Ok(())
    }

    /// 按 `(source_id, href)` 删除单条远端联系人缓存记录，返回是否实际删除。
    pub(crate) fn delete_remote_contact_row(
        &mut self,
        source_id: u32,
        href: &str,
    ) -> Result<bool, String> {
        let href = href.trim();
        if href.is_empty() {
            return Ok(false);
        }
        let affected = self
            .conn
            .execute(
                "DELETE FROM remote_contacts WHERE source_id = ?1 AND href = ?2",
                params![source_id, href],
            )
            .map_err(|e| format!("删除远端联系人记录失败: {e}"))?;
        Ok(affected > 0)
    }

    /// 删除某个来源的全部远端联系人缓存（删除来源时调用）。
    pub(crate) fn delete_remote_contacts_for_source(
        &mut self,
        source_id: u32,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "DELETE FROM remote_contacts WHERE source_id = ?1",
                params![source_id],
            )
            .map_err(|e| format!("删除远端联系人缓存失败: {e}"))?;
        Ok(())
    }
}

pub(crate) fn ensure_column(
    conn: &Connection,
    table: &str,
    col: &str,
    def: &str,
) -> Result<(), String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| format!("读取表结构失败: {e}"))?;
    let exists = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| format!("遍历表字段失败: {e}"))?
        .filter_map(Result::ok)
        .any(|name| name == col);
    if !exists {
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"), [])
            .map_err(|e| format!("迁移字段 {table}.{col} 失败: {e}"))?;
    }
    Ok(())
}
