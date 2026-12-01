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
const MAX_PGP_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;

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

fn engine_candidate_paths() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(custom) = std::env::var_os("KITEMAIL_GPG_PATH") {
        let p = PathBuf::from(custom);
        if !p.as_os_str().is_empty() {
            candidates.push(p);
        }
    }
    // PATH 解析交给 spawn（候选名 `gpg`），再补充常见安装位置。
    candidates.push(PathBuf::from("gpg"));
    for base in [
        "C:\\Program Files (x86)\\GnuPG\\bin\\gpg.exe",
        "C:\\Program Files\\GnuPG\\bin\\gpg.exe",
    ] {
        candidates.push(PathBuf::from(base));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let mut p = PathBuf::from(local);
        p.push("Programs");
        p.push("GnuPG");
        p.push("bin");
        p.push("gpg.exe");
        candidates.push(p);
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
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("创建 gpg 临时文件失败: {e}"))?;
        Ok((Self { path }, file))
    }
}

impl Drop for TempGpgFile {
    fn drop(&mut self) {
        if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(&self.path) {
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
        let _ = std::fs::remove_file(&self.path);
    }
}

fn gpg_temp_dir() -> Result<PathBuf, String> {
    let base = if cfg!(test) {
        std::env::temp_dir().join(format!("kitemail-gpg-test-{}", std::process::id()))
    } else {
        crate::config::data_dir().join("gpg-tmp")
    };
    std::fs::create_dir_all(&base).map_err(|e| format!("创建 gpg 私有临时目录失败: {e}"))?;
    Ok(base)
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
            Err(e) => return Err(format!("等待 gpg 退出失败: {e}")),
        }
    };
    let stdout = std::fs::read(&stdout_path).unwrap_or_default();
    let stderr_raw = std::fs::read(&stderr_path).unwrap_or_default();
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

/// 从真实密钥环发现的一把密钥。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredKey {
    pub fingerprint: String,
    pub emails: Vec<String>,
    pub has_secret: bool,
    /// `--with-colons` 的 validity 字段（`u` / `f` / `m` / `w` / `o` / `-`）。
    pub validity: String,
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

    /// 排除过期（`e`）、吊销（`r`）、禁用（`d`）与无效（`i`）密钥。
    pub fn is_usable(&self) -> bool {
        !matches!(
            self.validity.trim().to_ascii_lowercase().as_str(),
            "e" | "r" | "d" | "i"
        )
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
    let mut expect_fpr = false;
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
                let fingerprint = (candidate.len() >= 32
                    && candidate.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| candidate.to_ascii_uppercase())
                .unwrap_or_default();
                expect_fpr = true;
                let raw_validity = fields
                    .get(1)
                    .map(|f| f.trim())
                    .unwrap_or_default()
                    .to_string();
                let disabled_cap = fields.get(11).is_some_and(|cap| cap.contains('D'));
                let validity = if disabled_cap && raw_validity != "r" && raw_validity != "e" {
                    "d".to_string()
                } else {
                    raw_validity
                };
                current = Some(DiscoveredKey {
                    fingerprint,
                    emails: Vec::new(),
                    has_secret: fields[0] == "sec",
                    validity,
                });
            }
            "sub" | "ssb" => {
                expect_fpr = false;
            }
            "fpr" => {
                if expect_fpr {
                    if let Some(k) = current.as_mut() {
                        let fp = fields.get(9).map(|f| f.trim()).unwrap_or_default();
                        if !fp.is_empty() {
                            k.fingerprint = fp.to_ascii_uppercase();
                        }
                    }
                }
            }
            "uid" => {
                expect_fpr = false;
                if let Some(k) = current.as_mut() {
                    if let Some(email) =
                        extract_email_from_uid(fields.get(9).map(|f| *f).unwrap_or(""))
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
    if let (Some(start), Some(end)) = (trimmed.find('<'), trimmed.find('>')) {
        if start < end {
            let email = trimmed[start + 1..end].trim();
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
        if secret_fps.iter().any(|fp| *fp == key.fingerprint) {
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
    let fp = normalize_fingerprint(fingerprint);
    let matched = keys.iter().find(|k| {
        k.is_usable()
            && ((!fp.is_empty() && k.fingerprint == fp)
                || (!email.trim().is_empty() && k.matches_email(email)))
    });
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
        None => BindingCheck {
            matched: false,
            has_secret: false,
            message: "未在密钥环中找到该指纹/邮箱，登记项保持未绑定".to_string(),
        },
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
    match run_gpg(
        &engine.binary,
        &[
            "--batch",
            "--no-tty",
            "--auto-key-locate",
            &method,
            "--locate-keys",
            "--",
            trimmed,
        ],
        None,
    ) {
        Ok(out) => out.status.success(),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// 收件链路：检测 + 解密/验签
// ---------------------------------------------------------------------------

/// 阅读器展示的 OpenPGP 状态（随正文落库）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgpInboundStatus {
    pub encrypted: bool,
    pub signature: PgpSignatureState,
    /// 简洁中文状态条文案。
    pub summary: String,
    /// true 表示正文可信（已解密或验签通过）。
    pub ok: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PgpSignatureState {
    #[default]
    None,
    Valid,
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
}

const ARMOR_BEGIN: &str = "-----BEGIN PGP MESSAGE-----";
const ARMOR_END: &str = "-----END PGP MESSAGE-----";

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

fn find_multipart_encrypted_payload<'a>(
    parsed: &'a mail_parser::Message<'a>,
    part_id: usize,
) -> Option<Vec<u8>> {
    let part = parsed.part(part_id)?;
    if part.is_content_type("multipart", "encrypted") {
        let is_pgp = part
            .content_type()
            .and_then(|ct| ct.attribute("protocol"))
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("application/pgp-encrypted"));
        if is_pgp {
            if let mail_parser::PartType::Multipart(children) = &part.body {
                let has_version = children.iter().any(|&cid| {
                    parsed
                        .part(cid)
                        .is_some_and(|c| c.is_content_type("application", "pgp-encrypted"))
                });
                if has_version {
                    for &cid in children {
                        if let Some(child) = parsed.part(cid) {
                            if child.is_content_type("application", "octet-stream") {
                                let contents = child.contents();
                                if !contents.is_empty() {
                                    return Some(contents.to_vec());
                                }
                            }
                        }
                    }
                }
            }
        }
        return None;
    }
    if let mail_parser::PartType::Multipart(children) = &part.body {
        for &cid in children {
            if let Some(found) = find_multipart_encrypted_payload(parsed, cid) {
                return Some(found);
            }
        }
    }
    None
}

/// 从原始 MIME 字节中严格按 MIME 结构检测 RFC 3156 `multipart/encrypted`
/// （`protocol="application/pgp-encrypted"`），或在非 multipart 单段纯文本正文时识别纯内联 PGP 块；
/// 不再对任意 RFC 822 原文全文正则抓取 armor 替换整封邮件。
pub fn detect_mime_pgp_payload(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() > MAX_PGP_PAYLOAD_BYTES {
        return None;
    }
    let parsed = mail_parser::MessageParser::default().parse(raw)?;
    if let Some(bytes) = find_multipart_encrypted_payload(&parsed, 0) {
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

/// 收件链路总入口：优先检测 PGP/MIME 原文，其次检测纯内联 PGP 正文。
pub fn detect_inbound_payload(body_text: &str, raw_mime: Option<&[u8]>) -> Option<PgpPayload> {
    if let Some(raw) = raw_mime {
        if let Some(bytes) = detect_mime_pgp_payload(raw) {
            return Some(PgpPayload::MimePart(bytes));
        }
        return None;
    }
    extract_pure_inline_armor(body_text).map(PgpPayload::Inline)
}

struct InboundOutcome {
    plain_text: Option<String>,
    status: PgpInboundStatus,
}

impl InboundOutcome {
    fn undecryptable(encrypted: bool, reason: String) -> Self {
        InboundOutcome {
            plain_text: None,
            status: PgpInboundStatus {
                encrypted,
                signature: PgpSignatureState::Unknown,
                summary: format!("OpenPGP 内容未能处理：{reason}"),
                ok: false,
            },
        }
    }
}

/// 解密 + 验签（阻塞调用，应放在 spawn_blocking 中执行）。
fn process_inbound(payload: &PgpPayload, decrypt_enabled: bool) -> InboundOutcome {
    let (ciphertext, encrypted) = match payload {
        PgpPayload::MimePart(bytes) => (bytes.clone(), true),
        PgpPayload::Inline(text) => (text.clone().into_bytes(), true),
    };

    if !decrypt_enabled {
        return InboundOutcome {
            plain_text: Some(
                "(该邮件包含 OpenPGP 加密内容；收件自动解密已在设置中关闭)".to_string(),
            ),
            status: PgpInboundStatus {
                encrypted: true,
                signature: PgpSignatureState::Unknown,
                summary: "检测到 OpenPGP 加密内容（收件自动解密已关闭）".to_string(),
                ok: false,
            },
        };
    }

    let engine = match detect_engine() {
        Ok(engine) => engine,
        Err(e) => return InboundOutcome::undecryptable(encrypted, e),
    };

    if ciphertext.len() > MAX_PGP_PAYLOAD_BYTES {
        return InboundOutcome::undecryptable(encrypted, "载荷过大，已跳过解密".to_string());
    }

    let output = match run_gpg(
        &engine.binary,
        &["--batch", "--no-tty", "--status-fd", "2", "--decrypt"],
        Some(&ciphertext),
    ) {
        Ok(out) => out,
        Err(e) => return InboundOutcome::undecryptable(encrypted, e),
    };

    let decryption_ok = is_decryption_successful(output.status.success(), &output.stderr);
    let plain = output.stdout_string();
    if !decryption_ok || plain.trim().is_empty() {
        let reason = gpg_error_hint(&output.stderr)
            .unwrap_or_else(|| "gpg 解密失败或完整性校验未通过".to_string());
        return InboundOutcome::undecryptable(encrypted, reason);
    }

    let signature = parse_decrypt_status(&output.stderr);
    let summary = match signature {
        PgpSignatureState::Valid => "已解密 · 签名有效".to_string(),
        PgpSignatureState::Invalid => "已解密 · 签名无效（内容可能被篡改）".to_string(),
        PgpSignatureState::MissingKey => "已解密 · 缺少发件人公钥，无法验签".to_string(),
        PgpSignatureState::None => "已解密（无数字签名）".to_string(),
        PgpSignatureState::Unknown => "已解密 · 签名状态未知".to_string(),
    };
    InboundOutcome {
        plain_text: Some(plain),
        status: PgpInboundStatus {
            encrypted: true,
            signature,
            summary,
            ok: true,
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
/// 仅当存在 `GOODSIG` 与 `VALIDSIG` 且不存在任何 `BADSIG` / `ERRSIG` / `EXPSIG` / `EXPKEYSIG` / `REVKEYSIG` 时才判定 `Valid`。
pub fn parse_decrypt_status(status_text: &str) -> PgpSignatureState {
    let mut has_goodsig = false;
    let mut has_validsig = false;
    let mut has_invalid = false;
    let mut has_errsig = false;
    let mut has_no_pubkey = false;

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
            _ => {}
        }
    }

    if has_invalid {
        PgpSignatureState::Invalid
    } else if has_no_pubkey {
        PgpSignatureState::MissingKey
    } else if has_errsig {
        PgpSignatureState::Unknown
    } else if has_goodsig && has_validsig {
        PgpSignatureState::Valid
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
    let Some(payload) = detect_inbound_payload(&body.body_text, raw_mime) else {
        return;
    };
    let outcome = tokio::task::spawn_blocking(move || process_inbound(&payload, decrypt_enabled))
        .await
        .unwrap_or_else(|e| {
            InboundOutcome::undecryptable(true, format!("OpenPGP 处理任务异常: {e}"))
        });
    if let Some(text) = outcome.plain_text {
        body.body_text = text;
        body.body_html = None;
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealPlan {
    /// 加密收件人（邮箱；gpg 自行匹配密钥）。
    pub encrypt_to: Vec<String>,
    /// 签名私钥指纹（`None` 表示不签名）。
    pub sign_fingerprint: Option<String>,
}

/// 发信前置准备：按偏好 + 密钥环计算加密/签名计划（阻塞调用）。
pub fn plan_outbound(
    prefs: &crate::config::AppPreferences,
    sender_email: &str,
    recipients: &[String],
) -> Result<OutboundPreparation, String> {
    let policy = parse_outbound_policy(&prefs.openpgp_outbound_policy);
    let sender_norm = sender_email.trim().to_ascii_lowercase();
    let want_sign = !sender_norm.is_empty()
        && prefs
            .pgp_keys
            .iter()
            .any(|k| k.sign_by_default && k.email.trim().to_ascii_lowercase() == sender_norm);
    let want_encrypt = (!sender_norm.is_empty()
        && prefs
            .pgp_keys
            .iter()
            .any(|k| k.encrypt_by_default && k.email.trim().to_ascii_lowercase() == sender_norm))
        || policy == PgpOutboundPolicy::Require;
    if policy == PgpOutboundPolicy::Never || (!want_sign && !want_encrypt) {
        return Ok(OutboundPreparation {
            plan: None,
            note: None,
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

    let plan = match decision.action {
        OutboundAction::Plain => None,
        OutboundAction::SignOnly => Some(SealPlan {
            encrypt_to: Vec::new(),
            sign_fingerprint: sign_fingerprint.clone(),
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
    Ok(OutboundPreparation {
        plan,
        note: Some(decision.detail).filter(|_| has_plan),
    })
}

fn resolve_recipient_fingerprint(email: &str, keys: &[DiscoveredKey]) -> Option<String> {
    keys.iter()
        .find(|k| k.is_usable() && k.matches_email(email) && is_full_fingerprint(&k.fingerprint))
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
        if is_full_fingerprint(&fp) && keys.iter().any(|k| k.is_usable() && k.fingerprint == fp) {
            return Some(fp);
        }
    }
    keys.iter()
        .find(|k| {
            k.is_usable() && k.matches_email(sender_email) && is_full_fingerprint(&k.fingerprint)
        })
        .map(|k| k.fingerprint.clone())
}

fn resolve_sign_fingerprint(
    prefs: &crate::config::AppPreferences,
    sender_email: &str,
    keys: &[DiscoveredKey],
) -> Option<String> {
    // 先按登记项：邮箱匹配 + 指纹在密钥环中真实存在、可用且含私钥。
    for entry in &prefs.pgp_keys {
        if !entry.sign_by_default {
            continue;
        }
        let entry_email = entry.email.trim().to_ascii_lowercase();
        if entry_email != sender_email.trim().to_ascii_lowercase() {
            continue;
        }
        let fp = normalize_fingerprint(&entry.fingerprint);
        if let Some(k) = keys.iter().find(|k| {
            k.is_usable()
                && k.has_secret
                && is_full_fingerprint(&k.fingerprint)
                && k.fingerprint == fp
        }) {
            return Some(k.fingerprint.clone());
        }
    }
    // 兜底：密钥环里直接绑定发件人邮箱、可用且含私钥的密钥。
    keys.iter()
        .find(|k| {
            k.is_usable()
                && k.has_secret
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

    // 把 Content-Type / Content-Transfer-Encoding / MIME-Version（含折叠续行）
    // 归入实体头；其余信头（From / To / Subject ...）留在外层。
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
                        "content-type" | "content-transfer-encoding" | "mime-version"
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

/// 生成 RFC 3156 `multipart/signed` 信体（纯函数；保留已签名实体尾部换行以免破坏签名）。
pub(crate) fn build_signed_body(entity: &[u8], signature: &str, boundary: &str) -> String {
    let entity_text = String::from_utf8_lossy(entity);
    format!(
        "--{b}\r\n{entity}\r\n--{b}\r\nContent-Type: application/pgp-signature\r\n\r\n{sig}\r\n--{b}--\r\n",
        b = boundary,
        entity = entity_text,
        sig = signature.trim_end_matches(['\r', '\n'])
    )
}

/// 用新的 multipart 信体替换原 MIME 的信体，并重写 Content-Type 头（纯函数）。
/// `headers` 是 [`split_mime_parts`] 剥离实体头之后的外层信头。
pub(crate) fn reassemble_mime(headers: &str, new_content_type: &str, body: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(headers.trim_end_matches(['\r', '\n']).as_bytes());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(b"MIME-Version: 1.0\r\n");
    out.extend_from_slice(new_content_type.as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(body.as_bytes());
    out
}

/// 换行统一为 CRLF（RFC 3156 签名要求；纯函数）。
pub(crate) fn canonicalize_crlf(input: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(input);
    let normalized = text.replace("\r\n", "\n").replace('\n', "\r\n");
    normalized.into_bytes()
}

/// 对整封 MIME 应用签名 / 加密（阻塞调用；stdin/stdout 均为 UTF-8 文本）。
pub fn seal_message(raw: Vec<u8>, plan: &SealPlan) -> Result<Vec<u8>, String> {
    let engine = detect_engine()?;
    let parts = split_mime_parts(&raw)?;
    let headers = parts.headers.as_str();
    let entity = parts.entity;

    if plan.encrypt_to.is_empty() {
        // 仅签名：multipart/signed，第一段为规范化的原始实体。
        let Some(fp) = plan.sign_fingerprint.as_deref() else {
            return Err("签名计划缺少私钥指纹".to_string());
        };
        if fp.starts_with('-') {
            return Err("签名私钥指纹无效".to_string());
        }
        let canonical = canonicalize_crlf(&entity);
        let output = run_gpg(
            &engine.binary,
            &[
                "--batch",
                "--no-tty",
                "--pinentry-mode",
                "loopback",
                "--armor",
                "--digest-algo",
                "SHA256",
                "--local-user",
                fp,
                "--detach-sign",
            ],
            Some(&canonical),
        )
        .map_err(|e| format!("gpg 签名失败：{e}"))?;
        if !output.status.success() {
            return Err(format!(
                "gpg 签名失败：{}",
                gpg_error_hint(&output.stderr).unwrap_or_else(|| "子进程返回非零状态".to_string())
            ));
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
        let mut args: Vec<String> = vec![
            "--batch".into(),
            "--no-tty".into(),
            "--pinentry-mode".into(),
            "loopback".into(),
            "--armor".into(),
            "--trust-model".into(),
            "always".into(),
        ];
        for recipient in &plan.encrypt_to {
            if recipient.trim().is_empty() || recipient.trim().starts_with('-') {
                return Err("加密收件人标识无效".to_string());
            }
            args.push("--recipient".into());
            args.push(recipient.clone());
        }
        if let Some(fp) = plan.sign_fingerprint.as_deref() {
            if fp.starts_with('-') {
                return Err("签名私钥指纹无效".to_string());
            }
            args.push("--digest-algo".into());
            args.push("SHA256".into());
            args.push("--sign".into());
            args.push("--local-user".into());
            args.push(fp.to_string());
        }
        args.push("--encrypt".into());
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = run_gpg(&engine.binary, &arg_refs, Some(&entity))
            .map_err(|e| format!("gpg 加密失败：{e}"))?;
        if !output.status.success() {
            return Err(format!(
                "gpg 加密失败：{}",
                gpg_error_hint(&output.stderr).unwrap_or_else(|| "子进程返回非零状态".to_string())
            ));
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
            &body,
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
            &headers,
            &format!("Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"{boundary}\""),
            &body,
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
        assert!(body.contains("application/pgp-signature"));
        assert!(body.contains("BEGIN PGP SIGNATURE"));
        assert!(body.contains("Content-Type: text/plain"));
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
        assert!(signed.contains("hi\r\n\r\n--bnd123\r\n"), "{signed}");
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
        let mut prefs = crate::config::AppPreferences::default();
        prefs.openpgp_outbound_policy = "auto".into();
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
    }
}
