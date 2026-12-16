use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use super::{
    delete_attachment_files, write_attachment_file, AccountDb, MessageBodyMeta, PgpStatusUpdate,
    SqliteOpError,
};
use crate::cache::{collect_attachment_paths, CachedAttachmentInput};

impl AccountDb {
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

    pub(super) fn load_content_bodies_map(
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

    pub(super) fn delete_content_bodies_for_ids(&self, local_msg_ids: &[u32]) {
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
