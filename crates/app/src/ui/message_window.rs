//! 独立邮件阅读窗口（Pop-out Window，WP-09，对齐 `src/ui/message_window.rs`）：
//! - 在独立 GPUI 窗口中查看单封邮件或会话；
//! - 复用 `cid:` 内联图、引用折叠（`⋯ 显示引用内容 (N 行)`）、`.link-preview` 悬停预览牌、
//!   页内查找（`Ctrl+F`）以及附件列表；
//! - 回复 / 回复全部 / 转发 / 星标操作通过 `WeakEntity<HylkiApp>` 回传主窗口执行。

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::Icon;
use gpui_kit::component::{h_flex, v_flex, Disableable, Selectable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyWindowHandle, AppContext, Context, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, WeakEntity, Window,
};
use kitemail_mail_core::config::{self, AppPreferences};
use kitemail_mail_core::{format_message_datetime, MessageDetail};

use crate::app::{
    split_sender, CloseOverlay, CloseSettingsWindow, FocusSearch, HylkiApp, PopoutReplyKind,
    ReceiptCardState, ReplyAllCurrent, ReplyCurrent, ZoomIn, ZoomOut, ZoomReset,
};
use crate::theme;
use crate::ui::preferences::PrefTab;
use crate::ui::reader_shared::{
    self, apply_find_highlights, build_toolbar_menu, render_attachment_chip, render_find_bar,
    render_invite_banner, render_pgp_status_banner, render_quote_section, render_receipt_card,
    render_remote_images_banner, render_spoof_banner, render_trust_badge, resolve_detected_invite,
    resolve_reader_body, trust_badge_info, CachedReaderBody, LinkPreviewTooltip, ReaderBodyInput,
    ToolbarMenuOpenHandler, WebViewController,
};
use crate::ui::toast::{self, ToastAction, ToastActionKind, ToastKind, WindowToastQueue};
use crate::ui::{
    avatar, print_preview, reader, reader_toolbar, translate as ui_translate, window_controls,
};
use crate::webview_host::{
    build_body_document, supports_document, BodyView, DocumentAppearance, WebViewHost,
};
use kitemail_mail_core::translate::{self, EngineKind, TranslateConfig};
use kitemail_mail_core::verify::SpoofWarning;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PopoutMenuSource {
    Toolbar(config::ToolbarItem),
    Overflow,
}

pub(crate) struct MessageWindow {
    detail: Arc<MessageDetail>,
    app_entity: WeakEntity<HylkiApp>,
    prefs: AppPreferences,
    /// 当前邮件的未读状态（工具栏「已读 / 未读」按钮与标签联动）。
    unread: bool,
    prefer_plain: bool,
    show_recipients_override: bool,
    expanded_quote_ids: HashSet<u32>,
    find_open: bool,
    find_input: Entity<InputState>,
    find_query: String,
    find_active_match: usize,
    find_total_matches: usize,
    text_states: HashMap<u32, (String, Entity<TextViewState>)>,
    cached_body: Option<CachedReaderBody>,
    focus_handle: FocusHandle,
    window_handle: AnyWindowHandle,
    webview: WebViewController,
    /// 已读回执卡片状态（与主阅读器共用 `HylkiApp::receipt_card` 判定）。
    receipt_card: ReceiptCardState,
    /// 发件人仿冒警告显示模型（与主阅读器共用 `HylkiApp::spoof_warning` 判定）。
    spoof: SpoofWarning,
    toasts: WindowToastQueue,
    last_rem_scale: u32,
    translation: Option<ui_translate::ReaderTranslationState>,
    translation_generation: u64,
    webview_translation_sig: Option<(u64, bool, bool)>,
    open_menus: HashSet<PopoutMenuSource>,
}

impl MessageWindow {
    fn observe_webview(&mut self, host: &Rc<WebViewHost>, cx: &mut Context<Self>) {
        let (tx, mut rx) = futures::channel::mpsc::channel::<()>(16);
        host.set_notifier(tx);
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            let mut previous = None;
            while rx.next().await.is_some() {
                if this
                    .update(cx, |this, cx| {
                        let (links, actions) = {
                            let Some(host) = this.webview.host.as_ref() else {
                                return;
                            };
                            let status = Some((host.load_status(), host.popup_settled()));
                            if status != previous {
                                previous = status;
                                cx.notify();
                            }
                            (host.take_links(), host.take_actions())
                        };
                        if !this.prefer_plain && !this.find_open {
                            for link in links {
                                let _ = this
                                    .app_entity
                                    .update(cx, |app, cx| app.open_mail_link(&link, cx));
                            }
                        }
                        for action in actions {
                            if let crate::webview_host::WebViewAction::CopySelection(text) = action
                            {
                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                                this.push_toast(
                                    "clipboard-copy",
                                    ToastKind::Success,
                                    "已复制邮件正文到剪贴板",
                                    None,
                                    cx,
                                );
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn new(
        detail: Arc<MessageDetail>,
        unread: bool,
        app_entity: WeakEntity<HylkiApp>,
        prefs: AppPreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_scale = config::clamp_ui_text_scale(prefs.ui_text_scale_percent);
        window.set_rem_size(px(16.0 * initial_scale as f32 / 100.0));
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let window_handle = window.window_handle();

        let msg_id = detail.id;
        // 发件人仿冒警告：与主阅读器共用同一判定（Suspicious 受开关控制）。
        let spoof = app_entity
            .update(cx, |app, _| {
                app.spoof_warning(
                    detail.account_id,
                    &detail.sender,
                    detail.sender_check.as_ref(),
                    detail.auth_results.as_deref(),
                )
            })
            .unwrap_or_else(|_| SpoofWarning::unverified());
        // 独立阅读窗本身就把卡片摆在屏幕上：满足 always 时在此自动发送。
        let receipt_card = app_entity
            .update(cx, |app, _| {
                app.receipt_card(
                    detail.account_id,
                    detail.id,
                    detail.receipt.as_ref(),
                    detail.receipt_answer,
                    &detail.folder_path,
                    &detail.sender,
                    &detail.recipients,
                    &detail.cc,
                    true,
                )
            })
            .unwrap_or_default();
        let app_for_close = app_entity.clone();
        let this_handle = window.window_handle();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = app_for_close.update(cx, |app, _| {
                app.unregister_popout_message_window(msg_id, Some(this_handle));
            });
            true
        });

        let find_input = cx.new(|cx| InputState::new(window, cx).placeholder("在邮件中查找..."));
        cx.subscribe(
            &find_input,
            |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    this.find_query = input.read(cx).value().to_string();
                    this.find_active_match = 0;
                    this.refresh_find_highlights(cx);
                }
                InputEvent::PressEnter { secondary, shift } => {
                    this.step_find_match(if *secondary || *shift { -1 } else { 1 }, cx);
                }
                _ => {}
            },
        )
        .detach();

        cx.observe_global::<theme::HylkiThemeState>(|_, cx| cx.notify())
            .detach();
        let mut avatar_rx = avatar::subscribe_avatar_updates();
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while avatar_rx.next().await.is_some() {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(60))
                    .await;
                while avatar_rx.try_recv().is_ok() {}
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        if let Some(app) = app_entity.upgrade() {
            cx.observe(&app, |this, app, cx| {
                let message_id = this.detail.id;
                let (
                    remote_changed,
                    prefs_changed,
                    receipt_policy_changed,
                    dark_changed,
                    answer_changed,
                    sync_patch,
                ) = {
                    let app_ref = app.read(cx);
                    let remote_changed = this.webview.appearance.is_some_and(|(_, allowed)| {
                        app_ref.remote_images_allowed(this.detail.id) != allowed
                    });
                    let next_prefs = &app_ref.prefs;
                    let receipt_policy_changed =
                        this.prefs.read_receipt_policy != next_prefs.read_receipt_policy;
                    let prefs_changed = popout_prefs_changed(&this.prefs, next_prefs);
                    let default_mode_changed =
                        this.prefs.reader_default_mode != next_prefs.reader_default_mode;
                    let dark_changed = this.webview.appearance.is_some_and(|(appearance, _)| {
                        let forced_dark = match next_prefs.message_theme.as_str() {
                            "light" => Some(false),
                            "dark" => Some(true),
                            _ => None,
                        };
                        forced_dark.unwrap_or(app_ref.dark_mode) != appearance.dark
                    });
                    // 回执的处理结果由主窗从 worker 写回，这里据此重算卡片。
                    let answer_changed = app_ref
                        .receipt_answer_for(message_id)
                        .is_some_and(|answer| answer != this.detail.receipt_answer);
                    let sync_patch = app_ref.popout_sync_state(message_id);
                    if prefs_changed {
                        this.prefs = next_prefs.clone();
                        if default_mode_changed {
                            this.prefer_plain = apply_default_mode_change(
                                this.prefer_plain,
                                &next_prefs.reader_default_mode,
                            );
                        }
                    }
                    (
                        remote_changed,
                        prefs_changed,
                        receipt_policy_changed,
                        dark_changed,
                        answer_changed,
                        sync_patch,
                    )
                };
                if sync_patch.deleted {
                    let handle = this.window_handle;
                    let _ = this.app_entity.update(cx, |app, _| {
                        app.unregister_popout_message_window(message_id, Some(handle));
                    });
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    });
                    return;
                }
                let mut state_synced = false;
                if let Some(flagged) = sync_patch.flagged {
                    if this.detail.flagged != flagged {
                        Arc::make_mut(&mut this.detail).flagged = flagged;
                        state_synced = true;
                    }
                }
                if let Some(unread) = sync_patch.unread {
                    if this.unread != unread {
                        this.unread = unread;
                        state_synced = true;
                    }
                }
                if let Some(folder_path) = sync_patch.folder_path {
                    if this.detail.folder_path != folder_path {
                        Arc::make_mut(&mut this.detail).folder_path = folder_path;
                        state_synced = true;
                    }
                }
                if let Some(updated) = sync_patch.updated_detail {
                    if !Arc::ptr_eq(&this.detail, &updated) {
                        this.detail = updated;
                        this.cached_body = None;
                        this.webview.appearance = None;
                        this.text_states.clear();
                        state_synced = true;
                    }
                }
                let mut receipt_card_refreshed = false;
                if answer_changed {
                    // 先读回最新的处理状态，再按它重算卡片（失败时出现「重试」）。
                    let answer = this
                        .app_entity
                        .update(cx, |app, _| app.receipt_answer_for(message_id))
                        .ok()
                        .flatten();
                    if let Some(answer) = answer {
                        Arc::make_mut(&mut this.detail).receipt_answer = answer;
                        receipt_card_refreshed = true;
                    }
                }
                if receipt_card_refreshed || receipt_policy_changed {
                    let account_id = this.detail.account_id;
                    let request = this.detail.receipt.clone();
                    let answer = this.detail.receipt_answer;
                    let folder_path = this.detail.folder_path.clone();
                    let sender = this.detail.sender.clone();
                    let to = this.detail.recipients.clone();
                    let cc = this.detail.cc.clone();
                    let state = this.app_entity.update(cx, |app, _| {
                        app.receipt_card(
                            account_id,
                            message_id,
                            request.as_ref(),
                            answer,
                            &folder_path,
                            &sender,
                            &to,
                            &cc,
                            true,
                        )
                    });
                    this.receipt_card = state.unwrap_or_default();
                    cx.notify();
                }
                if prefs_changed {
                    // 开关 / 判定输入变化时按新偏好重算仿冒警告显示模型。
                    let account_id = this.detail.account_id;
                    let sender = this.detail.sender.clone();
                    let sender_check = this.detail.sender_check.clone();
                    let auth_results = this.detail.auth_results.clone();
                    if let Ok(spoof) = this.app_entity.update(cx, |app, _| {
                        app.spoof_warning(
                            account_id,
                            &sender,
                            sender_check.as_ref(),
                            auth_results.as_deref(),
                        )
                    }) {
                        this.spoof = spoof;
                    }
                }
                if remote_changed || prefs_changed || dark_changed || state_synced {
                    cx.notify();
                }
            })
            .detach();
        }

        let remembered_prefer_plain = app_entity
            .upgrade()
            .is_some_and(|app| app.read(cx).reader_session.reader_prefer_plain);
        let initial_prefer_plain =
            resolve_initial_prefer_plain(&prefs.reader_default_mode, remembered_prefer_plain);
        Self {
            detail,
            app_entity,
            prefs,
            unread,
            prefer_plain: initial_prefer_plain,
            show_recipients_override: false,
            expanded_quote_ids: HashSet::new(),
            find_open: false,
            find_input,
            find_query: String::new(),
            find_active_match: 0,
            find_total_matches: 0,
            text_states: HashMap::new(),
            cached_body: None,
            focus_handle,
            window_handle,
            webview: WebViewController::default(),
            receipt_card,
            spoof,
            toasts: WindowToastQueue::default(),
            last_rem_scale: initial_scale,
            translation: None,
            translation_generation: 0,
            webview_translation_sig: None,
            open_menus: HashSet::new(),
        }
    }

    fn is_encrypted(&self) -> bool {
        self.detail.pgp_status.as_ref().is_some_and(|p| p.encrypted)
            || self
                .detail
                .body_text
                .contains("-----BEGIN PGP MESSAGE-----")
    }

    fn request_translation(&mut self, manual: bool, cx: &mut Context<Self>) {
        let encrypted = self.is_encrypted();
        let text_present = self
            .detail
            .body_html
            .as_deref()
            .is_some_and(|h| !h.trim().is_empty())
            || !self.detail.body_text.trim().is_empty();
        let cfg = TranslateConfig::from_prefs(&self.prefs);
        match translate::decide_config(
            &cfg,
            translate::Surface::Reader,
            manual,
            None,
            encrypted,
            None,
            text_present,
        ) {
            translate::Decision::Blocked(reason) => {
                self.push_toast(
                    "popout-translate-blocked",
                    ToastKind::Warning,
                    reason.message(),
                    None,
                    cx,
                );
            }
            translate::Decision::Plan(plan) => {
                self.translation_generation = self.translation_generation.wrapping_add(1);
                let generation = self.translation_generation;
                let msg_id = self.detail.id;
                let body_html = self.detail.body_html.clone();
                let body_text = self.detail.body_text.clone();
                let subject = self.detail.subject.clone();
                let rfc_id = self.detail.rfc_message_id.clone();
                let cache_scope = if rfc_id.trim().is_empty() {
                    format!("{}:{msg_id}", self.detail.account_id)
                } else {
                    format!("{}:{msg_id}:{rfc_id}", self.detail.account_id)
                };
                self.translation = Some(ui_translate::ReaderTranslationState {
                    msg_id,
                    generation,
                    run: ui_translate::TranslateRunState::Loading,
                    show_translation: true,
                });
                self.cached_body = None;
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            translate::translate_message_in_place(
                                &plan,
                                body_html.as_deref(),
                                &body_text,
                                &subject,
                                Some(&cache_scope),
                            )
                        })
                        .await;
                    let _ = this.update(cx, |win, cx| {
                        let Some(st) = win.translation.as_mut() else {
                            return;
                        };
                        if st.generation != generation {
                            return;
                        }
                        let failure = match result {
                            Ok(msg) => {
                                st.run = ui_translate::TranslateRunState::Done(msg);
                                None
                            }
                            Err(err) => {
                                let message = format!("翻译失败：{err}");
                                st.run = ui_translate::TranslateRunState::Failed(err);
                                Some(message)
                            }
                        };
                        win.cached_body = None;
                        cx.notify();
                        if let Some(message) = failure {
                            win.push_toast(
                                "popout-translate-failed",
                                ToastKind::Error,
                                message,
                                None,
                                cx,
                            );
                        }
                    });
                })
                .detach();
                cx.notify();
            }
        }
    }

    fn toggle_translation_visibility(&mut self, cx: &mut Context<Self>) {
        if let Some(st) = self.translation.as_mut() {
            st.show_translation = !st.show_translation;
            self.cached_body = None;
            cx.notify();
        }
    }

    fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let msg_id = self.detail.id;
        let handle = window.window_handle();
        let _ = self.app_entity.update(cx, |app, _| {
            app.unregister_popout_message_window(msg_id, Some(handle));
        });
        window.remove_window();
    }

    fn set_popup_open(&mut self, open: bool) {
        let base_visible = !self.prefer_plain && !self.find_open;
        self.webview.set_popup_open(open, base_visible);
    }

    fn set_menu_open(&mut self, source: PopoutMenuSource, open: bool) {
        update_menu_sources(&mut self.open_menus, source, open);
        self.set_popup_open(!self.open_menus.is_empty());
    }

    fn prune_stale_menus(&mut self, folded: bool) {
        if prune_menu_sources(&mut self.open_menus, folded) {
            self.set_popup_open(!self.open_menus.is_empty());
        }
    }

    fn push_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        self.toasts.push_transient(key, kind, message, action);
        if let Some(deadline) = self.toasts.next_expiry() {
            let wait = deadline.saturating_duration_since(std::time::Instant::now());
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |win, cx| {
                    if win.toasts.prune_expired(std::time::Instant::now()) {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// 工具栏「回复 / 全部回复 / 转发」：交给主窗写信，成功后保留本窗方便对照原文。
    fn compose_from_here(&mut self, kind: PopoutReplyKind, cx: &mut Context<Self>) {
        let d = self.detail.clone();
        let started = self
            .app_entity
            .update(cx, |app, cx| {
                app.start_popout_compose_from_message(d, kind, cx)
            })
            .unwrap_or(false);
        if !started {
            self.push_toast(
                "popout-compose-busy",
                ToastKind::Warning,
                "当前已有正在编辑的邮件，请先完成或保存后再回复",
                Some(ToastAction {
                    label: "回到当前草稿".into(),
                    primary: true,
                    kind: ToastActionKind::FocusActiveCompose,
                }),
                cx,
            );
        }
    }

    /// 第 10 项：工具栏按钮的统一分发（按 `ToolbarItem` 落到与主阅读器相同的动作，
    /// 作用于本窗当前邮件）。归档 / 删除 / 标垃圾完成后关闭本窗。
    fn run_toolbar_item(
        &mut self,
        item: config::ToolbarItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use config::ToolbarItem as T;
        let d = self.detail.clone();
        match item {
            T::Reply => self.compose_from_here(PopoutReplyKind::Reply, cx),
            T::ReplyAll => self.compose_from_here(PopoutReplyKind::ReplyAll, cx),
            T::Forward => self.compose_from_here(PopoutReplyKind::Forward, cx),
            T::Star => {
                let flagged = !self.detail.flagged;
                Arc::make_mut(&mut self.detail).flagged = flagged;
                let d = self.detail.clone();
                let _ = self
                    .app_entity
                    .update(cx, |app, cx| app.toggle_flagged(&d, cx));
                cx.notify();
            }
            T::ReadUnread => {
                let seen = self.unread;
                self.unread = !seen;
                let _ = self
                    .app_entity
                    .update(cx, |app, cx| app.set_seen_for_message(&d, seen, cx));
                cx.notify();
            }
            T::Archive => {
                let _ = self.app_entity.update(cx, |app, cx| {
                    app.archive_message(d.account_id, d.id, cx);
                });
            }
            T::Delete => {
                let _ = self.app_entity.update(cx, |app, cx| {
                    app.delete_message(d.account_id, d.id, cx);
                });
            }
            T::Spam => {
                let _ = self.app_entity.update(cx, |app, cx| {
                    app.mark_spam_message(d.account_id, d.id, cx);
                });
            }
            // 「移动到」「标签」「稍后处理」均由工具栏子菜单处理。
            T::MoveTo | T::Tags | T::Snooze => {}
            T::Find => self.toggle_find(window, cx),
            T::Print => {
                let pp = print_preview::PrintPreviewState::new((*d).clone());
                let date_style = self.prefs.date_style.clone();
                let clock_style = self.prefs.clock_style.clone();
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            print_preview::launch_system_print(&pp, &date_style, &clock_style)
                        })
                        .await;
                    if let Err(err) = result {
                        let _ = this.update(cx, |win, cx| {
                            win.push_toast(
                                "popout-print-error",
                                ToastKind::Error,
                                format!("打印失败：{err}"),
                                None,
                                cx,
                            );
                        });
                    }
                })
                .detach();
            }
        }
        if should_close_popout_after_toolbar_action(item) {
            self.close_window(window, cx);
        }
    }

    fn toggle_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find_open = !self.find_open;
        if self.find_open {
            self.find_input
                .update(cx, |s, cx| s.focus_handle(cx).focus(window, cx));
            self.refresh_find_highlights(cx);
        } else {
            self.find_query.clear();
            self.find_total_matches = 0;
            self.find_active_match = 0;
            for (_, state) in self.text_states.values() {
                state.update(cx, |s, cx| s.clear_range_highlights(cx));
            }
        }
        cx.notify();
    }

    fn step_find_match(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.find_total_matches == 0 {
            return;
        }
        let len = self.find_total_matches as isize;
        self.find_active_match =
            ((self.find_active_match as isize + delta).rem_euclid(len)) as usize;
        self.refresh_find_highlights(cx);
    }

    fn refresh_find_highlights(&mut self, cx: &mut Context<Self>) {
        let states: Vec<Entity<TextViewState>> = self
            .text_states
            .values()
            .map(|(_, state)| state.clone())
            .collect();
        let (total, active) =
            apply_find_highlights(&self.find_query, self.find_active_match, &states, cx);
        self.find_total_matches = total;
        self.find_active_match = active;
        cx.notify();
    }

    fn ensure_text_state(
        &mut self,
        msg_id: u32,
        html: &str,
        cx: &mut Context<Self>,
    ) -> Entity<TextViewState> {
        if let Some((cached_html, state)) = self.text_states.get(&msg_id) {
            if cached_html == html {
                return state.clone();
            }
        }
        let state = cx.new(|cx| TextViewState::html(html, cx).selectable(true));
        self.text_states
            .insert(msg_id, (html.to_string(), state.clone()));
        state
    }
}

impl Render for MessageWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scale_percent = config::clamp_ui_text_scale(self.prefs.ui_text_scale_percent);
        if self.last_rem_scale != scale_percent {
            window.set_rem_size(px(16.0 * scale_percent as f32 / 100.0));
            self.last_rem_scale = scale_percent;
        }
        let p = theme::current(cx);
        let (canvas, border, muted_fg) = (p.canvas, p.border, p.text_muted);
        let d = self.detail.clone();
        let formatted_date = format_message_datetime(
            d.date_ts,
            &d.date_display,
            &self.prefs.date_style,
            &self.prefs.clock_style,
        );
        let (sender_name, sender_email) = split_sender(&d.sender);
        let display_name = if sender_name.is_empty() {
            d.sender.clone()
        } else {
            sender_name
        };

        let allow_remote = self
            .app_entity
            .upgrade()
            .is_some_and(|app| app.read(cx).remote_images_allowed(d.id));
        let app_for_link = self.app_entity.clone();
        let app_for_quote_link = self.app_entity.clone();
        let app_dark = self
            .app_entity
            .upgrade()
            .is_some_and(|app| app.read(cx).dark_mode);
        let forced_dark = match self.prefs.message_theme.as_str() {
            "light" => Some(false),
            "dark" => Some(true),
            _ => None,
        };
        let dark = forced_dark.unwrap_or(app_dark);
        let (background, foreground) = theme::reader_body_colors(dark);
        let body_muted = foreground.opacity(0.75);
        let zoom_percent = config::clamp_reader_zoom(self.prefs.reader_zoom_percent);
        let (body_font_px, quote_font_px) = scaled_native_font_sizes(zoom_percent);
        let appearance = DocumentAppearance {
            dark,
            zoom_percent,
            ui_text_scale_percent: scale_percent,
            background,
            foreground,
        };
        let encrypted = self.is_encrypted();
        let tr_engine = EngineKind::from_config(&self.prefs.translation_engine);
        let tr_menu_label = if encrypted {
            None
        } else {
            ui_translate::card_menu_translation_label(
                self.translation.as_ref(),
                tr_engine.is_some(),
            )
        };
        let tr_is_toggle = matches!(
            self.translation.as_ref(),
            Some(st) if matches!(st.run, ui_translate::TranslateRunState::Done(_))
        );
        let (eff_body_text, eff_body_html): (&str, Option<&str>) = match self.translation.as_ref() {
            Some(st) if st.show_translation => match &st.run {
                ui_translate::TranslateRunState::Done(t) => (
                    t.plain_text.as_str(),
                    t.html.as_deref().or(d.body_html.as_deref()),
                ),
                _ => (&d.body_text, d.body_html.as_deref()),
            },
            _ => (&d.body_text, d.body_html.as_deref()),
        };
        let shown_subject = match self.translation.as_ref() {
            Some(st) if st.show_translation => match &st.run {
                ui_translate::TranslateRunState::Done(t) => t
                    .subject
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&d.subject),
                _ => &d.subject,
            },
            _ => &d.subject,
        }
        .to_string();
        let tr_sig = self.translation.as_ref().map(|st| {
            (
                st.generation,
                matches!(st.run, ui_translate::TranslateRunState::Done(_)),
                st.show_translation,
            )
        });

        let settings = Some((appearance, allow_remote));
        let mut load_scheduled = false;
        if self.webview.appearance != settings || self.webview_translation_sig != tr_sig {
            self.webview.appearance = settings;
            self.webview_translation_sig = tr_sig;
            if let Some(html) = eff_body_html.filter(|html| supports_document(html)) {
                let document = build_body_document(html, appearance);
                load_scheduled = true;
                cx.defer_in(window, move |this, window, cx| {
                    let current_tr_sig = this.translation.as_ref().map(|st| {
                        (
                            st.generation,
                            matches!(st.run, ui_translate::TranslateRunState::Done(_)),
                            st.show_translation,
                        )
                    });
                    if this.webview.appearance != settings || current_tr_sig != tr_sig {
                        return;
                    }
                    if this
                        .webview
                        .host
                        .as_ref()
                        .is_some_and(|host| host.retire_for_remote_reload(allow_remote))
                    {
                        this.webview.host = None;
                    }
                    if let Some(host) = &this.webview.host {
                        if host.retire_if_unhealthy() {
                            this.webview.host = None;
                        }
                    }
                    if let Some(host) = &this.webview.host {
                        let _ = host.load_with_remote(document, allow_remote);
                    } else if let Some(host) =
                        WebViewHost::for_window(window, Some(window.to_async(cx)))
                    {
                        host.set_svg_renderer(cx.svg_renderer());
                        if this.webview.popup_open {
                            host.set_popup_open(true, false);
                        }
                        let _ = host.load_with_remote(document, allow_remote);
                        let host = Rc::new(host);
                        this.observe_webview(&host, cx);
                        this.webview.host = Some(host);
                    }
                    cx.notify();
                });
            }
        }
        let body_view = BodyView::for_document(
            !self.prefer_plain && !self.find_open,
            load_scheduled,
            self.webview.host.as_deref(),
        );
        let popup_settled = self
            .webview
            .host
            .as_ref()
            .is_some_and(|host| host.popup_settled());
        if should_hide_webview(body_view, popup_settled) {
            self.webview.hide_if_inactive(body_view, window, cx);
        }

        let body_view_is_native = body_view == BodyView::Native;
        let need_blocked_images = body_view_is_native || self.prefs.show_remote_banner;
        let block_remote_images = !allow_remote;
        let clean_links = self.prefs.clean_links;
        let body_input = ReaderBodyInput {
            body_view_is_native,
            show_raw_source: false,
            prefer_plain: self.prefer_plain,
            block_remote_images,
            clean_links,
            need_body_or_blocked_count: need_blocked_images,
            need_native_parts: body_view_is_native,
            rfc_message_id: &d.rfc_message_id,
            sender: &d.sender,
            recipients: &d.recipients,
            cc: &d.cc,
            formatted_date: &formatted_date,
            subject: &d.subject,
            body_text: eff_body_text,
            body_html: eff_body_html,
        };
        let (main_html, quoted_opt, blocked_images, new_cache_entry) =
            resolve_reader_body(self.cached_body.as_ref(), &body_input);
        if let Some(entry) = new_cache_entry {
            self.cached_body = Some(entry);
        }

        let quote_expanded = self.expanded_quote_ids.contains(&d.id);
        let text_state = body_view_is_native.then(|| self.ensure_text_state(d.id, &main_html, cx));
        let win_controls =
            window_controls::render_standalone_window_controls("popout-wc", window, cx);
        // 第 10 项：与主阅读器共用 `prefs.reader_toolbar()` 的分组与排序；折叠按
        // 本窗宽度判定，右组折叠后按原顺序进入「⋯」。
        let layout = self.prefs.reader_toolbar();
        let extra_actions = if tr_menu_label.is_some() { 2 } else { 1 };
        let (has_tags, available_tags, msg_tags, move_folders, demo_mode) =
            match self.app_entity.upgrade() {
                Some(app) => {
                    let a = app.read(cx);
                    (
                        !a.available_tags.is_empty(),
                        a.available_tags.clone(),
                        a.find_list_summary(d.id)
                            .map(|m| m.tags.clone())
                            .unwrap_or_default(),
                        a.folders_by_account
                            .get(&d.account_id)
                            .map(|list| {
                                list.iter()
                                    .map(|f| (f.name.clone(), f.path.clone()))
                                    .collect::<Vec<(String, String)>>()
                            })
                            .unwrap_or_default(),
                        a.demo_mode,
                    )
                }
                None => (false, Vec::new(), Vec::new(), Vec::new(), false),
            };
        let tb_context = reader_toolbar::ToolbarContext {
            has_message: true,
            flagged: d.flagged,
            unread: self.unread,
            demo_mode,
            find_open: self.find_open,
            has_tags,
            has_folders: !move_folders.is_empty(),
        };
        let folded = self.prefs.reader_toolbar_fold_right
            || window.viewport_size().width.as_f32()
                < reader_toolbar::fold_threshold(&layout, &tb_context, extra_actions);
        self.prune_stale_menus(folded);
        let tb_plan = reader_toolbar::plan(&layout, folded);
        let tb_press: reader_toolbar::ToolbarPress = {
            let entity = cx.entity();
            Rc::new(move |item, window, cx| {
                entity.update(cx, |this, cx| this.run_toolbar_item(item, window, cx));
            })
        };
        let tb_menu: reader_toolbar::ToolbarMenuBuilder = {
            // 子菜单动作落回主窗实体（移动 / 打标签都走主窗已有请求）。
            let e_move = self.app_entity.clone();
            let e_tag = self.app_entity.clone();
            let e_clear = self.app_entity.clone();
            let e_manage = self.app_entity.clone();
            let win_entity = cx.entity();
            let current_folder = d.folder_path.clone();
            let account_id = d.account_id;
            let message_id = d.id;
            build_toolbar_menu(
                move_folders,
                current_folder,
                available_tags,
                msg_tags,
                Rc::new(move |path, _, cx| {
                    let mut moved = false;
                    let _ = e_move.update(cx, |app, cx| {
                        if !app.demo_mode && app.worker.is_some() {
                            app.move_message(account_id, message_id, path.clone(), cx);
                            moved = true;
                        }
                    });
                    if moved {
                        win_entity.update(cx, |this, cx| {
                            Arc::make_mut(&mut this.detail).folder_path = path;
                            cx.notify();
                        });
                    }
                }),
                Rc::new(move |tag, _, cx| {
                    let _ = e_tag.update(cx, |app, cx| {
                        app.toggle_message_tag(account_id, message_id, &tag, cx);
                    });
                }),
                Rc::new(move |_, cx| {
                    let _ = e_clear.update(cx, |app, cx| {
                        app.clear_message_tags(account_id, message_id, cx);
                    });
                }),
                Rc::new(move |_, cx| {
                    let _ = e_manage.update(cx, |app, cx| {
                        app.open_settings_on_tab(PrefTab::Tags, cx);
                    });
                }),
            )
        };
        let tb_menu_open: ToolbarMenuOpenHandler = {
            let entity = cx.entity();
            Rc::new(move |item, open, _, cx| {
                entity.update(cx, |this, cx| {
                    this.set_menu_open(PopoutMenuSource::Toolbar(item), open);
                    cx.notify();
                });
            })
        };

        if window.focused(cx).is_none() {
            self.focus_handle.focus(window, cx);
        }
        v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(canvas)
            .text_color(p.text)
            .on_action(cx.listener(|this, _: &CloseSettingsWindow, window, cx| {
                this.close_window(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.toggle_find(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseOverlay, window, cx| {
                if this.find_open {
                    this.toggle_find(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ReplyCurrent, _, cx| {
                this.compose_from_here(PopoutReplyKind::Reply, cx);
            }))
            .on_action(cx.listener(|this, _: &ReplyAllCurrent, _, cx| {
                this.compose_from_here(PopoutReplyKind::ReplyAll, cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                let _ = this
                    .app_entity
                    .update(cx, |app, cx| app.adjust_reader_zoom(10, cx));
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                let _ = this
                    .app_entity
                    .update(cx, |app, cx| app.adjust_reader_zoom(-10, cx));
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                let _ = this
                    .app_entity
                    .update(cx, |app, cx| app.set_reader_zoom(100, cx));
            }))
            .on_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    let mods = event.keystroke.modifiers;
                    let key = event.keystroke.key.as_str();
                    if mods.control && !mods.alt {
                        if !mods.shift && key.eq_ignore_ascii_case("w") {
                            this.close_window(window, cx);
                        } else if !mods.shift && key.eq_ignore_ascii_case("r") {
                            this.compose_from_here(PopoutReplyKind::Reply, cx);
                        } else if mods.shift && key.eq_ignore_ascii_case("r") {
                            this.compose_from_here(PopoutReplyKind::ReplyAll, cx);
                        } else if key == "=" || key == "+" {
                            let _ = this
                                .app_entity
                                .update(cx, |app, cx| app.adjust_reader_zoom(10, cx));
                        } else if key == "-" {
                            let _ = this
                                .app_entity
                                .update(cx, |app, cx| app.adjust_reader_zoom(-10, cx));
                        } else if key == "0" {
                            let _ = this
                                .app_entity
                                .update(cx, |app, cx| app.set_reader_zoom(100, cx));
                        } else if !mods.shift && key.eq_ignore_ascii_case("f") {
                            this.toggle_find(window, cx);
                        }
                    } else if key == "escape" && this.find_open {
                        this.toggle_find(window, cx);
                    }
                }),
            )
            // 顶部工具栏。
            .child(
                h_flex()
                    .h(px(48.0))
                    .flex_shrink_0()
                    .pl_3()
                    .gap_1()
                    .items_center()
                    .border_b_1()
                    .border_color(border)
                    // 第 10 项：与主阅读器共用同一份布局与渲染，宽度不同时折叠结果
                    // 可以不同，但分组与顺序一致。
                    .child({
                        let render = reader_toolbar::ToolbarRender {
                            context: tb_context,
                            id_prefix: "popout",
                            press: tb_press.clone(),
                            menu: Some(tb_menu.clone()),
                            on_menu_open: Some(tb_menu_open.clone()),
                        };
                        h_flex()
                            .gap_1()
                            .items_center()
                            .children(reader_toolbar::render_items(&tb_plan.left, &render))
                    })
                    .child(window_controls::drag_spacer())
                    .children(if folded {
                        Vec::new()
                    } else {
                        let render = reader_toolbar::ToolbarRender {
                            context: tb_context,
                            id_prefix: "popout",
                            press: tb_press.clone(),
                            menu: Some(tb_menu.clone()),
                            on_menu_open: Some(tb_menu_open.clone()),
                        };
                        reader_toolbar::render_items(&tb_plan.right, &render)
                    })
                    // 配置之外的固定工具：翻译开关 + 阅读视图开关（同样参与折叠）。
                    .when(!folded && tr_menu_label.is_some(), |el| {
                        let lbl = tr_menu_label.unwrap_or("翻译此邮件");
                        el.child(
                            Button::new("popout-translate")
                                .ghost()
                                .compact()
                                .icon(IconName::Globe)
                                .disabled(lbl == "正在翻译…")
                                .selected(
                                    self.translation
                                        .as_ref()
                                        .is_some_and(|st| st.show_translation),
                                )
                                .tooltip(lbl)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if tr_is_toggle {
                                        this.toggle_translation_visibility(cx);
                                    } else {
                                        this.request_translation(true, cx);
                                    }
                                })),
                        )
                    })
                    .when(!folded && self.prefs.reader_show_view_switch, |el| {
                        el.child(
                            Button::new("popout-plain")
                                .ghost()
                                .compact()
                                .icon(IconName::BookText)
                                .selected(self.prefer_plain)
                                .tooltip("阅读视图")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.prefer_plain = !this.prefer_plain;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(folded, |el| {
                        let fold_plan = tb_plan.clone();
                        let fold_context = tb_context;
                        let fold_press = tb_press.clone();
                        let fold_menu = tb_menu.clone();
                        let plain_entity = cx.entity();
                        let show_view_switch = self.prefs.reader_show_view_switch;
                        let tr_entity = cx.entity();
                        let popup_entity = cx.entity();
                        el.child(
                            Button::new("popout-overflow")
                                .ghost()
                                .compact()
                                .icon(IconName::Ellipsis)
                                .tooltip("更多邮件操作")
                                .dropdown_menu(move |menu, window, cx| {
                                    let mut menu = reader_toolbar::append_overflow(
                                        menu,
                                        &fold_plan,
                                        &fold_context,
                                        &fold_press,
                                        Some(&fold_menu),
                                        window,
                                        cx,
                                    );
                                    if let Some(lbl) = tr_menu_label {
                                        let tr_entity = tr_entity.clone();
                                        menu = menu.separator().item(
                                            PopupMenuItem::new(lbl)
                                                .disabled(lbl == "正在翻译…")
                                                .icon(Icon::new(IconName::Globe))
                                                .on_click(move |_, _, cx| {
                                                    tr_entity.update(cx, |this, cx| {
                                                        if tr_is_toggle {
                                                            this.toggle_translation_visibility(cx);
                                                        } else {
                                                            this.request_translation(true, cx);
                                                        }
                                                    });
                                                }),
                                        );
                                    }
                                    if show_view_switch {
                                        let plain_entity = plain_entity.clone();
                                        menu = menu.separator().item(
                                            PopupMenuItem::new("阅读视图")
                                                .icon(Icon::new(IconName::BookText))
                                                .on_click(move |_, _, cx| {
                                                    plain_entity.update(cx, |this, cx| {
                                                        this.prefer_plain = !this.prefer_plain;
                                                        cx.notify();
                                                    });
                                                }),
                                        );
                                    }
                                    menu
                                })
                                .on_open_change(move |open, _, cx| {
                                    popup_entity.update(cx, |this, cx| {
                                        this.set_menu_open(PopoutMenuSource::Overflow, *open);
                                        cx.notify();
                                    });
                                }),
                        )
                    })
                    .child(win_controls),
            )
            // 页内查找条。
            .when(self.find_open, |root| {
                root.child(render_find_bar(
                    "popout",
                    &self.find_input,
                    &self.find_query,
                    self.find_active_match,
                    self.find_total_matches,
                    &p,
                    false,
                    |this: &mut MessageWindow, _, cx| this.step_find_match(-1, cx),
                    |this: &mut MessageWindow, _, cx| this.step_find_match(1, cx),
                    |this: &mut MessageWindow, window, cx| this.toggle_find(window, cx),
                    cx,
                ))
            })
            .when(
                blocked_images > 0 && self.prefs.show_remote_banner,
                |root| {
                    let id = d.id;
                    root.child(render_remote_images_banner(
                        "popout-allow-remote",
                        blocked_images,
                        &p,
                        move |this: &mut MessageWindow, _, cx| {
                            let _ = this
                                .app_entity
                                .update(cx, |app, cx| app.allow_remote_images_for(id, cx));
                            cx.notify();
                        },
                        cx,
                    ))
                },
            )
            // 邮件头部信息区：主题、发件人头像/姓名/邮箱/认证状态/时间、收件人/抄送、附件列表。
            .child({
                let spoof = self.spoof.clone();
                let trust_badge = trust_badge_info(&spoof, &p);
                let app_for_att = self.app_entity.clone();
                let has_recipients = !d.recipients.trim().is_empty();
                let has_cc = !d.cc.trim().is_empty();
                let has_att = !d.attachments.is_empty();

                v_flex()
                    .relative()
                    .flex_shrink_0()
                    .px_6()
                    .pt_4()
                    .pb_3()
                    .gap_3()
                    .bg(p.surface_raised)
                    .border_b_1()
                    .border_color(border)
                    .child({
                        let att_ids: Vec<u32> = d.attachments.iter().map(|a| a.id).collect();
                        let att_count = att_ids.len();
                        let app_for_save_all = self.app_entity.clone();
                        let app_for_zoom = self.app_entity.clone();
                        h_flex()
                            .w_full()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xl()
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .text_color(p.text)
                                    .child(SharedString::from(if shown_subject.trim().is_empty() {
                                        "(无主题)".to_string()
                                    } else {
                                        shown_subject.to_string()
                                    })),
                            )
                            .when(zoom_percent != 100 || att_count >= 2, |row| {
                                row.child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .gap_2()
                                        .items_center()
                                        .when(zoom_percent != 100, |right| {
                                            right.child(
                                                div()
                                                    .id("popout-zoom-pill")
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_full()
                                                    .border_1()
                                                    .border_color(border)
                                                    .text_color(p.accent)
                                                    .text_xs()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(p.accent_soft()))
                                                    .on_click(move |_, _, cx| {
                                                        let _ = app_for_zoom.update(cx, |app, cx| {
                                                            app.set_reader_zoom(100, cx);
                                                        });
                                                    })
                                                    .child(SharedString::from(format!(
                                                        "{zoom_percent}%"
                                                    ))),
                                            )
                                        })
                                        .when(att_count >= 2, |right| {
                                            let save_all_ids = att_ids;
                                            right.child(
                                                Button::new("popout-save-all-attachments")
                                                    .outline()
                                                    .compact()
                                                    .icon(IconName::Download)
                                                    .label(SharedString::from(format!(
                                                        "保存全部附件 ({att_count})"
                                                    )))
                                                    .on_click(move |_, _, cx| {
                                                        let ids = save_all_ids.clone();
                                                        let _ =
                                                            app_for_save_all.update(cx, |app, cx| {
                                                                app.save_all_attachments(ids, cx);
                                                            });
                                                    }),
                                            )
                                        }),
                                )
                            })
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .gap_3()
                            .child(avatar::avatar(&display_name, &sender_email, 34.0))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        h_flex()
                                            .min_w_0()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                                    .text_color(p.text)
                                                    .truncate()
                                                    .child(SharedString::from(display_name)),
                                            )
                                            .when(!sender_email.is_empty(), |el| {
                                                el.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(muted_fg)
                                                        .truncate()
                                                        .child(SharedString::from(format!(
                                                            "<{sender_email}>"
                                                        ))),
                                                )
                                            })
                                            .when_some(trust_badge, |el, (label, color)| {
                                                el.child(render_trust_badge(label, color, canvas))
                                            }),
                                    )
                                    .when(has_recipients || has_cc, |el| {
                                        let always = self.prefs.always_show_recipients;
                                        let show_lines = always || self.show_recipients_override;
                                        if show_lines {
                                            let d_recip = d.recipients.trim().to_string();
                                            let d_cc = d.cc.trim().to_string();
                                            el.child(
                                                v_flex()
                                                    .gap_0p5()
                                                    .text_xs()
                                                    .text_color(muted_fg)
                                                    .when(has_recipients, |row| {
                                                        row.child(div().truncate().child(
                                                            SharedString::from(format!(
                                                                "收件人：{d_recip}"
                                                            )),
                                                        ))
                                                    })
                                                    .when(has_cc, |row| {
                                                        row.child(div().truncate().child(
                                                            SharedString::from(format!(
                                                                "抄送：{d_cc}"
                                                            )),
                                                        ))
                                                    })
                                                    .when(!always, |col| {
                                                        col.child(
                                                            h_flex().pt_0p5().child(
                                                                Button::new("popout-recip-hide")
                                                                    .ghost()
                                                                    .compact()
                                                                    .label("收起收件人")
                                                                    .on_click(cx.listener(
                                                                        |this, _, _, cx| {
                                                                            this.show_recipients_override =
                                                                                false;
                                                                            cx.notify();
                                                                        },
                                                                    )),
                                                            ),
                                                        )
                                                    }),
                                            )
                                        } else {
                                            el.child(
                                                h_flex().child(
                                                    Button::new("popout-recip-show")
                                                        .ghost()
                                                        .compact()
                                                        .label("查看收件人")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.show_recipients_override = true;
                                                            cx.notify();
                                                        })),
                                                ),
                                            )
                                        }
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child(SharedString::from(formatted_date)),
                            ),
                    )
                    .when_some(d.pgp_status.clone(), |el, pgp_status| {
                        let pgp_account_id = d.account_id;
                        let pgp_msg_id = d.id;
                        let status_for_retry = pgp_status.clone();
                        el.child(render_pgp_status_banner(
                            ("popout-pgp-retry", pgp_msg_id),
                            &pgp_status,
                            &p,
                            move |this: &mut MessageWindow, _, cx| {
                                let _ = this.app_entity.update(cx, |app, cx| {
                                    app.trigger_pgp_decrypt_retry(
                                        pgp_account_id,
                                        pgp_msg_id,
                                        Some(&status_for_retry),
                                        cx,
                                    );
                                    if app.pgp_passphrase_prompt.is_some() {
                                        app.activate_main_window(cx);
                                    }
                                });
                            },
                            cx,
                        ))
                    })
                    .when_some(spoof.banner, |el, banner| {
                        el.child(render_spoof_banner(banner, &p, false))
                    })
                    .when(self.prefs.card_attachments && has_att, |el| {
                        el.child(
                            div()
                                .id("popout-att-list")
                                .max_h(px(120.0))
                                .overflow_y_scrollbar()
                                .child(h_flex().flex_wrap().gap_2().children(
                                    d.attachments.iter().map(|att| {
                                        let att_id = att.id;
                                        let filename = att.filename.clone();
                                        let app_w = app_for_att.clone();
                                        render_attachment_chip(
                                            ("popout-save-att", att_id),
                                            att,
                                            200.0,
                                            &p,
                                            move |_, cx| {
                                                let fn_clone = filename.clone();
                                                let _ = app_w.update(cx, |app, cx| {
                                                    app.save_attachment(att_id, &fn_clone, cx);
                                                });
                                            },
                                        )
                                    }),
                                )),
                        )
                    })
                    // 窗口内 Toast 浮层：直接悬浮于正文上方的既有 GPUI 头部区内，不新增背景条也不被 WebView2 遮挡。
                    .when(!self.toasts.visible().is_empty(), |header| {
                        let visible = self.toasts.visible();
                        let entity_act = cx.entity();
                        let entity_dis = cx.entity();
                        let app_act = self.app_entity.clone();
                        let cards = toast::render_toast_stack(
                            &visible,
                            false,
                            false,
                            &p,
                            move |kind, key, window, cx| {
                                entity_act.update(cx, |win, cx| {
                                    win.toasts.dismiss_by_key(&key);
                                    if matches!(kind, ToastActionKind::FocusActiveCompose) {
                                        let _ = app_act.update(cx, |app, cx| {
                                            app.focus_active_compose_window(window, cx);
                                        });
                                    }
                                    cx.notify();
                                });
                            },
                            move |key, _, cx| {
                                entity_dis.update(cx, |win, cx| {
                                    win.toasts.dismiss_by_key(&key);
                                    cx.notify();
                                });
                            },
                        );
                        header.child(
                            div()
                                .absolute()
                                .top_2()
                                .left_6()
                                .right_6()
                                .flex()
                                .justify_center()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .gap_2()
                                        .justify_center()
                                        .children(cards.into_iter().map(|card| {
                                            div().flex_1().min_w_0().max_w(px(480.0)).child(card)
                                        })),
                                ),
                        )
                    })
            })
            // 已读回执卡片：与主阅读器同一判定，按钮走同一个处理入口。
            .when(self.receipt_card.visible(), |root| {
                root.child(
                    render_receipt_card(
                        "popout-mdn-send",
                        "popout-mdn-ignore",
                        self.receipt_card,
                        &p,
                        |this: &mut MessageWindow, _, cx| {
                            let account_id = this.detail.account_id;
                            let id = this.detail.id;
                            let _ = this.app_entity.update(cx, |app, cx| {
                                app.answer_read_receipt(account_id, id, true, false, cx);
                            });
                            Arc::make_mut(&mut this.detail).receipt_answer =
                                Some(kitemail_mail_core::receipt::ReceiptAnswer::Pending);
                            this.receipt_card = ReceiptCardState::default();
                            cx.notify();
                        },
                        |this: &mut MessageWindow, _, cx| {
                            let account_id = this.detail.account_id;
                            let id = this.detail.id;
                            let _ = this.app_entity.update(cx, |app, cx| {
                                app.answer_read_receipt(account_id, id, false, false, cx);
                            });
                            Arc::make_mut(&mut this.detail).receipt_answer =
                                Some(kitemail_mail_core::receipt::ReceiptAnswer::Refused);
                            this.receipt_card = ReceiptCardState::default();
                            cx.notify();
                        },
                        cx,
                    )
                    .flex_shrink_0()
                    .mx_6()
                    .mb_3(),
                )
            })
            // 日历会议邀请横幅：与主阅读器共用渲染与 RSVP 入口。
            .when(
                d.invite.is_some()
                    || d.body_text.contains("BEGIN:VCALENDAR")
                    || d.attachments
                        .iter()
                        .any(|a| a.filename.to_ascii_lowercase().ends_with(".ics")),
                |root| {
                    let detected_invite =
                        resolve_detected_invite(d.invite.as_ref(), &d.body_text)
                            .map(|c| c.into_owned());
                    let has_ics_attachment = d
                        .attachments
                        .iter()
                        .any(|a| a.filename.to_ascii_lowercase().ends_with(".ics"));
                    if detected_invite.is_none() && !has_ics_attachment {
                        return root;
                    }
                    let account_id = d.account_id;
                    let msg_id = d.id;
                    root.child(
                        render_invite_banner(
                            ("popout-ics-accept", msg_id),
                            ("popout-ics-tentative", msg_id),
                            ("popout-ics-decline", msg_id),
                            detected_invite,
                            &p,
                            move |this: &mut MessageWindow, inv, status, cx| {
                                let _ = this.app_entity.update(cx, |app, cx| {
                                    app.reply_to_calendar_invite(
                                        account_id, msg_id, &inv, status, cx,
                                    );
                                });
                            },
                            cx,
                        )
                        .flex_shrink_0()
                        .mx_6()
                        .mb_3(),
                    )
                },
            )
            // 邮件正文滚动区。
            .when(body_view == BodyView::Loading, |root| {
                root.child(
                    reader::body_loading(background, body_muted, false)
                        .flex_1()
                        .min_h_0(),
                )
            })
            .when(body_view == BodyView::Html, |root| {
                if let Some(host) = self.webview.host.as_ref().cloned() {
                    let (visible, show_snapshot) =
                        webview_slot_state(body_view, host.popup_settled());
                    root.child(reader_shared::render_webview_slot(
                        host,
                        visible,
                        window.scale_factor(),
                        None,
                        show_snapshot,
                    ))
                } else {
                    root.child(
                        reader::body_loading(background, body_muted, false)
                            .flex_1()
                            .min_h_0(),
                    )
                }
            })
            .when_some(text_state, |root, text_state| {
                root.child(
                    v_flex()
                        .id("popout-scroll")
                        .flex_1()
                        .min_h_0()
                        .bg(background)
                        .text_color(foreground)
                        .overflow_y_scrollbar()
                        .p_6()
                        .gap_4()
                        .child(
                            v_flex()
                                .p_5()
                                .gap_3()
                                .rounded(px(12.0))
                                .border_1()
                                .border_color(border)
                                .child(
                                    div().text_size(px(body_font_px)).child(
                                        TextView::new(&text_state)
                                            .image_source(move |uri| {
                                                crate::webview_host::mail_image_source(
                                                    uri,
                                                    allow_remote,
                                                )
                                            })
                                            .on_link_click(move |url, event, _, cx| {
                                                HylkiApp::open_clicked_mail_link(
                                                    &app_for_link,
                                                    url,
                                                    event,
                                                    cx,
                                                )
                                            })
                                            .link_tooltip(|url, _, cx| {
                                                let url = url.clone();
                                                cx.new(move |_| LinkPreviewTooltip {
                                                    url: url.clone(),
                                                })
                                                .into()
                                            }),
                                    ),
                                )
                                .when_some(quoted_opt, |card, (q_html, lines)| {
                                    let msg_id = d.id;
                                    card.child(render_quote_section(
                                        "popout-quote-toggle",
                                        SharedString::from(format!("popout-quote-{msg_id}")),
                                        q_html,
                                        lines,
                                        quote_expanded,
                                        allow_remote,
                                        None,
                                        body_muted,
                                        p.accent.opacity(0.5),
                                        quote_font_px,
                                        app_for_quote_link.clone(),
                                        move |this: &mut MessageWindow, _, cx| {
                                            if !this.expanded_quote_ids.remove(&msg_id) {
                                                this.expanded_quote_ids.insert(msg_id);
                                            }
                                            cx.notify();
                                        },
                                        false,
                                        cx,
                                    ))
                                }),
                        ),
                )
            })
    }
}

fn resolve_initial_prefer_plain(reader_default_mode: &str, remembered_prefer_plain: bool) -> bool {
    match reader_default_mode {
        "on" => true,
        "off" => false,
        _ => remembered_prefer_plain,
    }
}

fn apply_default_mode_change(current_prefer_plain: bool, next_mode: &str) -> bool {
    match next_mode {
        "on" => true,
        "off" => false,
        _ => current_prefer_plain,
    }
}

fn scaled_native_font_sizes(zoom_percent: u32) -> (f32, f32) {
    let scale = config::clamp_reader_zoom(zoom_percent) as f32 / 100.0;
    let body_font_px = 14.0 * scale;
    let quote_font_px = (body_font_px - 1.0).max(11.0);
    (body_font_px, quote_font_px)
}

fn should_hide_webview(body_view: BodyView, popup_settled: bool) -> bool {
    body_view != BodyView::Html || popup_settled
}

fn webview_slot_state(body_view: BodyView, popup_settled: bool) -> (bool, bool) {
    if body_view != BodyView::Html {
        (false, false)
    } else {
        (!popup_settled, popup_settled)
    }
}

fn update_menu_sources(
    open_menus: &mut HashSet<PopoutMenuSource>,
    source: PopoutMenuSource,
    open: bool,
) {
    if open {
        open_menus.insert(source);
    } else {
        open_menus.remove(&source);
    }
}

fn prune_menu_sources(open_menus: &mut HashSet<PopoutMenuSource>, folded: bool) -> bool {
    let before = open_menus.len();
    if folded {
        open_menus.retain(|source| matches!(source, PopoutMenuSource::Overflow));
    } else {
        open_menus.retain(|source| matches!(source, PopoutMenuSource::Toolbar(_)));
    }
    open_menus.len() != before
}

fn should_close_popout_after_toolbar_action(item: config::ToolbarItem) -> bool {
    matches!(
        item,
        config::ToolbarItem::Archive | config::ToolbarItem::Delete | config::ToolbarItem::Spam
    )
}

fn popout_prefs_changed(current: &AppPreferences, next: &AppPreferences) -> bool {
    current.reader_zoom_percent != next.reader_zoom_percent
        || current.message_theme != next.message_theme
        || current.date_style != next.date_style
        || current.clock_style != next.clock_style
        || current.show_remote_banner != next.show_remote_banner
        || current.clean_links != next.clean_links
        || current.block_remote_images != next.block_remote_images
        || current.ui_text_scale_percent != next.ui_text_scale_percent
        // 仿冒警告横幅受开关控制（Suspicious 级别），切换要立刻生效。
        || current.show_spoof_banner != next.show_spoof_banner
        // 已读回执策略变更要立刻同步独立阅读窗的回执卡片。
        || current.card_attachments != next.card_attachments
        || current.reader_default_mode != next.reader_default_mode
        || current.reader_show_view_switch != next.reader_show_view_switch
        || current.always_show_recipients != next.always_show_recipients
        || current.read_receipt_policy != next.read_receipt_policy
        // 第 10 项：工具栏布局变化要立刻反映到独立阅读窗。
        || current.reader_toolbar_left != next.reader_toolbar_left
        || current.reader_toolbar_right != next.reader_toolbar_right
        || current.reader_toolbar_fold_right != next.reader_toolbar_fold_right
        || current.translation_engine != next.translation_engine
        || current.translation_api_url != next.translation_api_url
        || current.translation_libre_url != next.translation_libre_url
        || current.translation_region != next.translation_region
        || current.translation_openai_preset != next.translation_openai_preset
        || current.translation_custom_endpoints != next.translation_custom_endpoints
        || current.translation_model != next.translation_model
        || current.translation_prompt != next.translation_prompt
        || current.translation_target_language != next.translation_target_language
        || current.translation_offer_reader != next.translation_offer_reader
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        apply_default_mode_change, popout_prefs_changed, prune_menu_sources,
        resolve_initial_prefer_plain, scaled_native_font_sizes,
        should_close_popout_after_toolbar_action, should_hide_webview, update_menu_sources,
        webview_slot_state, PopoutMenuSource,
    };
    use crate::webview_host::BodyView;
    use kitemail_mail_core::config::{AppPreferences, ToolbarItem};

    #[test]
    fn popout_prefs_changed_detects_read_receipt_policy_change() {
        let current = AppPreferences::default();
        assert!(!popout_prefs_changed(&current, &current));

        let next = AppPreferences {
            read_receipt_policy: "never".to_string(),
            ..current.clone()
        };
        assert!(popout_prefs_changed(&current, &next));
    }

    #[test]
    fn default_mode_resolution_matches_config_enum_and_respects_remember() {
        assert!(resolve_initial_prefer_plain("on", false));
        assert!(resolve_initial_prefer_plain("on", true));
        assert!(!resolve_initial_prefer_plain("off", true));
        assert!(!resolve_initial_prefer_plain("off", false));
        assert!(resolve_initial_prefer_plain("remember", true));
        assert!(!resolve_initial_prefer_plain("remember", false));
        assert!(resolve_initial_prefer_plain("unexpected", true));

        assert!(apply_default_mode_change(false, "on"));
        assert!(!apply_default_mode_change(true, "off"));
        assert!(apply_default_mode_change(true, "remember"));
        assert!(!apply_default_mode_change(false, "remember"));
    }

    #[test]
    fn scaled_native_font_sizes_follow_reader_zoom_percent_and_clamp() {
        assert_eq!(scaled_native_font_sizes(100), (14.0, 13.0));
        assert_eq!(scaled_native_font_sizes(150), (21.0, 20.0));
        assert_eq!(scaled_native_font_sizes(50), (7.0, 11.0));
        assert_eq!(scaled_native_font_sizes(10), (7.0, 11.0));
        assert_eq!(scaled_native_font_sizes(250), (35.0, 34.0));
        assert_eq!(scaled_native_font_sizes(999), (35.0, 34.0));
    }

    #[test]
    fn webview_visibility_and_snapshot_yield_only_after_popup_settled() {
        // 正常 HTML 正文：WebView 可见，不隐藏也不渲染快照。
        assert!(!should_hide_webview(BodyView::Html, false));
        assert_eq!(webview_slot_state(BodyView::Html, false), (true, false));

        // 浮层已稳定（快照就绪）：隐藏真实 WebView2，展示冻结快照。
        assert!(should_hide_webview(BodyView::Html, true));
        assert_eq!(webview_slot_state(BodyView::Html, true), (false, true));

        // 非 HTML 视图（纯文本阅读 / 页内查找 / 加载中）：始终隐藏 WebView2 且不使用快照。
        assert!(should_hide_webview(BodyView::Native, false));
        assert_eq!(webview_slot_state(BodyView::Native, false), (false, false));
        assert!(should_hide_webview(BodyView::Loading, true));
        assert_eq!(webview_slot_state(BodyView::Loading, true), (false, false));
    }

    #[test]
    fn menu_sources_handle_menu_switching_and_fold_pruning() {
        let mut menus = HashSet::new();
        update_menu_sources(
            &mut menus,
            PopoutMenuSource::Toolbar(ToolbarItem::MoveTo),
            true,
        );
        assert!(!menus.is_empty());

        // 从「移动到」直接切到「标签」时，先关旧菜单不应提前把浮层标志清成 false。
        update_menu_sources(
            &mut menus,
            PopoutMenuSource::Toolbar(ToolbarItem::Tags),
            true,
        );
        update_menu_sources(
            &mut menus,
            PopoutMenuSource::Toolbar(ToolbarItem::MoveTo),
            false,
        );
        assert_eq!(menus.len(), 1);
        assert!(menus.contains(&PopoutMenuSource::Toolbar(ToolbarItem::Tags)));

        // 缩窄折叠工具栏时应清理已卸载的顶部子菜单来源，避免浮层态卡死。
        assert!(prune_menu_sources(&mut menus, true));
        assert!(menus.is_empty());

        update_menu_sources(&mut menus, PopoutMenuSource::Overflow, true);
        assert!(!prune_menu_sources(&mut menus, true));
        assert!(prune_menu_sources(&mut menus, false));
        assert!(menus.is_empty());
    }

    #[test]
    fn compose_actions_keep_popout_open_while_destructive_actions_close() {
        assert!(!should_close_popout_after_toolbar_action(
            ToolbarItem::Reply
        ));
        assert!(!should_close_popout_after_toolbar_action(
            ToolbarItem::ReplyAll
        ));
        assert!(!should_close_popout_after_toolbar_action(
            ToolbarItem::Forward
        ));
        assert!(!should_close_popout_after_toolbar_action(ToolbarItem::Star));
        assert!(!should_close_popout_after_toolbar_action(
            ToolbarItem::ReadUnread
        ));
        assert!(!should_close_popout_after_toolbar_action(
            ToolbarItem::MoveTo
        ));
        assert!(!should_close_popout_after_toolbar_action(ToolbarItem::Tags));
        assert!(!should_close_popout_after_toolbar_action(
            ToolbarItem::Snooze
        ));
        assert!(!should_close_popout_after_toolbar_action(ToolbarItem::Find));
        assert!(!should_close_popout_after_toolbar_action(
            ToolbarItem::Print
        ));

        assert!(should_close_popout_after_toolbar_action(
            ToolbarItem::Archive
        ));
        assert!(should_close_popout_after_toolbar_action(
            ToolbarItem::Delete
        ));
        assert!(should_close_popout_after_toolbar_action(ToolbarItem::Spam));
    }
}
