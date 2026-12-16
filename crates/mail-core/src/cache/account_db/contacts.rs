use std::sync::Arc;

use super::{AccountDb, FolderRoleKind};
use crate::cache::merge::ContactAgg;
use crate::config::SpecialFoldersConfig;

impl AccountDb {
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
}
