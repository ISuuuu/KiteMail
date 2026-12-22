//! 后台 Worker 事件消费、账号轮询调度与历史回溯驱动。

use super::*;

impl HylkiApp {
    fn finish_message_move_receipt(
        &mut self,
        account_id: u32,
        message_id: u32,
        dest_folder_path: String,
        rfc_message_id: String,
        require_non_empty_dest: bool,
        cx: &mut Context<Self>,
    ) {
        self.list_session
            .pending_removal_ids
            .remove(&(account_id, message_id));
        if let Some(record) = complete_pending_undo(
            &mut self.list_session.pending_undos,
            account_id,
            message_id,
            dest_folder_path,
            rfc_message_id,
            require_non_empty_dest,
        ) {
            self.set_last_move_undo(record, cx);
        }
        self.after_message_moved(account_id, message_id, cx);
    }

    pub(super) fn apply_worker_events(&mut self, events: Vec<WorkerEvent>, cx: &mut Context<Self>) {
        let mut folders_updated = false;
        let mut reload_view_after_folder_sync = false;
        let mut refresh_thread_accounts: HashSet<u32> = HashSet::new();
        let mut total_new_unread: u32 = 0;
        let mut notify_account_id: Option<u32> = None;
        let mut latest_unread_preview: Option<NotifyPreview> = None;

        for evt in events {
            // 发信提示音只在 worker 确认服务端已接收（`DraftSent`）后播放一次；
            // 撤销、仅落盘排队与投递失败都不发声。
            if is_delivery_confirmed(&evt) {
                sound::play_send(self.prefs.send_sound_enabled);
            }
            match evt {
                WorkerEvent::AccountVerified { ok, message } => {
                    let was_verifying = self.account_verifying;
                    self.account_verifying = false;
                    // OAuth 失败时会紧随发送一条 WorkerEvent::Error，避免在未处于连接测试时重复弹出错误 Toast。
                    let oauth_error_duplicate = !ok && !was_verifying && self.oauth_in_progress;
                    if !oauth_error_duplicate {
                        self.push_settings_or_main_toast(
                            if !was_verifying && self.oauth_in_progress {
                                "account-oauth"
                            } else {
                                "account-verify"
                            },
                            if ok {
                                ToastKind::Success
                            } else {
                                ToastKind::Error
                            },
                            message,
                            None,
                            cx,
                        );
                    }
                    if !ok {
                        self.with_settings_window(cx, |win, _, cx| win.on_account_save_failed(cx));
                    } else {
                        self.with_settings_window(cx, |_, _, cx| cx.notify());
                    }
                }
                WorkerEvent::AccountSaved { account } => {
                    if let Some(existing) = self.accounts.iter_mut().find(|a| a.id == account.id) {
                        *existing = account.clone();
                    } else {
                        self.accounts.push(account.clone());
                    }
                    if account.enabled {
                        self.compose_account_id = account.id;
                        self.syncing_accounts.insert(account.id);
                    }
                    self.account_sync_errors.remove(&account.id);
                    self.expanded_account_errors.remove(&account.id);
                    self.right_mode = right_mode_after_account_saved(self.right_mode);
                    let was_oauth = self.oauth_in_progress;
                    let is_ms_oauth = account.auth_backend
                        == kitemail_mail_core::config::AuthBackend::MicrosoftGraphOAuth2;
                    if is_ms_oauth {
                        self.oauth_in_progress = false;
                    }
                    if !is_ms_oauth || !was_oauth {
                        self.account_saving = false;
                    }
                    let close_welcome_popup = should_close_welcome_settings_popup(
                        self.right_mode,
                        std::mem::take(&mut self.welcome_settings_popup),
                    );
                    if close_welcome_popup {
                        if let Some((handle, entity)) = self.settings_window.take() {
                            self.settings_window_opening = false;
                            self.toast_hub.settings_toasts =
                                crate::ui::toast::WindowToastQueue::default();
                            let account_for_win = account.clone();
                            cx.spawn(async move |_, cx| {
                                cx.update(|cx| {
                                    let _ = handle.update(cx, |_, window, cx| {
                                        entity.update(cx, |win, cx| {
                                            win.on_account_saved(&account_for_win, window, cx);
                                        });
                                        window.remove_window();
                                    });
                                });
                            })
                            .detach();
                        } else {
                            self.settings_window_opening = false;
                        }
                    } else {
                        let account_for_win = account.clone();
                        self.with_settings_window(cx, move |win, window, cx| {
                            win.on_account_saved(&account_for_win, window, cx);
                        });
                    }
                    if self.current_view.is_unified() {
                        self.reload_current_page(cx);
                    }
                    self.toast_hub.status_line =
                        SharedString::from(format!("账号 {} 已保存，正在同步...", account.email));
                    self.push_settings_or_main_toast(
                        "account-save",
                        ToastKind::Success,
                        format!("账号 {} 已保存", account.email),
                        None,
                        cx,
                    );
                }
                WorkerEvent::AccountDeleted { account_id } => {
                    self.accounts.retain(|a| a.id != account_id);
                    // 审计第 6 项：账号删除后清理它的轮询到期记录。
                    self.list_session.poll_last_sync.remove(&account_id);
                    self.folders_by_account.remove(&account_id);
                    self.outbox_by_account.remove(&account_id);
                    self.list_session.last_unread_by_account.remove(&account_id);
                    self.list_session
                        .unread_session_retained_ids
                        .retain(|_, aid| *aid != account_id);
                    rollback_pending_removals(
                        &mut self.list_session.pending_removal_ids,
                        &mut self.list_session.pending_undos,
                        Some(account_id),
                    );
                    self.syncing_accounts.remove(&account_id);
                    self.account_sync_errors.remove(&account_id);
                    self.expanded_account_errors.remove(&account_id);
                    self.reader_session
                        .receipt_inflight
                        .retain(|&(aid, _)| aid != account_id);
                    self.reader_session
                        .receipt_auto_attempted
                        .retain(|&(aid, _)| aid != account_id);
                    if self
                        .list_session
                        .pending_remove_account
                        .as_ref()
                        .is_some_and(|(id, _)| *id == account_id)
                    {
                        self.list_session.pending_remove_account = None;
                    }
                    folders_updated = true;
                    self.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
                    self.current_view = CurrentView::UnifiedInbox;
                    self.clear_selected_message();
                    self.with_settings_window(cx, move |win, window, cx| {
                        win.on_account_deleted(account_id, window, cx);
                    });
                    if self.accounts.is_empty() {
                        self.current_page = MailPage {
                            folder_id: UNIFIED_INBOX_FOLDER_ID,
                            offset: 0,
                            total: 0,
                            items: Vec::new(),
                        };
                    } else if self.current_view.is_unified() {
                        self.reload_current_page(cx);
                    }
                    self.right_mode = if self.accounts.is_empty() {
                        RightPaneMode::Welcome
                    } else {
                        RightPaneMode::Reader
                    };
                    self.clear_transient_status_line();
                    self.push_settings_or_main_toast(
                        "account-deleted",
                        ToastKind::Success,
                        "账号及本地缓存已移除",
                        None,
                        cx,
                    );
                }
                WorkerEvent::AccountsUpdated { accounts } => {
                    // 审计第 6 项：账号保存 / 启停 / 删除后重算按账号轮询的到期记录。
                    let prev_accounts = std::mem::replace(&mut self.accounts, accounts);
                    self.list_session.poll_last_sync = refresh_poll_schedule(
                        &self.accounts,
                        &prev_accounts,
                        &self.list_session.poll_last_sync,
                        Instant::now(),
                    );
                    if !self
                        .accounts
                        .iter()
                        .any(|a| a.id == self.compose_account_id && a.enabled)
                    {
                        if let Some(first) = self
                            .accounts
                            .iter()
                            .find(|a| a.enabled)
                            .or_else(|| self.accounts.first())
                        {
                            self.compose_account_id = first.id;
                        }
                    }
                    if self.accounts.is_empty() {
                        self.right_mode = RightPaneMode::Welcome;
                    } else if self.right_mode == RightPaneMode::Welcome {
                        self.right_mode = RightPaneMode::Reader;
                    }
                    // 任务一：停用账号不再静默切换写信账号。写信界面检测到当前所选
                    // 账号停用时显示提示，由用户明确选择可用账号后才能发送。
                    if self.current_view == CurrentView::AccountFolder {
                        let current_disabled =
                            self.folders_by_account.iter().any(|(&acc_id, folders)| {
                                folders.iter().any(|f| f.id == self.selected_folder_id)
                                    && self.accounts.iter().any(|a| a.id == acc_id && !a.enabled)
                            });
                        if current_disabled {
                            self.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
                            self.current_view = CurrentView::UnifiedInbox;
                            self.clear_selected_message();
                        }
                    }
                    folders_updated = true;
                    if self.current_view.is_unified() {
                        self.reload_current_page(cx);
                    }
                    // 任务四：账号列表变化（保存 / 启停）后重新允许后台历史索引
                    // 探测，续排由随后的页面事件驱动。
                    self.list_session.backfill.on_scope_refresh();
                }
                WorkerEvent::FoldersLoaded {
                    account_id,
                    folders,
                } => {
                    let inbox_unread: u32 = folders
                        .iter()
                        .filter(|f| {
                            f.path.eq_ignore_ascii_case("INBOX") || f.name.contains("收件箱")
                        })
                        .map(|f| f.unread_count)
                        .sum();
                    let delta = detect_new_unread(
                        &mut self.list_session.last_unread_by_account,
                        account_id,
                        inbox_unread,
                    );
                    if delta > 0 {
                        total_new_unread = total_new_unread.saturating_add(delta);
                        notify_account_id = Some(account_id);
                    }
                    let selected_removed = folder_selection_removed(
                        self.current_view,
                        self.selected_folder_id,
                        self.folders_by_account.get(&account_id).map(Vec::as_slice),
                        &folders,
                    );
                    self.folders_by_account.insert(account_id, folders);
                    // 启动恢复的账号文件夹视图要等文件夹清单到达才能解析
                    // 视图排序覆盖；解析到不同排序时重载当前页。
                    if self.current_view == CurrentView::AccountFolder
                        && self
                            .folders_by_account
                            .values()
                            .any(|fs| fs.iter().any(|f| f.id == self.selected_folder_id))
                    {
                        let prev_sort = self.list_sort;
                        self.resolve_list_sort_for_current_view();
                        if self.list_sort != prev_sort {
                            self.reset_list_pagination();
                            self.reload_current_page(cx);
                        }
                    }
                    if self.folder_action_busy {
                        self.folder_action_busy = false;
                        self.folder_action = None;
                        self.folder_action_error = None;
                    }
                    if selected_removed {
                        self.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
                        self.current_view = CurrentView::UnifiedInbox;
                        self.clear_selected_message();
                        self.reset_list_pagination();
                        self.reload_current_page(cx);
                    }
                    folders_updated = true;
                    // 任务四：新文件夹可能出现（首次同步 / 新账号），重新允许
                    // 后台历史索引探测；实际续排仍由下一个事件驱动点执行。
                    self.list_session.backfill.on_scope_refresh();
                    self.with_settings_window(cx, |_, _, cx| cx.notify());
                }
                WorkerEvent::MessagesPageLoaded { request_id, page } => {
                    if latest_unread_preview.is_none() {
                        if let Some(msg) = page.items.iter().find(|m| m.unread) {
                            let (name, email) = split_sender(&msg.sender);
                            let from = if name.is_empty() {
                                if email.is_empty() {
                                    msg.sender.clone()
                                } else {
                                    email
                                }
                            } else {
                                name
                            };
                            latest_unread_preview = Some(NotifyPreview {
                                sender: from,
                                subject: msg.subject.clone(),
                                reference: MailNotificationRef::new(
                                    msg.account_id,
                                    msg.folder_id,
                                    msg.id,
                                    msg.uid,
                                ),
                            });
                        }
                    }
                    let cross_folder_search = !self.effective_list_query().trim().is_empty()
                        && self.search_scope == SearchScope::AllFolders;
                    let unsolicited_matches = !cross_folder_search
                        && match self.current_view {
                            CurrentView::UnifiedInbox => {
                                !self.demo_mode && page.folder_id == UNIFIED_INBOX_FOLDER_ID
                            }
                            CurrentView::AccountFolder => page.folder_id == self.selected_folder_id,
                            _ => false,
                        };
                    let decision = self.resolve_page_response(
                        request_id,
                        |view| match view {
                            PageViewSignature::UnifiedInbox => {
                                page.folder_id == UNIFIED_INBOX_FOLDER_ID
                            }
                            PageViewSignature::AccountFolder { folder_id } => {
                                page.folder_id == *folder_id
                            }
                            _ => false,
                        },
                        unsolicited_matches,
                        true,
                    );
                    if decision == crate::app::list_actions::PageResponseDecision::Apply {
                        self.merge_loaded_page(page, cx);
                    }
                    // 任务四：首屏页面就绪后启动后台历史索引；此后每次列表页
                    // 事件都会顺带检查是否需要续排（in-flight 保证最多一个批次）。
                    self.maybe_drive_backfill(cx);
                }
                WorkerEvent::OlderMessagesLoaded {
                    folder_id: _,
                    fetched_count,
                    has_more_remote: _,
                } => {
                    self.loading_more_remote = false;
                    self.clear_transient_status_line();
                    if fetched_count > 0 {
                        self.push_toast(
                            "older-messages",
                            ToastKind::Success,
                            format!("已加载 {fetched_count} 封更早邮件"),
                            None,
                            cx,
                        );
                        self.reload_current_page(cx);
                    } else {
                        self.push_toast(
                            "older-messages",
                            ToastKind::Info,
                            "已加载全部历史邮件",
                            None,
                            cx,
                        );
                    }
                }
                WorkerEvent::BackfillHistoryBatchDone {
                    folder_id,
                    fetched_count,
                    body_only,
                    has_more_remote,
                } => {
                    // 仅当本批确有新邮件头落盘且展示范围覆盖该文件夹（统一视图
                    // 或正选中该文件夹）时才刷新页面；后台其他文件夹或纯正文
                    // 索引批次不重绘，避免索引期间列表高频抖动。
                    let view_covers_folder =
                        !matches!(self.current_view, CurrentView::AccountFolder)
                            || folder_id == self.selected_folder_id;
                    if fetched_count > 0 && !body_only && view_covers_folder {
                        self.reload_current_page(cx);
                    }
                    self.list_session.backfill.on_batch_done(has_more_remote);
                    self.maybe_drive_backfill(cx);
                }
                WorkerEvent::MessageBodyLoaded(detail) => {
                    let popped_out = self
                        .reader_session
                        .pending_popout_message_ids
                        .remove(&detail.id);
                    let detail = Arc::new(detail);
                    if self
                        .reader_session
                        .popout_message_windows
                        .contains_key(&detail.id)
                    {
                        self.reader_session
                            .popout_sync_patches
                            .entry(detail.id)
                            .or_default()
                            .updated_detail = Some(Arc::clone(&detail));
                    }
                    if popped_out {
                        self.pop_out_message_window(Arc::clone(&detail), cx);
                    }
                    if !should_update_main_reader_on_body_loaded(
                        detail.id,
                        self.reader_session.pending_body_message_id,
                        popped_out,
                        self.selected_message.as_ref().map(|m| m.id),
                    ) {
                        // 用户已切换主阅读器邮件，或仅在独立窗口打开：不覆盖主阅读器。
                        continue;
                    }
                    let pending = self.list_session.pending_row_action.take();
                    let mark_thread_seen =
                        self.reader_session.pending_mark_thread_seen.take() == Some(detail.id);
                    self.set_selected_message(Arc::clone(&detail));
                    if mark_thread_seen && self.is_collapsed_thread_head(detail.id) {
                        self.mark_thread_same_folder_unread_seen(&detail);
                    }
                    let decrypt_purpose = PgpPassphrasePurpose::DecryptMessage {
                        account_id: detail.account_id,
                        message_id: detail.id,
                    };
                    if let Some(kind) = should_auto_prompt_decrypt_passphrase(
                        detail.pgp_status.as_ref(),
                        self.pgp_prompted_failures.contains(&decrypt_purpose),
                        self.pgp_passphrase_prompt.is_some(),
                    ) {
                        self.pgp_prompted_failures.insert(decrypt_purpose.clone());
                        let err = (kind == kitemail_mail_core::pgp::PgpErrorKind::BadPassphrase)
                            .then_some(SharedString::from("私钥口令错误，请重新输入"));
                        self.open_pgp_passphrase_prompt(
                            decrypt_purpose,
                            "输入 OpenPGP 私钥口令",
                            "该邮件使用受口令保护的私钥加密，请输入口令以解锁解密。",
                            err,
                            cx,
                        );
                    } else if !matches!(
                        detail.pgp_status.as_ref().and_then(|s| s.error_kind),
                        Some(
                            kitemail_mail_core::pgp::PgpErrorKind::PassphraseRequired
                                | kitemail_mail_core::pgp::PgpErrorKind::BadPassphrase
                        )
                    ) {
                        self.pgp_prompted_failures.remove(&decrypt_purpose);
                    }
                    // B-2：行菜单挂起的动作（回复 / 复制正文 / 查看原文）在正文就绪后执行。
                    if let Some((msg_id, action)) = pending {
                        if msg_id == detail.id {
                            // 同样运行在 `HylkiApp::update` 内部，需延后一 tick 再更新自身实体。
                            let entity = cx.entity();
                            let handle = self.window_handle;
                            cx.defer(move |cx| {
                                let _ = handle.update(cx, |_, window, cx| {
                                    entity.update(cx, |app, cx| {
                                        app.finish_pending_row_action(&detail, window, cx);
                                    });
                                });
                            });
                        } else {
                            self.list_session.pending_row_action = Some((msg_id, action));
                        }
                    }
                }
                WorkerEvent::ReceiptAnswered {
                    account_id,
                    message_id,
                    answer,
                    result,
                } => {
                    self.reader_session
                        .receipt_inflight
                        .remove(&(account_id, message_id));
                    if let Some(state) = answer {
                        // 回执卡片按新的处理状态重绘：会话卡片与单封详情同步。
                        if let Some(detail_arc) = self.selected_message.as_mut().filter(|d| {
                            d.id == message_id
                                || d.thread_messages.iter().any(|m| m.id == message_id)
                        }) {
                            let detail = Arc::make_mut(detail_arc);
                            if detail.id == message_id {
                                detail.receipt_answer = Some(state);
                            }
                            for tm in detail.thread_messages.iter_mut() {
                                if tm.id == message_id {
                                    tm.receipt_answer = Some(state);
                                }
                            }
                            self.reader_session.selected_detail_rev =
                                self.reader_session.selected_detail_rev.wrapping_add(1);
                        }
                    }
                    match result {
                        Ok(()) if answer == Some(ReceiptAnswer::Sent) => self.push_toast(
                            "read-receipt",
                            ToastKind::Success,
                            "已读回执已发送",
                            None,
                            cx,
                        ),
                        Ok(()) => {}
                        Err(message) => self.push_toast(
                            "read-receipt",
                            ToastKind::Error,
                            format!("已读回执未发出：{message}"),
                            None,
                            cx,
                        ),
                    }
                    cx.notify();
                }
                WorkerEvent::RawMessageFetched { message_id, bytes } => {
                    // B-2：.eml 原始字节已取回，弹系统保存对话框写出「主题.eml」。
                    self.pending_eml_export = None;
                    let subject = self
                        .selected_message
                        .as_ref()
                        .filter(|d| d.id == message_id)
                        .map(|d| d.subject.clone())
                        .or_else(|| {
                            self.current_page
                                .items
                                .iter()
                                .find(|m| m.id == message_id)
                                .map(|m| m.subject.clone())
                        })
                        .unwrap_or_else(|| "邮件".to_string());
                    self.export_eml_bytes(&subject, bytes, cx);
                }
                WorkerEvent::DraftsUpdated { drafts } => {
                    self.drafts = drafts;
                }
                WorkerEvent::TemplatesUpdated { templates } => {
                    self.templates = templates;
                }
                WorkerEvent::OutboxUpdated { account_id, items } => {
                    // 若正在撤销的令牌还在等待结果，不提前清除，等 OutboxUndoResult 统一处理。
                    self.compose_session.pending_sends.retain(|p| {
                        if p.account_id != account_id
                            || p.undo_requested
                            || p.enqueue_failed.is_some()
                        {
                            return true;
                        }
                        let Some(outbox_id) = p.outbox_id else {
                            return true;
                        };
                        match items.iter().find(|item| item.id == outbox_id) {
                            Some(item) => matches!(
                                item.status,
                                kitemail_mail_core::OutboxStatus::Queued
                                    | kitemail_mail_core::OutboxStatus::Sending
                            ),
                            None => false,
                        }
                    });
                    for p in &mut self.compose_session.pending_sends {
                        if p.account_id == account_id {
                            if let Some(outbox_id) = p.outbox_id {
                                if items.iter().any(|item| {
                                    item.id == outbox_id
                                        && item.status == kitemail_mail_core::OutboxStatus::Sending
                                }) {
                                    p.sending_now = true;
                                }
                            }
                        }
                    }
                    self.expanded_outbox_errors.retain(|(aid, oid)| {
                        *aid != account_id || items.iter().any(|item| item.id == *oid)
                    });
                    if let Some((aid, oid)) = self.focused_outbox_item {
                        if aid == account_id && !items.iter().any(|item| item.id == oid) {
                            self.focused_outbox_item = None;
                        }
                    }
                    self.pgp_prompted_failures.retain(|p| {
                        !matches!(
                            p,
                            PgpPassphrasePurpose::RetryOutbox {
                                account_id: aid,
                                outbox_id: oid
                            } if *aid == account_id
                                && !items.iter().any(|item| {
                                    item.id == *oid
                                        && item.status == kitemail_mail_core::OutboxStatus::Failed
                                })
                        )
                    });
                    if let Some((outbox_id, subject, kind)) = find_outbox_passphrase_prompt_target(
                        account_id,
                        &items,
                        &self.pgp_prompted_failures,
                        self.pgp_passphrase_prompt.is_some(),
                    ) {
                        let purpose = PgpPassphrasePurpose::RetryOutbox {
                            account_id,
                            outbox_id,
                        };
                        self.pgp_prompted_failures.insert(purpose.clone());
                        let subj = if subject.trim().is_empty() {
                            "(无主题)".to_string()
                        } else {
                            subject
                        };
                        let err = (kind == kitemail_mail_core::pgp::PgpErrorKind::BadPassphrase)
                            .then_some(SharedString::from("OpenPGP 私钥口令错误，请重试"));
                        self.open_pgp_passphrase_prompt(
                            purpose,
                            "输入 OpenPGP 私钥口令",
                            format!("发送邮件「{subj}」需要解锁签名私钥，请输入口令重试发送。"),
                            err,
                            cx,
                        );
                    }
                    if items.is_empty() {
                        self.outbox_by_account.remove(&account_id);
                    } else {
                        self.outbox_by_account.insert(account_id, items);
                    }
                    if self.outbox_by_account.is_empty() {
                        self.outbox_expanded = false;
                    }
                }
                WorkerEvent::OutboxEnqueued {
                    token,
                    account_id,
                    outbox_id,
                    send_at,
                    scheduled,
                } => {
                    let Some(pos) = self
                        .compose_session
                        .pending_sends
                        .iter()
                        .position(|p| p.token == token)
                    else {
                        continue;
                    };
                    let is_scheduled = scheduled
                        || self.compose_session.pending_sends[pos]
                            .scheduled_at
                            .is_some();
                    let undo_requested = {
                        let pending = &mut self.compose_session.pending_sends[pos];
                        pending.outbox_id = Some(outbox_id);
                        pending.deadline_utc_secs = send_at;
                        pending.undo_requested
                    };
                    if is_scheduled {
                        if undo_requested {
                            let result = self
                                .worker
                                .as_ref()
                                .ok_or_else(|| "邮件后台线程不可用".to_string())
                                .and_then(|w| {
                                    w.send_checked(MailRequest::UndoOutboxItem {
                                        account_id,
                                        outbox_id,
                                        token,
                                    })
                                });
                            if let Err(message) = result {
                                self.quitting = false;
                                self.update.cancel_install();
                                if let Some(p) = self
                                    .compose_session
                                    .pending_sends
                                    .iter_mut()
                                    .find(|p| p.token == token)
                                {
                                    p.undo_requested = false;
                                }
                                self.push_toast(
                                    format!("undo-fail-{token}"),
                                    ToastKind::Error,
                                    message,
                                    None,
                                    cx,
                                );
                            }
                        } else {
                            let scheduled_at = self.compose_session.pending_sends[pos]
                                .scheduled_at
                                .or(send_at);
                            self.compose_session.pending_sends.remove(pos);
                            let when = scheduled_at
                                .map(compose_schedule::schedule_label)
                                .unwrap_or_else(|| "指定时间".to_string());
                            self.push_toast(
                                format!("scheduled-ok-{outbox_id}"),
                                ToastKind::Success,
                                format!("已排入定时发送：{when}"),
                                Some(ToastAction {
                                    label: "查看发件箱".into(),
                                    primary: false,
                                    kind: ToastActionKind::ViewOutbox {
                                        account_id,
                                        outbox_id,
                                    },
                                }),
                                cx,
                            );
                            if self.quitting {
                                self.quit_app(cx);
                            }
                        }
                    } else if self.quitting && !undo_requested {
                        // 退出保留发件箱 queued 状态与原有 send_at。
                        self.quit_app(cx);
                    } else if undo_requested {
                        let result = self
                            .worker
                            .as_ref()
                            .ok_or_else(|| "邮件后台线程不可用".to_string())
                            .and_then(|w| {
                                w.send_checked(MailRequest::UndoOutboxItem {
                                    account_id,
                                    outbox_id,
                                    token,
                                })
                            });
                        if let Err(message) = result {
                            self.quitting = false;
                            self.update.cancel_install();
                            if let Some(p) = self
                                .compose_session
                                .pending_sends
                                .iter_mut()
                                .find(|p| p.token == token)
                            {
                                p.undo_requested = false;
                            }
                            self.push_toast(
                                format!("undo-fail-{token}"),
                                ToastKind::Error,
                                message,
                                None,
                                cx,
                            );
                        }
                    } else if self.compose_session.pending_sends[pos].commit_requested
                        || self.compose_session.pending_sends[pos].total_delay_secs == 0
                    {
                        self.commit_pending_send(token, cx);
                    } else {
                        self.ensure_send_ticker(cx);
                    }
                    cx.notify();
                }
                WorkerEvent::OutboxEnqueueFailed {
                    token,
                    message,
                    recovered_draft_id,
                } => {
                    self.quitting = false;
                    self.update.cancel_install();
                    if let Some(pos) = self
                        .compose_session
                        .pending_sends
                        .iter()
                        .position(|p| p.token == token)
                    {
                        if recovered_draft_id.is_some() {
                            self.compose_session.pending_sends.remove(pos);
                        } else {
                            let pending = &mut self.compose_session.pending_sends[pos];
                            pending.undo_requested = false;
                            pending.commit_requested = false;
                            pending.sending_now = false;
                            pending.enqueue_failed = Some(SharedString::from(message.clone()));
                        }
                    }
                    if recovered_draft_id.is_some() {
                        self.push_recovery_toast(
                            format!("enqueue-fail-{token}"),
                            ToastKind::Error,
                            format!("发送入队失败：{message}"),
                            Some("原邮件内容已保存到草稿，可随时继续编辑。".into()),
                            Some(ToastAction {
                                label: "查看草稿".into(),
                                primary: true,
                                kind: ToastActionKind::ViewDrafts,
                            }),
                            cx,
                        );
                    } else {
                        self.push_recovery_toast(
                            format!("enqueue-fail-{token}"),
                            ToastKind::Error,
                            format!("发送入队失败：{message}"),
                            Some("邮件暂时保留在内存中，请点击恢复编辑以免丢失。".into()),
                            Some(ToastAction {
                                label: "恢复编辑".into(),
                                primary: true,
                                kind: ToastActionKind::RecoverCompose,
                            }),
                            cx,
                        );
                    }
                    cx.notify();
                }
                WorkerEvent::QuitPrepared { result } => {
                    self.quit_preparing = false;
                    match result {
                        Ok(()) if self.quitting => {
                            self.shutdown_tray();
                            cx.quit();
                        }
                        Ok(()) => {}
                        Err(message) => {
                            self.quitting = false;
                            self.update.cancel_install();
                            self.push_toast("quit-failed", ToastKind::Error, message, None, cx);
                        }
                    }
                }
                WorkerEvent::OutboxUndoResult {
                    token,
                    account_id: _,
                    outbox_id: _,
                    result,
                } => {
                    if let Some(pos) = self
                        .compose_session
                        .pending_sends
                        .iter()
                        .position(|p| p.token == token)
                    {
                        match result {
                            Ok(outcome) => {
                                let origin = self.compose_session.pending_sends[pos].origin;
                                self.compose_session.pending_sends.remove(pos);
                                match outcome {
                                    UndoOutboxOutcome::Restored { draft_id, draft } => {
                                        let handle = self.window_handle;
                                        cx.spawn(async move |this, cx| {
                                            let _ = cx.update(|cx| {
                                                handle.update(cx, |_, window, cx| {
                                                    let _ = this.update(cx, |app, cx| {
                                                        app.handle_restored_draft_from_undo(
                                                            draft_id,
                                                            draft,
                                                            Some(origin),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                })
                                            });
                                        })
                                        .detach();
                                    }
                                    UndoOutboxOutcome::AlreadySending => {
                                        self.push_toast(
                                            format!("undo-sending-{token}"),
                                            ToastKind::Warning,
                                            "邮件已开始投递，无法撤销",
                                            None,
                                            cx,
                                        );
                                    }
                                    UndoOutboxOutcome::NotFound => {
                                        self.push_toast(
                                            format!("undo-missing-{token}"),
                                            ToastKind::Info,
                                            "邮件已发送或不在发件箱队列中",
                                            None,
                                            cx,
                                        );
                                    }
                                }
                            }
                            Err(message) => {
                                self.quitting = false;
                                self.update.cancel_install();
                                if let Some(pending) =
                                    self.compose_session.pending_sends.get_mut(pos)
                                {
                                    pending.undo_requested = false;
                                }
                                self.push_toast(
                                    format!("undo-err-{token}"),
                                    ToastKind::Error,
                                    format!("撤销发送失败：{message}"),
                                    None,
                                    cx,
                                );
                            }
                        }
                    } else if let Ok(outcome) = result {
                        // 侧栏发件箱直接点击「撤销并恢复草稿 / 取消定时并恢复草稿」
                        match outcome {
                            UndoOutboxOutcome::Restored { draft_id, draft } => {
                                let handle = self.window_handle;
                                cx.spawn(async move |this, cx| {
                                    let _ = cx.update(|cx| {
                                        handle.update(cx, |_, window, cx| {
                                            let _ = this.update(cx, |app, cx| {
                                                app.handle_restored_draft_from_undo(
                                                    draft_id, draft, None, window, cx,
                                                );
                                            });
                                        })
                                    });
                                })
                                .detach();
                            }
                            UndoOutboxOutcome::AlreadySending => {
                                self.push_toast(
                                    "sidebar-undo-sending",
                                    ToastKind::Warning,
                                    "邮件已开始投递，无法撤销",
                                    None,
                                    cx,
                                );
                            }
                            UndoOutboxOutcome::NotFound => {
                                self.push_toast(
                                    "sidebar-undo-missing",
                                    ToastKind::Info,
                                    "发件箱记录已不存在",
                                    None,
                                    cx,
                                );
                            }
                        }
                    } else if let Err(message) = result {
                        self.push_toast(
                            "sidebar-undo-err",
                            ToastKind::Error,
                            format!("恢复草稿失败：{message}"),
                            None,
                            cx,
                        );
                    }
                    if self.quitting {
                        let has_undo = self
                            .compose_session
                            .pending_sends
                            .iter()
                            .any(|p| p.undo_requested);
                        if has_undo {
                            self.quitting = false;
                            self.update.cancel_install();
                        } else {
                            self.quit_app(cx);
                        }
                    }
                    cx.notify();
                }
                WorkerEvent::DraftSent {
                    account_id,
                    outbox_id,
                    subject,
                    pgp_warning,
                } => {
                    self.compose_session.pending_sends.retain(|p| {
                        !(p.account_id == account_id && p.outbox_id == Some(outbox_id))
                    });
                    let subj = subject.trim();
                    let msg = if subj.is_empty() {
                        "邮件已发出".to_string()
                    } else {
                        format!("邮件已发出：「{subj}」")
                    };
                    if let Some(warn) = pgp_warning {
                        self.push_recovery_toast(
                            format!("draft-sent-{account_id}-{outbox_id}"),
                            ToastKind::Warning,
                            msg,
                            Some(SharedString::from(warn)),
                            None,
                            cx,
                        );
                    } else {
                        self.push_toast(
                            format!("draft-sent-{account_id}-{outbox_id}"),
                            ToastKind::Success,
                            msg,
                            None,
                            cx,
                        );
                    }
                }
                WorkerEvent::SentCopySaveFailed {
                    account_id,
                    outbox_id,
                    subject,
                    message,
                } => {
                    let subj = subject.trim();
                    let label = if subj.is_empty() {
                        "(无主题)".to_string()
                    } else {
                        subj.to_string()
                    };
                    self.push_recovery_toast(
                        format!("sent-copy-fail-{account_id}-{outbox_id}"),
                        ToastKind::Warning,
                        "邮件已发出，但保存到「已发送」失败",
                        Some(SharedString::from(format!("{label}：{message}"))),
                        None,
                        cx,
                    );
                }
                WorkerEvent::OutboxDeliveryFailed {
                    account_id,
                    outbox_id,
                    status,
                    subject,
                    message,
                } => {
                    self.compose_session.pending_sends.retain(|p| {
                        !(p.account_id == account_id && p.outbox_id == Some(outbox_id))
                    });
                    self.outbox_expanded = true;
                    self.focused_outbox_item = Some((account_id, outbox_id));
                    self.expanded_outbox_errors.insert((account_id, outbox_id));
                    let subj = subject.trim();
                    let label = if subj.is_empty() {
                        "(无主题)".to_string()
                    } else {
                        subj.to_string()
                    };
                    let uncertain = status == kitemail_mail_core::OutboxStatus::Uncertain;
                    self.push_recovery_toast(
                        format!("outbox-delivery-fail-{account_id}-{outbox_id}"),
                        if uncertain {
                            ToastKind::Warning
                        } else {
                            ToastKind::Error
                        },
                        if uncertain {
                            "发件结果待核对（请勿盲目重发）"
                        } else {
                            "邮件发送失败"
                        },
                        Some(SharedString::from(format!("{label}：{message}"))),
                        Some(ToastAction {
                            label: "查看发件箱".into(),
                            primary: true,
                            kind: ToastActionKind::ViewOutbox {
                                account_id,
                                outbox_id,
                            },
                        }),
                        cx,
                    );
                }
                WorkerEvent::FolderSyncFailed {
                    account_id,
                    folder_id: _,
                    folder_path,
                    folder_name,
                    user_initiated,
                    removed_from_server,
                    message,
                } => {
                    let display = if folder_name.trim().is_empty() {
                        folder_path.clone()
                    } else {
                        folder_name
                    };
                    if removed_from_server {
                        if user_initiated {
                            self.push_settings_recovery_or_main_toast(
                                format!("folder-missing-{account_id}-{folder_path}"),
                                ToastKind::Warning,
                                format!("文件夹「{display}」在服务器上已不存在"),
                                Some(SharedString::from(message)),
                                Some(ToastAction {
                                    label: "刷新文件夹".into(),
                                    primary: true,
                                    kind: ToastActionKind::RefreshFolders { account_id },
                                }),
                                cx,
                            );
                        }
                    } else {
                        self.account_sync_errors
                            .insert(account_id, SharedString::from(message.clone()));
                        if user_initiated {
                            self.push_settings_recovery_or_main_toast(
                                format!("folder-sync-fail-{account_id}-{folder_path}"),
                                ToastKind::Error,
                                format!("同步文件夹「{display}」失败"),
                                Some(SharedString::from(message)),
                                Some(ToastAction {
                                    label: "重试同步".into(),
                                    primary: true,
                                    kind: ToastActionKind::RefreshFolders { account_id },
                                }),
                                cx,
                            );
                        }
                    }
                }
                WorkerEvent::FolderSynced {
                    account_id,
                    folder_id,
                    folder_path,
                    folder_name,
                } => {
                    if !self.demo_mode {
                        let special = self
                            .accounts
                            .iter()
                            .find(|a| a.id == account_id)
                            .map(|a| &a.special_folders);
                        if folder_matches_current_view(
                            self.current_view,
                            self.selected_folder_id,
                            folder_id,
                            &folder_name,
                            &folder_path,
                            special,
                        ) {
                            let account_folder_needs_reapply = self.current_view
                                == CurrentView::AccountFolder
                                && (!self.effective_list_query().trim().is_empty()
                                    || self.quick_filters != QuickFilterSet::default()
                                    || self.list_sort != MessageSort::DateNewest);
                            if self.current_view != CurrentView::AccountFolder
                                || account_folder_needs_reapply
                            {
                                reload_view_after_folder_sync = true;
                            }
                        }
                        if is_account_sent_folder(&folder_name, &folder_path, special) {
                            refresh_thread_accounts.insert(account_id);
                        }
                        let is_inbox =
                            folder_path.eq_ignore_ascii_case("INBOX") || folder_name == "收件箱";
                        if is_inbox {
                            self.maybe_refresh_inbox_quota(account_id, cx);
                        }
                    }
                    self.with_settings_window(cx, |_, _, cx| cx.notify());
                }
                WorkerEvent::FilterRulesFinished {
                    account_id: _,
                    report,
                } => {
                    // 自动执行只回报有结果的那些轮次；手动运行总会回来，反馈写进
                    // 设置页的过滤器反馈条。
                    let ok = report.failed == 0;
                    if report.manual {
                        self.push_settings_or_main_toast(
                            "filter-run-report",
                            if ok {
                                ToastKind::Success
                            } else {
                                ToastKind::Warning
                            },
                            report.summary(),
                            None,
                            cx,
                        );
                    } else if report.failed > 0 {
                        // 自动执行只在有失败时打扰：失败动作已保留邮件真实状态。
                        self.push_settings_or_main_toast(
                            "filter-auto-report",
                            ToastKind::Warning,
                            report.summary(),
                            None,
                            cx,
                        );
                    }
                    if report.matched > 0 || report.succeeded > 0 {
                        self.reload_current_page(cx);
                    }
                    cx.notify();
                }
                WorkerEvent::AccountSyncFinished {
                    account_id,
                    user_initiated,
                    failed_folders,
                } => {
                    // 审计第 6 项：推送 / 定时 / 手动同步都算这一轮完成，按账号轮询
                    // 从这里重新起算，避免刚同步完又被定时器判到期（重复同步）。
                    self.list_session
                        .poll_last_sync
                        .insert(account_id, Instant::now());
                    self.syncing_accounts.remove(&account_id);
                    if failed_folders.is_empty() {
                        self.account_sync_errors.remove(&account_id);
                        self.expanded_account_errors.remove(&account_id);
                        if user_initiated {
                            let label = self
                                .accounts
                                .iter()
                                .find(|a| a.id == account_id)
                                .map(|a| a.display_label())
                                .unwrap_or_else(|| format!("账号 #{account_id}"));
                            self.push_settings_or_main_toast(
                                format!("acc-sync-ok-{account_id}"),
                                ToastKind::Success,
                                format!("{label} 已完成同步"),
                                None,
                                cx,
                            );
                        }
                    } else {
                        let summary = failed_folders
                            .iter()
                            .map(|(f, e)| format!("{f}: {e}"))
                            .collect::<Vec<_>>()
                            .join("；");
                        self.account_sync_errors
                            .insert(account_id, SharedString::from(summary.clone()));
                        if user_initiated {
                            self.push_settings_recovery_or_main_toast(
                                format!("acc-sync-partial-{account_id}"),
                                ToastKind::Warning,
                                format!("部分文件夹同步失败（{} 个）", failed_folders.len()),
                                Some(SharedString::from(summary)),
                                Some(ToastAction {
                                    label: "账号设置".into(),
                                    primary: false,
                                    kind: ToastActionKind::OpenAccountSettings {
                                        account_id: Some(account_id),
                                    },
                                }),
                                cx,
                            );
                        }
                    }
                    self.clear_transient_status_line();
                }
                WorkerEvent::MessageBodyLoadFailed {
                    account_id: _,
                    message_id,
                    message,
                } => {
                    if self.reader_session.pending_body_message_id == Some(message_id) {
                        self.reader_session.pending_body_message_id = None;
                    }
                    if self.reader_session.pending_mark_thread_seen == Some(message_id) {
                        self.reader_session.pending_mark_thread_seen = None;
                    }
                    self.reader_session
                        .pending_popout_message_ids
                        .remove(&message_id);
                    self.push_toast(
                        format!("body-fail-{message_id}"),
                        ToastKind::Error,
                        format!("加载邮件正文失败：{message}"),
                        None,
                        cx,
                    );
                }
                WorkerEvent::EmlExportFailed {
                    account_id: _,
                    message_id,
                    message,
                } => {
                    if self.pending_eml_export == Some(message_id) {
                        self.pending_eml_export = None;
                    }
                    self.push_toast(
                        format!("eml-fail-{message_id}"),
                        ToastKind::Error,
                        format!("导出 .eml 失败：{message}"),
                        None,
                        cx,
                    );
                }
                WorkerEvent::AttachmentSaved { path } => {
                    let mapped_id = self
                        .gallery
                        .as_ref()
                        .and_then(|g| g.update(cx, |state, _| state.finish_saved_path(&path)));
                    let open_temp_id = parse_pending_open_temp_id(&path);
                    let saved_id = mapped_id.or(open_temp_id).or_else(|| {
                        if self.reader_session.downloading_attachment_ids.len() == 1 {
                            self.reader_session
                                .downloading_attachment_ids
                                .iter()
                                .next()
                                .copied()
                        } else {
                            None
                        }
                    });
                    if let Some(id) = saved_id {
                        self.reader_session.downloading_attachment_ids.remove(&id);
                        self.reader_session.attachment_item_errors.remove(&id);
                        if let Some(ref g) = self.gallery {
                            g.update(cx, |state, cx| {
                                state.set_saving(id, false);
                                state.clear_item_error(id);
                                cx.notify();
                            });
                        }
                    } else if !self.reader_session.downloading_attachment_ids.is_empty() {
                        // 回执缺少可定位 ID 时保守清理，避免保存中状态永久悬挂。
                        self.reader_session.downloading_attachment_ids.clear();
                        if let Some(ref g) = self.gallery {
                            let ids: Vec<u32> =
                                self.gallery_items.iter().map(|item| item.id).collect();
                            g.update(cx, |state, cx| {
                                for id in ids {
                                    state.set_saving(id, false);
                                }
                                cx.notify();
                            });
                        }
                    }
                    if parse_pending_open_temp_id(&path).is_some() {
                        if let Err(err) = launch_file_with_default_app(&path) {
                            self.push_toast(
                                "att-open-fail",
                                ToastKind::Error,
                                format!("打开附件失败：{err}"),
                                None,
                                cx,
                            );
                        } else {
                            self.push_toast(
                                "att-opened",
                                ToastKind::Success,
                                "已使用系统默认应用打开附件",
                                None,
                                cx,
                            );
                        }
                    } else {
                        self.push_toast(
                            "att-saved",
                            ToastKind::Success,
                            format!("附件已保存至：{}", path.display()),
                            None,
                            cx,
                        );
                    }
                }
                WorkerEvent::AttachmentsSaved { count, dest_dir } => {
                    self.reader_session.saving_all_attachments = false;
                    self.push_toast(
                        "att-saved-all",
                        ToastKind::Success,
                        format!("已保存 {count} 个附件至：{}", dest_dir.display()),
                        None,
                        cx,
                    );
                }
                WorkerEvent::Status { account_id, text } => {
                    if Self::is_persistent_worker_status(&text) {
                        self.toast_hub.status_line = SharedString::from(text);
                    } else {
                        self.clear_transient_status_line();
                        if !text.trim().is_empty() {
                            let key = if text.as_str() == "正文缓存已清理" {
                                "clear-body-cache".to_string()
                            } else {
                                account_id
                                    .map(|id| format!("worker-status-{id}"))
                                    .unwrap_or_else(|| "worker-status".to_string())
                            };
                            self.push_settings_or_main_toast(key, ToastKind::Info, text, None, cx);
                        }
                    }
                }
                WorkerEvent::Error {
                    account_id,
                    message,
                } => {
                    let clear_oauth = should_clear_oauth_on_worker_error(
                        self.oauth_in_progress,
                        account_id,
                        &message,
                    );
                    let account_busy = if self.account_verifying {
                        Some("account-verify")
                    } else if clear_oauth {
                        Some("account-oauth")
                    } else if self.account_saving {
                        Some("account-save")
                    } else {
                        None
                    };
                    self.account_verifying = false;
                    if !clear_oauth {
                        self.account_saving = false;
                    }
                    if clear_oauth {
                        self.oauth_in_progress = false;
                    }
                    self.loading_more_local = false;
                    self.pending_eml_export = None;
                    self.reader_session.pending_body_message_id = None;
                    self.reader_session.pending_mark_thread_seen = None;
                    self.reader_session.pending_popout_message_ids.clear();
                    let mut failed_downloading_ids: Vec<u32> = self
                        .reader_session
                        .downloading_attachment_ids
                        .drain()
                        .collect();
                    if let Some(ref g) = self.gallery {
                        let pending_ids = g.update(cx, |state, _| state.take_pending_save_ids());
                        failed_downloading_ids.extend(pending_ids);
                    }
                    failed_downloading_ids.sort_unstable();
                    failed_downloading_ids.dedup();
                    self.reader_session.attachment_thumb_requested.clear();
                    if let Some(preview) = self.reader_session.drawer_image_preview.as_mut() {
                        if matches!(preview.status, DrawerImagePreviewStatus::Loading) {
                            preview.status = DrawerImagePreviewStatus::Failed(SharedString::from(
                                message.clone(),
                            ));
                        }
                    }
                    self.reader_session.saving_all_attachments = false;
                    if self.folder_action_busy {
                        self.folder_action_busy = false;
                        self.folder_action_error = Some(SharedString::from(message.clone()));
                    }
                    let err_for_win = message.clone();
                    self.with_settings_window(cx, move |win, _, cx| {
                        win.on_account_save_failed(cx);
                        win.on_local_archive_worker_error(&err_for_win, cx);
                    });
                    if self.main_view == MainContentView::Contacts {
                        if let Some(ref c) = self.contacts {
                            let msg = message.clone();
                            c.update(cx, |state, cx| {
                                state.set_feedback(false, msg);
                                cx.notify();
                            });
                        }
                    }
                    if let Some(aid) = self.gallery_preview_pending.take() {
                        if let Some(ref g) = self.gallery {
                            let msg = message.clone();
                            g.update(cx, |state, cx| {
                                state.set_preview_failed(aid, msg);
                                cx.notify();
                            });
                        }
                    }
                    for aid in failed_downloading_ids {
                        self.reader_session
                            .attachment_item_errors
                            .insert(aid, SharedString::from(message.clone()));
                        if let Some(ref g) = self.gallery {
                            let msg = message.clone();
                            g.update(cx, |state, cx| {
                                state.set_item_error(aid, msg);
                                cx.notify();
                            });
                        }
                    }
                    if let Some(aid) = account_id {
                        self.account_sync_errors
                            .insert(aid, SharedString::from(message.clone()));
                    }
                    self.clear_transient_status_line();
                    if rollback_pending_removals(
                        &mut self.list_session.pending_removal_ids,
                        &mut self.list_session.pending_undos,
                        account_id,
                    ) {
                        self.list_view_cache.invalidate();
                    }
                    self.push_settings_or_main_toast(
                        account_busy.unwrap_or("worker-error"),
                        ToastKind::Error,
                        message,
                        None,
                        cx,
                    );
                }
                WorkerEvent::OAuthRebindRejected {
                    account_id: _,
                    returned_email,
                } => {
                    let message = format!(
                        "微软授权返回了不同的邮箱（{returned_email}），已保留原账号不变。请重新授权并选择原邮箱，或通过「添加账号」接入新邮箱。"
                    );
                    self.oauth_in_progress = false;
                    let err_for_win = message.clone();
                    self.with_settings_window(cx, move |win, _, cx| {
                        win.on_account_save_failed(cx);
                        win.on_local_archive_worker_error(&err_for_win, cx);
                    });
                    self.push_settings_or_main_toast(
                        "account-oauth",
                        ToastKind::Warning,
                        message,
                        None,
                        cx,
                    );
                }
                WorkerEvent::OAuthReauthorized { account_id, email } => {
                    self.account_sync_errors.remove(&account_id);
                    let message = format!("账号 {email} 重新授权成功");
                    self.oauth_in_progress = false;
                    self.with_settings_window(cx, |_, _, cx| cx.notify());
                    self.push_settings_or_main_toast(
                        "account-oauth",
                        ToastKind::Success,
                        message,
                        None,
                        cx,
                    );
                }
                WorkerEvent::MessageArchived {
                    account_id,
                    message_id,
                    dest_folder_path,
                    rfc_message_id,
                }
                | WorkerEvent::MessageMarkedSpam {
                    account_id,
                    message_id,
                    dest_folder_path,
                    rfc_message_id,
                } => {
                    if self
                        .reader_session
                        .popout_message_windows
                        .contains_key(&message_id)
                    {
                        let patch = self
                            .reader_session
                            .popout_sync_patches
                            .entry(message_id)
                            .or_default();
                        if !dest_folder_path.is_empty() {
                            patch.folder_path = Some(dest_folder_path.clone());
                        } else {
                            patch.deleted = true;
                        }
                    }
                    self.finish_message_move_receipt(
                        account_id,
                        message_id,
                        dest_folder_path,
                        rfc_message_id,
                        true,
                        cx,
                    );
                }
                WorkerEvent::MessageDeleted {
                    account_id,
                    message_id,
                    dest_folder_path,
                    rfc_message_id,
                } => {
                    if self
                        .reader_session
                        .popout_message_windows
                        .contains_key(&message_id)
                    {
                        self.reader_session
                            .popout_sync_patches
                            .entry(message_id)
                            .or_default()
                            .deleted = true;
                    }
                    self.finish_message_move_receipt(
                        account_id,
                        message_id,
                        dest_folder_path,
                        rfc_message_id,
                        true,
                        cx,
                    );
                }
                WorkerEvent::MessageMoved {
                    account_id,
                    message_id,
                    target_folder_path,
                    rfc_message_id,
                } => {
                    if self
                        .reader_session
                        .popout_message_windows
                        .contains_key(&message_id)
                    {
                        self.reader_session
                            .popout_sync_patches
                            .entry(message_id)
                            .or_default()
                            .folder_path = Some(target_folder_path.clone());
                    }
                    self.finish_message_move_receipt(
                        account_id,
                        message_id,
                        target_folder_path,
                        rfc_message_id,
                        false,
                        cx,
                    );
                }
                WorkerEvent::AllFoldersSearchLoaded { request_id, page } => {
                    let decision = self.resolve_page_response(
                        request_id,
                        |view| matches!(view, PageViewSignature::AllFoldersSearch { .. }),
                        false,
                        false,
                    );
                    if decision == crate::app::list_actions::PageResponseDecision::Apply {
                        self.merge_loaded_page(page, cx);
                    }
                }
                WorkerEvent::ServerSearchResults { query, items } => {
                    if query.trim() == self.search_query.trim() {
                        self.server_search_loading = false;
                        self.server_search_query = query;
                        self.server_search_results = items;
                        self.list_view_cache.invalidate();
                        self.clear_transient_status_line();
                    }
                }
                WorkerEvent::ForwardAttachmentsExported { message_id, paths } => {
                    if self.compose_session.pending_forward_msg_id == Some(message_id) {
                        let mut added = 0usize;
                        for path in paths {
                            if !self.compose_attachments.contains(&path) {
                                self.compose_attachments.push(path);
                                added += 1;
                            }
                        }
                        if added > 0 {
                            self.push_compose_or_main_toast(
                                format!("fwd-att-{message_id}"),
                                ToastKind::Info,
                                format!("已自动携带原邮件 {added} 个附件"),
                                None,
                                cx,
                            );
                        }
                    }
                }
                WorkerEvent::UnifiedViewLoaded {
                    request_id,
                    view,
                    page,
                } => {
                    let decision = self.resolve_page_response(
                        request_id,
                        |v| matches!(v, PageViewSignature::UnifiedView { view: vv } if *vv == view),
                        false,
                        false,
                    );
                    if decision == crate::app::list_actions::PageResponseDecision::Apply {
                        if view == kitemail_mail_core::UnifiedView::Unread {
                            self.list_session.record_unread_retained(&page.items);
                        }
                        self.merge_loaded_page(page, cx);
                    }
                }
                WorkerEvent::TagsLoaded { tags } => {
                    let had_prev_tags = !self.available_tags.is_empty();
                    self.apply_tags_list(tags, had_prev_tags, cx);
                }
                WorkerEvent::CachedAttachmentsLoaded { items } => {
                    self.gallery_items = items.clone();
                    if let Some(ref g) = self.gallery {
                        g.update(cx, |state, cx| {
                            state.set_items(items.clone());
                            cx.notify();
                        });
                    }
                }
                WorkerEvent::KnownContactsLoaded { request_id, items } => {
                    // 审计第 20 项：写信补全缓存按自动收集开关过滤来源
                    //（联系人页仍用完整列表，往来统计口径不变）。开关关闭时
                    // 邮件派生的候选不再进入补全；手工 / 导入 / 已同步的
                    // CardDAV 联系人始终保留。
                    let compose_items = if self.prefs.contacts_auto_collect_senders {
                        items.clone()
                    } else {
                        items
                            .iter()
                            .filter(|c| {
                                kitemail_mail_core::cache::contact_visible_for_compose(
                                    false,
                                    c.custom,
                                    c.remote_synced,
                                )
                            })
                            .cloned()
                            .collect()
                    };
                    match crate::app::list_actions::classify_contacts_response(
                        &mut self.inflight_contacts_requests,
                        self.contacts_request_generation,
                        &self.contacts_query,
                        self.known_contacts.is_empty(),
                        request_id,
                    ) {
                        crate::app::list_actions::ContactsResponseDecision::ApplyBoth => {
                            if self.contacts_query.is_empty() || self.known_contacts.is_empty() {
                                self.known_contacts = compose_items;
                            }
                            if let Some(ref c) = self.contacts {
                                c.update(cx, |state, cx| {
                                    state.set_contacts(items);
                                    cx.notify();
                                });
                            }
                        }
                        crate::app::list_actions::ContactsResponseDecision::ApplyComposeOnly => {
                            self.known_contacts = compose_items;
                        }
                        crate::app::list_actions::ContactsResponseDecision::UnsolicitedRefreshSearch => {
                            self.known_contacts = compose_items;
                            if self.main_view == MainContentView::Contacts {
                                self.request_known_contacts(cx);
                            }
                        }
                        crate::app::list_actions::ContactsResponseDecision::Drop => {}
                    }
                }
                // F-4：草稿落库回执——绑定新分配的本地草稿 ID，自动保存时显示提示。
                WorkerEvent::DraftSaved { draft_id } => {
                    if self.has_active_compose() && draft_id > 0 {
                        if self.compose_session.compose_draft_id.is_none() {
                            self.compose_session.compose_draft_id = Some(draft_id);
                            if self.compose_session.compose_autosave_pending {
                                self.compose_session.compose_autosaved_new = true;
                            }
                        }
                        if self.compose_session.compose_autosave_pending {
                            let now = chrono::Local::now().format("%H:%M").to_string();
                            self.compose_autosaved_at = Some(SharedString::from(now));
                        }
                    }
                    self.compose_session.compose_autosave_pending = false;
                    cx.notify();
                }
                // F-5：批量导入回执（`KnownContactsLoaded` 已先行刷新列表）。
                WorkerEvent::ContactsImported { added, skipped } => {
                    let msg =
                        format!("联系人导入完成：新增 {added} 个，跳过 {skipped} 个（重复或无效）");
                    if let Some(ref c) = self.contacts {
                        let m = msg.clone();
                        c.update(cx, |state, cx| {
                            state.set_feedback(true, m);
                            cx.notify();
                        });
                    }
                    self.push_toast("contacts-imported", ToastKind::Success, msg, None, cx);
                    cx.notify();
                }
                WorkerEvent::RemoteContactSaved {
                    source_id: _,
                    email,
                    display_name,
                } => {
                    let who = if display_name.trim().is_empty() {
                        email
                    } else {
                        format!("{display_name} ({email})")
                    };
                    let msg = format!("已同步保存联系人至服务器：{who}");
                    if let Some(ref c) = self.contacts {
                        let m = msg.clone();
                        c.update(cx, |state, cx| {
                            state.set_feedback(true, m);
                            cx.notify();
                        });
                    }
                    self.push_toast("remote-contact-saved", ToastKind::Success, msg, None, cx);
                    cx.notify();
                }
                WorkerEvent::RemoteContactDeleted { .. } => {
                    let msg = "已从服务器删除联系人".to_string();
                    if let Some(ref c) = self.contacts {
                        let m = msg.clone();
                        c.update(cx, |state, cx| {
                            state.set_feedback(true, m);
                            cx.notify();
                        });
                    }
                    self.push_toast("remote-contact-deleted", ToastKind::Success, msg, None, cx);
                    cx.notify();
                }
                WorkerEvent::RemoteContactWriteFailed {
                    source_id: _,
                    message,
                } => {
                    let kind = if message.contains("412") {
                        ToastKind::Warning
                    } else {
                        ToastKind::Error
                    };
                    if let Some(ref c) = self.contacts {
                        let m = message.clone();
                        c.update(cx, |state, cx| {
                            state.set_feedback(false, m);
                            cx.notify();
                        });
                    }
                    self.push_toast("remote-contact-failed", kind, message, None, cx);
                    cx.notify();
                }
                WorkerEvent::ThreadChildrenLoaded {
                    head_message_id,
                    children,
                    ..
                } => {
                    self.thread_children_cache.insert(head_message_id, children);
                    self.list_view_cache.invalidate();
                    cx.notify();
                }
                WorkerEvent::MessageTagsUpdated {
                    message_id, tags, ..
                } => {
                    self.apply_message_tags_locally(message_id, &tags);
                    self.push_toast("msg-tags", ToastKind::Success, "已更新邮件标签", None, cx);
                    cx.notify();
                }
                WorkerEvent::MessageSnoozed {
                    message_id,
                    until_ts,
                    ..
                } => {
                    for m in &mut self.current_page.items {
                        if m.id == message_id {
                            m.snoozed_until_ts = until_ts;
                        }
                    }
                    self.push_toast(
                        "msg-snooze",
                        ToastKind::Success,
                        if until_ts > 0 {
                            "已设置稍后提醒"
                        } else {
                            "已取消稍后提醒"
                        },
                        None,
                        cx,
                    );
                    cx.notify();
                }
                WorkerEvent::MessageCopied {
                    target_folder_path, ..
                } => {
                    self.push_toast(
                        "msg-copied",
                        ToastKind::Success,
                        format!("已复制邮件到 {target_folder_path}"),
                        None,
                        cx,
                    );
                    cx.notify();
                }
                // F-6：附件总览图片预览字节到达（同时回填 WP-09 底部附件抽屉缩略图与大图预览）。
                WorkerEvent::AttachmentBytesFetched {
                    attachment_id,
                    filename,
                    mime_type,
                    bytes,
                } => {
                    self.reader_session
                        .attachment_thumb_requested
                        .remove(&attachment_id);
                    let mut drawer_loaded: Option<Arc<Image>> = None;
                    let mut drawer_unsupported = false;
                    let mut drawer_failed: Option<SharedString> = None;
                    match attachment_drawer::image_format_for_mime(&mime_type) {
                        None => drawer_unsupported = true,
                        Some(_) if bytes.is_empty() => {
                            drawer_failed = Some(SharedString::from("图片数据为空"));
                        }
                        Some(fmt) => {
                            let image = Arc::new(Image::from_bytes(fmt, bytes.clone()));
                            self.cache_attachment_thumb(attachment_id, image.clone());
                            drawer_loaded = Some(image);
                        }
                    }
                    if let Some(preview) = self.reader_session.drawer_image_preview.as_mut() {
                        if preview.attachment_id == attachment_id {
                            preview.filename = filename.clone();
                            preview.mime_type = mime_type.clone();
                            preview.status = if drawer_unsupported {
                                DrawerImagePreviewStatus::Unsupported
                            } else if let Some(err) = drawer_failed {
                                DrawerImagePreviewStatus::Failed(err)
                            } else if let Some(image) = drawer_loaded {
                                DrawerImagePreviewStatus::Loaded(image)
                            } else {
                                preview.status.clone()
                            };
                        }
                    }
                    if let Some(ref g) = self.gallery {
                        let mime_c = mime_type.clone();
                        let bytes_c = bytes.clone();
                        g.update(cx, |state, cx| {
                            state.set_thumbnail(attachment_id, &mime_c, bytes_c);
                            state.clear_item_error(attachment_id);
                            cx.notify();
                        });
                    }
                    if self.gallery_preview_pending == Some(attachment_id) {
                        self.gallery_preview_pending = None;
                        if let Some(ref g) = self.gallery {
                            g.update(cx, |state, cx| {
                                state.set_preview_image(&filename, &mime_type, bytes);
                                cx.notify();
                            });
                        }
                    }
                }
                WorkerEvent::AttachmentDownloaded {
                    message_id,
                    attachment_id,
                    size_bytes,
                } => {
                    self.reader_session
                        .downloading_attachment_ids
                        .remove(&attachment_id);
                    self.reader_session
                        .attachment_item_errors
                        .remove(&attachment_id);
                    let mut rev_dirty = false;
                    if let Some(ref mut detail_arc) = self.selected_message {
                        let needs_mut = detail_arc.id == message_id
                            || detail_arc
                                .thread_messages
                                .iter()
                                .any(|tm| tm.id == message_id);
                        if needs_mut {
                            let detail = Arc::make_mut(detail_arc);
                            if detail.id == message_id {
                                for att in &mut detail.attachments {
                                    if att.id == attachment_id {
                                        att.downloaded = true;
                                        att.size_bytes = size_bytes;
                                        rev_dirty = true;
                                    }
                                }
                            }
                            for tm in &mut detail.thread_messages {
                                if tm.id == message_id {
                                    for att in &mut tm.attachments {
                                        if att.id == attachment_id {
                                            att.downloaded = true;
                                            att.size_bytes = size_bytes;
                                            rev_dirty = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if rev_dirty {
                        self.bump_selected_detail_rev();
                    }
                    for item in &mut self.gallery_items {
                        if item.id == attachment_id {
                            item.downloaded = true;
                            item.size_bytes = size_bytes;
                        }
                    }
                    if let Some(ref g) = self.gallery {
                        g.update(cx, |state, cx| {
                            state.mark_downloaded(attachment_id, size_bytes);
                            state.clear_item_error(attachment_id);
                            cx.notify();
                        });
                    }
                    cx.notify();
                }
                WorkerEvent::AttachmentStripped {
                    account_id: _,
                    message_id,
                    attachment_id,
                    attachments,
                } => {
                    self.reader_session
                        .stripping_attachment_ids
                        .remove(&attachment_id);
                    if self.reader_session.pending_strip_attachment_id == Some(attachment_id) {
                        self.reader_session.pending_strip_attachment_id = None;
                    }
                    let mut rev_dirty = false;
                    if let Some(ref mut sel_arc) = self.selected_message {
                        let needs_mut = sel_arc.id == message_id
                            || sel_arc.thread_messages.iter().any(|tm| tm.id == message_id);
                        if needs_mut {
                            let sel = Arc::make_mut(sel_arc);
                            if sel.id == message_id {
                                sel.attachments = attachments.clone();
                                rev_dirty = true;
                            }
                            for tm in &mut sel.thread_messages {
                                if tm.id == message_id {
                                    tm.attachments = attachments.clone();
                                    rev_dirty = true;
                                }
                            }
                        }
                    }
                    if rev_dirty {
                        self.bump_selected_detail_rev();
                    }
                    self.reader_session
                        .attachment_thumb_cache
                        .remove(&attachment_id);
                    self.reader_session
                        .attachment_thumb_order
                        .retain(|id| *id != attachment_id);
                    self.reader_session
                        .attachment_thumb_requested
                        .remove(&attachment_id);
                    if self
                        .reader_session
                        .drawer_image_preview
                        .as_ref()
                        .is_some_and(|p| p.attachment_id == attachment_id)
                    {
                        self.reader_session.drawer_image_preview = None;
                    }
                    self.gallery_items.retain(|item| item.id != attachment_id);
                    if let Some(ref g) = self.gallery {
                        g.update(cx, |state, cx| {
                            state.remove_item(attachment_id);
                            cx.notify();
                        });
                    }
                    cx.notify();
                }
                WorkerEvent::AttachmentStripFailed {
                    account_id: _,
                    message_id: _,
                    attachment_id,
                    message,
                } => {
                    self.reader_session
                        .stripping_attachment_ids
                        .remove(&attachment_id);
                    let err_text = format!("剥离附件失败：{message}");
                    self.reader_session
                        .attachment_item_errors
                        .insert(attachment_id, SharedString::from(err_text.clone()));
                    if let Some(ref g) = self.gallery {
                        let msg = err_text.clone();
                        g.update(cx, |state, cx| {
                            state.set_item_error(attachment_id, msg);
                            cx.notify();
                        });
                    }
                    self.push_toast(
                        format!("att-strip-fail-{attachment_id}"),
                        ToastKind::Error,
                        err_text,
                        None,
                        cx,
                    );
                }
                WorkerEvent::MailDataDirChanged {
                    ok,
                    mail_data_dir,
                    message,
                } => {
                    self.mail_dir_switching = false;
                    if let Some(ref w) = self.worker {
                        w.reset_read_cache();
                    }
                    if ok {
                        self.folders_by_account.clear();
                        self.outbox_by_account.clear();
                        self.list_session.last_unread_by_account.clear();
                        self.clear_selected_message();
                        self.reader_session.selected_message_is_placeholder = false;
                        self.selected_message_ids.clear();
                        self.selection_anchor_id = None;
                        self.list_session.pending_removal_ids.clear();
                        self.list_session.pending_undos.clear();
                        self.reader_session.pending_body_message_id = None;
                        self.reader_session.pending_mark_thread_seen = None;
                        self.reader_session.pending_popout_message_ids.clear();
                        self.list_session.pending_row_action = None;
                        self.reader_session.attachment_thumb_cache.clear();
                        self.reader_session.attachment_thumb_order.clear();
                        self.reader_session.attachment_thumb_requested.clear();
                        self.expanded_threads.clear();
                        self.thread_children_cache.clear();
                        self.collapsed_day_groups.clear();
                        self.gallery_items.clear();
                        self.reader_session.receipt_inflight.clear();
                        self.reader_session.receipt_auto_attempted.clear();
                        self.list_session.backfill.on_scope_refresh();
                        self.list_session.unread_session_retained_ids.clear();
                        #[cfg(windows)]
                        {
                            self.webview.reader_webview_key = None;
                            self.webview.reader_webview_is_thread = false;
                            self.webview.reader_thread_synced_folds = None;
                            self.webview.reader_thread_synced_meta = None;
                            self.webview.reader_thread_scroll_anchor = None;
                        }
                        self.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
                        self.current_view = CurrentView::UnifiedInbox;
                        self.reset_list_pagination();
                        self.current_page = MailPage {
                            folder_id: UNIFIED_INBOX_FOLDER_ID,
                            offset: 0,
                            total: 0,
                            items: Vec::new(),
                        };
                        folders_updated = true;
                        match self.main_view {
                            MainContentView::Gallery => {
                                self.request_gallery_items(cx);
                            }
                            MainContentView::Contacts => {
                                self.request_known_contacts(cx);
                            }
                            MainContentView::Mail => {}
                        }
                        if !self.effective_list_query().trim().is_empty()
                            || self.quick_filters != QuickFilterSet::default()
                            || self.list_sort != MessageSort::DateNewest
                        {
                            self.reload_current_page(cx);
                        }
                    }
                    self.clear_transient_status_line();
                    self.push_settings_or_main_toast(
                        "mail-dir-changed",
                        if ok {
                            ToastKind::Success
                        } else {
                            ToastKind::Error
                        },
                        message.clone(),
                        None,
                        cx,
                    );
                    let msg_for_win = message;
                    let dir_for_win = mail_data_dir;
                    self.with_settings_window(cx, move |win, _, cx| {
                        win.on_mail_data_dir_changed(ok, &dir_for_win, &msg_for_win, cx);
                    });
                }
                WorkerEvent::LocalArchiveFoldersLoaded { folders } => {
                    self.with_settings_window(cx, move |win, _, cx| {
                        win.on_local_archive_folders_loaded(folders, cx);
                    });
                }
                WorkerEvent::LocalArchiveMessagesLoaded { .. }
                | WorkerEvent::LocalArchiveMessageLoaded { .. } => {}
                WorkerEvent::LocalArchiveMessageDeleted { .. } => {
                    self.push_toast(
                        "local-archive-deleted",
                        ToastKind::Success,
                        "已从本机归档移除邮件",
                        None,
                        cx,
                    );
                }
                WorkerEvent::LocalArchiveMessageMoved { dest_folder, .. } => {
                    self.push_toast(
                        "local-archive-moved",
                        ToastKind::Success,
                        format!("已将本机归档邮件移至「{dest_folder}」"),
                        None,
                        cx,
                    );
                }
                WorkerEvent::MboxImported {
                    target_folder,
                    imported,
                    skipped,
                } => {
                    self.clear_transient_status_line();
                    let msg = if skipped > 0 {
                        format!(
                            "已导入 {imported} 封邮件至本机归档「{target_folder}」（跳过 {skipped} 封空条目）"
                        )
                    } else {
                        format!("已导入 {imported} 封邮件至本机归档「{target_folder}」")
                    };
                    self.push_settings_or_main_toast(
                        "pref-backup-archive",
                        ToastKind::Success,
                        msg.clone(),
                        None,
                        cx,
                    );
                    let folder_for_win = target_folder;
                    let msg_for_win = msg;
                    self.with_settings_window(cx, move |win, _, cx| {
                        win.on_mbox_imported(&folder_for_win, &msg_for_win, cx);
                    });
                }
                WorkerEvent::ArchiveExported {
                    format,
                    dest_path,
                    exported,
                    failed,
                    errors,
                } => {
                    self.clear_transient_status_line();
                    let format_label = match format {
                        kitemail_mail_core::ArchiveExportFormat::Mbox => "Mbox",
                        kitemail_mail_core::ArchiveExportFormat::Maildir => "Maildir",
                    };
                    let ok = failed == 0;
                    let msg = if ok {
                        format!(
                            "已导出 {exported} 封邮件（{format_label}）：{}",
                            dest_path.display()
                        )
                    } else {
                        format!(
                            "导出完成（{format_label}）：成功 {exported} 封，失败 {failed} 封：{}",
                            dest_path.display()
                        )
                    };
                    let action = ToastAction {
                        label: "打开文件夹".into(),
                        primary: false,
                        kind: ToastActionKind::OpenFolder {
                            path: dest_path.clone(),
                        },
                    };
                    if ok {
                        self.push_settings_toast_detailed(
                            "pref-backup-archive",
                            ToastKind::Success,
                            format!("已导出 {exported} 封邮件（{format_label}）"),
                            Some(SharedString::from(dest_path.display().to_string())),
                            Some(action),
                            cx,
                        );
                    } else {
                        let detail = errors.first().cloned().map(SharedString::from);
                        self.push_settings_toast_detailed(
                            "pref-backup-archive",
                            ToastKind::Warning,
                            format!(
                                "导出完成（{format_label}）：成功 {exported} 封，失败 {failed} 封"
                            ),
                            detail,
                            Some(action),
                            cx,
                        );
                    }
                    let dest_for_win = dest_path;
                    let msg_for_win = msg;
                    let first_err = errors.into_iter().next();
                    self.with_settings_window(cx, move |win, _, cx| {
                        win.on_archive_exported(
                            ok,
                            &dest_for_win,
                            &msg_for_win,
                            first_err.as_deref(),
                            cx,
                        );
                    });
                }
            }
        }
        if folders_updated {
            if let Some(ref tray) = self.tray {
                tray.set_tooltip(tray::format_tray_tooltip(self.unified_unread_count()));
                if total_new_unread > 0 && self.prefs.desktop_notifications && !self.demo_mode {
                    let account_label = notify_account_id
                        .map(|id| self.account_email_for(id))
                        .filter(|s| !s.is_empty());
                    let (sender, subject) = match latest_unread_preview.as_ref() {
                        Some(preview) => (
                            Some(preview.sender.as_str()),
                            Some(preview.subject.as_str()),
                        ),
                        None => (None, None),
                    };
                    let (title, body) = tray::format_new_mail_notification(
                        total_new_unread,
                        sender,
                        subject,
                        account_label,
                        self.prefs.notification_show_content && !self.app_locked,
                    );
                    // 提示音按通知批次播放一次：`total_new_unread` 已把本批多封
                    // 新信合并成一条气泡，这里不再逐封触发。气泡恒要求系统静音，
                    // 声音只由应用按随包音源播放（开关关闭时完全不出声）。
                    let sound_plan = sound::new_mail_plan(self.prefs.notification_sound_enabled);
                    // 审计第 16 项：单封新邮件且引用与通知账号一致时走 WinRT toast；
                    // 与动作按钮解耦（无按钮 / 锁定时仍走 Toast，点击主体可直达或
                    // 唤起锁屏密码框）。动作按钮按偏好、单封与未锁定独立裁剪
                    // （最多 3 个）；多封合并通知只显示摘要、不带动作。
                    let actions = sysnotify::select_notification_actions(
                        &NotificationButtons::from_list(&self.prefs.notification_buttons),
                    );
                    let reference = latest_unread_preview.as_ref().and_then(|preview| {
                        if notify_account_id == Some(preview.reference.account_id) {
                            Some(preview.reference.clone())
                        } else {
                            None
                        }
                    });
                    let use_toast = reference
                        .as_ref()
                        .is_some_and(|r| sysnotify::should_use_toast(total_new_unread, Some(r)));
                    let toast_actions: Vec<NotificationButton> =
                        if reference.as_ref().is_some_and(|r| {
                            sysnotify::should_render_action_buttons(
                                total_new_unread,
                                Some(r),
                                self.app_locked,
                                &actions,
                            )
                        }) {
                            actions
                        } else {
                            Vec::new()
                        };
                    if let (true, Some(reference)) = (use_toast, reference.as_ref()) {
                        tray.show_notification_with_actions(
                            &title,
                            &body,
                            sound_plan.balloon_silent,
                            &toast_actions,
                            reference,
                        );
                    } else {
                        tray.show_notification(&title, &body, sound_plan.balloon_silent);
                    }
                    if sound_plan.play {
                        sound::play_new_mail(&self.prefs.notification_sound);
                    }
                }
            }
        }
        if reload_view_after_folder_sync {
            self.reload_current_page(cx);
        }
        if !refresh_thread_accounts.is_empty()
            && !self.reader_session.selected_message_is_placeholder
            && self.reader_session.pending_body_message_id.is_none()
        {
            if let Some(selected_id) = self
                .selected_message
                .as_ref()
                .filter(|m| refresh_thread_accounts.contains(&m.account_id))
                .map(|m| m.id)
            {
                self.spawn_cached_detail_lookup(selected_id, cx, move |app, result, cx| {
                    let Some((fresh_detail, _)) = result else {
                        return;
                    };
                    if app.reader_session.selected_message_is_placeholder
                        || app.reader_session.pending_body_message_id.is_some()
                    {
                        return;
                    }
                    let changed = app.selected_message.as_ref().is_some_and(|prev| {
                        prev.id == selected_id
                            && (prev.thread_messages.len() != fresh_detail.thread_messages.len()
                                || prev
                                    .thread_messages
                                    .iter()
                                    .map(|m| m.id)
                                    .ne(fresh_detail.thread_messages.iter().map(|m| m.id)))
                    });
                    if changed {
                        app.set_selected_message(fresh_detail);
                        cx.notify();
                    }
                });
            }
        }
        cx.notify();
    }

    pub(crate) fn network_metered(&self) -> bool {
        self.list_session.network_cost.is_metered()
    }

    /// 审计第 8 项：刷新系统网络计费状态（应用启动、`auto_sync_tick` 周期与
    /// 省流开关变更时调用）。状态变化时同步 worker 内存标志；从计费恢复为
    /// 非计费时复用现有后台调度唤醒，续排被暂停的历史索引批次。
    pub(super) fn refresh_metered_state(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode || self.list_session.metered_query_inflight {
            return;
        }
        self.list_session.metered_query_inflight = true;
        cx.spawn(async move |this, cx| {
            let next = cx
                .background_executor()
                .spawn(async move { network_cost::query_network_cost_class() })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.list_session.metered_query_inflight = false;
                if app.demo_mode || next == app.list_session.network_cost {
                    return;
                }
                let was_metered = app.list_session.network_cost.is_metered();
                app.list_session.network_cost = next;
                if let Some(ref w) = app.worker {
                    w.send(MailRequest::SetMeteredNetwork {
                        pref_enabled: app.prefs.metered_save_data,
                        metered: next.is_metered(),
                    });
                }
                if was_metered {
                    app.maybe_drive_backfill(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn maybe_refresh_inbox_quota(&self, account_id: u32, cx: &mut Context<Self>) {
        use std::sync::{Mutex, OnceLock};
        use std::time::{Duration, Instant};

        static QUOTA_COOLDOWN: OnceLock<Mutex<HashMap<u32, Instant>>> = OnceLock::new();
        const COOLDOWN: Duration = Duration::from_secs(300);

        let Some(account) = self.accounts.iter().find(|a| a.id == account_id).cloned() else {
            return;
        };
        if !account.enabled
            || account.auth_backend != kitemail_mail_core::config::AuthBackend::Password
        {
            return;
        }
        {
            let map = QUOTA_COOLDOWN.get_or_init(|| Mutex::new(HashMap::new()));
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if guard
                .get(&account_id)
                .is_some_and(|prev| now.saturating_duration_since(*prev) < COOLDOWN)
            {
                return;
            }
            guard.insert(account_id, now);
        }
        let data_dir = kitemail_mail_core::config::data_dir();
        cx.spawn(async move |this, cx| {
            let quota = cx
                .background_executor()
                .spawn(async move {
                    kitemail_mail_core::imap_client::fetch_inbox_quota_for_account_blocking(
                        &data_dir, &account,
                    )
                })
                .await;
            let Some((used, total)) = quota else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                let Some(acc) = app.accounts.iter_mut().find(|a| a.id == account_id) else {
                    return;
                };
                if acc.quota_used_bytes == Some(used) && acc.quota_total_bytes == Some(total) {
                    return;
                }
                acc.quota_used_bytes = Some(used);
                acc.quota_total_bytes = Some(total);
                let snapshot = app.accounts.clone();
                let save_dir = kitemail_mail_core::config::data_dir();
                cx.background_executor()
                    .spawn(async move {
                        let _ = kitemail_mail_core::config::save_accounts_in(&save_dir, &snapshot);
                    })
                    .detach();
                app.with_settings_window(cx, |_, _, cx| cx.notify());
                cx.notify();
            });
        })
        .detach();
    }

    /// 任务四：后台历史索引驱动。仅在无在途批次且本轮未结束时向单队列排下一个
    /// 批次——已入队的读信、搜索和发信请求会先于下一批执行，当前批次跑完后
    /// 下一批才排到队尾（事件驱动，无需定时器）。
    pub(super) fn maybe_drive_backfill(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode || self.quitting || !self.list_session.backfill.should_queue() {
            return;
        }
        // 审计第 8 项：计费省流生效时不向 worker 排后台历史索引批次
        // （总开关关闭或状态未知时不改变现有行为）。
        if !background_task_allowed(
            self.prefs.metered_save_data,
            self.network_metered(),
            TaskSource::Background,
        ) {
            return;
        }
        let Some(ref w) = self.worker else {
            return;
        };
        self.list_session.backfill.on_batch_queued();
        w.send(MailRequest::BackfillHistoryBatch);
        cx.notify();
    }

    pub(crate) fn sync_account(&mut self, account_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        let label = self
            .accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(|a| a.display_label())
            .unwrap_or_else(|| format!("账号 #{account_id}"));
        if let Some(ref w) = self.worker {
            self.syncing_accounts.insert(account_id);
            self.account_sync_errors.remove(&account_id);
            self.toast_hub.status_line = SharedString::from(format!("正在同步 {label}..."));
            w.send(MailRequest::SyncAccount {
                account_id,
                user_initiated: true,
            });
        }
        cx.notify();
    }

    /// 右键「刷新此文件夹」：复用现有 `MailRequest::SyncFolder`（demo 模式禁用）。
    pub(crate) fn refresh_folder(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        if let Some(ref w) = self.worker {
            self.toast_hub.status_line = SharedString::from("正在同步文件夹...");
            w.send(MailRequest::SyncFolder {
                account_id,
                folder_id,
                folder_path,
                user_initiated: true,
            });
        }
        cx.notify();
    }

    /// 刷新全部（侧栏刷新按钮 / 命令面板 / F5 共用；阶段三起 Ctrl+R 改为回复）。
    pub(crate) fn refresh_all(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.reload_current_page(cx);
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            for acc in self.accounts.iter().filter(|a| a.enabled) {
                self.syncing_accounts.insert(acc.id);
                self.account_sync_errors.remove(&acc.id);
            }
            self.toast_hub.status_line = SharedString::from("正在独立刷新所有账号...");
            w.send(MailRequest::SyncAllAccounts {
                user_initiated: true,
            });
        }
        cx.notify();
    }
    pub(super) fn auto_sync_tick(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        // 审计第 8 项：借用现成定时器周期探测网络计费状态（状态变化时同步
        // worker 并在恢复非计费时唤醒后台索引调度）。
        self.refresh_metered_state(cx);
        let now = Instant::now();
        // 停用 / 删除的账号不再保留同步时刻（避免重新启用时沿用旧的到期判断）。
        let live: HashSet<u32> = self
            .accounts
            .iter()
            .filter(|acc| acc.enabled)
            .map(|acc| acc.id)
            .collect();
        self.list_session
            .poll_last_sync
            .retain(|id, _| live.contains(id));
        let due = poll_due_accounts(
            &self.accounts,
            self.prefs.auto_sync_minutes,
            &self.list_session.poll_last_sync,
            now,
        );
        if due.is_empty() {
            return;
        }
        let Some(ref w) = self.worker else {
            return;
        };
        for account_id in due {
            // 先记时刻再发请求：即使同步失败或排队中被合并，也要等满一个周期再试。
            self.list_session.poll_last_sync.insert(account_id, now);
            self.syncing_accounts.insert(account_id);
            self.account_sync_errors.remove(&account_id);
            w.send(MailRequest::SyncAccount {
                account_id,
                user_initiated: false,
            });
        }
    }

    /// 同步最新标签列表并在重命名/删除当前筛选标签时联动更新 `active_tag_filter`。
    pub(crate) fn apply_tags_list(
        &mut self,
        tags: Vec<kitemail_mail_core::cache::TagItem>,
        reload_when_visual_changed: bool,
        cx: &mut Context<Self>,
    ) {
        let changed =
            crate::ui::preferences::tabs::tags::tags_visual_changed(&self.available_tags, &tags);
        let prev_active_id = self.active_tag_filter.as_deref().and_then(|active| {
            self.available_tags
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(active))
                .map(|t| t.id)
        });
        self.available_tags = tags;
        let mut reloaded = false;
        if let Some(active) = self.active_tag_filter.clone() {
            if let Some(renamed_to) = prev_active_id.and_then(|id| {
                self.available_tags
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| t.name.clone())
            }) {
                if renamed_to != active {
                    self.active_tag_filter = Some(renamed_to);
                    self.reset_list_pagination();
                    self.reload_current_page(cx);
                    reloaded = true;
                }
            } else if !self
                .available_tags
                .iter()
                .any(|t| t.name.eq_ignore_ascii_case(&active))
            {
                self.active_tag_filter = None;
                if self.search_query.trim().is_empty() {
                    self.search_scope = SearchScope::ThisFolder;
                }
                self.reset_list_pagination();
                self.reload_current_page(cx);
                reloaded = true;
            }
        }
        if reload_when_visual_changed && changed {
            if !reloaded {
                self.reload_current_page(cx);
            }
            if let (Some(detail), Some(w)) = (self.selected_message.as_ref(), self.worker.as_ref())
            {
                w.send(MailRequest::LoadMessageBody {
                    account_id: detail.account_id,
                    message_id: detail.id,
                });
            }
        }
    }
}

/// 单个账号的定时轮询参数：已把账号覆盖与全局间隔折算成「有效间隔分钟」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PollAccount {
    pub(crate) id: u32,
    /// 有效间隔分钟；`None` = 该账号不做定时轮询（`Some(0)` 覆盖或全局手动）。
    pub(crate) interval_minutes: Option<u32>,
}

/// 账号的有效轮询间隔（审计第 6 项）。
///
/// `Some(正数)` 覆盖全局，`None` 继承全局，`Some(0)` 停止该账号的定时轮询
/// （实时推送仍按推送开关独立生效）。全局为 0（仅手动）时继承者也不轮询。
pub(crate) fn effective_poll_minutes(account: &AccountConfig, global_minutes: u32) -> Option<u32> {
    match account.sync_interval_minutes {
        Some(0) => None,
        Some(minutes) => Some(minutes),
        None if global_minutes == 0 => None,
        None => Some(global_minutes),
    }
}

/// 本轮到期、需要发单账号同步的账号 ID（审计第 6 项）。
///
/// 纯函数：给定账号列表、全局间隔（含各账号的 `sync_interval_minutes` 覆盖）、
/// 上一轮同步时刻与当前时间，返回本轮要同步的账号 ID。停用账号永不入列；
/// 没有同步记录（新账号 / 刚清理过）视为到期。
pub(crate) fn poll_due_accounts(
    accounts: &[AccountConfig],
    global_minutes: u32,
    last_sync: &HashMap<u32, Instant>,
    now: Instant,
) -> Vec<u32> {
    let polls: Vec<PollAccount> = accounts
        .iter()
        .filter(|acc| acc.enabled)
        .map(|acc| PollAccount {
            id: acc.id,
            interval_minutes: effective_poll_minutes(acc, global_minutes),
        })
        .collect();
    due_poll_accounts(&polls, last_sync, now)
}

/// 本轮到期、需要发单账号同步的账号 ID（审计第 6 项）。
///
/// 纯函数：给定各账号的有效间隔、上一轮同步时刻与当前时间，返回到期账号。
/// 没有同步记录（新账号 / 刚清理过）视为到期；`interval_minutes` 为 `None`
/// 的账号永不入列。
pub(crate) fn due_poll_accounts(
    accounts: &[PollAccount],
    last_sync: &HashMap<u32, Instant>,
    now: Instant,
) -> Vec<u32> {
    accounts
        .iter()
        .filter_map(|acc| {
            let interval = Duration::from_secs(u64::from(acc.interval_minutes?) * 60);
            match last_sync.get(&acc.id) {
                Some(last) => (now >= *last + interval).then_some(acc.id),
                None => Some(acc.id),
            }
        })
        .collect()
}

/// 账号列表变化后维护轮询时刻表（审计第 6 项）：停用或删除的账号清理记录；
/// 新账号、以及轮询周期改过的账号从 `now` 重新起算一个周期。
pub(crate) fn refresh_poll_schedule(
    accounts: &[AccountConfig],
    prev_accounts: &[AccountConfig],
    prev_last_sync: &HashMap<u32, Instant>,
    now: Instant,
) -> HashMap<u32, Instant> {
    let mut next = HashMap::new();
    for acc in accounts.iter().filter(|a| a.enabled) {
        let unchanged = prev_accounts
            .iter()
            .find(|old| old.id == acc.id)
            .is_some_and(|old| old.sync_interval_minutes == acc.sync_interval_minutes);
        match prev_last_sync.get(&acc.id) {
            Some(last) if unchanged => {
                next.insert(acc.id, *last);
            }
            // 新账号 / 周期改过 / 刚重新启用：从现在重新起算。
            _ => {
                next.insert(acc.id, now);
            }
        }
    }
    next
}

pub(crate) fn detect_new_unread(
    prev_by_account: &mut BTreeMap<u32, u32>,
    account_id: u32,
    current_inbox_unread: u32,
) -> u32 {
    let delta = match prev_by_account.get(&account_id).copied() {
        Some(prev) if current_inbox_unread > prev => current_inbox_unread - prev,
        _ => 0,
    };
    prev_by_account.insert(account_id, current_inbox_unread);
    delta
}

/// 该事件是否为「worker 已确认服务端接收」的发信终态。
///
/// 只有 `DraftSent` 在服务端受理（`SendOutcome::Accepted`）后发出；撤销
/// （`OutboxUndoResult`）、仅落盘排队（`OutboxEnqueued`）与投递失败
/// （`OutboxDeliveryFailed` / `OutboxEnqueueFailed`）都不算。
/// 已发副本保存失败（`SentCopySaveFailed`）虽同属一次成功投递，但它与
/// `DraftSent` 前后紧邻，据此判定会重复播放，故不触发。
pub(super) fn is_delivery_confirmed(evt: &WorkerEvent) -> bool {
    matches!(evt, WorkerEvent::DraftSent { .. })
}

/// 当当前浏览的具体文件夹原属于该账号、但新的远端文件夹列表不再包含它时返回 `true`。
/// 通过校验旧列表归属，避免多账号场景下其他账号的 `FoldersLoaded` 误切当前视图。
pub(super) fn folder_selection_removed(
    current_view: CurrentView,
    selected_folder_id: u32,
    old_folders: Option<&[FolderSummary]>,
    new_folders: &[FolderSummary],
) -> bool {
    current_view == CurrentView::AccountFolder
        && old_folders.is_some_and(|old| old.iter().any(|f| f.id == selected_folder_id))
        && !new_folders.iter().any(|f| f.id == selected_folder_id)
}

/// 账号是否在统一视图范围内：已启用且加入统一收件箱（任务四）。
/// 与 worker 端 `unified_account_ids` 语义一致；本地未知的账号按范围外处理。
pub(crate) fn account_in_unified_scope(accounts: &[AccountConfig], account_id: u32) -> bool {
    accounts
        .iter()
        .find(|a| a.id == account_id)
        .is_some_and(|a| a.enabled && a.in_unified)
}

/// 统一收件箱视图是否仍有更早的远端历史邮件（任务四纯逻辑抽出便于单测）。
/// 只统计 `enabled && in_unified` 账号的 INBOX，与列表、未读数、分页拉取同范围。
pub(crate) fn unified_view_has_more_remote(
    accounts: &[AccountConfig],
    folders_by_account: &BTreeMap<u32, Vec<FolderSummary>>,
) -> bool {
    folders_by_account
        .iter()
        .filter(|(&account_id, _)| account_in_unified_scope(accounts, account_id))
        .flat_map(|(_, folders)| folders.iter())
        .any(|f| {
            (f.path.eq_ignore_ascii_case("INBOX")
                || f.name.eq_ignore_ascii_case("INBOX")
                || f.name == "收件箱")
                && f.has_more_remote
        })
}

/// 任务四：后台历史索引驱动状态（纯逻辑抽出便于单测）。
/// 事件驱动排队——最多保留一个待处理批次，防止批次在队列里堆积；
/// worker 回「无待索引目标」后本轮停止，账号范围变化后重新允许探测。
impl BackfillDriveState {
    /// 当前是否应向队列排下一个后台索引批次。
    pub(crate) fn should_queue(&self) -> bool {
        !self.in_flight && !self.exhausted
    }

    pub(super) fn on_batch_queued(&mut self) {
        self.in_flight = true;
    }

    /// 批次完成事件到达：清除在途标志；无剩余候选时结束本轮。
    pub(super) fn on_batch_done(&mut self, has_more_remote: bool) {
        self.in_flight = false;
        if !has_more_remote {
            self.exhausted = true;
        }
    }

    /// 账号范围可能变化（账号保存 / 启停 / 新文件夹出现）：重新允许探测。
    pub(super) fn on_scope_refresh(&mut self) {
        self.exhausted = false;
    }
}

/// D-04：判定当前选中邮件正文加载后是否自动弹出 OpenPGP 私钥口令解锁弹窗（纯函数）。
pub(crate) fn should_auto_prompt_decrypt_passphrase(
    status: Option<&kitemail_mail_core::pgp::PgpInboundStatus>,
    already_prompted: bool,
    prompt_currently_open: bool,
) -> Option<kitemail_mail_core::pgp::PgpErrorKind> {
    if already_prompted || prompt_currently_open {
        return None;
    }
    match status.and_then(|s| s.error_kind) {
        Some(
            kind @ (kitemail_mail_core::pgp::PgpErrorKind::PassphraseRequired
            | kitemail_mail_core::pgp::PgpErrorKind::BadPassphrase),
        ) => Some(kind),
        _ => None,
    }
}

/// D-04：从发件箱列表中筛选尚未弹窗提示过的口令错误失败项（纯函数）。
pub(crate) fn find_outbox_passphrase_prompt_target(
    account_id: u32,
    items: &[kitemail_mail_core::OutboxItem],
    already_prompted: &HashSet<PgpPassphrasePurpose>,
    prompt_currently_open: bool,
) -> Option<(u32, String, kitemail_mail_core::pgp::PgpErrorKind)> {
    if prompt_currently_open {
        return None;
    }
    for item in items {
        if item.status != kitemail_mail_core::OutboxStatus::Failed {
            continue;
        }
        if let Some(kind) = kitemail_mail_core::pgp::error_requires_passphrase(&item.last_error) {
            let purpose = PgpPassphrasePurpose::RetryOutbox {
                account_id,
                outbox_id: item.id,
            };
            if !already_prompted.contains(&purpose) {
                return Some((item.id, item.subject.clone(), kind));
            }
        }
    }
    None
}

/// 收到 `AccountSaved` 后的右栏模式：若当前处于首次欢迎向导（`RightPaneMode::Welcome`），
/// 保持留在欢迎向导（Step 2 显示成功提示并允许继续 Step 3/4），否则切到阅读器。
pub(crate) fn right_mode_after_account_saved(current: RightPaneMode) -> RightPaneMode {
    if current == RightPaneMode::Welcome {
        RightPaneMode::Welcome
    } else {
        RightPaneMode::Reader
    }
}

/// 仅当仍在欢迎向导且设置窗口是由欢迎向导临时弹出添加账号时，保存成功后自动关闭临时设置窗口。
pub(crate) fn should_close_welcome_settings_popup(
    right_mode: RightPaneMode,
    welcome_settings_popup: bool,
) -> bool {
    right_mode == RightPaneMode::Welcome && welcome_settings_popup
}

/// 按 `(account_id, message_id)` 精确匹配并消耗对应的撤销前半段记录；
/// 若回执缺少目标路径或 `rfc_message_id`，则仅移除无效槽位并返回 `None`。
pub(super) fn complete_pending_undo(
    pending_undos: &mut HashMap<(u32, u32), PendingUndo>,
    account_id: u32,
    message_id: u32,
    dest_folder_path: String,
    rfc_message_id: String,
    require_non_empty_dest: bool,
) -> Option<UndoRecord> {
    let pending = pending_undos.remove(&(account_id, message_id))?;
    if rfc_message_id.is_empty() || (require_non_empty_dest && dest_folder_path.is_empty()) {
        return None;
    }
    Some(pending.into_record(dest_folder_path, rfc_message_id))
}

/// 失败或账号清理时回滚正在移除中的乐观隐藏集合与无效撤销槽，返回是否有隐藏项被恢复。
pub(super) fn rollback_pending_removals(
    pending_removal_ids: &mut HashSet<(u32, u32)>,
    pending_undos: &mut HashMap<(u32, u32), PendingUndo>,
    account_id: Option<u32>,
) -> bool {
    let before = pending_removal_ids.len();
    match account_id {
        Some(aid) => {
            pending_removal_ids.retain(|&(a, _)| a != aid);
            pending_undos.retain(|&(a, _), _| a != aid);
        }
        None => {
            pending_removal_ids.clear();
            pending_undos.clear();
        }
    }
    pending_removal_ids.len() != before
}

/// 判断 `WorkerEvent::Error` 是否应结束当前进行中的 OAuth2 等待状态，
/// 避免其他账号的后台同步错误误清除 OAuth 等待提示。
pub(crate) fn should_clear_oauth_on_worker_error(
    oauth_in_progress: bool,
    account_id: Option<u32>,
    message: &str,
) -> bool {
    oauth_in_progress
        && (account_id.is_none()
            || message.contains("OAuth")
            || message.contains("授权")
            || message.contains("Outlook"))
}

#[cfg(test)]
mod onboarding_oauth_tests {
    use super::*;

    #[test]
    fn account_saved_preserves_welcome_mode_and_switches_other_modes_to_reader() {
        assert!(right_mode_after_account_saved(RightPaneMode::Welcome) == RightPaneMode::Welcome);
        assert!(right_mode_after_account_saved(RightPaneMode::Reader) == RightPaneMode::Reader);
        assert!(right_mode_after_account_saved(RightPaneMode::Compose) == RightPaneMode::Reader);
    }

    #[test]
    fn welcome_settings_popup_auto_close_only_when_welcome_and_flagged() {
        assert!(should_close_welcome_settings_popup(
            RightPaneMode::Welcome,
            true
        ));
        assert!(!should_close_welcome_settings_popup(
            RightPaneMode::Welcome,
            false
        ));
        assert!(!should_close_welcome_settings_popup(
            RightPaneMode::Reader,
            true
        ));
    }

    #[test]
    fn worker_error_clears_oauth_only_for_oauth_errors() {
        assert!(!should_clear_oauth_on_worker_error(false, None, "timeout"));
        assert!(should_clear_oauth_on_worker_error(
            true,
            None,
            "等待浏览器 OAuth2 授权超时"
        ));
        assert!(should_clear_oauth_on_worker_error(
            true,
            Some(2),
            "保存 OAuth 账号任务异常"
        ));
        assert!(!should_clear_oauth_on_worker_error(
            true,
            Some(1),
            "IMAP 连接超时"
        ));
    }
}
