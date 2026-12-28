use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::account_db;
use super::coordinator::StorageLeaseKind;
use super::id_codec::decode_scoped_id;
use super::types::{
    AttachmentRecord, CachedAttachmentInput, CachedHeaderInput, FilterCandidateRow,
    InboxNotifyBaseline, RemoteFolder,
};
use super::{CacheStore, FolderRemoteCursor};
use crate::{AttachmentMeta, FolderSummary};

impl CacheStore {
    /// Upsert folder list for `account_id` and return the resulting local folder summaries.
    pub fn sync_folders(
        &mut self,
        account_id: u32,
        remote_folders: &[RemoteFolder],
    ) -> Result<Vec<FolderSummary>, String> {
        let with_flags: Vec<(RemoteFolder, bool)> = remote_folders
            .iter()
            .map(|f| {
                let is_inbox = f.path.eq_ignore_ascii_case("INBOX");
                (f.clone(), is_inbox)
            })
            .collect();
        self.sync_folders_with_flags(account_id, &with_flags)
    }

    /// Upsert folder list for `account_id` with explicit `is_inbox` flags.
    pub fn sync_folders_with_flags(
        &mut self,
        account_id: u32,
        remote_folders: &[(RemoteFolder, bool)],
    ) -> Result<Vec<FolderSummary>, String> {
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.sync_folders_with_flags(remote_folders)
    }

    /// WP-07: Rename a cached folder's path and display name after IMAP `RENAME`.
    pub fn rename_folder_entry(
        &mut self,
        account_id: u32,
        folder_id: u32,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        delimiter: Option<&str>,
    ) -> Result<Vec<FolderSummary>, String> {
        let Some((_, local_fid)) = decode_scoped_id(folder_id) else {
            return self.list_folders(account_id);
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.rename_folder_entry(local_fid, old_path, new_path, new_name, delimiter)
    }

    /// WP-07: Remove a cached folder (and cascade-delete its cached messages) after IMAP `DELETE`.
    pub fn delete_folder_entry(
        &mut self,
        account_id: u32,
        folder_id: u32,
    ) -> Result<Vec<FolderSummary>, String> {
        let Some((_, local_fid)) = decode_scoped_id(folder_id) else {
            return self.list_folders(account_id);
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.delete_folder_entry(local_fid)
    }

    /// List cached folders for `account_id`.
    pub fn list_folders(&self, account_id: u32) -> Result<Vec<FolderSummary>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.list_folders()
    }

    /// Return `(account_id, path, has_more_remote, remote_next_link, min_cached_uid, cached_count)`
    /// for `folder_id` to drive incremental older-message fetching.
    pub fn folder_remote_cursor(
        &self,
        folder_id: u32,
    ) -> Result<Option<FolderRemoteCursor>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.folder_remote_cursor(local_fid)
    }

    /// Return `(folder_id, account_id, path)` for all inbox folders that still have older remote mail.
    pub fn list_inbox_folders_with_more_remote(&self) -> Result<Vec<(u32, u32, String)>, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        let mut all = Vec::new();
        for acc_id in self.all_known_account_ids() {
            if let Some(db) = self.open_existing_account_for_read(acc_id)? {
                all.extend(db.list_inbox_folders_with_more_remote()?);
            }
        }
        Ok(all)
    }

    /// 后台索引候选：尚未同步、仍有远端历史或有待索引正文的文件夹。
    pub fn list_backfill_folders(&self) -> Result<Vec<(u32, u32, String, bool)>, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        let special_map = self.load_special_folders_map();
        let mut all = Vec::new();
        for acc_id in self.all_known_account_ids() {
            if let Some(db) = self.open_existing_account_for_read(acc_id)? {
                all.extend(db.list_backfill_folders(special_map.get(&acc_id))?);
            }
        }
        all.sort_by(|a, b| {
            let a_inbox = a.2.eq_ignore_ascii_case("INBOX");
            let b_inbox = b.2.eq_ignore_ascii_case("INBOX");
            b_inbox.cmp(&a_inbox).then_with(|| a.0.cmp(&b.0))
        });
        Ok(all)
    }

    /// 返回一批仍缺少可搜索正文的邮件，包括升级前缓存的邮件头。
    /// `since_ts` 为历史下载窗口下限（审计第 6 项），`None` 表示不限。
    pub fn list_unindexed_messages(
        &self,
        folder_id: u32,
        limit: usize,
        since_ts: Option<i64>,
    ) -> Result<Vec<(u32, u32, String)>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.list_unindexed_messages(local_fid, limit, since_ts)
    }

    /// 该文件夹已缓存邮件里最早的接收时间（Unix 秒；无缓存为 `None`）。
    /// 后台历史索引用它判断是否已到历史下载窗口下限（审计第 6 项）。
    pub fn folder_oldest_received_ts(&self, folder_id: u32) -> Result<Option<i64>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.folder_oldest_received_ts(local_fid)
    }

    /// 保存独立的搜索正文，空串表示已检查此邮件。
    pub fn store_index_text(&mut self, message_id: u32, text: &str) -> Result<(), String> {
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        if self.open_existing_account_for_read(account_id)?.is_none() {
            return Ok(());
        }
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.store_index_text(local_msg_id, text)
    }

    /// Persist whether `folder_id` has more older remote messages and its Graph `@odata.nextLink`.
    pub fn set_folder_remote_cursor(
        &mut self,
        folder_id: u32,
        has_more_remote: bool,
        remote_next_link: &str,
    ) -> Result<(), String> {
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(());
        };
        if self.open_existing_account_for_read(account_id)?.is_none() {
            return Ok(());
        }
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_folder_remote_cursor(local_fid, has_more_remote, remote_next_link)
    }

    /// Look up folder path and stored UIDVALIDITY for `folder_id`.
    pub fn folder_meta(&self, folder_id: u32) -> Result<Option<(String, u32)>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.folder_meta(local_fid)
    }

    pub(crate) fn folder_cached_uids(&self, folder_id: u32) -> Result<HashSet<u32>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(HashSet::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(HashSet::new());
        };
        db.folder_cached_uids(local_fid)
    }

    pub(crate) fn inbox_notify_baseline(
        &self,
        folder_id: u32,
    ) -> Result<Option<InboxNotifyBaseline>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.inbox_notify_baseline(local_fid)
    }

    pub(crate) fn list_new_unread_inbox_mails(
        &self,
        folder_id: u32,
        baseline: &InboxNotifyBaseline,
        require_uid_gt_max: bool,
        min_allowed_date_ts: Option<i64>,
    ) -> Result<Vec<crate::NewInboxMail>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.list_new_unread_inbox_mails(
            local_fid,
            folder_id,
            baseline,
            require_uid_gt_max,
            min_allowed_date_ts,
        )
    }

    /// 列出 `folder_id` 内已缓存邮件的 `(message_id, sender)`（屏蔽名单存量扫描用）。
    pub fn folder_message_senders(&self, folder_id: u32) -> Result<Vec<(u32, String)>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.folder_message_senders(local_fid)
    }

    /// Commit a batch of synced headers and folder UIDVALIDITY in a single transaction.
    pub fn commit_folder_headers(
        &mut self,
        account_id: u32,
        folder_id: u32,
        uid_validity: u32,
        headers: &[CachedHeaderInput],
        prune_missing_uids: Option<&[u32]>,
    ) -> Result<(), String> {
        let wrapped: Vec<(CachedHeaderInput, String)> =
            headers.iter().map(|h| (h.clone(), String::new())).collect();
        self.commit_folder_headers_with_remote(
            account_id,
            folder_id,
            uid_validity,
            &wrapped,
            prune_missing_uids,
        )
    }

    /// Commit a batch of synced headers (with optional Graph `remote_id`) and folder UIDVALIDITY.
    pub fn commit_folder_headers_with_remote(
        &mut self,
        account_id: u32,
        folder_id: u32,
        uid_validity: u32,
        headers: &[(CachedHeaderInput, String)],
        prune_missing_uids: Option<&[u32]>,
    ) -> Result<(), String> {
        let Some((_, local_fid)) = decode_scoped_id(folder_id) else {
            return Err("无效的文件夹 ID".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.commit_folder_headers_with_remote(local_fid, uid_validity, headers, prune_missing_uids)
    }

    /// 供测试或精确控制入夹时间戳：提交同步邮件头并指定本次新插入行的 `entered_folder_at`。
    pub fn commit_folder_headers_with_entered_at(
        &mut self,
        account_id: u32,
        folder_id: u32,
        uid_validity: u32,
        headers: &[(CachedHeaderInput, String)],
        prune_missing_uids: Option<&[u32]>,
        entered_at: i64,
    ) -> Result<(), String> {
        let Some((_, local_fid)) = decode_scoped_id(folder_id) else {
            return Err("无效的文件夹 ID".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.commit_folder_headers_with_remote_at(
            local_fid,
            uid_validity,
            headers,
            prune_missing_uids,
            entered_at,
        )
    }

    /// Reconcile `unread` and `flagged` state for all cached messages in `folder_id`.
    pub fn reconcile_folder_flags(
        &mut self,
        folder_id: u32,
        flagged_uids: &HashSet<u32>,
        unseen_uids: &HashSet<u32>,
    ) -> Result<usize, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(0);
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.reconcile_folder_flags(local_fid, flagged_uids, unseen_uids)
    }

    pub fn store_message_body(
        &mut self,
        message_id: u32,
        body_text: &str,
        attachments: &[CachedAttachmentInput],
    ) -> Result<(), String> {
        self.store_message_body_with_html(
            message_id,
            body_text,
            None,
            attachments,
            None,
            false,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn store_message_body_with_html(
        &mut self,
        message_id: u32,
        body_text: &str,
        body_html: Option<&str>,
        attachments: &[CachedAttachmentInput],
        unsubscribe_url: Option<&str>,
        unsubscribe_one_click: bool,
        auth_results: Option<&str>,
        receipt: Option<&crate::receipt::ReceiptRequest>,
        sender_check: Option<&crate::verify::SenderCheck>,
    ) -> Result<(), String> {
        self.store_message_body_inner(
            message_id,
            body_text,
            body_html,
            attachments,
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check,
            account_db::PgpStatusUpdate::Keep,
        )
    }

    /// 同一事务落盘邮件正文缓存与 OpenPGP 状态；`pgp_status = None` 时显式清空旧状态。
    #[allow(clippy::too_many_arguments)]
    pub fn store_message_body_with_pgp_status(
        &mut self,
        message_id: u32,
        body_text: &str,
        body_html: Option<&str>,
        attachments: &[CachedAttachmentInput],
        unsubscribe_url: Option<&str>,
        unsubscribe_one_click: bool,
        auth_results: Option<&str>,
        receipt: Option<&crate::receipt::ReceiptRequest>,
        sender_check: Option<&crate::verify::SenderCheck>,
        pgp_status: Option<&crate::pgp::PgpInboundStatus>,
    ) -> Result<(), String> {
        self.store_message_body_inner(
            message_id,
            body_text,
            body_html,
            attachments,
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check,
            account_db::PgpStatusUpdate::Replace(pgp_status),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn store_message_body_inner(
        &mut self,
        message_id: u32,
        body_text: &str,
        body_html: Option<&str>,
        attachments: &[CachedAttachmentInput],
        unsubscribe_url: Option<&str>,
        unsubscribe_one_click: bool,
        auth_results: Option<&str>,
        receipt: Option<&crate::receipt::ReceiptRequest>,
        sender_check: Option<&crate::verify::SenderCheck>,
        pgp_status: account_db::PgpStatusUpdate<'_>,
    ) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Err("无法定位邮件所属账号".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        let meta = account_db::MessageBodyMeta {
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check,
            pgp_status,
        };
        db.store_message_body_with_html(local_msg_id, body_text, body_html, attachments, &meta)
    }

    /// 记录一封邮件的 OpenPGP 收件处理状态（抓取路径检测/解密/验签结果）。
    pub fn store_message_pgp_status(
        &mut self,
        message_id: u32,
        status: &crate::pgp::PgpInboundStatus,
    ) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Err("无法定位邮件所属账号".to_string());
        };
        let db = self.open_or_get_account_for_write(account_id)?;
        db.store_message_pgp_status(local_msg_id, status)
    }

    /// 回执处理状态的持久化键（与账号库内部使用的一致）：优先 RFC Message-ID。
    pub fn receipt_answer_key(&self, message_id: u32, rfc_message_id: &str) -> String {
        let local = self
            .resolve_scoped_account(message_id)
            .ok()
            .flatten()
            .map(|(_, local_id)| local_id)
            .unwrap_or(0);
        crate::receipt::answer_key(rfc_message_id, local)
    }

    /// 记录一封邮件的回执处理结果（已发 / 已拒绝 / 待投递），按账号与稳定邮件标识落盘。
    pub fn set_receipt_answer(
        &mut self,
        message_id: u32,
        rfc_message_id: &str,
        state: crate::receipt::ReceiptAnswer,
    ) -> Result<String, String> {
        let Some((account_id, local_id)) = self.resolve_scoped_account(message_id)? else {
            return Err("无法定位邮件所属账号".to_string());
        };
        let key = crate::receipt::answer_key(rfc_message_id, local_id);
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_receipt_answer(&key, state)?;
        Ok(key)
    }

    pub fn clear_message_bodies(&mut self) -> Result<usize, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let mut cleared = 0usize;
        for acc_id in self.all_known_account_ids() {
            if self.open_existing_account_for_read(acc_id)?.is_some() {
                let mut db = self.open_or_get_account_for_write(acc_id)?;
                cleared += db.clear_message_bodies()?;
            }
        }
        Ok(cleared)
    }

    pub fn prune_expired_downloads(
        &mut self,
        keep_days: u32,
        now_ts: i64,
    ) -> Result<usize, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        if keep_days == 0 {
            return Ok(0);
        }
        let mut pruned = 0usize;
        for acc_id in self.all_known_account_ids() {
            if self.open_existing_account_for_read(acc_id)?.is_some() {
                let mut db = self.open_or_get_account_for_write(acc_id)?;
                pruned += db.prune_expired_downloads(keep_days, now_ts)?;
            }
        }
        Ok(pruned)
    }

    pub fn get_message_remote_id(&self, message_id: u32) -> Result<Option<String>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.get_message_remote_id(local_msg_id)
    }

    /// 自动清空候选邮件（按移入文件夹时间升序，供超期永久删除决策使用）。
    pub fn folder_auto_empty_candidates(
        &self,
        folder_id: u32,
    ) -> Result<Vec<crate::auto_empty::AutoEmptyCandidate>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(meta) = self.folder_meta(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.folder_auto_empty_candidates(local_fid, &meta.0)
    }

    /// 过滤规则候选邮件（按本地缓存顺序，正文不在查询里搬运）。
    pub fn folder_filter_candidates(
        &self,
        folder_id: u32,
    ) -> Result<Vec<FilterCandidateRow>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(meta) = self.folder_meta(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.folder_filter_candidates(local_fid, &meta.0)
    }

    /// 读取指定邮件已缓存的正文纯文本（缺正文的邮件不在结果里）。
    pub fn message_body_texts(&self, message_ids: &[u32]) -> Result<HashMap<u32, String>, String> {
        let mut by_account: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
        for id in message_ids {
            let Some((account_id, local_id)) = decode_scoped_id(*id) else {
                continue;
            };
            let Some(account_id) = self.account_id_for_slot(account_id) else {
                continue;
            };
            by_account
                .entry(account_id)
                .or_default()
                .push((*id, local_id));
        }
        let mut out = HashMap::new();
        for (account_id, entries) in by_account {
            let Some(db) = self.open_existing_account_for_read(account_id)? else {
                continue;
            };
            let locals: Vec<u32> = entries.iter().map(|(_, local)| *local).collect();
            let bodies = db.message_body_texts(&locals)?;
            for (external, local) in entries {
                if let Some(text) = bodies.get(&local) {
                    out.insert(external, text.clone());
                }
            }
        }
        Ok(out)
    }

    pub fn find_archive_folder(&self, account_id: u32) -> Result<Option<(u32, String)>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        let special = self.special_folders_for_account(account_id);
        db.find_archive_folder(special.as_ref())
    }

    pub fn find_trash_folder(&self, account_id: u32) -> Result<Option<(u32, String)>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        let special = self.special_folders_for_account(account_id);
        db.find_trash_folder(special.as_ref())
    }

    pub fn find_spam_folder(&self, account_id: u32) -> Result<Option<(u32, String)>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        let special = self.special_folders_for_account(account_id);
        db.find_spam_folder(special.as_ref())
    }

    pub fn remove_message(&mut self, message_id: u32) -> Result<Option<u32>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(None);
        };
        if self.open_existing_account_for_read(account_id)?.is_none() {
            return Ok(None);
        }
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.remove_message(local_msg_id)
    }

    pub fn get_attachment_record(
        &self,
        attachment_id: u32,
    ) -> Result<Option<AttachmentRecord>, String> {
        let Some((account_id, local_att_id)) = self.resolve_scoped_account(attachment_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.get_attachment_record(local_att_id)
    }

    pub fn store_downloaded_attachment_bytes(
        &mut self,
        attachment_id: u32,
        bytes: &[u8],
    ) -> Result<usize, String> {
        let Some((account_id, local_att_id)) = self.resolve_scoped_account(attachment_id)? else {
            return Err("目标附件记录不存在".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.store_downloaded_attachment_bytes(local_att_id, bytes)
    }

    pub fn list_message_attachment_ids(&self, message_id: u32) -> Result<Vec<u32>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.list_message_attachment_ids(local_msg_id)
    }

    pub fn get_attachment_bytes(
        &self,
        attachment_id: u32,
    ) -> Result<Option<(String, String, Vec<u8>)>, String> {
        let Some((account_id, local_att_id)) = self.resolve_scoped_account(attachment_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.get_attachment_bytes(local_att_id)
    }

    pub fn get_message_location(&self, message_id: u32) -> Result<Option<(String, u32)>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.get_message_location(local_msg_id)
    }

    pub fn delete_attachment_and_update_uid(
        &mut self,
        message_id: u32,
        attachment_id: u32,
        new_uid: Option<u32>,
    ) -> Result<Vec<AttachmentMeta>, String> {
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(Vec::new());
        };
        let Some((att_acc_id, local_att_id)) = self.resolve_scoped_account(attachment_id)? else {
            return Ok(Vec::new());
        };
        if att_acc_id != account_id {
            return Err("邮件与附件所属账号不一致".to_string());
        }
        if self.open_existing_account_for_read(account_id)?.is_none() {
            return Ok(Vec::new());
        }
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.delete_attachment_and_update_uid(local_msg_id, local_att_id, new_uid)
    }

    pub fn export_message_attachments(
        &self,
        message_id: u32,
        dest_dir: &Path,
    ) -> Result<Vec<PathBuf>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.export_message_attachments(local_msg_id, dest_dir)
    }

    pub fn set_message_seen(&mut self, message_id: u32, seen: bool) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_message_seen(local_msg_id, seen)
    }

    pub fn set_folder_all_seen(&mut self, folder_id: u32) -> Result<(), String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_folder_all_seen(local_fid)
    }

    pub fn clear_folder(&mut self, folder_id: u32) -> Result<(), String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.clear_folder(local_fid)
    }

    pub fn folder_unread_remote_ids(&self, folder_id: u32) -> Result<Vec<(u32, String)>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.folder_unread_remote_ids(local_fid)
    }

    pub fn set_message_flagged(&mut self, message_id: u32, flagged: bool) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_message_flagged(local_msg_id, flagged)
    }

    pub fn set_message_tags(&mut self, message_id: u32, tags: &[String]) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_message_tags(local_msg_id, tags)
    }

    pub fn snooze_message(&mut self, message_id: u32, until_ts: i64) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.snooze_message(local_msg_id, until_ts)
    }

    pub fn wake_due_snoozed(&mut self, now_ts: i64) -> Result<Vec<(u32, u32, String)>, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let mut woken = Vec::new();
        for acc_id in self.all_known_account_ids() {
            if self.open_existing_account_for_read(acc_id)?.is_some() {
                let mut db = self.open_or_get_account_for_write(acc_id)?;
                woken.extend(db.wake_due_snoozed(now_ts)?);
            }
        }
        Ok(woken)
    }

    pub fn copy_message_to_folder(
        &mut self,
        message_id: u32,
        target_account_id: u32,
        target_folder_path: &str,
    ) -> Result<(), String> {
        let Some((src_acc_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Err("未找到要复制的源邮件".to_string());
        };
        if src_acc_id == target_account_id {
            let mut db = self.open_or_get_account_for_write(src_acc_id)?;
            return db.copy_message_within_same_account(local_msg_id, target_folder_path);
        }
        let payload = {
            let Some(src_db) = self.open_existing_account_for_read(src_acc_id)? else {
                return Err("未找到源账号缓存库".to_string());
            };
            let Some(p) = src_db.export_message_for_cross_account_copy(local_msg_id)? else {
                return Err("源邮件不存在".to_string());
            };
            p
        };
        let mut dst_db = self.open_or_get_account_for_write(target_account_id)?;
        dst_db.insert_copied_message(target_folder_path, &payload)
    }
}
