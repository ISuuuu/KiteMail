use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::account_db::AccountDb;
use super::coordinator::StorageLeaseKind;
use super::global_db;
use super::merge::{parallel_account_disk_query, ContactAgg};
use super::types::{CachedAttachment, FilterFolderState, KnownContact, TagItem};
use super::CacheStore;
use crate::{LocalDraft, MailTemplate, OutboxItem, OutboxStatus, UserContact};

impl CacheStore {
    pub fn list_cached_attachments(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<CachedAttachment>, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        let fetch_limit = offset.saturating_add(limit);
        let special_map = self.load_special_folders_map();
        let mut combined = Vec::new();
        for acc_id in self.all_known_account_ids() {
            if let Some(db) = self.open_existing_account_for_read(acc_id)? {
                combined.extend(db.list_cached_attachments(
                    query,
                    fetch_limit,
                    special_map.get(&acc_id),
                )?);
            }
        }
        combined.sort_by(|a, b| b.date_ts.cmp(&a.date_ts).then_with(|| a.id.cmp(&b.id)));
        Ok(combined.into_iter().skip(offset).take(limit).collect())
    }

    /// 联系人页查询：包含邮件派生联系人（往来统计口径不变），并合并启用的
    /// CardDAV 远端联系人。
    pub fn list_known_contacts(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<KnownContact>, String> {
        self.list_known_contacts_scoped(query, offset, limit, true, &[])
    }

    /// 审计第 20 项：带来源选项的合并联系人查询。
    ///
    /// `allow_mail_derived == false`（自动收集开关关闭时的写信补全路径）时
    /// 邮件派生候选不再进入结果，只保留手工、导入与已同步的远端联系人；
    /// `enabled_remote_source_ids` 为当前启用的 CardDAV 来源 ID 集合。
    pub fn list_known_contacts_scoped(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
        allow_mail_derived: bool,
        enabled_remote_source_ids: &[u32],
    ) -> Result<Vec<KnownContact>, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _mail_lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut sent_counts: HashMap<String, usize> = HashMap::new();
        let mut names: HashMap<String, String> = HashMap::new();
        let mut emails: HashMap<String, String> = HashMap::new();

        if allow_mail_derived {
            let special_map = self.load_special_folders_map();
            let all_ids = self.all_known_account_ids();
            if let Some(disk_targets) = self.disk_query_targets(&all_ids) {
                let ref_targets: Vec<(u32, u8, &Path)> = disk_targets
                    .iter()
                    .map(|(acc, slot, p)| (*acc, *slot, p.as_path()))
                    .collect();
                let batches = parallel_account_disk_query(&ref_targets, &|db| {
                    db.aggregate_contacts(special_map.get(&db.account_id))
                })?;
                for (_, agg) in batches {
                    ContactAgg::merge_into(
                        &agg,
                        &mut counts,
                        &mut sent_counts,
                        &mut names,
                        &mut emails,
                    );
                }
            } else {
                for acc_id in all_ids {
                    if let Some(db) = self.open_existing_account_for_read(acc_id)? {
                        let agg = db.aggregate_contacts(special_map.get(&acc_id))?;
                        agg.merge_into(&mut counts, &mut sent_counts, &mut names, &mut emails);
                    }
                }
            }
        }

        let trimmed = query.trim().to_lowercase();
        let mut contacts: Vec<KnownContact> = counts
            .into_iter()
            .map(|(key, message_count)| KnownContact {
                name: names.get(&key).cloned().unwrap_or_default(),
                email: emails.get(&key).cloned().unwrap_or_else(|| key.clone()),
                message_count,
                sent_count: sent_counts.get(&key).copied().unwrap_or(0),
                ..KnownContact::default()
            })
            .collect();
        let mut index_by_email: HashMap<String, usize> = HashMap::with_capacity(contacts.len());
        for (idx, c) in contacts.iter().enumerate() {
            let key = c.email.trim().to_lowercase();
            if !key.is_empty() {
                index_by_email.entry(key).or_insert(idx);
            }
        }

        for user in self.list_user_contacts()? {
            let key = user.email.trim().to_lowercase();
            if key.is_empty() {
                continue;
            }
            if let Some(&idx) = index_by_email.get(&key) {
                let existing = &mut contacts[idx];
                existing.id = user.id;
                existing.notes = user.notes;
                existing.phone = user.phone;
                existing.organization = user.organization;
                existing.job_title = user.job_title;
                existing.birthday = user.birthday;
                existing.groups = user.groups;
                existing.custom = true;
                if !user.display_name.trim().is_empty() {
                    existing.name = user.display_name;
                }
            } else {
                let idx = contacts.len();
                contacts.push(KnownContact {
                    name: user.display_name,
                    email: user.email,
                    message_count: 0,
                    id: user.id,
                    notes: user.notes,
                    custom: true,
                    phone: user.phone,
                    organization: user.organization,
                    job_title: user.job_title,
                    birthday: user.birthday,
                    groups: user.groups,
                    sent_count: 0,
                    remote_synced: false,
                    ..KnownContact::default()
                });
                index_by_email.insert(key, idx);
            }
        }

        // 审计第 20 项：合并 CardDAV 远端联系人（仅启用的来源）。同名同邮箱去重：
        // 手工 / 导入与本地数据优先，远端只补充缺失的邮箱条目或回填空缺字段。
        let remote = self
            .global
            .list_remote_contact_records(enabled_remote_source_ids)?;
        for rc in remote {
            let key = rc.email.trim().to_lowercase();
            if key.is_empty() {
                continue;
            }
            if let Some(&idx) = index_by_email.get(&key) {
                let existing = &mut contacts[idx];
                existing.remote_synced = true;
                if existing.remote_source_id.is_none() {
                    existing.remote_source_id = Some(rc.source_id);
                    existing.remote_href = rc.href.clone();
                    existing.remote_etag = rc.etag.clone();
                }
                if existing.name.trim().is_empty() && !rc.display_name.trim().is_empty() {
                    existing.name = rc.display_name.clone();
                }
                if existing.phone.trim().is_empty() && !rc.phone.trim().is_empty() {
                    existing.phone = rc.phone.clone();
                }
                if existing.notes.trim().is_empty() && !rc.notes.trim().is_empty() {
                    existing.notes = rc.notes.clone();
                }
                if existing.organization.trim().is_empty() && !rc.organization.trim().is_empty() {
                    existing.organization = rc.organization.clone();
                }
                if existing.job_title.trim().is_empty() && !rc.job_title.trim().is_empty() {
                    existing.job_title = rc.job_title.clone();
                }
                if existing.birthday.trim().is_empty() && !rc.birthday.trim().is_empty() {
                    existing.birthday = rc.birthday.clone();
                }
            } else {
                let idx = contacts.len();
                contacts.push(KnownContact {
                    name: rc.display_name.clone(),
                    email: rc.email.clone(),
                    message_count: 0,
                    notes: rc.notes.clone(),
                    phone: rc.phone.clone(),
                    organization: rc.organization.clone(),
                    job_title: rc.job_title.clone(),
                    birthday: rc.birthday.clone(),
                    remote_synced: true,
                    remote_source_id: Some(rc.source_id),
                    remote_href: rc.href.clone(),
                    remote_etag: rc.etag.clone(),
                    ..KnownContact::default()
                });
                index_by_email.insert(key, idx);
            }
        }

        let mut contacts: Vec<KnownContact> = contacts
            .into_iter()
            .filter(|c| {
                trimmed.is_empty()
                    || c.name.to_lowercase().contains(&trimmed)
                    || c.email.to_lowercase().contains(&trimmed)
            })
            .collect();

        contacts.sort_by(|a, b| {
            b.custom
                .cmp(&a.custom)
                .then_with(|| b.message_count.cmp(&a.message_count))
                .then_with(|| a.email.cmp(&b.email))
        });
        Ok(contacts.into_iter().skip(offset).take(limit).collect())
    }

    pub fn list_user_contacts(&self) -> Result<Vec<UserContact>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_user_contacts()
    }

    /// 审计第 20 项：整体替换某个 CardDAV 来源的远端联系人缓存（仅 crate 内同步链路使用）。
    pub(crate) fn replace_remote_contacts(
        &mut self,
        source_id: u32,
        rows: &[global_db::RemoteContactRow],
    ) -> Result<usize, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.replace_remote_contacts(source_id, rows)
    }

    /// 审计第 20 项：删除某个来源的远端联系人缓存（删除来源时调用）。
    pub(crate) fn delete_remote_contacts_for_source(
        &mut self,
        source_id: u32,
    ) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_remote_contacts_for_source(source_id)
    }

    /// 读取给定启用来源集合的完整远端联系人记录（含 `href` / `etag` 等同步元数据）。
    pub fn list_remote_contact_records(
        &self,
        enabled_source_ids: &[u32],
    ) -> Result<Vec<global_db::RemoteContactRecord>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_remote_contact_records(enabled_source_ids)
    }

    /// 新增或更新单条 CardDAV 远端联系人缓存记录（按 `href` 或 `(source_id, remote_uid)` 替换）。
    pub fn upsert_remote_contact(
        &mut self,
        source_id: u32,
        row: &global_db::RemoteContactRow,
    ) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.upsert_remote_contact_row(source_id, row)
    }

    /// 按 `(source_id, href)` 删除单条 CardDAV 远端联系人缓存记录，返回是否实际删除。
    pub fn delete_remote_contact(&mut self, source_id: u32, href: &str) -> Result<bool, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_remote_contact_row(source_id, href)
    }

    pub fn upsert_user_contact(&mut self, contact: &UserContact) -> Result<u32, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.upsert_user_contact(contact)
    }

    pub fn delete_user_contact(&mut self, contact_id: u32) -> Result<bool, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_user_contact(contact_id)
    }

    pub fn list_tags(&self) -> Result<Vec<TagItem>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_tags()
    }

    fn cascade_tag_to_accounts<F>(&mut self, mut op: F) -> Result<(), String>
    where
        F: FnMut(&mut AccountDb) -> Result<usize, String>,
    {
        for acc_id in self.all_known_account_ids() {
            if self.open_existing_account_for_read(acc_id)?.is_some() {
                let mut db = self.open_or_get_account_for_write(acc_id)?;
                op(&mut db)?;
            }
        }
        Ok(())
    }

    pub fn upsert_tag(
        &mut self,
        id: Option<u32>,
        name: &str,
        color: &str,
        shortcut: Option<u8>,
    ) -> Result<TagItem, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        let _mail_lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let (item, renamed_from) = self.global.upsert_tag(id, name, color, shortcut)?;
        if let Some(old_name) = renamed_from {
            self.cascade_tag_to_accounts(|db| db.rename_message_tag(&old_name, &item.name))?;
        }
        Ok(item)
    }

    pub fn delete_tag(&mut self, tag_id: u32) -> Result<bool, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        let _mail_lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let Some(old_name) = self.global.delete_tag(tag_id)? else {
            return Ok(false);
        };
        self.cascade_tag_to_accounts(|db| db.remove_message_tag(&old_name))?;
        Ok(true)
    }

    /// 过滤规则在某个文件夹上的已处理水位与待重试项（若尚未建立基线则返回 `None`）。
    pub fn filter_folder_state_opt(
        &self,
        account_id: u32,
        folder_id: u32,
    ) -> Option<FilterFolderState> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly).ok()?;
        let key = format!("filter_state:{account_id}:{folder_id}");
        self.global
            .get_meta(&key)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
    }

    /// 过滤规则在某个文件夹上的已处理水位与待重试项。
    pub fn filter_folder_state(&self, account_id: u32, folder_id: u32) -> FilterFolderState {
        self.filter_folder_state_opt(account_id, folder_id)
            .unwrap_or_default()
    }

    /// 记录过滤规则在某个文件夹上的处理进度（重启后继续增量处理）。
    pub fn save_filter_folder_state(
        &mut self,
        account_id: u32,
        folder_id: u32,
        state: &FilterFolderState,
    ) {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadWrite) else {
            return;
        };
        let key = format!("filter_state:{account_id}:{folder_id}");
        if let Ok(raw) = serde_json::to_string(state) {
            let _ = self.global.set_meta(&key, &raw);
        }
    }

    /// 读取规则转发的起算时间表（规则键 → Unix 秒）。
    pub fn filter_forward_starts(&self) -> HashMap<String, i64> {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadOnly) else {
            return HashMap::new();
        };
        self.global
            .filter_forward_starts()
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    /// 为尚无起算时间的转发规则落一条起算时间，返回最终生效的值。
    ///
    /// 已有记录不会被改写：规则起算时间只向前固定，避免每次同步把旧邮件
    /// 重新纳入转发范围。
    pub fn ensure_filter_forward_start(&mut self, rule_key: &str, now: i64) -> i64 {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadWrite) else {
            return now;
        };
        self.global
            .ensure_filter_forward_start(rule_key, now)
            .unwrap_or(now)
    }

    /// 按去重键查询单条自动转发记录的 `(status, outbox_id)`。
    pub fn filter_forward_entry(&self, key: &str) -> Option<(String, u32)> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly).ok()?;
        self.global.filter_forward_entry(key).ok().flatten()
    }

    /// 已记录的转发去重键（含仍在发件箱及结果待确认的），用于跳过重复投递。
    pub fn filter_forward_taken(&self) -> HashSet<String> {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadOnly) else {
            return HashSet::new();
        };
        self.global
            .filter_forwards()
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, status)| status != "failed")
            .map(|(key, _)| key)
            .collect()
    }

    /// 记下一条转发（入队时 `queued`，确认受理后 `sent`）。
    #[allow(clippy::too_many_arguments)]
    pub fn record_filter_forward(
        &mut self,
        key: &str,
        account_id: u32,
        message_ref: &str,
        rule_key: &str,
        targets: &str,
        status: &str,
        outbox_id: u32,
        now: i64,
    ) {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadWrite) else {
            return;
        };
        let _ = self.global.record_filter_forward(
            key,
            account_id,
            message_ref,
            rule_key,
            targets,
            status,
            outbox_id,
            now,
        );
    }

    /// 更新一条转发的状态（投递确认或失败重试）。
    pub fn update_filter_forward_status(&mut self, key: &str, status: &str, now: i64) {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadWrite) else {
            return;
        };
        let _ = self.global.update_filter_forward_status(key, status, now);
    }

    pub fn import_user_contacts(
        &mut self,
        contacts: &[UserContact],
    ) -> Result<(usize, usize), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.import_user_contacts(contacts)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_outbox(
        &mut self,
        account_id: u32,
        to_addr: &str,
        cc_addr: &str,
        bcc_addr: &str,
        subject: &str,
        body_text: &str,
        in_reply_to: &str,
        attachment_paths: &[String],
        created_at: i64,
        send_at: Option<i64>,
    ) -> Result<u32, String> {
        self.enqueue_outbox_from_draft(
            account_id,
            to_addr,
            cc_addr,
            bcc_addr,
            subject,
            body_text,
            in_reply_to,
            "",
            "",
            "",
            None,
            attachment_paths,
            created_at,
            send_at,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_outbox_from_draft(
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
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.enqueue_outbox_from_draft(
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
            attachment_paths,
            created_at,
            send_at,
            local_draft_id,
        )
    }

    pub fn update_outbox_status(
        &mut self,
        outbox_id: u32,
        status: OutboxStatus,
        last_error: &str,
    ) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global
            .update_outbox_status(outbox_id, status, last_error)
    }

    pub fn delete_outbox(&mut self, outbox_id: u32) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_outbox(outbox_id)
    }

    pub(crate) fn recover_interrupted_outbox(&self) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.recover_interrupted_outbox()
    }

    pub fn claim_outbox_for_delivery(
        &mut self,
        outbox_id: u32,
        now: i64,
    ) -> Result<Option<OutboxItem>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.claim_outbox_for_delivery(outbox_id, now)
    }

    pub fn claim_outbox_for_retry(&mut self, outbox_id: u32) -> Result<Option<OutboxItem>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.claim_outbox_for_retry(outbox_id)
    }

    pub fn list_due_queued_ids(
        &self,
        account_id: Option<u32>,
        now: i64,
    ) -> Result<Vec<(u32, u32)>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_due_queued_ids(account_id, now)
    }

    pub fn next_queued_send_at(&self, now: i64) -> Result<Option<i64>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.next_queued_send_at(now)
    }

    pub fn outbox_status(
        &self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<Option<OutboxStatus>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.load_outbox_status(account_id, outbox_id)
    }

    pub fn undo_queued_outbox(
        &mut self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<Option<u32>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.undo_queued_outbox(account_id, outbox_id)
    }

    pub fn restore_outbox_to_draft(
        &mut self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<Option<u32>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.restore_outbox_to_draft(account_id, outbox_id)
    }

    pub fn delete_queued_outbox(&mut self, outbox_id: u32) -> Result<bool, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_queued_outbox(outbox_id)
    }

    pub fn delete_removable_outbox(
        &mut self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<bool, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_removable_outbox(account_id, outbox_id)
    }

    pub fn list_outbox(&self, account_id: u32) -> Result<Vec<OutboxItem>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_outbox(account_id)
    }

    pub fn upsert_draft(&mut self, draft: &LocalDraft) -> Result<u32, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.upsert_draft(draft)
    }

    pub fn list_drafts(&self) -> Result<Vec<LocalDraft>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_drafts()
    }

    pub(crate) fn referenced_attachment_paths(&self) -> Result<Vec<String>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.referenced_attachment_paths()
    }

    pub fn load_draft(&self, draft_id: u32) -> Result<Option<LocalDraft>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.load_draft(draft_id)
    }

    pub fn list_templates(&self) -> Result<Vec<MailTemplate>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_templates()
    }

    pub fn upsert_template(&mut self, template: &MailTemplate) -> Result<u32, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.upsert_template(template)
    }

    pub fn delete_template(&mut self, template_id: u32) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_template(template_id)
    }

    pub fn delete_draft(&mut self, draft_id: u32) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_draft(draft_id)
    }
}
