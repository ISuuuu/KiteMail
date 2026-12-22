//! 阅读器正文加载、WebView 协调、页内查找、附件抽屉、仿冒/回执及独立读信窗口。

use super::*;

impl HylkiApp {
    pub(crate) fn set_popup_occlusion(&mut self, source: PopupOcclusionSource, open: bool) {
        if open {
            self.webview.popup_occlusion_sources.insert(source);
        } else {
            self.webview.popup_occlusion_sources.remove(&source);
        }
        self.sync_reader_popup_occlusion();
    }

    pub(super) fn sync_occlusion_flag(&mut self, source: PopupOcclusionSource, active: bool) {
        if active {
            self.webview.popup_occlusion_sources.insert(source);
        } else {
            self.webview.popup_occlusion_sources.remove(&source);
        }
    }

    /// 切换文件夹或主视图时收起已卸载面板持有的菜单 / 弹层并清理其遮挡源，防止 WebView2 持续卡死隐藏。
    pub(crate) fn clear_unmounted_panel_occlusion(&mut self) {
        self.main_menu_open = false;
        self.list_filter_open = false;
        self.webview.row_menu_entity_id = None;
        self.webview.row_menu_sub = None;
        clear_unmounted_mail_panel_occlusion_sources(&mut self.webview.popup_occlusion_sources);
        self.sync_reader_popup_occlusion();
    }

    /// 按当前主窗口可见面板与阅读器工具栏/卡片状态清理已卸载的遮挡来源。
    pub(crate) fn prune_unmounted_occlusion(
        &mut self,
        reader_folded: Option<bool>,
        active_native_card_ids: Option<&[u32]>,
    ) {
        let in_mail_view = self.main_view == MainContentView::Mail;
        let reader_visible = in_mail_view
            && self.right_mode == RightPaneMode::Reader
            && self.reader_position != ReaderPosition::Hidden
            && self.selected_message.is_some();
        let compose_visible = compose_session_active(self.right_mode, self.compose_detached)
            || self.compose_session.compose_split;
        let sidebar_eff = self.effective_state().sidebar;
        let sidebar_full_visible = sidebar_eff.visible && !sidebar_eff.rail;
        let pruned = prune_unmounted_occlusion_sources(
            &mut self.webview.popup_occlusion_sources,
            in_mail_view,
            reader_visible,
            compose_visible,
            sidebar_full_visible,
            reader_folded,
            active_native_card_ids,
        );
        let modal_dirty = self
            .webview
            .popup_occlusion_sources
            .contains(&PopupOcclusionSource::Modal)
            != self.reader_modal_occludes();
        if pruned || modal_dirty {
            self.sync_reader_popup_occlusion();
        }
    }

    /// 综合主菜单、筛选弹层、行右键菜单、各阅读器/写信下拉与居中确认弹窗，重算 WebView2 让位态。
    pub(crate) fn sync_reader_popup_occlusion(&mut self) {
        self.sync_occlusion_flag(PopupOcclusionSource::MainMenu, self.main_menu_open);
        self.sync_occlusion_flag(PopupOcclusionSource::ListFilter, self.list_filter_open);
        let modal_occludes = self.reader_modal_occludes();
        self.sync_occlusion_flag(PopupOcclusionSource::Modal, modal_occludes);
        let open = compute_reader_popup_occluded(&self.webview.popup_occlusion_sources);
        if open == self.reader_popup_open {
            return;
        }
        self.reader_popup_open = open;
        #[cfg(windows)]
        {
            let base_visible = !open && self.reader_webview_base_visible();
            if let Some(host) = self.webview.reader_webview.clone() {
                let restore_visible = base_visible
                    && self.webview.reader_webview_key.is_some()
                    && host.load_status().1 == crate::webview_host::BodyView::Html;
                host.set_popup_open(open, restore_visible);
            }
            if let Some((_, host)) = self.compose_preview_webview.clone() {
                let restore_visible = !open
                    && self.compose_preview_webview_base_visible()
                    && host.load_status().1 == crate::webview_host::BodyView::Html;
                if open {
                    host.set_visible(false);
                } else if restore_visible {
                    host.set_visible(true);
                }
            }
        }
    }

    /// 列表行右键菜单打开时让正文 WebView2 让位，并在菜单关闭或释放后恢复。
    ///
    /// 行菜单挂在中栏列表上，二级子菜单（移动 / 复制到文件夹、标签、稍后提醒）
    /// 会伸进右侧正文区；正文 HTML 由 WebView2 子窗口绘制，压在窗口绘制层
    /// 之上，浮层再高也盖不过它。这里沿用「排序与筛选」弹层同一套做法：
    /// 打开时走 `sync_reader_popup_occlusion` 给正文拍快照顶替、藏起子窗口，菜单
    /// 自己 dismiss 或释放后立刻放回。
    pub(crate) fn attach_row_menu_popup(
        &mut self,
        menu: Entity<PopupMenu>,
        cx: &mut Context<Self>,
    ) {
        let menu_id = menu.entity_id();
        self.webview.row_menu_entity_id = Some(menu_id);
        self.set_popup_occlusion(PopupOcclusionSource::RowMenu, true);
        let dismiss_sub =
            cx.subscribe(&menu, move |this, _menu, _: &gpui_kit::DismissEvent, cx| {
                if this.webview.row_menu_entity_id == Some(menu_id) {
                    this.webview.row_menu_entity_id = None;
                    this.set_popup_occlusion(PopupOcclusionSource::RowMenu, false);
                    cx.notify();
                }
            });
        let release_sub = cx.observe_release(&menu, move |this, _menu, cx| {
            if this.webview.row_menu_entity_id == Some(menu_id) {
                this.webview.row_menu_entity_id = None;
                this.set_popup_occlusion(PopupOcclusionSource::RowMenu, false);
                cx.notify();
            }
        });
        self.webview.row_menu_sub = Some((dismiss_sub, release_sub));
        cx.notify();
    }

    /// 浮层与确认弹窗是否占用正文（菜单类浮层另由 `set_popup_occlusion` 驱动）。
    ///
    /// 这类浮层同样得让 WebView2 让位，但直接把子窗口藏掉或降级会在遮罩下留出空白；
    /// 打开时统一走与菜单一致的快照顶替，正文看起来只是被压暗或被侧栏/预览覆盖。
    pub(crate) fn reader_modal_occludes(&self) -> bool {
        reader_modal_occludes_from(
            self.list_session.pending_remove_account.is_some(),
            self.list_session.pending_empty_folder.is_some(),
            self.active_modal != ActiveModal::None,
            self.sidebar_peek_open,
            self.print_preview.is_some(),
            self.reader_session.drawer_image_preview.is_some(),
            self.pgp_passphrase_prompt.is_some(),
        )
    }

    #[cfg(windows)]
    pub(crate) fn reader_webview_base_visible(&self) -> bool {
        reader_webview_base_visible_from(
            self.main_view == MainContentView::Mail,
            self.selected_message.is_some(),
            self.right_mode == RightPaneMode::Reader,
            self.reader_position != ReaderPosition::Hidden,
            self.list_session.pending_empty_folder.is_none(),
            self.list_session.pending_remove_account.is_none(),
            !self.app_locked,
            crate::ui::reader::reader_webview_unobscured(self.mail_dir_switching),
        )
    }

    #[cfg(windows)]
    pub(crate) fn reader_webview_yields_to_popup(&self) -> bool {
        self.webview
            .reader_webview
            .as_ref()
            .is_some_and(|host| host.popup_settled())
    }

    /// 点击「重新解密 / 验签」或「输入口令解锁」时：若失败原因为缺口令或口令错误则弹出解锁弹窗，否则直接重载正文。
    pub(crate) fn trigger_pgp_decrypt_retry(
        &mut self,
        account_id: u32,
        message_id: u32,
        status: Option<&kitemail_mail_core::pgp::PgpInboundStatus>,
        cx: &mut Context<Self>,
    ) {
        if let Some(
            kind @ (kitemail_mail_core::pgp::PgpErrorKind::PassphraseRequired
            | kitemail_mail_core::pgp::PgpErrorKind::BadPassphrase),
        ) = status.and_then(|s| s.error_kind)
        {
            let err = (kind == kitemail_mail_core::pgp::PgpErrorKind::BadPassphrase)
                .then_some(SharedString::from("私钥口令错误，请重新输入"));
            self.open_pgp_passphrase_prompt(
                PgpPassphrasePurpose::DecryptMessage {
                    account_id,
                    message_id,
                },
                "输入 OpenPGP 私钥口令",
                "该邮件使用受口令保护的私钥加密，请输入口令以解锁解密。",
                err,
                cx,
            );
            return;
        }
        clear_pending_body_if_matches(&mut self.reader_session.pending_body_message_id, message_id);
        if let Some(ref w) = self.worker {
            w.send(MailRequest::ReloadMessageBody {
                account_id,
                message_id,
                pgp_passphrase: None,
            });
            cx.notify();
        }
    }

    pub(super) fn load_cached_message_detail_in(
        data_dir: &std::path::Path,
        message_id: u32,
        newest_first: bool,
    ) -> Option<(MessageDetail, bool)> {
        if !config::global_db_in(data_dir).exists() {
            return None;
        }
        let store =
            kitemail_mail_core::cache::CacheStore::open_for_data_dir_read_only(data_dir).ok()?;
        match store.get_message_detail_ordered(message_id, newest_first) {
            Ok(Some((detail, _uid, body_loaded))) => Some((detail, body_loaded)),
            _ => None,
        }
    }

    /// 在后台线程读取本地已缓存邮件详情（绝不在 UI 主线程同步访问 SQLite）。
    pub(super) fn spawn_cached_detail_lookup(
        &self,
        message_id: u32,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Option<(MessageDetail, bool)>, &mut Context<Self>) + 'static,
    ) {
        if self.demo_mode || self.mail_dir_switching || self.worker.is_none() {
            return;
        }
        let newest_first = self.prefs.thread_newest_first;
        let data_dir = config::data_dir();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    Self::load_cached_message_detail_in(&data_dir, message_id, newest_first)
                })
                .await;
            let _ = this.update(cx, |app, cx| on_done(app, res, cx));
        })
        .detach();
    }

    /// 异步尝试命中本地缓存详情；命中完整正文则立即渲染，否则向 worker 请求正文。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn load_message_detail_for_reader(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        mark_now: bool,
        folder_path: &str,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        self.show_message_loading(message_id);
        let folder_path_owned = folder_path.to_string();
        if self.worker.is_none() || self.demo_mode {
            return;
        }
        let skip_disk = self.mail_dir_switching;
        let newest_first = self.prefs.thread_newest_first;
        let data_dir = config::data_dir();
        cx.spawn(async move |this, cx| {
            let res = if skip_disk {
                None
            } else {
                cx.background_executor()
                    .spawn(async move {
                        Self::load_cached_message_detail_in(&data_dir, message_id, newest_first)
                    })
                    .await
            };
            let _ = this.update(cx, |app, cx| {
                if app.reader_session.read_mark_generation != generation
                    || !app
                        .selected_message
                        .as_ref()
                        .is_some_and(|m| m.id == message_id)
                {
                    return;
                }
                let is_collapsed_head = app.is_collapsed_thread_head(message_id);
                if let Some((detail, true)) = res {
                    let detail = Arc::new(detail);
                    app.set_selected_message(Arc::clone(&detail));
                    if mark_now {
                        app.mark_message_seen_now(account_id, message_id, uid, &folder_path_owned);
                        if is_collapsed_head {
                            app.mark_thread_same_folder_unread_seen(&detail);
                        }
                    }
                    if app
                        .reader_session
                        .pending_popout_message_ids
                        .remove(&message_id)
                        && !app.app_locked
                    {
                        app.pop_out_message_window(detail, cx);
                    }
                    cx.notify();
                } else {
                    app.request_message_detail(
                        account_id,
                        message_id,
                        uid,
                        mark_now,
                        &folder_path_owned,
                    );
                    if mark_now && is_collapsed_head {
                        if let Some((cached_meta, _)) = res {
                            app.mark_thread_same_folder_unread_seen(&cached_meta);
                        } else {
                            app.reader_session.pending_mark_thread_seen = Some(message_id);
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(windows)]
    pub(crate) fn ensure_reader_webview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<std::rc::Rc<crate::webview_host::WebViewHost>> {
        if let Some(host) = &self.webview.reader_webview {
            if !host.retire_if_unhealthy() {
                return Some(host.clone());
            }
            self.webview.reader_webview = None;
        }
        let host = crate::webview_host::WebViewHost::for_window(window, Some(window.to_async(cx)))?;
        let (tx, mut rx) = futures::channel::mpsc::channel::<()>(16);
        host.set_notifier(tx);
        host.set_svg_renderer(cx.svg_renderer());
        if self.reader_popup_open {
            host.set_popup_open(true, false);
        }
        let host = std::rc::Rc::new(host);
        self.webview.reader_webview = Some(host.clone());
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            let mut previous = None;
            while rx.next().await.is_some() {
                if this
                    .update(cx, |this, cx| {
                        let Some(host) = this.webview.reader_webview.clone() else {
                            return;
                        };
                        if let (Some(detail), Some((msg_id, offset))) =
                            (this.selected_message.as_ref(), host.last_scroll_anchor())
                        {
                            if this.webview.reader_webview_is_thread
                                && detail.thread_messages.iter().any(|m| m.id == msg_id)
                            {
                                this.webview.reader_thread_scroll_anchor =
                                    Some((detail.id, msg_id, offset));
                            }
                        }
                        let status = Some((host.load_status(), host.popup_settled()));
                        if status != previous {
                            previous = status;
                            cx.notify();
                        }
                        if this.active_modal == ActiveModal::None && !this.reader_popup_open {
                            for link in host.take_links() {
                                this.open_mail_link(&link, cx);
                            }
                            for action in host.take_actions() {
                                this.handle_thread_webview_action(action, cx);
                            }
                        } else {
                            let _ = host.take_links();
                            let _ = host.take_actions();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Some(host)
    }

    #[cfg(windows)]
    pub(super) fn handle_thread_webview_action(
        &mut self,
        action: crate::webview_host::WebViewAction,
        cx: &mut Context<Self>,
    ) {
        use crate::webview_host::WebViewAction;

        if let WebViewAction::CopySelection(ref text) = action {
            let text = text.clone();
            self.copy_text_to_clipboard(text, cx);
            return;
        }
        if let WebViewAction::FindResult { total, active } = action {
            if self.reader_session.reader_find_open
                && !self.reader_session.reader_find_query.trim().is_empty()
            {
                let (next_total, next_active) = normalize_webview_find_result(total, active);
                self.reader_session.reader_find_total_matches = next_total;
                self.reader_session.reader_find_active_match = next_active;
                cx.notify();
            }
            return;
        }
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        if detail.thread_messages.len() <= 1 {
            return;
        }
        let find_tm = |id: u32| detail.thread_messages.iter().find(|m| m.id == id);

        match action {
            WebViewAction::CardFold { msg_id, collapsed } => {
                if find_tm(msg_id).is_none() {
                    return;
                }
                if collapsed {
                    self.reader_session.collapsed_thread_cards.insert(msg_id);
                } else {
                    self.reader_session.collapsed_thread_cards.remove(&msg_id);
                }
                self.webview.reader_thread_synced_folds = Some(sorted_thread_collapsed_ids(
                    &detail,
                    &self.reader_session.collapsed_thread_cards,
                ));
                cx.notify();
            }
            WebViewAction::CardReply(msg_id)
            | WebViewAction::CardReplyAll(msg_id)
            | WebViewAction::CardForward(msg_id) => {
                let Some(tm) = find_tm(msg_id) else {
                    return;
                };
                let card_detail = build_thread_card_detail(&detail, tm);
                let entity = cx.entity();
                let handle = self.window_handle;
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        entity.update(cx, |app, cx| match action {
                            WebViewAction::CardReply(_) => {
                                app.start_reply(&card_detail, window, cx);
                            }
                            WebViewAction::CardReplyAll(_) => {
                                app.start_reply_all(&card_detail, window, cx);
                            }
                            WebViewAction::CardForward(_) => {
                                app.start_forward(&card_detail, window, cx);
                            }
                            _ => {}
                        });
                    });
                });
            }
            WebViewAction::CardMarkUnread(msg_id) => {
                let Some(tm) = find_tm(msg_id) else {
                    return;
                };
                let uid = if tm.uid > 0 { tm.uid } else { detail.uid };
                let folder_path = if tm.folder_path.is_empty() {
                    detail.folder_path.clone()
                } else {
                    tm.folder_path.clone()
                };
                self.set_row_seen(detail.account_id, tm.id, uid, folder_path, false, cx);
            }
            WebViewAction::CardToggleFlag(msg_id) => {
                let Some(tm) = find_tm(msg_id) else {
                    return;
                };
                let uid = if tm.uid > 0 { tm.uid } else { detail.uid };
                let folder_path = if tm.folder_path.is_empty() {
                    detail.folder_path.clone()
                } else {
                    tm.folder_path.clone()
                };
                self.set_row_flagged(detail.account_id, tm.id, uid, folder_path, !tm.flagged, cx);
            }
            WebViewAction::CardArchive(msg_id) => {
                if find_tm(msg_id).is_some() {
                    self.archive_message(detail.account_id, msg_id, cx);
                }
            }
            WebViewAction::CardDelete(msg_id) => {
                if find_tm(msg_id).is_some() {
                    self.delete_message(detail.account_id, msg_id, cx);
                }
            }
            WebViewAction::CardExportEml(msg_id) => {
                let Some(tm) = find_tm(msg_id) else {
                    return;
                };
                let uid = if tm.uid > 0 { tm.uid } else { detail.uid };
                let folder_path = if tm.folder_path.is_empty() {
                    detail.folder_path.clone()
                } else {
                    tm.folder_path.clone()
                };
                self.request_export_eml(detail.account_id, tm.id, uid, folder_path, cx);
            }
            WebViewAction::CardCopyBody(msg_id) => {
                let Some(tm) = find_tm(msg_id) else {
                    return;
                };
                self.copy_text_to_clipboard(tm.body_text.clone(), cx);
            }
            WebViewAction::CardToggleRaw(msg_id) => {
                if find_tm(msg_id).is_some() {
                    self.toggle_raw_source(msg_id, cx);
                }
            }
            WebViewAction::CardUnsubscribe(msg_id) => {
                if msg_id == detail.id {
                    if let Some(url) = detail.unsubscribe_url.clone() {
                        self.trigger_unsubscribe(&url, detail.unsubscribe_one_click, cx);
                    }
                }
            }
            WebViewAction::CardAllowRemote(msg_id) => {
                if find_tm(msg_id).is_some() {
                    self.allow_remote_images_for(msg_id, cx);
                }
            }
            WebViewAction::CardLoadBody(msg_id) => {
                if find_tm(msg_id).is_some() {
                    if let Some(ref w) = self.worker {
                        w.send(MailRequest::LoadMessageBody {
                            account_id: detail.account_id,
                            message_id: msg_id,
                        });
                        cx.notify();
                    }
                }
            }
            WebViewAction::CardPgpRetry(msg_id) => {
                if let Some(tm) = find_tm(msg_id) {
                    let status = tm
                        .pgp_status
                        .as_ref()
                        .or_else(|| {
                            (tm.id == detail.id)
                                .then_some(detail.pgp_status.as_ref())
                                .flatten()
                        })
                        .cloned();
                    self.trigger_pgp_decrypt_retry(detail.account_id, msg_id, status.as_ref(), cx);
                }
            }
            WebViewAction::CardSaveAttachment(att_id) => {
                if let Some(att) = detail
                    .thread_messages
                    .iter()
                    .flat_map(|m| m.attachments.iter())
                    .find(|a| a.id == att_id)
                {
                    let filename = att.filename.clone();
                    self.save_attachment(att_id, &filename, cx);
                }
            }
            WebViewAction::CardSaveAllAttachments(msg_id) => {
                if let Some(tm) = find_tm(msg_id) {
                    let ids: Vec<u32> = tm.attachments.iter().map(|a| a.id).collect();
                    self.save_all_attachments(ids, cx);
                }
            }
            WebViewAction::CardIcsReply { msg_id, status } => {
                if let Some(tm) = find_tm(msg_id) {
                    if let Some(inv) = crate::ui::reader_shared::resolve_detected_invite(
                        tm.invite.as_ref(),
                        &tm.body_text,
                    ) {
                        let account_id = detail.account_id;
                        self.reply_to_calendar_invite(account_id, msg_id, inv.as_ref(), status, cx);
                    } else {
                        let has_ics_attachment = tm
                            .attachments
                            .iter()
                            .any(crate::ui::reader_shared::is_ics_attachment);
                        let msg = if has_ics_attachment || tm.body_text.contains("BEGIN:VCALENDAR")
                        {
                            "暂无法在线回复此附件，请保存 .ics 后在日历应用中处理"
                        } else {
                            "当前邮件正文中未包含可解析的日历邀请"
                        };
                        self.push_toast("ics-reply-unparsed", ToastKind::Warning, msg, None, cx);
                    }
                }
            }
            WebViewAction::CardMdn { msg_id, send } => {
                // WebView 卡片的「发送回执 / 不发送」与原生卡片走同一入口。
                if find_tm(msg_id).is_some() {
                    let account_id = detail.account_id;
                    self.answer_read_receipt(account_id, msg_id, send, false, cx);
                }
            }
            WebViewAction::CardTranslate(msg_id) => {
                if find_tm(msg_id).is_some() {
                    let already_done = self.reader_translations.get(&msg_id).is_some_and(|s| {
                        matches!(s.run, crate::ui::translate::TranslateRunState::Done(_))
                    });
                    if already_done {
                        self.toggle_reader_translation_visibility(msg_id, cx);
                    } else {
                        self.request_reader_translation(msg_id, true, cx);
                    }
                }
            }
            WebViewAction::CardTranslateToggle(msg_id) => {
                if find_tm(msg_id).is_some() {
                    self.toggle_reader_translation_visibility(msg_id, cx);
                }
            }
            WebViewAction::CardTranslateDismiss(msg_id) => {
                if find_tm(msg_id).is_some() {
                    self.dismiss_reader_translation(msg_id, cx);
                }
            }
            WebViewAction::CopySelection(_) => {}
            WebViewAction::ScrollAnchor { .. } => {}
            WebViewAction::FindResult { .. } => {}
        }
    }

    pub(crate) fn select_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        unread: bool,
        folder_path: &str,
        cx: &mut Context<Self>,
    ) {
        // P3：选中邮件即导航完成，收起浮层侧栏（浮层打开时列表仍可点选）。
        self.close_sidebar_peek();
        self.right_mode = RightPaneMode::Reader;
        self.reader_session.pending_mark_thread_seen = None;
        self.reader_session.read_mark_generation =
            self.reader_session.read_mark_generation.wrapping_add(1);
        let gen = self.reader_session.read_mark_generation;

        // L-6：阅读器关闭时点击邮件仅选中不展示（对齐原版 select_without_reader 语义），
        // 轻量 Toast 提示如何重新打开；正文仍拉取以支撑回复 / 复制等动作，但不自动标已读。
        let reader_hidden = self.reader_position == ReaderPosition::Hidden;
        if reader_hidden {
            self.push_toast(
                "reader-hidden-hint",
                ToastKind::Info,
                "阅读器已关闭：按 Ctrl+Alt+1 重新打开",
                None,
                cx,
            );
        }

        let mark_mode = self.prefs.read_mark_mode.as_str();
        let should_mark_now = unread && !reader_hidden && mark_mode == "shown";
        let should_mark_delay = unread && !reader_hidden && mark_mode == "delay";

        if self.demo_mode {
            if let Some(detail) = self.demo_message_detail(message_id) {
                self.set_selected_message(detail);
            } else {
                self.clear_selected_message();
            }
            if should_mark_now {
                self.mark_message_seen_now(account_id, message_id, uid, folder_path);
            } else if should_mark_delay {
                self.schedule_delayed_read_mark(
                    gen,
                    account_id,
                    message_id,
                    uid,
                    folder_path.to_string(),
                    cx,
                );
            }
            cx.notify();
            return;
        }
        self.load_message_detail_for_reader(
            account_id,
            message_id,
            uid,
            should_mark_now,
            folder_path,
            gen,
            cx,
        );
        if should_mark_delay {
            self.schedule_delayed_read_mark(
                gen,
                account_id,
                message_id,
                uid,
                folder_path.to_string(),
                cx,
            );
        }
        cx.notify();
    }

    pub(super) fn schedule_delayed_read_mark(
        &self,
        generation: u64,
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |app, cx| {
                let still_viewing = app
                    .selected_message
                    .as_ref()
                    .is_some_and(|m| m.id == message_id)
                    || app
                        .reader_session
                        .popout_message_windows
                        .contains_key(&message_id);
                if app.reader_session.read_mark_generation == generation && still_viewing {
                    app.mark_message_seen_now(account_id, message_id, uid, &folder_path);
                    if app.is_collapsed_thread_head(message_id) {
                        if let Some(detail) = app
                            .selected_message
                            .as_ref()
                            .filter(|m| {
                                m.id == message_id
                                    && !app.reader_session.selected_message_is_placeholder
                            })
                            .cloned()
                        {
                            app.mark_thread_same_folder_unread_seen(&detail);
                        } else {
                            app.reader_session.pending_mark_thread_seen = Some(message_id);
                            app.spawn_cached_detail_lookup(message_id, cx, move |app, res, cx| {
                                if app.reader_session.read_mark_generation == generation {
                                    if let Some((cached_meta, _)) = res {
                                        app.reader_session.pending_mark_thread_seen = None;
                                        app.mark_thread_same_folder_unread_seen(&cached_meta);
                                        cx.notify();
                                    }
                                }
                            });
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn request_message_detail(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        mark_seen: bool,
        folder_path: &str,
    ) {
        if let Some(ref w) = self.worker {
            self.reader_session.pending_body_message_id = Some(message_id);
            w.send(MailRequest::LoadMessageBody {
                account_id,
                message_id,
            });
            if mark_seen {
                self.mark_message_seen_now(account_id, message_id, uid, folder_path);
            }
        }
    }

    /// 当前阅读邮件在列表中的未读状态（默认已读）。
    pub(crate) fn selected_message_unread(&self) -> bool {
        let Some(detail) = self.selected_message.as_ref() else {
            return false;
        };
        self.find_list_summary(detail.id)
            .map(|m| m.unread)
            .or_else(|| {
                detail
                    .thread_messages
                    .iter()
                    .find(|tm| tm.id == detail.id)
                    .map(|tm| tm.unread)
            })
            .unwrap_or(false)
    }

    /// 标记已读 / 未读（双向切换，复用现有 `MailRequest::SetSeen`）。
    pub(crate) fn toggle_message_seen(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        // 当前未读则标为已读（seen = true），当前已读则标为未读（seen = false）。
        let next_seen = self.selected_message_unread();
        self.sync_local_seen_state(detail.id, next_seen);
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetSeen {
                    account_id: detail.account_id,
                    folder_path: detail.folder_path.clone(),
                    message_id: detail.id,
                    uid: detail.uid,
                    seen: next_seen,
                });
            }
            if next_seen && self.is_collapsed_thread_head(detail.id) {
                self.mark_thread_same_folder_unread_seen(&detail);
            }
        }
        self.push_toast(
            "mark-seen",
            ToastKind::Success,
            if next_seen {
                "已标记为已读"
            } else {
                "已标记为未读"
            },
            None,
            cx,
        );
        cx.notify();
    }

    /// 切换阅读器「原样 HTML / 纯文本」显示模式。
    pub(crate) fn toggle_reader_plain_mode(&mut self, cx: &mut Context<Self>) {
        self.reader_session.reader_prefer_plain = !self.reader_session.reader_prefer_plain;
        cx.notify();
    }

    /// 把指定邮件标为已读 / 未读（独立阅读窗工具栏使用，不依赖主窗选中项）。
    pub(crate) fn set_seen_for_message(
        &mut self,
        detail: &MessageDetail,
        seen: bool,
        cx: &mut Context<Self>,
    ) {
        self.sync_local_seen_state(detail.id, seen);
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetSeen {
                    account_id: detail.account_id,
                    folder_path: detail.folder_path.clone(),
                    message_id: detail.id,
                    uid: detail.uid,
                    seen,
                });
            }
        }
        self.push_toast(
            "mark-seen",
            ToastKind::Success,
            if seen {
                "已标记为已读"
            } else {
                "已标记为未读"
            },
            None,
            cx,
        );
        cx.notify();
    }

    /// 阅读器工具栏按钮的统一分发（第 10 项）：按 `ToolbarItem` 落到已有动作，
    /// 动作作用于主阅读器的当前邮件；独立阅读窗用同一套 `ToolbarItem` 语义，
    /// 分发见 `MessageWindow::run_toolbar_item`（目标为本窗邮件）。
    pub(crate) fn run_reader_toolbar_item(
        &mut self,
        item: config::ToolbarItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        match item {
            config::ToolbarItem::Reply => {
                self.start_reply(&detail, window, cx);
            }
            config::ToolbarItem::ReplyAll => {
                self.start_reply_all(&detail, window, cx);
            }
            config::ToolbarItem::Forward => {
                self.start_forward(&detail, window, cx);
            }
            config::ToolbarItem::Star => self.toggle_flagged(&detail, cx),
            config::ToolbarItem::Archive => self.archive_selected(cx),
            config::ToolbarItem::Delete => self.delete_selected(cx),
            config::ToolbarItem::Spam => self.mark_spam_selected(cx),
            config::ToolbarItem::ReadUnread => self.toggle_message_seen(cx),
            // 「标签」「移动到」「稍后处理」由各自的子菜单处理。
            config::ToolbarItem::Tags
            | config::ToolbarItem::MoveTo
            | config::ToolbarItem::Snooze => {}
            config::ToolbarItem::Find => self.toggle_reader_find(window, cx),
            config::ToolbarItem::Print => self.open_print_preview((*detail).clone(), cx),
        }
    }

    /// 解析当前阅读窗（主窗口或独立阅读窗）中工具栏「稍后处理」菜单的目标邮件
    /// `(account_id, message_id, snoozed_until_ts)`。
    pub(crate) fn snooze_target_for_window(
        &self,
        win_handle: gpui_kit::AnyWindowHandle,
    ) -> Option<(u32, u32, i64)> {
        if win_handle == self.window_handle {
            let detail = self.selected_message.as_ref()?;
            let snoozed_until_ts = self
                .find_list_summary(detail.id)
                .map(|m| m.snoozed_until_ts)
                .unwrap_or(0);
            return Some((detail.account_id, detail.id, snoozed_until_ts));
        }
        let (&msg_id, _) = self
            .reader_session
            .popout_message_windows
            .iter()
            .find(|(_, handle)| **handle == win_handle)?;
        if let Some(summary) = self.find_list_summary(msg_id) {
            return Some((summary.account_id, summary.id, summary.snoozed_until_ts));
        }
        if let Some(detail) = self.selected_message.as_ref().filter(|d| d.id == msg_id) {
            return Some((detail.account_id, detail.id, 0));
        }
        if self.demo_mode {
            if let Some(detail) = self.demo_store.get_message_detail(msg_id) {
                return Some((detail.account_id, detail.id, 0));
            }
        }
        None
    }

    /// 临时允许指定邮件加载远程图片。
    pub(crate) fn allow_remote_images_for(&mut self, message_id: u32, cx: &mut Context<Self>) {
        self.reader_session
            .allowed_remote_image_ids
            .insert(message_id);
        cx.notify();
    }

    /// 按偏好顺序返回演示邮件详情。
    pub(super) fn demo_message_detail(&self, message_id: u32) -> Option<MessageDetail> {
        let mut detail = self.demo_store.get_message_detail(message_id)?;
        if !self.prefs.thread_newest_first && detail.thread_messages.len() > 1 {
            detail.thread_messages.reverse();
        }
        Some(detail)
    }

    /// 立即用列表摘要构造占位详情，让列表高亮与阅读器在远端正文返回前先切换。
    pub(super) fn show_message_loading(&mut self, message_id: u32) {
        if self
            .selected_message
            .as_ref()
            .is_some_and(|d| d.id == message_id)
        {
            return;
        }
        let Some(msg) = self.find_list_summary(message_id) else {
            return;
        };
        let placeholder = MessageDetail {
            id: msg.id,
            account_id: msg.account_id,
            folder_id: msg.folder_id,
            folder_path: msg.folder_path.clone(),
            uid: msg.uid,
            rfc_message_id: String::new(),
            sender: msg.sender.clone(),
            recipients: msg.recipients.clone(),
            cc: String::new(),
            subject: msg.subject.clone(),
            date_ts: msg.date_ts,
            date_display: msg.date_display.clone(),
            body_text: String::new(),
            body_html: None,
            flagged: msg.flagged,
            attachments: Vec::new(),
            thread_messages: Vec::new(),
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            receipt: None,
            receipt_answer: None,
            sender_check: None,
            pgp_status: None,
            invite: None,
        };
        self.reader_session.selected_message_is_placeholder = true;
        self.selected_message = Some(Arc::new(placeholder));
        self.bump_selected_detail_rev();
    }

    #[inline]
    pub(crate) fn bump_selected_detail_rev(&mut self) {
        self.reader_session.selected_detail_rev =
            self.reader_session.selected_detail_rev.wrapping_add(1);
    }

    pub(super) fn clear_selected_message(&mut self) {
        if self.selected_message.take().is_some() {
            self.bump_selected_detail_rev();
        }
        self.reader_translations.clear();
        self.reader_session.reader_translation_generation = self
            .reader_session
            .reader_translation_generation
            .wrapping_add(1);
        let before = self.webview.popup_occlusion_sources.len();
        self.webview.popup_occlusion_sources.retain(|source| {
            !matches!(
                source,
                PopupOcclusionSource::ReaderCardMenu(_)
                    | PopupOcclusionSource::ReaderOverflow
                    | PopupOcclusionSource::ReaderToolbarMenu(_)
            )
        });
        if self.webview.popup_occlusion_sources.len() != before {
            self.sync_reader_popup_occlusion();
        }
        self.reader_session.reader_find_total_matches = 0;
        self.reader_session.reader_find_active_match = 0;
        #[cfg(windows)]
        if let Some(host) = self.webview.reader_webview.as_ref() {
            host.clear_find();
        }
    }

    /// 更新当前选中邮件详情并初始化会话卡片折叠态 / 原文态。
    pub(super) fn set_selected_message(&mut self, detail: impl Into<Arc<MessageDetail>>) {
        let detail = detail.into();
        // 占位详情（空正文 / 空会话）切到真实详情时必须按新会话重新初始化折叠态；
        // 已经是同一封完整邮件（重复点击 / 缓存命中）时保留现有折叠态。
        let was_pending = self.reader_session.pending_body_message_id == Some(detail.id)
            && self.selected_message.as_ref().is_some_and(|prev| {
                prev.id == detail.id && prev.body_text.is_empty() && prev.thread_messages.is_empty()
            });
        let same_thread = !was_pending
            && self.selected_message.as_ref().is_some_and(|prev| {
                prev.id == detail.id || prev.thread_messages.iter().any(|m| m.id == detail.id)
            });
        if same_thread {
            // 同一会话内加载单张卡片正文：保留其他卡片状态，但确保刚加载的卡片处于展开态。
            self.reader_session
                .collapsed_thread_cards
                .remove(&detail.id);
        } else {
            self.reader_translations.clear();
            self.reader_session.reader_translation_generation = self
                .reader_session
                .reader_translation_generation
                .wrapping_add(1);
            let before = self.webview.popup_occlusion_sources.len();
            self.webview
                .popup_occlusion_sources
                .retain(|source| !matches!(source, PopupOcclusionSource::ReaderCardMenu(_)));
            if self.webview.popup_occlusion_sources.len() != before {
                self.sync_reader_popup_occlusion();
            }
            self.reader_session.raw_source_message_ids.clear();
            #[cfg(windows)]
            {
                self.webview.reader_thread_scroll_anchor = None;
            }
            if self.focus_mode && self.prefs.focus_reader_view {
                self.reader_session.reader_prefer_plain = true;
            } else {
                match self.prefs.reader_default_mode.as_str() {
                    "on" => self.reader_session.reader_prefer_plain = true,
                    "off" => self.reader_session.reader_prefer_plain = false,
                    _ => {}
                }
            }
            self.reader_session.collapsed_thread_cards = compute_default_collapsed_cards(
                &detail,
                self.prefs.thread_newest_first,
                self.prefs.effective_fold_messages_mode(),
            );
            if self.reader_session.reader_find_open {
                self.reader_session.reader_find_active_match = 0;
                self.reader_session.reader_find_total_matches = 0;
            }
        }
        self.reader_session.pending_body_message_id = None;
        self.reader_session.selected_message_is_placeholder = false;
        self.selected_message = Some(detail);
        self.bump_selected_detail_rev();
    }

    /// 切换指定会话卡片的折叠/展开态。
    pub(crate) fn toggle_thread_card_collapsed(&mut self, msg_id: u32, cx: &mut Context<Self>) {
        if !self.reader_session.collapsed_thread_cards.remove(&msg_id) {
            self.reader_session.collapsed_thread_cards.insert(msg_id);
        }
        cx.notify();
    }

    /// 展开当前会话中的全部卡片。
    pub(crate) fn expand_all_thread_cards(&mut self, cx: &mut Context<Self>) {
        self.reader_session.collapsed_thread_cards.clear();
        cx.notify();
    }

    /// 折叠当前会话中的较早卡片（保留最新一封展开）。
    pub(crate) fn collapse_older_thread_cards(&mut self, cx: &mut Context<Self>) {
        if let Some(ref detail) = self.selected_message {
            if detail.thread_messages.len() >= 2 {
                let newest_id = if self.prefs.thread_newest_first {
                    detail.thread_messages.first().map(|m| m.id)
                } else {
                    detail.thread_messages.last().map(|m| m.id)
                };
                self.reader_session.collapsed_thread_cards = detail
                    .thread_messages
                    .iter()
                    .map(|m| m.id)
                    .filter(|&id| Some(id) != newest_id)
                    .collect();
            }
        }
        cx.notify();
    }

    /// 切换指定卡片的「查看邮件原文 / 返回正文」视图。
    pub(crate) fn toggle_raw_source(&mut self, msg_id: u32, cx: &mut Context<Self>) {
        if !self.reader_session.raw_source_message_ids.remove(&msg_id) {
            self.reader_session.raw_source_message_ids.insert(msg_id);
            self.reader_session.collapsed_thread_cards.remove(&msg_id);
        }
        cx.notify();
    }

    /// 调整阅读器正文字号缩放（步进 ±10%，范围 50..=250）并持久化。
    pub(crate) fn adjust_reader_zoom(&mut self, delta: i32, cx: &mut Context<Self>) {
        let next = (self.prefs.reader_zoom_percent as i32 + delta).clamp(50, 250) as u32;
        self.set_reader_zoom(next, cx);
    }

    /// 设置阅读器正文字号缩放百分比（范围 50..=250）并持久化。
    pub(crate) fn set_reader_zoom(&mut self, percent: u32, cx: &mut Context<Self>) {
        let clamped = config::clamp_reader_zoom(percent);
        if self.prefs.reader_zoom_percent != clamped {
            self.mutate_preferences(cx, |p| p.reader_zoom_percent = clamped);
            cx.notify();
        }
    }

    /// 复制任意文本到系统剪贴板（供单张会话卡片复制正文使用）。
    pub(crate) fn copy_text_to_clipboard(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.push_toast(
            "clipboard-copy",
            ToastKind::Success,
            "已复制邮件正文到剪贴板",
            None,
            cx,
        );
        cx.notify();
    }

    /// 复制当前阅读邮件的正文到系统剪贴板。
    pub(crate) fn copy_selected_body(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.as_ref() else {
            return;
        };
        let text = detail.body_text.clone();
        self.copy_text_to_clipboard(text, cx);
    }

    pub(crate) fn toggle_flagged(&mut self, detail: &MessageDetail, cx: &mut Context<Self>) {
        let next_flagged = !detail.flagged;
        self.sync_local_flagged_state(detail.id, next_flagged);
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetFlagged {
                    account_id: detail.account_id,
                    folder_path: detail.folder_path.clone(),
                    message_id: detail.id,
                    uid: detail.uid,
                    flagged: next_flagged,
                });
            }
        }
        cx.notify();
    }

    // ---- 迭代 2：归档 / 删除与列表行操作（方案文档五.3）----

    /// 归档 / 删除 / 移动 / 标垃圾完成后的公共收尾：清空正在显示的目标邮件并刷新当前列表；
    /// F-2：被移除邮件正显示在阅读态时，自动推进选中相邻下一封（末尾则上一封）并加载其正文。
    pub(crate) fn request_export_eml(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.pending_eml_export == Some(message_id) {
            return;
        }
        if self.demo_mode {
            match self.demo_message_detail(message_id) {
                Some(detail) => {
                    let bytes = compose_demo_eml(&detail);
                    self.export_eml_bytes(&detail.subject, bytes, cx);
                }
                None => {
                    self.push_toast(
                        "eml-demo-unavailable",
                        ToastKind::Info,
                        "演示数据没有该邮件的原始正文，无法导出",
                        None,
                        cx,
                    );
                }
            }
            cx.notify();
            return;
        }
        self.pending_eml_export = Some(message_id);
        self.push_toast(
            "eml-fetch",
            ToastKind::Info,
            "正在获取邮件原文...",
            None,
            cx,
        );
        if let Some(ref w) = self.worker {
            w.send(MailRequest::FetchRawMessage {
                account_id,
                message_id,
                uid,
                folder_path,
            });
        }
        cx.notify();
    }

    /// B-2：弹系统保存对话框并把 .eml 字节写出（文件名 = 过滤非法字符后的主题）。
    pub(super) fn export_eml_bytes(
        &mut self,
        subject: &str,
        bytes: Vec<u8>,
        cx: &mut Context<Self>,
    ) {
        let filename = format!("{}.eml", sanitize_filename(subject));
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    rfd::FileDialog::new()
                        .set_file_name(&filename)
                        .save_file()
                        .map(|dest| {
                            let result = std::fs::write(&dest, &bytes);
                            (dest, result)
                        })
                })
                .await;
            if let Some((dest, result)) = result {
                let _ = this.update(cx, |app, cx| {
                    match result {
                        Ok(()) => app.push_toast(
                            "eml-exported",
                            ToastKind::Success,
                            format!("已导出邮件原文至：{}", dest.display()),
                            None,
                            cx,
                        ),
                        Err(e) => app.push_toast(
                            "eml-exported",
                            ToastKind::Error,
                            format!("保存邮件原文失败：{e}"),
                            None,
                            cx,
                        ),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 判断指定卡片是否受 OpenPGP 加密保护（加密邮件严禁外发给第三方翻译服务）。
    pub(crate) fn is_message_encrypted(
        &self,
        detail: &kitemail_mail_core::MessageDetail,
        msg_id: u32,
    ) -> bool {
        message_is_encrypted(detail, msg_id)
    }

    /// 阅读器标题栏当前应展示的主题（锚点邮件显示译文时替换为译后主题）。
    pub(crate) fn shown_subject_for_reader(
        &self,
        detail: &kitemail_mail_core::MessageDetail,
    ) -> String {
        if let Some(state) = self.reader_translations.get(&detail.id) {
            if state.show_translation {
                if let crate::ui::translate::TranslateRunState::Done(ref t) = state.run {
                    if let Some(ref subj) = t.subject {
                        if !subj.trim().is_empty() {
                            return subj.clone();
                        }
                    }
                }
            }
        }
        detail.subject.clone()
    }

    /// 阅读端翻译入口：按 `msg_id` 取出邮件负载，通过配置与加密校验后在后台原位翻译。
    pub(crate) fn request_reader_translation(
        &mut self,
        msg_id: u32,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.selected_message.as_ref().cloned() else {
            return;
        };
        let Some((body_html, body_text, subject, rfc_id)) =
            crate::ui::translate::message_payload_for_id(&detail, msg_id)
        else {
            return;
        };
        let encrypted = self.is_message_encrypted(&detail, msg_id);
        let text_present = body_html.as_deref().is_some_and(|h| !h.trim().is_empty())
            || !body_text.trim().is_empty();
        let cfg = kitemail_mail_core::translate::TranslateConfig::from_prefs(&self.prefs);
        let decision = kitemail_mail_core::translate::decide_config(
            &cfg,
            kitemail_mail_core::translate::Surface::Reader,
            manual,
            None,
            encrypted,
            None,
            text_present,
        );
        match decision {
            kitemail_mail_core::translate::Decision::Blocked(reason) => {
                self.push_toast(
                    "translate-blocked",
                    ToastKind::Warning,
                    reason.message(),
                    None,
                    cx,
                );
            }
            kitemail_mail_core::translate::Decision::Plan(plan) => {
                self.reader_session.reader_translation_generation = self
                    .reader_session
                    .reader_translation_generation
                    .wrapping_add(1);
                let generation = self.reader_session.reader_translation_generation;
                self.reader_translations.insert(
                    msg_id,
                    crate::ui::translate::ReaderTranslationState {
                        msg_id,
                        generation,
                        run: crate::ui::translate::TranslateRunState::Loading,
                        show_translation: true,
                    },
                );
                let cache_scope = if rfc_id.trim().is_empty() {
                    format!("{}:{msg_id}", detail.account_id)
                } else {
                    format!("{}:{msg_id}:{rfc_id}", detail.account_id)
                };
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            kitemail_mail_core::translate::translate_message_in_place(
                                &plan,
                                body_html.as_deref(),
                                &body_text,
                                &subject,
                                Some(&cache_scope),
                            )
                        })
                        .await;
                    let _ = this.update(cx, |app, cx| {
                        app.finish_reader_translation(msg_id, generation, result, cx);
                    });
                })
                .detach();
                cx.notify();
            }
        }
    }

    /// 阅读端回包：邮件已切走或卡片已发起更新请求则丢弃。
    pub(super) fn finish_reader_translation(
        &mut self,
        msg_id: u32,
        generation: u64,
        result: Result<kitemail_mail_core::translate::TranslatedMessage, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.reader_translations.get_mut(&msg_id) else {
            return;
        };
        if state.msg_id != msg_id || state.generation != generation {
            return;
        }
        let failure = match result {
            Ok(msg) => {
                state.run = crate::ui::translate::TranslateRunState::Done(msg);
                None
            }
            Err(err) => {
                let message = format!("翻译失败：{err}");
                state.run = crate::ui::translate::TranslateRunState::Failed(err);
                Some(message)
            }
        };
        cx.notify();
        if let Some(message) = failure {
            self.push_toast("translate-failed", ToastKind::Error, message, None, cx);
        }
    }

    /// 译文 / 原文回切（指定卡片）。
    pub(crate) fn toggle_reader_translation_visibility(
        &mut self,
        msg_id: u32,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.reader_translations.get_mut(&msg_id) {
            state.show_translation = !state.show_translation;
            cx.notify();
        }
    }

    /// 关闭并移除指定卡片的译文状态。
    pub(crate) fn dismiss_reader_translation(&mut self, msg_id: u32, cx: &mut Context<Self>) {
        if self.reader_translations.remove(&msg_id).is_some() {
            cx.notify();
        }
    }

    /// 写信端入口：拆出 `-- ` 签名块后翻译正文；先出预览，用户确认才应用。
    pub(super) fn is_selected_message_ready_for_popout(&self, message_id: u32) -> bool {
        is_selected_message_ready_for_popout(
            self.selected_message.as_ref().map(|m| m.id),
            message_id,
            self.reader_session.pending_body_message_id,
            self.reader_session.selected_message_is_placeholder,
        )
    }

    pub(crate) fn unregister_popout_message_window(
        &mut self,
        message_id: u32,
        handle: Option<AnyWindowHandle>,
    ) {
        let should_remove = match (
            self.reader_session.popout_message_windows.get(&message_id),
            handle,
        ) {
            (Some(current), Some(target)) => *current == target,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if should_remove {
            self.reader_session
                .popout_message_windows
                .remove(&message_id);
            self.reader_session.popout_sync_patches.remove(&message_id);
        }
    }

    pub(crate) fn popout_sync_state(&self, message_id: u32) -> PopoutSyncPatch {
        let mut patch = self
            .reader_session
            .popout_sync_patches
            .get(&message_id)
            .cloned()
            .unwrap_or_default();
        if patch.flagged.is_none() {
            patch.flagged = self
                .selected_message
                .as_ref()
                .filter(|d| d.id == message_id)
                .map(|d| d.flagged)
                .or_else(|| self.find_list_summary(message_id).map(|m| m.flagged));
        }
        if patch.unread.is_none() {
            patch.unread = self.find_list_summary(message_id).map(|m| m.unread);
        }
        if patch.folder_path.is_none() {
            patch.folder_path = self
                .selected_message
                .as_ref()
                .filter(|d| d.id == message_id)
                .map(|d| d.folder_path.clone())
                .or_else(|| {
                    self.find_list_summary(message_id)
                        .map(|m| m.folder_path.clone())
                });
        }
        patch
    }

    /// 发送日历邀请回复（RFC 5546 `METHOD:REPLY`）：在后台生成 `.ics` 附件并经统一发信队列发出。
    pub(crate) fn reply_to_calendar_invite(
        &mut self,
        account_id: u32,
        message_id: u32,
        invite: &kitemail_mail_core::invite::Invite,
        status: &str,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            self.push_toast(
                "ics-reply-demo",
                ToastKind::Info,
                "演示模式下无法实际发送日程回复",
                None,
                cx,
            );
            return;
        }
        let organizer_email = invite
            .organizer
            .as_ref()
            .map(|o| o.email.trim().to_string())
            .unwrap_or_default();
        if organizer_email.is_empty() || !organizer_email.contains('@') {
            self.push_toast(
                "ics-reply-no-org",
                ToastKind::Warning,
                "此日程邀请缺少组织者邮箱，无法发送回复",
                None,
                cx,
            );
            return;
        }
        let Some(acc) = self
            .accounts
            .iter()
            .find(|a| a.id == account_id && a.enabled)
            .or_else(|| self.accounts.iter().find(|a| a.enabled))
            .cloned()
        else {
            self.push_toast(
                "ics-reply-no-account",
                ToastKind::Warning,
                "未找到可用发信账号，无法发送日程回复",
                None,
                cx,
            );
            return;
        };

        let status_label = match status {
            "ACCEPTED" => "已接受",
            "TENTATIVE" => "暂定",
            "DECLINED" => "已拒绝",
            _ => status,
        };
        let ics_payload =
            kitemail_mail_core::invite::reply_ics(invite, &acc.display_name, &acc.email, status);
        let summary_clean = invite.summary.trim();
        let subject = if summary_clean.is_empty() {
            format!("日程回复：{status_label}")
        } else {
            format!("{status_label}：{summary_clean}")
        };
        let body = if summary_clean.is_empty() {
            format!("已回复日程邀请：{status_label}。")
        } else {
            format!("已回复日程邀请「{summary_clean}」：{status_label}。")
        };
        let in_reply_to = self
            .selected_message
            .as_ref()
            .and_then(|d| {
                if d.id == message_id {
                    Some(d.rfc_message_id.clone())
                } else {
                    d.thread_messages
                        .iter()
                        .find(|tm| tm.id == message_id)
                        .map(|tm| tm.rfc_message_id.clone())
                }
            })
            .unwrap_or_default();
        let token = self.compose_session.next_send_token;
        self.compose_session.next_send_token =
            self.compose_session.next_send_token.wrapping_add(1).max(1);
        let acc_id = acc.id;
        let from_addr = if acc.display_name.trim().is_empty() {
            acc.email.clone()
        } else {
            format!("{} <{}>", acc.display_name.trim(), acc.email)
        };
        let status_owned = status_label.to_string();

        cx.spawn(async move |this, cx| {
            let write_res = cx
                .background_executor()
                .spawn(async move {
                    let dir = std::env::temp_dir().join("kitemail-invite-replies");
                    std::fs::create_dir_all(&dir)?;
                    cleanup_expired_invite_reply_files(
                        &dir,
                        std::time::Duration::from_secs(24 * 60 * 60),
                        std::time::SystemTime::now(),
                    );
                    let path = dir.join(format!("invite-reply-{message_id}-{token}.ics"));
                    std::fs::write(&path, ics_payload.as_bytes())?;
                    Ok::<String, std::io::Error>(path.to_string_lossy().to_string())
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.app_locked {
                    return;
                }
                let ics_path = match write_res {
                    Ok(p) => p,
                    Err(e) => {
                        app.push_toast(
                            "ics-reply-err",
                            ToastKind::Error,
                            format!("生成日程回复附件失败：{e}"),
                            None,
                            cx,
                        );
                        return;
                    }
                };
                let draft = ComposeDraft {
                    to: organizer_email.clone(),
                    cc: String::new(),
                    bcc: String::new(),
                    subject,
                    body,
                    in_reply_to,
                    from_addr,
                    reply_to: String::new(),
                    body_format: ComposeFormat::Plain.as_str().to_string(),
                    body_html: None,
                    attachment_paths: vec![ics_path],
                };
                let request = MailRequest::SendDraft {
                    account_id: acc_id,
                    draft: draft.clone(),
                    local_draft_id: None,
                    undo_token: token,
                    timing: SendTiming::Immediate,
                    pgp_override: kitemail_mail_core::pgp::OutboundPgpOverride::default(),
                    pgp_passphrase: None,
                };
                let result = app
                    .worker
                    .as_ref()
                    .ok_or_else(|| "邮件后台线程不可用".to_string())
                    .and_then(|w| w.send_checked(request));
                if let Err(err) = result {
                    app.push_toast(
                        "ics-reply-err",
                        ToastKind::Error,
                        format!("发送日程回复失败：{err}"),
                        None,
                        cx,
                    );
                    return;
                }
                app.compose_session.pending_sends.push(PendingSend {
                    token,
                    account_id: acc_id,
                    draft,
                    local_draft_id: None,
                    total_delay_secs: 0,
                    deadline_utc_secs: None,
                    scheduled_at: None,
                    origin: SendOrigin::MainWindow,
                    outbox_id: None,
                    undo_requested: false,
                    commit_requested: false,
                    sending_now: false,
                    inline_images: Vec::new(),
                    enqueue_failed: None,
                });
                app.push_toast(
                    format!("ics-reply-{message_id}"),
                    ToastKind::Success,
                    format!("日程回复（{status_owned}）已加入发件队列，将发送给 {organizer_email}"),
                    None,
                    cx,
                );
                cx.notify();
            });
        })
        .detach();
    }

    /// 进入写信会话时决定挂载方式。
    ///
    /// 对齐原版 "where composers live"（`src/app/compose_host.rs`）：
    /// - `split = true`（回复 / 回复全部 / 转发 / 作为新邮件编辑）且偏好
    ///   `reply_inline` 打开、阅读器里还留着一封可对照的邮件时，写信面板贴在
    ///   分屏上半部分（默认落点），原邮件在下方对照，中间带可拖拽的 `.split-grab-pill`；
    /// - `split = false`（新写信 / 打开草稿 / 撤销发送回填）时整栏呈现。
    ///
    /// 若此时写信正弹在独立窗口里，先把窗口收回，避免同一份表单在两处渲染。
    pub(crate) fn save_attachment(&mut self, att_id: u32, filename: &str, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.reader_session.attachment_item_errors.insert(
                att_id,
                SharedString::from("演示模式下不支持导出真实附件文件"),
            );
            cx.notify();
            return;
        }
        self.reader_session.attachment_item_errors.remove(&att_id);
        self.reader_session.attachment_drawer_error = None;
        // 在后台线程弹出系统文件保存对话框，避免嵌套 Win32 消息循环阻塞主线程并在事件分发期间重入 AppCell::borrow_mut。
        let filename = filename.to_string();
        cx.spawn(async move |this, cx| {
            let dest = cx
                .background_executor()
                .spawn(async move { rfd::FileDialog::new().set_file_name(&filename).save_file() })
                .await;
            match dest {
                Some(dest) => {
                    let _ = this.update(cx, |app, cx| {
                        if let Some(ref g) = app.gallery {
                            let path_for_gallery = dest.clone();
                            g.update(cx, |state, _| {
                                state.register_pending_save(path_for_gallery, att_id);
                            });
                        }
                        app.reader_session.attachment_item_errors.remove(&att_id);
                        app.reader_session.downloading_attachment_ids.insert(att_id);
                        if let Some(ref w) = app.worker {
                            w.send(MailRequest::SaveAttachment {
                                attachment_id: att_id,
                                dest_path: dest,
                            });
                        }
                        cx.notify();
                    });
                }
                None => {
                    // rfd 取消保存：复位总览页预先点亮的保存中状态，避免按钮永久禁用。
                    let _ = this.update(cx, |app, cx| {
                        if let Some(ref g) = app.gallery {
                            g.update(cx, |state, cx| {
                                state.set_saving(att_id, false);
                                cx.notify();
                            });
                        }
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// 选择目标目录并批量导出指定附件列表（重名自动追加 `(1)` 后缀）。
    pub(crate) fn save_all_attachments(
        &mut self,
        attachment_ids: Vec<u32>,
        cx: &mut Context<Self>,
    ) {
        if attachment_ids.is_empty() {
            return;
        }
        if self.demo_mode {
            self.reader_session.attachment_drawer_error =
                Some(SharedString::from("演示模式下不支持导出真实附件文件"));
            cx.notify();
            return;
        }
        self.reader_session.attachment_drawer_error = None;
        // 同上，放到后台线程执行，避免模态目录选择器嵌套消息循环触发 AppCell 重入 panic。
        cx.spawn(async move |this, cx| {
            let dest_dir = cx
                .background_executor()
                .spawn(async move { rfd::FileDialog::new().pick_folder() })
                .await;
            match dest_dir {
                Some(dest_dir) => {
                    let _ = this.update(cx, |app, cx| {
                        app.reader_session.saving_all_attachments = true;
                        if let Some(ref w) = app.worker {
                            w.send(MailRequest::SaveAllAttachments {
                                attachment_ids,
                                dest_dir,
                            });
                        }
                        cx.notify();
                    });
                }
                None => {
                    // rfd 取消选择目录：确保批量保存状态保持/复位为非进行中。
                    let _ = this.update(cx, |app, cx| {
                        app.reader_session.saving_all_attachments = false;
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    // ---- WP-09：引用折叠、附件抽屉、页内查找、打印预览与独立窗口 ----

    pub(crate) fn toggle_quote_expanded(&mut self, msg_id: u32, cx: &mut Context<Self>) {
        if !self
            .reader_session
            .expanded_quote_message_ids
            .remove(&msg_id)
        {
            self.reader_session
                .expanded_quote_message_ids
                .insert(msg_id);
        }
        cx.notify();
    }

    pub(crate) fn toggle_attachment_drawer(&mut self, cx: &mut Context<Self>) {
        self.reader_session.attachment_drawer_collapsed =
            !self.reader_session.attachment_drawer_collapsed;
        cx.notify();
    }

    pub(crate) fn toggle_attachment_drawer_view(&mut self, cx: &mut Context<Self>) {
        self.reader_session.attachment_drawer_list_view =
            !self.reader_session.attachment_drawer_list_view;
        cx.notify();
    }

    pub(crate) fn toggle_attachment_drawer_sort(&mut self, cx: &mut Context<Self>) {
        self.reader_session.attachment_drawer_sort_desc =
            !self.reader_session.attachment_drawer_sort_desc;
        cx.notify();
    }

    pub(crate) fn on_attachment_drawer_drag_move(
        &mut self,
        event: &DragMoveEvent<AttachmentDrawerDrag>,
        cx: &mut Context<Self>,
    ) {
        let pointer_y = event.event.position.y.as_f32();
        let bottom_y = event.bounds.bottom().as_f32();
        // 抽屉位于底部，总高度约为 bottom_y - pointer_y；减去标题与手柄高度（~48px）得到内容区高度。
        let body_h = (bottom_y - pointer_y - 48.0).clamp(DRAWER_MIN_HEIGHT, DRAWER_MAX_HEIGHT);
        if !self.reader_session.attachment_drawer_collapsed
            && (body_h - self.reader_session.attachment_drawer_height).abs() < 0.01
        {
            return;
        }
        self.reader_session.attachment_drawer_collapsed = false;
        self.reader_session.attachment_drawer_height = body_h;
        cx.notify();
    }

    pub(super) fn cache_attachment_thumb(&mut self, attachment_id: u32, image: Arc<Image>) {
        const MAX_ATTACHMENT_THUMBS: usize = 128;
        if self
            .reader_session
            .attachment_thumb_cache
            .contains_key(&attachment_id)
        {
            if let Some(pos) = self
                .reader_session
                .attachment_thumb_order
                .iter()
                .position(|&id| id == attachment_id)
            {
                self.reader_session.attachment_thumb_order.remove(pos);
            }
            self.reader_session
                .attachment_thumb_order
                .push_back(attachment_id);
            self.reader_session
                .attachment_thumb_cache
                .insert(attachment_id, image);
            return;
        }
        while self.reader_session.attachment_thumb_cache.len() >= MAX_ATTACHMENT_THUMBS {
            if let Some(evicted_id) = self.reader_session.attachment_thumb_order.pop_front() {
                self.reader_session
                    .attachment_thumb_cache
                    .remove(&evicted_id);
                self.reader_session
                    .attachment_thumb_requested
                    .remove(&evicted_id);
            } else {
                break;
            }
        }
        self.reader_session
            .attachment_thumb_order
            .push_back(attachment_id);
        self.reader_session
            .attachment_thumb_cache
            .insert(attachment_id, image);
    }

    pub(crate) fn ensure_attachment_thumbnail(
        &mut self,
        att_id: u32,
        mime_type: &str,
        downloaded: bool,
    ) {
        if self.demo_mode
            || !downloaded
            || attachment_drawer::image_format_for_mime(mime_type).is_none()
            || self
                .reader_session
                .attachment_thumb_cache
                .contains_key(&att_id)
            || !self
                .reader_session
                .attachment_thumb_requested
                .insert(att_id)
        {
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::FetchAttachmentBytes {
                attachment_id: att_id,
            });
        }
    }

    pub(crate) fn ask_strip_attachment(&mut self, att_id: u32, cx: &mut Context<Self>) {
        self.reader_session.pending_strip_attachment_id = Some(att_id);
        cx.notify();
    }

    pub(crate) fn cancel_strip_attachment(&mut self, cx: &mut Context<Self>) {
        self.reader_session.pending_strip_attachment_id = None;
        cx.notify();
    }

    pub(crate) fn confirm_strip_attachment(
        &mut self,
        account_id: u32,
        message_id: u32,
        attachment_id: u32,
        attachment_name: String,
        size_bytes: usize,
        cx: &mut Context<Self>,
    ) {
        self.reader_session.pending_strip_attachment_id = None;
        if self.demo_mode {
            self.reader_session.attachment_item_errors.insert(
                attachment_id,
                SharedString::from("演示模式下不支持修改服务器附件"),
            );
            cx.notify();
            return;
        }
        self.reader_session
            .attachment_item_errors
            .remove(&attachment_id);
        self.reader_session
            .stripping_attachment_ids
            .insert(attachment_id);
        if let Some(ref w) = self.worker {
            w.send(MailRequest::StripAttachment {
                account_id,
                message_id,
                attachment_id,
                attachment_name,
                size_bytes,
            });
        }
        cx.notify();
    }

    pub(crate) fn open_drawer_image_preview(
        &mut self,
        att_id: u32,
        filename: String,
        mime_type: String,
        cx: &mut Context<Self>,
    ) {
        let status =
            if self.demo_mode || attachment_drawer::image_format_for_mime(&mime_type).is_none() {
                DrawerImagePreviewStatus::Unsupported
            } else if let Some(cached) = self
                .reader_session
                .attachment_thumb_cache
                .get(&att_id)
                .cloned()
            {
                DrawerImagePreviewStatus::Loaded(cached)
            } else if self.worker.is_some() {
                self.ensure_attachment_thumbnail(att_id, &mime_type, true);
                DrawerImagePreviewStatus::Loading
            } else {
                DrawerImagePreviewStatus::Failed(SharedString::from("邮件后台线程不可用"))
            };
        self.reader_session.drawer_image_preview = Some(DrawerImagePreview {
            attachment_id: att_id,
            filename,
            mime_type,
            status,
        });
        cx.notify();
    }

    /// 重试当前灯箱图片的字节拉取（失败后恢复 Loading 并重新发请求）。
    pub(crate) fn retry_drawer_image_preview(&mut self, cx: &mut Context<Self>) {
        let Some((att_id, mime_type)) = self
            .reader_session
            .drawer_image_preview
            .as_ref()
            .map(|p| (p.attachment_id, p.mime_type.clone()))
        else {
            return;
        };
        if self.demo_mode || attachment_drawer::image_format_for_mime(&mime_type).is_none() {
            if let Some(preview) = self.reader_session.drawer_image_preview.as_mut() {
                preview.status = DrawerImagePreviewStatus::Unsupported;
            }
            cx.notify();
            return;
        }
        let cached = self
            .reader_session
            .attachment_thumb_cache
            .get(&att_id)
            .cloned();
        if let Some(image) = cached {
            if let Some(preview) = self.reader_session.drawer_image_preview.as_mut() {
                preview.status = DrawerImagePreviewStatus::Loaded(image);
            }
            cx.notify();
            return;
        }
        let Some(ref w) = self.worker else {
            if let Some(preview) = self.reader_session.drawer_image_preview.as_mut() {
                preview.status =
                    DrawerImagePreviewStatus::Failed(SharedString::from("邮件后台线程不可用"));
            }
            cx.notify();
            return;
        };
        if let Some(preview) = self.reader_session.drawer_image_preview.as_mut() {
            preview.status = DrawerImagePreviewStatus::Loading;
        }
        self.reader_session
            .attachment_thumb_requested
            .remove(&att_id);
        w.send(MailRequest::FetchAttachmentBytes {
            attachment_id: att_id,
        });
        cx.notify();
    }

    /// 当前阅读邮件中的所有可内联预览图片附件（保持抽屉展示顺序）。
    pub(crate) fn current_reader_image_attachments(&self) -> Vec<(u32, String, String)> {
        let Some(detail) = self.selected_message.as_ref() else {
            return Vec::new();
        };
        let mut result = Vec::new();
        if detail.thread_messages.len() > 1 {
            for tm in &detail.thread_messages {
                for att in &tm.attachments {
                    if attachment_drawer::image_format_for_mime(&att.mime_type).is_some() {
                        result.push((att.id, att.filename.clone(), att.mime_type.clone()));
                    }
                }
            }
        } else {
            for att in &detail.attachments {
                if attachment_drawer::image_format_for_mime(&att.mime_type).is_some() {
                    result.push((att.id, att.filename.clone(), att.mime_type.clone()));
                }
            }
        }
        result
    }

    /// 同邮件多图左右切换（循环）。
    pub(crate) fn step_drawer_image_preview(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(current_id) = self
            .reader_session
            .drawer_image_preview
            .as_ref()
            .map(|p| p.attachment_id)
        else {
            return;
        };
        let images = self.current_reader_image_attachments();
        if images.len() < 2 {
            return;
        }
        let Some(index) = images.iter().position(|(id, _, _)| *id == current_id) else {
            return;
        };
        let next = (index as isize + delta).rem_euclid(images.len() as isize) as usize;
        let (id, filename, mime_type) = images[next].clone();
        self.open_drawer_image_preview(id, filename, mime_type, cx);
    }

    /// 使用系统默认应用打开单个附件（落盘到临时文件后调用系统打开）。
    pub(crate) fn open_attachment_with_default_app(
        &mut self,
        att_id: u32,
        filename: &str,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            self.reader_session
                .attachment_item_errors
                .insert(att_id, SharedString::from("演示模式下不支持打开附件"));
            cx.notify();
            return;
        }
        self.reader_session.attachment_item_errors.remove(&att_id);
        let dest_path = pending_open_temp_path(att_id, filename);
        if let Some(ref g) = self.gallery {
            let path_for_gallery = dest_path.clone();
            g.update(cx, |state, _| {
                state.register_pending_save(path_for_gallery, att_id);
            });
        }
        self.reader_session
            .downloading_attachment_ids
            .insert(att_id);
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SaveAttachment {
                attachment_id: att_id,
                dest_path,
            });
        } else {
            self.reader_session
                .downloading_attachment_ids
                .remove(&att_id);
            self.reader_session
                .attachment_item_errors
                .insert(att_id, SharedString::from("邮件后台线程不可用"));
        }
        cx.notify();
    }

    pub(crate) fn close_drawer_image_preview(&mut self, cx: &mut Context<Self>) {
        self.reader_session.drawer_image_preview = None;
        cx.notify();
    }

    #[cfg(windows)]
    fn reader_find_uses_webview(&self) -> bool {
        let Some(detail) = self.selected_message.as_ref() else {
            return false;
        };
        if !crate::ui::reader::reader_webview_unobscured(self.mail_dir_switching) {
            return false;
        }
        if self
            .webview
            .reader_webview
            .as_ref()
            .is_some_and(|host| host.load_status().1 == crate::webview_host::BodyView::Native)
        {
            return false;
        }
        let prefer_plain = self.reader_session.reader_prefer_plain;
        if detail.thread_messages.len() > 1 {
            !prefer_plain
        } else {
            let tr_active_html = self.reader_translations.get(&detail.id).and_then(|st| {
                if st.show_translation {
                    if let crate::ui::translate::TranslateRunState::Done(ref t) = st.run {
                        return t.html.as_deref();
                    }
                }
                None
            });
            let html = tr_active_html.or(detail.body_html.as_deref());
            let body_pending = self.reader_session.pending_body_message_id == Some(detail.id);
            let raw_source = self
                .reader_session
                .raw_source_message_ids
                .contains(&detail.id);
            let collapsed = self
                .reader_session
                .collapsed_thread_cards
                .contains(&detail.id);
            crate::ui::reader::webview_eligible(
                html,
                body_pending,
                prefer_plain,
                raw_source,
                collapsed,
            )
        }
    }

    pub(crate) fn toggle_reader_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reader_session.reader_find_open = !self.reader_session.reader_find_open;
        if self.reader_session.reader_find_open {
            self.reader_session.reader_find_query = self
                .reader_session
                .reader_find_input
                .read(cx)
                .value()
                .to_string();
            self.reader_session
                .reader_find_input
                .update(cx, |s, cx| s.focus(window, cx));
            self.refresh_reader_find_highlights(cx);
        } else {
            self.reader_session.reader_find_query.clear();
            self.reader_session.reader_find_total_matches = 0;
            self.reader_session.reader_find_active_match = 0;
            for (_, state) in self.reader_session.reader_text_states.values() {
                state.update(cx, |s, cx| s.clear_range_highlights(cx));
            }
            #[cfg(windows)]
            if let Some(host) = self.webview.reader_webview.as_ref() {
                host.clear_find();
            }
        }
        cx.notify();
    }

    pub(crate) fn step_reader_find(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.reader_session.reader_find_total_matches == 0 {
            return;
        }
        let len = self.reader_session.reader_find_total_matches as isize;
        self.reader_session.reader_find_active_match =
            ((self.reader_session.reader_find_active_match as isize + delta).rem_euclid(len))
                as usize;
        #[cfg(windows)]
        if self.reader_find_uses_webview() {
            if let Some(host) = self.webview.reader_webview.as_ref() {
                host.step_find(delta);
            }
            cx.notify();
            return;
        }
        self.refresh_reader_find_highlights(cx);
    }

    pub(crate) fn retain_current_reader_text_states(&mut self) {
        let Some(detail) = self.selected_message.as_ref() else {
            self.reader_session.reader_text_states.clear();
            self.reader_session.reader_body_cache.clear();
            return;
        };
        self.reader_session.reader_text_states.retain(|id, _| {
            !self.reader_session.collapsed_thread_cards.contains(id)
                && (*id == detail.id
                    || detail
                        .thread_messages
                        .iter()
                        .any(|message| message.id == *id))
        });
        self.reader_session.reader_body_cache.retain(|id, _| {
            !self.reader_session.collapsed_thread_cards.contains(id)
                && (*id == detail.id
                    || detail
                        .thread_messages
                        .iter()
                        .any(|message| message.id == *id))
        });
    }

    pub(crate) fn refresh_reader_find_highlights(&mut self, cx: &mut Context<Self>) {
        #[cfg(windows)]
        if self.reader_find_uses_webview() {
            let query = self.reader_session.reader_find_query.trim().to_string();
            if query.is_empty() {
                self.reader_session.reader_find_total_matches = 0;
                self.reader_session.reader_find_active_match = 0;
                if let Some(host) = self.webview.reader_webview.as_ref() {
                    host.clear_find();
                }
            } else if let Some(host) = self.webview.reader_webview.as_ref() {
                host.set_find_query(&query, self.reader_session.reader_find_active_match);
            } else {
                self.reader_session.reader_find_total_matches = 0;
                self.reader_session.reader_find_active_match = 0;
            }
            cx.notify();
            return;
        }

        self.retain_current_reader_text_states();
        let mut ordered_ids: Vec<u32> = self
            .reader_session
            .reader_text_states
            .keys()
            .copied()
            .collect();
        ordered_ids.sort_unstable();
        let states: Vec<Entity<TextViewState>> = ordered_ids
            .into_iter()
            .filter_map(|id| {
                self.reader_session
                    .reader_text_states
                    .get(&id)
                    .map(|(_, state)| state.clone())
            })
            .collect();
        let (total, active) = crate::ui::reader_shared::apply_find_highlights(
            &self.reader_session.reader_find_query,
            self.reader_session.reader_find_active_match,
            &states,
            cx,
        );
        self.reader_session.reader_find_total_matches = total;
        self.reader_session.reader_find_active_match = active;
        cx.notify();
    }

    pub(crate) fn ensure_reader_text_state(
        &mut self,
        msg_id: u32,
        html: &str,
        cx: &mut Context<Self>,
    ) -> Entity<TextViewState> {
        if let Some((cached_html, state)) = self.reader_session.reader_text_states.get(&msg_id) {
            if cached_html == html {
                return state.clone();
            }
        }
        let state = cx.new(|cx| TextViewState::html(html, cx).selectable(true));
        self.reader_session
            .reader_text_states
            .insert(msg_id, (html.to_string(), state.clone()));
        if self.reader_session.reader_find_open
            && !self.reader_session.reader_find_query.trim().is_empty()
        {
            let entity = cx.entity();
            cx.defer(move |cx| {
                entity.update(cx, |this, cx| this.refresh_reader_find_highlights(cx))
            });
        }
        state
    }

    pub(crate) fn open_print_preview(&mut self, detail: MessageDetail, cx: &mut Context<Self>) {
        self.reader_session.print_preview_generation += 1;
        self.print_preview = Some(PrintPreviewState::new(detail));
        cx.notify();
    }

    pub(crate) fn close_print_preview(&mut self, cx: &mut Context<Self>) {
        self.reader_session.print_preview_generation += 1;
        self.print_preview = None;
        cx.notify();
    }

    pub(crate) fn export_print_preview_pdf(&mut self, cx: &mut Context<Self>) {
        let Some(ref mut pp) = self.print_preview else {
            return;
        };
        if pp.busy {
            return;
        }
        pp.begin_export_pdf();
        let default_name = format!(
            "{}.pdf",
            sanitize_filename(&pp.detail.subject)
                .chars()
                .take(48)
                .collect::<String>()
        );
        let state = pp.clone();
        let date_style = self.prefs.date_style.clone();
        let clock_style = self.prefs.clock_style.clone();
        let generation = self.reader_session.print_preview_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    rfd::FileDialog::new()
                        .add_filter("PDF 文件", &["pdf"])
                        .set_file_name(&default_name)
                        .save_file()
                        .map(|dest| {
                            print_preview::export_print_pdf(
                                &state,
                                &dest,
                                &date_style,
                                &clock_style,
                            )
                        })
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.reader_session.print_preview_generation != generation {
                    return;
                }
                if let Some(ref mut pp) = app.print_preview {
                    match result {
                        Some(Ok(msg)) => pp.mark_pdf_exported(msg),
                        Some(Err(err)) => pp.set_error(err),
                        None => pp.clear_feedback(),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn run_system_print(&mut self, cx: &mut Context<Self>) {
        let Some(ref mut pp) = self.print_preview else {
            return;
        };
        if pp.busy {
            return;
        }
        pp.begin_system_print();
        let state = pp.clone();
        let date_style = self.prefs.date_style.clone();
        let clock_style = self.prefs.clock_style.clone();
        let generation = self.reader_session.print_preview_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    print_preview::launch_system_print(&state, &date_style, &clock_style)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.reader_session.print_preview_generation != generation {
                    return;
                }
                if let Some(ref mut pp) = app.print_preview {
                    match result {
                        Ok(()) => pp.mark_system_print_opened(),
                        Err(err) => pp.set_error(err),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 右键「在独立窗口中打开」：仅单独弹出该邮件，不改变主窗口当前选中的邮件。
    pub(crate) fn open_message_in_window(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        unread: bool,
        folder_path: &str,
        cx: &mut Context<Self>,
    ) {
        if self.app_locked {
            return;
        }
        if let Some(&handle) = self.reader_session.popout_message_windows.get(&message_id) {
            let app_entity = cx.entity();
            let folder_path = folder_path.to_string();
            cx.defer(move |cx| {
                if app_entity.read(cx).app_locked {
                    return;
                }
                if handle
                    .update(cx, |_, window, _| window.activate_window())
                    .is_err()
                {
                    app_entity.update(cx, |app, cx| {
                        if app.app_locked {
                            return;
                        }
                        app.unregister_popout_message_window(message_id, Some(handle));
                        app.open_message_in_window(
                            account_id,
                            message_id,
                            uid,
                            unread,
                            &folder_path,
                            cx,
                        );
                    });
                }
            });
            return;
        }
        let mark_shown = unread && self.prefs.read_mark_mode == "shown";
        let mark_delay = unread && self.prefs.read_mark_mode == "delay";
        let is_collapsed_head = self.is_collapsed_thread_head(message_id);
        if self.demo_mode {
            if mark_shown {
                self.mark_message_seen_now(account_id, message_id, uid, folder_path);
            } else if mark_delay {
                self.schedule_delayed_read_mark(
                    self.reader_session.read_mark_generation,
                    account_id,
                    message_id,
                    uid,
                    folder_path.to_string(),
                    cx,
                );
            }
            if let Some(detail) = self.demo_message_detail(message_id) {
                self.pop_out_message_window(detail, cx);
            }
            cx.notify();
            return;
        }
        if self.is_selected_message_ready_for_popout(message_id) {
            if let Some(detail) = self.selected_message.clone() {
                if mark_shown {
                    self.mark_message_seen_now(account_id, message_id, uid, folder_path);
                    if is_collapsed_head {
                        self.mark_thread_same_folder_unread_seen(&detail);
                    }
                } else if mark_delay {
                    self.schedule_delayed_read_mark(
                        self.reader_session.read_mark_generation,
                        account_id,
                        message_id,
                        uid,
                        folder_path.to_string(),
                        cx,
                    );
                }
                self.pop_out_message_window(detail, cx);
            }
            return;
        }
        if mark_delay {
            self.schedule_delayed_read_mark(
                self.reader_session.read_mark_generation,
                account_id,
                message_id,
                uid,
                folder_path.to_string(),
                cx,
            );
        }
        self.reader_session
            .pending_popout_message_ids
            .insert(message_id);
        let folder_path_owned = folder_path.to_string();
        if self.mail_dir_switching || self.worker.is_none() {
            return;
        }
        self.spawn_cached_detail_lookup(message_id, cx, move |app, res, cx| {
            if app.app_locked {
                app.reader_session
                    .pending_popout_message_ids
                    .remove(&message_id);
                return;
            }
            if !app
                .reader_session
                .pending_popout_message_ids
                .contains(&message_id)
            {
                return;
            }
            if let Some((detail, true)) = res {
                app.reader_session
                    .pending_popout_message_ids
                    .remove(&message_id);
                if mark_shown {
                    app.mark_message_seen_now(account_id, message_id, uid, &folder_path_owned);
                    if is_collapsed_head {
                        app.mark_thread_same_folder_unread_seen(&detail);
                    }
                }
                app.pop_out_message_window(detail, cx);
                cx.notify();
                return;
            }
            if mark_shown {
                app.mark_message_seen_now(account_id, message_id, uid, &folder_path_owned);
                if is_collapsed_head {
                    if let Some((cached_meta, _)) = res {
                        app.mark_thread_same_folder_unread_seen(&cached_meta);
                    }
                }
            }
            if app.reader_session.pending_body_message_id != Some(message_id) {
                if let Some(ref w) = app.worker {
                    w.send(MailRequest::LoadMessageBody {
                        account_id,
                        message_id,
                    });
                }
            }
            cx.notify();
        });
        cx.notify();
    }

    /// 列表行双击：在主窗口选中并弹出独立窗口；若正文尚未拉取完成，等正文返回后再弹出完整窗。
    pub(crate) fn open_message_in_window_from_double_click(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        unread: bool,
        folder_path: &str,
        cx: &mut Context<Self>,
    ) {
        if self.app_locked {
            return;
        }
        if let Some(&handle) = self.reader_session.popout_message_windows.get(&message_id) {
            let app_entity = cx.entity();
            let folder_path = folder_path.to_string();
            cx.defer(move |cx| {
                if app_entity.read(cx).app_locked {
                    return;
                }
                if handle
                    .update(cx, |_, window, _| window.activate_window())
                    .is_err()
                {
                    app_entity.update(cx, |app, cx| {
                        if app.app_locked {
                            return;
                        }
                        app.unregister_popout_message_window(message_id, Some(handle));
                        app.open_message_in_window_from_double_click(
                            account_id,
                            message_id,
                            uid,
                            unread,
                            &folder_path,
                            cx,
                        );
                    });
                }
            });
            return;
        }
        if self.is_selected_message_ready_for_popout(message_id) {
            if let Some(detail) = self.selected_message.clone() {
                self.pop_out_message_window(detail, cx);
            }
            return;
        }
        self.reader_session
            .pending_popout_message_ids
            .insert(message_id);
        if self.reader_session.pending_body_message_id != Some(message_id) {
            self.select_message(account_id, message_id, uid, unread, folder_path, cx);
        }
        if self.is_selected_message_ready_for_popout(message_id) {
            self.reader_session
                .pending_popout_message_ids
                .remove(&message_id);
            if let Some(detail) = self.selected_message.clone() {
                self.pop_out_message_window(detail, cx);
            }
            return;
        }
        cx.notify();
    }

    pub(crate) fn pop_out_message_window(
        &mut self,
        detail: impl Into<Arc<MessageDetail>>,
        cx: &mut Context<Self>,
    ) {
        let detail = detail.into();
        if self.app_locked {
            return;
        }
        if let Some(&existing) = self.reader_session.popout_message_windows.get(&detail.id) {
            let app_entity = cx.entity();
            let msg_id = detail.id;
            cx.defer(move |cx| {
                if app_entity.read(cx).app_locked {
                    return;
                }
                if existing
                    .update(cx, |_, window, _| window.activate_window())
                    .is_err()
                {
                    app_entity.update(cx, |app, cx| {
                        if app.app_locked {
                            return;
                        }
                        app.unregister_popout_message_window(msg_id, Some(existing));
                        app.pop_out_message_window(detail, cx);
                    });
                }
            });
            return;
        }
        let msg_id = detail.id;
        let app_entity = cx.entity();
        let app_weak = app_entity.downgrade();
        let prefs = self.prefs.clone();
        // 第 10 项：独立阅读窗的工具栏要按当前邮件的未读状态渲染「已读 / 未读」。
        let detail_unread = self
            .find_list_summary(detail.id)
            .map(|m| m.unread)
            .unwrap_or_else(|| {
                detail
                    .thread_messages
                    .iter()
                    .find(|tm| tm.id == detail.id)
                    .map(|tm| tm.unread)
                    .unwrap_or(false)
            });
        let title = if detail.subject.trim().is_empty() {
            "邮件阅读".to_string()
        } else {
            detail.subject.clone()
        };
        let offset = popout_cascade_offset(self.reader_session.popout_message_windows.len());
        let mut centered = Bounds::centered(None, size(px(860.0), px(720.0)), cx);
        centered.origin.x += px(offset);
        centered.origin.y += px(offset);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(centered)),
            titlebar: Some(TitlebarOptions {
                title: Some(title.clone().into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            ..Default::default()
        };
        // 独立窗口首帧会读取主窗口状态，等当前更新释放主窗口实体后再打开。
        cx.defer(move |cx| {
            if app_entity.read(cx).app_locked {
                return;
            }
            if let Some(existing) = app_entity
                .read(cx)
                .reader_session
                .popout_message_windows
                .get(&msg_id)
                .copied()
            {
                if existing
                    .update(cx, |_, window, _| window.activate_window())
                    .is_ok()
                {
                    return;
                }
                app_entity.update(cx, |app, _| {
                    app.unregister_popout_message_window(msg_id, Some(existing));
                });
            }
            if let Ok((handle, _entity)) = gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title(&title);
                cx.new(|cx| MessageWindow::new(detail, detail_unread, app_weak, prefs, window, cx))
            }) {
                #[cfg(target_os = "windows")]
                crate::apply_window_icon();
                app_entity.update(cx, |app, cx| {
                    if app.app_locked {
                        cx.defer(move |cx| {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        });
                        return;
                    }
                    app.reader_session
                        .popout_message_windows
                        .insert(msg_id, handle);
                });
            }
        });
    }

    pub(crate) fn remote_images_allowed(&self, id: u32) -> bool {
        // 审计第 8 项：计费省流时抑制「全局放行远程图片」偏好——未主动请求的
        // 远程图片一律不加载，仅保留对单封邮件显式点「加载图片」的请求。
        if !background_task_allowed(
            self.prefs.metered_save_data,
            self.network_metered(),
            TaskSource::Background,
        ) {
            return self.reader_session.allowed_remote_image_ids.contains(&id);
        }
        self.prefs
            .allow_message_images(self.reader_session.allowed_remote_image_ids.contains(&id))
    }

    /// WP-05：按「系统 → 链接打开方式」偏好打开邮件内链接。`system` 走
    /// gpui 的系统 shell；指定浏览器时优先探测其安装路径并用其打开，
    /// 未安装时回退系统默认。
    /// 当前正文区的有效深色状态：优先遵循 `prefs.message_theme`，`"auto"` 时回落 `app.dark_mode`。
    pub(crate) fn effective_message_dark(&self) -> bool {
        match self.prefs.message_theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => self.dark_mode,
        }
    }

    pub(crate) fn toggle_message_bg_pick(&mut self, message_id: u32, cx: &mut Context<Self>) {
        let default_dark = self.effective_message_dark();
        let next = match self
            .reader_session
            .message_bg_picks
            .get(&message_id)
            .copied()
        {
            None => !default_dark,
            Some(picked_dark) => !picked_dark,
        };
        self.reader_session
            .message_bg_picks
            .insert(message_id, next);
        cx.notify();
    }

    pub(crate) fn set_thread_bg_pick(
        &mut self,
        message_ids: &[u32],
        dark: bool,
        cx: &mut Context<Self>,
    ) {
        for &id in message_ids {
            self.reader_session.message_bg_picks.insert(id, dark);
        }
        cx.notify();
    }

    /// 列表视图稳定键：统一视图用类别，账号文件夹用账号邮箱 + 远端完整路径
    /// （对齐 Linux `list_view_name`：改名后路径不变的文件夹仍持有自己的排序）。
    pub(crate) fn account_identities(&self, account_id: u32) -> Vec<String> {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(kitemail_mail_core::receipt::account_identities)
            .unwrap_or_default()
    }

    /// 发件人仿冒警告显示模型：三处阅读器（原生卡片 / WebView 会话卡片 /
    /// 独立阅读窗）共用。优先消费缓存的结构化 `SenderCheck`（抓取时随信头
    /// 计算落库）；旧缓存缺头为 `None` 时从已取得的信头现场计算，缺头
    /// 一律按「未核验」处理。`Suspicious` 级别横幅受 `show_spoof_banner`
    /// 控制，`Fail`（可信来源的认证失败）始终提示。
    pub(crate) fn spoof_warning(
        &self,
        account_id: u32,
        sender: &str,
        cached: Option<&kitemail_mail_core::verify::SenderCheck>,
        auth_results: Option<&str>,
    ) -> kitemail_mail_core::verify::SpoofWarning {
        use kitemail_mail_core::verify;
        let trusted = self.trusted_receiver_domains(account_id);
        let check = cached.cloned().unwrap_or_else(|| {
            verify::check_headers(
                &verify::SenderHeaders::from_parts(sender, None, None, auth_results),
                &trusted,
            )
        });
        verify::spoof_warning(&check, self.prefs.show_spoof_banner)
    }

    /// 账号收件域 + 已知收件服务商域名合并出的可信接收域列表。
    pub(super) fn trusted_receiver_domains(&self, account_id: u32) -> Vec<String> {
        use kitemail_mail_core::verify;
        let account_domains = self
            .accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(verify::account_receiver_domains)
            .unwrap_or_default();
        verify::trusted_receiver_domains(&account_domains)
    }

    /// 主窗当前详情里某封邮件的回执处理状态：外层 `None` 表示这封邮件不在当前详情中。
    ///
    /// 独立阅读窗没有自己的 worker 通道，靠它把 worker 写回的状态同步到本地卡片。
    pub(crate) fn receipt_answer_for(
        &self,
        message_id: u32,
    ) -> Option<Option<kitemail_mail_core::receipt::ReceiptAnswer>> {
        let detail = self.selected_message.as_ref()?;
        if detail.id == message_id {
            return Some(detail.receipt_answer);
        }
        detail
            .thread_messages
            .iter()
            .find(|m| m.id == message_id)
            .map(|m| m.receipt_answer)
    }

    /// 查验一封邮件的回执请求：卡片是否显示，以及是否需要自动发送。
    ///
    /// 原生阅读器卡片、WebView 会话卡片与独立阅读窗都调用这里，保证三处
    /// 的显示与自动发送判定完全一致；`card_visible` 表示该卡片此刻真的在屏幕上
    /// （折叠卡片、隐藏的阅读器传 `false`）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn receipt_card(
        &mut self,
        account_id: u32,
        message_id: u32,
        request: Option<&kitemail_mail_core::receipt::ReceiptRequest>,
        answer: Option<kitemail_mail_core::receipt::ReceiptAnswer>,
        folder_path: &str,
        sender: &str,
        to: &str,
        cc: &str,
        card_visible: bool,
    ) -> ReceiptCardState {
        use kitemail_mail_core::receipt;
        let policy = receipt::ReceiptPolicy::parse(&self.prefs.read_receipt_policy);
        let identities = self.account_identities(account_id);
        let (outgoing, junk) = receipt::folder_flags(folder_path);
        let key_pair = (account_id, message_id);
        let inflight = self.reader_session.receipt_inflight.contains(&key_pair);
        let auto_attempted = self
            .reader_session
            .receipt_auto_attempted
            .contains(&key_pair);
        let facts = receipt::ReceiptFacts {
            policy,
            answered: answer.is_some(),
            outgoing,
            junk,
            from_self: resolve_receipt_from_self(&identities, sender),
            card_visible,
            self_addressed: receipt::contains_identity(&format!("{to}, {cc}"), &identities),
            keyless: request.is_some_and(|r| r.message_id.trim().is_empty()),
        };
        let (state, should_auto) =
            resolve_receipt_card(inflight, auto_attempted, request, answer, facts);
        if should_auto {
            self.reader_session.receipt_auto_attempted.insert(key_pair);
            self.dispatch_read_receipt(account_id, message_id);
        }
        state
    }

    /// 派发一次自动回执投递（策略 `always` 且四个前提齐备时），并记为在途。
    pub(super) fn dispatch_read_receipt(&mut self, account_id: u32, message_id: u32) {
        if !self
            .reader_session
            .receipt_inflight
            .insert((account_id, message_id))
        {
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::AnswerReadReceipt {
                account_id,
                message_id,
                send: true,
                automatic: true,
            });
        } else {
            self.reader_session
                .receipt_inflight
                .remove(&(account_id, message_id));
        }
    }

    /// 回执卡片上的「发送回执 / 不发送 / 重试」点击入口。
    pub(crate) fn answer_read_receipt(
        &mut self,
        account_id: u32,
        message_id: u32,
        send: bool,
        automatic: bool,
        cx: &mut Context<Self>,
    ) {
        // 先记为在途：卡片立刻消失，重复渲染与连点都不会重复派发。
        if !self
            .reader_session
            .receipt_inflight
            .insert((account_id, message_id))
        {
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::AnswerReadReceipt {
                account_id,
                message_id,
                send,
                automatic,
            });
        } else {
            self.reader_session
                .receipt_inflight
                .remove(&(account_id, message_id));
            // 没有 worker 时「不发送」也要就地生效，避免卡片反复出现。
            if !send {
                if let Some(detail) = self
                    .selected_message
                    .as_mut()
                    .filter(|d| d.id == message_id)
                {
                    Arc::make_mut(detail).receipt_answer =
                        Some(kitemail_mail_core::receipt::ReceiptAnswer::Refused);
                }
            }
        }
        cx.notify();
    }

    /// 执行退订：one-click 句柄直接 POST（原版行为）；https 打开浏览器；
    /// mailto 交给系统处理（gpui open_url 走系统 shell，可唤起默认邮件客户端）。
    pub(crate) fn trigger_unsubscribe(
        &mut self,
        url: &str,
        one_click: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(parsed) = crate::webview_host::parse_external_url(url.trim()) else {
            self.push_toast(
                "unsubscribe",
                ToastKind::Error,
                "该退订地址不受支持（仅支持有效的 http/https/mailto）",
                None,
                cx,
            );
            cx.notify();
            return;
        };
        let clean_url = parsed.as_str();
        if one_click && parsed.scheme() == "https" {
            if self.demo_mode {
                self.push_toast(
                    "unsubscribe",
                    ToastKind::Info,
                    "演示模式：已模拟发送一键退订请求（不访问网络）",
                    None,
                    cx,
                );
                cx.notify();
                return;
            }
            if self.worker.is_some() {
                self.push_toast(
                    "unsubscribe",
                    ToastKind::Info,
                    "正在发送一键退订请求...",
                    None,
                    cx,
                );
                if let Some(ref w) = self.worker {
                    w.send(MailRequest::UnsubscribeOneClick {
                        url: clean_url.to_string(),
                    });
                }
            }
        } else if matches!(parsed.scheme(), "http" | "https") {
            self.push_toast(
                "unsubscribe",
                ToastKind::Info,
                "已在浏览器打开退订页面",
                None,
                cx,
            );
            self.open_link(clean_url, cx);
        } else if parsed.scheme() == "mailto" {
            // gpui open_url 经系统 shell 打开，mailto 唤起默认邮件客户端。
            self.push_toast(
                "unsubscribe",
                ToastKind::Info,
                "已调用系统邮件客户端发送退订邮件",
                None,
                cx,
            );
            cx.open_url(clean_url);
        }
        cx.notify();
    }

    /// F-1：会话内步进下一张 (`delta = 1`) / 上一张 (`delta = -1`) 卡片（单键 w / b）。
    ///
    /// 目标卡片已在当前会话中持有正文时，优先就地更新锚点并保留 `thread_messages`，
    /// 由阅读器通过脚本无刷新切换 `.km-current` 并 `scrollIntoView`；仅缺失正文时才走
    /// `select_message` 触发远端加载。单卡 / 空会话时无邻卡，no-op。
    pub(super) fn step_thread_card(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        let cards = &detail.thread_messages;
        let current_idx = cards.iter().position(|tm| tm.id == detail.id);
        let Some(next_idx) = next_adjacent_index(current_idx, cards.len(), delta) else {
            return;
        };
        let card = &cards[next_idx];
        // 卡片未读态优先取当前列表行；不在列表中则不触发已读标记（传 false）。
        let unread = self
            .current_page
            .items
            .iter()
            .find(|m| m.id == card.id)
            .map(|m| m.unread)
            .unwrap_or(false);
        let uid = if card.uid > 0 { card.uid } else { detail.uid };
        let folder_path = if card.folder_path.is_empty() {
            detail.folder_path.clone()
        } else {
            card.folder_path.clone()
        };
        if can_switch_thread_card_in_place(&detail, card.id, self.demo_mode) {
            self.close_sidebar_peek();
            self.right_mode = RightPaneMode::Reader;
            self.reader_session.pending_mark_thread_seen = None;
            self.reader_session.read_mark_generation =
                self.reader_session.read_mark_generation.wrapping_add(1);
            let gen = self.reader_session.read_mark_generation;

            let reader_hidden = self.reader_position == ReaderPosition::Hidden;
            let mark_mode = self.prefs.read_mark_mode.as_str();
            if unread && !reader_hidden && mark_mode == "shown" {
                self.mark_message_seen_now(detail.account_id, card.id, uid, &folder_path);
            } else if unread && !reader_hidden && mark_mode == "delay" {
                self.schedule_delayed_read_mark(
                    gen,
                    detail.account_id,
                    card.id,
                    uid,
                    folder_path,
                    cx,
                );
            }

            self.reader_session.collapsed_thread_cards.remove(&card.id);
            let mut next_detail = build_thread_card_detail(&detail, card);
            next_detail.thread_messages = detail.thread_messages.clone();
            self.reader_session.pending_body_message_id = None;
            self.reader_session.selected_message_is_placeholder = false;
            self.selected_message = Some(Arc::new(next_detail));
            self.bump_selected_detail_rev();
            cx.notify();
            return;
        }
        self.select_message(detail.account_id, card.id, uid, unread, &folder_path, cx);
    }

    // ---- 右栏渲染（阅读态 / 写信 / 账号管理 / 欢迎页由 ui:: 渲染）----

    /// L-2/L-6：Mail 内容区组装——专注模式与阅读器位置（Right / Below / Hidden）路由。
    ///
    /// - 专注模式：左栏与列表整体隐藏，右栏（阅读器 / 写信 / 欢迎页）占满。
    /// - Right：侧栏 | 列表（持久化宽度）| 右栏（左缘拖拽把手）。
    /// - Below：侧栏 | 垂直分割列（列表上，持久化高度；阅读器下占满，上缘把手）。
    /// - Hidden：侧栏 | 列表占满（无右栏、无右栏把手）。
    /// - 欢迎页（无账号）：侧栏 | 列表 | 欢迎页（只有侧栏把手）。
    pub(crate) fn reader_webview_bottom_clearance_px(&self) -> f32 {
        if self.uses_reserved_feedback_strip() {
            return toast::feedback_strip_height(self.prefs.ui_text_scale_percent);
        }
        if self.uses_list_pane_feedback() {
            return 0.0;
        }
        let has_send = self.active_send_toast_model().is_some();
        let visible = self.toast_hub.toasts.visible();
        let details: Vec<bool> = visible.iter().map(|t| t.detail.is_some()).collect();
        compute_overlay_webview_clearance(
            self.prefs.ui_text_scale_percent,
            !self.prefs.status_bar_top
                && (!self.toast_hub.status_line.is_empty() || self.update.downloading),
            has_send,
            &details,
        )
    }

    pub(super) fn render_mail_body(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        sidebar_el: Option<gpui_kit::AnyElement>,
    ) -> gpui_kit::AnyElement {
        // 审计第 9 项：专注模式的两处整栏隐藏与其余细项都读同一份有效状态。
        let eff = self.effective_state();
        if eff.sidebar.focused {
            let show_list = eff.list.visible;
            let list_el = show_list.then(|| message_list::render(self, window, cx));
            // 整栏与整个列表都隐藏时，侧栏主菜单一并消失：在非正文顶栏提供
            // 「退出专注」入口，避免放在正文区被 WebView2 子窗口遮挡。
            let both_hidden = !eff.sidebar.visible && !show_list;
            if both_hidden {
                let p = theme::current(cx);
                return h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(
                                h_flex()
                                    .h(px(32.0))
                                    .flex_shrink_0()
                                    .px_3()
                                    .gap_2()
                                    .items_center()
                                    .bg(p.sidebar)
                                    .border_b_1()
                                    .border_color(p.border)
                                    .child(
                                        div().text_xs().text_color(p.text_muted).child("专注模式"),
                                    )
                                    .child(window_controls::drag_spacer())
                                    .child(
                                        Button::new("focus-exit-floating")
                                            .outline()
                                            .compact()
                                            .icon(IconName::X)
                                            .label("退出专注")
                                            .tooltip("退出专注模式（Ctrl+Shift+F）")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_focus_mode(cx);
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .child(self.render_right_pane(window, cx)),
                            ),
                    )
                    .into_any_element();
            }
            return h_flex()
                .flex_1()
                .min_h_0()
                .relative()
                .children(sidebar_el)
                .when_some(list_el, |el, list| {
                    el.child(
                        div()
                            .w(px(self.list_session.list_width))
                            .h_full()
                            .flex_shrink_0()
                            .child(list),
                    )
                })
                .child(self.render_right_pane(window, cx))
                .into_any_element();
        }

        let list_el = message_list::render(self, window, cx);

        match self.right_mode {
            RightPaneMode::Welcome => h_flex()
                .flex_1()
                .min_h_0()
                .children(sidebar_el)
                .child(
                    div()
                        .w(px(self.list_session.list_width))
                        .h_full()
                        .flex_shrink_0()
                        .child(list_el),
                )
                .child(self.render_right_pane(window, cx))
                .into_any_element(),
            RightPaneMode::Compose | RightPaneMode::Reader => match self.reader_position {
                ReaderPosition::Right => h_flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar_el)
                    .child(
                        div()
                            .w(px(self.list_session.list_width))
                            .h_full()
                            .flex_shrink_0()
                            .child(list_el),
                    )
                    .child(self.render_mail_pane(window, cx))
                    .into_any_element(),
                ReaderPosition::Below => h_flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar_el)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(
                                div()
                                    .w_full()
                                    .h(px(self.list_session.list_below_height))
                                    .min_h(px(BELOW_LIST_MIN_HEIGHT))
                                    .flex_shrink_0()
                                    .child(list_el),
                            )
                            .child(self.render_mail_pane_below(window, cx)),
                    )
                    .into_any_element(),
                ReaderPosition::Hidden => h_flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar_el)
                    .child(div().flex_1().min_w_0().h_full().child(list_el))
                    .into_any_element(),
            },
        }
    }

    /// 右栏容器（阅读器 / 写信）：内容 + 左缘拖拽把手（列表与右栏之间，L-2）。
    pub(super) fn render_mail_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let inner = self.render_right_pane(window, cx);
        div()
            .relative()
            .flex_1()
            .min_w(px(READER_MIN_WIDTH))
            .h_full()
            .child(inner)
            .child(
                resize_handle::<ListDrag, ListDrag>("mail-pane-handle", Axis::Horizontal)
                    .inside(HandleEdge::Leading)
                    .on_drag(ListDrag, |_, _, _, cx| cx.new(|_| ListDrag)),
            )
            .into_any_element()
    }

    /// 右栏容器（阅读器在下方）：内容 + 上缘拖拽把手（列表与阅读器之间，L-6）。
    pub(super) fn render_mail_pane_below(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let inner = self.render_right_pane(window, cx);
        div()
            .relative()
            .flex_1()
            .w_full()
            .min_h(px(BELOW_PANE_MIN_HEIGHT))
            .child(inner)
            .child(
                resize_handle::<BelowDrag, BelowDrag>("mail-below-handle", Axis::Vertical)
                    .inside(HandleEdge::Leading)
                    .on_drag(BelowDrag, |_, _, _, cx| cx.new(|_| BelowDrag)),
            )
            .into_any_element()
    }

    pub(super) fn render_right_pane(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        match self.right_mode {
            RightPaneMode::Compose => {
                // WP-10-4：写信已弹出为独立窗口时，主窗口回到阅读器。
                if self.compose_detached {
                    return reader::render(self, window, cx);
                }
                // WP-10-4：内联上下分屏——写信面板贴顶（默认落点就在手边），
                // 原邮件留在下半部分可随时对照滚动，中间是 `.split-grab-pill` 拖拽手柄。
                if self.compose_session.compose_split && self.selected_message.is_some() {
                    let p = theme::current(cx);
                    // 窗口控制按钮画在上半部分写信面板的顶栏里。
                    let compose_el = self.render_compose_pane(window, cx, true, false);
                    let reader_el = reader::render_with_pane_top(self, window, cx, false);
                    return v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .bg(p.canvas)
                        .child(
                            div()
                                .relative()
                                .h(px(self.compose_session.compose_split_height))
                                .min_h(px(COMPOSE_SPLIT_MIN_HEIGHT))
                                .flex_shrink_0()
                                .child(compose_el)
                                .child(
                                    resize_handle::<ComposeSplitDrag, ComposeSplitDrag>(
                                        "compose-split-handle",
                                        Axis::Vertical,
                                    )
                                    .inside(HandleEdge::Trailing)
                                    .on_drag(ComposeSplitDrag, |_, _, _, cx| {
                                        cx.new(|_| ComposeSplitDrag)
                                    }),
                                ),
                        )
                        .child(div().flex_1().min_h_0().child(reader_el))
                        .on_drag_move(cx.listener(
                            |this, event: &DragMoveEvent<ComposeSplitDrag>, _, cx| {
                                this.on_compose_split_drag_move(event, cx);
                            },
                        ))
                        .into_any_element();
                }
                let pane_top = self.pane_at_window_top();
                self.render_compose_pane(window, cx, pane_top, false)
            }
            RightPaneMode::Welcome => welcome::render(self, window, cx),
            RightPaneMode::Reader => reader::render(self, window, cx),
        }
    }
}

pub(crate) fn build_thread_card_detail(
    detail: &MessageDetail,
    tm: &kitemail_mail_core::ThreadMessage,
) -> MessageDetail {
    let is_anchor = tm.id == detail.id;
    let card_subject = if tm.subject.trim().is_empty() {
        detail.subject.clone()
    } else {
        tm.subject.clone()
    };
    MessageDetail {
        id: tm.id,
        account_id: detail.account_id,
        folder_id: detail.folder_id,
        folder_path: if tm.folder_path.is_empty() {
            detail.folder_path.clone()
        } else {
            tm.folder_path.clone()
        },
        uid: if tm.uid > 0 { tm.uid } else { detail.uid },
        rfc_message_id: tm.rfc_message_id.clone(),
        sender: tm.sender.clone(),
        recipients: tm.recipients.clone(),
        cc: tm.cc.clone(),
        subject: card_subject,
        date_display: tm.date_display.clone(),
        date_ts: tm.date_ts,
        body_text: tm.body_text.clone(),
        body_html: tm.body_html.clone(),
        flagged: tm.flagged,
        attachments: tm.attachments.clone(),
        thread_messages: Vec::new(),
        unsubscribe_url: if is_anchor {
            detail.unsubscribe_url.clone()
        } else {
            None
        },
        unsubscribe_one_click: is_anchor && detail.unsubscribe_one_click,
        auth_results: if is_anchor {
            detail.auth_results.clone()
        } else {
            None
        },
        sender_check: if is_anchor {
            detail.sender_check.clone()
        } else {
            None
        },
        pgp_status: tm
            .pgp_status
            .clone()
            .or_else(|| is_anchor.then(|| detail.pgp_status.clone()).flatten()),
        invite: tm
            .invite
            .clone()
            .or_else(|| is_anchor.then(|| detail.invite.clone()).flatten()),
        receipt: tm.receipt.clone(),
        receipt_answer: tm.receipt_answer,
    }
}

pub(crate) fn message_is_encrypted(
    detail: &kitemail_mail_core::MessageDetail,
    msg_id: u32,
) -> bool {
    if detail.id == msg_id && detail.pgp_status.as_ref().is_some_and(|p| p.encrypted) {
        return true;
    }
    if let Some(tm) = detail.thread_messages.iter().find(|m| m.id == msg_id) {
        if tm.pgp_status.as_ref().is_some_and(|p| p.encrypted) {
            return true;
        }
        return tm.body_text.contains("-----BEGIN PGP MESSAGE-----");
    }
    detail.id == msg_id && detail.body_text.contains("-----BEGIN PGP MESSAGE-----")
}

/// 收集当前会话处于折叠态且排好序的卡片 ID 列表（供与单 WebView2 DOM 增量同步）。
pub(crate) fn sorted_thread_collapsed_ids(
    detail: &MessageDetail,
    collapsed: &HashSet<u32>,
) -> Vec<u32> {
    let mut ids: Vec<u32> = detail
        .thread_messages
        .iter()
        .map(|m| m.id)
        .filter(|id| collapsed.contains(id))
        .collect();
    ids.sort_unstable();
    ids
}

/// 计算多封会话打开时默认折叠的卡片 ID 集合：
/// - `"never"`: 全部展开；
/// - `"read"`: 折叠已读非当前、非最新的历史邮件；
/// - `"all_but_newest"`: 折叠除最新一封与当前选中封之外的全部邮件。
pub(super) fn compute_default_collapsed_cards(
    detail: &MessageDetail,
    thread_newest_first: bool,
    fold_mode: &str,
) -> HashSet<u32> {
    if fold_mode == "never" || detail.thread_messages.len() < 2 {
        return HashSet::new();
    }
    let newest_id = if thread_newest_first {
        detail.thread_messages.first().map(|m| m.id)
    } else {
        detail.thread_messages.last().map(|m| m.id)
    };
    detail
        .thread_messages
        .iter()
        .filter(|m| {
            let keep_open = m.id == detail.id || Some(m.id) == newest_id;
            if keep_open {
                return false;
            }
            if fold_mode == "read" {
                !m.unread
            } else {
                true
            }
        })
        .map(|m| m.id)
        .collect()
}

/// 仅当当前等待加载的正文属于目标邮件时，才清理 `pending_body_message_id`。
pub(super) fn clear_pending_body_if_matches(
    pending_body_message_id: &mut Option<u32>,
    msg_id: u32,
) {
    if *pending_body_message_id == Some(msg_id) {
        *pending_body_message_id = None;
    }
}

/// 判断邮件发件人是否为本账号任一身份（兼容 `显示名 <邮箱>` 与裸邮箱）。
pub(super) fn resolve_receipt_from_self(identities: &[String], sender: &str) -> bool {
    let (name, email) = split_sender(sender);
    let sender_addr = if email.is_empty() { name } else { email };
    let sender_addr = sender_addr.trim();
    !sender_addr.is_empty()
        && identities
            .iter()
            .any(|own| own.eq_ignore_ascii_case(sender_addr))
}

/// 清理 `%TEMP%\kitemail-invite-replies` 下超过 `max_age` 的历史 `.ics` 临时回复文件。
pub(super) fn cleanup_expired_invite_reply_files(
    dir: &std::path::Path,
    max_age: std::time::Duration,
    now: std::time::SystemTime,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_ics = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ics"));
        if !is_ics {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let ts = meta.modified().or_else(|_| meta.created()).ok();
        let expired = ts.is_some_and(|t| {
            now.duration_since(t)
                .map(|age| age >= max_age)
                .unwrap_or(false)
        });
        if expired {
            let _ = std::fs::remove_file(&path);
        }
    }
}

pub(crate) fn can_switch_thread_card_in_place(
    detail: &MessageDetail,
    target_id: u32,
    demo_mode: bool,
) -> bool {
    detail
        .thread_messages
        .iter()
        .find(|tm| tm.id == target_id)
        .is_some_and(|tm| demo_mode || !tm.body_text.is_empty() || tm.body_html.is_some())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reader_modal_occludes_from(
    pending_remove_account: bool,
    pending_empty_folder: bool,
    has_active_modal: bool,
    sidebar_peek_open: bool,
    has_print_preview: bool,
    has_drawer_image_preview: bool,
    has_pgp_passphrase_prompt: bool,
) -> bool {
    pending_remove_account
        || pending_empty_folder
        || has_active_modal
        || sidebar_peek_open
        || has_print_preview
        || has_drawer_image_preview
        || has_pgp_passphrase_prompt
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reader_webview_base_visible_from(
    in_mail_view: bool,
    has_selected_message: bool,
    in_reader_mode: bool,
    reader_visible_position: bool,
    no_pending_empty_folder: bool,
    no_pending_remove_account: bool,
    not_locked: bool,
    unobscured: bool,
) -> bool {
    in_mail_view
        && has_selected_message
        && in_reader_mode
        && reader_visible_position
        && no_pending_empty_folder
        && no_pending_remove_account
        && not_locked
        && unobscured
}

pub(crate) fn normalize_webview_find_result(total: usize, active: usize) -> (usize, usize) {
    if total == 0 || active >= total {
        (total, 0)
    } else {
        (total, active)
    }
}

/// 用系统默认应用打开临时附件的文件名前缀（原子保存回执据此识别临时文件并打开）。
const OPEN_TEMP_FILE_PREFIX: &str = "kitemail-open-";

/// 为「使用系统默认应用打开」构造临时落盘路径。
pub(crate) fn pending_open_temp_path(attachment_id: u32, filename: &str) -> std::path::PathBuf {
    let safe_name = std::path::Path::new(filename)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.replace(['/', '\\'], "_"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "attachment".to_string());
    std::env::temp_dir().join(format!(
        "{OPEN_TEMP_FILE_PREFIX}{attachment_id}-{safe_name}"
    ))
}

/// 从临时打开文件的路径中解析回附件 ID。
pub(crate) fn parse_pending_open_temp_id(path: &std::path::Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    let rest = name.strip_prefix(OPEN_TEMP_FILE_PREFIX)?;
    rest.split('-').next()?.parse::<u32>().ok()
}

/// 调用系统默认应用打开本地文件。
pub(crate) fn launch_file_with_default_app(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows::core::{w, HSTRING};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWDEFAULT;
        let path = HSTRING::from(path.as_os_str());
        let result = unsafe { ShellExecuteW(None, w!("open"), &path, None, None, SW_SHOWDEFAULT) };
        let code = result.0 as isize;
        if code > 32 {
            Ok(())
        } else {
            Err(format!("ShellExecuteW 返回 {code}"))
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "macos")]
        let mut cmd = std::process::Command::new("open");
        #[cfg(not(target_os = "macos"))]
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("启动系统默认应用失败：{e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        can_switch_thread_card_in_place, normalize_webview_find_result, parse_pending_open_temp_id,
        pending_open_temp_path, reader_modal_occludes_from, reader_webview_base_visible_from,
        resolve_receipt_from_self,
    };

    #[test]
    fn pending_open_temp_path_round_trips_attachment_id() {
        let path = pending_open_temp_path(42, "../../a\\b.png");
        assert_eq!(parse_pending_open_temp_id(&path), Some(42));
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("kitemail-open-42-"));
        assert!(!name.contains('/') && !name.contains('\\'));
        assert_eq!(
            parse_pending_open_temp_id(std::path::Path::new("C:/tmp/report.pdf")),
            None
        );
    }

    #[test]
    fn resolve_receipt_from_self_matches_display_name_and_bare_address() {
        let identities = vec![
            "me@example.com".to_string(),
            "alias@example.com".to_string(),
        ];
        assert!(resolve_receipt_from_self(
            &identities,
            "Me <me@example.com>"
        ));
        assert!(resolve_receipt_from_self(&identities, "ME@EXAMPLE.COM"));
        assert!(resolve_receipt_from_self(&identities, "me@example.com"));
        assert!(resolve_receipt_from_self(
            &identities,
            "My Alias <alias@example.com>"
        ));
        assert!(!resolve_receipt_from_self(
            &identities,
            "Other <other@example.com>"
        ));
        assert!(!resolve_receipt_from_self(
            &identities,
            "me@example.com <other@example.com>"
        ));
        assert!(!resolve_receipt_from_self(&identities, ""));
    }

    #[test]
    fn reader_webview_base_visible_does_not_degrade_for_find_and_normalizes_counts() {
        let unobscured = crate::ui::reader::reader_webview_unobscured(false);
        assert!(reader_webview_base_visible_from(
            true, true, true, true, true, true, true, unobscured
        ));
        assert!(!reader_webview_base_visible_from(
            true, true, true, true, true, true, false, unobscured
        ));
        assert!(!reader_webview_base_visible_from(
            true, true, true, false, true, true, true, unobscured
        ));

        assert_eq!(normalize_webview_find_result(0, 3), (0, 0));
        assert_eq!(normalize_webview_find_result(5, 2), (5, 2));
        assert_eq!(normalize_webview_find_result(5, 5), (5, 0));
    }

    #[test]
    fn modal_occlusion_covers_overlays_while_compose_split_keeps_webview() {
        assert!(!reader_modal_occludes_from(
            false, false, false, false, false, false, false
        ));
        for idx in 0..7 {
            let mut flags = [false; 7];
            flags[idx] = true;
            assert!(
                reader_modal_occludes_from(
                    flags[0], flags[1], flags[2], flags[3], flags[4], flags[5], flags[6],
                ),
                "overlay flag {idx} should trigger snapshot occlusion"
            );
        }
        // compose_split 不再使 reader_webview_unobscured 返回 false，保持裁剪显示。
        assert!(crate::ui::reader::reader_webview_unobscured(false));
        assert!(!crate::ui::reader::reader_webview_unobscured(true));
    }

    #[test]
    fn thread_card_in_place_switch_requires_loaded_body_or_demo() {
        use kitemail_mail_core::{MessageDetail, ThreadMessage};
        let msg1 = ThreadMessage {
            id: 1,
            uid: 1,
            folder_path: "INBOX".into(),
            rfc_message_id: "<1@test>".into(),
            sender: "a@test".into(),
            recipients: "b@test".into(),
            cc: String::new(),
            subject: "Sub".into(),
            date_display: "10:00".into(),
            date_ts: 100,
            body_text: "body 1".into(),
            body_html: None,
            body_loaded: true,
            unread: false,
            flagged: false,
            attachments: Vec::new(),
            receipt: None,
            receipt_answer: None,
            pgp_status: None,
            invite: None,
        };
        let mut msg2 = msg1.clone();
        msg2.id = 2;
        msg2.body_text.clear();
        msg2.body_html = None;

        let detail = MessageDetail {
            id: 1,
            account_id: 1,
            folder_id: 1,
            folder_path: "INBOX".into(),
            uid: 1,
            rfc_message_id: "<1@test>".into(),
            sender: "a@test".into(),
            recipients: "b@test".into(),
            cc: String::new(),
            subject: "Sub".into(),
            date_display: "10:00".into(),
            date_ts: 100,
            body_text: "body 1".into(),
            body_html: None,
            flagged: false,
            attachments: Vec::new(),
            thread_messages: vec![msg1, msg2],
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            sender_check: None,
            pgp_status: None,
            invite: None,
            receipt: None,
            receipt_answer: None,
        };

        assert!(can_switch_thread_card_in_place(&detail, 1, false));
        assert!(!can_switch_thread_card_in_place(&detail, 2, false));
        assert!(can_switch_thread_card_in_place(&detail, 2, true));
        assert!(!can_switch_thread_card_in_place(&detail, 999, true));

        let mut detail_html = detail.clone();
        detail_html.thread_messages[1].body_html = Some("<p>ok</p>".into());
        assert!(can_switch_thread_card_in_place(&detail_html, 2, false));
    }
}
