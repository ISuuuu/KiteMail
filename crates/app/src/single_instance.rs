//! 单实例保护与 `mailto:` 协议拉起：同一登录会话里只允许运行一个 KiteMail 进程。
//!
//! 启动时先抢占一个按数据目录隔离的命名互斥量；若已有实例在运行，
//! 次实例会把合法的 `mailto:` URI 通过 `WM_COPYDATA`（校验魔数、进程可执行文件名与同用户 SID）
//! 安全转发给主实例隐藏消息窗口，并唤醒主窗口到前台后退出。

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

/// 命名互斥量名。`Local\` 前缀表示按登录会话隔离：同一台机器上不同用户可以各自运行一份。
const MUTEX_NAME: &str = "Local\\KiteMail_SingleInstance_Mutex";

/// 主窗口标题（`main.rs` 建窗与 `HylkiApp::new` 都以该标题命名主窗口，其它窗口用主题 / 固定文案）。
const MAIN_WINDOW_TITLE: &str = "KiteMail";

/// 主实例隐藏激活消息窗口类名前缀（按 `KITEMAIL_DATA_DIR` 隔离）。
#[cfg(target_os = "windows")]
const ACTIVATION_WINDOW_CLASS: &str = "KiteMail_Activation";

/// `mailto:` URI 最大字节数上限（16 KiB）。
pub(crate) const MAX_MAILTO_URI_BYTES: usize = 16 * 1024;

/// `mailto:` 解析后的 `subject` 最大字符数上限。
const MAX_MAILTO_SUBJECT_CHARS: usize = 512;

/// 待处理 `mailto:` 队列容量上限，防止极端情况下无界增长。
const MAX_PENDING_MAILTO: usize = 8;

/// `WM_COPYDATA` 载荷魔数（ASCII `"KMAI"`）。
#[cfg(target_os = "windows")]
const ACTIVATION_COPYDATA_MAGIC: usize = 0x4B4D_4149;

/// 解析自 RFC 6068 `mailto:` URI 的待填充写信草稿。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MailtoDraft {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
}

/// 从命令行参数列表（通常跳过 argv[0]）中提取首个 `mailto:` 参数（大小写不敏感）。
pub(crate) fn extract_mailto_arg<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter().find_map(|arg| {
        let trimmed = arg.as_ref().trim();
        strip_mailto_prefix(trimmed).map(|_| trimmed.to_string())
    })
}

/// 解析并净化 RFC 6068 `mailto:` URI。
///
/// 安全约束：
/// - 仅接受大小写不敏感的 `mailto:` scheme，且总长度不超过 16 KiB；
/// - 严格 UTF-8 `%XX` 解码（保留 `+` 原样，支持 `user+tag@example.com`）；
/// - 收件人列表仅保留无控制字符/空白/尖括号且符合基本 `local@domain` 格式的地址并大小写不敏感去重；
/// - `subject` 剥离/替换 CR/LF 与控制字符并限制长度；`body` 规范化 `\r\n` 为 `\n` 并剔除 `\0` 与控制字符；
/// - 忽略 `to`/`cc`/`bcc`/`subject`/`body` 之外的未知或危险参数（如 `attach`、`attachment`、`from`）。
pub(crate) fn parse_mailto_uri(raw: &str) -> Option<MailtoDraft> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_MAILTO_URI_BYTES {
        return None;
    }
    let after_scheme = strip_mailto_prefix(trimmed)?;
    if after_scheme.starts_with("//") {
        return None;
    }
    let without_fragment = after_scheme.split('#').next().unwrap_or("");
    let (raw_path, raw_query) = match without_fragment.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (without_fragment, None),
    };

    let mut draft = MailtoDraft::default();
    if !raw_path.is_empty() {
        let decoded_path = percent_decode_strict(raw_path)?;
        append_valid_recipients(&decoded_path, &mut draft.to);
    }

    if let Some(query) = raw_query {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (raw_key, raw_val) = pair.split_once('=').unwrap_or((pair, ""));
            let key = percent_decode_strict(raw_key)?;
            let val = percent_decode_strict(raw_val)?;
            match key.to_ascii_lowercase().as_str() {
                "to" => append_valid_recipients(&val, &mut draft.to),
                "cc" => append_valid_recipients(&val, &mut draft.cc),
                "bcc" => append_valid_recipients(&val, &mut draft.bcc),
                "subject" => draft.subject = sanitize_subject(&val),
                "body" => draft.body = sanitize_body(&val),
                _ => {}
            }
        }
    }

    Some(draft)
}

fn strip_mailto_prefix(input: &str) -> Option<&str> {
    if input.len() >= 7 && input.is_char_boundary(7) && input[..7].eq_ignore_ascii_case("mailto:") {
        Some(&input[7..])
    } else {
        None
    }
}

fn percent_decode_strict(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn append_valid_recipients(raw_list: &str, dest: &mut Vec<String>) {
    for part in raw_list.split(',') {
        let candidate = part.trim();
        if !is_valid_mailto_address(candidate) {
            continue;
        }
        if !dest
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(candidate))
        {
            dest.push(candidate.to_string());
        }
    }
}

fn is_valid_mailto_address(addr: &str) -> bool {
    if addr.is_empty() || addr.len() > 320 {
        return false;
    }
    if addr
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>'))
    {
        return false;
    }
    let Some((local, domain)) = addr.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && !domain.contains('@')
}

fn sanitize_subject(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim().chars().take(MAX_MAILTO_SUBJECT_CHARS).collect()
}

fn sanitize_body(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    normalized
        .chars()
        .filter(|&ch| ch == '\n' || ch == '\t' || !ch.is_control())
        .collect()
}

#[derive(Default)]
struct ActivationState {
    pending: VecDeque<MailtoDraft>,
    subscribers: Vec<futures::channel::mpsc::Sender<()>>,
}

static ACTIVATION_STATE: OnceLock<Mutex<ActivationState>> = OnceLock::new();

fn activation_state() -> &'static Mutex<ActivationState> {
    ACTIVATION_STATE.get_or_init(|| Mutex::new(ActivationState::default()))
}

fn notify_subscribers_locked(subscribers: &mut Vec<futures::channel::mpsc::Sender<()>>) {
    subscribers.retain_mut(|tx| match tx.try_send(()) {
        Ok(()) => true,
        Err(err) => !err.is_disconnected(),
    });
}

/// 将待处理的 `mailto:` 草稿入队并唤醒所有激活订阅者。
pub(crate) fn enqueue_pending_mailto(draft: MailtoDraft) {
    let mut guard = activation_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while guard.pending.len() >= MAX_PENDING_MAILTO {
        guard.pending.pop_front();
    }
    guard.pending.push_back(draft);
    notify_subscribers_locked(&mut guard.subscribers);
}

/// 队列中是否仍有待消费的 `mailto:` 请求。
pub(crate) fn has_pending_mailto() -> bool {
    let guard = activation_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    !guard.pending.is_empty()
}

/// 仅在未锁屏时取出队首 `mailto:` 请求；锁屏态严格返回 `None` 并保留队列内容。
pub(crate) fn take_pending_mailto_if_unlocked(app_locked: bool) -> Option<MailtoDraft> {
    if app_locked {
        return None;
    }
    let mut guard = activation_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.pending.pop_front()
}

/// 订阅 `mailto:` 激活唤醒通道（配合 GPUI 异步任务事件驱动消费）。
pub(crate) fn subscribe_activation_wakeup() -> futures::channel::mpsc::Receiver<()> {
    let (tx, rx) = futures::channel::mpsc::channel(4);
    let mut guard = activation_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.subscribers.push(tx);
    rx
}

/// 唤醒所有待处理 `mailto:` 激活订阅者（如应用解锁后触发延迟消费）。
pub(crate) fn notify_activation_wakeup() {
    let mut guard = activation_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    notify_subscribers_locked(&mut guard.subscribers);
}

#[cfg(target_os = "windows")]
mod win {
    use core::ffi::c_void;
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    use windows::core::{BOOL, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, FALSE, HANDLE, HINSTANCE, HWND, LPARAM,
        LRESULT, TRUE, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::HBRUSH;
    use windows::Win32::Security::{
        EqualSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
    use windows::Win32::System::Threading::{
        CreateMutexW, GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, FindWindowW,
        GetMessageW, GetWindowLongPtrW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, PostMessageW, PostQuitMessage, RegisterClassExW, SendMessageTimeoutW,
        SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, UnregisterClassW,
        GWLP_USERDATA, HCURSOR, HICON, MSG, SMTO_ABORTIFHUNG, SW_RESTORE, SW_SHOW, WINDOW_EX_STYLE,
        WM_CLOSE, WM_COPYDATA, WM_DESTROY, WNDCLASSEXW, WNDCLASS_STYLES, WS_OVERLAPPED,
    };

    use super::{
        enqueue_pending_mailto, parse_mailto_uri, ACTIVATION_COPYDATA_MAGIC,
        ACTIVATION_WINDOW_CLASS, MAIN_WINDOW_TITLE, MAX_MAILTO_URI_BYTES, MUTEX_NAME,
    };

    #[repr(C)]
    struct CopyDataStruct {
        dw_data: usize,
        cb_data: u32,
        lp_data: *const c_void,
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// 命名互斥量守卫；进程退出（或守卫被丢弃）时清理激活窗口并释放句柄。
    pub(crate) struct SingleInstanceGuard {
        handle: HANDLE,
        activation_hwnd: Option<isize>,
        activation_thread: Option<JoinHandle<()>>,
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            if let Some(raw_hwnd) = self.activation_hwnd.take() {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw_hwnd as *mut c_void)),
                        WM_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            if let Some(thread) = self.activation_thread.take() {
                let _ = thread.join();
            }
            if !self.handle.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }

    fn hash_data_dir(dir: &std::ffi::OsStr) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in dir.to_string_lossy().as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash
    }

    fn mutex_name_for_data_dir(data_dir: Option<&std::ffi::OsStr>) -> String {
        match data_dir {
            Some(dir) if !dir.is_empty() => {
                format!("{MUTEX_NAME}_{:016x}", hash_data_dir(dir))
            }
            _ => MUTEX_NAME.to_string(),
        }
    }

    fn activation_class_name_for_data_dir(data_dir: Option<&std::ffi::OsStr>) -> String {
        match data_dir {
            Some(dir) if !dir.is_empty() => {
                format!("{ACTIVATION_WINDOW_CLASS}_{:016x}", hash_data_dir(dir))
            }
            _ => ACTIVATION_WINDOW_CLASS.to_string(),
        }
    }

    /// 抢占单实例互斥量；若已有实例在运行，转发可选的 `mailto:` 参数并唤醒主窗口后返回 `None`。
    pub(crate) fn acquire_or_activate(initial_mailto: Option<&str>) -> Option<SingleInstanceGuard> {
        let data_dir = std::env::var_os("KITEMAIL_DATA_DIR");
        let mutex_name = mutex_name_for_data_dir(data_dir.as_deref());
        let class_name = activation_class_name_for_data_dir(data_dir.as_deref());
        let parsed_initial = initial_mailto.and_then(parse_mailto_uri);
        match acquire_named(&mutex_name) {
            Some(mut guard) => {
                if let Some(draft) = parsed_initial {
                    enqueue_pending_mailto(draft);
                }
                if !guard.handle.is_invalid() {
                    let (hwnd, thread) = start_activation_window(&class_name);
                    guard.activation_hwnd = hwnd;
                    guard.activation_thread = thread;
                }
                Some(guard)
            }
            None => {
                if parsed_initial.is_some() {
                    if let Some(raw_uri) = initial_mailto.map(str::trim).filter(|s| !s.is_empty()) {
                        unsafe {
                            send_mailto_to_existing_instance(&class_name, raw_uri);
                        }
                    }
                }
                unsafe {
                    activate_existing_window();
                }
                None
            }
        }
    }

    /// 创建（或打开）命名互斥量；已存在时关闭多余句柄并返回 `None`。
    ///
    /// 互斥量创建本身失败（极少见，如权限不足）时按放行处理：宁可多开一个
    /// 进程，也不要让应用启动不了。
    fn acquire_named(name: &str) -> Option<SingleInstanceGuard> {
        let wide = to_wide_null(name);
        unsafe {
            let Ok(handle) = CreateMutexW(None, true, PCWSTR(wide.as_ptr())) else {
                return Some(SingleInstanceGuard {
                    handle: HANDLE::default(),
                    activation_hwnd: None,
                    activation_thread: None,
                });
            };
            // 必须紧接 CreateMutexW 读取：GetLastError 是每线程的状态。
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(SingleInstanceGuard {
                handle,
                activation_hwnd: None,
                activation_thread: None,
            })
        }
    }

    fn start_activation_window(class_name: &str) -> (Option<isize>, Option<JoinHandle<()>>) {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<isize>>(1);
        let class_name = class_name.to_string();
        let Ok(thread) = std::thread::Builder::new()
            .name("kitemail-activation".to_string())
            .spawn(move || unsafe {
                let hinstance = GetModuleHandleW(PCWSTR::null())
                    .map(|m| HINSTANCE(m.0))
                    .unwrap_or_default();
                let class_wide = to_wide_null(&class_name);
                let wc = WNDCLASSEXW {
                    cbSize: core::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: WNDCLASS_STYLES(0),
                    lpfnWndProc: Some(activation_wnd_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: hinstance,
                    hIcon: HICON::default(),
                    hCursor: HCURSOR::default(),
                    hbrBackground: HBRUSH::default(),
                    lpszMenuName: PCWSTR::null(),
                    lpszClassName: PCWSTR(class_wide.as_ptr()),
                    hIconSm: HICON::default(),
                };
                if RegisterClassExW(&wc) == 0 {
                    let _ = ready_tx.send(None);
                    return;
                }

                let title_wide = to_wide_null("KiteMail Activation");
                let Ok(hwnd) = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(class_wide.as_ptr()),
                    PCWSTR(title_wide.as_ptr()),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinstance),
                    None,
                ) else {
                    let _ = UnregisterClassW(PCWSTR(class_wide.as_ptr()), Some(hinstance));
                    let _ = ready_tx.send(None);
                    return;
                };

                let self_name = Box::new(current_image_file_name());
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(self_name) as isize);
                let _ = ready_tx.send(Some(hwnd.0 as isize));

                let mut msg = MSG::default();
                loop {
                    let ret = GetMessageW(&mut msg, None, 0, 0);
                    if ret.0 <= 0 {
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                let _ = UnregisterClassW(PCWSTR(class_wide.as_ptr()), Some(hinstance));
            })
        else {
            return (None, None);
        };

        let hwnd = ready_rx.recv().ok().flatten();
        if hwnd.is_none() {
            let _ = thread.join();
            return (None, None);
        }
        (hwnd, Some(thread))
    }

    unsafe extern "system" fn activation_wnd_proc(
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
            let raw = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut String;
            if !raw.is_null() {
                drop(Box::from_raw(raw));
            }
            PostQuitMessage(0);
            return LRESULT(0);
        }
        if msg == WM_COPYDATA {
            let accepted = handle_copydata(hwnd, wparam, lparam);
            return LRESULT(if accepted { 1 } else { 0 });
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe fn handle_copydata(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> bool {
        if lparam.0 == 0 {
            return false;
        }
        let cds = &*(lparam.0 as *const CopyDataStruct);
        if cds.dw_data != ACTIVATION_COPYDATA_MAGIC {
            return false;
        }
        if cds.cb_data == 0
            || (cds.cb_data as usize) > MAX_MAILTO_URI_BYTES
            || cds.lp_data.is_null()
        {
            return false;
        }
        let sender_hwnd = HWND(wparam.0 as *mut c_void);
        if sender_hwnd.is_invalid() {
            return false;
        }
        let mut sender_pid = 0u32;
        GetWindowThreadProcessId(sender_hwnd, Some(&mut sender_pid));
        if sender_pid == 0 {
            return false;
        }
        let raw_name = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const String;
        if raw_name.is_null() {
            return false;
        }
        let self_name = &*raw_name;
        if !process_matches(sender_pid, self_name) || !same_user_sid(sender_pid) {
            return false;
        }
        let bytes = std::slice::from_raw_parts(cds.lp_data.cast::<u8>(), cds.cb_data as usize);
        let Ok(uri) = std::str::from_utf8(bytes) else {
            return false;
        };
        let Some(draft) = parse_mailto_uri(uri) else {
            return false;
        };
        enqueue_pending_mailto(draft);
        true
    }

    unsafe fn send_mailto_to_existing_instance(class_name: &str, raw_uri: &str) {
        let class_wide = to_wide_null(class_name);
        let Ok(target_hwnd) = FindWindowW(PCWSTR(class_wide.as_ptr()), PCWSTR::null()) else {
            return;
        };
        if target_hwnd.is_invalid() {
            return;
        }
        let hinstance = GetModuleHandleW(PCWSTR::null())
            .map(|m| HINSTANCE(m.0))
            .unwrap_or_default();
        let sender_class = to_wide_null("STATIC");
        let sender_title = to_wide_null("KiteMail Activation Sender");
        let Ok(sender_hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(sender_class.as_ptr()),
            PCWSTR(sender_title.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        ) else {
            return;
        };
        if !sender_hwnd.is_invalid() {
            let bytes = raw_uri.as_bytes();
            if !bytes.is_empty() && bytes.len() <= MAX_MAILTO_URI_BYTES {
                let cds = CopyDataStruct {
                    dw_data: ACTIVATION_COPYDATA_MAGIC,
                    cb_data: bytes.len() as u32,
                    lp_data: bytes.as_ptr().cast(),
                };
                let _ = SendMessageTimeoutW(
                    target_hwnd,
                    WM_COPYDATA,
                    WPARAM(sender_hwnd.0 as usize),
                    LPARAM((&cds as *const CopyDataStruct) as isize),
                    SMTO_ABORTIFHUNG,
                    3000,
                    None,
                );
            }
            let _ = DestroyWindow(sender_hwnd);
        }
    }

    unsafe fn query_token_user(token: HANDLE) -> Option<Vec<usize>> {
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed < core::mem::size_of::<TOKEN_USER>() as u32 {
            return None;
        }
        let words = (needed as usize).div_ceil(core::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        let mut ret_len = 0u32;
        if GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut ret_len,
        )
        .is_err()
        {
            return None;
        }
        Some(buf)
    }

    /// 校验目标进程是否与当前进程同用户 SID。
    unsafe fn same_user_sid(pid: u32) -> bool {
        let mut self_token_raw = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut self_token_raw).is_err() {
            return false;
        }
        let self_token = OwnedHandle(self_token_raw);

        let Ok(target_proc_raw) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let target_proc = OwnedHandle(target_proc_raw);

        let mut target_token_raw = HANDLE::default();
        if OpenProcessToken(target_proc.0, TOKEN_QUERY, &mut target_token_raw).is_err() {
            return false;
        }
        let target_token = OwnedHandle(target_token_raw);

        let Some(self_buf) = query_token_user(self_token.0) else {
            return false;
        };
        let Some(target_buf) = query_token_user(target_token.0) else {
            return false;
        };

        let self_user = &*(self_buf.as_ptr().cast::<TOKEN_USER>());
        let target_user = &*(target_buf.as_ptr().cast::<TOKEN_USER>());
        EqualSid(self_user.User.Sid, target_user.User.Sid).is_ok()
    }

    /// 找到已有实例的主窗口并还原、置前；隐藏到托盘时同样有效。
    unsafe fn activate_existing_window() {
        let self_name = current_image_file_name();
        let mut found = FoundWindows {
            self_name: &self_name,
            main: HWND::default(),
            fallback: HWND::default(),
        };
        let _ = EnumWindows(
            Some(enum_window),
            LPARAM((&mut found as *mut FoundWindows) as isize),
        );
        let hwnd = if !found.main.is_invalid() {
            found.main
        } else {
            found.fallback
        };
        if hwnd.is_invalid() {
            return;
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }

    /// `EnumWindows` 回调里累积的查找结果。
    struct FoundWindows<'a> {
        self_name: &'a str,
        /// 标题正好是 `KiteMail` 的主窗口。
        main: HWND,
        /// 兜底：已有实例的任意可见窗口。
        fallback: HWND,
    }

    unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let found = &mut *(lparam.0 as *mut FoundWindows);
        if hwnd.is_invalid() {
            return TRUE;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        // 只认别的进程：本进程此时还没有任何窗口。
        if pid == 0 || pid == std::process::id() {
            return TRUE;
        }
        // 同名可执行文件才算已有实例，避免误命中其它程序的同名窗口。
        if !process_matches(pid, found.self_name) {
            return TRUE;
        }
        if found.main.is_invalid() && window_title(hwnd) == MAIN_WINDOW_TITLE {
            found.main = hwnd;
            return FALSE;
        }
        if found.fallback.is_invalid() && IsWindowVisible(hwnd).as_bool() {
            found.fallback = hwnd;
        }
        TRUE
    }

    /// 该进程的可执行文件名是否与当前进程一致。
    unsafe fn process_matches(pid: u32, self_name: &str) -> bool {
        if self_name.is_empty() {
            return false;
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let res = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        if res.is_err() || len == 0 {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        file_name(&path).eq_ignore_ascii_case(self_name)
    }

    /// 当前进程可执行文件的文件名（不含目录）。
    unsafe fn current_image_file_name() -> String {
        let mut buf = [0u16; 1024];
        let len = GetModuleFileNameW(None, &mut buf);
        if len == 0 {
            return String::new();
        }
        file_name(&String::from_utf16_lossy(&buf[..len as usize])).to_string()
    }

    fn file_name(path: &str) -> &str {
        path.rsplit(['\\', '/']).next().unwrap_or(path)
    }

    unsafe fn window_title(hwnd: HWND) -> String {
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut buf);
        if len <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }

    fn to_wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(core::iter::once(0)).collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn named_mutex_allows_only_one_owner() {
            // 测试专用名字，避免与真实运行中的 KiteMail 互斥量冲突。
            let name = "Local\\KiteMail_SingleInstance_Mutex_Test";
            let first = acquire_named(name);
            assert!(first.is_some(), "首次创建互斥量应当成功");
            assert!(acquire_named(name).is_none(), "重复获取应判定已有实例");
            drop(first);
            assert!(acquire_named(name).is_some(), "释放守卫后应当能重新获取");
        }

        #[test]
        fn mutex_name_isolates_custom_data_dir() {
            use std::ffi::OsStr;
            assert_eq!(mutex_name_for_data_dir(None), MUTEX_NAME);
            assert_eq!(mutex_name_for_data_dir(Some(OsStr::new(""))), MUTEX_NAME);
            let a = mutex_name_for_data_dir(Some(OsStr::new("C:\\data\\a")));
            let b = mutex_name_for_data_dir(Some(OsStr::new("C:\\data\\b")));
            assert_ne!(a, MUTEX_NAME);
            assert_ne!(a, b);
            assert!(!a.contains('\\') || a.starts_with("Local\\"));

            let class_a = activation_class_name_for_data_dir(Some(OsStr::new("C:\\data\\a")));
            let class_b = activation_class_name_for_data_dir(Some(OsStr::new("C:\\data\\b")));
            assert_eq!(
                activation_class_name_for_data_dir(None),
                ACTIVATION_WINDOW_CLASS
            );
            assert_ne!(class_a, ACTIVATION_WINDOW_CLASS);
            assert_ne!(class_a, class_b);
        }

        #[test]
        fn process_matches_rejects_empty_self_name() {
            unsafe {
                assert!(!process_matches(std::process::id(), ""));
            }
        }

        #[test]
        fn same_user_sid_matches_current_process() {
            unsafe {
                assert!(same_user_sid(std::process::id()));
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) use win::acquire_or_activate;

#[cfg(not(target_os = "windows"))]
pub(crate) struct SingleInstanceGuard;

#[cfg(not(target_os = "windows"))]
pub(crate) fn acquire_or_activate(initial_mailto: Option<&str>) -> Option<SingleInstanceGuard> {
    if let Some(raw) = initial_mailto {
        if let Some(draft) = parse_mailto_uri(raw) {
            enqueue_pending_mailto(draft);
        }
    }
    Some(SingleInstanceGuard)
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_QUEUE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn extract_mailto_arg_picks_first_case_insensitive_mailto() {
        let args = [
            "--demo",
            "  MAILTO:user@example.com?subject=Hi  ",
            "mailto:second@example.com",
        ];
        assert_eq!(
            extract_mailto_arg(args),
            Some("MAILTO:user@example.com?subject=Hi".to_string())
        );
        assert_eq!(extract_mailto_arg(["--demo", "https://example.com"]), None);
        assert_eq!(extract_mailto_arg(Vec::<String>::new()), None);
    }

    #[test]
    fn parse_mailto_supports_multiple_recipients_plus_and_utf8() {
        let uri = "MailTo:Alice@example.com,user+tag@example.com,alice@example.com,bad-addr?cc=bob@example.com%2Ccarol@example.com&bcc=sec@example.com&subject=%E4%B8%AD%E6%96%87%E4%B8%BB%E9%A2%98&body=%E7%AC%AC%E4%B8%80%E8%A1%8C%0D%0A%E7%AC%AC%E4%BA%8C%E8%A1%8C";
        let draft = parse_mailto_uri(uri).expect("valid mailto URI must parse");
        assert_eq!(
            draft.to,
            vec![
                "Alice@example.com".to_string(),
                "user+tag@example.com".to_string()
            ]
        );
        assert_eq!(
            draft.cc,
            vec![
                "bob@example.com".to_string(),
                "carol@example.com".to_string()
            ]
        );
        assert_eq!(draft.bcc, vec!["sec@example.com".to_string()]);
        assert_eq!(draft.subject, "中文主题");
        assert_eq!(draft.body, "第一行\n第二行");
    }

    #[test]
    fn parse_mailto_preserves_plus_in_subject_and_body_and_drops_fragment() {
        let uri = "mailto:a+b@example.com?subject=C%2B%2B+101&body=1+1%3D2#ignored-frag";
        let draft = parse_mailto_uri(uri).expect("valid mailto URI must parse");
        assert_eq!(draft.to, vec!["a+b@example.com".to_string()]);
        assert_eq!(draft.subject, "C+++101");
        assert_eq!(draft.body, "1+1=2");
    }

    #[test]
    fn parse_mailto_blocks_crlf_angle_brackets_and_dangerous_params() {
        let uri = "mailto:evil%3Ca@b.com%3E,good@example.com,bad%0D%0A@x.com?subject=Hello%0D%0ABcc:%20evil@x.com&body=ok%00%07%0Aline2&attach=C:\\Windows\\win.ini&attachment=/etc/passwd&from=spoof@evil.com";
        let draft = parse_mailto_uri(uri).expect("valid mailto with sanitized fields");
        assert_eq!(draft.to, vec!["good@example.com".to_string()]);
        assert_eq!(draft.subject, "Hello Bcc: evil@x.com");
        assert!(!draft.subject.contains('\r') && !draft.subject.contains('\n'));
        assert_eq!(draft.body, "ok\nline2");
        assert!(!draft.body.contains('\0'));
    }

    #[test]
    fn parse_mailto_handles_empty_and_subject_only_and_rejects_invalid_uris() {
        assert_eq!(parse_mailto_uri("mailto:"), Some(MailtoDraft::default()));
        let subj_only = parse_mailto_uri("mailto:?subject=Hi").unwrap();
        assert_eq!(subj_only.subject, "Hi");
        assert!(subj_only.to.is_empty());

        assert_eq!(parse_mailto_uri(""), None);
        assert_eq!(parse_mailto_uri("   "), None);
        assert_eq!(parse_mailto_uri("https://example.com"), None);
        assert_eq!(parse_mailto_uri("mailto://evil.com"), None);
        assert_eq!(parse_mailto_uri("mailto:a@b.com?subject=%FF%FE"), None);
        assert_eq!(parse_mailto_uri("mailto:a@b.com?subject=%2"), None);

        let too_long = format!("mailto:a@b.com?body={}", "x".repeat(MAX_MAILTO_URI_BYTES));
        assert_eq!(parse_mailto_uri(&too_long), None);
    }

    #[test]
    fn parse_mailto_truncates_overlong_subject() {
        let long_subj = "字".repeat(600);
        let uri = format!("mailto:a@b.com?subject={long_subj}");
        let draft = parse_mailto_uri(&uri).unwrap();
        assert_eq!(draft.subject.chars().count(), MAX_MAILTO_SUBJECT_CHARS);
    }

    #[test]
    fn pending_mailto_lock_screen_defers_consumption_until_unlocked() {
        let _guard = TEST_QUEUE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while take_pending_mailto_if_unlocked(false).is_some() {}

        let mut rx = subscribe_activation_wakeup();
        let draft = parse_mailto_uri("mailto:locked@example.com?subject=Wait").unwrap();
        enqueue_pending_mailto(draft.clone());

        assert!(has_pending_mailto());
        assert!(rx.try_recv().is_ok());
        assert_eq!(take_pending_mailto_if_unlocked(true), None);
        assert!(has_pending_mailto(), "锁屏态严禁消费队列");

        assert_eq!(take_pending_mailto_if_unlocked(false), Some(draft));
        assert!(!has_pending_mailto(), "解锁后应取出并清空队列");
    }
}
