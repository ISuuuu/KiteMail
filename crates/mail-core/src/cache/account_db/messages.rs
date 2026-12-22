use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension};

use super::tags_rules::{merge_tags_csv, normalize_pending_rfc_id, PENDING_TAG_TRANSFER_TTL_SECS};
use super::{
    decode_pgp_status, decode_receipt_request, decode_sender_check, delete_attachment_files,
    AccountDb, MessageBodyMeta, PgpStatusUpdate, SqliteOpError,
};
use crate::cache::{
    collect_attachment_paths, extract_rfc_message_ids, normalize_thread_subject,
    sync_message_rfc_refs, CachedHeaderInput,
};
use crate::{FetchedMessageBody, FolderSummary, MessageDetail, MessageSummary};

impl AccountDb {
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
        let invite = match thread_messages.iter().find(|m| m.id == ext_id) {
            Some(anchor) => anchor.invite.clone(),
            None => self.detect_invite(&body_text, &attachments),
        };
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
            invite,
        };
        Ok(Some((detail, uid, body_loaded)))
    }

    pub(super) fn detect_invite(
        &self,
        body_text: &str,
        attachments: &[crate::AttachmentMeta],
    ) -> Option<crate::invite::Invite> {
        let mut ics_payloads: Vec<Vec<u8>> = Vec::new();
        for att in attachments {
            let is_ics = att.filename.to_ascii_lowercase().ends_with(".ics")
                || att.mime_type.eq_ignore_ascii_case("text/calendar");
            if !is_ics || !att.downloaded || att.size_bytes > crate::invite::MAX_ICS {
                continue;
            }
            let Some((_, local_att_id)) = crate::cache::decode_scoped_id(att.id) else {
                continue;
            };
            // 读取附件失败时安全跳过，避免影响整封邮件加载。
            if let Ok(Some((_, _, bytes))) = self.get_attachment_bytes(local_att_id) {
                ics_payloads.push(bytes);
            }
        }
        let slices: Vec<&[u8]> = ics_payloads.iter().map(Vec::as_slice).collect();
        crate::invite::detect_from_body_and_ics_bytes(body_text, &slices)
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

    /// 为 POP3 账号幂等初始化标准本地文件夹（不删除用户已有文件夹，也不将 `uid_validity` 留为 0 以免触发历史拉取）。
    pub(crate) fn ensure_pop3_standard_folders(&mut self) -> Result<Vec<FolderSummary>, String> {
        const STANDARD_FOLDERS: [(&str, &str, i32); 6] = [
            ("收件箱", "INBOX", 1),
            ("已发送", "Sent", 0),
            ("草稿箱", "Drafts", 0),
            ("已删除", "Trash", 0),
            ("垃圾邮件", "Junk", 0),
            ("归档", "Archive", 0),
        ];
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启初始化 POP3 标准文件夹事务失败: {e}"))?;
        for (name, path, is_inbox) in STANDARD_FOLDERS {
            tx.execute(
                "
                INSERT INTO folders (name, path, uid_validity, unread_count, total_count, is_inbox, has_more_remote, remote_next_link)
                VALUES (?1, ?2, 1, 0, 0, ?3, 0, '')
                ON CONFLICT(path) DO UPDATE SET
                    is_inbox = CASE WHEN excluded.is_inbox = 1 THEN 1 ELSE folders.is_inbox END,
                    uid_validity = CASE WHEN folders.uid_validity = 0 THEN 1 ELSE folders.uid_validity END,
                    has_more_remote = 0
                ",
                params![name, path, is_inbox],
            )
            .map_err(|e| format!("初始化 POP3 标准文件夹失败 ({path}): {e}"))?;
        }
        tx.commit()
            .map_err(|e| format!("提交初始化 POP3 标准文件夹事务失败: {e}"))?;
        self.list_folders()
    }

    pub(crate) fn create_local_folder(
        &mut self,
        folder_path: &str,
    ) -> Result<Vec<FolderSummary>, String> {
        let trimmed = folder_path.trim();
        if trimmed.is_empty() {
            return Err("文件夹名称不能为空".to_string());
        }
        if self.resolve_folder_path_ci(trimmed)?.is_some() {
            return Err(format!("文件夹「{trimmed}」已存在"));
        }
        let leaf = trimmed.rsplit(['/', '.']).next().unwrap_or(trimmed).trim();
        let display = if leaf.is_empty() { trimmed } else { leaf };
        let is_inbox = i32::from(trimmed.eq_ignore_ascii_case("INBOX"));
        self.mail_conn
            .execute(
                "
                INSERT INTO folders (name, path, uid_validity, unread_count, total_count, is_inbox, has_more_remote, remote_next_link)
                VALUES (?1, ?2, 1, 0, 0, ?3, 0, '')
                ",
                params![display, trimmed, is_inbox],
            )
            .map_err(|e| format!("创建本地文件夹失败 ({trimmed}): {e}"))?;
        self.list_folders()
    }

    pub(crate) fn list_seen_pop3_uidls(&self) -> Result<HashSet<String>, String> {
        let mut stmt = self
            .mail_conn
            .prepare("SELECT pop3_uidl FROM pop3_uidls")
            .map_err(|e| format!("查询 POP3 已同步 UIDL 失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| format!("读取 POP3 已同步 UIDL 失败: {e}"))?;
        rows.collect::<Result<HashSet<String>, _>>()
            .map_err(|e| format!("解析 POP3 已同步 UIDL 失败: {e}"))
    }

    pub(crate) fn list_pending_delete_pop3_uidls(&self) -> Result<HashSet<String>, String> {
        let mut stmt = self
            .mail_conn
            .prepare("SELECT pop3_uidl FROM pop3_uidls WHERE deleted_on_server = 0")
            .map_err(|e| format!("查询 POP3 待删 UIDL 失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| format!("读取 POP3 待删 UIDL 失败: {e}"))?;
        rows.collect::<Result<HashSet<String>, _>>()
            .map_err(|e| format!("解析 POP3 待删 UIDL 失败: {e}"))
    }

    pub(crate) fn record_pop3_uidls(
        &mut self,
        uidls: &[&str],
        first_seen_ts: i64,
        deleted_on_server: bool,
    ) -> Result<(), String> {
        if uidls.is_empty() {
            return Ok(());
        }
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启写入 POP3 UIDL 游标事务失败: {e}"))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "
                    INSERT INTO pop3_uidls (pop3_uidl, first_seen_ts, deleted_on_server)
                    VALUES (?1, ?2, ?3)
                    ON CONFLICT(pop3_uidl) DO UPDATE SET
                        deleted_on_server = MAX(pop3_uidls.deleted_on_server, excluded.deleted_on_server)
                    ",
                )
                .map_err(|e| format!("准备写入 POP3 UIDL 语句失败: {e}"))?;
            let deleted_flag = i32::from(deleted_on_server);
            for &uidl in uidls {
                if uidl.trim().is_empty() {
                    continue;
                }
                stmt.execute(params![uidl, first_seen_ts, deleted_flag])
                    .map_err(|e| format!("写入 POP3 UIDL 失败 ({uidl}): {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("提交 POP3 UIDL 游标事务失败: {e}"))
    }

    pub(crate) fn list_pop3_uidls_due_for_delete(
        &self,
        cutoff_ts: i64,
    ) -> Result<Vec<String>, String> {
        let mut stmt = self
            .mail_conn
            .prepare(
                "
                SELECT pop3_uidl
                FROM pop3_uidls
                WHERE deleted_on_server = 0 AND first_seen_ts <= ?1
                ORDER BY first_seen_ts ASC, pop3_uidl ASC
                ",
            )
            .map_err(|e| format!("查询 POP3 到期清理 UIDL 失败: {e}"))?;
        let rows = stmt
            .query_map(params![cutoff_ts], |row| row.get::<_, String>(0))
            .map_err(|e| format!("读取 POP3 到期清理 UIDL 失败: {e}"))?;
        rows.collect::<Result<Vec<String>, _>>()
            .map_err(|e| format!("解析 POP3 到期清理 UIDL 失败: {e}"))
    }

    pub(crate) fn mark_pop3_uidls_deleted_on_server(
        &mut self,
        uidls: &[String],
    ) -> Result<(), String> {
        if uidls.is_empty() {
            return Ok(());
        }
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启更新 POP3 UIDL 删除状态事务失败: {e}"))?;
        {
            let mut stmt = tx
                .prepare_cached("UPDATE pop3_uidls SET deleted_on_server = 1 WHERE pop3_uidl = ?1")
                .map_err(|e| format!("准备更新 POP3 UIDL 删除状态语句失败: {e}"))?;
            for uidl in uidls {
                stmt.execute(params![uidl])
                    .map_err(|e| format!("更新 POP3 UIDL 删除状态失败 ({uidl}): {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("提交更新 POP3 UIDL 删除状态事务失败: {e}"))
    }

    fn insert_full_local_message(
        &mut self,
        local_folder_id: u32,
        mut header: CachedHeaderInput,
        body: &FetchedMessageBody,
        entered_at: i64,
    ) -> Result<u32, String> {
        let next_uid: u32 = self
            .mail_conn
            .query_row(
                "SELECT COALESCE(MAX(uid), 0) + 1 FROM messages WHERE folder_id = ?1",
                params![local_folder_id],
                |row| row.get(0),
            )
            .map_err(|e| format!("分配本地邮件 UID 失败: {e}"))?;
        header.uid = next_uid;
        self.commit_folder_headers_with_remote_at(
            local_folder_id,
            1,
            &[(header, String::new())],
            None,
            entered_at,
        )?;
        let local_msg_id: u32 = self
            .mail_conn
            .query_row(
                "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
                params![local_folder_id, next_uid],
                |row| row.get(0),
            )
            .map_err(|e| format!("定位新入库 POP3 邮件失败: {e}"))?;
        let meta = MessageBodyMeta {
            unsubscribe_url: body.unsubscribe_url.as_deref(),
            unsubscribe_one_click: body.unsubscribe_one_click,
            auth_results: body.auth_results.as_deref(),
            receipt: body.receipt.as_ref(),
            sender_check: body.sender_check.as_ref(),
            pgp_status: PgpStatusUpdate::Replace(body.pgp_status.as_ref()),
        };
        if let Err(err) = self.store_message_body_with_html(
            local_msg_id,
            &body.body_text,
            body.body_html.as_deref(),
            &body.attachments,
            &meta,
        ) {
            let _ = self.remove_message(local_msg_id);
            return Err(err);
        }
        Ok(local_msg_id)
    }

    pub(crate) fn commit_pop3_message(
        &mut self,
        local_folder_id: u32,
        header: CachedHeaderInput,
        body: &FetchedMessageBody,
        pop3_uidl: &str,
        first_seen_ts: i64,
    ) -> Result<u32, String> {
        let local_msg_id =
            self.insert_full_local_message(local_folder_id, header, body, first_seen_ts)?;
        if let Err(err) = self.record_pop3_uidls(&[pop3_uidl], first_seen_ts, false) {
            let _ = self.remove_message(local_msg_id);
            return Err(err);
        }
        self.encode(local_msg_id)
    }

    pub(crate) fn save_local_sent_message(
        &mut self,
        local_folder_id: u32,
        header: CachedHeaderInput,
        body: &FetchedMessageBody,
        entered_at: i64,
    ) -> Result<u32, String> {
        let local_msg_id =
            self.insert_full_local_message(local_folder_id, header, body, entered_at)?;
        self.encode(local_msg_id)
    }

    pub(crate) fn move_message_within_account(
        &mut self,
        local_msg_id: u32,
        target_folder_path: &str,
    ) -> Result<(), String> {
        let resolved_path = self
            .resolve_folder_path_ci(target_folder_path)?
            .ok_or_else(|| format!("未找到目标文件夹 {target_folder_path}"))?;
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启本地移动邮件事务失败: {e}"))?;
        let old_folder_id: u32 = tx
            .query_row(
                "SELECT folder_id FROM messages WHERE id = ?1",
                params![local_msg_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("查询待移动邮件所在文件夹失败: {e}"))?
            .ok_or_else(|| "本地缓存中未找到该邮件，无法移动或删除".to_string())?;
        let target_folder_id: u32 = tx
            .query_row(
                "SELECT id FROM folders WHERE path = ?1",
                params![resolved_path],
                |row| row.get(0),
            )
            .map_err(|e| format!("未找到目标文件夹 {target_folder_path}: {e}"))?;
        if old_folder_id == target_folder_id {
            return Ok(());
        }
        let next_uid: u32 = tx
            .query_row(
                "SELECT COALESCE(MAX(uid), 0) + 1 FROM messages WHERE folder_id = ?1",
                params![target_folder_id],
                |row| row.get(0),
            )
            .unwrap_or(1);
        let entered_at = chrono::Utc::now().timestamp().max(1);
        tx.execute(
            "UPDATE messages SET folder_id = ?1, uid = ?2, entered_folder_at = ?3 WHERE id = ?4",
            params![target_folder_id, next_uid, entered_at, local_msg_id],
        )
        .map_err(|e| format!("本地移动邮件失败: {e}"))?;
        for fid in [old_folder_id, target_folder_id] {
            tx.execute(
                "
                UPDATE folders
                SET unread_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1 AND unread = 1),
                    total_count = (SELECT COUNT(*) FROM messages WHERE folder_id = ?1)
                WHERE id = ?1
                ",
                params![fid],
            )
            .map_err(|e| format!("更新文件夹计数失败: {e}"))?;
        }
        tx.commit()
            .map_err(|e| format!("提交本地移动邮件事务失败: {e}"))
    }

    pub(crate) fn find_message_by_rfc_id_in_folder(
        &self,
        folder_path: &str,
        rfc_message_id: &str,
    ) -> Result<Option<u32>, String> {
        let Some(resolved) = self.resolve_folder_path_ci(folder_path)? else {
            return Ok(None);
        };
        let target_norm = extract_rfc_message_ids(rfc_message_id);
        let mut stmt = self
            .mail_conn
            .prepare(
                "
                SELECT m.id, m.message_id
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE f.path = ?1
                ORDER BY m.id DESC
                ",
            )
            .map_err(|e| format!("查询文件夹内邮件 Message-ID 失败: {e}"))?;
        let rows = stmt
            .query_map(params![resolved], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("遍历文件夹内邮件 Message-ID 失败: {e}"))?;
        for row in rows {
            let (local_id, mid) =
                row.map_err(|e| format!("解析文件夹内邮件 Message-ID 失败: {e}"))?;
            if mid.trim().eq_ignore_ascii_case(rfc_message_id.trim())
                || (!target_norm.is_empty()
                    && extract_rfc_message_ids(&mid)
                        .iter()
                        .any(|id| target_norm.contains(id)))
            {
                return Ok(Some(self.encode(local_id)?));
            }
        }
        Ok(None)
    }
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
