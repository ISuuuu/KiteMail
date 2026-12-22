//! Windows 系统托盘图标、右键菜单、窗口隐藏/唤醒与气球桌面通知。
//!
//! 采用独立后台线程托管隐藏消息窗口（`HylkiTrayWindowClass`），避免侵入
//! GPUI 主窗口的 `WndProc`；所有托盘交互事件通过 `mpsc` 通道发回主线程由
//! `HylkiApp` 轮询消费。

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use kitemail_mail_core::config::NotificationButton;

use crate::i18n::{current_locale, tr, UiLocale};
use crate::sysnotify::MailNotificationRef;

/// 一条待展示的新邮件通知载荷。带动作按钮 + 邮件引用时优先走系统
/// toast（可点击动作），失败或不带动作时回退 `Shell_NotifyIconW` 气泡。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) silent: bool,
    pub(crate) actions: Vec<NotificationButton>,
    pub(crate) reference: Option<MailNotificationRef>,
}

impl Notice {
    /// 仅标题正文（无动作按钮）的最简通知，等价于旧气泡载荷。
    pub(crate) fn plain(title: &str, body: &str, silent: bool) -> Self {
        Self {
            title: title.to_string(),
            body: body.to_string(),
            silent,
            actions: Vec::new(),
            reference: None,
        }
    }
}

/// 托盘图标 / 菜单 / 系统通知触发的用户动作。
///
/// 注意：携带数据的 `NotificationAction` 使其不再 `Copy`，按值传递即可。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TrayCommand {
    ShowWindow,
    /// 托盘左键单击：主窗口可见时隐藏到托盘，隐藏/最小化时恢复显示并前置。
    ToggleWindow,
    NewCompose,
    SyncAll,
    LockNow,
    SystemLockOrSuspend,
    Quit,
    /// 系统通知激活（默认点击 / 动作按钮），参数只含动作 ID 与邮件本地引用。
    NotificationAction(crate::sysnotify::ToastActivation),
}

/// 构造托盘图标悬停提示文案。
pub(crate) fn format_tray_tooltip(unread: u32) -> String {
    if unread == 0 {
        "KiteMail".to_string()
    } else if current_locale() == UiLocale::EnUs {
        if unread == 1 {
            "KiteMail - 1 unread message".to_string()
        } else {
            format!("KiteMail - {unread} unread messages")
        }
    } else {
        format!("KiteMail - {unread} 封未读邮件")
    }
}

/// 构造新邮件气球通知的 `(标题, 正文)`；当 `show_content == false` 时仅展示未读数量而不泄露摘要。
pub(crate) fn format_new_mail_notification(
    delta: u32,
    latest_sender: Option<&str>,
    latest_subject: Option<&str>,
    account_label: Option<&str>,
    show_content: bool,
) -> (String, String) {
    let is_en = current_locale() == UiLocale::EnUs;
    let title = if is_en {
        if delta <= 1 {
            "KiteMail: New message".to_string()
        } else {
            format!("KiteMail: {delta} new messages")
        }
    } else if delta <= 1 {
        "KiteMail 收到新邮件".to_string()
    } else {
        format!("KiteMail 收到 {delta} 封新邮件")
    };
    if !show_content {
        let count = delta.max(1);
        let body = if is_en {
            if count == 1 {
                "You have 1 new unread message".to_string()
            } else {
                format!("You have {count} new unread messages")
            }
        } else {
            format!("您有 {count} 封新未读邮件")
        };
        return (title, body);
    }
    let sender = latest_sender.map(str::trim).filter(|s| !s.is_empty());
    let subject = latest_subject.map(str::trim).filter(|s| !s.is_empty());
    let body = match (sender, subject) {
        (Some(from), Some(subj)) if delta <= 1 => format!("{from}\n{subj}"),
        (Some(from), Some(subj)) => {
            if is_en {
                format!("{from}: {subj} ({delta} new unread)")
            } else {
                format!("{from}: {subj}（共 {delta} 封新未读）")
            }
        }
        (Some(from), None) => {
            if is_en {
                format!("From {from}")
            } else {
                format!("来自 {from}")
            }
        }
        (None, Some(subj)) => subj.to_string(),
        (None, None) => match account_label.map(str::trim).filter(|s| !s.is_empty()) {
            Some(acc) => {
                if is_en {
                    if delta == 1 {
                        format!("{acc}: 1 new unread message")
                    } else {
                        format!("{acc}: {delta} new unread messages")
                    }
                } else {
                    format!("{acc} 有 {delta} 封新未读邮件")
                }
            }
            None => {
                if is_en {
                    if delta == 1 {
                        "1 new unread message in Inbox".to_string()
                    } else {
                        format!("{delta} new unread messages in Inbox")
                    }
                } else {
                    format!("收件箱新增 {delta} 封未读邮件")
                }
            }
        },
    };
    (title, body)
}

/// 将 UTF-8 字符串安全编码并截断写入定长 UTF-16 缓冲区（保证末尾 `\0` 终止）。
pub(crate) fn write_wide_truncated<const N: usize>(buf: &mut [u16; N], text: &str) {
    buf.fill(0);
    if N <= 1 {
        return;
    }
    let mut i = 0;
    for ch in text.chars() {
        let mut units = [0u16; 2];
        let encoded = ch.encode_utf16(&mut units);
        if i + encoded.len() >= N {
            break;
        }
        for &u in encoded.iter() {
            buf[i] = u;
            i += 1;
        }
    }
    buf[i] = 0;
}

pub(crate) const MAX_PENDING_NOTICES: usize = 32;

/// 向有界队列追加一条待发送通知，超出上限时淘汰最旧的一条防止内存无界增长。
pub(crate) fn push_bounded_notice(queue: &mut VecDeque<Notice>, notice: Notice) {
    while queue.len() >= MAX_PENDING_NOTICES {
        queue.pop_front();
    }
    queue.push_back(notice);
}

type WakeupCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct TrayWakeupInner {
    callback: Option<WakeupCallback>,
    channels: Vec<futures::channel::mpsc::Sender<()>>,
}

/// 托盘命令入队或主窗口最小化状态变化时的轻量唤醒中心（支持多订阅通道与回调）。
#[derive(Clone, Default)]
pub(crate) struct TrayWakeupHub {
    inner: Arc<Mutex<TrayWakeupInner>>,
}

impl TrayWakeupHub {
    #[allow(dead_code)]
    pub(crate) fn subscribe(&self) -> futures::channel::mpsc::Receiver<()> {
        let (tx, rx) = futures::channel::mpsc::channel(4);
        if let Ok(mut guard) = self.inner.lock() {
            guard.channels.push(tx);
        }
        rx
    }

    #[allow(dead_code)]
    pub(crate) fn set_notifier(&self, notifier: Option<WakeupCallback>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.callback = notifier;
        }
    }

    pub(crate) fn notify(&self) {
        let callback = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard.channels.retain_mut(|tx| match tx.try_send(()) {
                Ok(()) => true,
                Err(err) => !err.is_disconnected(),
            });
            guard.callback.clone()
        };
        if let Some(cb) = callback {
            cb();
        }
    }
}

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use core::ffi::c_void;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread::JoinHandle;

    use windows::core::{BOOL, PCWSTR};
    use windows::Win32::Foundation::{
        FALSE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, TRUE, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::HBRUSH;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::RemoteDesktop::{
        WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
    };
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_NOSOUND,
        NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumThreadWindows, GetCursorPos,
        GetMessageW, GetWindowLongPtrW, IsIconic, IsWindow, IsWindowVisible, PostMessageW,
        PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow,
        SetWindowLongPtrW, ShowWindow, TrackPopupMenuEx, TranslateMessage, UnregisterClassW,
        EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GWLP_USERDATA, HCURSOR, HICON,
        LR_DEFAULTCOLOR, MF_SEPARATOR, MF_STRING, MSG, PBT_APMSUSPEND, SW_HIDE, SW_RESTORE,
        SW_SHOW, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTALIGN, WINDOW_EX_STYLE,
        WINDOW_STYLE, WINEVENT_OUTOFCONTEXT, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU,
        WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_POWERBROADCAST, WM_RBUTTONUP, WM_WTSSESSION_CHANGE,
        WNDCLASSEXW, WNDCLASS_STYLES, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_DISCONNECT,
        WTS_SESSION_LOCK,
    };

    const WM_TRAYICON: u32 = WM_APP + 1;
    const WM_TRAY_BALLOON: u32 = WM_APP + 2;
    const WM_TRAY_TOOLTIP: u32 = WM_APP + 3;
    const WM_TRAY_ICON_CHANGE: u32 = WM_APP + 4;

    const TRAY_ICON_ID: u32 = 1;

    const MENU_OPEN: u32 = 1001;
    const MENU_COMPOSE: u32 = 1002;
    const MENU_SYNC: u32 = 1003;
    const MENU_QUIT: u32 = 1004;
    const MENU_LOCK: u32 = 1005;

    type TrayEventTarget = (Arc<AtomicUsize>, Arc<AtomicBool>, TrayWakeupHub);

    thread_local! {
        static TRAY_EVENT_TARGET: RefCell<Option<TrayEventTarget>> =
            const { RefCell::new(None) };
    }

    unsafe extern "system" fn win_event_proc(
        _hook: HWINEVENTHOOK,
        event: u32,
        hwnd: HWND,
        _id_object: i32,
        _id_child: i32,
        _event_thread: u32,
        _event_time: u32,
    ) {
        if event != EVENT_SYSTEM_MINIMIZESTART && event != EVENT_SYSTEM_MINIMIZEEND {
            return;
        }
        TRAY_EVENT_TARGET.with(|cell| {
            let borrowed = cell.borrow();
            let Some((ref main_hwnd, ref minimize_pending, ref wakeup)) = *borrowed else {
                return;
            };
            let target = main_hwnd.load(Ordering::Acquire);
            if target != 0 && target == hwnd.0 as usize {
                minimize_pending.store(event == EVENT_SYSTEM_MINIMIZESTART, Ordering::Release);
                wakeup.notify();
            }
        });
    }

    fn new_notify_icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: core::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            ..Default::default()
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(core::iter::once(0)).collect()
    }

    #[derive(Default)]
    struct TrayWindowSlot {
        hwnd: Option<isize>,
        shutdown_requested: bool,
    }

    /// WinRT Toast 异步发送失败时，回传托盘线程补发气泡的通道句柄。
    #[derive(Clone)]
    pub(crate) struct BalloonFallback {
        tray_hwnd: Arc<Mutex<TrayWindowSlot>>,
        pending_balloon: Arc<Mutex<VecDeque<Notice>>>,
    }

    impl BalloonFallback {
        pub(crate) fn send(&self, mut notice: Notice) {
            // 清除动作与引用，保证补发路径直达托盘气泡，不再次进入 WinRT Toast。
            notice.actions.clear();
            notice.reference = None;
            post_notice_to(&self.tray_hwnd, &self.pending_balloon, notice);
        }
    }

    fn post_notice_to(
        tray_hwnd: &Mutex<TrayWindowSlot>,
        pending_balloon: &Mutex<VecDeque<Notice>>,
        notice: Notice,
    ) {
        let guard = tray_hwnd.lock().unwrap_or_else(|p| p.into_inner());
        let Some(hwnd) = guard.hwnd else {
            return;
        };
        if let Ok(mut pending) = pending_balloon.lock() {
            push_bounded_notice(&mut pending, notice);
        }
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd as *mut c_void)),
                WM_TRAY_BALLOON,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    fn enqueue_command(tx: &Sender<TrayCommand>, wakeup: &TrayWakeupHub, cmd: TrayCommand) {
        if tx.send(cmd).is_ok() {
            wakeup.notify();
        }
    }

    struct TrayWindowState {
        tx: Sender<TrayCommand>,
        wakeup: TrayWakeupHub,
        hicon: HICON,
        taskbar_created_msg: u32,
        tray_hwnd: Arc<Mutex<TrayWindowSlot>>,
        pending_balloon: Arc<Mutex<VecDeque<Notice>>>,
        pending_tooltip: Arc<Mutex<Option<String>>>,
        pending_icon_png: Arc<Mutex<Option<&'static [u8]>>>,
        lock_enabled: Arc<AtomicBool>,
        tooltip: String,
        /// WinRT 系统通知（toast）管理器；创建失败时为 `None`，全部走气泡。
        toast: Option<crate::sysnotify::ToastManager>,
    }

    unsafe fn add_tray_icon(hwnd: HWND, hicon: HICON, tooltip: &str) {
        let mut nid = new_notify_icon_data(hwnd);
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = hicon;
        write_wide_truncated(&mut nid.szTip, tooltip);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }

    unsafe fn delete_tray_icon(hwnd: HWND) {
        let nid = new_notify_icon_data(hwnd);
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }

    unsafe fn update_tooltip(hwnd: HWND, tip: &str) {
        let mut nid = new_notify_icon_data(hwnd);
        nid.uFlags = NIF_TIP;
        write_wide_truncated(&mut nid.szTip, tip);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }

    unsafe fn update_tray_icon(hwnd: HWND, hicon: HICON) {
        let mut nid = new_notify_icon_data(hwnd);
        nid.uFlags = NIF_ICON;
        nid.hIcon = hicon;
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }

    unsafe fn show_balloon(hwnd: HWND, title: &str, body: &str, silent: bool) {
        let mut nid = new_notify_icon_data(hwnd);
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = if silent {
            NIIF_INFO | NIIF_NOSOUND
        } else {
            NIIF_INFO
        };
        write_wide_truncated(&mut nid.szInfoTitle, title);
        write_wide_truncated(&mut nid.szInfo, body);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }

    unsafe fn show_context_menu(hwnd: HWND, state: &Rc<RefCell<TrayWindowState>>) {
        // 先读取所需状态并释放 RefCell 借用，再进入可能重入 WndProc 的 TrackPopupMenuEx。
        let (lock_enabled, tx, wakeup) = {
            let s = state.borrow();
            (
                s.lock_enabled.load(Ordering::Acquire),
                s.tx.clone(),
                s.wakeup.clone(),
            )
        };

        let Ok(hmenu) = CreatePopupMenu() else {
            return;
        };
        let open_label = to_wide_null(tr("打开 KiteMail", "Open KiteMail"));
        let compose_label = to_wide_null(tr("写新邮件", "New message"));
        let sync_label = to_wide_null(tr("同步所有账号", "Sync all accounts"));
        let lock_label = to_wide_null(tr("立即锁定", "Lock now"));
        let quit_label = to_wide_null(tr("退出 KiteMail", "Quit KiteMail"));

        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_OPEN as usize,
            PCWSTR(open_label.as_ptr()),
        );
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_COMPOSE as usize,
            PCWSTR(compose_label.as_ptr()),
        );
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_SYNC as usize,
            PCWSTR(sync_label.as_ptr()),
        );
        if lock_enabled {
            let _ = AppendMenuW(
                hmenu,
                MF_STRING,
                MENU_LOCK as usize,
                PCWSTR(lock_label.as_ptr()),
            );
        }
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_QUIT as usize,
            PCWSTR(quit_label.as_ptr()),
        );

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            hmenu,
            (TPM_RIGHTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        )
        .0 as u32;
        let _ = DestroyMenu(hmenu);
        // Win32 托盘弹出菜单规范要求在 TrackPopupMenuEx 后投递 WM_NULL，确保下次点击外部时菜单正常消失。
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));

        match cmd {
            MENU_OPEN => enqueue_command(&tx, &wakeup, TrayCommand::ShowWindow),
            MENU_COMPOSE => enqueue_command(&tx, &wakeup, TrayCommand::NewCompose),
            MENU_SYNC => enqueue_command(&tx, &wakeup, TrayCommand::SyncAll),
            MENU_LOCK => enqueue_command(&tx, &wakeup, TrayCommand::LockNow),
            MENU_QUIT => enqueue_command(&tx, &wakeup, TrayCommand::Quit),
            _ => {}
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_CLOSE {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        if msg == WM_DESTROY {
            let _ = WTSUnRegisterSessionNotification(hwnd);
            let raw = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *const RefCell<TrayWindowState>;
            if !raw.is_null() {
                let state = Rc::from_raw(raw);
                delete_tray_icon(hwnd);
                if let Ok(mut guard) = state.try_borrow_mut() {
                    if let Ok(mut slot) = guard.tray_hwnd.lock() {
                        if slot.hwnd == Some(hwnd.0 as isize) {
                            slot.hwnd = None;
                        }
                    }
                    if !guard.hicon.is_invalid() {
                        let _ = DestroyIcon(guard.hicon);
                        guard.hicon = HICON::default();
                    }
                };
            }
            PostQuitMessage(0);
            return LRESULT(0);
        }

        let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<TrayWindowState>;
        if !raw.is_null() {
            Rc::increment_strong_count(raw);
            let state = Rc::from_raw(raw);
            let taskbar_info = {
                let s = state.borrow();
                (s.taskbar_created_msg != 0 && msg == s.taskbar_created_msg)
                    .then(|| (s.hicon, s.tooltip.clone()))
            };
            if let Some((hicon, tooltip)) = taskbar_info {
                add_tray_icon(hwnd, hicon, &tooltip);
                return LRESULT(0);
            }
            match msg {
                WM_TRAYICON => {
                    let event = (lparam.0 as u32) & 0xFFFF;
                    match event {
                        WM_LBUTTONUP => {
                            let (tx, wakeup) = {
                                let s = state.borrow();
                                (s.tx.clone(), s.wakeup.clone())
                            };
                            enqueue_command(&tx, &wakeup, TrayCommand::ToggleWindow);
                        }
                        NIN_BALLOONUSERCLICK => {
                            let (tx, wakeup) = {
                                let s = state.borrow();
                                (s.tx.clone(), s.wakeup.clone())
                            };
                            enqueue_command(&tx, &wakeup, TrayCommand::ShowWindow);
                        }
                        WM_RBUTTONUP | WM_CONTEXTMENU => {
                            show_context_menu(hwnd, &state);
                        }
                        _ => {}
                    }
                    return LRESULT(0);
                }
                WM_TRAY_BALLOON => {
                    let (pending_balloon, toast) = {
                        let s = state.borrow();
                        (Arc::clone(&s.pending_balloon), s.toast.clone())
                    };
                    loop {
                        let next = pending_balloon
                            .lock()
                            .ok()
                            .and_then(|mut guard| guard.pop_front());
                        let Some(notice) = next else {
                            break;
                        };
                        // 单封邮件携带有效引用时优先走系统 toast（无动作按钮也走，
                        // 点击通知主体可直达邮件；动作按钮列表可为空）；激活事件经
                        // TrayCommand::NotificationAction 回主循环，toast 不可用或失败
                        // 则回退现有气泡。
                        let via_toast = match (&toast, notice.reference.as_ref()) {
                            (Some(toast), Some(reference)) => toast.show(
                                &notice.title,
                                &notice.body,
                                &notice.actions,
                                reference,
                                notice.silent,
                            ),
                            _ => false,
                        };
                        if !via_toast {
                            show_balloon(hwnd, &notice.title, &notice.body, notice.silent);
                        }
                    }
                    return LRESULT(0);
                }
                WM_TRAY_TOOLTIP => {
                    let pending_tooltip = Arc::clone(&state.borrow().pending_tooltip);
                    let next = pending_tooltip
                        .lock()
                        .ok()
                        .and_then(|mut guard| guard.take());
                    if let Some(tip) = next {
                        state.borrow_mut().tooltip = tip.clone();
                        update_tooltip(hwnd, &tip);
                    }
                    return LRESULT(0);
                }
                WM_TRAY_ICON_CHANGE => {
                    let pending_icon_png = Arc::clone(&state.borrow().pending_icon_png);
                    let next = pending_icon_png
                        .lock()
                        .ok()
                        .and_then(|mut guard| guard.take());
                    if let Some(icon_png) = next {
                        let new_hicon = CreateIconFromResourceEx(
                            icon_png,
                            true,
                            0x0003_0000,
                            32,
                            32,
                            LR_DEFAULTCOLOR,
                        )
                        .unwrap_or_default();
                        if !new_hicon.is_invalid() {
                            update_tray_icon(hwnd, new_hicon);
                            let old_hicon = {
                                let mut s = state.borrow_mut();
                                let prev = s.hicon;
                                s.hicon = new_hicon;
                                prev
                            };
                            if !old_hicon.is_invalid() {
                                let _ = DestroyIcon(old_hicon);
                            }
                        }
                    }
                    return LRESULT(0);
                }
                WM_WTSSESSION_CHANGE => {
                    if matches!(
                        wparam.0 as u32,
                        WTS_SESSION_LOCK | WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT
                    ) {
                        let (tx, wakeup) = {
                            let s = state.borrow();
                            (s.tx.clone(), s.wakeup.clone())
                        };
                        enqueue_command(&tx, &wakeup, TrayCommand::SystemLockOrSuspend);
                    }
                    return LRESULT(0);
                }
                WM_POWERBROADCAST => {
                    if wparam.0 as u32 == PBT_APMSUSPEND {
                        let (tx, wakeup) = {
                            let s = state.borrow();
                            (s.tx.clone(), s.wakeup.clone())
                        };
                        enqueue_command(&tx, &wakeup, TrayCommand::SystemLockOrSuspend);
                    }
                }
                WM_COMMAND => {
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    /// 捕获当前 UI 线程的顶层主窗口 HWND。
    pub(crate) fn find_current_thread_main_hwnd() -> usize {
        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let slot = &mut *(lparam.0 as *mut usize);
            if *slot == 0 && !hwnd.is_invalid() && IsWindowVisible(hwnd).as_bool() {
                *slot = hwnd.0 as usize;
                return FALSE;
            }
            TRUE
        }
        unsafe extern "system" fn enum_any_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let slot = &mut *(lparam.0 as *mut usize);
            if *slot == 0 && !hwnd.is_invalid() {
                *slot = hwnd.0 as usize;
                return FALSE;
            }
            TRUE
        }
        let mut found: usize = 0;
        unsafe {
            let tid = GetCurrentThreadId();
            let _ = EnumThreadWindows(
                tid,
                Some(enum_proc),
                LPARAM((&mut found as *mut usize) as isize),
            );
            if found == 0 {
                let _ = EnumThreadWindows(
                    tid,
                    Some(enum_any_proc),
                    LPARAM((&mut found as *mut usize) as isize),
                );
            }
        }
        found
    }

    fn publish_tray_window(slot: &Mutex<TrayWindowSlot>, hwnd: isize) -> bool {
        let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
        if guard.shutdown_requested || guard.hwnd.is_some() {
            return false;
        }
        guard.hwnd = Some(hwnd);
        true
    }

    #[cfg(test)]
    fn request_tray_shutdown(slot: &Mutex<TrayWindowSlot>) -> Option<isize> {
        let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
        guard.shutdown_requested = true;
        guard.hwnd.take()
    }

    pub(crate) struct TrayHandle {
        rx: Mutex<Receiver<TrayCommand>>,
        tray_hwnd: Arc<Mutex<TrayWindowSlot>>,
        main_hwnd: Arc<AtomicUsize>,
        minimize_event_pending: Arc<AtomicBool>,
        pending_balloon: Arc<Mutex<VecDeque<Notice>>>,
        pending_tooltip: Arc<Mutex<Option<String>>>,
        pending_icon_png: Arc<Mutex<Option<&'static [u8]>>>,
        lock_enabled: Arc<AtomicBool>,
        wakeup: TrayWakeupHub,
        thread: Mutex<Option<JoinHandle<()>>>,
    }

    impl TrayHandle {
        pub(crate) fn start(icon_png: &'static [u8]) -> Option<Self> {
            let (tx, rx) = mpsc::channel();
            let tray_hwnd = Arc::new(Mutex::new(TrayWindowSlot::default()));
            let tray_hwnd_bg = Arc::clone(&tray_hwnd);
            let main_hwnd = Arc::new(AtomicUsize::new(0));
            let main_hwnd_bg = Arc::clone(&main_hwnd);
            let minimize_event_pending = Arc::new(AtomicBool::new(false));
            let minimize_event_pending_bg = Arc::clone(&minimize_event_pending);
            let pending_balloon = Arc::new(Mutex::new(VecDeque::new()));
            let pending_balloon_bg = Arc::clone(&pending_balloon);
            let pending_tooltip = Arc::new(Mutex::new(None));
            let pending_tooltip_bg = Arc::clone(&pending_tooltip);
            let pending_icon_png = Arc::new(Mutex::new(None));
            let pending_icon_png_bg = Arc::clone(&pending_icon_png);
            let lock_enabled = Arc::new(AtomicBool::new(false));
            let lock_enabled_bg = Arc::clone(&lock_enabled);
            let wakeup = TrayWakeupHub::default();
            let wakeup_bg = wakeup.clone();
            let thread = std::thread::Builder::new()
                .name("kitemail-win-tray".to_string())
                .spawn(move || unsafe {
                    let hinstance = GetModuleHandleW(PCWSTR::null())
                        .map(|m| HINSTANCE(m.0))
                        .unwrap_or_default();
                    let class_name = to_wide_null("KiteMailTrayWindowClass");
                    let wc = WNDCLASSEXW {
                        cbSize: core::mem::size_of::<WNDCLASSEXW>() as u32,
                        style: WNDCLASS_STYLES(0),
                        lpfnWndProc: Some(tray_wnd_proc),
                        cbClsExtra: 0,
                        cbWndExtra: 0,
                        hInstance: hinstance,
                        hIcon: HICON::default(),
                        hCursor: HCURSOR::default(),
                        hbrBackground: HBRUSH::default(),
                        lpszMenuName: PCWSTR::null(),
                        lpszClassName: PCWSTR(class_name.as_ptr()),
                        hIconSm: HICON::default(),
                    };
                    let class_registered = RegisterClassExW(&wc) != 0;

                    let window_title = to_wide_null("KiteMail Tray");
                    let Ok(hwnd) = CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        PCWSTR(class_name.as_ptr()),
                        PCWSTR(window_title.as_ptr()),
                        WINDOW_STYLE(0),
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        Some(hinstance),
                        None,
                    ) else {
                        if class_registered {
                            let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
                        }
                        return;
                    };

                    let hicon = CreateIconFromResourceEx(
                        icon_png,
                        true,
                        0x0003_0000,
                        32,
                        32,
                        LR_DEFAULTCOLOR,
                    )
                    .unwrap_or_default();
                    let taskbar_msg_name = to_wide_null("TaskbarCreated");
                    let taskbar_created_msg =
                        RegisterWindowMessageW(PCWSTR(taskbar_msg_name.as_ptr()));

                    // WinRT 系统通知管理器在托盘线程创建（windows-core 会自动
                    // 完成 MTA 初始化）；失败时为 None，通知全部走气泡回退。
                    let fallback = BalloonFallback {
                        tray_hwnd: Arc::clone(&tray_hwnd_bg),
                        pending_balloon: Arc::clone(&pending_balloon_bg),
                    };
                    let toast = crate::sysnotify::ToastManager::new(
                        tx.clone(),
                        wakeup_bg.clone(),
                        fallback,
                    );

                    let state = Rc::new(RefCell::new(TrayWindowState {
                        tx,
                        wakeup: wakeup_bg.clone(),
                        hicon,
                        taskbar_created_msg,
                        tray_hwnd: Arc::clone(&tray_hwnd_bg),
                        pending_balloon: pending_balloon_bg,
                        pending_tooltip: pending_tooltip_bg,
                        pending_icon_png: pending_icon_png_bg,
                        lock_enabled: lock_enabled_bg,
                        tooltip: "KiteMail".to_string(),
                        toast,
                    }));
                    let state_ptr = Rc::into_raw(state);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                    let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
                    add_tray_icon(hwnd, hicon, "KiteMail");
                    if publish_tray_window(&tray_hwnd_bg, hwnd.0 as isize) {
                        TRAY_EVENT_TARGET.with(|cell| {
                            *cell.borrow_mut() =
                                Some((main_hwnd_bg, minimize_event_pending_bg, wakeup_bg));
                        });
                        let hook = SetWinEventHook(
                            EVENT_SYSTEM_MINIMIZESTART,
                            EVENT_SYSTEM_MINIMIZEEND,
                            None,
                            Some(win_event_proc),
                            std::process::id(),
                            0,
                            WINEVENT_OUTOFCONTEXT,
                        );
                        let mut msg = MSG::default();
                        loop {
                            let ret = GetMessageW(&mut msg, None, 0, 0);
                            if ret.0 <= 0 {
                                break;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        if !hook.is_invalid() {
                            let _ = UnhookWinEvent(hook);
                        }
                        TRAY_EVENT_TARGET.with(|cell| {
                            *cell.borrow_mut() = None;
                        });
                        {
                            let mut slot = tray_hwnd_bg.lock().unwrap_or_else(|p| p.into_inner());
                            if slot.hwnd == Some(hwnd.0 as isize) {
                                slot.hwnd = None;
                            }
                        }
                        if IsWindow(Some(hwnd)).as_bool() {
                            let _ = DestroyWindow(hwnd);
                        }
                    } else {
                        // Shutdown raced with initialization: destroy on the owning thread.
                        let _ = DestroyWindow(hwnd);
                    }
                    if class_registered {
                        let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
                    }
                })
                .ok()?;

            Some(Self {
                rx: Mutex::new(rx),
                tray_hwnd,
                main_hwnd,
                minimize_event_pending,
                pending_balloon,
                pending_tooltip,
                pending_icon_png,
                lock_enabled,
                wakeup,
                thread: Mutex::new(Some(thread)),
            })
        }

        /// 读取并清除待确认的最小化事件标志（避免 `EVENT_SYSTEM_MINIMIZESTART` 早于 `IsIconic` 生效）。
        pub(crate) fn take_minimize_event_pending(&self) -> bool {
            self.minimize_event_pending.swap(false, Ordering::AcqRel)
        }

        /// 订阅托盘命令入队 / 主窗口最小化状态变更唤醒信号（供事件驱动消费）。
        #[allow(dead_code)]
        pub(crate) fn subscribe_wakeup(&self) -> futures::channel::mpsc::Receiver<()> {
            self.wakeup.subscribe()
        }

        /// 注册轻量唤醒回调（与 `subscribe_wakeup` 互补）。
        #[allow(dead_code)]
        pub(crate) fn set_wakeup_notifier(&self, notifier: Option<WakeupCallback>) {
            self.wakeup.set_notifier(notifier);
        }

        /// 手动触发一次唤醒通知（如窗口属性由调用方变更后）。
        #[allow(dead_code)]
        pub(crate) fn notify_wakeup(&self) {
            self.wakeup.notify();
        }

        /// 更新托盘右键菜单是否展示「立即锁定」菜单项。
        pub(crate) fn set_lock_enabled(&self, enabled: bool) {
            self.lock_enabled.store(enabled, Ordering::Release);
        }

        /// 记录 GPUI 主窗口 HWND（须在主 UI 线程调用）。
        pub(crate) fn set_main_hwnd(&self, hwnd: usize) {
            if hwnd != 0 {
                self.main_hwnd.store(hwnd, Ordering::Release);
            }
        }

        fn ensure_main_hwnd(&self) -> HWND {
            let mut raw = self.main_hwnd.load(Ordering::Acquire);
            if raw == 0 {
                raw = find_current_thread_main_hwnd();
                if raw != 0 {
                    self.main_hwnd.store(raw, Ordering::Release);
                }
            }
            HWND(raw as *mut c_void)
        }

        /// 将主窗口隐藏到托盘（不在任务栏显示）。
        pub(crate) fn hide_main_window(&self) -> bool {
            let hwnd = self.ensure_main_hwnd();
            if hwnd.is_invalid() {
                return false;
            }
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            true
        }

        /// 恢复显示主窗口并前置聚焦。
        pub(crate) fn show_main_window(&self) -> bool {
            let hwnd = self.ensure_main_hwnd();
            if hwnd.is_invalid() {
                return false;
            }
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let _ = SetForegroundWindow(hwnd);
            }
            true
        }

        /// 主窗口当前是否处于可见但最小化状态（供 minimize_to_tray 自动隐藏到托盘）。
        pub(crate) fn is_main_window_minimized(&self) -> bool {
            let hwnd = HWND(self.main_hwnd.load(Ordering::Acquire) as *mut c_void);
            if hwnd.is_invalid() {
                return false;
            }
            unsafe { IsWindowVisible(hwnd).as_bool() && IsIconic(hwnd).as_bool() }
        }

        /// 主窗口当前是否正常显示（可见且未最小化）；供左键显隐切换判断。
        pub(crate) fn is_main_window_visible(&self) -> bool {
            let hwnd = HWND(self.main_hwnd.load(Ordering::Acquire) as *mut c_void);
            if hwnd.is_invalid() {
                return false;
            }
            unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
        }

        /// 弹出 Windows 托盘气球通知（`NIF_INFO`）。
        ///
        /// `silent` 为真时附带 `NIIF_NOSOUND`：系统不为气泡发声，提示音只由
        /// 应用按「新邮件提示音」开关播放，避免系统默认音绕过开关。
        pub(crate) fn show_notification(&self, title: &str, body: &str, silent: bool) {
            self.post_notice(Notice::plain(title, body, silent));
        }

        /// 弹出单封新邮件的系统通知（优先 WinRT toast，动作按钮可为空；失败
        /// 回退 `Shell_NotifyIconW` 气泡，气泡只展示标题正文）。
        pub(crate) fn show_notification_with_actions(
            &self,
            title: &str,
            body: &str,
            silent: bool,
            actions: &[NotificationButton],
            reference: &MailNotificationRef,
        ) {
            self.post_notice(Notice {
                title: title.to_string(),
                body: body.to_string(),
                silent,
                actions: actions.to_vec(),
                reference: Some(reference.clone()),
            });
        }

        fn post_notice(&self, notice: Notice) {
            post_notice_to(&self.tray_hwnd, &self.pending_balloon, notice);
        }

        /// 更新托盘图标悬停提示文案。
        pub(crate) fn set_tooltip(&self, tooltip: String) {
            let guard = self.tray_hwnd.lock().unwrap_or_else(|p| p.into_inner());
            let Some(hwnd) = guard.hwnd else {
                return;
            };
            if let Ok(mut pending) = self.pending_tooltip.lock() {
                *pending = Some(tooltip);
            }
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as *mut c_void)),
                    WM_TRAY_TOOLTIP,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }

        /// 运行时切换托盘图标 PNG 资源。
        pub(crate) fn set_icon_png(&self, icon_png: &'static [u8]) {
            let guard = self.tray_hwnd.lock().unwrap_or_else(|p| p.into_inner());
            let Some(hwnd) = guard.hwnd else {
                return;
            };
            if let Ok(mut pending) = self.pending_icon_png.lock() {
                *pending = Some(icon_png);
            }
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as *mut c_void)),
                    WM_TRAY_ICON_CHANGE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }

        /// 拉取所有尚未处理的托盘菜单 / 点击命令。
        pub(crate) fn drain_commands(&self) -> Vec<TrayCommand> {
            let mut out = Vec::new();
            if let Ok(rx) = self.rx.lock() {
                while let Ok(cmd) = rx.try_recv() {
                    out.push(cmd);
                }
            }
            out
        }

        /// 主动销毁托盘图标并回收后台线程（退出时调用，避免残留幽灵图标）。
        pub(crate) fn shutdown(&self) {
            {
                let mut guard = self.tray_hwnd.lock().unwrap_or_else(|p| p.into_inner());
                guard.shutdown_requested = true;
                if let Some(hwnd) = guard.hwnd.take() {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd as *mut c_void)),
                            WM_CLOSE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            }
            if let Ok(mut guard) = self.thread.lock() {
                if let Some(handle) = guard.take() {
                    let _ = handle.join();
                }
            }
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    #[cfg(test)]
    pub(crate) fn notify_icon_data_size() -> usize {
        core::mem::size_of::<NOTIFYICONDATAW>()
    }

    #[cfg(test)]
    mod lifecycle_tests {
        use super::*;

        #[test]
        fn shutdown_during_startup_prevents_window_publication() {
            let slot = Mutex::new(TrayWindowSlot::default());
            assert_eq!(request_tray_shutdown(&slot), None);
            assert!(!publish_tray_window(&slot, 42));
            assert_eq!(request_tray_shutdown(&slot), None);
        }

        #[test]
        fn shutdown_after_publication_returns_window_once() {
            let slot = Mutex::new(TrayWindowSlot::default());
            assert!(publish_tray_window(&slot, 42));
            assert_eq!(request_tray_shutdown(&slot), Some(42));
            assert_eq!(request_tray_shutdown(&slot), None);
        }

        #[test]
        fn enqueue_command_triggers_wakeup_subscribers() {
            let (tx, rx) = mpsc::channel();
            let wakeup = TrayWakeupHub::default();
            let mut sub = wakeup.subscribe();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_cl = Arc::clone(&hits);
            wakeup.set_notifier(Some(Arc::new(move || {
                hits_cl.fetch_add(1, Ordering::Relaxed);
            })));

            enqueue_command(&tx, &wakeup, TrayCommand::SyncAll);
            assert_eq!(rx.try_recv().unwrap(), TrayCommand::SyncAll);
            assert_eq!(hits.load(Ordering::Relaxed), 1);
            assert!(sub.try_recv().is_ok());

            // 丢弃订阅端后再次触发不会 panic 且会自动清理失效通道。
            drop(sub);
            wakeup.notify();
            assert_eq!(hits.load(Ordering::Relaxed), 2);
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod stub {
    use super::*;

    pub(crate) fn find_current_thread_main_hwnd() -> usize {
        0
    }

    pub(crate) struct TrayHandle {
        wakeup: TrayWakeupHub,
    }

    impl TrayHandle {
        pub(crate) fn start(_icon_png: &'static [u8]) -> Option<Self> {
            None
        }
        #[allow(dead_code)]
        pub(crate) fn subscribe_wakeup(&self) -> futures::channel::mpsc::Receiver<()> {
            self.wakeup.subscribe()
        }
        #[allow(dead_code)]
        pub(crate) fn set_wakeup_notifier(&self, notifier: Option<WakeupCallback>) {
            self.wakeup.set_notifier(notifier);
        }
        #[allow(dead_code)]
        pub(crate) fn notify_wakeup(&self) {
            self.wakeup.notify();
        }
        pub(crate) fn set_main_hwnd(&self, _hwnd: usize) {}
        pub(crate) fn hide_main_window(&self) -> bool {
            false
        }
        pub(crate) fn show_main_window(&self) -> bool {
            false
        }
        pub(crate) fn is_main_window_minimized(&self) -> bool {
            false
        }
        pub(crate) fn is_main_window_visible(&self) -> bool {
            false
        }
        pub(crate) fn take_minimize_event_pending(&self) -> bool {
            false
        }
        pub(crate) fn show_notification(&self, _title: &str, _body: &str, _silent: bool) {}
        pub(crate) fn show_notification_with_actions(
            &self,
            title: &str,
            body: &str,
            silent: bool,
            _actions: &[NotificationButton],
            _reference: &MailNotificationRef,
        ) {
            self.show_notification(title, body, silent);
        }
        pub(crate) fn set_tooltip(&self, _tooltip: String) {}
        pub(crate) fn set_icon_png(&self, _icon_png: &'static [u8]) {}
        pub(crate) fn set_lock_enabled(&self, _enabled: bool) {}
        pub(crate) fn drain_commands(&self) -> Vec<TrayCommand> {
            Vec::new()
        }
        pub(crate) fn shutdown(&self) {}
    }
}

#[cfg(target_os = "windows")]
pub(crate) use win::{find_current_thread_main_hwnd, BalloonFallback, TrayHandle};

#[cfg(not(target_os = "windows"))]
pub(crate) use stub::{find_current_thread_main_hwnd, TrayHandle};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_wide_truncated_preserves_null_terminator_and_utf16_boundaries() {
        let mut buf = [0u16; 11];
        write_wide_truncated(&mut buf, "KiteMail 邮件客户端通知");
        assert_eq!(buf[10], 0);
        let decoded = String::from_utf16_lossy(&buf[..10]);
        assert_eq!(decoded, "KiteMail 邮");

        // 含代理对字符（4 字节 UTF-8 / 2 个 UTF-16 码元）不应截断到半个代理对。
        let mut emoji_buf = [0u16; 4];
        write_wide_truncated(&mut emoji_buf, "ab🎉c");
        // "ab" 占 2，加 "🎉" 需要 2，总长 4 超过 N-1=3，因此只保留 "ab\0"。
        assert_eq!(&emoji_buf, &[b'a' as u16, b'b' as u16, 0, 0]);
    }

    #[test]
    fn tray_tooltip_and_notification_formatting() {
        assert_eq!(format_tray_tooltip(0), "KiteMail");
        assert_eq!(format_tray_tooltip(5), "KiteMail - 5 封未读邮件");

        let (title, body) = format_new_mail_notification(
            1,
            Some("Alice"),
            Some("项目进度更新"),
            Some("work@example.com"),
            true,
        );
        assert_eq!(title, "KiteMail 收到新邮件");
        assert_eq!(body, "Alice\n项目进度更新");

        let (title, body) = format_new_mail_notification(
            3,
            Some("Bob"),
            Some("周报"),
            Some("work@example.com"),
            true,
        );
        assert_eq!(title, "KiteMail 收到 3 封新邮件");
        assert_eq!(body, "Bob: 周报（共 3 封新未读）");

        let (title, body) =
            format_new_mail_notification(2, None, None, Some("work@example.com"), true);
        assert_eq!(title, "KiteMail 收到 2 封新邮件");
        assert_eq!(body, "work@example.com 有 2 封新未读邮件");

        // 关闭内容隐私展示时不得泄露发件人、主题与账号信息。
        let (title, body) = format_new_mail_notification(
            1,
            Some("Alice"),
            Some("机密合同"),
            Some("work@example.com"),
            false,
        );
        assert_eq!(title, "KiteMail 收到新邮件");
        assert_eq!(body, "您有 1 封新未读邮件");

        let (title, body) = format_new_mail_notification(
            4,
            Some("Bob"),
            Some("财报"),
            Some("work@example.com"),
            false,
        );
        assert_eq!(title, "KiteMail 收到 4 封新邮件");
        assert_eq!(body, "您有 4 封新未读邮件");
    }

    #[cfg(all(target_os = "windows", target_pointer_width = "64"))]
    #[test]
    fn notify_icon_data_w_matches_win64_abi_size() {
        // Vista+ NOTIFYICONDATAW 在 64 位 Windows 下的标准结构大小为 976 字节。
        assert_eq!(win::notify_icon_data_size(), 976);
    }

    #[test]
    fn bounded_notice_queue_preserves_latest_32_notices() {
        let mut queue = VecDeque::new();
        for i in 0..40 {
            push_bounded_notice(&mut queue, Notice::plain(&format!("t{i}"), "body", true));
        }
        assert_eq!(queue.len(), MAX_PENDING_NOTICES);
        assert_eq!(queue.front().unwrap().title, "t8");
        assert_eq!(queue.back().unwrap().title, "t39");
    }
}
