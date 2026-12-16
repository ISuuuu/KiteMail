use rusqlite::{params, OptionalExtension};

use super::AccountDb;
use crate::cache::extract_rfc_message_ids;

pub(super) const PENDING_TAG_TRANSFER_TTL_SECS: i64 = 7 * 24 * 60 * 60;

pub(super) fn parse_tags_csv(tags_raw: &str) -> Vec<String> {
    tags_raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(super) fn rewrite_tags_csv(
    tags_raw: &str,
    target_name: &str,
    replacement: Option<&str>,
) -> String {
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

pub(super) fn normalize_pending_rfc_id(raw: &str) -> Option<String> {
    extract_rfc_message_ids(raw).into_iter().next()
}

pub(super) fn merge_tags_csv(existing_raw: &str, incoming_raw: &str) -> String {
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

impl AccountDb {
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
}
