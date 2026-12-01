//! Windows 系统托盘图标、右键菜单、窗口隐藏/唤醒与气球桌面通知。
//!
//! 采用独立后台线程托管隐藏消息窗口（`HylkiTrayWindowClass`），避免侵入
//! GPUI 主窗口的 `WndProc`；所有托盘交互事件通过 `mpsc` 通道发回主线程由
//! `HylkiApp` 轮询消费。

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use kitemail_mail_core::config::NotificationButton;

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
    let title = if delta <= 1 {
        "KiteMail 收到新邮件".to_string()
    } else {
        format!("KiteMail 收到 {delta} 封新邮件")
    };
    if !show_content {
        let count = delta.max(1);
        let body = format!("您有 {count} 封新未读邮件");
        return (title, body);
    }
    let sender = latest_sender.map(str::trim).filter(|s| !s.is_empty());
    let subject = latest_subject.map(str::trim).filter(|s| !s.is_empty());
    let body = match (sender, subject) {
        (Some(from), Some(subj)) if delta <= 1 => format!("{from}\n{subj}"),
        (Some(from), Some(subj)) => format!("{from}: {subj}（共 {delta} 封新未读）"),
        (Some(from), None) => format!("来自 {from}"),
        (None, Some(subj)) => subj.to_string(),
        (None, None) => match account_label.map(str::trim).filter(|s| !s.is_empty()) {
            Some(acc) => format!("{acc} 有 {delta} 封新未读邮件"),
            None => format!("收件箱新增 {delta} 封未读邮件"),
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

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use core::ffi::c_void;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread::JoinHandle;

    type Hwnd = *mut c_void;
    type Hicon = *mut c_void;
    type Hinstance = *mut c_void;
    type Hmenu = *mut c_void;
    type Hbrush = *mut c_void;
    type Hcursor = *mut c_void;

    const WM_NULL: u32 = 0x0000;
    const WM_DESTROY: u32 = 0x0002;
    const WM_CLOSE: u32 = 0x0010;
    const WM_COMMAND: u32 = 0x0111;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_CONTEXTMENU: u32 = 0x007B;
    const WM_USER: u32 = 0x0400;
    const WM_APP: u32 = 0x8000;

    const WM_TRAYICON: u32 = WM_APP + 1;
    const WM_TRAY_BALLOON: u32 = WM_APP + 2;
    const WM_TRAY_TOOLTIP: u32 = WM_APP + 3;
    const NIN_BALLOONUSERCLICK: u32 = WM_USER + 5;

    const TRAY_ICON_ID: u32 = 1;
    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_MODIFY: u32 = 0x0000_0001;
    const NIM_DELETE: u32 = 0x0000_0002;

    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;
    const NIF_INFO: u32 = 0x0000_0010;
    const NIIF_INFO: u32 = 0x0000_0001;
    /// 气泡静音：不让系统为托盘气球播放默认提示音（提示音由应用自己按开关播放）。
    const NIIF_NOSOUND: u32 = 0x0000_0010;

    const MF_STRING: u32 = 0x0000_0000;
    const MF_SEPARATOR: u32 = 0x0000_0800;
    const TPM_RIGHTALIGN: u32 = 0x0008;
    const TPM_BOTTOMALIGN: u32 = 0x0020;
    const TPM_RETURNCMD: u32 = 0x0100;
    const TPM_NONOTIFY: u32 = 0x0080;

    const SW_HIDE: i32 = 0;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;

    const GWLP_USERDATA: i32 = -21;
    const LR_DEFAULTCOLOR: u32 = 0x0000;

    const MENU_OPEN: u32 = 1001;
    const MENU_COMPOSE: u32 = 1002;
    const MENU_SYNC: u32 = 1003;
    const MENU_QUIT: u32 = 1004;
    const MENU_LOCK: u32 = 1005;

    const NOTIFY_FOR_THIS_SESSION: u32 = 0;
    const WM_WTSSESSION_CHANGE: u32 = 0x02B1;
    const WTS_CONSOLE_DISCONNECT: usize = 0x2;
    const WTS_REMOTE_DISCONNECT: usize = 0x4;
    const WTS_SESSION_LOCK: usize = 0x7;
    const WM_POWERBROADCAST: u32 = 0x0218;
    const PBT_APMSUSPEND: usize = 0x4;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    impl Default for Guid {
        fn default() -> Self {
            Self {
                data1: 0,
                data2: 0,
                data3: 0,
                data4: [0; 8],
            }
        }
    }

    #[repr(C)]
    pub(crate) struct NotifyIconDataW {
        cb_size: u32,
        h_wnd: Hwnd,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: Hicon,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_timeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: Guid,
        h_balloon_icon: Hicon,
    }

    impl NotifyIconDataW {
        fn zeroed(hwnd: Hwnd) -> Self {
            Self {
                cb_size: core::mem::size_of::<Self>() as u32,
                h_wnd: hwnd,
                u_id: TRAY_ICON_ID,
                u_flags: 0,
                u_callback_message: 0,
                h_icon: core::ptr::null_mut(),
                sz_tip: [0; 128],
                dw_state: 0,
                dw_state_mask: 0,
                sz_info: [0; 256],
                u_timeout_or_version: 0,
                sz_info_title: [0; 64],
                dw_info_flags: 0,
                guid_item: Guid::default(),
                h_balloon_icon: core::ptr::null_mut(),
            }
        }
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: Point,
        l_private: u32,
    }

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Hinstance,
        h_icon: Hicon,
        h_cursor: Hcursor,
        hbr_background: Hbrush,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: Hicon,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        fn GetCurrentThreadId() -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
        fn UnregisterClassW(lp_class_name: *const u16, h_instance: Hinstance) -> i32;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: Hwnd,
            h_menu: Hmenu,
            h_instance: Hinstance,
            lp_param: *mut c_void,
        ) -> Hwnd;
        fn DestroyWindow(h_wnd: Hwnd) -> i32;
        fn DefWindowProcW(h_wnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn GetMessageW(
            lp_msg: *mut Msg,
            h_wnd: Hwnd,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
        ) -> i32;
        fn TranslateMessage(lp_msg: *const Msg) -> i32;
        fn DispatchMessageW(lp_msg: *const Msg) -> isize;
        fn PostMessageW(h_wnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn PostQuitMessage(n_exit_code: i32);
        fn SetWindowLongPtrW(h_wnd: Hwnd, n_index: i32, dw_new_long: isize) -> isize;
        fn GetWindowLongPtrW(h_wnd: Hwnd, n_index: i32) -> isize;
        fn RegisterWindowMessageW(lp_string: *const u16) -> u32;
        fn CreateIconFromResourceEx(
            presbits: *const u8,
            dw_res_size: u32,
            f_icon: i32,
            dw_ver: u32,
            cx_desired: i32,
            cy_desired: i32,
            flags: u32,
        ) -> Hicon;
        fn DestroyIcon(h_icon: Hicon) -> i32;
        fn CreatePopupMenu() -> Hmenu;
        fn AppendMenuW(
            h_menu: Hmenu,
            u_flags: u32,
            u_id_new_item: usize,
            lp_new_item: *const u16,
        ) -> i32;
        fn TrackPopupMenuEx(
            h_menu: Hmenu,
            u_flags: u32,
            x: i32,
            y: i32,
            hwnd: Hwnd,
            lptpm: *const c_void,
        ) -> i32;
        fn DestroyMenu(h_menu: Hmenu) -> i32;
        fn GetCursorPos(lp_point: *mut Point) -> i32;
        fn SetForegroundWindow(h_wnd: Hwnd) -> i32;
        fn ShowWindow(h_wnd: Hwnd, n_cmd_show: i32) -> i32;
        fn IsIconic(h_wnd: Hwnd) -> i32;
        fn IsWindow(h_wnd: Hwnd) -> i32;
        fn IsWindowVisible(h_wnd: Hwnd) -> i32;
        fn EnumThreadWindows(
            dw_thread_id: u32,
            lpfn: extern "system" fn(Hwnd, isize) -> i32,
            lparam: isize,
        ) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(dw_message: u32, lp_data: *const NotifyIconDataW) -> i32;
    }

    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSRegisterSessionNotification(hwnd: Hwnd, dw_flags: u32) -> i32;
        fn WTSUnRegisterSessionNotification(hwnd: Hwnd) -> i32;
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
            PostMessageW(hwnd as Hwnd, WM_TRAY_BALLOON, 0, 0);
        }
    }

    struct TrayWindowState {
        tx: Sender<TrayCommand>,
        hicon: Hicon,
        taskbar_created_msg: u32,
        tray_hwnd: Arc<Mutex<TrayWindowSlot>>,
        pending_balloon: Arc<Mutex<VecDeque<Notice>>>,
        pending_tooltip: Arc<Mutex<Option<String>>>,
        lock_enabled: Arc<AtomicBool>,
        tooltip: String,
        /// WinRT 系统通知（toast）管理器；创建失败时为 `None`，全部走气泡。
        toast: Option<crate::sysnotify::ToastManager>,
    }

    unsafe fn add_tray_icon(hwnd: Hwnd, hicon: Hicon, tooltip: &str) {
        let mut nid = NotifyIconDataW::zeroed(hwnd);
        nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.u_callback_message = WM_TRAYICON;
        nid.h_icon = hicon;
        write_wide_truncated(&mut nid.sz_tip, tooltip);
        Shell_NotifyIconW(NIM_ADD, &nid);
    }

    unsafe fn delete_tray_icon(hwnd: Hwnd) {
        let nid = NotifyIconDataW::zeroed(hwnd);
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }

    unsafe fn update_tooltip(hwnd: Hwnd, tip: &str) {
        let mut nid = NotifyIconDataW::zeroed(hwnd);
        nid.u_flags = NIF_TIP;
        write_wide_truncated(&mut nid.sz_tip, tip);
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }

    unsafe fn show_balloon(hwnd: Hwnd, title: &str, body: &str, silent: bool) {
        let mut nid = NotifyIconDataW::zeroed(hwnd);
        nid.u_flags = NIF_INFO;
        nid.dw_info_flags = if silent {
            NIIF_INFO | NIIF_NOSOUND
        } else {
            NIIF_INFO
        };
        write_wide_truncated(&mut nid.sz_info_title, title);
        write_wide_truncated(&mut nid.sz_info, body);
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }

    unsafe fn show_context_menu(hwnd: Hwnd, state: &Rc<RefCell<TrayWindowState>>) {
        // 先读取所需状态并释放 RefCell 借用，再进入可能重入 WndProc 的 TrackPopupMenuEx。
        let (lock_enabled, tx) = {
            let s = state.borrow();
            (s.lock_enabled.load(Ordering::Acquire), s.tx.clone())
        };

        let hmenu = CreatePopupMenu();
        if hmenu.is_null() {
            return;
        }
        let open_label = to_wide_null("打开 KiteMail");
        let compose_label = to_wide_null("写新邮件");
        let sync_label = to_wide_null("同步所有账号");
        let lock_label = to_wide_null("立即锁定");
        let quit_label = to_wide_null("退出 KiteMail");

        AppendMenuW(hmenu, MF_STRING, MENU_OPEN as usize, open_label.as_ptr());
        AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_COMPOSE as usize,
            compose_label.as_ptr(),
        );
        AppendMenuW(hmenu, MF_STRING, MENU_SYNC as usize, sync_label.as_ptr());
        if lock_enabled {
            AppendMenuW(hmenu, MF_STRING, MENU_LOCK as usize, lock_label.as_ptr());
        }
        AppendMenuW(hmenu, MF_SEPARATOR, 0, core::ptr::null());
        AppendMenuW(hmenu, MF_STRING, MENU_QUIT as usize, quit_label.as_ptr());

        let mut pt = Point { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            hmenu,
            TPM_RIGHTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            hwnd,
            core::ptr::null(),
        ) as u32;
        DestroyMenu(hmenu);
        // Win32 托盘弹出菜单规范要求在 TrackPopupMenuEx 后投递 WM_NULL，确保下次点击外部时菜单正常消失。
        PostMessageW(hwnd, WM_NULL, 0, 0);

        match cmd {
            MENU_OPEN => {
                let _ = tx.send(TrayCommand::ShowWindow);
            }
            MENU_COMPOSE => {
                let _ = tx.send(TrayCommand::NewCompose);
            }
            MENU_SYNC => {
                let _ = tx.send(TrayCommand::SyncAll);
            }
            MENU_LOCK => {
                let _ = tx.send(TrayCommand::LockNow);
            }
            MENU_QUIT => {
                let _ = tx.send(TrayCommand::Quit);
            }
            _ => {}
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: Hwnd,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        if msg == WM_CLOSE {
            DestroyWindow(hwnd);
            return 0;
        }
        if msg == WM_DESTROY {
            WTSUnRegisterSessionNotification(hwnd);
            let raw = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *const RefCell<TrayWindowState>;
            if !raw.is_null() {
                let state = Rc::from_raw(raw);
                delete_tray_icon(hwnd);
                if let Ok(mut guard) = state.try_borrow_mut() {
                    if let Ok(mut slot) = guard.tray_hwnd.lock() {
                        if slot.hwnd == Some(hwnd as isize) {
                            slot.hwnd = None;
                        }
                    }
                    if !guard.hicon.is_null() {
                        DestroyIcon(guard.hicon);
                        guard.hicon = core::ptr::null_mut();
                    }
                };
            }
            PostQuitMessage(0);
            return 0;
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
                return 0;
            }
            match msg {
                WM_TRAYICON => {
                    let event = (lparam as u32) & 0xFFFF;
                    match event {
                        WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_BALLOONUSERCLICK => {
                            let tx = state.borrow().tx.clone();
                            let _ = tx.send(TrayCommand::ShowWindow);
                        }
                        WM_RBUTTONUP | WM_CONTEXTMENU => {
                            show_context_menu(hwnd, &state);
                        }
                        _ => {}
                    }
                    return 0;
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
                        // 单封邮件 + 偏好动作按钮时优先走系统 toast（可点击动作，
                        // 激活事件经 TrayCommand::NotificationAction 回主循环）；
                        // toast 不可用或失败则回退现有气泡。
                        let via_toast = match (&toast, notice.reference.as_ref()) {
                            (Some(toast), Some(reference)) if !notice.actions.is_empty() => toast
                                .show(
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
                    return 0;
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
                    return 0;
                }
                WM_WTSSESSION_CHANGE => {
                    if matches!(
                        wparam,
                        WTS_SESSION_LOCK | WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT
                    ) {
                        let tx = state.borrow().tx.clone();
                        let _ = tx.send(TrayCommand::SystemLockOrSuspend);
                    }
                    return 0;
                }
                WM_POWERBROADCAST => {
                    if wparam == PBT_APMSUSPEND {
                        let tx = state.borrow().tx.clone();
                        let _ = tx.send(TrayCommand::SystemLockOrSuspend);
                    }
                }
                WM_COMMAND => {
                    return 0;
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    /// 捕获当前 UI 线程的顶层主窗口 HWND。
    pub(crate) fn find_current_thread_main_hwnd() -> usize {
        extern "system" fn enum_proc(hwnd: Hwnd, lparam: isize) -> i32 {
            unsafe {
                let slot = &mut *(lparam as *mut usize);
                if *slot == 0 && !hwnd.is_null() && IsWindowVisible(hwnd) != 0 {
                    *slot = hwnd as usize;
                    return 0;
                }
            }
            1
        }
        extern "system" fn enum_any_proc(hwnd: Hwnd, lparam: isize) -> i32 {
            unsafe {
                let slot = &mut *(lparam as *mut usize);
                if *slot == 0 && !hwnd.is_null() {
                    *slot = hwnd as usize;
                    return 0;
                }
            }
            1
        }
        let mut found: usize = 0;
        unsafe {
            let tid = GetCurrentThreadId();
            EnumThreadWindows(tid, enum_proc, (&mut found as *mut usize) as isize);
            if found == 0 {
                EnumThreadWindows(tid, enum_any_proc, (&mut found as *mut usize) as isize);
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
        main_hwnd: AtomicUsize,
        pending_balloon: Arc<Mutex<VecDeque<Notice>>>,
        pending_tooltip: Arc<Mutex<Option<String>>>,
        lock_enabled: Arc<AtomicBool>,
        thread: Mutex<Option<JoinHandle<()>>>,
    }

    impl TrayHandle {
        pub(crate) fn start(icon_png: &'static [u8]) -> Option<Self> {
            let (tx, rx) = mpsc::channel();
            let tray_hwnd = Arc::new(Mutex::new(TrayWindowSlot::default()));
            let tray_hwnd_bg = Arc::clone(&tray_hwnd);
            let pending_balloon = Arc::new(Mutex::new(VecDeque::new()));
            let pending_balloon_bg = Arc::clone(&pending_balloon);
            let pending_tooltip = Arc::new(Mutex::new(None));
            let pending_tooltip_bg = Arc::clone(&pending_tooltip);
            let lock_enabled = Arc::new(AtomicBool::new(false));
            let lock_enabled_bg = Arc::clone(&lock_enabled);
            let thread = std::thread::Builder::new()
                .name("kitemail-win-tray".to_string())
                .spawn(move || unsafe {
                    let hinstance = GetModuleHandleW(core::ptr::null());
                    let class_name = to_wide_null("KiteMailTrayWindowClass");
                    let wc = WndClassExW {
                        cb_size: core::mem::size_of::<WndClassExW>() as u32,
                        style: 0,
                        lpfn_wnd_proc: Some(tray_wnd_proc),
                        cb_cls_extra: 0,
                        cb_wnd_extra: 0,
                        h_instance: hinstance,
                        h_icon: core::ptr::null_mut(),
                        h_cursor: core::ptr::null_mut(),
                        hbr_background: core::ptr::null_mut(),
                        lpsz_menu_name: core::ptr::null(),
                        lpsz_class_name: class_name.as_ptr(),
                        h_icon_sm: core::ptr::null_mut(),
                    };
                    let class_registered = RegisterClassExW(&wc) != 0;

                    let window_title = to_wide_null("KiteMail Tray");
                    let hwnd = CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        window_title.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        hinstance,
                        core::ptr::null_mut(),
                    );
                    if hwnd.is_null() {
                        if class_registered {
                            UnregisterClassW(class_name.as_ptr(), hinstance);
                        }
                        return;
                    }

                    let hicon = CreateIconFromResourceEx(
                        icon_png.as_ptr(),
                        icon_png.len() as u32,
                        1,
                        0x0003_0000,
                        32,
                        32,
                        LR_DEFAULTCOLOR,
                    );
                    let taskbar_msg_name = to_wide_null("TaskbarCreated");
                    let taskbar_created_msg = RegisterWindowMessageW(taskbar_msg_name.as_ptr());

                    // WinRT 系统通知管理器在托盘线程创建（windows-core 会自动
                    // 完成 MTA 初始化）；失败时为 None，通知全部走气泡回退。
                    let fallback = BalloonFallback {
                        tray_hwnd: Arc::clone(&tray_hwnd_bg),
                        pending_balloon: Arc::clone(&pending_balloon_bg),
                    };
                    let toast = crate::sysnotify::ToastManager::new(tx.clone(), fallback);

                    let state = Rc::new(RefCell::new(TrayWindowState {
                        tx,
                        hicon,
                        taskbar_created_msg,
                        tray_hwnd: Arc::clone(&tray_hwnd_bg),
                        pending_balloon: pending_balloon_bg,
                        pending_tooltip: pending_tooltip_bg,
                        lock_enabled: lock_enabled_bg,
                        tooltip: "KiteMail".to_string(),
                        toast,
                    }));
                    let state_ptr = Rc::into_raw(state);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                    WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
                    add_tray_icon(hwnd, hicon, "KiteMail");
                    if publish_tray_window(&tray_hwnd_bg, hwnd as isize) {
                        let mut msg = core::mem::zeroed::<Msg>();
                        loop {
                            let ret = GetMessageW(&mut msg, core::ptr::null_mut(), 0, 0);
                            if ret <= 0 {
                                break;
                            }
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        {
                            let mut slot = tray_hwnd_bg.lock().unwrap_or_else(|p| p.into_inner());
                            if slot.hwnd == Some(hwnd as isize) {
                                slot.hwnd = None;
                            }
                        }
                        if IsWindow(hwnd) != 0 {
                            DestroyWindow(hwnd);
                        }
                    } else {
                        // Shutdown raced with initialization: destroy on the owning thread.
                        DestroyWindow(hwnd);
                    }
                    if class_registered {
                        UnregisterClassW(class_name.as_ptr(), hinstance);
                    }
                })
                .ok()?;

            Some(Self {
                rx: Mutex::new(rx),
                tray_hwnd,
                main_hwnd: AtomicUsize::new(0),
                pending_balloon,
                pending_tooltip,
                lock_enabled,
                thread: Mutex::new(Some(thread)),
            })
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

        fn ensure_main_hwnd(&self) -> Hwnd {
            let mut raw = self.main_hwnd.load(Ordering::Acquire);
            if raw == 0 {
                raw = find_current_thread_main_hwnd();
                if raw != 0 {
                    self.main_hwnd.store(raw, Ordering::Release);
                }
            }
            raw as Hwnd
        }

        /// 将主窗口隐藏到托盘（不在任务栏显示）。
        pub(crate) fn hide_main_window(&self) -> bool {
            let hwnd = self.ensure_main_hwnd();
            if hwnd.is_null() {
                return false;
            }
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
            true
        }

        /// 恢复显示主窗口并前置聚焦。
        pub(crate) fn show_main_window(&self) -> bool {
            let hwnd = self.ensure_main_hwnd();
            if hwnd.is_null() {
                return false;
            }
            unsafe {
                ShowWindow(hwnd, SW_SHOW);
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                SetForegroundWindow(hwnd);
            }
            true
        }

        /// 主窗口当前是否处于可见但最小化状态（供 minimize_to_tray 自动隐藏到托盘）。
        pub(crate) fn is_main_window_minimized(&self) -> bool {
            let hwnd = self.main_hwnd.load(Ordering::Acquire) as Hwnd;
            if hwnd.is_null() {
                return false;
            }
            unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) != 0 }
        }

        /// 弹出 Windows 托盘气球通知（`NIF_INFO`）。
        ///
        /// `silent` 为真时附带 `NIIF_NOSOUND`：系统不为气泡发声，提示音只由
        /// 应用按「新邮件提示音」开关播放，避免系统默认音绕过开关。
        pub(crate) fn show_notification(&self, title: &str, body: &str, silent: bool) {
            self.post_notice(Notice::plain(title, body, silent));
        }

        /// 弹出单封新邮件的系统通知（优先 WinRT toast，带动作按钮；失败回退
        /// `Shell_NotifyIconW` 气泡，气泡只展示标题正文）。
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
                PostMessageW(hwnd as Hwnd, WM_TRAY_TOOLTIP, 0, 0);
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
                        PostMessageW(hwnd as Hwnd, WM_CLOSE, 0, 0);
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
    }

    #[cfg(test)]
    pub(crate) fn notify_icon_data_size() -> usize {
        core::mem::size_of::<NotifyIconDataW>()
    }
}

#[cfg(not(target_os = "windows"))]
mod stub {
    use super::*;

    pub(crate) fn find_current_thread_main_hwnd() -> usize {
        0
    }

    pub(crate) struct TrayHandle;

    impl TrayHandle {
        pub(crate) fn start(_icon_png: &'static [u8]) -> Option<Self> {
            None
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
