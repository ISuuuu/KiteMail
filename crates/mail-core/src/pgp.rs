//! OpenPGP（GnuPG）后端：引擎探测、密钥发现、收件解密/验签与发件加密/签名。
//!
//! 审计第 17 项的最小闭环：
//! - 引擎探测：在 PATH 与常见安装路径下寻找 `gpg.exe`，读取版本与真实密钥环；
//! - 密钥发现：WKD / 公钥服务器查找一律受设置开关控制，开关关闭或查找失败时
//!   不发起任何外部请求（静默）；
//! - 收件链路：在拿到原始 MIME 的抓取路径检测 PGP/MIME（RFC 3156）与内联
//!   PGP（ASCII armor），命中且策略允许时调用 `gpg --decrypt`，结果写入
//!   [`FetchedMessageBody::pgp_status`] 供阅读器展示状态条；
//! - 发件链路：按发件身份 + 全部收件人核对真实密钥，策略要求时生成
//!   PGP/MIME（加密/签名），缺密钥或引擎失败时明确报错、保留可编辑草稿。
//!
//! 口令处理原则：无口令密钥优先支持；带口令的密钥走 `--pinentry-mode loopback`
//! （依赖 gpg-agent 缓存），本模块不保存任何 gpg 口令。

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mail_parser::MimeHeaders;
use serde::{Deserialize, Serialize};

/// 单次 gpg 子进程超时。
const GPG_TIMEOUT: Duration = Duration::from_secs(30);
/// 超过该大小的 OpenPGP 载荷不尝试解密（防止加密附件拖垮正文抓取）。
pub(crate) const MAX_PGP_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
/// `gpg --decrypt` 解压输出字节上限（32 MiB，防 OpenPGP 压缩炸弹 OOM）。
const MAX_PGP_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_PGP_OUTPUT_ARG: &str = "33554432";
const MAX_PGP_STDERR_BYTES: usize = 1024 * 1024;

/// 内存瞬时 OpenPGP 私钥口令：
/// - 禁止序列化（不派生 `Serialize` / `Deserialize`）；
/// - `Debug` 强制脱敏为 `[REDACTED]`；
/// - `Drop` 时原地覆写全零，绝不落盘或写入日志。
#[derive(Clone)]
pub struct TransientPassphrase(String);

impl TransientPassphrase {
    pub fn new(raw: String) -> Self {
        Self(raw)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for TransientPassphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for TransientPassphrase {
    fn drop(&mut self) {
        crate::secrets::zeroize_string(&mut self.0);
    }
}

// ---------------------------------------------------------------------------
// 引擎探测
// ---------------------------------------------------------------------------

/// 检测到的 GnuPG 引擎。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GnupgEngine {
    pub binary: PathBuf,
    /// `gpg --version` 首行中的版本（如 `2.4.5`）。
    pub version: String,
}

impl GnupgEngine {
    /// 设置页状态行用的一句话描述。
    pub fn describe(&self) -> String {
        format!("GnuPG {}（{}）", self.version, self.binary.display())
    }
}

fn push_unique_candidate(candidates: &mut Vec<PathBuf>, path: PathBuf) {
    if !candidates.iter().any(|existing| existing == &path) {
        candidates.push(path);
    }
}

fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn engine_candidate_paths() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(custom) = std::env::var_os("KITEMAIL_GPG_PATH") {
        let p = PathBuf::from(custom);
        if !p.as_os_str().is_empty() && p.is_absolute() {
            push_unique_candidate(&mut candidates, p);
        }
    }

    // 优先使用标准安装位置的绝对路径，再回退遍历 PATH（显式排除 CWD 与相对目录）。
    #[cfg(windows)]
    {
        for env_key in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(env_key) {
                let mut p = PathBuf::from(root);
                p.push("GnuPG");
                p.push("bin");
                p.push("gpg.exe");
                push_unique_candidate(&mut candidates, p);
            }
        }
        for base in [
            r"C:\Program Files\GnuPG\bin\gpg.exe",
            r"C:\Program Files (x86)\GnuPG\bin\gpg.exe",
        ] {
            push_unique_candidate(&mut candidates, PathBuf::from(base));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let mut p = PathBuf::from(local);
            p.push("Programs");
            p.push("GnuPG");
            p.push("bin");
            p.push("gpg.exe");
            push_unique_candidate(&mut candidates, p);
        }
    }

    #[cfg(not(windows))]
    {
        for base in [
            "/usr/bin/gpg",
            "/usr/local/bin/gpg",
            "/opt/homebrew/bin/gpg",
        ] {
            push_unique_candidate(&mut candidates, PathBuf::from(base));
        }
    }

    let cwd = std::env::current_dir().ok();
    let exe_name = if cfg!(windows) { "gpg.exe" } else { "gpg" };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            if cwd.as_deref().is_some_and(|c| same_dir(&dir, c)) {
                continue;
            }
            let bin = dir.join(exe_name);
            if bin.is_file() {
                push_unique_candidate(&mut candidates, bin);
            }
        }
    }

    candidates
}

/// 探测本机 GnuPG 引擎。失败时返回面向用户的中文错误说明。
pub fn detect_engine() -> Result<GnupgEngine, String> {
    for candidate in engine_candidate_paths() {
        let output = match run_gpg(&candidate, &["--version"], None) {
            Ok(out) if out.status.success() => out,
            _ => continue,
        };
        let first_line = output.stdout_lines().into_iter().next().unwrap_or_default();
        if let Some(version) = parse_gpg_version(&first_line) {
            return Ok(GnupgEngine {
                binary: candidate,
                version,
            });
        }
    }
    Err("未找到可用的 GnuPG 引擎（请安装 GnuPG 并确认 gpg 在 PATH 中）".to_string())
}

/// 从 `gpg (GnuPG) 2.4.5` 之类的首行提取版本号（纯函数）。
pub fn parse_gpg_version(first_line: &str) -> Option<String> {
    let line = first_line.trim();
    let rest = line.strip_prefix("gpg (GnuPG)")?;
    let version = rest.trim();
    if version.is_empty() || version.contains('(') {
        return None;
    }
    Some(version.to_string())
}

// ---------------------------------------------------------------------------
// gpg 子进程封装
// ---------------------------------------------------------------------------

struct ProcOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: String,
}

impl ProcOutput {
    fn stdout_lines(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn stdout_string(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// RAII 临时文件守卫：离开作用域时先覆写全零，再删除文件，降低明文/密文残留风险。
struct TempGpgFile {
    path: PathBuf,
}

impl TempGpgFile {
    fn create_new(path: PathBuf) -> Result<(Self, std::fs::File), String> {
        let file = create_owner_only_file(&path)?;
        Ok((Self { path }, file))
    }
}

fn wipe_and_remove_file(path: &std::path::Path) {
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(path) {
        use std::io::{Seek, SeekFrom, Write};
        if let Ok(meta) = f.metadata() {
            let len = meta.len() as usize;
            if len > 0 {
                let _ = f.seek(SeekFrom::Start(0));
                let zeros = [0u8; 4096];
                let mut remaining = len;
                while remaining > 0 {
                    let chunk = remaining.min(zeros.len());
                    if f.write_all(&zeros[..chunk]).is_err() {
                        break;
                    }
                    remaining -= chunk;
                }
                let _ = f.flush();
            }
        }
    }
    let _ = std::fs::remove_file(path);
}

impl Drop for TempGpgFile {
    fn drop(&mut self) {
        wipe_and_remove_file(&self.path);
    }
}

#[cfg(windows)]
mod win_acl {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::path::Path;
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_ALREADY_EXISTS, GENERIC_READ, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::{
        AddAccessAllowedAce, GetLengthSid, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, SetFileSecurityW, SetSecurityDescriptorDacl,
        SetSecurityDescriptorOwner, TokenUser, ACCESS_ALLOWED_ACE, ACL, ACL_REVISION,
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, CREATE_NEW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
        FILE_SHARE_READ,
    };

    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    const CURRENT_PROCESS_TOKEN: HANDLE = (-4isize) as HANDLE;

    struct OwnerSd {
        _token_buf: Vec<u8>,
        _acl_buf: Vec<u32>,
        sd: SECURITY_DESCRIPTOR,
    }

    impl OwnerSd {
        fn current_user() -> Result<Self, String> {
            let mut needed: u32 = 0;
            unsafe {
                GetTokenInformation(
                    CURRENT_PROCESS_TOKEN,
                    TokenUser,
                    std::ptr::null_mut(),
                    0,
                    &mut needed,
                );
            }
            let mut token_buf = vec![0u8; (needed as usize).max(128)];
            let ok = unsafe {
                GetTokenInformation(
                    CURRENT_PROCESS_TOKEN,
                    TokenUser,
                    token_buf.as_mut_ptr().cast(),
                    token_buf.len() as u32,
                    &mut needed,
                )
            };
            if ok == 0 {
                return Err(format!("获取当前用户 SID 失败: {}", unsafe {
                    GetLastError()
                }));
            }
            let user_sid = unsafe { (*(token_buf.as_ptr() as *const TOKEN_USER)).User.Sid };
            let sid_len = unsafe { GetLengthSid(user_sid) } as usize;
            if sid_len == 0 {
                return Err("无效的用户 SID".to_string());
            }

            let acl_bytes = std::mem::size_of::<ACL>() + std::mem::size_of::<ACCESS_ALLOWED_ACE>()
                - std::mem::size_of::<u32>()
                + sid_len;
            let mut acl_buf = vec![0u32; acl_bytes.div_ceil(4)];
            let acl_ptr = acl_buf.as_mut_ptr() as *mut ACL;
            let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
            let sd_ptr: PSECURITY_DESCRIPTOR = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();

            let acl_ok = unsafe {
                InitializeAcl(acl_ptr, (acl_buf.len() * 4) as u32, ACL_REVISION) != 0
                    && AddAccessAllowedAce(acl_ptr, ACL_REVISION, FILE_ALL_ACCESS, user_sid) != 0
                    && InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) != 0
                    && SetSecurityDescriptorOwner(sd_ptr, user_sid, 0) != 0
                    && SetSecurityDescriptorDacl(sd_ptr, 1, acl_ptr, 0) != 0
            };
            if !acl_ok {
                return Err(format!("构造所有者安全描述符失败: {}", unsafe {
                    GetLastError()
                }));
            }
            Ok(Self {
                _token_buf: token_buf,
                _acl_buf: acl_buf,
                sd,
            })
        }

        fn sd_ptr(&mut self) -> PSECURITY_DESCRIPTOR {
            (&mut self.sd as *mut SECURITY_DESCRIPTOR).cast()
        }
    }

    fn to_wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub(super) fn ensure_owner_dir(path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建 gpg 父目录失败: {e}"))?;
        }
        let mut owner_sd = OwnerSd::current_user()?;
        let sd_ptr = owner_sd.sd_ptr();
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_ptr,
            bInheritHandle: 0,
        };
        let wide = to_wide(path.as_os_str());
        let created = unsafe { CreateDirectoryW(wide.as_ptr(), &sa) };
        if created == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_ALREADY_EXISTS {
                return Err(format!("创建 gpg 私有临时目录失败 (win32={err})"));
            }
            let sec_ok = unsafe {
                SetFileSecurityW(
                    wide.as_ptr(),
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    sd_ptr,
                )
            };
            if sec_ok == 0 {
                return Err(format!(
                    "加固 gpg 私有临时目录权限失败 (win32={})",
                    unsafe { GetLastError() }
                ));
            }
        }
        Ok(())
    }

    pub(super) fn create_owner_file(path: &Path) -> Result<File, String> {
        let mut owner_sd = OwnerSd::current_user()?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: owner_sd.sd_ptr(),
            bInheritHandle: 0,
        };
        let wide = to_wide(path.as_os_str());
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ,
                &sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(format!("创建 gpg 临时文件失败 (win32={})", unsafe {
                GetLastError()
            }));
        }
        Ok(unsafe { File::from_raw_handle(handle as RawHandle) })
    }
}

fn create_owner_only_file(path: &std::path::Path) -> Result<std::fs::File, String> {
    #[cfg(windows)]
    {
        win_acl::create_owner_file(path)
    }
    #[cfg(not(windows))]
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            return std::fs::OpenOptions::new()
                .write(true)
                .read(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(|e| format!("创建 gpg 临时文件失败: {e}"));
        }
        #[cfg(not(unix))]
        std::fs::OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(path)
            .map_err(|e| format!("创建 gpg 临时文件失败: {e}"))
    }
}

fn cleanup_orphan_temp_files(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("kitemail-gpg-") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file() {
            wipe_and_remove_file(&path);
        }
    }
}

fn gpg_temp_dir() -> Result<PathBuf, String> {
    static ORPHAN_CLEANUP_ONCE: std::sync::Once = std::sync::Once::new();
    let base = if cfg!(test) {
        std::env::temp_dir().join(format!("kitemail-gpg-test-{}", std::process::id()))
    } else {
        crate::config::data_dir().join("gpg-tmp")
    };
    #[cfg(windows)]
    win_acl::ensure_owner_dir(&base)?;
    #[cfg(not(windows))]
    {
        std::fs::create_dir_all(&base).map_err(|e| format!("创建 gpg 私有临时目录失败: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700));
        }
    }
    ORPHAN_CLEANUP_ONCE.call_once(|| {
        cleanup_orphan_temp_files(&base);
    });
    Ok(base)
}

fn read_file_capped(
    path: &std::path::Path,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| format!("读取 {label} 失败: {e}"))?;
    let mut limited = file.take((max_bytes as u64).saturating_add(1));
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取 {label} 失败: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("{label} 超过大小上限（{max_bytes} 字节）"));
    }
    Ok(buf)
}

fn random_hex(byte_len: usize) -> Result<String, String> {
    let mut buf = vec![0u8; byte_len];
    getrandom::getrandom(&mut buf).map_err(|e| format!("生成随机标识失败: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// 统一的 gpg 子进程调用：stdin/stdout/stderr 全部走私有临时文件（随机名 + `create_new` + Drop 覆零删除），
/// 超时强杀、UTF-8 输出。Windows 下禁用控制台窗口弹出。
fn run_gpg(
    binary: &std::path::Path,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Result<ProcOutput, String> {
    let temp_dir = gpg_temp_dir()?;
    let tag = format!("kitemail-gpg-{}", random_hex(16)?);
    let stdin_path = temp_dir.join(format!("{tag}.in"));
    let stdout_path = temp_dir.join(format!("{tag}.out"));
    let stderr_path = temp_dir.join(format!("{tag}.err"));

    let _stdin_guard = if let Some(data) = stdin {
        use std::io::Write;
        let (guard, mut f) = TempGpgFile::create_new(stdin_path.clone())?;
        f.write_all(data)
            .map_err(|e| format!("写入 gpg 输入临时文件失败: {e}"))?;
        f.flush()
            .map_err(|e| format!("刷新 gpg 输入临时文件失败: {e}"))?;
        Some(guard)
    } else {
        None
    };
    let (_stdout_guard, stdout_file) = TempGpgFile::create_new(stdout_path.clone())?;
    let (_stderr_guard, stderr_file) = TempGpgFile::create_new(stderr_path.clone())?;

    let mut command = Command::new(binary);
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    if stdin.is_some() {
        let file = std::fs::File::open(&stdin_path)
            .map_err(|e| format!("打开 gpg 输入临时文件失败: {e}"))?;
        command.stdin(Stdio::from(file));
    } else {
        command.stdin(Stdio::null());
    }
    command
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    let mut child = command
        .spawn()
        .map_err(|e| format!("启动 gpg 失败 ({}): {e}", binary.display()))?;
    drop(command);
    let deadline = Instant::now() + GPG_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("gpg 执行超时".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待 gpg 退出失败: {e}"));
            }
        }
    };
    let stdout = read_file_capped(&stdout_path, MAX_PGP_OUTPUT_BYTES, "gpg 标准输出")?;
    let stderr_raw = read_file_capped(&stderr_path, MAX_PGP_STDERR_BYTES, "gpg 状态输出")?;
    let stderr = String::from_utf8_lossy(&stderr_raw).into_owned();
    Ok(ProcOutput {
        status,
        stdout,
        stderr,
    })
}

/// 通过 `--pinentry-mode loopback --passphrase-fd 0` 向 gpg 传递瞬时口令：
/// - `passphrase.is_none()` 时走现有 [`run_gpg`]；
/// - `passphrase.is_some()` 时把 `payload` 写入 owner-only 临时文件作为 `-- <payload_path>`，
///   仅把口令经匿名管道写入 `stdin` 并立刻擦零关闭，绝不写入任何临时文件、命令行参数或日志。
fn run_gpg_with_passphrase(
    binary: &std::path::Path,
    args: &[&str],
    payload: &[u8],
    passphrase: Option<&str>,
) -> Result<ProcOutput, String> {
    let Some(pw) = passphrase else {
        return run_gpg(binary, args, Some(payload));
    };

    let temp_dir = gpg_temp_dir()?;
    let tag = format!("kitemail-gpg-{}", random_hex(16)?);
    let payload_path = temp_dir.join(format!("{tag}.in"));
    let stdout_path = temp_dir.join(format!("{tag}.out"));
    let stderr_path = temp_dir.join(format!("{tag}.err"));

    let _payload_guard = {
        use std::io::Write;
        let (guard, mut f) = TempGpgFile::create_new(payload_path.clone())?;
        f.write_all(payload)
            .map_err(|e| format!("写入 gpg 输入临时文件失败: {e}"))?;
        f.flush()
            .map_err(|e| format!("刷新 gpg 输入临时文件失败: {e}"))?;
        guard
    };
    let (_stdout_guard, stdout_file) = TempGpgFile::create_new(stdout_path.clone())?;
    let (_stderr_guard, stderr_file) = TempGpgFile::create_new(stderr_path.clone())?;

    let payload_path_str = payload_path.to_string_lossy().into_owned();
    let mut full_args: Vec<&str> = args.to_vec();
    if !args.contains(&"--yes") {
        full_args.push("--yes");
    }
    if !args
        .windows(2)
        .any(|w| w == ["--pinentry-mode", "loopback"])
    {
        full_args.push("--pinentry-mode");
        full_args.push("loopback");
    }
    if !args.windows(2).any(|w| w == ["--passphrase-fd", "0"]) {
        full_args.push("--passphrase-fd");
        full_args.push("0");
    }
    if !args
        .windows(2)
        .any(|w| w == ["--output", "-"] || w == ["-o", "-"])
    {
        full_args.push("--output");
        full_args.push("-");
    }
    full_args.push("--");
    full_args.push(&payload_path_str);

    let mut command = Command::new(binary);
    command.args(&full_args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    let mut child = command
        .spawn()
        .map_err(|e| format!("启动 gpg 失败 ({}): {e}", binary.display()))?;
    drop(command);

    if let Some(mut pipe) = child.stdin.take() {
        use std::io::Write;
        let mut pw_buf = Vec::with_capacity(pw.len() + 1);
        pw_buf.extend_from_slice(pw.as_bytes());
        pw_buf.push(b'\n');
        let write_res = pipe.write_all(&pw_buf).and_then(|()| pipe.flush());
        crate::secrets::zeroize_bytes(&mut pw_buf);
        drop(pipe);
        if let Err(e) = write_res {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("向 gpg 传递瞬时口令失败: {e}"));
            }
        }
    }

    let deadline = Instant::now() + GPG_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("gpg 执行超时".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待 gpg 退出失败: {e}"));
            }
        }
    };
    let stdout = read_file_capped(&stdout_path, MAX_PGP_OUTPUT_BYTES, "gpg 标准输出")?;
    let stderr_raw = read_file_capped(&stderr_path, MAX_PGP_STDERR_BYTES, "gpg 状态输出")?;
    let stderr = String::from_utf8_lossy(&stderr_raw).into_owned();
    Ok(ProcOutput {
        status,
        stdout,
        stderr,
    })
}

// ---------------------------------------------------------------------------
// `--with-colons` 密钥清单解析（纯函数）
// ---------------------------------------------------------------------------

/// GnuPG 密钥信任等级映射。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgpKeyTrust {
    Undefined,
    Never,
    Marginal,
    Full,
    Ultimate,
}

/// 从真实密钥环发现的一把密钥。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredKey {
    pub fingerprint: String,
    pub subkey_fingerprints: Vec<String>,
    pub emails: Vec<String>,
    pub has_secret: bool,
    /// `--with-colons` 的 validity 字段（`u` / `f` / `m` / `w` / `o` / `-` / `n`）。
    pub validity: String,
    /// 密钥能力位：具备加密能力（`e` / `E`）。
    pub can_encrypt: bool,
    /// 密钥能力位：具备签名能力（`s` / `S`）。
    pub can_sign: bool,
}

impl DiscoveredKey {
    pub fn matches_email(&self, email: &str) -> bool {
        let target = email.trim().to_ascii_lowercase();
        !target.is_empty()
            && self
                .emails
                .iter()
                .any(|e| e.trim().to_ascii_lowercase() == target)
    }

    pub fn matches_fingerprint(&self, fp: &str) -> bool {
        let norm = normalize_fingerprint(fp);
        !norm.is_empty()
            && (self.fingerprint == norm || self.subkey_fingerprints.iter().any(|s| s == &norm))
    }

    /// 排除过期（`e`）、吊销（`r`）、禁用（`d`）、无效（`i`）与永不信任（`n`）密钥。
    pub fn is_usable(&self) -> bool {
        !matches!(
            self.validity.trim().to_ascii_lowercase().as_str(),
            "e" | "r" | "d" | "i" | "n"
        )
    }

    /// 将 `--with-colons` 有效性字段映射为显式信任分级。
    pub fn trust_level(&self) -> PgpKeyTrust {
        match self.validity.trim().to_ascii_lowercase().as_str() {
            "n" => PgpKeyTrust::Never,
            "m" => PgpKeyTrust::Marginal,
            "f" => PgpKeyTrust::Full,
            "u" => PgpKeyTrust::Ultimate,
            _ => PgpKeyTrust::Undefined,
        }
    }
}

pub fn is_full_fingerprint(fp: &str) -> bool {
    fp.len() == 40 && fp.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 解析 `gpg --with-colons --list-keys` 输出（纯函数）。
/// `sec` 记录（来自 `--list-secret-keys`）表示私钥可用；
/// 指纹优先取 `fpr` 行，`pub`/`sec` 行第 10 列本身已是完整指纹时也可直接使用。
pub fn parse_colon_key_listing(output: &str) -> Vec<DiscoveredKey> {
    let mut keys = Vec::new();
    let mut current: Option<DiscoveredKey> = None;
    let mut expect_primary_fpr = false;
    let mut expect_subkey_fpr = false;
    let mut current_subkey_usable = false;
    for line in output.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.is_empty() {
            continue;
        }
        match fields[0] {
            "pub" | "sec" => {
                if let Some(k) = current.take() {
                    keys.push(k);
                }
                let candidate = fields.get(9).map(|f| f.trim()).unwrap_or_default();
                let fingerprint =
                    if candidate.len() >= 32 && candidate.chars().all(|c| c.is_ascii_hexdigit()) {
                        candidate.to_ascii_uppercase()
                    } else {
                        String::new()
                    };
                expect_primary_fpr = true;
                expect_subkey_fpr = false;
                current_subkey_usable = false;
                let raw_validity = fields
                    .get(1)
                    .map(|f| f.trim())
                    .unwrap_or_default()
                    .to_string();
                let caps = fields.get(11).copied().unwrap_or_default();
                let disabled_cap = caps.contains('D');
                let validity = if disabled_cap && raw_validity != "r" && raw_validity != "e" {
                    "d".to_string()
                } else {
                    raw_validity
                };
                let can_encrypt = caps.contains('e') || caps.contains('E');
                let can_sign = caps.contains('s') || caps.contains('S');
                current = Some(DiscoveredKey {
                    fingerprint,
                    subkey_fingerprints: Vec::new(),
                    emails: Vec::new(),
                    has_secret: fields[0] == "sec",
                    validity,
                    can_encrypt,
                    can_sign,
                });
            }
            "sub" | "ssb" => {
                expect_primary_fpr = false;
                expect_subkey_fpr = true;
                let sub_val = fields
                    .get(1)
                    .map(|f| f.trim())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let sub_caps = fields.get(11).copied().unwrap_or_default();
                current_subkey_usable = !matches!(sub_val.as_str(), "e" | "r" | "d" | "i" | "n")
                    && !sub_caps.contains('D');
                if current_subkey_usable {
                    if let Some(k) = current.as_mut() {
                        if sub_caps.contains('e') || sub_caps.contains('E') {
                            k.can_encrypt = true;
                        }
                        if sub_caps.contains('s') || sub_caps.contains('S') {
                            k.can_sign = true;
                        }
                    }
                }
            }
            "fpr" => {
                let fp = fields.get(9).map(|f| f.trim()).unwrap_or_default();
                if !fp.is_empty() {
                    if expect_primary_fpr {
                        if let Some(k) = current.as_mut() {
                            k.fingerprint = fp.to_ascii_uppercase();
                        }
                        expect_primary_fpr = false;
                    } else if expect_subkey_fpr && current_subkey_usable {
                        if let Some(k) = current.as_mut() {
                            let upper = fp.to_ascii_uppercase();
                            if !k.subkey_fingerprints.contains(&upper) {
                                k.subkey_fingerprints.push(upper);
                            }
                        }
                        expect_subkey_fpr = false;
                    }
                }
            }
            "uid" => {
                expect_primary_fpr = false;
                expect_subkey_fpr = false;
                let uid_val = fields
                    .get(1)
                    .copied()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if matches!(uid_val.as_str(), "r" | "e" | "d" | "i") {
                    continue;
                }
                if let Some(k) = current.as_mut() {
                    if let Some(email) =
                        extract_email_from_uid(fields.get(9).copied().unwrap_or(""))
                    {
                        if !k.emails.contains(&email) {
                            k.emails.push(email);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(k) = current.take() {
        keys.push(k);
    }
    keys
}

/// 从 `Name <a@b.c>` 形式的 uid 中提取邮箱（纯函数）。
pub fn extract_email_from_uid(uid: &str) -> Option<String> {
    let trimmed = uid.trim();
    if let Some(start) = trimmed.rfind('<') {
        if let Some(rel_end) = trimmed[start + 1..].find('>') {
            let email = trimmed[start + 1..start + 1 + rel_end].trim();
            if email.contains('@') {
                return Some(email.to_string());
            }
        }
    }
    let candidate = trimmed.split_whitespace().next_back().unwrap_or(trimmed);
    candidate.contains('@').then(|| candidate.to_string())
}

/// 从 `Name <a@b.c>` / 纯地址输入中提取邮箱地址（纯函数）。
pub fn extract_email_address(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    extract_email_from_uid(trimmed).or_else(|| {
        trimmed
            .contains('@')
            .then(|| trimmed.trim_matches(|c| c == '<' || c == '>').to_string())
            .filter(|s| !s.is_empty())
    })
}

/// 指纹归一化：去空白、统一大写（纯函数）。
pub fn normalize_fingerprint(fp: &str) -> String {
    fp.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// 读取真实密钥环：`--list-keys` 提供公钥与邮箱，`--list-secret-keys` 标记私钥可用性。
pub fn list_keys(engine: &GnupgEngine) -> Result<Vec<DiscoveredKey>, String> {
    let public = run_gpg(
        &engine.binary,
        &[
            "--batch",
            "--no-tty",
            "--with-colons",
            "--fixed-list-mode",
            "--list-keys",
        ],
        None,
    )?;
    if !public.status.success() {
        return Err(
            gpg_error_hint(&public.stderr).unwrap_or_else(|| "gpg 列出公钥失败".to_string())
        );
    }
    let mut keys = parse_colon_key_listing(&public.stdout_string());

    let secret = run_gpg(
        &engine.binary,
        &[
            "--batch",
            "--no-tty",
            "--with-colons",
            "--fixed-list-mode",
            "--list-secret-keys",
        ],
        None,
    )?;
    if !secret.status.success() {
        return Err(
            gpg_error_hint(&secret.stderr).unwrap_or_else(|| "gpg 列出私钥失败".to_string())
        );
    }
    let secret_fps: Vec<String> = parse_colon_key_listing(&secret.stdout_string())
        .into_iter()
        .map(|k| k.fingerprint)
        .filter(|fp| !fp.is_empty())
        .collect();
    for key in &mut keys {
        if secret_fps.contains(&key.fingerprint) {
            key.has_secret = true;
        }
    }
    Ok(keys)
}

/// 登记项与真实密钥核对结果（设置页「已绑定」的唯一依据）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingCheck {
    pub matched: bool,
    pub has_secret: bool,
    pub message: String,
}

/// 纯函数：将一条登记项（指纹与/或邮箱）与已解析的密钥列表核对。
/// 若同时提供指纹与邮箱，两者必须命中同一把可用密钥。
pub fn check_binding_against_keys(
    keys: &[DiscoveredKey],
    fingerprint: &str,
    email: &str,
) -> BindingCheck {
    let fp = normalize_fingerprint(fingerprint);
    let email_trimmed = email.trim();
    let matched = if !fp.is_empty() && !email_trimmed.is_empty() {
        keys.iter()
            .find(|k| k.is_usable() && k.fingerprint == fp && k.matches_email(email_trimmed))
    } else if !fp.is_empty() {
        keys.iter().find(|k| k.is_usable() && k.fingerprint == fp)
    } else if !email_trimmed.is_empty() {
        keys.iter()
            .find(|k| k.is_usable() && k.matches_email(email_trimmed))
    } else {
        None
    };

    match matched {
        Some(k) => BindingCheck {
            matched: true,
            has_secret: k.has_secret,
            message: format!(
                "已绑定真实密钥 {}（{}）",
                k.fingerprint,
                if k.has_secret {
                    "含私钥"
                } else {
                    "仅公钥"
                }
            ),
        },
        None => {
            let message = if !fp.is_empty()
                && !email_trimmed.is_empty()
                && keys.iter().any(|k| k.is_usable() && k.fingerprint == fp)
            {
                format!("密钥环中存在该指纹，但其 UID 未绑定邮箱 {email_trimmed}，登记项保持未绑定")
            } else if !fp.is_empty() {
                "未在密钥环中找到该指纹，登记项保持未绑定".to_string()
            } else {
                "未在密钥环中找到该指纹/邮箱，登记项保持未绑定".to_string()
            };
            BindingCheck {
                matched: false,
                has_secret: false,
                message,
            }
        }
    }
}

/// 将一条登记项（指纹或邮箱）与真实密钥环核对。
pub fn check_binding(engine: &GnupgEngine, fingerprint: &str, email: &str) -> BindingCheck {
    let keys = match list_keys(engine) {
        Ok(keys) => keys,
        Err(e) => {
            return BindingCheck {
                matched: false,
                has_secret: false,
                message: format!("读取密钥环失败：{e}"),
            };
        }
    };
    check_binding_against_keys(&keys, fingerprint, email)
}

/// 仅匹配纯函数：校验并拼装 `--quick-generate-key` 用的 UID，严格拦截控制字符、换行与边界符。
pub fn validate_key_uid(name: &str, email: &str) -> Result<String, String> {
    let email_trimmed = email.trim();
    if !is_valid_recipient_email(email_trimmed) {
        return Err("绑定邮箱格式无效，无法用于生成 OpenPGP 密钥".to_string());
    }
    let name_trimmed = name.trim();
    if name_trimmed.is_empty() {
        return Ok(email_trimmed.to_string());
    }
    if name_trimmed.chars().count() > 120
        || name_trimmed.starts_with('-')
        || name_trimmed
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '\\'))
    {
        return Err("姓名包含非法字符或长度超过限制".to_string());
    }
    Ok(format!("{name_trimmed} <{email_trimmed}>"))
}

const MAX_PUBLIC_KEY_IMPORT_BYTES: usize = 2 * 1024 * 1024;

/// 解析 `gpg --status-fd 2 --import` 输出中的 `[GNUPG:] IMPORT_RES` 统计：`(总数, 新增, 未变更)`。
pub fn parse_import_status(status_text: &str) -> Option<(usize, usize, usize)> {
    for line in status_text.lines().rev() {
        let Some(rest) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        let mut tokens = rest.split_whitespace();
        if tokens.next() != Some("IMPORT_RES") {
            continue;
        }
        let nums: Vec<usize> = tokens.take(6).filter_map(|s| s.parse().ok()).collect();
        if nums.len() >= 5 {
            return Some((nums[0], nums[2], nums[4]));
        }
    }
    None
}

/// 通过本机 GnuPG 快速生成一对无口令的 OpenPGP 密钥（默认算法、2 年有效期），返回新生成的可用密钥信息。
pub fn generate_key(
    engine: &GnupgEngine,
    name: &str,
    email: &str,
) -> Result<DiscoveredKey, String> {
    let uid = validate_key_uid(name, email)?;
    let email_trimmed = email.trim();
    let before_fps: std::collections::HashSet<String> = list_keys(engine)?
        .into_iter()
        .map(|k| k.fingerprint)
        .collect();
    let output = run_gpg(
        &engine.binary,
        &[
            "--batch",
            "--no-tty",
            "--passphrase",
            "",
            "--pinentry-mode",
            "loopback",
            "--quick-generate-key",
            &uid,
            "default",
            "default",
            "2y",
        ],
        None,
    )?;
    if !output.status.success() {
        return Err(
            gpg_error_hint(&output.stderr).unwrap_or_else(|| "gpg 生成密钥失败".to_string())
        );
    }
    let after = list_keys(engine)?;
    after
        .iter()
        .find(|k| {
            !before_fps.contains(&k.fingerprint)
                && k.is_usable()
                && k.has_secret
                && k.matches_email(email_trimmed)
        })
        .or_else(|| {
            after
                .iter()
                .find(|k| k.is_usable() && k.has_secret && k.matches_email(email_trimmed))
        })
        .cloned()
        .ok_or_else(|| "密钥已生成，但未在密钥环中检测到对应可用私钥".to_string())
}

/// 导出指定 40 位指纹的 ASCII Armor 公钥文本，便于用户发给联系人导入。
pub fn export_public_key_armor(engine: &GnupgEngine, fingerprint: &str) -> Result<String, String> {
    let norm = normalize_fingerprint(fingerprint);
    if !is_full_fingerprint(&norm) {
        return Err("导出公钥需要完整的 40 位十六进制指纹".to_string());
    }
    let output = run_gpg(
        &engine.binary,
        &["--batch", "--no-tty", "--armor", "--export", "--", &norm],
        None,
    )?;
    if !output.status.success() {
        return Err(
            gpg_error_hint(&output.stderr).unwrap_or_else(|| "gpg 导出公钥失败".to_string())
        );
    }
    let armor = output.stdout_string();
    if !armor.contains("-----BEGIN PGP PUBLIC KEY BLOCK-----") {
        return Err("密钥环中未找到对应公钥或导出结果为空".to_string());
    }
    Ok(armor)
}

/// 从字节流导入联系人公钥到本机 GnuPG 密钥环（支持 ASCII Armor 与二进制 `.gpg`/`.pgp`）。
pub fn import_public_key_bytes(engine: &GnupgEngine, bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("公钥文件内容为空".to_string());
    }
    if bytes.len() > MAX_PUBLIC_KEY_IMPORT_BYTES {
        return Err("公钥文件超过 2 MB 上限".to_string());
    }
    let output = run_gpg(
        &engine.binary,
        &["--batch", "--no-tty", "--status-fd", "2", "--import"],
        Some(bytes),
    )?;
    if !output.status.success() {
        return Err(
            gpg_error_hint(&output.stderr).unwrap_or_else(|| "gpg 导入公钥失败".to_string())
        );
    }
    match parse_import_status(&output.stderr) {
        Some((0, _, _)) => Err("文件中未检测到有效的 OpenPGP 公钥".to_string()),
        Some((_, imported, unchanged)) => Ok(format!(
            "已完成公钥导入（新增 {imported} 把，已存在 {unchanged} 把）"
        )),
        None => Ok("已完成公钥导入".to_string()),
    }
}

// ---------------------------------------------------------------------------
// 密钥发现开关（WKD / 公钥服务器）
// ---------------------------------------------------------------------------

/// 严格校验收件人邮箱格式：禁止以 `-` 开头、空白、控制字符，且须符合合法 `local@domain.tld` 形式。
pub fn is_valid_recipient_email(email: &str) -> bool {
    if email.is_empty()
        || email.len() > 254
        || email.starts_with('-')
        || email.chars().any(|c| {
            c.is_whitespace()
                || c.is_ascii_control()
                || matches!(c, '<' | '>' | ';' | ',' | '"' | '\'' | '\\' | '(' | ')')
        })
    {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    if local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || domain.contains('@')
    {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2
        || !labels.iter().all(|l| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return false;
    }
    let tld = labels[labels.len() - 1];
    tld.len() >= 2 && !tld.bytes().all(|b| b.is_ascii_digit())
}

const OPENPGP_KEYSERVER_URL: &str = "hkps://keys.openpgp.org";

fn build_locate_key_args<'a>(
    trimmed_email: &'a str,
    method: &'a str,
    keyserver_enabled: bool,
) -> Vec<&'a str> {
    let mut args = vec!["--batch", "--no-tty"];
    if keyserver_enabled {
        args.push("--keyserver");
        args.push(OPENPGP_KEYSERVER_URL);
    }
    args.extend([
        "--auto-key-locate",
        method,
        "--locate-keys",
        "--",
        trimmed_email,
    ]);
    args
}

/// 按开关尝试为收件人查找公钥。开关关闭或邮箱格式非法时绝不发起外部请求；
/// 查找失败一律静默（返回 false），不阻塞发信流程。
pub fn lookup_recipient_key(
    engine: &GnupgEngine,
    email: &str,
    wkd_enabled: bool,
    keyserver_enabled: bool,
) -> bool {
    if !wkd_enabled && !keyserver_enabled {
        return false;
    }
    let trimmed = email.trim();
    if !is_valid_recipient_email(trimmed) {
        return false;
    }
    let mut sources: Vec<&str> = Vec::new();
    if wkd_enabled {
        sources.push("wkd");
    }
    if keyserver_enabled {
        sources.push("keyserver");
    }
    let method = sources.join(",");
    let args = build_locate_key_args(trimmed, &method, keyserver_enabled);
    match run_gpg(&engine.binary, &args, None) {
        Ok(out) => out.status.success(),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// 收件链路：检测 + 解密/验签
// ---------------------------------------------------------------------------

/// 结构化 OpenPGP 错误分类（用于前端识别是否需要弹窗解锁口令）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PgpErrorKind {
    PassphraseRequired,
    BadPassphrase,
    MissingKey,
    EngineUnavailable,
    Other,
}

/// 从 `gpg --status-fd 2` / stderr 提取结构化错误分类（纯函数）。
pub fn classify_gpg_error(stderr: &str) -> PgpErrorKind {
    let lower = stderr.to_ascii_lowercase();
    if stderr.contains("BAD_PASSPHRASE") || lower.contains("bad passphrase") {
        return PgpErrorKind::BadPassphrase;
    }
    if stderr.contains("NEED_PASSPHRASE")
        || stderr.contains("MISSING_PASSPHRASE")
        || lower.contains("no pinentry")
        || (lower.contains("pinentry")
            && (lower.contains("fail")
                || lower.contains("error")
                || lower.contains("problem")
                || lower.contains("unable")
                || lower.contains("unavailable")
                || lower.contains("cancel")
                || lower.contains("not found")
                || lower.contains("no such")
                || lower.contains("失败")))
        || lower.contains("inappropriate ioctl for device")
        || lower.contains("cancelled")
    {
        return PgpErrorKind::PassphraseRequired;
    }
    if stderr.contains("NO_SECKEY") || stderr.contains("NO_PUBKEY") {
        return PgpErrorKind::MissingKey;
    }
    PgpErrorKind::Other
}

/// 从发件箱错误或中文/原始 gpg 提示判断是否为口令缺失或口令错误（纯函数）。
pub fn error_requires_passphrase(message: &str) -> Option<PgpErrorKind> {
    if message.contains("口令错误") || message.contains("密码错误") {
        return Some(PgpErrorKind::BadPassphrase);
    }
    if message.contains("需要私钥口令")
        || message.contains("私钥受口令保护")
        || message.contains("请输入口令")
    {
        return Some(PgpErrorKind::PassphraseRequired);
    }
    match classify_gpg_error(message) {
        kind @ (PgpErrorKind::BadPassphrase | PgpErrorKind::PassphraseRequired) => Some(kind),
        _ => None,
    }
}

/// 阅读器展示的 OpenPGP 状态（随正文落库）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgpInboundStatus {
    pub encrypted: bool,
    pub signature: PgpSignatureState,
    /// 简洁中文状态条文案。
    pub summary: String,
    /// true 表示正文可信（已解密或验签通过）。
    pub ok: bool,
    /// 结构化错误分类（缺口令 / 口令错误 / 缺密钥 / 引擎不可用等）。
    #[serde(default)]
    pub error_kind: Option<PgpErrorKind>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PgpSignatureState {
    #[default]
    None,
    Valid,
    /// 签名密码学校验匹配，但公钥信任度未知（`TRUST_UNDEFINED` / 未验证公钥）。
    Untrusted,
    Invalid,
    MissingKey,
    Unknown,
}

/// 检测到的 OpenPGP 载荷。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PgpPayload {
    /// PGP/MIME（RFC 3156）中的密文段。
    MimePart(Vec<u8>),
    /// 内联 PGP（ASCII armor）密文块。
    Inline(String),
    /// 内联 PGP 明文签名（Clearsigned，`-----BEGIN PGP SIGNED MESSAGE-----`）。
    InlineSigned(String),
    /// PGP/MIME（RFC 3156）`multipart/signed` 分离签名。
    Signed {
        signed_entity: Vec<u8>,
        signature: Vec<u8>,
    },
}

const ARMOR_BEGIN: &str = "-----BEGIN PGP MESSAGE-----";
const ARMOR_END: &str = "-----END PGP MESSAGE-----";
const CLEARSIGN_BEGIN: &str = "-----BEGIN PGP SIGNED MESSAGE-----";
const SIG_BEGIN: &str = "-----BEGIN PGP SIGNATURE-----";
const SIG_END: &str = "-----END PGP SIGNATURE-----";

/// 提取一段完整的 ASCII armor 密文块（含起止标记；纯函数）。
pub fn extract_armor(text: &str) -> Option<String> {
    let start = text.find(ARMOR_BEGIN)?;
    let rest = &text[start..];
    let end_rel = rest.find(ARMOR_END)?;
    let end = end_rel + ARMOR_END.len();
    Some(rest[..end].to_string())
}

fn extract_pure_inline_armor(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.starts_with(ARMOR_BEGIN) && trimmed.ends_with(ARMOR_END) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

/// 提取纯内联 PGP 明文签名块（Clearsigned；纯函数）。
pub(crate) fn extract_pure_inline_clearsigned(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if !trimmed.starts_with(CLEARSIGN_BEGIN) || !trimmed.ends_with(SIG_END) {
        return None;
    }
    let sig_start = trimmed.find(SIG_BEGIN)?;
    let sig_end = trimmed.rfind(SIG_END)?;
    if sig_start > CLEARSIGN_BEGIN.len() && sig_start < sig_end {
        Some(trimmed.to_string())
    } else {
        None
    }
}

/// 仅匹配顶层（`part_id == 0`）RFC 3156 `multipart/encrypted` 结构，
/// 防止外层 `multipart/mixed` 夹带未加密伪造正文却展示整封「已解密」横幅。
fn find_multipart_encrypted_payload<'a>(parsed: &'a mail_parser::Message<'a>) -> Option<Vec<u8>> {
    let part = parsed.part(0)?;
    if !part.is_content_type("multipart", "encrypted") {
        return None;
    }
    let is_pgp = part
        .content_type()
        .and_then(|ct| ct.attribute("protocol"))
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("application/pgp-encrypted"));
    if !is_pgp {
        return None;
    }
    if let mail_parser::PartType::Multipart(children) = &part.body {
        if children.len() != 2 {
            return None;
        }
        let has_version = parsed
            .part(children[0])
            .is_some_and(|c| c.is_content_type("application", "pgp-encrypted"));
        if has_version {
            if let Some(child) = parsed.part(children[1]) {
                if child.is_content_type("application", "octet-stream") {
                    let contents = child.contents();
                    if !contents.is_empty() {
                        return Some(contents.to_vec());
                    }
                }
            }
        }
    }
    None
}

fn find_header_body_separator(raw: &[u8]) -> Option<(usize, usize)> {
    let pos_crlf = raw.windows(4).position(|w| w == b"\r\n\r\n");
    let pos_lf = raw.windows(2).position(|w| w == b"\n\n");
    match (pos_crlf, pos_lf) {
        (Some(a), Some(b)) => {
            if a <= b {
                Some((a, 4))
            } else {
                Some((b, 2))
            }
        }
        (Some(a), None) => Some((a, 4)),
        (None, Some(b)) => Some((b, 2)),
        (None, None) => None,
    }
}

/// 校验边界行尾部是否符合 RFC 2046 §5.1.1：允许 `--{boundary}`（及可选闭合 `--`）后随空格/制表符再换行或结束。
fn match_boundary_tail(tail: &[u8], allow_close: bool) -> Option<usize> {
    let mut pos = 0usize;
    if allow_close && tail.starts_with(b"--") {
        pos += 2;
    }
    while matches!(tail.get(pos), Some(b' ' | b'\t')) {
        pos += 1;
    }
    if tail.get(pos..pos + 2) == Some(b"\r\n") {
        Some(pos + 2)
    } else if tail.get(pos) == Some(&b'\n') {
        Some(pos + 1)
    } else if allow_close && pos == tail.len() {
        Some(pos)
    } else {
        None
    }
}

/// 按 boundary 从原始 MIME 字节精确提取 `multipart/signed` 的第一段（被签名实体原文）。
fn extract_first_multipart_part_raw(raw: &[u8], boundary: &str) -> Option<Vec<u8>> {
    if boundary.is_empty() {
        return None;
    }
    let (sep_pos, sep_len) = find_header_body_separator(raw)?;
    let body = &raw[sep_pos + sep_len..];
    let marker = format!("--{boundary}");
    let marker_bytes = marker.as_bytes();

    // 查找首段边界行 `--{boundary}[ \t]*(\r\n|\n)`（兼容 RFC 2046 §5.1.1 传输填充）。
    let mut part0_start = None;
    let mut i = 0usize;
    while i + marker_bytes.len() <= body.len() {
        let at_line_start = i == 0 || body[i - 1] == b'\n';
        if at_line_start && &body[i..i + marker_bytes.len()] == marker_bytes {
            let after = i + marker_bytes.len();
            if let Some(tail_len) = match_boundary_tail(&body[after..], false) {
                part0_start = Some(after + tail_len);
                break;
            }
        }
        i += 1;
    }
    let part0_start = part0_start?;

    // 查找紧随第一段之后的下一条边界 `(\r\n|\n)--{boundary}(--)?[ \t]*(\r\n|\n|EOF)`。
    let rest = &body[part0_start..];
    let mut j = 0usize;
    while j + marker_bytes.len() < rest.len() {
        let after_nl = if rest.get(j..j + 2) == Some(b"\r\n") {
            j + 2
        } else if rest[j] == b'\n' {
            j + 1
        } else {
            j += 1;
            continue;
        };
        if rest.len() >= after_nl + marker_bytes.len()
            && &rest[after_nl..after_nl + marker_bytes.len()] == marker_bytes
        {
            let tail = rest.get(after_nl + marker_bytes.len()..).unwrap_or(&[]);
            if match_boundary_tail(tail, true).is_some() {
                return Some(rest[..j].to_vec());
            }
        }
        j += 1;
    }
    None
}

/// 仅匹配顶层 RFC 3156 `multipart/signed`（`protocol="application/pgp-signature"`）。
fn find_multipart_signed_payload(raw: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if raw.len() > MAX_PGP_PAYLOAD_BYTES {
        return None;
    }
    let parsed = mail_parser::MessageParser::default().parse(raw)?;
    let root = parsed.part(0)?;
    if !root.is_content_type("multipart", "signed") {
        return None;
    }
    let ct = root.content_type()?;
    let is_pgp = ct
        .attribute("protocol")
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("application/pgp-signature"));
    if !is_pgp {
        return None;
    }
    let boundary = ct.attribute("boundary")?.trim();
    let mail_parser::PartType::Multipart(children) = &root.body else {
        return None;
    };
    if children.len() != 2 {
        return None;
    }
    let sig_part = parsed.part(children[1])?;
    if !sig_part.is_content_type("application", "pgp-signature") {
        return None;
    }
    let sig_bytes = sig_part.contents();
    if sig_bytes.is_empty() {
        return None;
    }
    let signed_entity = extract_first_multipart_part_raw(raw, boundary)?;
    Some((signed_entity, sig_bytes.to_vec()))
}

fn is_empty_exchange_body_part<'a>(
    parsed: &'a mail_parser::Message<'a>,
    part: &'a mail_parser::MessagePart<'a>,
) -> bool {
    if part.is_content_type("text", "plain") {
        let text = match &part.body {
            mail_parser::PartType::Text(t) => t.as_ref(),
            _ => "",
        };
        return text.trim().is_empty();
    }
    if part.is_content_type("text", "html") {
        let html = match &part.body {
            mail_parser::PartType::Html(h) => h.as_ref(),
            mail_parser::PartType::Text(t) => t.as_ref(),
            _ => "",
        };
        return crate::imap_client::html_to_readable_text(html)
            .trim()
            .is_empty();
    }
    if part.is_content_type("multipart", "alternative") {
        if let mail_parser::PartType::Multipart(children) = &part.body {
            return !children.is_empty()
                && children.iter().all(|&cid| {
                    parsed.part(cid).is_some_and(|child| {
                        (child.is_content_type("text", "plain")
                            || child.is_content_type("text", "html"))
                            && is_empty_exchange_body_part(parsed, child)
                    })
                });
        }
    }
    false
}

/// 兼容 Microsoft Exchange / Graph 把顶层 `multipart/encrypted` 改写为：
/// `multipart/mixed` + 严格空的 HTML/Plain 正文（如 `<html><body></body></html>`）+
/// 恰好 2 个子段（`application/pgp-encrypted` 版本段 + 密文段）。
/// 只要外层存在任何非空明文、或存在第 3 个非空附件，一律拒绝，以守住防 EFAIL/伪造明文边界。
fn find_exchange_rewritten_encrypted_payload<'a>(
    parsed: &'a mail_parser::Message<'a>,
) -> Option<Vec<u8>> {
    let root = parsed.part(0)?;
    if !root.is_content_type("multipart", "mixed") {
        return None;
    }
    let mail_parser::PartType::Multipart(children) = &root.body else {
        return None;
    };

    let mut non_body_parts = Vec::new();
    for &cid in children {
        let child = parsed.part(cid)?;
        if child.is_content_type("text", "plain")
            || child.is_content_type("text", "html")
            || child.is_content_type("multipart", "alternative")
        {
            if !is_empty_exchange_body_part(parsed, child) {
                return None;
            }
        } else {
            non_body_parts.push(child);
        }
    }

    if non_body_parts.len() != 2 {
        return None;
    }

    let mut has_version = false;
    let mut cipher_bytes: Option<Vec<u8>> = None;
    for part in non_body_parts {
        let contents = part.contents();
        let text = String::from_utf8_lossy(contents);
        let is_version_part = part.is_content_type("application", "pgp-encrypted")
            && !text.contains(ARMOR_BEGIN)
            && text.trim().eq_ignore_ascii_case("Version: 1");
        if is_version_part && !has_version {
            has_version = true;
            continue;
        }
        let is_cipher_mime = part.is_content_type("application", "octet-stream")
            || part.is_content_type("application", "pgp-encrypted")
            || part.is_content_type("text", "plain");
        if is_cipher_mime && cipher_bytes.is_none() {
            if let Some(armor) = extract_armor(&text) {
                cipher_bytes = Some(armor.into_bytes());
                continue;
            }
        }
        return None;
    }

    if has_version {
        cipher_bytes
    } else {
        None
    }
}

/// 从原始 MIME 字节中严格按顶层 MIME 结构检测 RFC 3156 `multipart/encrypted`
/// （`protocol="application/pgp-encrypted"`），或在非 multipart 单段纯文本正文时识别纯内联 PGP 块；
/// 另安全兼容 Exchange 将空正文 PGP/MIME 改写为 `multipart/mixed` 的情况。
pub fn detect_mime_pgp_payload(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() > MAX_PGP_PAYLOAD_BYTES {
        return None;
    }
    let parsed = mail_parser::MessageParser::default().parse(raw)?;
    if let Some(bytes) = find_multipart_encrypted_payload(&parsed) {
        return Some(bytes);
    }
    if let Some(bytes) = find_exchange_rewritten_encrypted_payload(&parsed) {
        return Some(bytes);
    }
    let root = parsed.root_part();
    if let mail_parser::PartType::Text(text) = &root.body {
        if let Some(armor) = extract_pure_inline_armor(text) {
            return Some(armor.into_bytes());
        }
    }
    None
}

/// 收件链路总入口：优先检测顶层 PGP/MIME（加密 / 分离签名），其次检测纯内联 PGP 加密或明文签名正文。
pub fn detect_inbound_payload(body_text: &str, raw_mime: Option<&[u8]>) -> Option<PgpPayload> {
    if let Some(raw) = raw_mime {
        if let Some(bytes) = detect_mime_pgp_payload(raw) {
            return Some(PgpPayload::MimePart(bytes));
        }
        if let Some((signed_entity, signature)) = find_multipart_signed_payload(raw) {
            return Some(PgpPayload::Signed {
                signed_entity,
                signature,
            });
        }
        if raw.len() <= MAX_PGP_PAYLOAD_BYTES {
            if let Some(parsed) = mail_parser::MessageParser::default().parse(raw) {
                if let mail_parser::PartType::Text(text) = &parsed.root_part().body {
                    if let Some(clearsigned) = extract_pure_inline_clearsigned(text) {
                        return Some(PgpPayload::InlineSigned(clearsigned));
                    }
                }
            }
        }
        return None;
    }
    extract_pure_inline_armor(body_text)
        .map(PgpPayload::Inline)
        .or_else(|| extract_pure_inline_clearsigned(body_text).map(PgpPayload::InlineSigned))
}

/// 判断一封邮件是否可能是 OpenPGP 保护邮件（PGP/MIME `multipart/encrypted` /
/// `multipart/signed`、内联 `-----BEGIN PGP MESSAGE-----` 或内联明文签名），供后台索引阶段跳过
/// `body_loaded = 1` 明文缓存，留待阅读时走完整解密/验签链路。
pub fn is_pgp_protected_candidate(body_text: &str, raw_mime: Option<&[u8]>) -> bool {
    if body_text.contains(ARMOR_BEGIN) || body_text.contains(CLEARSIGN_BEGIN) {
        return true;
    }
    if detect_inbound_payload(body_text, raw_mime).is_some() {
        return true;
    }
    if let Some(raw) = raw_mime {
        if let Some(parsed) = mail_parser::MessageParser::default().parse(raw) {
            if let Some(root) = parsed.part(0) {
                let is_pgp_enc = root.is_content_type("multipart", "encrypted")
                    && root
                        .content_type()
                        .and_then(|ct| ct.attribute("protocol"))
                        .is_none_or(|p| p.trim().eq_ignore_ascii_case("application/pgp-encrypted"));
                let is_pgp_sig = root.is_content_type("multipart", "signed")
                    && root
                        .content_type()
                        .and_then(|ct| ct.attribute("protocol"))
                        .is_none_or(|p| p.trim().eq_ignore_ascii_case("application/pgp-signature"));
                if is_pgp_enc || is_pgp_sig {
                    return true;
                }
            }
        }
    }
    false
}

struct InboundOutcome {
    plain_text: Option<String>,
    plain_html: Option<String>,
    clear_html: bool,
    attachments: Option<Vec<crate::CachedAttachmentInput>>,
    status: PgpInboundStatus,
}

impl InboundOutcome {
    fn undecryptable(encrypted: bool, reason: String) -> Self {
        Self::undecryptable_with_kind(encrypted, reason, None)
    }

    fn undecryptable_with_kind(
        encrypted: bool,
        reason: String,
        error_kind: Option<PgpErrorKind>,
    ) -> Self {
        Self::with_error_summary(
            encrypted,
            format!("OpenPGP 内容未能处理：{reason}"),
            error_kind,
        )
    }

    fn with_error_summary(
        encrypted: bool,
        summary: String,
        error_kind: Option<PgpErrorKind>,
    ) -> Self {
        InboundOutcome {
            plain_text: None,
            plain_html: None,
            clear_html: false,
            attachments: None,
            status: PgpInboundStatus {
                encrypted,
                signature: PgpSignatureState::Unknown,
                summary,
                ok: false,
                error_kind,
            },
        }
    }
}

fn extract_from_email_from_raw_mime(raw: &[u8]) -> Option<String> {
    let parsed = mail_parser::MessageParser::default().parse(raw)?;
    let addr = parsed.from()?.first()?.address()?;
    extract_email_address(addr)
}

/// 从 `[GNUPG:] VALIDSIG <fpr> ... [<primary_fpr>]` 提取签名指纹（同时收集主密钥与子钥指纹）。
pub fn extract_validsig_fingerprints(status_text: &str) -> Vec<String> {
    let mut fps = Vec::new();
    for line in status_text.lines() {
        let Some(rest) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        let mut tokens = rest.split_whitespace();
        if tokens.next() != Some("VALIDSIG") {
            continue;
        }
        let rest_tokens: Vec<&str> = tokens.collect();
        if let Some(sig_fp) = rest_tokens.first() {
            let norm = normalize_fingerprint(sig_fp);
            if !norm.is_empty() && !fps.contains(&norm) {
                fps.push(norm);
            }
        }
        if let Some(primary_fp) = rest_tokens.get(9) {
            let norm = normalize_fingerprint(primary_fp);
            if !norm.is_empty() && !fps.contains(&norm) {
                fps.push(norm);
            }
        }
    }
    fps
}

/// 从 `--status-fd 2` 输出中提取明确的签名密钥信任等级（`TRUST_*` 状态行）。
pub fn parse_signature_trust(status_text: &str) -> Option<PgpKeyTrust> {
    let mut seen_never = false;
    let mut seen_undefined = false;
    let mut seen_marginal = false;
    let mut seen_full = false;
    let mut seen_ultimate = false;

    for line in status_text.lines() {
        let Some(rest) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        match rest.split_whitespace().next().unwrap_or_default() {
            "TRUST_NEVER" => seen_never = true,
            "TRUST_UNDEFINED" => seen_undefined = true,
            "TRUST_MARGINAL" => seen_marginal = true,
            "TRUST_FULLY" => seen_full = true,
            "TRUST_ULTIMATE" => seen_ultimate = true,
            _ => {}
        }
    }

    if seen_never {
        Some(PgpKeyTrust::Never)
    } else if seen_ultimate {
        Some(PgpKeyTrust::Ultimate)
    } else if seen_full {
        Some(PgpKeyTrust::Full)
    } else if seen_marginal {
        Some(PgpKeyTrust::Marginal)
    } else if seen_undefined {
        Some(PgpKeyTrust::Undefined)
    } else {
        None
    }
}

/// 纯函数校验：`VALIDSIG` 指纹须命中本地可用密钥，且已知的 `From:` 邮箱须与可用 UID 一致（缺省 `From:` 失败关闭），
/// 不得为 `TRUST_NEVER`，且将 `TRUST_UNDEFINED`/未验证公钥明确区分为 `Untrusted`。
pub fn verify_validsig_against_keys(
    status_text: &str,
    keys: &[DiscoveredKey],
    from_email: Option<&str>,
) -> PgpSignatureState {
    let base = parse_decrypt_status(status_text);
    if !matches!(
        base,
        PgpSignatureState::Valid | PgpSignatureState::Untrusted
    ) {
        return base;
    }
    let Some(from) = from_email.map(str::trim).filter(|s| !s.is_empty()) else {
        return PgpSignatureState::Unknown;
    };
    let validsig_fps = extract_validsig_fingerprints(status_text);
    if validsig_fps.is_empty() {
        return PgpSignatureState::Unknown;
    }
    let matched_key = keys
        .iter()
        .find(|k| k.is_usable() && validsig_fps.iter().any(|fp| k.matches_fingerprint(fp)));
    let Some(key) = matched_key else {
        return PgpSignatureState::Unknown;
    };
    if !key.matches_email(from) {
        return PgpSignatureState::Unknown;
    }
    if base == PgpSignatureState::Untrusted {
        return PgpSignatureState::Untrusted;
    }
    match (parse_signature_trust(status_text), key.trust_level()) {
        (Some(PgpKeyTrust::Marginal | PgpKeyTrust::Full | PgpKeyTrust::Ultimate), _) => {
            PgpSignatureState::Valid
        }
        (Some(PgpKeyTrust::Undefined), _) => PgpSignatureState::Untrusted,
        (Some(PgpKeyTrust::Never), _) => PgpSignatureState::Unknown,
        (None, PgpKeyTrust::Marginal | PgpKeyTrust::Full | PgpKeyTrust::Ultimate) => {
            PgpSignatureState::Valid
        }
        (None, PgpKeyTrust::Undefined) => PgpSignatureState::Untrusted,
        (None, PgpKeyTrust::Never) => PgpSignatureState::Unknown,
    }
}

fn verify_signer_identity(
    engine: &GnupgEngine,
    status_text: &str,
    from_email: Option<&str>,
) -> PgpSignatureState {
    let base = parse_decrypt_status(status_text);
    if !matches!(
        base,
        PgpSignatureState::Valid | PgpSignatureState::Untrusted
    ) {
        return base;
    }
    let Ok(keys) = list_keys(engine) else {
        return PgpSignatureState::Unknown;
    };
    verify_validsig_against_keys(status_text, &keys, from_email)
}

fn verify_detached_signature_with_engine(
    engine: &GnupgEngine,
    signed_entity: &[u8],
    signature: &[u8],
    from_email: Option<&str>,
) -> Result<PgpSignatureState, String> {
    if signed_entity.len() > MAX_PGP_PAYLOAD_BYTES || signature.len() > MAX_PGP_STDERR_BYTES {
        return Err("签名载荷过大".to_string());
    }
    let temp_dir = gpg_temp_dir()?;
    let sig_path = temp_dir.join(format!("kitemail-gpg-{}.sig", random_hex(16)?));
    let (_sig_guard, mut sig_file) = TempGpgFile::create_new(sig_path.clone())?;
    {
        use std::io::Write;
        sig_file
            .write_all(signature)
            .map_err(|e| format!("写入签名临时文件失败: {e}"))?;
        sig_file
            .flush()
            .map_err(|e| format!("刷新签名临时文件失败: {e}"))?;
    }
    let sig_path_str = sig_path.to_string_lossy().into_owned();
    let canonical = canonicalize_crlf(signed_entity);
    let output = run_gpg(
        &engine.binary,
        &[
            "--batch",
            "--no-tty",
            "--status-fd",
            "2",
            "--verify",
            &sig_path_str,
            "-",
        ],
        Some(&canonical),
    )?;
    Ok(verify_signer_identity(engine, &output.stderr, from_email))
}

fn looks_like_mime_entity(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
    head.lines().take(8).any(|line| {
        let t = line.trim_start();
        t.starts_with("content-type:")
            || t.starts_with("mime-version:")
            || t.starts_with("content-transfer-encoding:")
    })
}

struct ParsedMimeEntity {
    text: Option<String>,
    html: Option<String>,
    clear_html: bool,
    attachments: Vec<crate::CachedAttachmentInput>,
}

fn extract_mime_attachments(
    parsed: &mail_parser::Message<'_>,
) -> Vec<crate::CachedAttachmentInput> {
    let mut attachments = Vec::new();
    for att in parsed.attachments() {
        let filename = att
            .attachment_name()
            .unwrap_or("attachment.bin")
            .to_string();
        let mime_type = att
            .content_type()
            .map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());
        attachments.push(crate::CachedAttachmentInput::downloaded(
            filename,
            mime_type,
            att.contents().to_vec(),
        ));
    }
    attachments
}

fn parse_mime_entity_body(bytes: &[u8]) -> Option<ParsedMimeEntity> {
    let parsed = mail_parser::MessageParser::default().parse(bytes)?;
    let html = parsed
        .body_html(0)
        .map(|h| crate::mime::resolve_cid_inline_images(&parsed, h.into_owned()));
    let attachments = extract_mime_attachments(&parsed);
    let text = parsed
        .body_text(0)
        .map(|t| t.into_owned())
        .or_else(|| {
            html.as_deref()
                .map(crate::imap_client::html_to_readable_text)
        })
        .or_else(|| (!attachments.is_empty()).then(|| "(此邮件无可读正文)".to_string()));
    if text.is_some() || html.is_some() || !attachments.is_empty() {
        let clear_html = html.is_none();
        Some(ParsedMimeEntity {
            text,
            html,
            clear_html,
            attachments,
        })
    } else {
        None
    }
}

fn parse_decrypted_body_content(
    engine: &GnupgEngine,
    raw_decrypted: &[u8],
    is_mime_part: bool,
    outer_sig: PgpSignatureState,
    from_email: Option<&str>,
) -> (
    Option<String>,
    Option<String>,
    bool,
    Option<Vec<crate::CachedAttachmentInput>>,
    PgpSignatureState,
) {
    let mut final_sig = outer_sig;
    let should_parse_mime = is_mime_part || looks_like_mime_entity(raw_decrypted);
    if !should_parse_mime {
        let text = String::from_utf8_lossy(raw_decrypted).into_owned();
        let attachments = is_mime_part.then(Vec::new);
        return (Some(text), None, true, attachments, final_sig);
    }

    let mut entity_bytes = raw_decrypted.to_vec();
    if let Some((signed_entity, sig_bytes)) = find_multipart_signed_payload(raw_decrypted) {
        if matches!(
            final_sig,
            PgpSignatureState::None | PgpSignatureState::Unknown
        ) {
            if let Ok(inner_sig) = verify_detached_signature_with_engine(
                engine,
                &signed_entity,
                &sig_bytes,
                from_email,
            ) {
                if inner_sig != PgpSignatureState::None {
                    final_sig = inner_sig;
                }
            }
        }
        entity_bytes = signed_entity;
    }

    if let Some(parsed) = parse_mime_entity_body(&entity_bytes) {
        return (
            parsed.text,
            parsed.html,
            parsed.clear_html,
            Some(parsed.attachments),
            final_sig,
        );
    }

    let fallback = String::from_utf8_lossy(raw_decrypted).into_owned();
    (Some(fallback), None, true, None, final_sig)
}

fn signed_status_summary(sig_state: PgpSignatureState) -> String {
    match sig_state {
        PgpSignatureState::Valid => "签名有效（OpenPGP）".to_string(),
        PgpSignatureState::Untrusted => "签名来自未验证公钥（OpenPGP 信任度未知）".to_string(),
        PgpSignatureState::Invalid => "签名无效（内容可能被篡改）".to_string(),
        PgpSignatureState::MissingKey => "缺少发件人公钥，无法验签".to_string(),
        PgpSignatureState::None => "未检测到数字签名".to_string(),
        PgpSignatureState::Unknown => "签名密钥不受信任或与发件人不匹配".to_string(),
    }
}

/// 解密 + 验签（阻塞调用，应放在 spawn_blocking 中执行）。
#[cfg_attr(not(test), allow(dead_code))]
fn process_inbound(
    payload: &PgpPayload,
    from_email: Option<&str>,
    decrypt_enabled: bool,
) -> InboundOutcome {
    process_inbound_with_passphrase(payload, from_email, decrypt_enabled, None)
}

/// 带瞬时口令的解密 + 验签（阻塞调用，应放在 spawn_blocking 中执行）。
fn process_inbound_with_passphrase(
    payload: &PgpPayload,
    from_email: Option<&str>,
    decrypt_enabled: bool,
    passphrase: Option<&str>,
) -> InboundOutcome {
    if let PgpPayload::Signed {
        signed_entity,
        signature,
    } = payload
    {
        if !decrypt_enabled {
            return InboundOutcome {
                plain_text: None,
                plain_html: None,
                clear_html: false,
                attachments: None,
                status: PgpInboundStatus {
                    encrypted: false,
                    signature: PgpSignatureState::Unknown,
                    summary: "检测到 OpenPGP 数字签名（收件自动解密/验签已关闭）".to_string(),
                    ok: false,
                    error_kind: None,
                },
            };
        }
        let engine = match detect_engine() {
            Ok(engine) => engine,
            Err(e) => {
                return InboundOutcome::undecryptable_with_kind(
                    false,
                    e,
                    Some(PgpErrorKind::EngineUnavailable),
                )
            }
        };
        let sig_state = match verify_detached_signature_with_engine(
            &engine,
            signed_entity,
            signature,
            from_email,
        ) {
            Ok(state) => state,
            Err(e) => return InboundOutcome::undecryptable(false, e),
        };
        let (plain_text, plain_html, clear_html, attachments) =
            match parse_mime_entity_body(signed_entity) {
                Some(parsed) => (
                    parsed.text,
                    parsed.html,
                    parsed.clear_html,
                    Some(parsed.attachments),
                ),
                None => (None, None, false, None),
            };
        let summary = signed_status_summary(sig_state);
        return InboundOutcome {
            plain_text,
            plain_html,
            clear_html,
            attachments,
            status: PgpInboundStatus {
                encrypted: false,
                signature: sig_state,
                summary,
                ok: sig_state == PgpSignatureState::Valid,
                error_kind: None,
            },
        };
    }

    if let PgpPayload::InlineSigned(text) = payload {
        if !decrypt_enabled {
            return InboundOutcome {
                plain_text: None,
                plain_html: None,
                clear_html: false,
                attachments: None,
                status: PgpInboundStatus {
                    encrypted: false,
                    signature: PgpSignatureState::Unknown,
                    summary: "检测到 OpenPGP 内联数字签名（收件自动解密/验签已关闭）".to_string(),
                    ok: false,
                    error_kind: None,
                },
            };
        }
        if text.len() > MAX_PGP_PAYLOAD_BYTES {
            return InboundOutcome::undecryptable(false, "载荷过大，已跳过验签".to_string());
        }
        let engine = match detect_engine() {
            Ok(engine) => engine,
            Err(e) => {
                return InboundOutcome::undecryptable_with_kind(
                    false,
                    e,
                    Some(PgpErrorKind::EngineUnavailable),
                )
            }
        };
        let output = match run_gpg(
            &engine.binary,
            &[
                "--batch",
                "--no-tty",
                "--status-fd",
                "2",
                "--max-output",
                MAX_PGP_OUTPUT_ARG,
                "--decrypt",
            ],
            Some(text.as_bytes()),
        ) {
            Ok(out) => out,
            Err(e) => return InboundOutcome::undecryptable(false, e),
        };
        let sig_state = verify_signer_identity(&engine, &output.stderr, from_email);
        let has_plain = !output.stdout.iter().all(|b| b.is_ascii_whitespace());
        let plain_text = has_plain.then(|| String::from_utf8_lossy(&output.stdout).into_owned());
        let summary = signed_status_summary(sig_state);
        return InboundOutcome {
            plain_text,
            plain_html: None,
            clear_html: has_plain,
            attachments: None,
            status: PgpInboundStatus {
                encrypted: false,
                signature: sig_state,
                summary,
                ok: sig_state == PgpSignatureState::Valid,
                error_kind: None,
            },
        };
    }

    let (ciphertext, is_mime_part) = match payload {
        PgpPayload::MimePart(bytes) => (bytes.as_slice(), true),
        PgpPayload::Inline(text) => (text.as_bytes(), false),
        PgpPayload::Signed { .. } | PgpPayload::InlineSigned(_) => unreachable!(),
    };

    if !decrypt_enabled {
        return InboundOutcome {
            plain_text: Some(
                "(该邮件包含 OpenPGP 加密内容；收件自动解密已在设置中关闭)".to_string(),
            ),
            plain_html: None,
            clear_html: true,
            attachments: None,
            status: PgpInboundStatus {
                encrypted: true,
                signature: PgpSignatureState::Unknown,
                summary: "检测到 OpenPGP 加密内容（收件自动解密已关闭）".to_string(),
                ok: false,
                error_kind: None,
            },
        };
    }

    let engine = match detect_engine() {
        Ok(engine) => engine,
        Err(e) => {
            return InboundOutcome::undecryptable_with_kind(
                true,
                e,
                Some(PgpErrorKind::EngineUnavailable),
            )
        }
    };

    if ciphertext.len() > MAX_PGP_PAYLOAD_BYTES {
        return InboundOutcome::undecryptable(true, "载荷过大，已跳过解密".to_string());
    }

    let output = match run_gpg_with_passphrase(
        &engine.binary,
        &[
            "--batch",
            "--no-tty",
            "--status-fd",
            "2",
            "--max-output",
            MAX_PGP_OUTPUT_ARG,
            "--decrypt",
        ],
        ciphertext,
        passphrase,
    ) {
        Ok(out) => out,
        Err(e) => return InboundOutcome::undecryptable(true, e),
    };

    let decryption_ok = is_decryption_successful(output.status.success(), &output.stderr);
    if !decryption_ok || output.stdout.iter().all(|b| b.is_ascii_whitespace()) {
        let kind = classify_gpg_error(&output.stderr);
        let summary = match kind {
            PgpErrorKind::PassphraseRequired => "私钥受口令保护，请输入口令解锁解密".to_string(),
            PgpErrorKind::BadPassphrase => "私钥口令错误，请重新输入".to_string(),
            _ => format!(
                "OpenPGP 内容未能处理：{}",
                gpg_error_hint(&output.stderr)
                    .unwrap_or_else(|| "gpg 解密失败或完整性校验未通过".to_string())
            ),
        };
        return InboundOutcome::with_error_summary(true, summary, Some(kind));
    }

    let outer_sig = verify_signer_identity(&engine, &output.stderr, from_email);
    let (plain_text, plain_html, clear_html, attachments, signature) =
        parse_decrypted_body_content(&engine, &output.stdout, is_mime_part, outer_sig, from_email);
    let summary = match signature {
        PgpSignatureState::Valid => "已解密 · 签名有效".to_string(),
        PgpSignatureState::Untrusted => "已解密 · 签名来自未验证公钥（信任度未知）".to_string(),
        PgpSignatureState::Invalid => "已解密 · 签名无效（内容可能被篡改）".to_string(),
        PgpSignatureState::MissingKey => "已解密 · 缺少发件人公钥，无法验签".to_string(),
        PgpSignatureState::None => "已解密（无数字签名）".to_string(),
        PgpSignatureState::Unknown => "已解密 · 签名密钥不受信任或状态未知".to_string(),
    };
    InboundOutcome {
        plain_text,
        plain_html,
        clear_html,
        attachments,
        status: PgpInboundStatus {
            encrypted: true,
            signature,
            summary,
            ok: true,
            error_kind: None,
        },
    }
}

fn is_decryption_successful(exit_success: bool, status_text: &str) -> bool {
    let mut has_decryption_okay = false;
    let mut has_decryption_failed = false;
    let mut has_badmdc = false;
    for line in status_text.lines() {
        let Some(rest) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        match rest.split_whitespace().next().unwrap_or_default() {
            "DECRYPTION_OKAY" => has_decryption_okay = true,
            "DECRYPTION_FAILED" => has_decryption_failed = true,
            "BADMDC" => has_badmdc = true,
            _ => {}
        }
    }
    (exit_success || has_decryption_okay) && !has_decryption_failed && !has_badmdc
}

/// 从 `--status-fd 2` 输出扫描全部 `[GNUPG:]` 状态行并得出验签结论（纯函数）。
/// 仅当存在 `GOODSIG` 与 `VALIDSIG` 且不存在任何 `BADSIG` / `ERRSIG` / `EXPSIG` / `EXPKEYSIG` / `REVKEYSIG` / `TRUST_NEVER` 时才通过密码学校验；
/// 若仅为 `TRUST_UNDEFINED`（未验证公钥）且无 `TRUST_MARGINAL`/`TRUST_FULLY`/`TRUST_ULTIMATE`，返回 `Untrusted` 以与受信任密钥区分。
pub fn parse_decrypt_status(status_text: &str) -> PgpSignatureState {
    let mut has_goodsig = false;
    let mut has_validsig = false;
    let mut has_invalid = false;
    let mut has_errsig = false;
    let mut has_no_pubkey = false;
    let mut has_trust_never = false;
    let mut has_trust_undefined = false;
    let mut has_trusted_level = false;

    for line in status_text.lines() {
        let Some(rest) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        match rest.split_whitespace().next().unwrap_or_default() {
            "GOODSIG" => has_goodsig = true,
            "VALIDSIG" => has_validsig = true,
            "BADSIG" | "EXPSIG" | "EXPKEYSIG" | "REVKEYSIG" => has_invalid = true,
            "ERRSIG" => has_errsig = true,
            "NO_PUBKEY" => has_no_pubkey = true,
            "TRUST_NEVER" => has_trust_never = true,
            "TRUST_UNDEFINED" => has_trust_undefined = true,
            "TRUST_MARGINAL" | "TRUST_FULLY" | "TRUST_ULTIMATE" => has_trusted_level = true,
            _ => {}
        }
    }

    if has_invalid {
        PgpSignatureState::Invalid
    } else if has_no_pubkey {
        PgpSignatureState::MissingKey
    } else if has_errsig || has_trust_never {
        PgpSignatureState::Unknown
    } else if has_goodsig && has_validsig {
        if has_trust_undefined && !has_trusted_level {
            PgpSignatureState::Untrusted
        } else {
            PgpSignatureState::Valid
        }
    } else if has_goodsig {
        PgpSignatureState::Unknown
    } else {
        PgpSignatureState::None
    }
}

/// 从 gpg stderr 提炼一句可读的失败原因。
fn gpg_error_hint(stderr: &str) -> Option<String> {
    for line in stderr.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with("gpg:") && !trimmed.contains("[GNUPG:]") {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// 在正文抓取结果上应用 OpenPGP 处理（async 封装，供抓取路径直接调用）。
pub async fn apply_inbound_async(
    body: &mut crate::FetchedMessageBody,
    raw_mime: Option<&[u8]>,
    decrypt_enabled: bool,
) {
    apply_inbound_with_sender_async(body, raw_mime, None, decrypt_enabled).await;
}

/// 在正文抓取结果上应用 OpenPGP 处理，支持提供外部回退发件人地址（如纯内联 PGP 缺少原始 MIME 时）。
pub async fn apply_inbound_with_sender_async(
    body: &mut crate::FetchedMessageBody,
    raw_mime: Option<&[u8]>,
    fallback_from: Option<&str>,
    decrypt_enabled: bool,
) {
    apply_inbound_with_sender_and_passphrase_async(
        body,
        raw_mime,
        fallback_from,
        decrypt_enabled,
        None,
    )
    .await;
}

/// 在正文抓取结果上应用 OpenPGP 处理，支持提供外部回退发件人地址及瞬时私钥口令。
pub async fn apply_inbound_with_sender_and_passphrase_async(
    body: &mut crate::FetchedMessageBody,
    raw_mime: Option<&[u8]>,
    fallback_from: Option<&str>,
    decrypt_enabled: bool,
    passphrase: Option<&str>,
) {
    let Some(payload) = detect_inbound_payload(&body.body_text, raw_mime) else {
        return;
    };
    let from_email = raw_mime
        .and_then(extract_from_email_from_raw_mime)
        .or_else(|| fallback_from.and_then(extract_email_address));
    let is_encrypted = !matches!(
        payload,
        PgpPayload::Signed { .. } | PgpPayload::InlineSigned(_)
    );
    let transient_pw = passphrase.map(|s| TransientPassphrase::new(s.to_string()));
    let outcome = tokio::task::spawn_blocking(move || {
        process_inbound_with_passphrase(
            &payload,
            from_email.as_deref(),
            decrypt_enabled,
            transient_pw.as_ref().map(TransientPassphrase::as_str),
        )
    })
    .await
    .unwrap_or_else(|e| {
        InboundOutcome::undecryptable(is_encrypted, format!("OpenPGP 处理任务异常: {e}"))
    });
    if let Some(text) = outcome.plain_text {
        body.body_text = text;
    }
    if outcome.plain_html.is_some() {
        body.body_html = outcome.plain_html;
    } else if outcome.clear_html {
        body.body_html = None;
    }
    if let Some(attachments) = outcome.attachments {
        body.attachments = attachments;
    }
    body.pgp_status = Some(outcome.status);
}

// ---------------------------------------------------------------------------
// 发件链路：策略决策 + PGP/MIME 封装
// ---------------------------------------------------------------------------

/// 发件加密策略（`openpgp_outbound_policy`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgpOutboundPolicy {
    Never,
    Auto,
    Require,
}

/// 解析设置里的策略字符串（纯函数）；未知值按 `Auto` 处理。
pub fn parse_outbound_policy(raw: &str) -> PgpOutboundPolicy {
    match raw.trim().to_ascii_lowercase().as_str() {
        "never" => PgpOutboundPolicy::Never,
        "require" => PgpOutboundPolicy::Require,
        _ => PgpOutboundPolicy::Auto,
    }
}

/// 单个收件人的密钥可用性。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundKeyStatus {
    pub email: String,
    pub key_found: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutboundAction {
    Plain,
    SignOnly,
    EncryptOnly,
    SignAndEncrypt,
}

/// 发信决策结果。`sendable == false` 时必须拦截发送（保留草稿）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundDecision {
    pub action: OutboundAction,
    pub detail: String,
    pub sendable: bool,
}

/// 发信决策（纯函数）：策略 + 引擎 + 密钥可用性 → 动作。
pub fn decide_outbound(
    policy: PgpOutboundPolicy,
    engine_available: bool,
    sign_fingerprint: Option<&str>,
    recipients: &[OutboundKeyStatus],
    want_sign: bool,
    want_encrypt: bool,
) -> OutboundDecision {
    let want_encrypt = want_encrypt || policy == PgpOutboundPolicy::Require;
    if policy == PgpOutboundPolicy::Never || (!want_encrypt && !want_sign) {
        return OutboundDecision {
            action: OutboundAction::Plain,
            detail: "OpenPGP 未启用，按明文发送".to_string(),
            sendable: true,
        };
    }

    let missing: Vec<&str> = recipients
        .iter()
        .filter(|r| !r.key_found)
        .map(|r| r.email.as_str())
        .collect();

    if want_encrypt {
        if !engine_available {
            return if policy == PgpOutboundPolicy::Require {
                OutboundDecision {
                    action: OutboundAction::Plain,
                    detail: "OpenPGP 引擎不可用，已按「必须加密」策略拦截发送".to_string(),
                    sendable: false,
                }
            } else {
                OutboundDecision {
                    action: OutboundAction::Plain,
                    detail: "OpenPGP 引擎不可用，按自动策略以明文发送".to_string(),
                    sendable: true,
                }
            };
        }
        if !missing.is_empty() {
            let list = missing.join(", ");
            return if policy == PgpOutboundPolicy::Require {
                OutboundDecision {
                    action: OutboundAction::Plain,
                    detail: format!("以下收件人缺少公钥，已按「必须加密」策略拦截发送: {list}"),
                    sendable: false,
                }
            } else if want_sign && sign_fingerprint.is_some() {
                OutboundDecision {
                    action: OutboundAction::SignOnly,
                    detail: format!("以下收件人缺少公钥，已跳过加密并改为仅签名发送: {list}"),
                    sendable: true,
                }
            } else {
                OutboundDecision {
                    action: OutboundAction::Plain,
                    detail: format!("以下收件人缺少公钥，按自动策略以明文发送: {list}"),
                    sendable: true,
                }
            };
        }
    }

    if want_encrypt {
        match (want_sign, sign_fingerprint.is_some()) {
            (true, true) => OutboundDecision {
                action: OutboundAction::SignAndEncrypt,
                detail: "签名 + 加密（PGP/MIME）".to_string(),
                sendable: true,
            },
            (true, false) => OutboundDecision {
                action: OutboundAction::EncryptOnly,
                detail: "加密（PGP/MIME）；缺少可用私钥，跳过签名".to_string(),
                sendable: true,
            },
            (false, _) => OutboundDecision {
                action: OutboundAction::EncryptOnly,
                detail: "加密（PGP/MIME）".to_string(),
                sendable: true,
            },
        }
    } else if sign_fingerprint.is_some() {
        OutboundDecision {
            action: OutboundAction::SignOnly,
            detail: "签名（PGP/MIME multipart/signed）".to_string(),
            sendable: true,
        }
    } else {
        OutboundDecision {
            action: OutboundAction::Plain,
            detail: "需要签名但没有可用的私钥，按明文发送".to_string(),
            sendable: true,
        }
    }
}

/// 发信准备结果：`Err` 表示必须拦截（缺密钥 / 引擎失败），保留可编辑草稿。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundPreparation {
    pub plan: Option<SealPlan>,
    pub note: Option<String>,
    /// 是否发生了策略降级（例如期望加密/签名但因缺钥、缺私钥或引擎不可用而跳过）。
    pub downgraded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealPlan {
    /// 加密收件人（邮箱；gpg 自行匹配密钥）。
    pub encrypt_to: Vec<String>,
    /// 签名私钥指纹（`None` 表示不签名）。
    pub sign_fingerprint: Option<String>,
}

/// 写信页逐封 OpenPGP 覆盖开关（`None` 沿用账号默认与全局策略）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundPgpOverride {
    pub sign: Option<bool>,
    pub encrypt: Option<bool>,
}

/// 解析单封邮件的最终发件意图 `(want_sign, want_encrypt, policy)`（纯函数）：
/// - 全局 `Never` → `(false, false, Never)`（强制禁用）；
/// - 全局 `Require` → `(override_opts.sign.unwrap_or(default_sign), true, Require)`（加密不可单封关闭）；
/// - 全局 `Auto` → `(override_opts.sign.unwrap_or(default_sign), override_opts.encrypt.unwrap_or(default_encrypt), Auto)`。
pub fn resolve_outbound_intent(
    prefs: &crate::config::AppPreferences,
    sender_email: &str,
    override_opts: OutboundPgpOverride,
) -> (bool, bool, PgpOutboundPolicy) {
    let policy = parse_outbound_policy(&prefs.openpgp_outbound_policy);
    if policy == PgpOutboundPolicy::Never {
        return (false, false, PgpOutboundPolicy::Never);
    }
    let sender_norm = sender_email.trim().to_ascii_lowercase();
    let default_sign = !sender_norm.is_empty()
        && prefs
            .pgp_keys
            .iter()
            .any(|k| k.sign_by_default && k.email.trim().to_ascii_lowercase() == sender_norm);
    let default_encrypt = !sender_norm.is_empty()
        && prefs
            .pgp_keys
            .iter()
            .any(|k| k.encrypt_by_default && k.email.trim().to_ascii_lowercase() == sender_norm);
    let want_sign = override_opts.sign.unwrap_or(default_sign);
    let want_encrypt = match policy {
        PgpOutboundPolicy::Never => unreachable!(),
        PgpOutboundPolicy::Require => true,
        PgpOutboundPolicy::Auto => override_opts.encrypt.unwrap_or(default_encrypt),
    };
    (want_sign, want_encrypt, policy)
}

/// 发信前置准备：按偏好 + 逐封覆盖 + 密钥环计算加密/签名计划（阻塞调用）。
pub fn plan_outbound_with_override(
    prefs: &crate::config::AppPreferences,
    sender_email: &str,
    recipients: &[String],
    override_opts: OutboundPgpOverride,
) -> Result<OutboundPreparation, String> {
    let (want_sign, want_encrypt, policy) =
        resolve_outbound_intent(prefs, sender_email, override_opts);
    if policy == PgpOutboundPolicy::Never || (!want_sign && !want_encrypt) {
        return Ok(OutboundPreparation {
            plan: None,
            note: None,
            downgraded: false,
        });
    }

    let engine = match detect_engine() {
        Ok(engine) => engine,
        Err(e) => {
            let decision = decide_outbound(policy, false, None, &[], want_sign, want_encrypt);
            if !decision.sendable {
                return Err(format!("OpenPGP 引擎不可用：{e}"));
            }
            return Ok(OutboundPreparation {
                plan: None,
                note: Some(decision.detail),
                downgraded: true,
            });
        }
    };
    let mut keys = list_keys(&engine).map_err(|e| format!("读取 OpenPGP 密钥环失败：{e}"))?;

    let mut recipient_fps: Vec<Option<String>> = recipients
        .iter()
        .map(|email| resolve_recipient_fingerprint(email, &keys))
        .collect();

    // 密钥发现开关：仅在开启时尝试 WKD / keyserver，失败静默。
    let lookup_needed = recipient_fps.iter().any(Option::is_none);
    if lookup_needed && (prefs.openpgp_wkd_lookup || prefs.openpgp_keyserver_lookup) {
        for (idx, email) in recipients.iter().enumerate() {
            if recipient_fps[idx].is_some() {
                continue;
            }
            let _ = lookup_recipient_key(
                &engine,
                email,
                prefs.openpgp_wkd_lookup,
                prefs.openpgp_keyserver_lookup,
            );
        }
        if let Ok(refreshed) = list_keys(&engine) {
            keys = refreshed;
        }
        for (idx, email) in recipients.iter().enumerate() {
            recipient_fps[idx] = resolve_recipient_fingerprint(email, &keys);
        }
    }

    let recipient_status: Vec<OutboundKeyStatus> = recipients
        .iter()
        .zip(recipient_fps.iter())
        .map(|(email, fp)| OutboundKeyStatus {
            email: email.clone(),
            key_found: fp.is_some(),
        })
        .collect();

    // 签名私钥：登记项指纹与真实密钥环核对通过（可用且含私钥）才可签名。
    let sign_fingerprint = resolve_sign_fingerprint(prefs, sender_email, &keys);

    let decision = decide_outbound(
        policy,
        true,
        sign_fingerprint.as_deref(),
        &recipient_status,
        want_sign,
        want_encrypt,
    );
    if !decision.sendable {
        return Err(decision.detail);
    }

    let mut encrypt_to: Vec<String> = recipient_fps.into_iter().flatten().collect();
    if matches!(
        decision.action,
        OutboundAction::EncryptOnly | OutboundAction::SignAndEncrypt
    ) {
        if let Some(self_fp) = resolve_sender_encrypt_fingerprint(prefs, sender_email, &keys) {
            if !encrypt_to.contains(&self_fp) {
                encrypt_to.push(self_fp);
            }
        }
    }

    Ok(build_outbound_preparation(
        decision,
        encrypt_to,
        sign_fingerprint,
        want_sign,
        want_encrypt,
    ))
}

/// 发信前置准备：按偏好 + 密钥环计算加密/签名计划（阻塞调用）。
pub fn plan_outbound(
    prefs: &crate::config::AppPreferences,
    sender_email: &str,
    recipients: &[String],
) -> Result<OutboundPreparation, String> {
    plan_outbound_with_override(
        prefs,
        sender_email,
        recipients,
        OutboundPgpOverride::default(),
    )
}

fn build_outbound_preparation(
    decision: OutboundDecision,
    encrypt_to: Vec<String>,
    sign_fingerprint: Option<String>,
    want_sign: bool,
    want_encrypt: bool,
) -> OutboundPreparation {
    let downgraded = (want_encrypt
        && !matches!(
            decision.action,
            OutboundAction::EncryptOnly | OutboundAction::SignAndEncrypt
        ))
        || (want_sign
            && !matches!(
                decision.action,
                OutboundAction::SignOnly | OutboundAction::SignAndEncrypt
            ));
    let plan = match decision.action {
        OutboundAction::Plain => None,
        OutboundAction::SignOnly => Some(SealPlan {
            encrypt_to: Vec::new(),
            sign_fingerprint,
        }),
        OutboundAction::EncryptOnly => Some(SealPlan {
            encrypt_to,
            sign_fingerprint: None,
        }),
        OutboundAction::SignAndEncrypt => Some(SealPlan {
            encrypt_to,
            sign_fingerprint,
        }),
    };
    let has_plan = plan.is_some();
    OutboundPreparation {
        plan,
        note: (has_plan || downgraded).then_some(decision.detail),
        downgraded,
    }
}

fn resolve_recipient_fingerprint(email: &str, keys: &[DiscoveredKey]) -> Option<String> {
    keys.iter()
        .find(|k| {
            k.is_usable()
                && k.can_encrypt
                && k.matches_email(email)
                && is_full_fingerprint(&k.fingerprint)
        })
        .map(|k| k.fingerprint.clone())
}

fn resolve_sender_encrypt_fingerprint(
    prefs: &crate::config::AppPreferences,
    sender_email: &str,
    keys: &[DiscoveredKey],
) -> Option<String> {
    let sender_norm = sender_email.trim().to_ascii_lowercase();
    if sender_norm.is_empty() {
        return None;
    }
    for entry in &prefs.pgp_keys {
        if entry.email.trim().to_ascii_lowercase() != sender_norm {
            continue;
        }
        let fp = normalize_fingerprint(&entry.fingerprint);
        if is_full_fingerprint(&fp)
            && keys
                .iter()
                .any(|k| k.is_usable() && k.can_encrypt && k.fingerprint == fp)
        {
            return Some(fp);
        }
    }
    keys.iter()
        .find(|k| {
            k.is_usable()
                && k.can_encrypt
                && k.matches_email(sender_email)
                && is_full_fingerprint(&k.fingerprint)
        })
        .map(|k| k.fingerprint.clone())
}

fn resolve_sign_fingerprint(
    prefs: &crate::config::AppPreferences,
    sender_email: &str,
    keys: &[DiscoveredKey],
) -> Option<String> {
    let sender_norm = sender_email.trim().to_ascii_lowercase();
    // 先按登记项（优先默认签名项，其次本邮箱其它可用登记项）：邮箱匹配 + 指纹在密钥环中真实存在、可用、含私钥且具备签名能力。
    for require_default in [true, false] {
        for entry in &prefs.pgp_keys {
            if require_default && !entry.sign_by_default {
                continue;
            }
            if entry.email.trim().to_ascii_lowercase() != sender_norm {
                continue;
            }
            let fp = normalize_fingerprint(&entry.fingerprint);
            if let Some(k) = keys.iter().find(|k| {
                k.is_usable()
                    && k.has_secret
                    && k.can_sign
                    && is_full_fingerprint(&k.fingerprint)
                    && k.fingerprint == fp
            }) {
                return Some(k.fingerprint.clone());
            }
        }
    }
    // 兜底：密钥环里直接绑定发件人邮箱、可用、含私钥且具备签名能力的密钥。
    keys.iter()
        .find(|k| {
            k.is_usable()
                && k.has_secret
                && k.can_sign
                && is_full_fingerprint(&k.fingerprint)
                && k.matches_email(sender_email)
        })
        .map(|k| k.fingerprint.clone())
}

// ---------------------------------------------------------------------------
// MIME 封装（纯函数 + gpg 调用）
// ---------------------------------------------------------------------------

/// 拆分原始 MIME：外层信头（去掉实体头后）+ 原始实体（实体自身 Content-Type /
/// MIME-Version 等头 + 正文；RFC 3156 加密/签名的对象正是这个实体）。
pub(crate) struct MimeSplit {
    pub headers: String,
    pub entity: Vec<u8>,
}

/// 拆分原始 MIME（纯函数）。找不到信头/正文分隔行时返回 `Err`。
pub(crate) fn split_mime_parts(raw: &[u8]) -> Result<MimeSplit, String> {
    let sep_crlf: &[u8] = b"\r\n\r\n";
    let sep_lf: &[u8] = b"\n\n";
    let pos_crlf = raw.windows(sep_crlf.len()).position(|w| w == sep_crlf);
    let pos_lf = raw.windows(sep_lf.len()).position(|w| w == sep_lf);
    let (pos, sep_len) = match (pos_crlf, pos_lf) {
        (Some(a), Some(b)) => {
            if a <= b {
                (a, sep_crlf.len())
            } else {
                (b, sep_lf.len())
            }
        }
        (Some(a), None) => (a, sep_crlf.len()),
        (None, Some(b)) => (b, sep_lf.len()),
        (None, None) => return Err("MIME 内容缺少信头与正文的分隔行".to_string()),
    };
    let header_block = String::from_utf8_lossy(&raw[..pos]).into_owned();
    let body = raw[pos + sep_len..].to_vec();
    if body.is_empty() {
        return Err("MIME 正文为空，无法进行 OpenPGP 封装".to_string());
    }

    // 把 Content-Type / Content-Transfer-Encoding / Content-Disposition / Content-Description /
    // Content-ID / MIME-Version（含折叠续行）归入实体头；其余信头（From / To / Subject ...）留在外层。
    let mut outer = String::new();
    let mut entity_head = String::new();
    let mut in_entity = false;
    for line in header_block.split('\n') {
        let line = line.trim_end_matches('\r');
        let is_continuation = line.starts_with(' ') || line.starts_with('\t');
        if !is_continuation {
            in_entity = match line.find(':') {
                Some(colon) => {
                    let name = line[..colon].trim().to_ascii_lowercase();
                    matches!(
                        name.as_str(),
                        "content-type"
                            | "content-transfer-encoding"
                            | "content-disposition"
                            | "content-description"
                            | "content-id"
                            | "mime-version"
                    )
                }
                None => false,
            };
        }
        if in_entity {
            entity_head.push_str(line);
            entity_head.push_str("\r\n");
        } else {
            outer.push_str(line);
            outer.push_str("\r\n");
        }
    }

    let mut entity = entity_head.into_bytes();
    entity.extend_from_slice(b"\r\n");
    entity.extend_from_slice(&body);
    Ok(MimeSplit {
        headers: outer,
        entity,
    })
}

fn generate_boundary(prefix: &str) -> Result<String, String> {
    Ok(format!("{prefix}-{}", random_hex(12)?))
}

/// 生成 RFC 3156 `multipart/encrypted` 信体（纯函数）。
pub(crate) fn build_encrypted_body(armored: &str, boundary: &str) -> String {
    format!(
        "--{b}\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n--{b}\r\nContent-Type: application/octet-stream\r\n\r\n{armored}\r\n--{b}--\r\n",
        b = boundary,
        armored = armored.trim_end_matches(['\r', '\n'])
    )
}

/// 生成 RFC 3156 `multipart/signed` 信体（纯函数，纯字节拼接不破坏非 UTF-8 载荷；保留已签名实体尾部换行）。
pub(crate) fn build_signed_body(entity: &[u8], signature: &str, boundary: &str) -> Vec<u8> {
    let sig = signature.trim_end_matches(['\r', '\n']);
    let mut out = Vec::with_capacity(entity.len() + sig.len() + boundary.len() * 3 + 96);
    out.extend_from_slice(b"--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(entity);
    out.extend_from_slice(b"\r\n--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"\r\nContent-Type: application/pgp-signature\r\n\r\n");
    out.extend_from_slice(sig.as_bytes());
    out.extend_from_slice(b"\r\n--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"--\r\n");
    out
}

/// 用新的 multipart 信体替换原 MIME 的信体，并重写 Content-Type 头（纯函数）。
/// `headers` 是 [`split_mime_parts`] 剥离实体头之后的外层信头。
pub(crate) fn reassemble_mime(headers: &str, new_content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(headers.trim_end_matches(['\r', '\n']).as_bytes());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(b"MIME-Version: 1.0\r\n");
    out.extend_from_slice(new_content_type.as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(body);
    out
}

/// 换行统一为 CRLF（RFC 3156 签名要求；纯字节处理不破坏非 UTF-8 邮件）。
pub(crate) fn canonicalize_crlf(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + 16);
    let mut i = 0usize;
    while i < input.len() {
        if input[i] == b'\r' {
            out.push(b'\r');
            out.push(b'\n');
            if i + 1 < input.len() && input[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
        } else if input[i] == b'\n' {
            out.push(b'\r');
            out.push(b'\n');
            i += 1;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    out
}

fn build_gpg_encrypt_args(plan: &SealPlan, armor: bool) -> Result<Vec<String>, String> {
    if plan.encrypt_to.is_empty() {
        return Err("加密计划缺少收件人公钥指纹".to_string());
    }
    let mut args: Vec<String> = vec![
        "--batch".into(),
        "--no-tty".into(),
        "--status-fd".into(),
        "2".into(),
        "--pinentry-mode".into(),
        "loopback".into(),
    ];
    if armor {
        args.push("--armor".into());
    }
    args.push("--trust-model".into());
    args.push("always".into());
    for recipient in &plan.encrypt_to {
        if !is_full_fingerprint(recipient) {
            return Err("加密收件人密钥必须为完整的 40 位十六进制指纹".to_string());
        }
        args.push("--recipient".into());
        args.push(recipient.clone());
    }
    if let Some(fp) = plan.sign_fingerprint.as_deref() {
        if !is_full_fingerprint(fp) {
            return Err("签名私钥指纹必须是完整的 40 位十六进制指纹".to_string());
        }
        args.push("--digest-algo".into());
        args.push("SHA256".into());
        args.push("--sign".into());
        args.push("--local-user".into());
        args.push(fp.to_string());
    }
    args.push("--encrypt".into());
    Ok(args)
}

fn format_gpg_seal_error(op_label: &str, stderr: &str) -> String {
    match classify_gpg_error(stderr) {
        PgpErrorKind::BadPassphrase => "OpenPGP 私钥口令错误，请重试".to_string(),
        PgpErrorKind::PassphraseRequired => {
            format!("需要私钥口令才能完成 OpenPGP {op_label}")
        }
        _ => format!(
            "gpg {op_label}失败：{}",
            gpg_error_hint(stderr).unwrap_or_else(|| "子进程返回非零状态".to_string())
        ),
    }
}

/// 生成纯文本内联 OpenPGP 载荷（加密输出 `-----BEGIN PGP MESSAGE-----`；仅签名输出 clearsigned 块），
/// 供无法透传顶层 `multipart/encrypted` 的通道（如 Microsoft Graph）使用。
pub fn seal_inline_text(plain_text: &str, plan: &SealPlan) -> Result<String, String> {
    seal_inline_text_with_passphrase(plain_text, plan, None)
}

/// 带瞬时私钥口令的内联 OpenPGP 封装。
pub fn seal_inline_text_with_passphrase(
    plain_text: &str,
    plan: &SealPlan,
    passphrase: Option<&str>,
) -> Result<String, String> {
    let engine = detect_engine()?;
    if plan.encrypt_to.is_empty() {
        let Some(fp) = plan.sign_fingerprint.as_deref() else {
            return Err("签名计划缺少私钥指纹".to_string());
        };
        if !is_full_fingerprint(fp) {
            return Err("签名私钥指纹必须是完整的 40 位十六进制指纹".to_string());
        }
        let output = run_gpg_with_passphrase(
            &engine.binary,
            &[
                "--batch",
                "--no-tty",
                "--status-fd",
                "2",
                "--pinentry-mode",
                "loopback",
                "--digest-algo",
                "SHA256",
                "--local-user",
                fp,
                "--clearsign",
            ],
            plain_text.as_bytes(),
            passphrase,
        )
        .map_err(|e| format!("gpg 签名失败：{e}"))?;
        if !output.status.success() {
            return Err(format_gpg_seal_error("签名", &output.stderr));
        }
        let signed = output.stdout_string();
        if !signed.contains(CLEARSIGN_BEGIN) || !signed.contains(SIG_BEGIN) {
            return Err("gpg 未返回内联签名块".to_string());
        }
        Ok(signed)
    } else {
        let args = build_gpg_encrypt_args(plan, true)?;
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let sign_pw = plan.sign_fingerprint.as_ref().and(passphrase);
        let output =
            run_gpg_with_passphrase(&engine.binary, &arg_refs, plain_text.as_bytes(), sign_pw)
                .map_err(|e| format!("gpg 加密失败：{e}"))?;
        if !output.status.success() {
            let label = if plan.sign_fingerprint.is_some() {
                "签名"
            } else {
                "加密"
            };
            return Err(format_gpg_seal_error(label, &output.stderr));
        }
        let armored = output.stdout_string();
        if !armored.contains(ARMOR_BEGIN) {
            return Err("gpg 未返回加密块".to_string());
        }
        Ok(armored)
    }
}

/// 按加密/签名计划把单个附件原始字节加密为二进制 OpenPGP 载荷（用于 Graph 内联加密附件外发）。
pub fn encrypt_bytes_for_plan(plain_bytes: &[u8], plan: &SealPlan) -> Result<Vec<u8>, String> {
    encrypt_bytes_for_plan_with_passphrase(plain_bytes, plan, None)
}

/// 带瞬时私钥口令的附件字节加密。
pub fn encrypt_bytes_for_plan_with_passphrase(
    plain_bytes: &[u8],
    plan: &SealPlan,
    passphrase: Option<&str>,
) -> Result<Vec<u8>, String> {
    let engine = detect_engine()?;
    let args = build_gpg_encrypt_args(plan, false)?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let sign_pw = plan.sign_fingerprint.as_ref().and(passphrase);
    let output = run_gpg_with_passphrase(&engine.binary, &arg_refs, plain_bytes, sign_pw)
        .map_err(|e| format!("gpg 加密附件失败：{e}"))?;
    if !output.status.success() {
        let label = if plan.sign_fingerprint.is_some() {
            "签名"
        } else {
            "加密附件"
        };
        return Err(format_gpg_seal_error(label, &output.stderr));
    }
    if output.stdout.is_empty() {
        return Err("gpg 未返回加密附件内容".to_string());
    }
    Ok(output.stdout)
}

/// 对整封 MIME 应用签名 / 加密（阻塞调用）。
pub fn seal_message(raw: Vec<u8>, plan: &SealPlan) -> Result<Vec<u8>, String> {
    seal_message_with_passphrase(raw, plan, None)
}

/// 带瞬时私钥口令对整封 MIME 应用签名 / 加密（阻塞调用）。
pub fn seal_message_with_passphrase(
    raw: Vec<u8>,
    plan: &SealPlan,
    passphrase: Option<&str>,
) -> Result<Vec<u8>, String> {
    let engine = detect_engine()?;
    let parts = split_mime_parts(&raw)?;
    let headers = parts.headers.as_str();
    let entity = parts.entity;

    if plan.encrypt_to.is_empty() {
        // 仅签名：multipart/signed，第一段为规范化的原始实体。
        let Some(fp) = plan.sign_fingerprint.as_deref() else {
            return Err("签名计划缺少私钥指纹".to_string());
        };
        if !is_full_fingerprint(fp) {
            return Err("签名私钥指纹必须是完整的 40 位十六进制指纹".to_string());
        }
        let canonical = canonicalize_crlf(&entity);
        let output = run_gpg_with_passphrase(
            &engine.binary,
            &[
                "--batch",
                "--no-tty",
                "--status-fd",
                "2",
                "--pinentry-mode",
                "loopback",
                "--armor",
                "--digest-algo",
                "SHA256",
                "--local-user",
                fp,
                "--detach-sign",
            ],
            &canonical,
            passphrase,
        )
        .map_err(|e| format!("gpg 签名失败：{e}"))?;
        if !output.status.success() {
            return Err(format_gpg_seal_error("签名", &output.stderr));
        }
        let signature = output.stdout_string();
        if !signature.contains("-----BEGIN PGP SIGNATURE-----") {
            return Err("gpg 未返回签名块".to_string());
        }
        let boundary = generate_boundary("kitemail-pgp-signed")?;
        let body = build_signed_body(&canonical, &signature, &boundary);
        Ok(reassemble_mime(
            headers,
            &format!(
                "Content-Type: multipart/signed; protocol=\"application/pgp-signature\"; micalg=pgp-sha256; boundary=\"{boundary}\""
            ),
            &body,
        ))
    } else {
        // 加密（可选加签）：整个原始实体（含其头部）作为密文。
        let args = build_gpg_encrypt_args(plan, true)?;
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let sign_pw = plan.sign_fingerprint.as_ref().and(passphrase);
        let output = run_gpg_with_passphrase(&engine.binary, &arg_refs, &entity, sign_pw)
            .map_err(|e| format!("gpg 加密失败：{e}"))?;
        if !output.status.success() {
            let label = if plan.sign_fingerprint.is_some() {
                "签名"
            } else {
                "加密"
            };
            return Err(format_gpg_seal_error(label, &output.stderr));
        }
        let armored = output.stdout_string();
        if !armored.contains("-----BEGIN PGP MESSAGE-----") {
            return Err("gpg 未返回加密块".to_string());
        }
        let boundary = generate_boundary("kitemail-pgp")?;
        let body = build_encrypted_body(&armored, &boundary);
        Ok(reassemble_mime(
            headers,
            &format!(
                "Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"{boundary}\""
            ),
            body.as_bytes(),
        ))
    }
}

// ---------------------------------------------------------------------------
// 单测
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_from_gpg_output() {
        assert_eq!(
            parse_gpg_version("gpg (GnuPG) 2.4.5"),
            Some("2.4.5".to_string())
        );
        assert_eq!(parse_gpg_version("gpg (GnuPG/MacGPG2) 2.2.0"), None);
        assert_eq!(parse_gpg_version("not gpg"), None);
    }

    #[test]
    fn colon_listing_extracts_keys_and_emails() {
        let sample = "pub:u:2048:1:ABCDEF01:1600000000:::u:::scESC:\n\
                      fpr:::::::::ABCDEF0123456789ABCDEF0123456789ABCDEF01:\n\
                      uid:u::::::::Alice <alice@example.com>:\n\
                      sub:u:2048:1:ABCDEF02:1600000000:::::e:\n\
                      fpr:::::::::ABCDEF0123456789ABCDEF0123456789ABCDEF02:\n\
                      sec:u:2048:1:12345678:1600000000:::u:::sc:\n\
                      fpr:::::::::1234567890ABCDEF1234567890ABCDEF12345678:\n\
                      uid:u::::::::Bob <bob@example.com>:\n";
        let keys = parse_colon_key_listing(sample);
        assert_eq!(keys.len(), 2);
        assert_eq!(
            keys[0].fingerprint, "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
            "子钥的 fpr 不应覆盖主钥指纹"
        );
        assert!(keys[0].emails.contains(&"alice@example.com".to_string()));
        assert!(!keys[0].has_secret);
        assert!(keys[1].has_secret);
        assert!(keys[1].matches_email("BOB@example.com"));
        assert!(!keys[1].matches_email("carol@example.com"));
    }

    #[test]
    fn colon_listing_skips_empty_and_trailing_lines() {
        assert!(parse_colon_key_listing("").is_empty());
        assert!(parse_colon_key_listing("tru:o:0:1700000000::::::::::1:").is_empty());
        let keys = parse_colon_key_listing("pub:-:::::::::::\n\n");
        assert_eq!(keys.len(), 1);
        assert!(keys[0].fingerprint.is_empty(), "缺指纹时仅占位，不算错误");
    }

    #[test]
    fn email_extraction_handles_name_and_bare_address() {
        assert_eq!(
            extract_email_from_uid("Alice Example <ALICE@Example.com>"),
            Some("ALICE@Example.com".to_string())
        );
        assert_eq!(
            extract_email_address("Bob <bob@corp.example>"),
            Some("bob@corp.example".to_string())
        );
        assert_eq!(extract_email_address("   "), None);
        assert_eq!(
            extract_email_address("bare@example.com"),
            Some("bare@example.com".to_string())
        );
    }

    #[test]
    fn fingerprint_normalization_strips_separators() {
        assert_eq!(
            normalize_fingerprint("abcd ef01-2345 6789"),
            "ABCDEF0123456789".to_string()
        );
        assert_eq!(normalize_fingerprint("zz-1234abcd"), "1234ABCD".to_string());
    }

    #[test]
    fn armor_extraction_finds_block() {
        let text = "hello\n-----BEGIN PGP MESSAGE-----\nabc\n-----END PGP MESSAGE-----\nbye";
        assert_eq!(
            extract_armor(text),
            Some("-----BEGIN PGP MESSAGE-----\nabc\n-----END PGP MESSAGE-----".to_string())
        );
        assert_eq!(extract_armor("no armor here"), None);
    }

    #[test]
    fn decrypt_status_parsing_covers_good_bad_and_missing() {
        let good = "[GNUPG:] ENC_TO ABCD 1 0\n[GNUPG:] GOODSIG ABC1 Alice\n[GNUPG:] VALIDSIG ABC1 2026-01-01 1700000000\n";
        assert_eq!(parse_decrypt_status(good), PgpSignatureState::Valid);
        // 仅 GOODSIG 没有 VALIDSIG、或只有 TRUST_UNDEFINED 均不得判 Valid。
        assert_eq!(
            parse_decrypt_status("[GNUPG:] GOODSIG ABC1 Alice\n"),
            PgpSignatureState::Unknown
        );
        assert_eq!(
            parse_decrypt_status("[GNUPG:] TRUST_UNDEFINED 0 pgp\n"),
            PgpSignatureState::None
        );
        let bad = "[GNUPG:] BADSIG ABC1 Alice\n";
        assert_eq!(parse_decrypt_status(bad), PgpSignatureState::Invalid);
        // 必须扫描全部行：前面 GOODSIG+VALIDSIG 后面有 BADSIG/EXPSIG/EXPKEYSIG/REVKEYSIG 仍判 Invalid。
        for bad_kw in ["BADSIG", "EXPSIG", "EXPKEYSIG", "REVKEYSIG"] {
            let mixed = format!(
                "[GNUPG:] GOODSIG ABC1 Alice\n[GNUPG:] VALIDSIG ABC1 2026-01-01 1700000000\n[GNUPG:] {bad_kw} ABC2 Bob\n"
            );
            assert_eq!(parse_decrypt_status(&mixed), PgpSignatureState::Invalid);
        }
        let missing = "[GNUPG:] ERRSIG ABC1 1 8 00 1700000000 9\n[GNUPG:] NO_PUBKEY ABC1\n";
        assert_eq!(parse_decrypt_status(missing), PgpSignatureState::MissingKey);
        assert_eq!(
            parse_decrypt_status("[GNUPG:] DECRYPTION_OKAY\n"),
            PgpSignatureState::None
        );

        assert!(is_decryption_successful(true, "[GNUPG:] DECRYPTION_OKAY\n"));
        assert!(is_decryption_successful(
            false,
            "[GNUPG:] DECRYPTION_OKAY\n[GNUPG:] NO_PUBKEY ABC1\n"
        ));
        assert!(!is_decryption_successful(
            true,
            "[GNUPG:] DECRYPTION_OKAY\n[GNUPG:] BADMDC\n"
        ));
        assert!(!is_decryption_successful(
            false,
            "[GNUPG:] DECRYPTION_FAILED\n"
        ));
    }

    fn recipients(found: &[(&str, bool)]) -> Vec<OutboundKeyStatus> {
        found
            .iter()
            .map(|(email, ok)| OutboundKeyStatus {
                email: (*email).to_string(),
                key_found: *ok,
            })
            .collect()
    }

    #[test]
    fn policy_never_always_sends_plain() {
        let d = decide_outbound(
            PgpOutboundPolicy::Never,
            true,
            Some("ABC"),
            &recipients(&[("a@x", false)]),
            true,
            true,
        );
        assert_eq!(d.action, OutboundAction::Plain);
        assert!(d.sendable);
    }

    #[test]
    fn policy_auto_falls_back_to_plain_when_recipient_key_missing() {
        let d = decide_outbound(
            PgpOutboundPolicy::Auto,
            true,
            Some("ABC"),
            &recipients(&[("a@x", true), ("b@x", false)]),
            false,
            true,
        );
        assert_eq!(d.action, OutboundAction::Plain);
        assert!(d.sendable);
        assert!(d.detail.contains("b@x"), "应指出缺钥的收件人: {}", d.detail);
    }

    #[test]
    fn policy_require_blocks_when_recipient_key_missing() {
        let d = decide_outbound(
            PgpOutboundPolicy::Require,
            true,
            Some("ABC"),
            &recipients(&[("a@x", true), ("b@x", false)]),
            false,
            true,
        );
        assert!(!d.sendable, "必须加密策略下缺钥应拦截");
        assert!(d.detail.contains("b@x"));
    }

    #[test]
    fn policy_require_blocks_when_engine_unavailable() {
        let d = decide_outbound(
            PgpOutboundPolicy::Require,
            false,
            Some("ABC"),
            &recipients(&[("a@x", true)]),
            false,
            true,
        );
        assert!(!d.sendable);
    }

    #[test]
    fn policy_auto_falls_back_to_plain_when_engine_unavailable() {
        let d = decide_outbound(
            PgpOutboundPolicy::Auto,
            false,
            Some("ABC"),
            &recipients(&[("a@x", true)]),
            false,
            true,
        );
        assert_eq!(d.action, OutboundAction::Plain);
        assert!(d.sendable);
    }

    #[test]
    fn sign_and_encrypt_combo_uses_secret_key() {
        let d = decide_outbound(
            PgpOutboundPolicy::Auto,
            true,
            Some("ABC"),
            &recipients(&[("a@x", true)]),
            true,
            true,
        );
        assert_eq!(d.action, OutboundAction::SignAndEncrypt);
        assert!(d.sendable);
    }

    #[test]
    fn encrypt_without_secret_key_skips_signature() {
        let d = decide_outbound(
            PgpOutboundPolicy::Auto,
            true,
            None,
            &recipients(&[("a@x", true)]),
            true,
            true,
        );
        assert_eq!(d.action, OutboundAction::EncryptOnly);
        assert!(d.sendable);
    }

    #[test]
    fn sign_only_requires_secret_key() {
        let d = decide_outbound(
            PgpOutboundPolicy::Auto,
            true,
            None,
            &recipients(&[("a@x", true)]),
            true,
            false,
        );
        assert_eq!(d.action, OutboundAction::Plain);
        assert!(d.sendable);
        let d2 = decide_outbound(
            PgpOutboundPolicy::Auto,
            true,
            Some("ABC"),
            &recipients(&[("a@x", true)]),
            true,
            false,
        );
        assert_eq!(d2.action, OutboundAction::SignOnly);
    }

    #[test]
    fn policy_string_parsing() {
        assert_eq!(parse_outbound_policy("never"), PgpOutboundPolicy::Never);
        assert_eq!(
            parse_outbound_policy(" Require "),
            PgpOutboundPolicy::Require
        );
        assert_eq!(parse_outbound_policy("auto"), PgpOutboundPolicy::Auto);
        assert_eq!(parse_outbound_policy("bogus"), PgpOutboundPolicy::Auto);
    }

    #[test]
    fn mime_splitting_separates_entity_headers() {
        let raw = b"From: me@example.com\r\nSubject: t\r\nContent-Type: text/plain;\r\n charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\nMIME-Version: 1.0\r\n\r\nhello\r\nworld";
        let parts = split_mime_parts(raw).expect("split");
        let headers = &parts.headers;
        assert!(headers.contains("Subject: t"));
        assert!(headers.contains("From: me@example.com"));
        assert!(!headers.contains("text/plain"), "实体头应从外层信头剥离");
        assert!(!headers.contains("charset=utf-8"), "折叠续行应一并剥离");
        let entity_text = String::from_utf8_lossy(&parts.entity).to_string();
        assert!(entity_text.starts_with("Content-Type: text/plain;\r\n charset=utf-8"));
        assert!(entity_text.contains("MIME-Version: 1.0"));
        assert!(entity_text.ends_with("hello\r\nworld"));
        assert!(split_mime_parts(b"no separator here").is_err());
    }

    #[test]
    fn encrypted_body_and_reassembly_shape() {
        let raw = b"From: me@example.com\r\nContent-Type: text/plain\r\n\r\nsecret";
        let parts = split_mime_parts(raw).expect("split");
        let headers = parts.headers.as_str();
        let boundary = generate_boundary("kitemail-pgp").unwrap();
        let boundary2 = generate_boundary("kitemail-pgp").unwrap();
        assert_ne!(boundary, boundary2);
        let body = build_encrypted_body(
            "-----BEGIN PGP MESSAGE-----\nXYZ\n-----END PGP MESSAGE-----",
            &boundary,
        );
        assert!(body.contains("application/pgp-encrypted"));
        assert!(body.contains("Version: 1"));
        let out = reassemble_mime(
            headers,
            &format!("Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"{boundary}\""),
            body.as_bytes(),
        );
        let text = String::from_utf8_lossy(&out).to_string();
        assert!(text.contains("From: me@example.com"));
        assert!(text.contains("MIME-Version: 1.0"));
        assert!(
            !text.contains("Content-Type: text/plain\r\n"),
            "旧 Content-Type 应被替换"
        );
        assert!(text.contains("multipart/encrypted"));
        assert!(
            text.starts_with("From: me@example.com\r\n"),
            "信头块应完整保留: {text}"
        );
    }

    #[test]
    fn signed_body_includes_entity_and_signature() {
        let body = build_signed_body(
            b"Content-Type: text/plain\r\n\r\nhi",
            "-----BEGIN PGP SIGNATURE-----\nS\n-----END PGP SIGNATURE-----",
            "kitemail-pgp-signed-test",
        );
        let body_text = String::from_utf8_lossy(&body);
        assert!(body_text.contains("application/pgp-signature"));
        assert!(body_text.contains("BEGIN PGP SIGNATURE"));
        assert!(body_text.contains("Content-Type: text/plain"));
    }

    #[test]
    fn canonicalization_uses_crlf_only() {
        assert_eq!(canonicalize_crlf(b"a\r\nb\nc"), b"a\r\nb\r\nc".to_vec());
    }

    #[test]
    fn recipient_email_validation_blocks_flag_injection_and_garbage() {
        assert!(is_valid_recipient_email("alice@example.com"));
        assert!(!is_valid_recipient_email("--output=/tmp/x@a.com"));
        assert!(!is_valid_recipient_email("-v@a.com"));
        assert!(!is_valid_recipient_email("alice @example.com"));
        assert!(!is_valid_recipient_email("alice@example.com\n--foo"));
        assert!(!is_valid_recipient_email("not-an-email"));
    }

    #[test]
    fn mime_pgp_detection_respects_structure_and_ignores_quoted_armor() {
        let quoted_normal_mail = concat!(
            "From: a@example.com\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Please check this example:\r\n",
            "-----BEGIN PGP MESSAGE-----\r\n",
            "fake\r\n",
            "-----END PGP MESSAGE-----\r\n"
        );
        assert!(detect_mime_pgp_payload(quoted_normal_mail.as_bytes()).is_none());

        let pure_inline = concat!(
            "From: a@example.com\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "-----BEGIN PGP MESSAGE-----\r\ncipher\r\n-----END PGP MESSAGE-----\r\n"
        );
        assert!(detect_mime_pgp_payload(pure_inline.as_bytes()).is_some());

        let pgp_mime = concat!(
            "From: a@example.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"bnd\"\r\n\r\n",
            "--bnd\r\n",
            "Content-Type: application/pgp-encrypted\r\n\r\n",
            "Version: 1\r\n",
            "--bnd\r\n",
            "Content-Type: application/octet-stream\r\n\r\n",
            "-----BEGIN PGP MESSAGE-----\r\ncipher\r\n-----END PGP MESSAGE-----\r\n",
            "--bnd--\r\n"
        );
        let detected = detect_mime_pgp_payload(pgp_mime.as_bytes()).expect("应识别 PGP/MIME");
        assert!(String::from_utf8_lossy(&detected).contains("cipher"));
    }

    #[test]
    fn unusable_keys_filtered_and_signed_body_preserves_trailing_crlf() {
        let listing = "pub:e:2048:1:1111:1600000000::::::e:\n\
                       fpr:::::::::AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:\n\
                       uid:e::::::::Expired <exp@example.com>:\n\
                       pub:r:2048:1:2222:1600000000::::::e:\n\
                       fpr:::::::::BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB:\n\
                       uid:r::::::::Revoked <rev@example.com>:\n\
                       pub:u:2048:1:3333:1600000000::::::D:\n\
                       fpr:::::::::CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC:\n\
                       uid:u::::::::Disabled <dis@example.com>:\n\
                       pub:u:2048:1:4444:1600000000::::::e:\n\
                       fpr:::::::::DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD:\n\
                       uid:u::::::::Valid <ok@example.com>:\n";
        let keys = parse_colon_key_listing(listing);
        assert_eq!(keys.len(), 4);
        assert!(!keys[0].is_usable());
        assert!(!keys[1].is_usable());
        assert!(!keys[2].is_usable());
        assert!(keys[3].is_usable());
        assert_eq!(
            resolve_recipient_fingerprint("ok@example.com", &keys).as_deref(),
            Some("DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD")
        );
        assert!(resolve_recipient_fingerprint("exp@example.com", &keys).is_none());

        let entity_with_crlf = b"Content-Type: text/plain\r\n\r\nhi\r\n";
        let signed = build_signed_body(
            entity_with_crlf,
            "-----BEGIN PGP SIGNATURE-----\nS\n-----END PGP SIGNATURE-----",
            "bnd123",
        );
        let signed_text = String::from_utf8_lossy(&signed);
        assert!(
            signed_text.contains("hi\r\n\r\n--bnd123\r\n"),
            "{signed_text}"
        );
    }

    #[test]
    fn temp_gpg_file_drop_overwrites_and_removes_file() {
        let dir = gpg_temp_dir().unwrap();
        let path = dir.join(format!("wipe-test-{}.bin", random_hex(8).unwrap()));
        {
            use std::io::Write;
            let (_guard, mut f) = TempGpgFile::create_new(path.clone()).unwrap();
            f.write_all(b"top-secret-plaintext").unwrap();
            f.flush().unwrap();
            assert!(path.exists());
        }
        assert!(!path.exists());
    }

    #[test]
    fn plan_outbound_filters_pgp_keys_by_sender_email() {
        let mut prefs = crate::config::AppPreferences {
            openpgp_outbound_policy: "auto".into(),
            ..Default::default()
        };
        prefs.pgp_keys.push(crate::config::PgpKeyEntry {
            id: 1,
            name: "Other".into(),
            email: "other@example.com".into(),
            fingerprint: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            has_secret: true,
            trusted: true,
            sign_by_default: true,
            encrypt_by_default: true,
            created_at: String::new(),
        });
        let prep = plan_outbound(&prefs, "sender@example.com", &["bob@example.com".into()])
            .expect("不同发件人开关不应触发本账号加密/签名");
        assert!(prep.plan.is_none());
        assert!(!prep.downgraded);
    }

    #[test]
    fn engine_candidates_prefer_absolute_install_paths_and_exclude_cwd() {
        let candidates = engine_candidate_paths();
        assert!(!candidates.contains(&PathBuf::from("gpg")));
        assert!(candidates.iter().all(|p| p.is_absolute()));
        if let Ok(cwd) = std::env::current_dir() {
            assert!(
                candidates
                    .iter()
                    .all(|p| p.parent().is_none_or(|dir| !same_dir(dir, &cwd))),
                "candidates must exclude CWD: {candidates:?}"
            );
        }
    }

    #[test]
    fn validsig_trust_and_sender_uid_checks_reject_untrusted_or_third_party() {
        let status = "[GNUPG:] GOODSIG ABC1 Alice <alice@example.com>\n\
                      [GNUPG:] VALIDSIG AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA 2026-01-01 1700000000 0 4 0 1 8 00 BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB\n";
        let keys = parse_colon_key_listing(
            "pub:f:2048:1:BBBB:1600000000:::f:::scESC:\n\
             fpr:::::::::BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB:\n\
             uid:f::::::::Alice <alice@example.com>:\n\
             sub:f:2048:1:AAAA:1600000000:::::s:\n\
             fpr:::::::::AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:\n",
        );
        assert_eq!(
            verify_validsig_against_keys(status, &keys, Some("alice@example.com")),
            PgpSignatureState::Valid
        );
        // 无关第三方密钥签名冒充发件人不得判 Valid。
        assert_ne!(
            verify_validsig_against_keys(status, &keys, Some("boss@bank.com")),
            PgpSignatureState::Valid
        );
        // TRUST_NEVER 不得判 Valid。
        let never_status = format!("{status}[GNUPG:] TRUST_NEVER 0 pgp\n");
        assert_ne!(
            verify_validsig_against_keys(&never_status, &keys, Some("alice@example.com")),
            PgpSignatureState::Valid
        );
    }

    #[test]
    fn nested_multipart_encrypted_is_not_treated_as_top_level_and_signed_is_detected() {
        let nested = concat!(
            "From: a@example.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n",
            "--mix\r\n",
            "Content-Type: text/plain\r\n\r\n",
            "Spoofed outer text\r\n",
            "--mix\r\n",
            "Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"enc\"\r\n\r\n",
            "--enc\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n",
            "--enc\r\nContent-Type: application/octet-stream\r\n\r\n-----BEGIN PGP MESSAGE-----\r\nx\r\n-----END PGP MESSAGE-----\r\n",
            "--enc--\r\n--mix--\r\n"
        );
        assert!(detect_mime_pgp_payload(nested.as_bytes()).is_none());

        let signed = concat!(
            "From: a@example.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/signed; protocol=\"application/pgp-signature\"; boundary=\"sigb\"\r\n\r\n",
            "--sigb\r\n",
            "Content-Type: text/plain\r\n\r\n",
            "Signed body\r\n",
            "--sigb\r\n",
            "Content-Type: application/pgp-signature\r\n\r\n",
            "-----BEGIN PGP SIGNATURE-----\r\nABC\r\n-----END PGP SIGNATURE-----\r\n",
            "--sigb--\r\n"
        );
        match detect_inbound_payload("", Some(signed.as_bytes())) {
            Some(PgpPayload::Signed {
                signed_entity,
                signature,
            }) => {
                assert_eq!(
                    signed_entity,
                    b"Content-Type: text/plain\r\n\r\nSigned body"
                );
                assert!(String::from_utf8_lossy(&signature).contains("BEGIN PGP SIGNATURE"));
            }
            other => panic!("expected PgpPayload::Signed, got {other:?}"),
        }
    }

    #[test]
    fn non_utf8_crlf_canonicalization_and_split_mime_headers_and_capabilities() {
        let non_utf8 = b"a\xFF\xFE\nb\r\nc";
        assert_eq!(canonicalize_crlf(non_utf8), b"a\xFF\xFE\r\nb\r\nc".to_vec());
        let signed = build_signed_body(
            non_utf8,
            "-----BEGIN PGP SIGNATURE-----\nS\n-----END PGP SIGNATURE-----",
            "b1",
        );
        assert!(signed.windows(2).any(|w| w == b"\xFF\xFE"));

        let raw = concat!(
            "From: a@example.com\r\n",
            "Content-Type: text/plain\r\n",
            "Content-Disposition: inline\r\n",
            "Content-Description: note\r\n",
            "Content-ID: <id@a>\r\n\r\n",
            "body"
        );
        let split = split_mime_parts(raw.as_bytes()).unwrap();
        let ent = String::from_utf8_lossy(&split.entity);
        assert!(ent.contains("Content-Disposition: inline"), "{ent}");
        assert!(ent.contains("Content-Description: note"), "{ent}");
        assert!(ent.contains("Content-ID: <id@a>"), "{ent}");
        assert!(!split.headers.contains("Content-Disposition"));

        // 仅签名能力密钥不得用于加密。
        let sign_only_keys = parse_colon_key_listing(
            "sec:u:2048:1:1111:1600000000:::u:::sc:\n\
             fpr:::::::::1111111111111111111111111111111111111111:\n\
             uid:u::::::::SignOnly <sign@example.com>:\n",
        );
        assert!(sign_only_keys[0].can_sign);
        assert!(!sign_only_keys[0].can_encrypt);
        assert!(resolve_recipient_fingerprint("sign@example.com", &sign_only_keys).is_none());
    }

    #[test]
    fn security_hardening_rejects_missing_from_revoked_uid_spoofed_uid_and_three_part_mime() {
        let status = "[GNUPG:] GOODSIG ABC1 Alice <alice@example.com>\n\
                      [GNUPG:] VALIDSIG AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA 2026-01-01 1700000000 0 4 0 1 8 00 BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB\n";
        let keys = parse_colon_key_listing(
            "pub:f:2048:1:BBBB:1600000000:::f:::scESC:\n\
             fpr:::::::::BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB:\n\
             uid:f::::::::Alice <alice@example.com>:\n\
             uid:r::::::::Revoked <revoked@example.com>:\n\
             uid:e::::::::Expired <expired@example.com>:\n\
             uid:d::::::::Disabled <disabled@example.com>:\n\
             uid:i::::::::Invalid <invalid@example.com>:\n\
             uid:f::::::::\"Fake <victim@bank.com>\" <attacker@evil.com>:\n\
             sub:f:2048:1:AAAA:1600000000:::::s:\n\
             fpr:::::::::AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:\n",
        );
        // 1. 缺省或空白 from_email 必须失败关闭为 Unknown。
        assert_eq!(
            verify_validsig_against_keys(status, &keys, None),
            PgpSignatureState::Unknown
        );
        assert_eq!(
            verify_validsig_against_keys(status, &keys, Some("   ")),
            PgpSignatureState::Unknown
        );

        // 2. r/e/d/i 状态 UID 不得被收录，不可冒充这些邮箱通过验签。
        for bad_uid_mail in [
            "revoked@example.com",
            "expired@example.com",
            "disabled@example.com",
            "invalid@example.com",
        ] {
            assert!(!keys[0].matches_email(bad_uid_mail));
            assert_eq!(
                verify_validsig_against_keys(status, &keys, Some(bad_uid_mail)),
                PgpSignatureState::Unknown
            );
        }

        // 3. 欺骗性 UID `"Fake <a@b>" <b@c>` 只取最右侧 <b@c>，不得匹配 victim@bank.com。
        assert_eq!(
            extract_email_from_uid("\"Fake <victim@bank.com>\" <attacker@evil.com>").as_deref(),
            Some("attacker@evil.com")
        );
        assert!(!keys[0].matches_email("victim@bank.com"));
        assert!(keys[0].matches_email("attacker@evil.com"));
        assert_eq!(
            verify_validsig_against_keys(status, &keys, Some("victim@bank.com")),
            PgpSignatureState::Unknown
        );

        // 4. 超过 2 段的 multipart/signed 与 multipart/encrypted（违反 RFC 3156）必须拒绝。
        let three_part_signed = concat!(
            "From: a@example.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/signed; protocol=\"application/pgp-signature\"; boundary=\"sig3\"\r\n\r\n",
            "--sig3\r\nContent-Type: text/plain\r\n\r\nSigned part\r\n",
            "--sig3\r\nContent-Type: application/pgp-signature\r\n\r\n-----BEGIN PGP SIGNATURE-----\r\nABC\r\n-----END PGP SIGNATURE-----\r\n",
            "--sig3\r\nContent-Type: text/plain\r\n\r\nUnsigned spoofed 3rd part\r\n",
            "--sig3--\r\n"
        );
        assert!(detect_inbound_payload("", Some(three_part_signed.as_bytes())).is_none());

        let three_part_encrypted = concat!(
            "From: a@example.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"enc3\"\r\n\r\n",
            "--enc3\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n",
            "--enc3\r\nContent-Type: application/octet-stream\r\n\r\n-----BEGIN PGP MESSAGE-----\r\ncipher\r\n-----END PGP MESSAGE-----\r\n",
            "--enc3\r\nContent-Type: text/plain\r\n\r\nUnsigned spoofed 3rd part\r\n",
            "--enc3--\r\n"
        );
        assert!(detect_mime_pgp_payload(three_part_encrypted.as_bytes()).is_none());

        // 5. parse_mime_entity_body 能从 signed_entity 正确提取纯文本/HTML 并设置 clear_html。
        let signed_html = b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Verified</p>";
        let parsed_html = parse_mime_entity_body(signed_html).expect("应解析 HTML");
        assert_eq!(parsed_html.html.as_deref(), Some("<p>Verified</p>"));
        assert_eq!(parsed_html.text.as_deref().map(str::trim), Some("Verified"));
        assert!(!parsed_html.clear_html);
        assert!(parsed_html.attachments.is_empty());

        let signed_plain = b"Content-Type: text/plain; charset=utf-8\r\n\r\nPlain signed";
        let parsed_plain = parse_mime_entity_body(signed_plain).expect("应解析纯文本");
        assert_eq!(parsed_plain.text.as_deref(), Some("Plain signed"));
        assert!(!parsed_plain
            .html
            .as_deref()
            .unwrap_or_default()
            .contains("Spoofed"));
        assert_eq!(parsed_plain.clear_html, parsed_plain.html.is_none());
        assert!(parsed_plain.attachments.is_empty());
    }

    #[test]
    fn multipart_boundary_allows_rfc2046_trailing_lwsp_and_trust_distinguishes_unverified_keys() {
        // 1. RFC 2046 §5.1.1：允许 `--{boundary}` 后随空格/制表符再换行。
        let signed_with_lwsp = concat!(
            "From: a@example.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/signed; protocol=\"application/pgp-signature\"; boundary=\"siglwsp\"\r\n\r\n",
            "--siglwsp \t \r\n",
            "Content-Type: text/plain\r\n\r\n",
            "Signed with padding\r\n",
            "--siglwsp\t \r\n",
            "Content-Type: application/pgp-signature\r\n\r\n",
            "-----BEGIN PGP SIGNATURE-----\r\nABC\r\n-----END PGP SIGNATURE-----\r\n",
            "--siglwsp--  \r\n"
        );
        match detect_inbound_payload("", Some(signed_with_lwsp.as_bytes())) {
            Some(PgpPayload::Signed {
                signed_entity,
                signature,
            }) => {
                assert_eq!(
                    signed_entity,
                    b"Content-Type: text/plain\r\n\r\nSigned with padding"
                );
                assert!(String::from_utf8_lossy(&signature).contains("BEGIN PGP SIGNATURE"));
            }
            other => panic!("expected PgpPayload::Signed, got {other:?}"),
        }

        // 2. 明确区分 TRUST_UNDEFINED / 未验证公钥与 TRUST_MARGINAL/FULLY/ULTIMATE。
        let base_status = "[GNUPG:] GOODSIG ABC1 Alice <alice@example.com>\n\
                           [GNUPG:] VALIDSIG AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA 2026-01-01 1700000000 0 4 0 1 8 00 BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB\n";
        let undefined_status = format!("{base_status}[GNUPG:] TRUST_UNDEFINED 0 pgp\n");
        assert_eq!(
            parse_decrypt_status(&undefined_status),
            PgpSignatureState::Untrusted
        );
        assert_eq!(
            parse_signature_trust(&undefined_status),
            Some(PgpKeyTrust::Undefined)
        );

        for (trust_kw, expected_trust) in [
            ("TRUST_MARGINAL", PgpKeyTrust::Marginal),
            ("TRUST_FULLY", PgpKeyTrust::Full),
            ("TRUST_ULTIMATE", PgpKeyTrust::Ultimate),
        ] {
            let trusted_status = format!("{base_status}[GNUPG:] {trust_kw} 0 pgp\n");
            assert_eq!(
                parse_decrypt_status(&trusted_status),
                PgpSignatureState::Valid,
                "{trust_kw} should yield Valid"
            );
            assert_eq!(parse_signature_trust(&trusted_status), Some(expected_trust));
        }

        let unverified_keys = parse_colon_key_listing(
            "pub:-:2048:1:BBBB:1600000000:::-:::scESC:\n\
             fpr:::::::::BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB:\n\
             uid:-::::::::Alice <alice@example.com>:\n\
             sub:-:2048:1:AAAA:1600000000:::::s:\n\
             fpr:::::::::AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:\n",
        );
        assert_eq!(unverified_keys[0].trust_level(), PgpKeyTrust::Undefined);
        assert_eq!(
            verify_validsig_against_keys(base_status, &unverified_keys, Some("alice@example.com")),
            PgpSignatureState::Untrusted
        );

        let marginal_keys = parse_colon_key_listing(
            "pub:m:2048:1:BBBB:1600000000:::m:::scESC:\n\
             fpr:::::::::BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB:\n\
             uid:m::::::::Alice <alice@example.com>:\n\
             sub:m:2048:1:AAAA:1600000000:::::s:\n\
             fpr:::::::::AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:\n",
        );
        assert_eq!(marginal_keys[0].trust_level(), PgpKeyTrust::Marginal);
        assert_eq!(
            verify_validsig_against_keys(base_status, &marginal_keys, Some("alice@example.com")),
            PgpSignatureState::Valid
        );
        // 即使本地密钥环标记为 full/marginal，状态流明确报 TRUST_UNDEFINED 时仍按 Untrusted 区分展示。
        assert_eq!(
            verify_validsig_against_keys(
                &undefined_status,
                &marginal_keys,
                Some("alice@example.com")
            ),
            PgpSignatureState::Untrusted
        );
    }

    #[test]
    fn parse_mime_entity_body_extracts_inner_attachments() {
        let inner_mime = concat!(
            "Content-Type: multipart/mixed; boundary=\"innermix\"\r\n\r\n",
            "--innermix\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Secret report inside.\r\n",
            "--innermix\r\n",
            "Content-Type: application/pdf; name=\"report.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"report.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "JVBERi0xLjQK\r\n",
            "--innermix--\r\n"
        );
        let parsed = parse_mime_entity_body(inner_mime.as_bytes()).expect("应成功解析内层 MIME");
        assert_eq!(parsed.text.as_deref(), Some("Secret report inside."));
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(parsed.attachments[0].filename, "report.pdf");
        assert_eq!(parsed.attachments[0].mime_type, "application/pdf");
        assert_eq!(
            parsed.attachments[0].content.as_deref(),
            Some(b"%PDF-1.4\n".as_slice())
        );
    }

    #[test]
    fn process_inbound_skips_verify_when_decrypt_disabled_on_signed_payload() {
        let payload = PgpPayload::Signed {
            signed_entity: b"Content-Type: text/plain\r\n\r\nHello signed".to_vec(),
            signature: b"-----BEGIN PGP SIGNATURE-----\r\nFAKE\r\n-----END PGP SIGNATURE-----\r\n"
                .to_vec(),
        };
        let outcome = process_inbound(&payload, Some("alice@example.com"), false);
        assert!(!outcome.status.encrypted);
        assert!(!outcome.status.ok);
        assert_eq!(outcome.status.signature, PgpSignatureState::Unknown);
        assert!(outcome.plain_text.is_none());
        assert!(outcome.plain_html.is_none());
        assert!(!outcome.clear_html);
        assert!(outcome.attachments.is_none());
    }

    #[test]
    fn is_pgp_protected_candidate_detects_pgp_mime_and_inline_only() {
        let pgp_enc = concat!(
            "From: a@example.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"b1\"\r\n\r\n",
            "--b1\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n",
            "--b1\r\nContent-Type: application/octet-stream\r\n\r\n-----BEGIN PGP MESSAGE-----\r\nx\r\n-----END PGP MESSAGE-----\r\n",
            "--b1--\r\n"
        );
        assert!(is_pgp_protected_candidate("", Some(pgp_enc.as_bytes())));

        let pgp_sig = concat!(
            "From: a@example.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/signed; protocol=\"application/pgp-signature\"; boundary=\"b2\"\r\n\r\n",
            "--b2\r\nContent-Type: text/plain\r\n\r\nhi\r\n",
            "--b2\r\nContent-Type: application/pgp-signature\r\n\r\n-----BEGIN PGP SIGNATURE-----\r\ny\r\n-----END PGP SIGNATURE-----\r\n",
            "--b2--\r\n"
        );
        assert!(is_pgp_protected_candidate("", Some(pgp_sig.as_bytes())));

        assert!(is_pgp_protected_candidate(
            "-----BEGIN PGP MESSAGE-----\nabc\n-----END PGP MESSAGE-----",
            None
        ));

        let plain_mail = "From: a@example.com\r\nContent-Type: text/plain\r\n\r\nJust plain text";
        assert!(!is_pgp_protected_candidate(
            "Just plain text",
            Some(plain_mail.as_bytes())
        ));

        let smime_sig = concat!(
            "From: a@example.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=\"b3\"\r\n\r\n",
            "--b3\r\nContent-Type: text/plain\r\n\r\nhi\r\n",
            "--b3\r\nContent-Type: application/pkcs7-signature\r\n\r\nAAA\r\n",
            "--b3--\r\n"
        );
        assert!(!is_pgp_protected_candidate(
            "hi",
            Some(smime_sig.as_bytes())
        ));
    }

    #[test]
    fn locate_key_args_includes_explicit_keyserver_when_enabled() {
        let with_ks = build_locate_key_args("bob@example.com", "wkd,keyserver", true);
        let ks_pos = with_ks
            .iter()
            .position(|a| *a == "--keyserver")
            .expect("应传 --keyserver");
        assert_eq!(
            with_ks.get(ks_pos + 1).copied(),
            Some(OPENPGP_KEYSERVER_URL)
        );

        let wkd_only = build_locate_key_args("bob@example.com", "wkd", false);
        assert!(!wkd_only.contains(&"--keyserver"));
    }

    #[test]
    fn check_binding_against_keys_requires_fingerprint_and_email_match_together() {
        let keys = parse_colon_key_listing(
            "sec:u:2048:1:1111:1600000000:::u:::scESC:\n\
             fpr:::::::::AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:\n\
             uid:u::::::::Alice <alice@example.com>:\n\
             pub:u:2048:1:2222:1600000000:::u:::scESC:\n\
             fpr:::::::::BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB:\n\
             uid:u::::::::Bob <bob@example.com>:\n",
        );

        let ok = check_binding_against_keys(
            &keys,
            "AAAA AAAA AAAA AAAA AAAA AAAA AAAA AAAA AAAA AAAA",
            "alice@example.com",
        );
        assert!(ok.matched);
        assert!(ok.has_secret);

        let wrong_fp = check_binding_against_keys(
            &keys,
            "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC",
            "alice@example.com",
        );
        assert!(!wrong_fp.matched, "指纹错误时不得因为邮箱命中而误报已绑定");
        assert!(!wrong_fp.has_secret);

        let mismatched_email = check_binding_against_keys(
            &keys,
            "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
            "alice@example.com",
        );
        assert!(
            !mismatched_email.matched,
            "指纹属于其他邮箱时不得误报已绑定"
        );
        assert!(mismatched_email.message.contains("未绑定邮箱"));

        let email_only = check_binding_against_keys(&keys, "", "alice@example.com");
        assert!(email_only.matched);
        assert!(email_only.has_secret);
    }

    #[test]
    fn auto_policy_downgrades_sign_and_encrypt_to_sign_only_when_recipient_key_missing() {
        let d = decide_outbound(
            PgpOutboundPolicy::Auto,
            true,
            Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            &recipients(&[("a@x", true), ("b@x", false)]),
            true,
            true,
        );
        assert_eq!(d.action, OutboundAction::SignOnly);
        assert!(d.sendable);
        assert!(d.detail.contains("b@x"));
        assert!(d.detail.contains("仅签名"));

        let prep_sign_only = build_outbound_preparation(
            d,
            Vec::new(),
            Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string()),
            true,
            true,
        );
        assert!(prep_sign_only.downgraded);
        assert!(prep_sign_only.note.is_some());
        assert!(prep_sign_only.plan.is_some());

        let d_plain = decide_outbound(
            PgpOutboundPolicy::Auto,
            false,
            None,
            &recipients(&[("a@x", true)]),
            false,
            true,
        );
        let prep_plain = build_outbound_preparation(d_plain, Vec::new(), None, false, true);
        assert!(prep_plain.downgraded);
        assert!(prep_plain.note.is_some());
        assert!(prep_plain.plan.is_none());
    }

    #[test]
    fn inline_clearsigned_detection_and_disabled_policy() {
        let clearsigned = concat!(
            "-----BEGIN PGP SIGNED MESSAGE-----\n",
            "Hash: SHA256\n\n",
            "Hello signed body\n",
            "-----BEGIN PGP SIGNATURE-----\n",
            "iQEzBAEBCAAdFiEE...\n",
            "-----END PGP SIGNATURE-----\n"
        );
        assert!(is_pgp_protected_candidate(clearsigned, None));
        assert!(matches!(
            detect_inbound_payload(clearsigned, None),
            Some(PgpPayload::InlineSigned(_))
        ));

        let raw_mime = format!(
            "From: a@example.com\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}",
            clearsigned.replace('\n', "\r\n")
        );
        assert!(matches!(
            detect_inbound_payload("", Some(raw_mime.as_bytes())),
            Some(PgpPayload::InlineSigned(_))
        ));

        let quoted = format!("> wrote:\n{clearsigned}");
        assert!(extract_pure_inline_clearsigned(&quoted).is_none());

        let payload = detect_inbound_payload(clearsigned, None).unwrap();
        let outcome = process_inbound(&payload, Some("a@example.com"), false);
        assert!(!outcome.status.encrypted);
        assert!(!outcome.status.ok);
        assert!(outcome.status.summary.contains("内联数字签名"));
    }

    #[test]
    fn key_uid_validation_and_import_status_parsing() {
        assert_eq!(
            validate_key_uid("张三", "alice@example.com").unwrap(),
            "张三 <alice@example.com>"
        );
        assert_eq!(
            validate_key_uid("", "alice@example.com").unwrap(),
            "alice@example.com"
        );
        assert!(validate_key_uid("张三", "not-an-email").is_err());
        assert!(validate_key_uid("-rf", "alice@example.com").is_err());
        assert!(validate_key_uid("Bob <bad>", "alice@example.com").is_err());
        assert!(validate_key_uid("Line1\nLine2", "alice@example.com").is_err());

        let parsed = parse_import_status("[GNUPG:] IMPORT_RES 2 0 1 0 1 0 0 0 0 0 0 0 0 0 0");
        assert_eq!(parsed, Some((2, 1, 1)));
        assert_eq!(parse_import_status("[GNUPG:] GOODSIG 1234"), None);
    }

    #[test]
    fn exchange_rewritten_mixed_pgp_detection_requires_strictly_empty_body_and_two_pgp_parts() {
        let valid_exchange = concat!(
            "From: a@outlook.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"ex\"\r\n\r\n",
            "--ex\r\n",
            "Content-Type: text/html; charset=\"utf-8\"\r\n\r\n",
            "<html><body></body></html>\r\n",
            "--ex\r\n",
            "Content-Type: application/pgp-encrypted\r\n\r\n",
            "Version: 1\r\n",
            "--ex\r\n",
            "Content-Type: application/octet-stream; name=\"encrypted.asc\"\r\n\r\n",
            "-----BEGIN PGP MESSAGE-----\r\nPAYLOAD\r\n-----END PGP MESSAGE-----\r\n",
            "--ex--\r\n"
        );
        let extracted = detect_mime_pgp_payload(valid_exchange.as_bytes())
            .expect("Exchange 改写结构应提取出密文");
        assert!(String::from_utf8_lossy(&extracted).contains("PAYLOAD"));
        assert!(is_pgp_protected_candidate(
            "",
            Some(valid_exchange.as_bytes())
        ));

        // 1. 外层 HTML 含任何可见伪造明文 -> 必须拒绝。
        let spoofed_html = valid_exchange.replace(
            "<html><body></body></html>",
            "<html><body>Fake plaintext</body></html>",
        );
        assert!(detect_mime_pgp_payload(spoofed_html.as_bytes()).is_none());

        // 2. 多出第 3 个附件 -> 必须拒绝。
        let extra_att = valid_exchange.replace(
            "--ex--\r\n",
            "--ex\r\nContent-Type: application/octet-stream; name=\"extra.bin\"\r\n\r\nEXTRA\r\n--ex--\r\n",
        );
        assert!(detect_mime_pgp_payload(extra_att.as_bytes()).is_none());
    }

    #[test]
    fn transient_passphrase_debug_is_redacted() {
        let pw = TransientPassphrase::new("super-secret-passphrase-123".to_string());
        assert_eq!(pw.as_str(), "super-secret-passphrase-123");
        let dbg = format!("{pw:?}");
        assert_eq!(dbg, "[REDACTED]");
        assert!(!dbg.contains("super-secret"));
    }

    #[test]
    fn classify_gpg_error_and_passphrase_helper_cover_all_variants() {
        assert_eq!(
            classify_gpg_error("[GNUPG:] NEED_PASSPHRASE ABC\n[GNUPG:] BAD_PASSPHRASE ABC\n"),
            PgpErrorKind::BadPassphrase
        );
        assert_eq!(
            classify_gpg_error("gpg: decryption failed: Bad passphrase"),
            PgpErrorKind::BadPassphrase
        );
        assert_eq!(
            classify_gpg_error("[GNUPG:] NEED_PASSPHRASE ABC\n"),
            PgpErrorKind::PassphraseRequired
        );
        assert_eq!(
            classify_gpg_error("[GNUPG:] MISSING_PASSPHRASE\n"),
            PgpErrorKind::PassphraseRequired
        );
        assert_eq!(
            classify_gpg_error("gpg: problem with the agent: No pinentry"),
            PgpErrorKind::PassphraseRequired
        );
        assert_eq!(
            classify_gpg_error("gpg: pinentry failed to start"),
            PgpErrorKind::PassphraseRequired
        );
        assert_eq!(
            classify_gpg_error("gpg: signing failed: Inappropriate ioctl for device"),
            PgpErrorKind::PassphraseRequired
        );
        assert_eq!(
            classify_gpg_error("gpg: decryption failed: Operation cancelled"),
            PgpErrorKind::PassphraseRequired
        );
        assert_eq!(
            classify_gpg_error("[GNUPG:] NO_SECKEY 12345678"),
            PgpErrorKind::MissingKey
        );
        assert_eq!(
            classify_gpg_error("[GNUPG:] NO_PUBKEY 12345678"),
            PgpErrorKind::MissingKey
        );
        assert_eq!(
            classify_gpg_error("gpg: invalid armor"),
            PgpErrorKind::Other
        );

        assert_eq!(
            error_requires_passphrase("OpenPGP 处理失败: 需要私钥口令才能完成 OpenPGP 签名"),
            Some(PgpErrorKind::PassphraseRequired)
        );
        assert_eq!(
            error_requires_passphrase("OpenPGP 处理失败: OpenPGP 私钥口令错误，请重试"),
            Some(PgpErrorKind::BadPassphrase)
        );
        assert_eq!(
            error_requires_passphrase("[GNUPG:] NEED_PASSPHRASE ABC"),
            Some(PgpErrorKind::PassphraseRequired)
        );
        assert_eq!(
            error_requires_passphrase("[GNUPG:] BAD_PASSPHRASE ABC"),
            Some(PgpErrorKind::BadPassphrase)
        );
        assert_eq!(error_requires_passphrase("NO_SECKEY"), None);
        assert_eq!(error_requires_passphrase("SMTP 连接超时"), None);
    }

    #[test]
    fn resolve_outbound_intent_matrix_covers_policy_defaults_and_overrides() {
        let make_prefs = |policy: &str, default_sign: bool, default_encrypt: bool| {
            let mut prefs = crate::config::AppPreferences {
                openpgp_outbound_policy: policy.to_string(),
                ..Default::default()
            };
            prefs.pgp_keys.push(crate::config::PgpKeyEntry {
                id: 1,
                name: "Alice".to_string(),
                email: "alice@example.com".to_string(),
                fingerprint: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
                has_secret: true,
                trusted: true,
                sign_by_default: default_sign,
                encrypt_by_default: default_encrypt,
                created_at: String::new(),
            });
            prefs
        };

        let override_cases = [
            OutboundPgpOverride {
                sign: None,
                encrypt: None,
            },
            OutboundPgpOverride {
                sign: Some(false),
                encrypt: Some(false),
            },
            OutboundPgpOverride {
                sign: Some(true),
                encrypt: Some(false),
            },
            OutboundPgpOverride {
                sign: Some(false),
                encrypt: Some(true),
            },
            OutboundPgpOverride {
                sign: Some(true),
                encrypt: Some(true),
            },
        ];

        for default_sign in [false, true] {
            for default_encrypt in [false, true] {
                let never_prefs = make_prefs("never", default_sign, default_encrypt);
                for ov in override_cases {
                    assert_eq!(
                        resolve_outbound_intent(&never_prefs, "alice@example.com", ov),
                        (false, false, PgpOutboundPolicy::Never)
                    );
                }

                let require_prefs = make_prefs("require", default_sign, default_encrypt);
                for ov in override_cases {
                    let expected_sign = ov.sign.unwrap_or(default_sign);
                    assert_eq!(
                        resolve_outbound_intent(&require_prefs, "alice@example.com", ov),
                        (expected_sign, true, PgpOutboundPolicy::Require)
                    );
                }

                let auto_prefs = make_prefs("auto", default_sign, default_encrypt);
                for ov in override_cases {
                    let expected_sign = ov.sign.unwrap_or(default_sign);
                    let expected_encrypt = ov.encrypt.unwrap_or(default_encrypt);
                    assert_eq!(
                        resolve_outbound_intent(&auto_prefs, "alice@example.com", ov),
                        (expected_sign, expected_encrypt, PgpOutboundPolicy::Auto)
                    );
                }
            }
        }
    }
}
