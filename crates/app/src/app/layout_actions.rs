//! 主窗口布局渲染、三栏拖拽、主题与专注模式、托盘/通知、应用锁屏与 Toast 队列。

use super::*;
use crate::i18n::{current_locale, tr, UiLocale};
use gpui_kit::rems;

// Ctrl+S：保存当前写信草稿（不退出写信页）。动作定义放在布局动作模块，
// 与主窗口根节点的处理内聚；独立写信窗口在 compose_window.rs 中同样监听。
gpui_kit::actions!(kitemail, [SaveComposeDraft]);

std::thread_local! {
    /// 悬浮侧栏收起防抖代际：新事件或指针回到抽屉内时递增，旧定时器自动失效。
    static SIDEBAR_PEEK_CLOSE_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn bump_sidebar_peek_close_generation() -> u64 {
    SIDEBAR_PEEK_CLOSE_GENERATION.with(|generation| {
        let next = generation.get().wrapping_add(1);
        generation.set(next);
        next
    })
}

fn cancel_sidebar_peek_close() {
    bump_sidebar_peek_close_generation();
}

/// 冷却触发前的最大连续失败尝试次数（与 `app_lock::unlock_cooldown_secs` 的 5 次阈值一致）。
const UNLOCK_ATTEMPTS_BEFORE_COOLDOWN: u32 = 5;

/// 密码错误尚未触发冷却时的反馈文案：明确提示剩余可尝试次数。
fn failed_unlock_feedback(failed_attempts: u32) -> String {
    let remaining = UNLOCK_ATTEMPTS_BEFORE_COOLDOWN.saturating_sub(failed_attempts);
    if current_locale() == UiLocale::EnUs {
        format!("Incorrect passcode; {remaining} attempts remaining")
    } else {
        format!("锁屏密码错误，还可尝试 {remaining} 次")
    }
}

/// 在系统层面隐藏 / 恢复并前置一个 GPUI 独立窗口（用于锁屏时保护设置窗口）。
#[cfg(target_os = "windows")]
fn set_settings_window_visible(window: &Window, visible: bool) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        IsIconic, SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW,
    };

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(w32) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(w32.hwnd.get() as *mut core::ffi::c_void);
    unsafe {
        if visible {
            let _ = ShowWindow(hwnd, SW_SHOW);
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        } else {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn set_settings_window_visible(_window: &Window, _visible: bool) {}

impl HylkiApp {
    pub(crate) fn push_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        self.push_toast_with_duration(key, kind, message, action, TRANSIENT_TOAST_DURATION, cx);
    }

    pub(crate) fn push_toast_with_duration(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        action: Option<ToastAction>,
        duration: Duration,
        cx: &mut Context<Self>,
    ) {
        let key = key.into();
        let message: SharedString = message.into();
        crate::app_log::log_toast("main", &key, kind, message.as_ref(), None);
        self.toast_hub
            .toasts
            .push_with_duration(key, kind, message, action, duration);
        self.ensure_toast_expiry_tick(cx);
        cx.notify();
    }

    pub(crate) fn push_recovery_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        detail: Option<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        let key = key.into();
        let message: SharedString = message.into();
        crate::app_log::log_toast("main", &key, kind, message.as_ref(), detail.as_deref());
        self.toast_hub
            .toasts
            .push_recovery(key, kind, message, detail, action);
        cx.notify();
    }

    pub(crate) fn push_settings_or_main_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        self.push_settings_toast_detailed(key, kind, message, None, action, cx);
    }

    pub(crate) fn push_settings_toast_detailed(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        detail: Option<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        let duration = if action.is_some() {
            ACTION_TOAST_DURATION
        } else {
            match kind {
                ToastKind::Warning | ToastKind::Error => ERROR_TOAST_DURATION,
                ToastKind::Info | ToastKind::Success => TRANSIENT_TOAST_DURATION,
            }
        };
        let key = key.into();
        let message: SharedString = message.into();
        if self.has_open_settings_window() {
            crate::app_log::log_toast("settings", &key, kind, message.as_ref(), detail.as_deref());
            self.toast_hub
                .settings_toasts
                .push_detailed_with_duration(key, kind, message, detail, action, duration);
        } else {
            crate::app_log::log_toast("main", &key, kind, message.as_ref(), detail.as_deref());
            self.toast_hub
                .toasts
                .push_detailed_with_duration(key, kind, message, detail, action, duration);
        }
        self.ensure_toast_expiry_tick(cx);
        cx.notify();
    }

    pub(crate) fn push_settings_recovery_or_main_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        detail: Option<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        if self.has_open_settings_window() {
            let key = key.into();
            let message: SharedString = message.into();
            crate::app_log::log_toast("settings", &key, kind, message.as_ref(), detail.as_deref());
            self.toast_hub
                .settings_toasts
                .push_recovery(key, kind, message, detail, action);
            cx.notify();
        } else {
            self.push_recovery_toast(key, kind, message, detail, action, cx);
        }
    }

    pub(crate) fn push_compose_or_main_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        let key = key.into();
        let message: SharedString = message.into();
        if self.compose_detached && self.compose_window.is_some() {
            crate::app_log::log_toast("compose", &key, kind, message.as_ref(), None);
            self.toast_hub
                .compose_toasts
                .push_transient(key, kind, message, action);
        } else {
            crate::app_log::log_toast("main", &key, kind, message.as_ref(), None);
            self.toast_hub
                .toasts
                .push_transient(key, kind, message, action);
        }
        self.ensure_toast_expiry_tick(cx);
        cx.notify();
    }

    pub(crate) fn dismiss_toast(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.toast_hub.toasts.dismiss_by_key(key) {
            cx.notify();
        }
    }

    pub(crate) fn dismiss_compose_toast(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.toast_hub.compose_toasts.dismiss_by_key(key) {
            cx.notify();
        }
    }

    pub(crate) fn dismiss_settings_toast(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.toast_hub.settings_toasts.dismiss_by_key(key) {
            cx.notify();
        }
    }

    pub(super) fn ensure_toast_expiry_tick(&mut self, cx: &mut Context<Self>) {
        if self.toast_hub.toast_expiry_scheduled {
            return;
        }
        let next = [
            self.toast_hub.toasts.next_expiry(),
            self.toast_hub.compose_toasts.next_expiry(),
            self.toast_hub.settings_toasts.next_expiry(),
        ]
        .into_iter()
        .flatten()
        .min();
        let Some(deadline) = next else {
            return;
        };
        self.toast_hub.toast_expiry_scheduled = true;
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(50));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |app, cx| {
                app.toast_hub.toast_expiry_scheduled = false;
                let now = Instant::now();
                let changed_main = app.toast_hub.toasts.prune_expired(now);
                let changed_compose = app.toast_hub.compose_toasts.prune_expired(now);
                let changed_settings = app.toast_hub.settings_toasts.prune_expired(now);
                app.ensure_toast_expiry_tick(cx);
                if changed_main || changed_compose || changed_settings {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn dismiss_toast_everywhere(&mut self, key: &str) {
        self.toast_hub.toasts.dismiss_by_key(key);
        self.toast_hub.compose_toasts.dismiss_by_key(key);
        self.toast_hub.settings_toasts.dismiss_by_key(key);
    }

    pub(crate) fn handle_toast_action(
        &mut self,
        kind: ToastActionKind,
        key: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match kind {
            ToastActionKind::UndoLastMove => {
                self.undo_last_move(cx);
                self.dismiss_toast_everywhere(&key);
            }
            ToastActionKind::ViewOutbox {
                account_id,
                outbox_id,
            } => {
                self.focused_outbox_item = Some((account_id, outbox_id));
                self.outbox_expanded = true;
                self.expanded_outbox_errors.insert((account_id, outbox_id));
                self.dismiss_toast_everywhere(&key);
                cx.notify();
            }
            ToastActionKind::ViewDrafts => {
                self.select_unified_view(CurrentView::Drafts, cx);
                self.dismiss_toast_everywhere(&key);
            }
            ToastActionKind::RecoverCompose => {
                if let Some(token) = self
                    .compose_session
                    .pending_sends
                    .iter()
                    .find(|p| p.enqueue_failed.is_some())
                    .map(|p| p.token)
                {
                    self.recover_failed_pending_send(token, window, cx);
                }
                self.dismiss_toast_everywhere(&key);
            }
            ToastActionKind::RefreshFolders { account_id } => {
                self.sync_account(account_id, cx);
                self.dismiss_toast_everywhere(&key);
            }
            ToastActionKind::OpenAccountSettings { account_id } => {
                let target_acc =
                    account_id.and_then(|id| self.accounts.iter().find(|a| a.id == id).cloned());
                if target_acc.is_some() {
                    self.open_settings_edit_account(target_acc, cx);
                } else {
                    self.open_settings_on_tab(PrefTab::MailAccounts, cx);
                }
                self.dismiss_toast_everywhere(&key);
            }
            ToastActionKind::FocusActiveCompose => {
                self.focus_active_compose_window(window, cx);
            }
            ToastActionKind::OpenFolder { path } => {
                let dir = if path.is_file() {
                    path.parent()
                        .map(std::path::Path::to_path_buf)
                        .unwrap_or_else(|| path.clone())
                } else {
                    path.clone()
                };
                let error = if !dir.is_dir() {
                    Some(if current_locale() == UiLocale::EnUs {
                        format!("Folder does not exist: {}", dir.display())
                    } else {
                        format!("文件夹不存在: {}", dir.display())
                    })
                } else {
                    #[cfg(windows)]
                    let res = std::process::Command::new(
                        crate::ui::preferences::tabs::system::explorer_exe_path(),
                    )
                    .arg(&dir)
                    .spawn();
                    #[cfg(not(windows))]
                    let res = std::process::Command::new("xdg-open").arg(&dir).spawn();
                    res.err().map(|e| {
                        if current_locale() == UiLocale::EnUs {
                            format!("Failed to open folder ({}): {e}", dir.display())
                        } else {
                            format!("打开文件夹失败 ({}): {e}", dir.display())
                        }
                    })
                };
                if let Some(message) = error {
                    self.push_settings_or_main_toast(
                        "open-folder-error",
                        ToastKind::Error,
                        message,
                        None,
                        cx,
                    );
                }
                self.dismiss_toast_everywhere(&key);
            }
        }
    }

    pub(crate) fn uses_reserved_feedback_strip(&self) -> bool {
        let pane_has_webview = match self.right_mode {
            RightPaneMode::Reader => true,
            RightPaneMode::Compose => !self.compose_detached,
            RightPaneMode::Welcome => false,
        };
        self.main_view == MainContentView::Mail
            && pane_has_webview
            && toast::main_window_uses_reserved_strip(
                self.focus_mode,
                self.reader_position == ReaderPosition::Below,
                self.reader_position == ReaderPosition::Hidden,
                self.auto_rail_active,
                self.list_session.list_width,
            )
    }

    pub(crate) fn uses_list_pane_feedback(&self) -> bool {
        self.main_view == MainContentView::Mail
            && !self.uses_reserved_feedback_strip()
            && toast::main_window_uses_list_pane_feedback(
                self.focus_mode,
                self.reader_position == ReaderPosition::Below,
                self.reader_position == ReaderPosition::Hidden,
                self.auto_rail_active,
                self.list_session.list_width,
            )
    }

    pub(super) fn clear_transient_status_line(&mut self) {
        if !self.syncing_accounts.is_empty() || self.mail_dir_switching || self.update.downloading {
            return;
        }
        self.toast_hub.status_line = SharedString::default();
    }

    pub(super) fn is_persistent_worker_status(text: &str) -> bool {
        let t = text.trim();
        !t.starts_with('已')
            && (t.contains("正在")
                || t.contains("连接")
                || t.contains("重连")
                || t.contains("IDLE")
                || t.contains("断开")
                || t.contains("离线"))
    }

    pub(crate) fn attach_main_hwnd(&self, hwnd: usize) {
        if let Some(ref tray) = self.tray {
            tray.set_main_hwnd(hwnd);
        }
    }

    /// 销毁系统托盘图标（真正退出前调用，避免托盘残留幽灵图标）。
    pub(crate) fn shutdown_tray(&self) {
        if let Some(ref tray) = self.tray {
            tray.shutdown();
        }
    }

    /// 持久化当前窗口尺寸与最大化状态到 `preferences.toml`（顺带写入三栏宽度，
    /// 覆盖拖拽防抖未及落盘的情形，如拖拽后立即关闭 / 隐藏窗口）。
    pub(crate) fn save_window_geometry(&mut self, window: &Window) {
        let geometry_changed = capture_window_geometry(&mut self.prefs, window.window_bounds());
        let layout_changed = self.list_session.layout_save_deadline.take().is_some();
        if geometry_changed || layout_changed {
            self.prefs.sidebar_width = Some(self.sidebar_width);
            self.prefs.sidebar_unified_height = self.sidebar_unified_height;
            self.prefs.list_width = Some(self.list_session.list_width);
            self.prefs.list_below_height = Some(self.list_session.list_below_height);
            self.enqueue_preferences_save();
        }
    }

    /// 顶栏最小化按钮动作：偏好 `minimize_to_tray` 为 true 时隐藏到托盘，否则常规最小化。
    pub(crate) fn minimize_window_or_tray(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        self.save_window_geometry(window);
        if self.prefs.minimize_to_tray {
            if let Some(ref tray) = self.tray {
                if super::hide_window_to_tray(tray) {
                    return;
                }
            }
        }
        window.minimize_window();
    }

    /// 消费 Windows 系统托盘菜单 / 左键单击事件。
    pub(super) fn handle_tray_command(&mut self, cmd: TrayCommand, cx: &mut Context<Self>) {
        match cmd {
            TrayCommand::ShowWindow => {
                if let Some(ref tray) = self.tray {
                    tray.show_main_window();
                }
                if self.app_locked {
                    self.lock_input_needs_focus = true;
                    cx.notify();
                }
            }
            TrayCommand::ToggleWindow => {
                let visible = self
                    .tray
                    .as_ref()
                    .is_some_and(|tray| tray.is_main_window_visible());
                if visible {
                    if let Some(ref tray) = self.tray {
                        super::hide_window_to_tray(tray);
                    }
                } else {
                    if let Some(ref tray) = self.tray {
                        tray.show_main_window();
                    }
                    if self.app_locked {
                        self.lock_input_needs_focus = true;
                        cx.notify();
                    }
                }
            }
            TrayCommand::NewCompose => {
                if let Some(ref tray) = self.tray {
                    tray.show_main_window();
                }
                if self.app_locked {
                    self.lock_input_needs_focus = true;
                    cx.notify();
                    return;
                }
                // 本方法运行在 `HylkiApp::update` 内部（托盘轮询任务），此处再
                // `entity.update` 会对同一实体重复租借并 panic，故延后到下一 tick。
                let handle = self.window_handle;
                let entity = cx.entity();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        entity.update(cx, |this, cx| {
                            if this.app_locked {
                                return;
                            }
                            this.active_modal = ActiveModal::None;
                            this.main_view = MainContentView::Mail;
                            this.start_new_compose(window, cx);
                        });
                    });
                });
            }
            TrayCommand::SyncAll => {
                self.refresh_all(cx);
            }
            TrayCommand::LockNow => {
                self.lock_app(cx);
            }
            TrayCommand::SystemLockOrSuspend => {
                if self.prefs.app_lock_on_system_lock {
                    self.lock_app(cx);
                }
            }
            TrayCommand::Quit => {
                self.quit_app(cx);
            }
            TrayCommand::NotificationAction(activation) => {
                self.handle_notification_activation(activation, cx);
            }
        }
    }

    /// 系统通知激活（审计第 16 项）：根据参数里的邮件本地引用重新定位邮件
    /// 并调用已有邮件动作；锁屏拒绝执行，引用失效时反馈。
    pub(super) fn handle_notification_activation(
        &mut self,
        activation: ToastActivation,
        cx: &mut Context<Self>,
    ) {
        if self.app_locked {
            // 锁屏态点击通知主体：先唤起并前置主窗口，聚焦锁屏密码框；
            // 动作按钮仍按锁屏边界拒绝执行。
            if activation.button.is_none() {
                if let Some(ref tray) = self.tray {
                    tray.show_main_window();
                }
                self.lock_input_needs_focus = true;
                cx.notify();
                return;
            }
            self.push_toast(
                "notify-action-locked",
                ToastKind::Info,
                tr(
                    "应用已锁定，通知操作已忽略",
                    "App is locked; notification action ignored",
                ),
                None,
                cx,
            );
            return;
        }
        let reference = activation.reference;
        let button = activation.button;
        // 引用有效性：账号仍存在、引用的文件夹仍在，且缓存详情存在并同时匹配 account_id 与 folder_id。
        let folder_path = self
            .folders_by_account
            .get(&reference.account_id)
            .and_then(|folders| folders.iter().find(|f| f.id == reference.folder_id))
            .map(|f| f.path.clone());
        let Some(folder_path) = folder_path else {
            self.push_notification_action_stale_toast(cx);
            return;
        };
        self.spawn_cached_detail_lookup(reference.message_id, cx, move |app, res, cx| {
            if app.app_locked {
                return;
            }
            let cached_detail = res.map(|(detail, _)| detail);
            if !notification_reference_valid(
                &reference,
                &app.accounts,
                true,
                cached_detail.as_ref(),
            ) {
                app.push_notification_action_stale_toast(cx);
                return;
            }
            match button {
                None => app.open_message_from_notification(&reference, &folder_path, cx),
                Some(NotificationButton::MarkRead) => {
                    app.mark_notification_message_read(&reference, &folder_path, cx);
                }
                Some(NotificationButton::Archive) => {
                    app.archive_message(reference.account_id, reference.message_id, cx);
                }
                Some(NotificationButton::Delete) => {
                    app.delete_message(reference.account_id, reference.message_id, cx);
                }
                Some(NotificationButton::Spam) => {
                    app.mark_spam_message(reference.account_id, reference.message_id, cx);
                }
                Some(NotificationButton::Reply) => {
                    app.defer_notification_reply_or_forward(&reference, false, cx);
                }
                Some(NotificationButton::Forward) => {
                    app.defer_notification_reply_or_forward(&reference, true, cx);
                }
            }
        });
    }

    pub(super) fn push_notification_action_stale_toast(&mut self, cx: &mut Context<Self>) {
        self.push_toast(
            "notify-action-stale",
            ToastKind::Info,
            tr(
                "通知引用的邮件已移动或失效",
                "The referenced message was moved or is unavailable",
            ),
            None,
            cx,
        );
    }

    /// 通知默认点击：前置主窗口并在阅读器中打开引用的邮件（与列表点击同一
    /// `select_message` 路径，不绕过任何业务权限）。
    pub(super) fn open_message_from_notification(
        &mut self,
        reference: &MailNotificationRef,
        folder_path: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref tray) = self.tray {
            tray.show_main_window();
        }
        self.close_modal(cx);
        self.main_view = MainContentView::Mail;
        self.right_mode = RightPaneMode::Reader;
        // 同步切到通知引用的目标账号 / 文件夹，避免列表仍停留在旧视图。
        if self.current_view != CurrentView::AccountFolder
            || self.selected_folder_id != reference.folder_id
        {
            self.select_folder(
                reference.account_id,
                reference.folder_id,
                folder_path.to_string(),
                cx,
            );
        }
        // 阅读器处于隐藏布局时自动弹出独立阅读窗，保证通知点击有可见落点。
        if self.reader_position == ReaderPosition::Hidden {
            self.open_message_in_window(
                reference.account_id,
                reference.message_id,
                reference.uid,
                true,
                folder_path,
                cx,
            );
            return;
        }
        // 新信通知对应的邮件在发布时仍未读；即使期间已被读过，
        // 传 unread=true 最多再发一次 SetSeen(true)，无副作用。
        self.select_message(
            reference.account_id,
            reference.message_id,
            reference.uid,
            true,
            folder_path,
            cx,
        );
    }

    /// 通知动作「标记为已读」：复用现有 `MailRequest::SetSeen` 路径。
    pub(super) fn mark_notification_message_read(
        &mut self,
        reference: &MailNotificationRef,
        folder_path: &str,
        cx: &mut Context<Self>,
    ) {
        self.sync_local_seen_state(reference.message_id, true);
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetSeen {
                    account_id: reference.account_id,
                    folder_path: folder_path.to_string(),
                    message_id: reference.message_id,
                    uid: reference.uid,
                    seen: true,
                });
            }
        }
        self.push_toast(
            "notify-action-done",
            ToastKind::Success,
            tr("已标记为已读", "Marked as read"),
            None,
            cx,
        );
        cx.notify();
    }

    /// 通知动作「回复 / 转发」：先打开引用的邮件，正文已缓存时直接进入写信
    /// （复用 `start_reply` / `start_forward`）；未缓存时给出提示，由用户在
    /// 阅读器中完成回复。
    pub(super) fn defer_notification_reply_or_forward(
        &mut self,
        reference: &MailNotificationRef,
        forward: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref tray) = self.tray {
            tray.show_main_window();
        }
        self.close_modal(cx);
        self.main_view = MainContentView::Mail;
        let folder_path = self
            .folders_by_account
            .get(&reference.account_id)
            .and_then(|folders| folders.iter().find(|f| f.id == reference.folder_id))
            .map(|f| f.path.clone());
        if let Some(folder_path) = folder_path {
            self.select_message(
                reference.account_id,
                reference.message_id,
                reference.uid,
                false,
                &folder_path,
                cx,
            );
        }
        // 本方法运行在 `HylkiApp::update` 内部（托盘轮询任务），写信窗口需要
        // `Window`，故在异步任务中延后执行（与 `TrayCommand::NewCompose` 同一模式）。
        let handle = self.window_handle;
        let entity = cx.entity();
        let message_id = reference.message_id;
        let has_worker = self.worker.is_some();
        let demo_mode = self.demo_mode;
        let mail_dir_switching = self.mail_dir_switching;
        let newest_first = self.prefs.thread_newest_first;
        let data_dir = config::data_dir();
        cx.spawn(async move |_, cx| {
            let cached = if demo_mode || mail_dir_switching || !has_worker {
                None
            } else {
                cx.background_executor()
                    .spawn(async move {
                        Self::load_cached_message_detail_in(&data_dir, message_id, newest_first)
                            .map(|(detail, _)| detail)
                    })
                    .await
            };
            let _ = handle.update(cx, |_, window, cx| {
                entity.update(cx, |this, cx| {
                    if this.app_locked {
                        return;
                    }
                    this.close_modal(cx);
                    this.main_view = MainContentView::Mail;
                    let detail = this
                        .selected_message
                        .as_ref()
                        .filter(|d| {
                            d.id == message_id
                                && !this.reader_session.selected_message_is_placeholder
                        })
                        .map(|d| (**d).clone())
                        .or(cached);
                    if let Some(detail) = detail {
                        if forward {
                            this.start_forward(&detail, window, cx);
                        } else {
                            this.start_reply(&detail, window, cx);
                        }
                    } else {
                        this.push_toast(
                            "notify-action-reply",
                            ToastKind::Info,
                            tr(
                                "邮件正文尚未加载，请在阅读器中回复",
                                "Message body not loaded yet. Please reply in the reader.",
                            ),
                            None,
                            cx,
                        );
                    }
                });
            });
        })
        .detach();
    }

    pub(crate) fn persist_app_lock_state_async(&self, locked: bool, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        let seq = super::state::app_lock_persist_coordinator().next_seq();
        let data_dir = config::data_dir();
        cx.background_executor()
            .spawn(async move {
                if let Err(err) = super::state::app_lock_persist_coordinator()
                    .persist_if_latest(seq, || app_lock::set_lock_persisted_in(&data_dir, locked))
                {
                    crate::app_log::log("WARN", "app_lock", &err);
                }
            })
            .detach();
    }

    pub(crate) fn has_app_lock_passcode(&self) -> bool {
        self.app_lock.app_lock_hash.is_some()
    }

    pub(crate) fn app_lock_hash_snapshot(&self) -> Option<String> {
        self.app_lock.app_lock_hash.clone()
    }

    pub(crate) fn apply_app_lock_hash(
        &mut self,
        new_hash: Option<String>,
        is_initial_setup: bool,
        cx: &mut Context<Self>,
    ) {
        self.app_lock.app_lock_hash = new_hash;
        if let Some(ref tray) = self.tray {
            tray.set_lock_enabled(self.app_lock.app_lock_hash.is_some());
        }
        if is_initial_setup && self.app_lock.app_lock_hash.is_some() {
            self.mutate_preferences(cx, |p| {
                if p.app_lock_idle_minutes == 0 {
                    p.app_lock_idle_minutes = 15;
                }
                if config::normalize_app_lock_background_timeout(&p.app_lock_background_timeout)
                    == "never"
                {
                    p.app_lock_background_timeout = "5".to_string();
                }
                p.app_lock_on_system_lock = true;
            });
        }
        self.app_lock
            .lock_tracker
            .reset_after_unlock(Instant::now());
        self.app_lock.lock_failed_attempts = 0;
        self.lock_cooldown_until = None;
        if self.app_lock.app_lock_hash.is_none() {
            let was_locked = self.app_locked;
            self.app_locked = false;
            self.sync_mcp_lock();
            self.lock_error = None;
            self.lock_verifying = false;
            self.persist_app_lock_state_async(false, cx);
            if was_locked {
                self.restore_settings_window_after_unlock(cx);
            }
        }
        cx.notify();
    }

    pub(super) fn app_lock_tick(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        if self.app_locked {
            if let Some(until) = self.lock_cooldown_until {
                if now >= until {
                    self.lock_cooldown_until = None;
                    self.lock_error = None;
                }
                cx.notify();
            }
            return;
        }
        if self.app_lock.app_lock_hash.is_none() {
            return;
        }
        let in_foreground = win_idle::is_current_process_foreground();
        let system_idle = if in_foreground
            || config::normalize_app_lock_background_timeout(
                &self.prefs.app_lock_background_timeout,
            ) == "never"
        {
            win_idle::system_idle_duration()
        } else {
            None
        };
        let settings_dialog_open = self
            .settings_window
            .as_ref()
            .is_some_and(|(_, entity)| entity.read(cx).file_dialog_open);
        let file_dialog_open = self.file_dialog_open || settings_dialog_open;
        let trigger = self.app_lock.lock_tracker.evaluate(AutoLockTickInput {
            now,
            has_passcode: true,
            is_locked: false,
            in_foreground,
            file_dialog_open,
            system_idle,
            idle_minutes: self.prefs.app_lock_idle_minutes,
            background_policy: BackgroundLockPolicy::from_pref_str(
                &self.prefs.app_lock_background_timeout,
            ),
        });
        if let Some(trigger) = trigger {
            crate::app_log::log(
                "INFO",
                "app_lock",
                &format!(
                    "自动锁定触发: reason={trigger:?}, in_foreground={in_foreground}, idle_minutes={}, bg_timeout={}",
                    self.prefs.app_lock_idle_minutes, self.prefs.app_lock_background_timeout
                ),
            );
            self.lock_app(cx);
        }
    }

    /// 解锁后恢复锁屏期间隐藏的独立设置窗口并前置。
    pub(super) fn restore_settings_window_after_unlock(&mut self, cx: &mut Context<Self>) {
        if self.app_locked {
            return;
        }
        let Some((handle, entity)) = self.settings_window.clone() else {
            return;
        };
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                set_settings_window_visible(window, true);
                window.activate_window();
                window.refresh();
                entity.update(cx, |_, cx| cx.notify());
            });
        });
    }

    pub(crate) fn lock_app(&mut self, cx: &mut Context<Self>) {
        if self.app_lock.app_lock_hash.is_none() || self.app_locked {
            return;
        }
        let is_composing = self.right_mode == RightPaneMode::Compose
            || self.compose_session.compose_split
            || (self.compose_detached && self.compose_window.is_some());
        if is_composing && self.compose_has_unsaved_content(cx) && !self.demo_mode {
            self.cancel_draft_autosave();
            self.save_local_draft(cx);
        }
        if self.compose_detached && self.compose_window.is_some() {
            self.app_lock.restore_detached_compose_on_unlock = true;
            self.close_compose_window(cx);
        }
        self.reader_session.pending_popout_message_ids.clear();
        self.reader_session.popout_sync_patches.clear();
        let popout_handles: Vec<AnyWindowHandle> = self
            .reader_session
            .popout_message_windows
            .drain()
            .map(|(_, h)| h)
            .collect();
        if !popout_handles.is_empty() {
            cx.defer(move |cx| {
                for handle in popout_handles {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            });
        }
        // 锁屏时隐藏而非销毁独立设置窗口，保留句柄与编辑状态，解锁成功后再恢复。
        if let Some((settings_handle, _)) = self.settings_window.clone() {
            self.settings_window_opening = false;
            cx.defer(move |cx| {
                let _ = settings_handle.update(cx, |_, window, _| {
                    set_settings_window_visible(window, false);
                });
            });
        } else {
            self.settings_window_opening = false;
        }

        self.app_locked = true;
        self.sync_mcp_lock();
        crate::app_log::log("INFO", "app_lock", "应用已进入锁定状态");
        self.persist_app_lock_state_async(true, cx);
        self.lock_error = None;
        self.lock_verifying = false;
        self.lock_input_needs_focus = true;
        self.pgp_passphrase_prompt = None;
        self.active_modal = ActiveModal::None;
        self.palette = None;
        self.palette_sub = None;
        self.sidebar_peek_open = false;
        self.main_menu_open = false;
        self.list_filter_open = false;
        self.webview.row_menu_entity_id = None;
        self.webview.row_menu_sub = None;
        self.webview.popup_occlusion_sources.clear();
        self.reader_popup_open = false;
        self.reader_translations.clear();
        self.reader_session.reader_translation_generation = self
            .reader_session
            .reader_translation_generation
            .wrapping_add(1);
        self.app_lock
            .lock_tracker
            .reset_after_unlock(Instant::now());

        #[cfg(windows)]
        {
            if let Some(ref host) = self.webview.reader_webview {
                host.set_popup_open(false, false);
                host.set_visible(false);
                host.try_suspend();
            }
            if let Some((_, ref host)) = self.compose_editor_webview {
                host.set_popup_open(false, false);
                host.set_visible(false);
                host.try_suspend();
            }
        }

        let handle = self.window_handle;
        let input = self.lock_passcode_input.clone();
        let pgp_input = self.pgp_passphrase_input.clone();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                input.update(cx, |s, cx| s.set_value("", window, cx));
                pgp_input.update(cx, |s, cx| s.set_value("", window, cx));
            });
        });
        cx.notify();
    }

    pub(crate) fn submit_unlock_passcode(&mut self, cx: &mut Context<Self>) {
        if !self.app_locked || self.lock_verifying {
            return;
        }
        let now = Instant::now();
        if let Some(until) = self.lock_cooldown_until {
            if until > now {
                let d = until.saturating_duration_since(now);
                let secs = d
                    .as_secs()
                    .saturating_add(if d.subsec_nanos() > 0 { 1 } else { 0 });
                self.lock_error = Some(SharedString::from(if current_locale() == UiLocale::EnUs {
                    format!("Too many failed attempts. Try again in {secs}s")
                } else {
                    format!("密码错误次数过多，请 {secs} 秒后再试")
                }));
                cx.notify();
                return;
            }
            self.lock_cooldown_until = None;
        }
        let passcode = self.lock_passcode_input.read(cx).value().to_string();
        if passcode.is_empty() {
            self.lock_error = Some(SharedString::from(tr(
                "请输入锁屏密码",
                "Please enter your lock passcode",
            )));
            self.lock_input_needs_focus = true;
            cx.notify();
            return;
        }
        let Some(stored_hash) = self.app_lock.app_lock_hash.clone() else {
            let was_locked = self.app_locked;
            self.app_locked = false;
            self.sync_mcp_lock();
            self.lock_error = None;
            if was_locked {
                self.restore_settings_window_after_unlock(cx);
            }
            cx.notify();
            return;
        };
        self.lock_verifying = true;
        self.lock_error = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let matched = cx
                .background_executor()
                .spawn(async move { app_lock::verify_passcode(&passcode, &stored_hash) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.lock_verifying = false;
                if !app.app_locked {
                    return;
                }
                let handle = app.window_handle;
                let input = app.lock_passcode_input.clone();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        input.update(cx, |s, cx| s.set_value("", window, cx));
                    });
                });
                if matched {
                    app.app_locked = false;
                    app.sync_mcp_lock();
                    app.persist_app_lock_state_async(false, cx);
                    app.app_lock.lock_failed_attempts = 0;
                    app.lock_cooldown_until = None;
                    app.lock_error = None;
                    app.app_lock.lock_tracker.reset_after_unlock(Instant::now());
                    app.restore_settings_window_after_unlock(cx);
                    if std::mem::take(&mut app.app_lock.restore_detached_compose_on_unlock) {
                        app.pop_out_compose(cx);
                    }
                } else {
                    app.app_lock.lock_failed_attempts =
                        app.app_lock.lock_failed_attempts.saturating_add(1);
                    let cooldown =
                        app_lock::unlock_cooldown_secs(app.app_lock.lock_failed_attempts);
                    if cooldown > 0 {
                        app.lock_cooldown_until =
                            Some(Instant::now() + Duration::from_secs(cooldown));
                        app.lock_error =
                            Some(SharedString::from(if current_locale() == UiLocale::EnUs {
                                format!("Too many failed attempts. Try again in {cooldown}s")
                            } else {
                                format!("密码错误次数过多，请 {cooldown} 秒后再试")
                            }));
                    } else {
                        app.lock_error = Some(SharedString::from(failed_unlock_feedback(
                            app.app_lock.lock_failed_attempts,
                        )));
                    }
                    app.lock_input_needs_focus = true;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 彻底退出应用（菜单「退出 Hylki」或托盘右键「退出 Hylki」入口）。
    pub(crate) fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let next_dark = !self.dark_mode;
        self.mutate_preferences(cx, |p| p.dark_mode = Some(next_dark));
        cx.notify();
    }

    /// 左栏当前是否处于 80px 图标窄轨：手动折叠、断点自动折叠，或专注模式的
    /// 图标轨任一成立（读取有效状态，对齐 Linux
    /// `rail_wanted = auto_rail || (focus ? focus.rail_sidebar : sidebar_collapsed)`）。
    pub(crate) fn sidebar_narrow(&self) -> bool {
        self.effective_state().sidebar.rail
    }

    /// P3：窄窗口浮层侧栏开关（中栏顶部按钮）。断点自动窄轨生效时不再原地
    /// 展开窄轨，而是打开 / 关闭覆盖在中栏之上的完整侧栏浮层（对齐 Linux
    /// toggle_sidebar：narrow 窗口下 toggle 只浮动 peek 面板，不落盘）。
    pub(crate) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        // 专注模式借用的图标轨同理：只浮动完整侧栏，不改布局也不落盘，
        // 退出专注后仍是用户自己的折叠状态。
        let borrowed_rail = self.focus_mode && self.effective_state().sidebar.rail;
        if self.auto_rail_active || borrowed_rail {
            cancel_sidebar_peek_close();
            self.sidebar_peek_open = !self.sidebar_peek_open;
            if !self.sidebar_peek_open {
                self.main_menu_open = false;
            }
            cx.notify();
            return;
        }
        self.sidebar_hidden = !self.sidebar_hidden;
        // 专注期间侧栏的折叠只是暂时的样子（对齐 Linux sidebar_layout_borrowed），
        // 不写回 `sidebar_collapsed`，退出专注后原手动状态照旧。
        if !self.focus_mode && self.prefs.remember_sidebar_collapsed {
            let collapsed = self.sidebar_hidden;
            self.mutate_preferences(cx, |p| p.sidebar_collapsed = collapsed);
        }
        cx.notify();
    }

    /// P3：关闭窄窗口浮层侧栏（导航 / 选择完成后调用，对齐 Linux
    /// close_sidebar_peek：在浮层里点完导航即收起，浮层不再遮挡中栏）。
    pub(crate) fn close_sidebar_peek(&mut self) {
        cancel_sidebar_peek_close();
        if self.sidebar_peek_open {
            self.sidebar_peek_open = false;
            self.main_menu_open = false;
        }
    }

    /// 遮罩触发收起：主菜单打开时豁免，并延迟 150ms 防抖（期间指针回到抽屉内即取消）。
    fn schedule_sidebar_peek_close(&mut self, cx: &mut Context<Self>) {
        if self.main_menu_open {
            return;
        }
        let generation = bump_sidebar_peek_close_generation();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            if SIDEBAR_PEEK_CLOSE_GENERATION.with(|current| current.get()) != generation {
                return;
            }
            let _ = this.update(cx, |app, cx| {
                if app.sidebar_peek_open && !app.main_menu_open {
                    app.sidebar_peek_open = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 审计第 9 项：专注模式「悬停图标栏时滑出完整侧边栏」。窄轨被指针扫过
    /// 时打开与窄窗口共用的浮层侧栏（导航选择或点击遮罩即收起，对齐 Linux
    /// `SidebarHoverEnter`）。
    pub(crate) fn hover_expand_sidebar(&mut self, cx: &mut Context<Self>) {
        // 指针每动一下都会进来一次：先按最便宜的条件早退。
        if self.sidebar_peek_open {
            cancel_sidebar_peek_close();
            return;
        }
        if !(self.focus_mode && self.prefs.focus_hover_expand) {
            return;
        }
        let sb = self.effective_state().sidebar;
        if !sb.visible || !sb.rail {
            return;
        }
        cancel_sidebar_peek_close();
        self.sidebar_peek_open = true;
        cx.notify();
    }

    // ---- L-2：三栏宽度拖拽与持久化 ----

    /// 当前左栏在界面上的实际宽度（窄轨模式为固定 80px，不参与拖拽）。
    pub(crate) fn sidebar_visual_width(&self) -> f32 {
        if self.sidebar_narrow() {
            sidebar::RAIL_WIDTH
        } else {
            self.sidebar_width
        }
    }

    /// 阅读器窗格可用宽度（第 10 项）：工具栏折叠按窗格而不是整个窗口宽度判定。
    /// 专注模式隐藏列表时列表不占宽；阅读器在下方时列表与阅读器等宽。
    pub(crate) fn reader_pane_width(&self, window: &Window) -> f32 {
        // 列表窗格是否占宽同样读有效状态（专注模式隐藏列表时不占宽）。
        let list_width = if self.effective_state().list.visible {
            self.list_session.list_width
        } else {
            0.0
        };
        crate::ui::reader_toolbar::pane_width(
            window.viewport_size().width.as_f32(),
            self.sidebar_visual_width(),
            list_width,
            self.reader_position == ReaderPosition::Below,
        )
    }

    /// 把当前三栏宽度写入偏好副本并排入异步序列化落盘队列（拖拽结束 / 退出时调用）。
    pub(super) fn persist_layout_prefs(&mut self) {
        self.prefs.sidebar_width = Some(self.sidebar_width);
        self.prefs.sidebar_unified_height = self.sidebar_unified_height;
        self.prefs.list_width = Some(self.list_session.list_width);
        self.prefs.list_below_height = Some(self.list_session.list_below_height);
        self.enqueue_preferences_save();
    }

    /// 宽度拖拽进行中调用：延迟 600ms 防抖落盘（对齐原版 mail_split.rs 的 SAVE_AFTER）。
    pub(super) fn schedule_layout_save(&mut self, cx: &mut Context<Self>) {
        self.list_session.layout_save_deadline = Some(Instant::now() + LAYOUT_SAVE_DEBOUNCE);
        if self.list_session.layout_save_scheduled {
            return;
        }
        self.list_session.layout_save_scheduled = true;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            // 返回 true 表示本轮应结束（无待写入或已完成写入；实体释放也结束）。
            let done = this
                .update(cx, |app, _cx| match app.list_session.layout_save_deadline {
                    None => true,
                    Some(deadline) => {
                        if Instant::now() >= deadline {
                            app.list_session.layout_save_deadline = None;
                            app.list_session.layout_save_scheduled = false;
                            app.persist_layout_prefs();
                            true
                        } else {
                            false
                        }
                    }
                })
                .unwrap_or(true);
            if done {
                break;
            }
        })
        .detach();
    }

    /// 左栏拖拽把手移动：宽度 = 指针 x − 内容行左缘，钳制 180~280。
    pub(super) fn on_sidebar_drag_move(
        &mut self,
        event: &DragMoveEvent<SidebarDrag>,
        cx: &mut Context<Self>,
    ) {
        let pointer_x = event.event.position.x.as_f32();
        let row_left = event.bounds.left().as_f32();
        let next = (pointer_x - row_left).clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
        if (next - self.sidebar_width).abs() < 0.01 {
            return;
        }
        self.sidebar_width = next;
        self.schedule_layout_save(cx);
        cx.notify();
    }

    /// 侧边栏上下分隔把手移动：上半区高度 = 指针 y − 中间容器上缘，
    /// 钳制在 `[SIDEBAR_UNIFIED_MIN_HEIGHT, container_height - SIDEBAR_LOWER_MIN_HEIGHT]`。
    pub(crate) fn on_sidebar_split_drag_move(
        &mut self,
        event: &DragMoveEvent<SidebarSplitDrag>,
        cx: &mut Context<Self>,
    ) {
        let pointer_y = event.event.position.y.as_f32();
        let container_top = event.bounds.top().as_f32();
        let container_height = event.bounds.size.height.as_f32();
        let next = clamp_sidebar_unified_height(pointer_y, container_top, container_height);
        if self
            .sidebar_unified_height
            .is_some_and(|prev| (next - prev).abs() < 0.01)
        {
            return;
        }
        self.sidebar_unified_height = Some(next);
        self.schedule_layout_save(cx);
        cx.notify();
    }

    /// 双击侧边栏上下分隔线：恢复统一导航区自适应内容高度并立即持久化清除覆盖值。
    pub(crate) fn reset_sidebar_unified_height(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_unified_height.is_none() && self.prefs.sidebar_unified_height.is_none() {
            return;
        }
        self.sidebar_unified_height = None;
        self.list_session.layout_save_deadline = None;
        self.persist_layout_prefs();
        cx.notify();
    }

    /// 列表 | 右栏分隔把手移动（Right 模式）：列表宽 = 指针 x − 行左缘 − 左栏宽，
    /// 右栏保底 READER_MIN_WIDTH；同时按迟滞阈值更新单行表格模式状态。
    pub(super) fn on_list_drag_move(
        &mut self,
        event: &DragMoveEvent<ListDrag>,
        cx: &mut Context<Self>,
    ) {
        let pointer_x = event.event.position.x.as_f32();
        let row_left = event.bounds.left().as_f32();
        let row_width = event.bounds.size.width.as_f32();
        let max_list =
            (row_width - self.sidebar_visual_width() - READER_MIN_WIDTH).max(LIST_MIN_WIDTH);
        let next =
            (pointer_x - row_left - self.sidebar_visual_width()).clamp(LIST_MIN_WIDTH, max_list);
        if (next - self.list_session.list_width).abs() < 0.01 {
            return;
        }
        self.list_session.list_width = next;
        // 原版迟滞：进入宽表格 ≥600，退出 <560，两侧留余量防拖拽抖动。
        self.list_wide = list_wide_next(self.list_wide, self.list_session.list_width);
        self.schedule_layout_save(cx);
        cx.notify();
    }

    /// 列表 | 下方阅读器分隔把手移动（Below 模式）：列表高 = 指针 y − 行上缘，
    /// 阅读器保底 BELOW_PANE_MIN_HEIGHT。
    pub(super) fn on_below_drag_move(
        &mut self,
        event: &DragMoveEvent<BelowDrag>,
        cx: &mut Context<Self>,
    ) {
        let pointer_y = event.event.position.y.as_f32();
        let row_top = event.bounds.top().as_f32();
        let row_height = event.bounds.size.height.as_f32();
        let max_list = (row_height - BELOW_PANE_MIN_HEIGHT).max(BELOW_LIST_MIN_HEIGHT);
        let next = (pointer_y - row_top).clamp(BELOW_LIST_MIN_HEIGHT, max_list);
        if (next - self.list_session.list_below_height).abs() < 0.01 {
            return;
        }
        self.list_session.list_below_height = next;
        self.schedule_layout_save(cx);
        cx.notify();
    }

    // ---- L-6：阅读器位置与专注模式 ----

    /// 阅读器 / 写信窗格是否位于窗口顶部（决定窗口控制按钮放阅读器顶栏还是列表顶栏，
    /// 对齐原版 controls_in_list：阅读器在下方或关闭时列表顶栏即窗口顶栏）。
    pub(crate) fn pane_at_window_top(&self) -> bool {
        self.focus_mode
            || self.main_view != MainContentView::Mail
            || self.right_mode == RightPaneMode::Welcome
            || self.reader_position == ReaderPosition::Right
    }

    /// 切换阅读器位置（菜单 / 快捷键入口），经统一 `mutate_preferences` 出口落盘。
    pub(crate) fn set_reader_position(&mut self, position: ReaderPosition, cx: &mut Context<Self>) {
        if self.reader_position == position {
            return;
        }
        self.mutate_preferences(cx, |p| p.reader_position = position.key().to_string());
        if position == ReaderPosition::Hidden {
            self.push_toast(
                "reader-hidden",
                ToastKind::Info,
                tr(
                    "阅读器已隐藏，按 Ctrl+Alt+1 重新打开",
                    "Reader hidden. Press Ctrl+Alt+1 to reopen.",
                ),
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// WP-10：欢迎向导设置主题深浅模式（`None` 跟随系统，`Some(true/false)` 暗/亮）。
    pub(crate) fn set_welcome_dark_mode(&mut self, mode: Option<bool>, cx: &mut Context<Self>) {
        self.mutate_preferences(cx, |p| p.dark_mode = mode);
        cx.notify();
    }

    /// WP-10：欢迎向导持久化偏好变更。
    pub(crate) fn save_welcome_prefs(&mut self, cx: &mut Context<Self>) {
        self.enqueue_preferences_save();
        cx.notify();
    }

    /// WP-10：完成欢迎向导，有账号则进入收件箱，无账号则进入演示模式。
    pub(crate) fn finish_welcome_wizard(&mut self, cx: &mut Context<Self>) {
        self.enqueue_preferences_save();
        if self.accounts.is_empty() {
            self.enter_demo_mode(cx);
        } else {
            self.right_mode = RightPaneMode::Reader;
            cx.notify();
        }
    }

    // ---- 审计第 9 项：专注模式的统一有效状态 ----

    /// 普通偏好 + 专注覆盖 + 是否处于专注 + 中栏实际宽度 → 侧栏与列表的有效
    /// 状态。完整侧栏、图标窄轨、悬浮侧栏与列表行 / 列头 / 摘要只读这一份结果，
    /// 不再各自读 `focus_*` 字段（对齐 Linux `src/app/focus.rs` 向三处推送有效
    /// 状态的做法）。
    pub(crate) fn effective_state(&self) -> crate::ui::effective_state::EffectiveState {
        use crate::ui::effective_state::{resolve, FocusListLayout, FocusOverrides, NormalLayout};
        let p = &self.prefs;
        let normal = NormalLayout {
            sidebar_collapsed: self.sidebar_hidden,
            auto_rail: self.auto_rail_active,
            show_accounts: self.show_accounts,
            rail_dots: p.rail_unread_dots,
            show_filters: p.sidebar_show_filtered,
            show_smart: p.sidebar_show_smart,
            show_tags: p.sidebar_show_tags,
            show_contacts: p.sidebar_show_contacts,
            show_attachments: p.sidebar_show_attachments,
            unified_inbox: p.unified_show_inbox,
            unified_unread: p.unified_show_unread,
            unified_starred: p.unified_show_starred,
            unified_sent: p.unified_show_sent,
            unified_drafts: p.unified_show_drafts,
            unified_archive: p.unified_show_archive,
            unified_junk: p.unified_show_junk,
            unified_trash: p.unified_show_trash,
            unified_snoozed: p.unified_show_snoozed,
            list_wide_layout: p.list_layout == "wide",
            list_wide_now: self.list_wide,
            list_show_headings: p.list_show_headings,
            list_preview_lines: p.list_preview_lines,
            show_avatars: p.show_avatars,
            compact_list: p.compact_list,
        };
        let focus = FocusOverrides {
            hide_sidebar: p.focus_hide_sidebar,
            hide_list: p.focus_hide_list,
            rail_sidebar: p.focus_rail_sidebar,
            rail_dots: p.focus_rail_dots,
            unread_counts: p.focus_unread_counts,
            hover_expand: p.focus_hover_expand,
            hide_accounts: p.focus_hide_accounts,
            fold_accounts: p.focus_fold_accounts,
            click_folds: p.focus_click_folds,
            fold_unified: p.focus_fold_unified,
            show_favorites: p.focus_show_favorites,
            show_filters: p.focus_show_filters,
            show_tags: p.focus_show_tags,
            show_contacts: p.focus_show_contacts,
            show_attachments: p.focus_show_attachments,
            show_inboxes: p.focus_show_inboxes,
            unified_starred: p.focus_unified_starred,
            unified_sent: p.focus_unified_sent,
            unified_drafts: p.focus_unified_drafts,
            unified_archive: p.focus_unified_archive,
            unified_junk: p.focus_unified_junk,
            unified_trash: p.focus_unified_trash,
            unified_snoozed: p.focus_unified_snoozed,
            list_header: p.focus_list_header,
            hide_avatars: p.focus_hide_avatars,
            hide_subject: p.focus_hide_subject,
            column_headings: p.focus_column_headings,
            hide_stars: p.focus_hide_stars,
            hide_attachment_icons: p.focus_hide_attachment_icons,
            preview_lines: p.focus_preview_lines,
            layout: FocusListLayout::from_key(&p.focus_layout),
            tags_below: p.focus_tags_below,
        };
        resolve(
            &normal,
            &focus,
            self.focus_mode,
            self.list_session.list_width,
        )
    }

    /// 专注模式的简化阅读视图：进入、退出以及在专注模式内修改「简化阅读视图」
    /// 都走同一套保存与恢复（第 9 项验收：专注内改偏好不得留下临时状态）。
    pub(super) fn sync_focus_reader_view(&mut self) {
        let wants_plain = self.focus_mode && self.prefs.focus_reader_view;
        match (wants_plain, self.focus_saved_prefer_plain) {
            (true, None) => {
                self.focus_saved_prefer_plain = Some(self.reader_session.reader_prefer_plain);
                self.reader_session.reader_prefer_plain = true;
            }
            (false, Some(prev)) => {
                self.reader_session.reader_prefer_plain = prev;
                self.focus_saved_prefer_plain = None;
            }
            _ => {}
        }
    }

    /// 专注模式「折叠账号为头像」下账号分区的当前展开态：只看本次专注里手动
    /// 展开过哪些，用户的持久折叠状态（`collapsed_accounts`）不受影响。
    pub(crate) fn focus_account_expanded(&self, account_id: u32) -> bool {
        self.focus_expanded_accounts.contains(&account_id)
    }

    /// 专注折叠账号时切换单个账号的展开态。
    pub(crate) fn toggle_focus_account_expanded(&mut self, account_id: u32) {
        if !self.focus_expanded_accounts.remove(&account_id) {
            self.focus_expanded_accounts.insert(account_id);
        }
    }

    /// 切换专注模式（会话级）：侧栏与列表的细项全部由 [`Self::effective_state`]
    /// 解析，这里只负责阅读视图与账号折叠这两项需要保存 / 恢复的临时状态。
    pub(crate) fn toggle_focus_mode(&mut self, cx: &mut Context<Self>) {
        self.focus_mode = !self.focus_mode;
        // 专注内的手动展开只在本次专注有效，进出都清空。
        self.focus_expanded_accounts.clear();
        self.sync_focus_reader_view();
        if self.focus_mode {
            // 专注「自动」布局按进入时的实际宽度重新起算宽度迟滞。
            self.list_wide = list_wide_next(self.list_wide, self.list_session.list_width);
            self.push_toast(
                "focus-mode",
                ToastKind::Info,
                tr(
                    "专注模式已开启（Ctrl+Shift+F 恢复）",
                    "Focus Mode enabled (Ctrl+Shift+F to exit)",
                ),
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// WP-05：设置窗口的专注模式开关（与快捷键 / 主菜单切换同一行为路径，
    /// 仅改运行时状态，不写偏好）。
    pub(crate) fn set_focus_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.focus_mode != on {
            self.toggle_focus_mode(cx);
        }
    }

    pub(crate) fn toggle_fullscreen(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        window.toggle_fullscreen();
    }

    /// F1 / ? 快捷键速查弹窗（原版同键可再次按下关闭）。
    pub(crate) fn open_shortcuts(&mut self, cx: &mut Context<Self>) {
        if self.active_modal == ActiveModal::Shortcuts {
            self.active_modal = ActiveModal::None;
        } else {
            self.active_modal = ActiveModal::Shortcuts;
        }
        cx.notify();
    }

    /// 「关于 Hylki」弹窗（对齐原版 win.about）。
    pub(crate) fn open_about(&mut self, cx: &mut Context<Self>) {
        self.active_modal = ActiveModal::About;
        cx.notify();
    }

    fn clear_pgp_passphrase_input(&self, focus: bool, cx: &mut Context<Self>) {
        let handle = self.window_handle;
        let input = self.pgp_passphrase_input.clone();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                input.update(cx, |s, cx| s.set_value("", window, cx));
                if focus {
                    input.focus_handle(cx).focus(window, cx);
                }
            });
        });
    }

    /// 打开 OpenPGP 私钥口令解锁弹窗（读信解密 / 发件重试共用）。
    pub(crate) fn activate_main_window(&self, cx: &mut Context<Self>) {
        let handle = self.window_handle;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, win, _| {
                win.activate_window();
            });
        });
    }

    pub(crate) fn open_pgp_passphrase_prompt(
        &mut self,
        purpose: PgpPassphrasePurpose,
        title: impl Into<SharedString>,
        detail: impl Into<SharedString>,
        error: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.pgp_passphrase_prompt = Some(PgpPassphrasePrompt {
            purpose,
            title: title.into(),
            detail: detail.into(),
            error,
        });
        self.clear_pgp_passphrase_input(true, cx);
        cx.notify();
    }

    /// 提交瞬时 OpenPGP 私钥口令并立即清空输入框。
    pub(crate) fn submit_pgp_passphrase(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.pgp_passphrase_prompt.clone() else {
            return;
        };
        let raw = self.pgp_passphrase_input.read(cx).value().to_string();
        if raw.is_empty() {
            if let Some(p) = self.pgp_passphrase_prompt.as_mut() {
                p.error = Some(SharedString::from(tr(
                    "请输入 OpenPGP 私钥口令",
                    "Please enter your OpenPGP passphrase",
                )));
            }
            self.clear_pgp_passphrase_input(true, cx);
            cx.notify();
            return;
        }
        let passphrase = kitemail_mail_core::pgp::TransientPassphrase::new(raw);
        self.clear_pgp_passphrase_input(false, cx);
        self.pgp_prompted_failures.remove(&prompt.purpose);
        self.pgp_passphrase_prompt = None;

        if let Some(ref w) = self.worker {
            match prompt.purpose {
                PgpPassphrasePurpose::DecryptMessage {
                    account_id,
                    message_id,
                } => {
                    super::reader_actions::clear_pending_body_if_matches(
                        &mut self.reader_session.pending_body_message_id,
                        message_id,
                    );
                    w.send(MailRequest::ReloadMessageBody {
                        account_id,
                        message_id,
                        pgp_passphrase: Some(passphrase),
                    });
                }
                PgpPassphrasePurpose::RetryOutbox {
                    account_id,
                    outbox_id,
                } => {
                    w.send(MailRequest::RetryOutboxItem {
                        account_id,
                        outbox_id,
                        pgp_passphrase: Some(passphrase),
                    });
                }
            }
        }
        cx.notify();
    }

    /// 取消 OpenPGP 口令解锁弹窗并立即清空输入框。
    pub(crate) fn cancel_pgp_passphrase_prompt(&mut self, cx: &mut Context<Self>) {
        if let Some(prompt) = self.pgp_passphrase_prompt.take() {
            self.pgp_prompted_failures.insert(prompt.purpose);
        }
        self.clear_pgp_passphrase_input(false, cx);
        cx.notify();
    }

    /// 检查 GitHub 最新发布；`manual` 为 true 时在关于浮层展示进度与结论。
    pub(crate) fn is_text_input_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.search_input.focus_handle(cx).is_focused(window)
            || self.compose_to.focus_handle(cx).is_focused(window)
            || self.compose_cc.focus_handle(cx).is_focused(window)
            || self.compose_bcc.focus_handle(cx).is_focused(window)
            || self.compose_from.focus_handle(cx).is_focused(window)
            || self.compose_reply_to.focus_handle(cx).is_focused(window)
            || self.compose_subject.focus_handle(cx).is_focused(window)
            || self.compose_body.focus_handle(cx).is_focused(window)
            || self.compose_link_text.focus_handle(cx).is_focused(window)
            || self.compose_link_url.focus_handle(cx).is_focused(window)
            || self
                .reader_session
                .reader_find_input
                .focus_handle(cx)
                .is_focused(window)
            || self.folder_action_input.focus_handle(cx).is_focused(window)
            || self.lock_passcode_input.focus_handle(cx).is_focused(window)
            || self
                .pgp_passphrase_input
                .focus_handle(cx)
                .is_focused(window)
    }

    /// 键盘方向键切换中栏下一封 (`delta = 1`) / 上一封 (`delta = -1`) 邮件。
    pub(super) fn build_send_toast_element(
        &self,
        compact_width: bool,
        p: &theme::HylkiPalette,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let model = self.active_send_toast_model()?;
        let token = model.token;
        let extra_target = model.first_extra_target;
        let ent_undo = cx.entity();
        let ent_now = cx.entity();
        let ent_recover = cx.entity();
        let ent_outbox = cx.entity();
        Some(toast::render_send_toast(
            &model,
            compact_width,
            p,
            move |window, cx| {
                ent_undo.update(cx, |this, cx| {
                    this.undo_pending_send_token(token, window, cx);
                });
            },
            move |_, cx| {
                ent_now.update(cx, |this, cx| {
                    this.commit_pending_send(token, cx);
                });
            },
            move |window, cx| {
                ent_recover.update(cx, |this, cx| {
                    this.recover_failed_pending_send(token, window, cx);
                });
            },
            move |_, cx| {
                ent_outbox.update(cx, |this, cx| {
                    this.outbox_expanded = true;
                    if let Some((aid, oid)) = extra_target {
                        this.focused_outbox_item = Some((aid, oid));
                    }
                    cx.notify();
                });
            },
        ))
    }

    pub(super) fn build_main_toast_elements(
        &self,
        compact_width: bool,
        p: &theme::HylkiPalette,
        cx: &mut Context<Self>,
    ) -> Vec<gpui_kit::AnyElement> {
        let visible = self.toast_hub.toasts.visible();
        if visible.is_empty() {
            return Vec::new();
        }
        let ent_act = cx.entity();
        let ent_dismiss = cx.entity();
        toast::render_toast_stack(
            &visible,
            compact_width,
            false,
            p,
            move |kind, key, window, cx| {
                ent_act.update(cx, |this, cx| {
                    this.handle_toast_action(kind, key, window, cx);
                });
            },
            move |key, _, cx| {
                ent_dismiss.update(cx, |this, cx| {
                    this.dismiss_toast(&key, cx);
                });
            },
        )
    }

    pub(crate) fn render_feedback_block(
        &self,
        compact_width: bool,
        p: &theme::HylkiPalette,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let send_el = self.build_send_toast_element(compact_width, p, cx);
        let toast_els = self.build_main_toast_elements(compact_width, p, cx);
        if send_el.is_none() && toast_els.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .w_full()
                .gap_1p5()
                .children(toast_els)
                .children(send_el)
                .into_any_element(),
        )
    }

    pub(crate) fn render_compose_window_toasts(
        &self,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let visible = self.toast_hub.compose_toasts.visible();
        if visible.is_empty() {
            return None;
        }
        let preview_webview = !self.compose_editor_is_fallback_native();
        let p = theme::current(cx);
        let ent_act = cx.entity();
        let ent_dismiss = cx.entity();
        let els = toast::render_toast_stack(
            &visible,
            false,
            false,
            &p,
            move |kind, key, window, cx| {
                ent_act.update(cx, |this, cx| {
                    this.handle_toast_action(kind, key, window, cx);
                });
            },
            move |key, _, cx| {
                ent_dismiss.update(cx, |this, cx| {
                    this.dismiss_compose_toast(&key, cx);
                });
            },
        );
        if preview_webview {
            return Some(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_center()
                    .border_t_1()
                    .border_color(p.border)
                    .bg(p.sidebar)
                    .children(
                        els.into_iter()
                            .map(|card| div().flex_1().min_w_0().max_w(px(480.0)).child(card)),
                    )
                    .into_any_element(),
            );
        }
        Some(
            div()
                .absolute()
                .bottom(px(14.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .px_4()
                .child(
                    v_flex()
                        .w_full()
                        .max_w(px(480.0))
                        .gap_1p5()
                        .occlude()
                        .children(els),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn render_settings_window_toasts(
        &self,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let visible = self.toast_hub.settings_toasts.visible();
        if visible.is_empty() {
            return None;
        }
        let p = theme::current(cx);
        let ent_act = cx.entity();
        let ent_dismiss = cx.entity();
        let els = toast::render_toast_stack(
            &visible,
            false,
            true,
            &p,
            move |kind, key, window, cx| {
                ent_act.update(cx, |this, cx| {
                    this.handle_toast_action(kind, key, window, cx);
                });
            },
            move |key, _, cx| {
                ent_dismiss.update(cx, |this, cx| {
                    this.dismiss_settings_toast(&key, cx);
                });
            },
        );
        Some(
            div()
                .absolute()
                .bottom(px(16.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .px_4()
                .child(
                    v_flex()
                        .w_full()
                        .max_w(px(540.0))
                        .gap_1p5()
                        .occlude()
                        .children(els),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_status_bar(
        &self,
        top: bool,
        p: &theme::HylkiPalette,
        _cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let border = p.border;
        let muted_fg = p.text_muted;
        let status_update_progress = self.update.downloading.then(|| {
            let (_, ratio) = format_update_download_progress(self.update.download_progress);
            let pct_label = ratio
                .map(|r| SharedString::from(format!("{}%", ((r * 100.0).round() as u32).min(100))));
            (ratio, pct_label)
        });
        h_flex()
            .min_h(px(24.0))
            .py_0p5()
            .flex_shrink_0()
            .px_3()
            .gap_3()
            .items_center()
            .when(top, |el| el.border_b_1())
            .when(!top, |el| el.border_t_1())
            .border_color(border)
            .bg(p.sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(muted_fg)
                    .truncate()
                    .child(self.toast_hub.status_line.clone()),
            )
            .when_some(status_update_progress, |bar, (ratio, pct_label)| {
                bar.child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_1p5()
                        .child(div().w(px(96.0)).child(render_update_progress_bar(
                            ratio,
                            px(4.0),
                            p.accent,
                            border,
                        )))
                        .when_some(pct_label, |row, pct| {
                            row.child(div().text_xs().text_color(muted_fg).child(pct))
                        }),
                )
            })
            .into_any_element()
    }

    pub(crate) fn handle_tag_shortcut(
        &mut self,
        shortcut_num: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.allows_single_key_shortcut(
            window,
            cx,
            self.prefs.single_key_shortcuts && !self.demo_mode,
        ) {
            return;
        }
        let Some(tag_name) = self
            .available_tags
            .iter()
            .find(|t| t.shortcut == Some(shortcut_num))
            .map(|t| t.name.clone())
        else {
            return;
        };
        if let Some(detail) = self.selected_message.as_ref() {
            let account_id = detail.account_id;
            let message_id = detail.id;
            self.toggle_message_tag(account_id, message_id, &tag_name, cx);
        }
    }
}

impl Render for HylkiApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.last_rem_scale != self.prefs.ui_text_scale_percent {
            let scale = config::clamp_ui_text_scale(self.prefs.ui_text_scale_percent);
            window.set_rem_size(px(16.0 * scale as f32 / 100.0));
            self.last_rem_scale = scale;
        }
        if self.app_locked {
            #[cfg(windows)]
            {
                let reader_host = self.webview.reader_webview.clone();
                let compose_host = self
                    .compose_editor_webview
                    .as_ref()
                    .map(|(_, host)| host.clone());
                if reader_host.is_some() || compose_host.is_some() {
                    cx.defer_in(window, move |_, _, _| {
                        if let Some(host) = reader_host {
                            host.set_visible(false);
                            host.try_suspend();
                        }
                        if let Some(host) = compose_host {
                            host.set_visible(false);
                            host.try_suspend();
                        }
                    });
                }
            }
            return lock_screen::render(self, window, cx);
        }
        self.retain_current_reader_text_states();
        // P3：半屏自动窄轨断点（对齐 Linux adw::Breakpoint MaxWidth 1094px）。
        // gpui 无断点组件，沿用现有 render 帧读取 viewport 的模式（与
        // preferences/reader 相同）：窗口 resize 必然触发重渲染，此处仅在跨越
        // 断点时翻转状态，不每帧改状态。自动折叠不覆盖手动偏好 `sidebar_hidden`。
        let viewport_w = window.viewport_size().width.as_f32();
        let auto_rail = auto_rail_next(viewport_w);
        if auto_rail != self.auto_rail_active {
            self.auto_rail_active = auto_rail;
            // 扩回宽窗口时收起浮层并还原为分栏侧栏（对齐 Linux AutoRail(false)）。
            if !auto_rail {
                self.sidebar_peek_open = false;
            }
        }
        self.prune_unmounted_occlusion(None, None);
        #[cfg(windows)]
        if !self.webview.reader_webview_warmup_scheduled && self.webview.reader_webview.is_none() {
            self.webview.reader_webview_warmup_scheduled = true;
            let handle = self.window_handle;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                cx.update(|cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |app, cx| {
                            let _ = app.ensure_reader_webview(window, cx);
                        });
                    });
                });
            })
            .detach();
        }
        #[cfg(windows)]
        if self.selected_message.is_none() {
            self.webview.reader_webview_is_thread = false;
            self.webview.reader_thread_synced_folds = None;
            self.webview.reader_thread_synced_meta = None;
            self.webview.reader_thread_scroll_anchor = None;
            if self.webview.reader_webview_key.take().is_some() {
                if let Some(host) = self.webview.reader_webview.clone() {
                    cx.defer_in(window, move |this, _, _| {
                        if this.webview.reader_webview_key.is_none() {
                            if host.retire_for_remote_reload(false) {
                                this.webview.reader_webview = None;
                            } else {
                                host.unload_and_suspend();
                            }
                        }
                    });
                }
            }
        }
        #[cfg(windows)]
        {
            let base_visible = self.reader_webview_base_visible();
            let should_suspend = !self.reader_popup_open
                && (self.main_view != MainContentView::Mail
                    || self.reader_position == ReaderPosition::Hidden);
            if let Some(host) = self.webview.reader_webview.clone() {
                let visible = base_visible && !self.reader_webview_yields_to_popup();
                if !visible {
                    cx.defer_in(window, move |_, _, _| {
                        host.set_visible(false);
                        if should_suspend {
                            host.try_suspend();
                        }
                    });
                }
            }
            if let Some((host_window, host)) = self.compose_editor_webview.clone() {
                let in_main_window = host_window == self.window_handle;
                let active = self.compose_session.inline_image_preview_id.is_none()
                    && !self.reader_popup_open
                    && !self.mail_dir_switching
                    && !self.app_locked
                    && self.pgp_passphrase_prompt.is_none()
                    && if self.compose_detached {
                        self.compose_window == Some(host_window)
                    } else {
                        in_main_window
                            && self.main_view == MainContentView::Mail
                            && self.right_mode == RightPaneMode::Compose
                            && self.reader_position != ReaderPosition::Hidden
                            && self.active_modal == ActiveModal::None
                            && self.list_session.pending_empty_folder.is_none()
                            && self.list_session.pending_remove_account.is_none()
                            && self.print_preview.is_none()
                            && !self.sidebar_peek_open
                            && self.reader_session.drawer_image_preview.is_none()
                            && !self.reader_webview_yields_to_popup()
                    };
                if !active {
                    let should_suspend_compose = !self.reader_popup_open
                        && (self.main_view != MainContentView::Mail
                            || self.right_mode != RightPaneMode::Compose
                            || self.reader_position == ReaderPosition::Hidden);
                    cx.defer_in(window, move |_, _, _| {
                        host.set_visible(false);
                        if should_suspend_compose {
                            host.try_suspend();
                        }
                    });
                }
            }
        }
        // 避坑清单第 4 条：先把语义色 Copy 成局部变量再构建 UI。
        let p = theme::current(cx);
        let border = p.border;
        // F-3：撤销条过期（15 秒）时顺手清理（定时器负责主动通知）。
        if self
            .list_session
            .last_move_undo
            .as_ref()
            .is_some_and(|r| r.at.elapsed() > Duration::from_secs(UNDO_TTL_SECS))
        {
            self.list_session.last_move_undo = None;
        }

        // 审计第 9 项：整栏是否显示、连同窄轨形态都由有效状态决定
        // （整栏隐藏优先于图标轨 / 折叠等细项）。
        let sidebar_eff = self.effective_state().sidebar;
        let sidebar_el = if !sidebar_eff.visible {
            None
        } else if sidebar_eff.rail {
            // 折叠为 80px 图标窄轨（对齐原版 rail），不再整体移除左栏；
            // 断点自动窄轨与手动折叠共用同一窄轨形态。
            Some(sidebar::render_collapsed(self, cx))
        } else {
            Some(sidebar::render(self, cx))
        };
        // P3：浮层侧栏渲染参数（仅断点窄轨下打开；专注模式隐藏左栏时不渲染）。
        let peek_open = self.sidebar_peek_open && sidebar_el.is_some();
        let peek_w = peek_sidebar_width(self.sidebar_width, viewport_w);

        // 主内容区路由（方案文档五.1）：Gallery / Contacts 保留左栏，
        // 中栏 + 右栏区域整体替换为对应组件。
        let body = match self.main_view {
            MainContentView::Mail => self.render_mail_body(window, cx, sidebar_el),
            MainContentView::Gallery => {
                let win_controls =
                    window_controls::render_window_controls("gallery-wc", window, cx);
                let gallery_el = match self.gallery.clone() {
                    Some(entity) => div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .h_full()
                        .child(entity)
                        .child(
                            h_flex()
                                .absolute()
                                .top_0()
                                .right_0()
                                .h(px(window_controls::HEADER_HEIGHT))
                                .items_center()
                                .child(win_controls),
                        )
                        .into_any_element(),
                    None => div().flex_1().into_any_element(),
                };
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar_el)
                    .child(gallery_el)
                    .into_any_element()
            }
            MainContentView::Contacts => {
                let win_controls =
                    window_controls::render_window_controls("contacts-wc", window, cx);
                let contacts_el = match self.contacts.clone() {
                    Some(entity) => div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .h_full()
                        .child(entity)
                        .child(
                            h_flex()
                                .absolute()
                                .top_0()
                                .right_0()
                                .h(px(window_controls::HEADER_HEIGHT))
                                .items_center()
                                .child(win_controls),
                        )
                        .into_any_element(),
                    None => div().flex_1().into_any_element(),
                };
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar_el)
                    .child(contacts_el)
                    .into_any_element()
            }
        };

        let status_top = self.prefs.status_bar_top;
        let reserved_strip = self.uses_reserved_feedback_strip();
        let list_pane_feedback = self.uses_list_pane_feedback();
        let overlay_feedback = if !reserved_strip && !list_pane_feedback {
            self.render_feedback_block(false, &p, cx)
        } else {
            None
        };
        let reserved_send_el = if reserved_strip {
            self.build_send_toast_element(false, &p, cx)
        } else {
            None
        };
        let reserved_toast_els = if reserved_strip {
            self.build_main_toast_elements(false, &p, cx)
        } else {
            Vec::new()
        };
        let has_status_bar = !self.toast_hub.status_line.is_empty() || self.update.downloading;
        let overlay_bottom_offset = if !status_top && has_status_bar {
            36.0
        } else {
            14.0
        };
        if !cx.has_global::<SearchKeystrokeTracker>() {
            cx.set_global(SearchKeystrokeTracker::default());
            cx.intercept_keystrokes(|event, window, cx| {
                let mods = event.keystroke.modifiers;
                let key = event.keystroke.key.as_str();
                let trigger = if key == "/" && !mods.control && !mods.alt && !mods.platform {
                    Some(SearchTrigger::Slash)
                } else if key.eq_ignore_ascii_case("f")
                    && mods.control
                    && !mods.shift
                    && !mods.alt
                    && !mods.platform
                {
                    Some(SearchTrigger::CtrlF)
                } else {
                    None
                };
                if cx.has_global::<SearchKeystrokeTracker>() {
                    cx.global_mut::<SearchKeystrokeTracker>().last =
                        trigger.map(|t| (window.window_handle(), t));
                }
            })
            .detach();
        }
        if window.focused(cx).is_none() {
            self.focus_handle.focus(window, cx);
        }
        let mut root = v_flex()
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(p.canvas)
            .text_color(p.text)
            .capture_any_mouse_down(cx.listener(|this, _, window, _cx| {
                #[cfg(windows)]
                {
                    crate::webview_host::WebViewHost::reclaim_focus_if_child(window);
                    this.cancel_compose_editor_pending_focus();
                }
                let _ = (this, window);
            }))
            .when(status_top && has_status_bar, |el| {
                el.child(self.render_status_bar(true, &p, cx))
            })
            .child(body)
            .when_some(overlay_feedback, |el, block| {
                el.child(
                    div()
                        .absolute()
                        .bottom(px(overlay_bottom_offset))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .px_4()
                        .child(div().w_full().max_w(px(480.0)).occlude().child(block)),
                )
            })
            // 「清空文件夹」居中危险确认弹窗（右键 Trash / Junk 触发，取消优先，Esc 取消）。
            .when_some(self.list_session.pending_empty_folder.as_ref(), |el, pending| {
                let (_, _, _, name) = pending.clone();
                el.child(
                    div()
                        .id("empty-folder-modal-backdrop")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .bg(black().opacity(0.42))
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.cancel_empty_folder(cx);
                            }),
                        )
                        .child(
                            h_flex().size_full().items_center().justify_center().child(
                                v_flex()
                                    .w(px(420.0))
                                    .p_5()
                                    .gap_3()
                                    .bg(p.surface)
                                    .rounded(px(12.0))
                                    .border_1()
                                    .border_color(border)
                                    .shadow_xl()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(SharedString::from(
                                                if current_locale() == UiLocale::EnUs {
                                                    format!("Empty folder \"{name}\"?")
                                                } else {
                                                    format!("清空文件夹「{name}」？")
                                                },
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child(tr(
                                                "其中的全部邮件将被永久删除，且无法恢复。",
                                                "All messages inside will be permanently deleted and cannot be recovered.",
                                            )),
                                    )
                                    .child(
                                        h_flex()
                                            .pt_2()
                                            .gap_2()
                                            .justify_end()
                                            .child(
                                                Button::new("empty-folder-cancel")
                                                    .outline()
                                                    .compact()
                                                    .label(tr("取消", "Cancel"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.cancel_empty_folder(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("empty-folder-confirm")
                                                    .danger()
                                                    .compact()
                                                    .label(tr("确认清空", "Empty"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_empty_folder(cx);
                                                    })),
                                            ),
                                    ),
                            ),
                        ),
                )
            })
            // 「移除账号」居中危险确认弹窗（侧栏账号右键触发，取消优先，Esc 取消）。
            .when_some(self.list_session.pending_remove_account.as_ref(), |el, pending| {
                let (_, label) = pending.clone();
                el.child(
                    div()
                        .id("remove-account-modal-backdrop")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .bg(black().opacity(0.42))
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.cancel_remove_account(cx);
                            }),
                        )
                        .child(
                            h_flex().size_full().items_center().justify_center().child(
                                v_flex()
                                    .w(px(440.0))
                                    .p_5()
                                    .gap_3()
                                    .bg(p.surface)
                                    .rounded(px(12.0))
                                    .border_1()
                                    .border_color(border)
                                    .shadow_xl()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(SharedString::from(
                                                if current_locale() == UiLocale::EnUs {
                                                    format!("Remove mail account \"{label}\"?")
                                                } else {
                                                    format!("移除邮箱账号「{label}」？")
                                                },
                                            )),
                                    )
                                    .child(div().text_xs().text_color(p.text_muted).child(tr(
                                        "将删除本地邮件缓存、配置与凭据管理器中的密钥，不影响服务器上的邮件。",
                                        "Local mail cache, settings, and stored credentials will be removed. Server messages are unaffected.",
                                    )))
                                    .child(
                                        h_flex()
                                            .pt_2()
                                            .gap_2()
                                            .justify_end()
                                            .child(
                                                Button::new("remove-account-cancel")
                                                    .outline()
                                                    .compact()
                                                    .label(tr("取消", "Cancel"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.cancel_remove_account(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("remove-account-confirm")
                                                    .danger()
                                                    .compact()
                                                    .label(tr("确认移除", "Remove"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_remove_account(cx);
                                                    })),
                                            ),
                                    ),
                            ),
                        ),
                )
            })
            // P3：窄窗口浮层侧栏（对齐 Linux sidebar_peek：完整侧栏从窄轨右缘
            // 滑出、盖在中栏列表 / 阅读器之上；导航选择后由各入口自动关闭）。
            // WP-01：浮层下方先铺全屏半透明遮罩（对齐 Linux OverlaySplitView 的
            // scrim），点击遮罩任意区域收起抽屉；侧边栏浮层后挂、绘制在遮罩之上。
            .when(peek_open, |el| {
                el.child(
                    div()
                        .id("sidebar-peek-scrim")
                        .occlude()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(sidebar::RAIL_WIDTH))
                        .right_0()
                        .bg(black().opacity(0.18))
                        .when(self.focus_mode && self.prefs.focus_hover_expand, |scrim| {
                            scrim.on_mouse_move(cx.listener(|this, _, _, cx| {
                                this.schedule_sidebar_peek_close(cx);
                            }))
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.schedule_sidebar_peek_close(cx);
                            }),
                        ),
                )
                .child(
                    div()
                        .id("sidebar-peek-drawer")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(sidebar::RAIL_WIDTH))
                        .w(px(peek_w))
                        .shadow_xl()
                        .bg(p.sidebar)
                        .on_mouse_move(cx.listener(|_, _, _, _| {
                            cancel_sidebar_peek_close();
                        }))
                        .child(sidebar::render(&*self, cx)),
                )
            })
            // L-2：三栏拖拽把手的移动监听（把手元素只负责发起拖拽，宽度更新在此完成），
            // 挂在根节点上使 Mail / Gallery / Contacts 等任意视图下的侧栏把手都生效。
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<SidebarDrag>, _, cx| {
                this.on_sidebar_drag_move(event, cx);
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<ListDrag>, _, cx| {
                this.on_list_drag_move(event, cx);
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<BelowDrag>, _, cx| {
                this.on_below_drag_move(event, cx);
            }))
            .when(!status_top && has_status_bar, |el| {
                el.child(self.render_status_bar(false, &p, cx))
            })
            .when(reserved_strip, |el| {
                let strip_h = toast::feedback_strip_height(self.prefs.ui_text_scale_percent);
                let has_send = reserved_send_el.is_some();
                let toast_slots = if has_send {
                    if viewport_w >= 640.0 {
                        1
                    } else {
                        0
                    }
                } else {
                    2
                };
                el.child(
                    h_flex()
                        .w_full()
                        .h(px(strip_h))
                        .flex_shrink_0()
                        .px_3()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .justify_center()
                        .border_t_1()
                        .border_color(border)
                        .bg(p.sidebar)
                        .when_some(reserved_send_el, |row, card| {
                            row.child(div().flex_1().min_w_0().max_w(px(520.0)).child(card))
                        })
                        .children(
                            reserved_toast_els
                                .into_iter()
                                .take(toast_slots)
                                .map(|card| div().flex_1().min_w_0().max_w(px(480.0)).child(card)),
                        ),
                )
            })
            // 全局快捷键动作（键绑定注册在 main.rs，方案文档五.3）。
            .on_action(cx.listener(|this, _: &NewCompose, window, cx| {
                // 浮层打开时不响应（先 Esc 关闭），避免动作穿透。
                if !this.has_blocking_overlay() {
                    this.main_view = MainContentView::Mail;
                    this.start_new_compose(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                if this.blocking_overlay_flags().allows_command_palette_toggle() {
                    if this.active_modal == ActiveModal::CommandPalette {
                        this.close_modal(cx);
                    } else {
                        this.open_command_palette(window, cx, false);
                    }
                }
            }))
            // Ctrl+Shift+K：命令面板预填 `>`，仅筛选操作命令。
            .on_action(cx.listener(|this, _: &OpenCommandPaletteActions, window, cx| {
                if !this.has_blocking_overlay() {
                    this.open_command_palette(window, cx, true);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                // 仅三栏视图且无浮层时：`/` 聚焦中栏邮件列表搜索；`Ctrl+F` 在阅读器可见且有选中邮件时
                // 触发阅读器页内查找（含 WebView2 透传），无打开邮件或已在搜索框内时回退到邮件列表搜索。
                let trigger = if cx.has_global::<SearchKeystrokeTracker>() {
                    let tracker = cx.global_mut::<SearchKeystrokeTracker>();
                    let current = window.window_handle();
                    match tracker.last.take() {
                        Some((handle, t)) if handle == current => Some(t),
                        _ => None,
                    }
                } else {
                    None
                }
                .unwrap_or(SearchTrigger::Other);
                let reader_visible_with_message = this.right_mode == RightPaneMode::Reader
                    && this.reader_position != ReaderPosition::Hidden
                    && this.selected_message.is_some();
                let list_visible = this.effective_state().list.visible;
                let list_search_focused = this.search_input.focus_handle(cx).is_focused(window);
                match resolve_focus_search_target(
                    trigger,
                    this.main_view == MainContentView::Mail,
                    this.has_blocking_overlay(),
                    this.reader_session.reader_find_open,
                    reader_visible_with_message,
                    list_visible,
                    list_search_focused,
                ) {
                    SearchTarget::ReaderFind => {
                        this.reader_session.reader_find_open = true;
                        this.reader_session.reader_find_query = this
                            .reader_session
                            .reader_find_input
                            .read(cx)
                            .value()
                            .to_string();
                        this.reader_session
                            .reader_find_input
                            .update(cx, |state, cx| {
                                state.focus(window, cx);
                            });
                        this.refresh_reader_find_highlights(cx);
                    }
                    SearchTarget::MessageListSearch => {
                        this.open_search(window, cx);
                    }
                    SearchTarget::None => {}
                }
            }))
            .on_action(cx.listener(|this, _: &RefreshAllAccounts, _window, cx| {
                if !this.has_blocking_overlay() {
                    this.refresh_all(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SendCompose, window, cx| {
                if !this.has_blocking_overlay()
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Compose
                {
                    this.send_compose_with_window(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SaveComposeDraft, _window, cx| {
                if !this.has_blocking_overlay() && this.has_active_compose() {
                    this.save_local_draft(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenPreferences, window, cx| {
                if !this.has_blocking_overlay() {
                    this.open_preferences(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuitApp, _window, cx| {
                this.quit_app(cx);
            }))
            .on_action(cx.listener(|this, _: &LockApp, _window, cx| {
                if !this.app_locked && this.has_app_lock_passcode() {
                    this.lock_app(cx);
                }
            }))
            // F11 全屏切换（不设浮层守卫：全屏与浮层互不干扰）。
            .on_action(cx.listener(|this, _: &ToggleFullscreen, window, cx| {
                this.toggle_fullscreen(window, cx);
            }))
            // Ctrl+Shift+A 显示 / 隐藏账号列表（对齐原版 show-accounts）。
            .on_action(cx.listener(|this, _: &ToggleAccountsList, _window, cx| {
                if !this.has_blocking_overlay() {
                    this.toggle_accounts_list(cx);
                }
            }))
            // L-6：阅读器位置（Ctrl+Alt+1/2/3，对齐原版 reading-pane 单选动作）。
            .on_action(cx.listener(|this, _: &SetReaderPositionRight, _window, cx| {
                if !this.has_blocking_overlay() {
                    this.set_reader_position(ReaderPosition::Right, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SetReaderPositionBelow, _window, cx| {
                if !this.has_blocking_overlay() {
                    this.set_reader_position(ReaderPosition::Below, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SetReaderPositionHidden, _window, cx| {
                if !this.has_blocking_overlay() {
                    this.set_reader_position(ReaderPosition::Hidden, cx);
                }
            }))
            // L-6：专注模式开关（Ctrl+Shift+F，对齐原版 focus-mode）。
            .on_action(cx.listener(|this, _: &ToggleFocusMode, _window, cx| {
                if !this.has_blocking_overlay() {
                    this.toggle_focus_mode(cx);
                }
            }))
            // F1 / ? 快捷键速查：无浮层或仅在速查浮层时响应（同键再按关闭）。
            .on_action(cx.listener(|this, _: &OpenShortcutsWindow, _window, cx| {
                if this.blocking_overlay_flags().allows_shortcuts_toggle() {
                    this.open_shortcuts(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &DeleteSelectedMessage, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    if this.selected_message_ids.len() > 1 {
                        this.batch_delete(cx);
                    } else {
                        this.delete_selected(cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SelectNextMessage, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    this.select_adjacent_message(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SelectPrevMessage, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    this.select_adjacent_message(-1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SelectAllMessages, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    this.select_all_visible_messages(cx);
                }
            }))
            // F-3：Ctrl+Z 撤销最近一次移动 / 删除 / 归档（条件与 DeleteSelectedMessage 一致）。
            .on_action(cx.listener(|this, _: &UndoLastMove, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    this.undo_last_move(cx);
                }
            }))
            // 阅读器缩放快捷键（Ctrl+= / Ctrl+- / Ctrl+0，复用现有持久化路径）。
            .on_action(cx.listener(|this, _: &ZoomIn, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    this.adjust_reader_zoom(10, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    this.adjust_reader_zoom(-10, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    this.set_reader_zoom(100, cx);
                }
            }))
            // ---- F-1 阶段三：组合键动作（始终生效，不受单键偏好控制）----
            // Ctrl+R 回复当前邮件（原 RefreshAllAccounts 语义移除，刷新仅保留 F5）。
            .on_action(cx.listener(|this, _: &ReplyCurrent, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    if let Some(detail) = this.selected_message.clone() {
                        this.start_reply(&detail, window, cx);
                    }
                }
            }))
            // Ctrl+Shift+R 回复全部。
            .on_action(cx.listener(|this, _: &ReplyAllCurrent, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    if let Some(detail) = this.selected_message.clone() {
                        this.start_reply_all(&detail, window, cx);
                    }
                }
            }))
            // Ctrl+U 查看原文（再按返回正文，复用 toggle_raw_source 的切换语义）。
            .on_action(cx.listener(|this, _: &ViewMessageSource, window, cx| {
                if this.allows_reader_shortcut(window, cx) {
                    if let Some(detail) = this.selected_message.clone() {
                        this.toggle_raw_source(detail.id, cx);
                    }
                }
            }))
            // ---- F-1 阶段三：单键动作（single_key_guard_allows 含偏好开关检查）----
            .on_action(cx.listener(|this, _: &SingleKeyNextMessage, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    this.select_adjacent_message(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyPrevMessage, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    this.select_adjacent_message(-1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyReply, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    if let Some(detail) = this.selected_message.clone() {
                        this.start_reply(&detail, window, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyReplyAll, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    if let Some(detail) = this.selected_message.clone() {
                        this.start_reply_all(&detail, window, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyForward, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    if let Some(detail) = this.selected_message.clone() {
                        this.start_forward(&detail, window, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyArchive, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    match resolve_single_key_dispatch(this.selected_message_ids.len()) {
                        SingleKeyDispatch::Batch => this.batch_archive(cx),
                        SingleKeyDispatch::Single => this.archive_selected(cx),
                    }
                }
            }))
            // d / Backspace 删除：多选时走批量删除（与 DeleteSelectedMessage 一致）。
            .on_action(cx.listener(|this, _: &SingleKeyDelete, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    match resolve_single_key_dispatch(this.selected_message_ids.len()) {
                        SingleKeyDispatch::Batch => this.batch_delete(cx),
                        SingleKeyDispatch::Single => this.delete_selected(cx),
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyMarkSpam, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    match resolve_single_key_dispatch(this.selected_message_ids.len()) {
                        SingleKeyDispatch::Batch => this.batch_mark_spam(cx),
                        SingleKeyDispatch::Single => this.mark_spam_selected(cx),
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyToggleStar, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    match resolve_single_key_dispatch(this.selected_message_ids.len()) {
                        SingleKeyDispatch::Batch => this.batch_toggle_flagged(cx),
                        SingleKeyDispatch::Single => {
                            if let Some(detail) = this.selected_message.clone() {
                                this.toggle_flagged(&detail, cx);
                            }
                        }
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyToggleRead, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    match resolve_single_key_dispatch(this.selected_message_ids.len()) {
                        SingleKeyDispatch::Batch => this.batch_toggle_read(cx),
                        SingleKeyDispatch::Single => this.toggle_message_seen(cx),
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyCompose, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    this.start_new_compose(window, cx);
                }
            }))
            // u 返回列表：清空选中锚点，阅读态回到「选择一封邮件查看正文」空态。
            .on_action(cx.listener(|this, _: &SingleKeyBackToList, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts)
                    && this.selected_message.take().is_some()
                {
                    this.bump_selected_detail_rev();
                    cx.notify();
                }
            }))
            // w / b 会话内下一张 / 上一张卡片。
            .on_action(cx.listener(|this, _: &SingleKeyNextCard, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    this.step_thread_card(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyPrevCard, window, cx| {
                if this.allows_single_key_shortcut(window, cx, this.prefs.single_key_shortcuts) {
                    this.step_thread_card(-1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleTagShortcut1, window, cx| {
                this.handle_tag_shortcut(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTagShortcut2, window, cx| {
                this.handle_tag_shortcut(2, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTagShortcut3, window, cx| {
                this.handle_tag_shortcut(3, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTagShortcut4, window, cx| {
                this.handle_tag_shortcut(4, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTagShortcut5, window, cx| {
                this.handle_tag_shortcut(5, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTagShortcut6, window, cx| {
                this.handle_tag_shortcut(6, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTagShortcut7, window, cx| {
                this.handle_tag_shortcut(7, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTagShortcut8, window, cx| {
                this.handle_tag_shortcut(8, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTagShortcut9, window, cx| {
                this.handle_tag_shortcut(9, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseOverlay, window, cx| {
                if this.pgp_passphrase_prompt.is_some() {
                    this.cancel_pgp_passphrase_prompt(cx);
                    return;
                }
                if this.print_preview.is_some() {
                    this.close_print_preview(cx);
                    return;
                }
                if this.reader_session.drawer_image_preview.is_some() {
                    this.close_drawer_image_preview(cx);
                    return;
                }
                if this.reader_session.reader_find_open {
                    this.toggle_reader_find(window, cx);
                    return;
                }
                // Esc 优先级：收起抽屉侧栏 > 关闭浮层 > 清空文件夹确认 > 写信退出确认
                // > 撤销发送 > 取消多选。WP-01：半屏抽屉对齐 Linux OverlaySplitView，
                // Esc 先收起抽屉。
                if this.sidebar_peek_open || this.main_menu_open || this.list_filter_open {
                    this.sidebar_peek_open = false;
                    this.main_menu_open = false;
                    this.list_filter_open = false;
                    this.sync_reader_popup_occlusion();
                    cx.notify();
                    return;
                }
                if this.active_modal != ActiveModal::None {
                    this.close_modal(cx);
                    return;
                }
                if this.main_view == MainContentView::Gallery
                    && this.gallery.as_ref().is_some_and(|g| {
                        g.update(cx, |s, cx| {
                            let closed = s.dismiss_overlay();
                            if closed {
                                cx.notify();
                            }
                            closed
                        })
                    })
                {
                    return;
                }
                if this.main_view == MainContentView::Contacts
                    && this.contacts.as_ref().is_some_and(|c| {
                        c.update(cx, |s, cx| {
                            let closed = s.dismiss_overlay();
                            if closed {
                                cx.notify();
                            }
                            closed
                        })
                    })
                {
                    return;
                }
                if this.folder_action.is_some() {
                    this.cancel_folder_action(cx);
                } else if this.list_session.pending_empty_folder.is_some() {
                    this.cancel_empty_folder(cx);
                } else if this.list_session.pending_remove_account.is_some() {
                    this.cancel_remove_account(cx);
                } else if this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Compose
                {
                    this.request_close_compose(cx);
                } else if this.compose_session.pending_sends.iter().any(|p| {
                    p.scheduled_at.is_none() && !p.undo_requested && !p.sending_now
                }) && !this.is_text_input_focused(window, cx)
                {
                    this.undo_latest_pending_send(window, cx);
                } else if this.main_view == MainContentView::Mail
                    && (this.search_open || !this.search_query.is_empty())
                {
                    this.clear_and_close_search(window, cx);
                } else if !this.selected_message_ids.is_empty() {
                    this.clear_message_selection(cx);
                }
            }));

        // 全局浮层：快捷键速查 / 关于 / 命令面板。
        match self.active_modal {
            ActiveModal::CommandPalette => {
                if let Some(entity) = self.palette.clone() {
                    root = root.child(entity);
                }
            }
            ActiveModal::Shortcuts => {
                root = root.child(
                    div()
                        .absolute()
                        .top(px(0.0))
                        .left(px(0.0))
                        .size_full()
                        .bg(black().opacity(0.4))
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.close_modal(cx);
                            }),
                        )
                        .child(
                            h_flex().size_full().items_center().justify_center().child(
                                v_flex()
                                    .w(px(600.0))
                                    .h(px(560.0))
                                    .bg(p.surface)
                                    .rounded(px(12.0))
                                    .border_1()
                                    .border_color(border)
                                    .shadow_xl()
                                    .overflow_hidden()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .child(shortcuts_modal(&p, cx)),
                            ),
                        ),
                );
            }
            ActiveModal::About => {
                let about_notes = self
                    .update
                    .info
                    .as_ref()
                    .and_then(|info| parse_update_notes(&info.notes));
                let about_height = if about_notes.is_some() {
                    px(640.0)
                } else {
                    px(540.0)
                };
                root = root.child(
                    div()
                        .absolute()
                        .top(px(0.0))
                        .left(px(0.0))
                        .size_full()
                        .bg(black().opacity(0.4))
                        // 挡住下层（收件箱列表）的 hover/cursor：否则指针移到浮层上，
                        // 下层命中盒仍判定为悬停，出现行高亮和手型光标。
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.close_modal(cx);
                            }),
                        )
                        .child(
                            h_flex()
                                .size_full()
                                .items_center()
                                .justify_center()
                                .p_4()
                                .child(
                                    v_flex()
                                        .w(px(500.0))
                                        .max_w_full()
                                        .h(about_height)
                                        .max_h_full()
                                        .bg(p.surface_raised)
                                        .rounded(px(14.0))
                                        .border_1()
                                        .border_color(border)
                                        .shadow_xl()
                                        .overflow_hidden()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|_, _, _, cx| {
                                                cx.stop_propagation();
                                            }),
                                        )
                                        .child(about_modal(self, &p, border, about_notes, cx)),
                                ),
                        ),
                );
            }
            ActiveModal::None => {}
        }
        if let Some(prompt) = self.pgp_passphrase_prompt.as_ref() {
            let title = prompt.title.clone();
            let detail = prompt.detail.clone();
            let err_opt = prompt.error.clone();
            root = root.child(
                div()
                    .id("pgp-passphrase-modal-backdrop")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .bg(black().opacity(0.42))
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.cancel_pgp_passphrase_prompt(cx);
                        }),
                    )
                    .child(
                        h_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .p_4()
                            .child(
                                v_flex()
                                    .w(px(440.0))
                                    .max_w_full()
                                    .p_5()
                                    .gap_3()
                                    .bg(p.surface_raised)
                                    .rounded(px(14.0))
                                    .border_1()
                                    .border_color(border)
                                    .shadow_xl()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child(detail),
                                    )
                                    .child(
                                        gpui_kit::component::input::Input::new(
                                            &self.pgp_passphrase_input,
                                        )
                                        .mask_toggle(),
                                    )
                                    .when_some(err_opt, |el, err| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.danger)
                                                .child(err),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child(tr(
                                                "口令仅经 --pinentry-mode loopback 瞬时传入本机 gpg，绝不落盘；也可交由系统 gpg-agent 缓存",
                                                "Passphrase is passed transiently via --pinentry-mode loopback and never saved to disk.",
                                            )),
                                    )
                                    .child(
                                        h_flex()
                                            .pt_1()
                                            .gap_2()
                                            .justify_end()
                                            .child(
                                                Button::new("pgp-passphrase-cancel")
                                                    .outline()
                                                    .compact()
                                                    .label(tr("取消", "Cancel"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.cancel_pgp_passphrase_prompt(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("pgp-passphrase-submit")
                                                    .primary()
                                                    .compact()
                                                    .label(tr("解锁并继续", "Unlock & Continue"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.submit_pgp_passphrase(cx);
                                                    })),
                                            ),
                                    ),
                            ),
                    ),
            );
        }
        if let Some(ref pp) = self.print_preview {
            root = root.child(print_preview::render_modal(
                pp,
                &self.prefs.date_style,
                &self.prefs.clock_style,
                cx,
            ));
        }
        if let Some(preview) = self.reader_session.drawer_image_preview.clone() {
            let att_id = preview.attachment_id;
            let fname = preview.filename.clone();
            let status = preview.status;
            let image_list = self.current_reader_image_attachments();
            let current_pos = image_list.iter().position(|(id, _, _)| *id == att_id);
            let nav_total = image_list.len();
            let nav_label = current_pos.map(|idx| format!("{} / {}", idx + 1, nav_total));
            let can_nav = nav_total > 1 && current_pos.is_some();
            let saving = self
                .reader_session
                .downloading_attachment_ids
                .contains(&att_id);
            let item_error = self
                .reader_session
                .attachment_item_errors
                .get(&att_id)
                .cloned();
            let demo_mode = self.demo_mode;
            let can_retry = matches!(status, DrawerImagePreviewStatus::Failed(_));
            let status_el = match status {
                DrawerImagePreviewStatus::Loaded(image) => img(image)
                    .object_fit(ObjectFit::Contain)
                    .max_w(px(820.0))
                    .max_h(px(540.0))
                    .rounded(px(8.0))
                    .into_any_element(),
                DrawerImagePreviewStatus::Loading => v_flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .py_8()
                    .child(
                        Icon::new(IconName::Image)
                            .with_size(px(32.0))
                            .text_color(p.text_muted),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_muted)
                            .child(tr("正在加载图片预览...", "Loading image preview...")),
                    )
                    .into_any_element(),
                DrawerImagePreviewStatus::Unsupported => v_flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .py_8()
                    .child(
                        Icon::new(IconName::Image)
                            .with_size(px(32.0))
                            .text_color(p.text_muted),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_muted)
                            .child(if demo_mode {
                                tr(
                                    "演示模式下不支持内联图片预览",
                                    "Inline image preview is unavailable in demo mode",
                                )
                            } else {
                                tr(
                                    "当前图片格式暂不支持内联预览",
                                    "Inline preview is not supported for this image format",
                                )
                            }),
                    )
                    .into_any_element(),
                DrawerImagePreviewStatus::Failed(reason) => v_flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .py_8()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .with_size(px(28.0))
                            .text_color(p.danger),
                    )
                    .child(div().text_xs().text_color(p.danger).child(reason))
                    .into_any_element(),
            };
            let save_name = fname.clone();
            let open_name = fname.clone();
            root = root.child(
                div()
                    .id("drawer-image-lightbox")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .bg(black().opacity(0.65))
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_8()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.close_drawer_image_preview(cx);
                        }),
                    )
                    .child(
                        v_flex()
                            .max_w(px(860.0))
                            .max_h(px(700.0))
                            .bg(p.surface)
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(border)
                            .p_4()
                            .gap_3()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .truncate()
                                                    .child(SharedString::from(fname)),
                                            )
                                            .when_some(nav_label, |row, label| {
                                                row.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.text_muted)
                                                        .child(SharedString::from(label)),
                                                )
                                            }),
                                    )
                                    .child(
                                        Button::new("drawer-lightbox-close")
                                            .ghost()
                                            .compact()
                                            .icon(IconName::X)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.close_drawer_image_preview(cx);
                                            })),
                                    ),
                            )
                            .child(status_el)
                            .when_some(item_error, |card, err| {
                                card.child(div().w_full().text_xs().text_color(p.danger).child(err))
                            })
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(h_flex().items_center().gap_1().when(can_nav, |row| {
                                        row.child(
                                            Button::new("drawer-lightbox-prev")
                                                .ghost()
                                                .compact()
                                                .icon(IconName::ArrowLeft)
                                                .tooltip(tr("上一张图片", "Previous Image"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.step_drawer_image_preview(-1, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("drawer-lightbox-next")
                                                .ghost()
                                                .compact()
                                                .icon(IconName::ArrowRight)
                                                .tooltip(tr("下一张图片", "Next Image"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.step_drawer_image_preview(1, cx);
                                                })),
                                        )
                                    }))
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .when(can_retry && !demo_mode, |row| {
                                                row.child(
                                                    Button::new("drawer-lightbox-retry")
                                                        .primary()
                                                        .compact()
                                                        .label(tr("重试", "Retry"))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.retry_drawer_image_preview(cx);
                                                        })),
                                                )
                                            })
                                            .child(
                                                Button::new("drawer-lightbox-open-default")
                                                    .outline()
                                                    .compact()
                                                    .disabled(demo_mode)
                                                    .icon(IconName::FolderOpen)
                                                    .label(tr(
                                                        "用默认应用打开",
                                                        "Open with Default App",
                                                    ))
                                                    .tooltip(if demo_mode {
                                                        tr(
                                                            "演示模式下不支持打开附件",
                                                            "Opening attachments is unavailable in demo mode",
                                                        )
                                                    } else {
                                                        tr(
                                                            "使用系统默认应用打开",
                                                            "Open with the system default app",
                                                        )
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.open_attachment_with_default_app(
                                                                att_id, &open_name, cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("drawer-lightbox-save")
                                                    .outline()
                                                    .compact()
                                                    .disabled(demo_mode || saving)
                                                    .icon(IconName::Download)
                                                    .label(if saving {
                                                        tr("保存中…", "Saving…")
                                                    } else {
                                                        tr("保存", "Save")
                                                    })
                                                    .tooltip(if demo_mode {
                                                        tr(
                                                            "演示模式下不支持导出真实附件",
                                                            "Saving attachments is unavailable in demo mode",
                                                        )
                                                    } else if saving {
                                                        tr("正在保存附件…", "Saving attachment…")
                                                    } else {
                                                        tr("保存附件", "Save attachment")
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.save_attachment(
                                                                att_id, &save_name, cx,
                                                            );
                                                        },
                                                    )),
                                            ),
                                    ),
                            ),
                    ),
            );
        }
        if self.mail_dir_switching {
            let label = if self.mail_dir_switching_label.is_empty() {
                SharedString::from(tr(
                    "正在切换邮件存储目录并重新加载...",
                    "Switching mail storage directory and reloading...",
                ))
            } else {
                self.mail_dir_switching_label.clone()
            };
            root = root.child(
                div()
                    .id("mail-dir-switching-overlay")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .bg(black().opacity(0.45))
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex().size_full().items_center().justify_center().child(
                            v_flex()
                                .w(px(380.0))
                                .bg(p.surface)
                                .rounded(px(12.0))
                                .border_1()
                                .border_color(border)
                                .shadow_xl()
                                .p_6()
                                .gap_2()
                                .items_center()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    Icon::new(IconName::RefreshCw)
                                        .with_size(px(28.0))
                                        .text_color(p.accent),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text_muted)
                                        .child(tr(
                                            "正在关闭旧数据库连接并重新加载邮件数据，请稍候…",
                                            "Closing the previous database connection and reloading mail data…",
                                        )),
                                ),
                        ),
                    ),
            );
        }
        root.into_any_element()
    }
}

/// 快捷键速查分组数据（键位 + 说明）。F-1 阶段三起与 main.rs bind_keys /
/// on_action 实际生效的绑定逐条对应；未实现的键（l / h / x 等）不列出，
/// 避免「写了但不生效」的误导。
pub(super) const SHORTCUT_GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "移动",
        &[
            ("下一条邮件", "j / ↓"),
            ("上一条邮件", "k / ↑"),
            ("返回邮件列表", "u"),
            ("会话内下一张卡片", "w"),
            ("会话内上一张卡片", "b"),
            ("搜索邮件列表", "/"),
            ("写邮件", "c"),
            ("本清单", "?"),
            ("删除选中邮件", "Delete"),
        ],
    ),
    (
        "对邮件的操作",
        &[
            ("回复", "r"),
            ("回复全部", "R"),
            ("转发", "f"),
            ("归档", "a"),
            ("删除", "d / Backspace / Delete"),
            ("标记为垃圾邮件", "!"),
            ("加星标 / 取消星标", "s"),
            ("已读 / 未读切换", "m"),
        ],
    ),
    (
        "全局快捷键（始终可用）",
        &[
            ("写新邮件", "Ctrl+N"),
            ("命令面板", "Ctrl+K"),
            ("命令面板（仅操作）", "Ctrl+Shift+K"),
            ("回复当前邮件", "Ctrl+R"),
            ("回复全部", "Ctrl+Shift+R"),
            ("查看邮件原文", "Ctrl+U"),
            ("检查新邮件", "F5"),
            ("阅读器页内查找（无邮件时搜列表）", "Ctrl+F"),
            ("显示 / 隐藏侧栏账号列表", "Ctrl+Shift+A"),
            ("阅读器移到右侧 / 下方 / 关闭", "Ctrl+Alt+1 / 2 / 3"),
            ("专注模式", "Ctrl+Shift+F"),
            ("全屏切换", "F11"),
            ("本清单", "F1 / ?"),
            ("打开偏好设置", "Ctrl+,"),
            ("立即锁定应用", "Ctrl+Shift+L"),
            ("退出 KiteMail", "Ctrl+Q"),
            ("关闭浮层 / 返回", "Esc"),
        ],
    ),
];

/// 键盘快捷键速查弹窗内容（F1 / ?，风格复用现有模态卡片）。
pub(super) fn shortcuts_modal(
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let (text, muted_fg, accent, accent_soft, border) =
        (p.text, p.text_muted, p.accent, p.accent_soft(), p.border);
    let mut list = v_flex()
        .id("shortcuts-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .px_5()
        .py_3()
        .gap_1p5();
    for (group_title, rows) in SHORTCUT_GROUPS {
        let localized_group = match *group_title {
            "移动" => tr("移动", "Navigation"),
            "对邮件的操作" => tr("对邮件的操作", "Message Actions"),
            "全局快捷键（始终可用）" => tr("全局快捷键（始终可用）", "Global Shortcuts"),
            other => other,
        };
        list = list
            .child(
                div()
                    .pt_2()
                    .pb_1()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(accent)
                    .child(SharedString::from(localized_group)),
            )
            .children(rows.iter().map(|(desc, keys)| {
                let localized_desc = match *desc {
                    "上一条邮件" => tr("上一条邮件", "Previous message"),
                    "返回邮件列表" => tr("返回邮件列表", "Back to list"),
                    "会话内下一张卡片" => tr("会话内下一张卡片", "Next card in thread"),
                    "会话内上一张卡片" => tr("会话内上一张卡片", "Previous card in thread"),
                    "搜索邮件列表" => tr("搜索邮件列表", "Search message list"),
                    "写邮件" => tr("写邮件", "Compose"),
                    "本清单" => tr("本清单", "This list"),
                    "删除选中邮件" => tr("删除选中邮件", "Delete selected message"),
                    "回复" => tr("回复", "Reply"),
                    "回复全部" => tr("回复全部", "Reply all"),
                    "转发" => tr("转发", "Forward"),
                    "归档" => tr("归档", "Archive"),
                    "删除" => tr("删除", "Delete"),
                    "标记为垃圾邮件" => tr("标记为垃圾邮件", "Mark as spam"),
                    "加星标 / 取消星标" => tr("加星标 / 取消星标", "Toggle star"),
                    "已读 / 未读切换" => tr("已读 / 未读切换", "Toggle read/unread"),
                    "写新邮件" => tr("写新邮件", "New message"),
                    "命令面板" => tr("命令面板", "Command palette"),
                    "命令面板（仅操作）" => {
                        tr("命令面板（仅操作）", "Command palette (actions)")
                    }
                    "回复当前邮件" => tr("回复当前邮件", "Reply to message"),
                    "查看邮件原文" => tr("查看邮件原文", "View message source"),
                    "检查新邮件" => tr("检查新邮件", "Check for new mail"),
                    "阅读器页内查找（无邮件时搜列表）" => tr(
                        "阅读器页内查找（无邮件时搜列表）",
                        "Find in message (or search list)",
                    ),
                    "显示 / 隐藏侧栏账号列表" => {
                        tr("显示 / 隐藏侧栏账号列表", "Show / hide sidebar accounts")
                    }
                    "阅读器移到右侧 / 下方 / 关闭" => tr(
                        "阅读器移到右侧 / 下方 / 关闭",
                        "Reader right / below / hidden",
                    ),
                    "专注模式" => tr("专注模式", "Focus Mode"),
                    "全屏切换" => tr("全屏切换", "Toggle fullscreen"),
                    "打开偏好设置" => tr("打开偏好设置", "Open Preferences"),
                    "立即锁定应用" => tr("立即锁定应用", "Lock app now"),
                    "退出 KiteMail" => tr("退出 KiteMail", "Quit KiteMail"),
                    "关闭浮层 / 返回" => tr("关闭浮层 / 返回", "Close overlay / Back"),
                    other => other,
                };
                h_flex()
                    .justify_between()
                    .items_center()
                    .min_h(px(28.0))
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(text)
                            .truncate()
                            .child(SharedString::from(localized_desc)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(6.0))
                            .bg(accent_soft)
                            .text_xs()
                            .text_color(accent)
                            .child(SharedString::from(*keys)),
                    )
            }));
    }
    v_flex()
        .flex_1()
        .min_h_0()
        .child(
            // 标题栏：标题 + 关闭按钮（Esc 亦可关闭）。
            h_flex()
                .flex_shrink_0()
                .px_5()
                .py_3()
                .items_start()
                .justify_between()
                .border_b_1()
                .border_color(border)
                .child(
                    v_flex().gap_1().child(
                        div()
                            .text_base()
                            .font_weight(gpui_kit::FontWeight::BOLD)
                            .text_color(text)
                            .child(tr("键盘快捷键", "Keyboard Shortcuts")),
                    ),
                )
                .child(
                    Button::new("shortcuts-close")
                        .ghost()
                        .compact()
                        .icon(IconName::X)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.close_modal(cx);
                        })),
                ),
        )
        .child(list)
        .child(
            div()
                .flex_shrink_0()
                .px_5()
                .py_2()
                .border_t_1()
                .border_color(border)
                .text_xs()
                .text_color(muted_fg)
                .child(tr(
                    "单键快捷键可在 偏好设置 → 常规 → 「启用单键快捷键」关闭；关闭后上表单键（j / k / r / a 等）停用，Ctrl 组合键与 Delete / F5 不受影响。",
                    "Single-key shortcuts can be disabled in Preferences → General → Enable single-key shortcuts. Ctrl combinations, Delete, and F5 stay active.",
                )),
        )
        .into_any_element()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UpdateNoteBlock {
    Heading(String),
    Bullet(String),
    Paragraph(String),
}

/// 去掉更新说明里的成对 `**` 粗体与 `` ` `` 行内代码标记，保留完整文本内容。
pub(super) fn strip_inline_markdown_markers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("**") {
            if let Some(end) = after.find("**") {
                if !after[..end].is_empty() {
                    out.push_str(&strip_inline_markdown_markers(&after[..end]));
                    rest = &after[end + 2..];
                    continue;
                }
            }
        }
        if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`') {
                if !after[..end].is_empty() {
                    out.push_str(&after[..end]);
                    rest = &after[end + 1..];
                    continue;
                }
            }
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

/// 将发布说明正文拆分为标题、列表项与段落块，完整保留内容而不做字数截断。
pub(super) fn parse_update_notes(raw: &str) -> Option<Vec<UpdateNoteBlock>> {
    let normalized = raw.trim().replace("\r\n", "\n");
    if normalized.is_empty() {
        return None;
    }

    let mut blocks: Vec<UpdateNoteBlock> = Vec::new();
    let mut current: Option<UpdateNoteBlock> = None;
    let flush = |current: &mut Option<UpdateNoteBlock>, blocks: &mut Vec<UpdateNoteBlock>| {
        if let Some(block) = current.take() {
            blocks.push(block);
        }
    };

    for raw_line in normalized.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            flush(&mut current, &mut blocks);
            continue;
        }

        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            flush(&mut current, &mut blocks);
            let title = strip_inline_markdown_markers(trimmed[hashes + 1..].trim());
            if !title.is_empty() {
                blocks.push(UpdateNoteBlock::Heading(title));
            }
            continue;
        }

        if let Some(bullet_body) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            flush(&mut current, &mut blocks);
            let text = strip_inline_markdown_markers(bullet_body.trim());
            if !text.is_empty() {
                current = Some(UpdateNoteBlock::Bullet(text));
            }
            continue;
        }

        let clean = strip_inline_markdown_markers(trimmed);
        match current.as_mut() {
            Some(UpdateNoteBlock::Bullet(buf)) | Some(UpdateNoteBlock::Paragraph(buf)) => {
                if !buf.is_empty() && !clean.is_empty() {
                    buf.push(' ');
                }
                buf.push_str(&clean);
            }
            _ => {
                if !clean.is_empty() {
                    current = Some(UpdateNoteBlock::Paragraph(clean));
                }
            }
        }
    }
    flush(&mut current, &mut blocks);

    if blocks.is_empty() {
        None
    } else {
        Some(blocks)
    }
}

/// 格式化软件更新包的下载进度文案与确定性比例（`None` 表示总大小未知）。
pub(crate) fn format_update_download_progress(
    progress: Option<kitemail_mail_core::update::DownloadProgress>,
) -> (SharedString, Option<f32>) {
    let Some(progress) = progress else {
        return (
            SharedString::from(tr("正在准备下载…", "Preparing download…")),
            None,
        );
    };
    if let Some(total) = progress.total_bytes.filter(|&t| t > 0) {
        let clamped = progress.downloaded_bytes.min(total);
        let ratio = (clamped as f64 / total as f64).clamp(0.0, 1.0) as f32;
        let percent = ((ratio * 100.0).round() as u32).min(100);
        let text = if current_locale() == UiLocale::EnUs {
            format!(
                "{} / {} ({}%)",
                config::format_bytes(clamped),
                config::format_bytes(total),
                percent
            )
        } else {
            format!(
                "{} / {}（{}%）",
                config::format_bytes(clamped),
                config::format_bytes(total),
                percent
            )
        };
        return (SharedString::from(text), Some(ratio));
    }
    if progress.downloaded_bytes > 0 {
        let text = if current_locale() == UiLocale::EnUs {
            format!(
                "Downloaded {}",
                config::format_bytes(progress.downloaded_bytes)
            )
        } else {
            format!("已下载 {}", config::format_bytes(progress.downloaded_bytes))
        };
        (SharedString::from(text), None)
    } else {
        (
            SharedString::from(tr("正在连接下载服务器…", "Connecting to download server…")),
            None,
        )
    }
}

fn render_update_progress_bar(
    ratio: Option<f32>,
    track_height: gpui_kit::Pixels,
    accent: gpui_kit::Hsla,
    border: gpui_kit::Hsla,
) -> gpui_kit::AnyElement {
    let (fill_ratio, fill_color) = match ratio {
        Some(r) => (r.clamp(0.0, 1.0), accent),
        None => (0.35, accent.opacity(0.6)),
    };
    div()
        .w_full()
        .h(track_height)
        .rounded_full()
        .bg(border.opacity(0.55))
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .rounded_full()
                .w(gpui_kit::relative(fill_ratio))
                .bg(fill_color),
        )
        .into_any_element()
}

/// 「关于 Hylki」弹窗内容（对齐原版 about.rs：版本、描述、协议、链接与致谢）。
pub(super) fn about_modal(
    app: &HylkiApp,
    p: &theme::HylkiPalette,
    border: gpui_kit::Hsla,
    notes: Option<Vec<UpdateNoteBlock>>,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let (text, muted_fg, accent, accent_soft) = (p.text, p.text_muted, p.accent, p.accent_soft());
    let has_update = app.update.info.is_some();
    let busy = app.update.checking || app.update.downloading;
    let download_progress_display = app
        .update
        .downloading
        .then(|| format_update_download_progress(app.update.download_progress));
    let (update_title, update_title_color, update_subtitle, update_subtitle_color): (
        SharedString,
        gpui_kit::Hsla,
        SharedString,
        gpui_kit::Hsla,
    ) = if let Some((ref progress_text, _)) = download_progress_display {
        let title = match &app.update.info {
            Some(info) => {
                if current_locale() == UiLocale::EnUs {
                    format!("Downloading v{}…", info.version).into()
                } else {
                    format!("正在下载 v{}…", info.version).into()
                }
            }
            None => tr("正在下载更新包…", "Downloading update…").into(),
        };
        (title, text, progress_text.clone(), muted_fg)
    } else if app.update.checking {
        (
            tr("正在检查更新…", "Checking for updates…").into(),
            text,
            tr("正在获取最新发布信息", "Fetching latest release info").into(),
            muted_fg,
        )
    } else if let Some(error) = &app.update.error {
        (
            if has_update {
                tr("更新下载失败", "Update download failed")
            } else {
                tr("更新检查失败", "Update check failed")
            }
            .into(),
            p.danger,
            error.clone(),
            p.danger.opacity(0.85),
        )
    } else if let Some(info) = &app.update.info {
        let title = if current_locale() == UiLocale::EnUs {
            format!("New version v{} available", info.version)
        } else {
            format!("发现新版本 v{}", info.version)
        };
        let subtitle = if current_locale() == UiLocale::EnUs {
            format!("Installed version v{}", info.current_version)
        } else {
            format!("当前安装版本 v{}", info.current_version)
        };
        (title.into(), accent, subtitle.into(), muted_fg)
    } else if let Some(status) = &app.update.status {
        (
            tr("软件更新", "Software Updates").into(),
            text,
            status.clone(),
            muted_fg,
        )
    } else {
        (
            tr("软件更新", "Software Updates").into(),
            text,
            tr(
                "点击右侧按钮检查新版本",
                "Click the button to check for updates",
            )
            .into(),
            muted_fg,
        )
    };
    let update_button = if app.update.downloading {
        tr("正在下载…", "Downloading…")
    } else if app.update.checking {
        tr("检查中…", "Checking…")
    } else if has_update {
        tr("下载并安装", "Download & Install")
    } else {
        tr("检查更新", "Check for Updates")
    };
    let new_version_badge: Option<SharedString> = app
        .update
        .info
        .as_ref()
        .map(|info| format!("v{}", info.version).into());
    let repo = "https://github.com/ISuuuu/KiteMail";
    let issues = "https://github.com/ISuuuu/KiteMail/issues";
    let link_row = |cx: &mut Context<HylkiApp>,
                    id: &'static str,
                    label: &'static str,
                    subtitle: &'static str,
                    url: &'static str| {
        h_flex()
            .w_full()
            .px_3p5()
            .py_2p5()
            .gap_3()
            .justify_between()
            .items_center()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .truncate()
                            .text_color(p.text)
                            .child(SharedString::from(label)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(muted_fg)
                            .child(SharedString::from(subtitle)),
                    ),
            )
            .child(
                Button::new(id)
                    .outline()
                    .compact()
                    .icon(IconName::ExternalLink)
                    .label(tr("打开", "Open"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_link(url, cx);
                    })),
            )
    };
    let row_divider = || {
        div()
            .flex_shrink_0()
            .w_full()
            .h(px(1.0))
            .bg(border.opacity(0.6))
    };
    let hero = v_flex()
        .flex_shrink_0()
        .w_full()
        .px_6()
        .pt_6()
        .pb_5()
        .bg(p.canvas)
        .border_b_1()
        .border_color(border.opacity(0.85))
        .items_center()
        .gap_2p5()
        .child(
            div()
                .text_size(rems(1.75))
                .font_weight(gpui_kit::FontWeight::BOLD)
                .text_color(text)
                .child("KiteMail"),
        )
        .child(
            div()
                .px_2p5()
                .py_0p5()
                .rounded_full()
                .bg(accent_soft)
                .border_1()
                .border_color(accent.opacity(0.22))
                .text_xs()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(accent)
                .child(SharedString::from(if current_locale() == UiLocale::EnUs {
                    format!("Version v{}", app_version())
                } else {
                    format!("版本 v{}", app_version())
                })),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .pt_0p5()
                .text_center()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(text)
                .child(tr(
                    "快速、注重隐私的原生 Windows 桌面邮件客户端",
                    "Fast, privacy-focused native Windows desktop email client",
                )),
        );

    let scroll_inner = v_flex()
        .w_full()
        .min_w_0()
        .gap_4()
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .gap_1p5()
                .child(
                    div()
                        .px_0p5()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .child(tr("项目", "Project")),
                )
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .rounded(px(10.0))
                        .bg(p.canvas)
                        .border_1()
                        .border_color(border)
                        .overflow_hidden()
                        .child(link_row(
                            cx,
                            "about-link-repo",
                            tr("源代码", "Source Code"),
                            tr(
                                "GitHub 仓库 · ISuuuu/KiteMail",
                                "GitHub repository · ISuuuu/KiteMail",
                            ),
                            repo,
                        ))
                        .child(row_divider())
                        .child(link_row(
                            cx,
                            "about-link-issues",
                            tr("问题反馈", "Report an Issue"),
                            tr(
                                "提交 Bug 报告或功能建议",
                                "Submit bug reports or feature requests",
                            ),
                            issues,
                        )),
                ),
        )
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .gap_1p5()
                .child(
                    div()
                        .px_0p5()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .child(tr("更新", "Updates")),
                )
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .rounded(px(10.0))
                        .bg(p.canvas)
                        .border_1()
                        .border_color(border)
                        .p_3p5()
                        .gap_3()
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .gap_3()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(update_title_color)
                                                .child(update_title),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(update_subtitle_color)
                                                .child(update_subtitle),
                                        ),
                                )
                                .child(
                                    Button::new("about-update")
                                        .outline()
                                        .compact()
                                        .disabled(busy)
                                        .label(update_button)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.update.info.is_some() {
                                                this.download_and_install_update(cx);
                                            } else {
                                                this.check_updates(true, cx);
                                            }
                                        })),
                                ),
                        )
                        .when_some(download_progress_display, |card, (_, ratio)| {
                            card.child(render_update_progress_bar(ratio, px(6.0), accent, border))
                        })
                        .when_some(notes, |el, blocks| {
                            el.child(
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .rounded(px(8.0))
                                    .bg(p.surface)
                                    .border_1()
                                    .border_color(border)
                                    .overflow_hidden()
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .px_3()
                                            .py_1p5()
                                            .border_b_1()
                                            .border_color(border.opacity(0.7))
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text)
                                                    .child(tr("更新日志", "Release Notes")),
                                            )
                                            .when_some(new_version_badge, |hdr, ver| {
                                                hdr.child(
                                                    div()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded(px(4.0))
                                                        .bg(accent_soft)
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(accent)
                                                        .child(ver),
                                                )
                                            }),
                                    )
                                    .child(
                                        v_flex()
                                            .id("about-changelog-scroll")
                                            .w_full()
                                            .min_w_0()
                                            .max_h(px(160.0))
                                            .overflow_y_scrollbar()
                                            .p_3()
                                            .gap_2()
                                            .children(blocks.into_iter().map(|block| {
                                                match block {
                                                    UpdateNoteBlock::Heading(heading) => div()
                                                        .w_full()
                                                        .min_w_0()
                                                        .pt_1()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(text)
                                                        .child(SharedString::from(heading))
                                                        .into_any_element(),
                                                    UpdateNoteBlock::Bullet(item) => h_flex()
                                                        .w_full()
                                                        .min_w_0()
                                                        .items_start()
                                                        .gap_1p5()
                                                        .child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .text_xs()
                                                                .text_color(accent)
                                                                .child("•"),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .text_xs()
                                                                .text_color(muted_fg)
                                                                .child(SharedString::from(item)),
                                                        )
                                                        .into_any_element(),
                                                    UpdateNoteBlock::Paragraph(para) => div()
                                                        .w_full()
                                                        .min_w_0()
                                                        .text_xs()
                                                        .text_color(muted_fg)
                                                        .child(SharedString::from(para))
                                                        .into_any_element(),
                                                }
                                            })),
                                    ),
                            )
                        }),
                ),
        )
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .pt_3()
                .border_t_1()
                .border_color(border.opacity(0.6))
                .gap_1()
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_center()
                        .text_xs()
                        .text_color(muted_fg.opacity(0.9))
                        .child(tr(
                            "基于 Rust、GPUI 与 WebView2 构建 · GNU AGPL-3.0 开源协议",
                            "Built with Rust, GPUI, and WebView2 · Licensed under GNU AGPL-3.0",
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_center()
                        .text_xs()
                        .text_color(muted_fg.opacity(0.8))
                        .child(tr(
                            "感谢上游 Hylki 及所有贡献者与翻译者",
                            "Thanks to upstream Hylki and all contributors and translators",
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pt_0p5()
                        .text_center()
                        .text_xs()
                        .text_color(muted_fg.opacity(0.7))
                        .child("KiteMail © 2026 ISuuuu"),
                ),
        );
    let body = div()
        .id("about-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .px_6()
        .py_4()
        .child(scroll_inner);

    v_flex()
        .relative()
        .flex_1()
        .min_h_0()
        .child(hero)
        .child(body)
        .child(
            div().absolute().top(px(12.0)).right(px(12.0)).child(
                Button::new("about-close")
                    .ghost()
                    .compact()
                    .icon(IconName::X)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_modal(cx);
                    })),
            ),
        )
        .into_any_element()
}

/// 将 GPUI `WindowBounds` 写入偏好中的窗口尺寸与最大化标记（忽略最小化时的退化尺寸）。
pub(crate) fn capture_window_geometry(prefs: &mut AppPreferences, bounds: WindowBounds) -> bool {
    let (maximized, rect) = match bounds {
        WindowBounds::Windowed(b) => (false, b),
        WindowBounds::Maximized(b) => (true, b),
        WindowBounds::Fullscreen(b) => (prefs.window_maximized, b),
    };
    let w: f32 = rect.size.width.into();
    let h: f32 = rect.size.height.into();
    let mut changed = false;
    if prefs.window_maximized != maximized {
        prefs.window_maximized = maximized;
        changed = true;
    }
    if w.is_finite()
        && h.is_finite()
        && w >= 320.0
        && h >= 240.0
        && (prefs.window_width != Some(w) || prefs.window_height != Some(h))
    {
        prefs.window_width = Some(w);
        prefs.window_height = Some(h);
        changed = true;
    }
    changed
}

/// 阻塞快捷键的浮层状态快照（纯函数参数，便于单测）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlockingOverlayFlags {
    pub(crate) active_modal: ActiveModal,
    pub(crate) pending_empty_folder: bool,
    pub(crate) pending_remove_account: bool,
    pub(crate) print_preview: bool,
    pub(crate) drawer_image_preview: bool,
    pub(crate) pgp_passphrase_prompt: bool,
    pub(crate) folder_action: bool,
    pub(crate) mail_dir_switching: bool,
}

impl Default for BlockingOverlayFlags {
    fn default() -> Self {
        Self {
            active_modal: ActiveModal::None,
            pending_empty_folder: false,
            pending_remove_account: false,
            print_preview: false,
            drawer_image_preview: false,
            pgp_passphrase_prompt: false,
            folder_action: false,
            mail_dir_switching: false,
        }
    }
}

impl BlockingOverlayFlags {
    pub(crate) fn any_active(self) -> bool {
        self.active_modal != ActiveModal::None
            || self.pending_empty_folder
            || self.pending_remove_account
            || self.print_preview
            || self.drawer_image_preview
            || self.pgp_passphrase_prompt
            || self.folder_action
            || self.mail_dir_switching
    }

    fn only_modal_active(self, modal: ActiveModal) -> bool {
        self.active_modal == modal
            && !self.pending_empty_folder
            && !self.pending_remove_account
            && !self.print_preview
            && !self.drawer_image_preview
            && !self.pgp_passphrase_prompt
            && !self.folder_action
            && !self.mail_dir_switching
    }

    pub(crate) fn allows_shortcuts_toggle(self) -> bool {
        !self.any_active() || self.only_modal_active(ActiveModal::Shortcuts)
    }

    pub(crate) fn allows_command_palette_toggle(self) -> bool {
        !self.any_active() || self.only_modal_active(ActiveModal::CommandPalette)
    }
}

impl HylkiApp {
    pub(crate) fn blocking_overlay_flags(&self) -> BlockingOverlayFlags {
        BlockingOverlayFlags {
            active_modal: self.active_modal,
            pending_empty_folder: self.list_session.pending_empty_folder.is_some(),
            pending_remove_account: self.list_session.pending_remove_account.is_some(),
            print_preview: self.print_preview.is_some(),
            drawer_image_preview: self.reader_session.drawer_image_preview.is_some(),
            pgp_passphrase_prompt: self.pgp_passphrase_prompt.is_some(),
            folder_action: self.folder_action.is_some(),
            mail_dir_switching: self.mail_dir_switching,
        }
    }

    pub(crate) fn has_blocking_overlay(&self) -> bool {
        self.blocking_overlay_flags().any_active()
    }

    fn allows_reader_shortcut(&self, window: &Window, cx: &Context<Self>) -> bool {
        !self.has_blocking_overlay()
            && self.main_view == MainContentView::Mail
            && self.right_mode == RightPaneMode::Reader
            && !self.is_text_input_focused(window, cx)
    }

    fn allows_single_key_shortcut(
        &self,
        window: &Window,
        cx: &Context<Self>,
        single_key_enabled: bool,
    ) -> bool {
        !self.has_blocking_overlay()
            && single_key_guard_allows(
                self.active_modal,
                self.main_view,
                self.right_mode,
                self.is_text_input_focused(window, cx),
                single_key_enabled,
            )
    }
}

/// 单键动作按当前多选数量分派为单封或批量执行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SingleKeyDispatch {
    Single,
    Batch,
}

pub(crate) fn resolve_single_key_dispatch(selected_count: usize) -> SingleKeyDispatch {
    if selected_count > 1 {
        SingleKeyDispatch::Batch
    } else {
        SingleKeyDispatch::Single
    }
}

/// F-1：单键快捷键动作的共用守卫（纯函数，便于单测）。
///
/// 条件对齐 `DeleteSelectedMessage` 的既有守卫（Mail 阅读态 + 无浮层 +
/// 非文本输入聚焦），并额外要求单键开关开启。Ctrl 组合键动作不走此守卫
/// （不受单键偏好控制）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchTrigger {
    CtrlF,
    Slash,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchTarget {
    ReaderFind,
    MessageListSearch,
    None,
}

#[derive(Default)]
struct SearchKeystrokeTracker {
    last: Option<(gpui_kit::AnyWindowHandle, SearchTrigger)>,
}

impl gpui_kit::Global for SearchKeystrokeTracker {}

pub(crate) fn resolve_focus_search_target(
    trigger: SearchTrigger,
    in_mail_view: bool,
    has_blocking_overlay: bool,
    reader_find_open: bool,
    reader_visible_with_message: bool,
    list_visible: bool,
    list_search_focused: bool,
) -> SearchTarget {
    if !in_mail_view || has_blocking_overlay {
        return SearchTarget::None;
    }
    match trigger {
        SearchTrigger::Slash => {
            if list_visible {
                SearchTarget::MessageListSearch
            } else if reader_find_open || reader_visible_with_message {
                SearchTarget::ReaderFind
            } else {
                SearchTarget::None
            }
        }
        SearchTrigger::CtrlF | SearchTrigger::Other => {
            if reader_find_open {
                SearchTarget::ReaderFind
            } else if list_search_focused && list_visible {
                SearchTarget::MessageListSearch
            } else if reader_visible_with_message {
                SearchTarget::ReaderFind
            } else if list_visible {
                SearchTarget::MessageListSearch
            } else {
                SearchTarget::None
            }
        }
    }
}

pub(crate) fn single_key_guard_allows(
    active_modal: ActiveModal,
    main_view: MainContentView,
    right_mode: RightPaneMode,
    text_input_focused: bool,
    single_key_enabled: bool,
) -> bool {
    active_modal == ActiveModal::None
        && main_view == MainContentView::Mail
        && right_mode == RightPaneMode::Reader
        && !text_input_focused
        && single_key_enabled
}

pub(crate) fn compute_overlay_webview_clearance(
    ui_text_scale_percent: u32,
    bottom_status_visible: bool,
    has_send: bool,
    toast_has_detail: &[bool],
) -> f32 {
    if !has_send && toast_has_detail.is_empty() {
        return 0.0;
    }
    let scale = config::clamp_ui_text_scale(ui_text_scale_percent) as f32 / 100.0;
    let bottom_offset = if bottom_status_visible { 36.0 } else { 14.0 };
    let send_h = if has_send { 92.0 * scale } else { 0.0 };
    let toast_h: f32 = toast_has_detail
        .iter()
        .map(|&has_detail| {
            if has_detail {
                72.0 * scale
            } else {
                52.0 * scale
            }
        })
        .sum();
    let count = toast_has_detail.len() + usize::from(has_send);
    let gaps = if count > 1 {
        6.0 * (count - 1) as f32
    } else {
        0.0
    };
    bottom_offset + send_h + toast_h + gaps + 8.0
}

pub(crate) fn build_send_toast_model(
    pending_sends: &[PendingSend],
    outbox_by_account: &BTreeMap<u32, Vec<OutboxItem>>,
    demo_mode: bool,
) -> Option<SendToastViewModel> {
    let primary = pending_sends
        .iter()
        .find(|p| p.enqueue_failed.is_some())
        .or_else(|| {
            pending_sends
                .iter()
                .rev()
                .find(|p| p.scheduled_at.is_none())
        })?;
    let stage = if let Some(ref msg) = primary.enqueue_failed {
        SendToastStage::EnqueueFailedNeedsRecovery {
            message: msg.clone(),
        }
    } else if primary.undo_requested {
        SendToastStage::Undoing
    } else if primary.sending_now {
        SendToastStage::SendingNow
    } else if let Some(deadline) = primary.deadline_utc_secs {
        if primary.outbox_id.is_some() || demo_mode {
            SendToastStage::Countdown {
                deadline_utc_secs: deadline,
                total_delay_secs: primary.total_delay_secs,
            }
        } else {
            SendToastStage::Saving { cancellable: true }
        }
    } else {
        SendToastStage::Saving { cancellable: true }
    };

    let mut extra_waiting_count = 0usize;
    let mut first_extra_target = None;
    for other in pending_sends {
        if other.token == primary.token {
            continue;
        }
        extra_waiting_count += 1;
        if first_extra_target.is_none() {
            if let Some(oid) = other.outbox_id {
                first_extra_target = Some((other.account_id, oid));
            }
        }
    }
    for (&acc_id, items) in outbox_by_account {
        for item in items {
            let is_primary = primary.account_id == acc_id && primary.outbox_id == Some(item.id);
            let in_pending = pending_sends
                .iter()
                .any(|p| p.account_id == acc_id && p.outbox_id == Some(item.id));
            if !is_primary
                && !in_pending
                && matches!(
                    item.status,
                    kitemail_mail_core::OutboxStatus::Queued
                        | kitemail_mail_core::OutboxStatus::Sending
                )
            {
                extra_waiting_count += 1;
                if first_extra_target.is_none() {
                    first_extra_target = Some((acc_id, item.id));
                }
            }
        }
    }

    Some(SendToastViewModel {
        token: primary.token,
        account_id: primary.account_id,
        outbox_id: primary.outbox_id,
        subject: SharedString::from(primary.draft.subject.clone()),
        stage,
        extra_waiting_count,
        first_extra_target,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocking_overlay_flags_cover_all_overlay_branches() {
        let base = BlockingOverlayFlags::default();
        assert!(!base.any_active());
        assert!(base.allows_shortcuts_toggle());
        assert!(base.allows_command_palette_toggle());

        for modal in [
            ActiveModal::CommandPalette,
            ActiveModal::Shortcuts,
            ActiveModal::About,
        ] {
            let flags = BlockingOverlayFlags {
                active_modal: modal,
                ..base
            };
            assert!(flags.any_active());
            assert_eq!(
                flags.allows_shortcuts_toggle(),
                modal == ActiveModal::Shortcuts
            );
            assert_eq!(
                flags.allows_command_palette_toggle(),
                modal == ActiveModal::CommandPalette
            );
        }

        let blocked_palette = BlockingOverlayFlags {
            active_modal: ActiveModal::CommandPalette,
            folder_action: true,
            ..base
        };
        assert!(!blocked_palette.allows_command_palette_toggle());

        let cases = [
            BlockingOverlayFlags {
                pending_empty_folder: true,
                ..base
            },
            BlockingOverlayFlags {
                pending_remove_account: true,
                ..base
            },
            BlockingOverlayFlags {
                print_preview: true,
                ..base
            },
            BlockingOverlayFlags {
                drawer_image_preview: true,
                ..base
            },
            BlockingOverlayFlags {
                pgp_passphrase_prompt: true,
                ..base
            },
            BlockingOverlayFlags {
                folder_action: true,
                ..base
            },
            BlockingOverlayFlags {
                mail_dir_switching: true,
                ..base
            },
        ];
        for flags in cases {
            assert!(flags.any_active());
            assert!(!flags.allows_shortcuts_toggle());
            let allowed = !flags.any_active()
                && single_key_guard_allows(
                    flags.active_modal,
                    MainContentView::Mail,
                    RightPaneMode::Reader,
                    false,
                    true,
                );
            assert!(!allowed);
        }

        assert!(!BlockingOverlayFlags {
            active_modal: ActiveModal::Shortcuts,
            pgp_passphrase_prompt: true,
            ..base
        }
        .allows_shortcuts_toggle());
    }

    #[test]
    fn focus_search_routing_distinguishes_slash_list_search_and_ctrl_f_reader_find() {
        // 阻断浮层或非邮件视图一律不触发。
        assert_eq!(
            resolve_focus_search_target(
                SearchTrigger::CtrlF,
                false,
                false,
                false,
                true,
                true,
                false
            ),
            SearchTarget::None
        );
        assert_eq!(
            resolve_focus_search_target(SearchTrigger::Slash, true, true, false, true, true, false),
            SearchTarget::None
        );

        // 三栏正常阅读邮件时：`/` 搜索邮件列表，`Ctrl+F` 打开阅读器页内查找。
        assert_eq!(
            resolve_focus_search_target(
                SearchTrigger::Slash,
                true,
                false,
                false,
                true,
                true,
                false
            ),
            SearchTarget::MessageListSearch
        );
        assert_eq!(
            resolve_focus_search_target(
                SearchTrigger::CtrlF,
                true,
                false,
                false,
                true,
                true,
                false
            ),
            SearchTarget::ReaderFind
        );

        // 页内查找已打开时：`/` 仍可切回列表搜索，`Ctrl+F` 继续聚焦页内查找。
        assert_eq!(
            resolve_focus_search_target(SearchTrigger::Slash, true, false, true, true, true, false),
            SearchTarget::MessageListSearch
        );
        assert_eq!(
            resolve_focus_search_target(SearchTrigger::CtrlF, true, false, true, true, true, false),
            SearchTarget::ReaderFind
        );

        // 列表搜索框已聚焦且页内查找未打开时，`Ctrl+F` 保持聚焦列表搜索。
        assert_eq!(
            resolve_focus_search_target(SearchTrigger::CtrlF, true, false, false, true, true, true),
            SearchTarget::MessageListSearch
        );

        // 无选中邮件或阅读器隐藏时，`Ctrl+F` 回退到邮件列表搜索。
        assert_eq!(
            resolve_focus_search_target(
                SearchTrigger::CtrlF,
                true,
                false,
                false,
                false,
                true,
                false
            ),
            SearchTarget::MessageListSearch
        );

        // 专注模式隐藏列表后，`/` 回退到页内查找。
        assert_eq!(
            resolve_focus_search_target(
                SearchTrigger::Slash,
                true,
                false,
                false,
                true,
                false,
                false
            ),
            SearchTarget::ReaderFind
        );
    }

    #[test]
    fn resolve_single_key_dispatch_switches_to_batch_above_one_selected() {
        assert_eq!(resolve_single_key_dispatch(0), SingleKeyDispatch::Single);
        assert_eq!(resolve_single_key_dispatch(1), SingleKeyDispatch::Single);
        assert_eq!(resolve_single_key_dispatch(2), SingleKeyDispatch::Batch);
        assert_eq!(resolve_single_key_dispatch(10), SingleKeyDispatch::Batch);
    }

    #[test]
    fn failed_unlock_feedback_reports_remaining_attempts_before_cooldown() {
        assert_eq!(failed_unlock_feedback(1), "锁屏密码错误，还可尝试 4 次");
        assert_eq!(failed_unlock_feedback(4), "锁屏密码错误，还可尝试 1 次");
        assert_eq!(failed_unlock_feedback(5), "锁屏密码错误，还可尝试 0 次");
        assert_eq!(failed_unlock_feedback(9), "锁屏密码错误，还可尝试 0 次");
    }
}
