use std::collections::HashMap;
use std::path::Path;

use super::account_db::{self, FolderRoleKind};
use super::coordinator::StorageLeaseKind;
use super::id_codec::decode_scoped_id;
use super::merge::{
    compare_message_summaries, dedup_search_candidates, parallel_account_disk_query,
};
use super::{CacheStore, RoleQueryFilter};
use crate::search_query::SearchQuery;
use crate::{
    MailPage, MessageDetail, MessageFilter, MessageSort, MessageSummary, QuickFilterSet,
    ThreadMessage,
};

impl CacheStore {
    /// Query a page of cached message summaries for `folder_id`, optionally filtered by `query`.
    pub fn list_messages_page(
        &self,
        folder_id: u32,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_messages_page_filtered(folder_id, query, MessageFilter::All, offset, limit)
    }

    /// Query a page of cached message summaries for `folder_id`, applying both `query` and `filter`.
    pub fn list_messages_page_filtered(
        &self,
        folder_id: u32,
        query: &str,
        filter: MessageFilter,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_messages_page_with_options(
            folder_id,
            query,
            QuickFilterSet::from_message_filter(filter),
            MessageSort::DateNewest,
            offset,
            limit,
        )
    }

    /// Query a page of cached message summaries for `folder_id`.
    pub fn list_messages_page_with_options(
        &self,
        folder_id: u32,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(MailPage {
                folder_id,
                offset,
                total: 0,
                items: Vec::new(),
            });
        };
        let contact_emails = if quick_filters.from_contacts {
            let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
            self.global.list_user_contact_emails_lower()
        } else {
            Vec::new()
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(MailPage {
                folder_id,
                offset,
                total: 0,
                items: Vec::new(),
            });
        };
        let page_req = account_db::FolderPageRequest {
            query,
            quick_filters,
            sort,
            own_emails: &self.own_emails,
            contact_emails_lower: &contact_emails,
            offset,
            limit,
        };
        db.list_messages_page_with_options(local_fid, folder_id, &page_req)
    }

    pub fn list_unified_inbox(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_unified_inbox_filtered(query, MessageFilter::All, offset, limit)
    }

    pub fn list_unified_inbox_filtered(
        &self,
        query: &str,
        filter: MessageFilter,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_unified_inbox_with_options(
            query,
            QuickFilterSet::from_message_filter(filter),
            MessageSort::DateNewest,
            offset,
            limit,
        )
    }

    pub fn list_unified_inbox_with_options(
        &self,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options(
            RoleQueryFilter::Static("(UPPER(f.path) = 'INBOX' OR f.is_inbox = 1)"),
            "统一收件箱",
            query,
            quick_filters,
            sort,
            offset,
            limit,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_unified_inbox_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Static("(UPPER(f.path) = 'INBOX' OR f.is_inbox = 1)"),
            "统一收件箱",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            true,
        )
    }

    pub fn list_starred_messages(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_starred_messages_filtered(query, MessageFilter::All, offset, limit)
    }

    pub fn list_starred_messages_filtered(
        &self,
        query: &str,
        filter: MessageFilter,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_starred_messages_with_options(
            query,
            QuickFilterSet::from_message_filter(filter),
            MessageSort::DateNewest,
            offset,
            limit,
        )
    }

    pub fn list_starred_messages_with_options(
        &self,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options(
            RoleQueryFilter::Static("m.flagged = 1"),
            "星标邮件",
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_unread_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_unread_messages_with_retained_for_accounts(
            allowed_account_ids,
            query,
            quick_filters,
            sort,
            offset,
            limit,
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_unread_messages_with_retained_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
        retained_external_ids: &[u32],
    ) -> Result<MailPage, String> {
        let mut retained_by_slot: HashMap<u8, Vec<u32>> = HashMap::new();
        for &ext_id in retained_external_ids {
            if let Some((slot, local_id)) = decode_scoped_id(ext_id) {
                retained_by_slot.entry(slot).or_default().push(local_id);
            }
        }
        for ids in retained_by_slot.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }
        let retained_opt = (!retained_by_slot.is_empty()).then_some(&retained_by_slot);
        self.list_role_messages_with_options_and_retained_for_accounts(
            RoleQueryFilter::Unread,
            "未读邮件",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
            retained_opt,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_starred_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Static("m.flagged = 1"),
            "星标邮件",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    pub fn list_sent_messages(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_sent_messages_filtered(query, MessageFilter::All, offset, limit)
    }

    pub fn list_sent_messages_filtered(
        &self,
        query: &str,
        filter: MessageFilter,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_sent_messages_with_options(
            query,
            QuickFilterSet::from_message_filter(filter),
            MessageSort::DateNewest,
            offset,
            limit,
        )
    }

    pub fn list_sent_messages_with_options(
        &self,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options(
            RoleQueryFilter::Role(FolderRoleKind::Sent),
            "已发送",
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_sent_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Role(FolderRoleKind::Sent),
            "已发送",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    pub fn list_archived_messages(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_archived_messages_filtered(query, MessageFilter::All, offset, limit)
    }

    pub fn list_archived_messages_filtered(
        &self,
        query: &str,
        filter: MessageFilter,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_archived_messages_with_options(
            query,
            QuickFilterSet::from_message_filter(filter),
            MessageSort::DateNewest,
            offset,
            limit,
        )
    }

    pub fn list_archived_messages_with_options(
        &self,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options(
            RoleQueryFilter::Role(FolderRoleKind::Archive),
            "归档",
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_archived_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Role(FolderRoleKind::Archive),
            "归档",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_junk_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Role(FolderRoleKind::Junk),
            "垃圾邮件",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_trash_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Role(FolderRoleKind::Trash),
            "已删除",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_snoozed_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Static("m.snoozed_until_ts > 0"),
            "稍后处理",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn list_role_messages_with_options(
        &self,
        role_filter: RoleQueryFilter<'_>,
        label: &str,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
        collapse_threads: bool,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            role_filter,
            label,
            None,
            query,
            quick_filters,
            sort,
            offset,
            limit,
            collapse_threads,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn list_role_messages_with_options_for_accounts(
        &self,
        role_filter: RoleQueryFilter<'_>,
        label: &str,
        allowed_account_ids: Option<&[u32]>,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
        collapse_threads: bool,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_and_retained_for_accounts(
            role_filter,
            label,
            allowed_account_ids,
            query,
            quick_filters,
            sort,
            offset,
            limit,
            collapse_threads,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn list_role_messages_with_options_and_retained_for_accounts(
        &self,
        role_filter: RoleQueryFilter<'_>,
        label: &str,
        allowed_account_ids: Option<&[u32]>,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
        collapse_threads: bool,
        unread_retained_by_slot: Option<&HashMap<u8, Vec<u32>>>,
    ) -> Result<MailPage, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        let target_ids = self.resolve_target_account_ids(allowed_account_ids);
        if target_ids.is_empty() {
            return Ok(MailPage {
                folder_id: 0,
                offset,
                total: 0,
                items: Vec::new(),
            });
        }
        let contact_emails = if quick_filters.from_contacts {
            self.global.list_user_contact_emails_lower()
        } else {
            Vec::new()
        };
        let fetch_limit = offset.saturating_add(limit);
        let special_map = self.load_special_folders_map();

        let mut total = 0usize;
        let mut candidates: Vec<MessageSummary> = Vec::new();
        for acc_id in &target_ids {
            if let Some(db) = self.open_existing_account_for_read(*acc_id)? {
                let special = special_map.get(acc_id);
                let (eff_predicate, eff_args) = match role_filter {
                    RoleQueryFilter::Static(pred) => (pred.to_string(), Vec::new()),
                    RoleQueryFilter::Role(kind) => db.resolve_role_predicate(kind, special)?,
                    RoleQueryFilter::Unread => {
                        let (trash_sql, trash_args) =
                            db.resolve_role_predicate(FolderRoleKind::Trash, special)?;
                        let (junk_sql, junk_args) =
                            db.resolve_role_predicate(FolderRoleKind::Junk, special)?;
                        let mut args = Vec::new();
                        let unread_cond = if let Some(local_ids) = unread_retained_by_slot
                            .and_then(|map| map.get(&db.slot))
                            .filter(|ids| !ids.is_empty())
                        {
                            let json_ids = serde_json::to_string(local_ids)
                                .map_err(|e| format!("序列化未读保留 ID 失败: {e}"))?;
                            args.push(rusqlite::types::Value::Text(json_ids));
                            "(m.unread = 1 OR m.id IN (SELECT value FROM json_each(?)))"
                        } else {
                            "m.unread = 1"
                        };
                        args.extend(trash_args);
                        args.extend(junk_args);
                        (
                            format!("{unread_cond} AND NOT ({trash_sql} OR {junk_sql})"),
                            args,
                        )
                    }
                };
                let (acc_total, acc_items) = db.query_role_candidates(
                    &eff_predicate,
                    &eff_args,
                    label,
                    query,
                    quick_filters,
                    sort,
                    &self.own_emails,
                    &contact_emails,
                    fetch_limit,
                    collapse_threads,
                )?;
                total = total.saturating_add(acc_total);
                candidates.extend(acc_items);
            }
        }

        candidates.sort_by(|a, b| compare_message_summaries(sort, a, b));
        let mut page_items: Vec<MessageSummary> =
            candidates.into_iter().skip(offset).take(limit).collect();
        self.fill_thread_counts_for_mixed(&mut page_items);

        Ok(MailPage {
            folder_id: 0,
            offset,
            total,
            items: page_items,
        })
    }

    /// Cross-account, cross-folder local search.
    pub fn search_all_folders(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        if allowed_account_ids.is_empty() {
            return Ok(MailPage {
                folder_id: 0,
                offset,
                total: 0,
                items: Vec::new(),
            });
        }
        let target_ids = self.resolve_target_account_ids(Some(allowed_account_ids));
        let parsed = SearchQuery::parse(query);
        let contact_emails = if quick_filters.from_contacts {
            self.global.list_user_contact_emails_lower()
        } else {
            Vec::new()
        };
        let fetch_limit = offset.saturating_add(limit);

        let own_emails = &self.own_emails;
        let special_map = self.load_special_folders_map();
        let mut sum_acc_total = 0usize;
        let all_candidates = if let Some(disk_targets) = self.disk_query_targets(&target_ids) {
            let ref_targets: Vec<(u32, u8, &Path)> = disk_targets
                .iter()
                .map(|(acc, slot, p)| (*acc, *slot, p.as_path()))
                .collect();
            let batches = parallel_account_disk_query(&ref_targets, &|db| {
                db.query_search_candidates(
                    &parsed,
                    quick_filters,
                    sort,
                    own_emails,
                    &contact_emails,
                    fetch_limit,
                    special_map.get(&db.account_id),
                )
            })?;
            let mut combined = Vec::new();
            for (_, (acc_total, rows)) in batches {
                sum_acc_total = sum_acc_total.saturating_add(acc_total);
                combined.extend(rows);
            }
            combined
        } else {
            let mut combined = Vec::new();
            for acc_id in &target_ids {
                if let Some(db) = self.open_existing_account_for_read(*acc_id)? {
                    let (acc_total, rows) = db.query_search_candidates(
                        &parsed,
                        quick_filters,
                        sort,
                        &self.own_emails,
                        &contact_emails,
                        fetch_limit,
                        special_map.get(acc_id),
                    )?;
                    sum_acc_total = sum_acc_total.saturating_add(acc_total);
                    combined.extend(rows);
                }
            }
            combined
        };

        let raw_len = all_candidates.len();
        let mut deduped = dedup_search_candidates(all_candidates);
        let dup_removed = raw_len.saturating_sub(deduped.len());
        let total = sum_acc_total.saturating_sub(dup_removed);
        deduped.sort_by(|a, b| compare_message_summaries(sort, a, b));
        let mut items: Vec<MessageSummary> = deduped.into_iter().skip(offset).take(limit).collect();
        self.fill_thread_counts_for_mixed(&mut items);

        Ok(MailPage {
            folder_id: 0,
            offset,
            total,
            items,
        })
    }

    pub(in crate::cache) fn fill_thread_counts_for_mixed(&self, items: &mut [MessageSummary]) {
        if items.is_empty() {
            return;
        }
        let mut by_account: HashMap<u32, Vec<usize>> = HashMap::new();
        for (idx, item) in items.iter().enumerate() {
            by_account.entry(item.account_id).or_default().push(idx);
        }
        let special_map = self.load_special_folders_map();
        for (acc_id, indices) in by_account {
            if let Ok(Some(db)) = self.open_existing_account_for_read(acc_id) {
                let mut sub: Vec<MessageSummary> =
                    indices.iter().map(|&i| items[i].clone()).collect();
                db.fill_thread_counts_with_special(&mut sub, special_map.get(&acc_id));
                for (pos, orig_idx) in indices.into_iter().enumerate() {
                    items[orig_idx].thread_count = sub[pos].thread_count;
                }
            }
        }
    }

    pub fn find_inbox_folder(&self, account_id: u32) -> Result<Option<(u32, String)>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.find_inbox_folder()
    }

    pub fn list_summaries_by_uids(
        &self,
        folder_id: u32,
        uids: &[u32],
    ) -> Result<Vec<MessageSummary>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.list_summaries_by_uids(local_fid, uids)
    }

    pub fn get_message_detail(
        &self,
        message_id: u32,
    ) -> Result<Option<(MessageDetail, u32, bool)>, String> {
        self.get_message_detail_ordered(message_id, true)
    }

    pub fn get_message_detail_ordered(
        &self,
        message_id: u32,
        newest_first: bool,
    ) -> Result<Option<(MessageDetail, u32, bool)>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.get_message_detail_ordered(local_msg_id, newest_first)
    }

    pub fn find_sent_folder(&self, account_id: u32) -> Result<Option<(u32, String)>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        let special = self.special_folders_for_account(account_id);
        db.find_sent_folder(special.as_ref())
    }

    pub fn list_thread_messages(
        &self,
        account_id: u32,
        message_id: u32,
        subject: &str,
        newest_first: bool,
    ) -> Result<Vec<ThreadMessage>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        let local_anchor_id = if message_id == 0 {
            0
        } else {
            decode_scoped_id(message_id)
                .map(|(_, lid)| lid)
                .unwrap_or(0)
        };
        db.list_thread_messages(local_anchor_id, subject, newest_first)
    }

    pub fn list_thread_summaries(
        &self,
        account_id: u32,
        head_message_id: u32,
        subject: &str,
    ) -> Result<Vec<MessageSummary>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        let local_head_id = decode_scoped_id(head_message_id)
            .map(|(_, lid)| lid)
            .unwrap_or(0);
        db.list_thread_summaries(local_head_id, subject)
    }
}
