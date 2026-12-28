use std::collections::HashSet;

use rusqlite::{params, OptionalExtension};

use super::{delete_attachment_files, AccountDb, FolderRoleKind};
use crate::cache::{
    collect_attachment_paths, is_junk_folder, is_trash_folder, InboxNotifyBaseline, RemoteFolder,
    ARCHIVE_FOLDER_MATCH, JUNK_FOLDER_MATCH, SENT_FOLDER_MATCH, SPAM_FOLDER_MATCH,
    TRASH_FOLDER_MATCH,
};
use crate::config::SpecialFoldersConfig;
use crate::FolderSummary;

#[cfg(test)]
pub(super) fn infer_folder_role(name: &str, path: &str, is_inbox: bool) -> Option<String> {
    infer_folder_role_with_special(name, path, is_inbox, None)
}

pub(super) fn infer_folder_role_with_special(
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
    ) -> Result<Option<crate::cache::FolderRemoteCursor>, String> {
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

    pub(crate) fn inbox_notify_baseline(
        &self,
        local_folder_id: u32,
    ) -> Result<Option<InboxNotifyBaseline>, String> {
        let folder_row: Option<(u32, bool)> = self
            .mail_conn
            .query_row(
                "SELECT uid_validity, (UPPER(path) = 'INBOX' OR is_inbox = 1 OR name = '收件箱') FROM folders WHERE id = ?1",
                params![local_folder_id],
                |row| Ok((row.get::<_, u32>(0)?, row.get::<_, i32>(1)? != 0)),
            )
            .optional()
            .map_err(|e| format!("读取文件夹 UIDVALIDITY 失败: {e}"))?;
        let Some((uid_validity, is_inbox)) = folder_row else {
            return Ok(None);
        };
        if !is_inbox {
            return Ok(None);
        }
        let mut stmt = self
            .mail_conn
            .prepare("SELECT id, uid, date_ts FROM messages WHERE folder_id = ?1")
            .map_err(|e| format!("读取新信通知基线失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_folder_id], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| format!("遍历新信通知基线失败: {e}"))?;
        let mut existing_local_ids = HashSet::new();
        let mut max_uid = 0u32;
        let mut min_date_ts = 0i64;
        for row in rows {
            let (local_id, uid, date_ts) = row.map_err(|e| format!("解析新信通知基线失败: {e}"))?;
            existing_local_ids.insert(local_id);
            if uid > max_uid {
                max_uid = uid;
            }
            if date_ts > 0 && (min_date_ts == 0 || date_ts < min_date_ts) {
                min_date_ts = date_ts;
            }
        }
        Ok(Some(InboxNotifyBaseline {
            uid_validity,
            max_uid,
            min_date_ts,
            existing_local_ids,
        }))
    }

    pub(crate) fn list_new_unread_inbox_mails(
        &self,
        local_folder_id: u32,
        global_folder_id: u32,
        baseline: &InboxNotifyBaseline,
        require_uid_gt_max: bool,
        min_allowed_date_ts: Option<i64>,
    ) -> Result<Vec<crate::NewInboxMail>, String> {
        let after_validity: Option<u32> = self
            .mail_conn
            .query_row(
                "SELECT uid_validity FROM folders WHERE id = ?1",
                params![local_folder_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("读取同步后文件夹 UIDVALIDITY 失败: {e}"))?;
        let Some(after_validity) = after_validity else {
            return Ok(Vec::new());
        };
        if baseline.uid_validity != 0 && after_validity != baseline.uid_validity {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .mail_conn
            .prepare(
                "
                SELECT id, uid, message_id, remote_id, sender, subject, date_ts
                FROM messages
                WHERE folder_id = ?1 AND unread = 1
                ORDER BY date_ts DESC, uid DESC
                ",
            )
            .map_err(|e| format!("查询新未读邮件失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_folder_id], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })
            .map_err(|e| format!("遍历新未读邮件失败: {e}"))?;
        let mut out = Vec::new();
        for row in rows {
            let (local_id, uid, rfc_message_id, remote_id, sender, subject, date_ts) =
                row.map_err(|e| format!("解析新未读邮件失败: {e}"))?;
            if baseline.existing_local_ids.contains(&local_id) {
                continue;
            }
            if require_uid_gt_max && baseline.max_uid > 0 && uid <= baseline.max_uid {
                continue;
            }
            if min_allowed_date_ts.is_some_and(|floor| date_ts > 0 && date_ts < floor) {
                continue;
            }
            out.push(crate::NewInboxMail {
                account_id: self.account_id,
                folder_id: global_folder_id,
                message_id: self.encode(local_id)?,
                uid,
                rfc_message_id,
                remote_id,
                sender,
                subject,
                date_ts,
            });
        }
        Ok(out)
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
    ) -> Result<Vec<crate::cache::FilterCandidateRow>, String> {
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
                    crate::cache::FilterCandidateRow {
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

    pub(super) fn resolve_folder_path_ci(
        &self,
        target_path: &str,
    ) -> Result<Option<String>, String> {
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
}
