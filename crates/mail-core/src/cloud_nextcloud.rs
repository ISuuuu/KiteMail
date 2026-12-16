//! 审计第 18 项：Nextcloud 云存储最小闭环（WebDAV 上传 + OCS 公开分享链接）。
//!
//! 与写信界面解耦：界面层在后台线程调用 [`verify_nextcloud`] /
//! [`upload_and_share`]，结果经异步更新回传；纯函数（阈值判断、URL 拼接、
//! 结果解析、过期任务清理）均可单测。凭据由 [`crate::secrets`] 按云账号 ID
//! 存入 Windows 凭据管理器，不落配置文件、不随备份导出。
//!
//! 参考 Linux 原版实现（hylki 415fd1b `src/services/cloud/nextcloud.rs`）：
//! * 上传：`PUT {base}/remote.php/dav/files/{user}/{dir}/{name}`（Basic Auth），
//!   逐级 `MKCOL` 建目录（405 视为已存在），同名文件自动加时间戳改名。
//! * 分享：`POST {base}/ocs/v2.php/apps/files_sharing/api/v1/shares?format=json`，
//!   带 `OCS-APIRequest: true` 头，`shareType=3`（公开链接）、`permissions=1`（只读）。

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use serde_json::Value;

const MB: u64 = 1024 * 1024;

/// 单次 HTTP 请求超时；大文件上传放宽到 30 分钟。
pub(crate) const HTTP_TIMEOUT_SECS: u64 = 30 * 60;
/// 探测/建目录等小请求超时。
pub(crate) const PROBE_TIMEOUT_SECS: u64 = 30;

/// 写信页超阈值附件的处置决策（纯函数 [`cloud_prompt_decision`] 的结果）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudPromptDecision {
    /// 阈值设为 0：自动上传已关闭，保持普通附件。
    Disabled,
    /// 没有已启用且测试可用的 Nextcloud 账号，保持普通附件。
    NoReadyAccount,
    /// 新增附件未超过阈值，保持普通附件。
    BelowThreshold,
    /// 超过阈值且具备条件：提示用户确认后上传并替换为分享链接。
    Prompt,
}

/// 超阈值提示决策：阈值恰好、超过、关闭与无可用账号四种路径都可单测。
pub fn cloud_prompt_decision(
    threshold_mb: u32,
    has_ready_account: bool,
    new_files_bytes_total: u64,
) -> CloudPromptDecision {
    if threshold_mb == 0 {
        return CloudPromptDecision::Disabled;
    }
    if !has_ready_account {
        return CloudPromptDecision::NoReadyAccount;
    }
    if new_files_bytes_total > u64::from(threshold_mb) * MB {
        CloudPromptDecision::Prompt
    } else {
        CloudPromptDecision::BelowThreshold
    }
}

/// 后台上传结果是否已过期（草稿会话已切换）而必须丢弃、不得改动当前写信内容。
pub fn upload_result_is_stale(job_generation: u64, current_generation: u64) -> bool {
    job_generation != current_generation
}

/// 规范化服务地址：去首尾空白与结尾斜杠；`status.php`/`remote.php` 等深层路径
/// 一律裁回站点根，避免用户粘贴完整 WebDAV 地址后重复拼接。
pub fn normalize_base_url(url: &str) -> String {
    let mut base = url.trim().trim_end_matches('/').to_string();
    for marker in [
        "/remote.php/dav",
        "/remote.php/webdav",
        "/remote.php",
        "/ocs/v2.php",
        "/ocs/v1.php",
        "/ocs",
    ] {
        if let Some(idx) = base.to_ascii_lowercase().find(marker) {
            base.truncate(idx);
        }
    }
    base.trim_end_matches('/').to_string()
}

/// 校验并规范化 Nextcloud 服务地址：仅允许合法 `http://` / `https://` URL 且须含有效主机名；
/// 非本地回环主机默认拒绝明文 `http://` 传输凭据。
pub fn validate_base_url(raw: &str) -> Result<String, String> {
    let base = normalize_base_url(raw);
    let parsed = url::Url::parse(&base)
        .map_err(|_| "请填写有效的 Nextcloud 服务器地址（需为 http:// 或 https://）".to_string())?;
    let Some(host) = parsed.host_str() else {
        return Err("Nextcloud 服务器地址仅支持 http:// 或 https:// 协议".to_string());
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Nextcloud 服务器地址仅支持 http:// 或 https:// 协议".to_string());
    }
    if parsed.scheme().eq_ignore_ascii_case("http") && !crate::proxy::is_loopback_host(host) {
        return Err(
            "非本地回环主机禁止通过明文 http:// 传输 Nextcloud 凭据，请改用 https://".to_string(),
        );
    }
    Ok(base)
}

/// 对 URL 路径段做百分号编码（保留 RFC 3986 非保留字符）。
pub fn percent_encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// WebDAV 文件区根路径：`{base}/remote.php/dav/files/{user}`。
pub fn webdav_files_root(base: &str, username: &str) -> String {
    format!(
        "{}/remote.php/dav/files/{}",
        normalize_base_url(base),
        percent_encode_segment(username.trim())
    )
}

/// 远程目录段：逐段编码并保证以 `/` 开头；空目录返回空串。
pub fn encoded_remote_dir(folder: &str) -> String {
    let mut dir = String::new();
    for part in folder.split(['/', '\\']) {
        let part = part.trim();
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            // 上跳目录不安全，直接丢弃该段（最小闭环不提供越权路径）。
            continue;
        }
        dir.push('/');
        dir.push_str(&percent_encode_segment(part));
    }
    dir
}

/// Basic Auth 头值。
pub fn basic_auth_header(username: &str, password: &str) -> String {
    let raw = format!("{}:{}", username.trim(), password);
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
    )
}

/// 构造 OCS `POST /shares` 的 `path` 表单参数（未二次 percent-encode，由表单编码层统一编码）。
pub fn ocs_share_path(remote_dir: &str, remote_name: &str) -> String {
    let parts: Vec<&str> = remote_dir
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect();
    if parts.is_empty() {
        format!("/{remote_name}")
    } else {
        format!("/{}/{remote_name}", parts.join("/"))
    }
}

/// 同名文件已被占用时给文件名加时间戳：`report.pdf` → `report-<stamp>.pdf`。
pub fn stamped_file_name(name: &str, stamp: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
            format!("{stem}-{stamp}.{ext}")
        }
        _ => format!("{name}-{stamp}"),
    }
}

/// 从 OCS `cloud/user` JSON 应答中提取显示名（兼容 `displayname` / `display-name` / `id`）。
pub fn parse_ocs_user_displayname(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let data = v.get("ocs")?.get("data")?;
    let name = data
        .get("displayname")
        .and_then(Value::as_str)
        .or_else(|| data.get("display-name").and_then(Value::as_str))
        .or_else(|| data.get("id").and_then(Value::as_str))
        .unwrap_or("");
    (!name.is_empty()).then(|| name.to_string())
}

/// 从 OCS 分享应答提取公开链接；失败时带上服务端 `meta.message`，并校验链接为合法 `http(s)://`。
pub fn extract_share_url(body: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("无法解析分享应答：{e}"))?;
    let url = v
        .get("ocs")
        .and_then(|ocs| ocs.get("data"))
        .and_then(|data| data.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if url.is_empty() {
        let msg = v
            .get("ocs")
            .and_then(|ocs| ocs.get("meta"))
            .and_then(|meta| meta.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("服务端未返回链接");
        return Err(format!("已上传，但创建分享链接失败：{msg}"));
    }
    let parsed = url::Url::parse(url).map_err(|_| "服务端返回的分享链接格式无效".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("服务端返回的分享链接协议不受支持（仅允许 http/https）".to_string());
    }
    Ok(url.to_string())
}

/// 提取 OCS 分享链接并校验其与配置的 Nextcloud 服务器同源，防止恶意/劫持应答返回跨源钓鱼链接。
pub fn extract_share_url_for_base(base: &str, body: &str) -> Result<String, String> {
    let url = extract_share_url(body)?;
    let base_parsed =
        url::Url::parse(base).map_err(|_| "Nextcloud 服务器地址格式无效".to_string())?;
    let share_parsed =
        url::Url::parse(&url).map_err(|_| "服务端返回的分享链接格式无效".to_string())?;
    let same_origin = share_parsed
        .scheme()
        .eq_ignore_ascii_case(base_parsed.scheme())
        && share_parsed.host() == base_parsed.host()
        && share_parsed.port_or_known_default() == base_parsed.port_or_known_default();
    if !same_origin {
        return Err("服务端返回的分享链接与配置的 Nextcloud 服务器不同源，已拦截".to_string());
    }
    Ok(url)
}

/// 人类可读的文件大小（与写信附件列表观感一致）。
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn escape_markdown_link_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    for ch in label.chars() {
        match ch {
            '[' | ']' | '(' | ')' => {
                out.push('\\');
                out.push(ch);
            }
            '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_markdown_link_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for ch in url.chars() {
        match ch {
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            '[' => out.push_str("%5B"),
            ']' => out.push_str("%5D"),
            '\r' | '\n' => {}
            _ => out.push(ch),
        }
    }
    out
}

/// 插入草稿正文末尾的分享链接行（纯文本格式）。
pub fn compose_link_line(file_name: &str, url: &str, size_bytes: u64) -> String {
    format!(
        "📎 [{}]({})（{}，云盘分享链接，只读）",
        escape_markdown_link_label(file_name),
        escape_markdown_link_url(url),
        human_size(size_bytes)
    )
}

/// 上传并分享的产物：远端文件名、字节数与公开链接。
#[derive(Clone, Debug)]
pub struct ShareOutcome {
    pub file_name: String,
    pub size_bytes: u64,
    pub url: String,
}

pub(crate) fn http_agent(target_url: &str, timeout_secs: u64) -> ureq::Agent {
    let (builder, _) = crate::proxy::agent_builder(target_url);
    builder
        .timeout(Duration::from_secs(timeout_secs))
        .redirects(0)
        .build()
}

pub(crate) fn http_err(what: &str, err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => format!("{what}失败（HTTP {code}）"),
        ureq::Error::Transport(t) => format!("{what}失败：{}", t),
    }
}

pub(crate) fn ensure_2xx(what: &str, resp: ureq::Response) -> Result<ureq::Response, String> {
    if (200..300).contains(&resp.status()) {
        Ok(resp)
    } else {
        Err(format!("{what}失败（HTTP {}）", resp.status()))
    }
}

/// 探测 Nextcloud 账号：请求 OCS `cloud/user` 端点，成功返回显示名。
pub fn verify_nextcloud(base: &str, username: &str, password: &str) -> Result<String, String> {
    if normalize_base_url(base).is_empty() || username.trim().is_empty() || password.is_empty() {
        return Err("请先填写服务器地址、用户名和密码（应用密码）".to_string());
    }
    let base = validate_base_url(base)?;
    let url = format!("{base}/ocs/v2.php/cloud/user?format=json");
    let resp = http_agent(&url, PROBE_TIMEOUT_SECS)
        .get(&url)
        .set("Authorization", &basic_auth_header(username, password))
        .set("OCS-APIRequest", "true")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(401, _) => "连接失败：用户名或密码（应用密码）不正确".to_string(),
            other => http_err("连接", other),
        })?;
    let body = ensure_2xx("连接", resp)?
        .into_string()
        .map_err(|e| format!("无法读取服务端应答：{e}"))?;
    parse_ocs_user_displayname(&body)
        .ok_or_else(|| "服务端有应答，但不是 Nextcloud 格式，请确认地址指向站点根目录".to_string())
}

/// 先打开本地文件句柄再读取其元信息并校验为普通文件，消除 `metadata` 与 `open` 之间的 TOCTOU。
pub(crate) fn open_local_file_with_meta(
    path: &Path,
) -> Result<(std::fs::File, String, u64), String> {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "文件没有可用的文件名".to_string())?;
    let file = std::fs::File::open(path).map_err(|e| format!("无法读取文件 {name}：{e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("无法读取文件 {name}：{e}"))?;
    if !meta.is_file() {
        return Err(format!("只能上传普通文件：{name}"));
    }
    let size = meta.len();
    Ok((file, name, size))
}

/// 上传 `path` 到账号的远程目录并创建只读公开分享链接。
///
/// 使用 `If-None-Match: *` 消除 HEAD-then-PUT 竞态，同名冲突（412）时自动加时间戳改名。
pub fn upload_and_share(
    base: &str,
    username: &str,
    remote_dir: &str,
    password: &str,
    path: &Path,
) -> Result<ShareOutcome, String> {
    use std::io::{Seek, SeekFrom};

    if normalize_base_url(base).is_empty() || username.trim().is_empty() || password.is_empty() {
        return Err("云账号配置不完整：缺少服务器地址、用户名或密码".to_string());
    }
    let base = validate_base_url(base)?;
    let (mut file, name, size) = open_local_file_with_meta(path)?;
    let root = webdav_files_root(&base, username);
    let authz = basic_auth_header(username, password);
    let dir = encoded_remote_dir(remote_dir);
    let probe_agent = http_agent(&base, PROBE_TIMEOUT_SECS);
    let upload_agent = http_agent(&base, HTTP_TIMEOUT_SECS);

    make_folders(&probe_agent, &root, &dir, &authz)?;

    let mut remote_name = name.clone();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut uploaded = false;
    for attempt in 0..4 {
        if attempt > 0 {
            file.seek(SeekFrom::Start(0))
                .map_err(|e| format!("重置本地文件读取位置失败：{e}"))?;
            let unique_stamp = if attempt == 1 {
                stamp.clone()
            } else {
                format!("{stamp}-{attempt}")
            };
            remote_name = stamped_file_name(&name, &unique_stamp);
        }
        let target = format!("{root}{dir}/{}", percent_encode_segment(&remote_name));
        match upload_agent
            .put(&target)
            .set("Authorization", &authz)
            .set("If-None-Match", "*")
            .set("Content-Length", &size.to_string())
            .set("Content-Type", "application/octet-stream")
            .send(&mut file)
        {
            Ok(resp) => {
                ensure_2xx(&format!("上传 {name}"), resp)?;
                uploaded = true;
                break;
            }
            Err(ureq::Error::Status(412, _)) if attempt < 3 => continue,
            Err(e) => return Err(http_err(&format!("上传 {name}"), e)),
        }
    }
    if !uploaded {
        return Err(format!("上传 {name}失败：云端同名文件冲突"));
    }

    // OCS 公开链接：shareType=3 公开、permissions=1 只读；传未二次编码的规范路径。
    let share_path = ocs_share_path(remote_dir, &remote_name);
    let share_resp = probe_agent
        .post(&format!(
            "{base}/ocs/v2.php/apps/files_sharing/api/v1/shares?format=json"
        ))
        .set("Authorization", &authz)
        .set("OCS-APIRequest", "true")
        .send_form(&[
            ("path", share_path.as_str()),
            ("shareType", "3"),
            ("permissions", "1"),
        ])
        .map_err(|e| http_err("已上传，但创建分享链接", e))?;
    let share_body = ensure_2xx("已上传，但创建分享链接", share_resp)?
        .into_string()
        .map_err(|e| format!("已上传，但无法读取分享应答：{e}"))?;
    let url = extract_share_url_for_base(&base, &share_body)?;
    Ok(ShareOutcome {
        file_name: remote_name,
        size_bytes: size,
        url,
    })
}

/// 逐级 `MKCOL` 建目录（405 = 已存在，视为成功）。
pub(crate) fn make_folders(
    agent: &ureq::Agent,
    root: &str,
    dir: &str,
    authz: &str,
) -> Result<(), String> {
    let mut built = String::new();
    for part in dir.split('/').filter(|p| !p.is_empty()) {
        built.push('/');
        built.push_str(part);
        match agent
            .request("MKCOL", &format!("{root}{built}"))
            .set("Authorization", authz)
            .call()
        {
            Ok(resp) => {
                ensure_2xx("创建云端目录", resp)?;
            }
            Err(ureq::Error::Status(405, _)) => {}
            Err(e) => return Err(http_err("创建云端目录", e)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_normalization_trims_deep_paths() {
        assert_eq!(
            normalize_base_url(" https://cloud.example.com/ "),
            "https://cloud.example.com"
        );
        assert_eq!(
            normalize_base_url("https://cloud.example.com/remote.php/dav/files/alice"),
            "https://cloud.example.com"
        );
        assert_eq!(
            normalize_base_url("https://cloud.example.com/ocs/v2.php/cloud/user"),
            "https://cloud.example.com"
        );
        assert_eq!(normalize_base_url("   "), "");
    }

    #[test]
    fn webdav_root_and_dir_segments_are_encoded() {
        assert_eq!(
            webdav_files_root("https://cloud.example.com/", "Alice Chen"),
            "https://cloud.example.com/remote.php/dav/files/Alice%20Chen"
        );
        assert_eq!(encoded_remote_dir(""), "");
        assert_eq!(
            encoded_remote_dir("邮件附件"),
            "/%E9%82%AE%E4%BB%B6%E9%99%84%E4%BB%B6"
        );
        assert_eq!(encoded_remote_dir("a/b/../c\\"), "/a/b/c");
        assert_eq!(encoded_remote_dir("/x//y/./"), "/x/y");
    }

    #[test]
    fn basic_auth_header_encodes_credentials() {
        use base64::Engine as _;
        let expected = base64::engine::general_purpose::STANDARD.encode(b"alice:s3cret");
        assert_eq!(
            basic_auth_header("alice", "s3cret"),
            format!("Basic {expected}")
        );
    }

    #[test]
    fn stamped_name_keeps_extension() {
        assert_eq!(
            stamped_file_name("report.pdf", "20260101-080000"),
            "report-20260101-080000.pdf"
        );
        assert_eq!(
            stamped_file_name("noext", "20260101-080000"),
            "noext-20260101-080000"
        );
    }

    #[test]
    fn threshold_decision_covers_exact_over_off_and_no_account() {
        let mb = 25u32;
        let exactly = 25 * MB;
        let over = exactly + 1;
        assert_eq!(
            cloud_prompt_decision(mb, true, exactly),
            CloudPromptDecision::BelowThreshold
        );
        assert_eq!(
            cloud_prompt_decision(mb, true, over),
            CloudPromptDecision::Prompt
        );
        assert_eq!(
            cloud_prompt_decision(0, true, over),
            CloudPromptDecision::Disabled
        );
        assert_eq!(
            cloud_prompt_decision(mb, false, over),
            CloudPromptDecision::NoReadyAccount
        );
    }

    #[test]
    fn stale_results_are_detected_by_generation() {
        assert!(upload_result_is_stale(3, 4));
        assert!(!upload_result_is_stale(4, 4));
    }

    #[test]
    fn ocs_user_parse_accepts_displayname_variants_and_rejects_garbage() {
        let v = r#"{"ocs":{"meta":{"status":"ok"},"data":{"displayname":"张三","id":"zhang"}}}"#;
        assert_eq!(parse_ocs_user_displayname(v).as_deref(), Some("张三"));
        let legacy = r#"{"ocs":{"data":{"display-name":"Li Si"}}}"#;
        assert_eq!(parse_ocs_user_displayname(legacy).as_deref(), Some("Li Si"));
        let by_id = r#"{"ocs":{"data":{"id":"zhang"}}}"#;
        assert_eq!(parse_ocs_user_displayname(by_id).as_deref(), Some("zhang"));
        assert_eq!(parse_ocs_user_displayname("not json"), None);
        assert_eq!(parse_ocs_user_displayname(r#"{"ocs":{"data":{}}}"#), None);
    }

    #[test]
    fn share_url_extraction_reports_server_message() {
        let ok = r#"{"ocs":{"data":{"url":"https://cloud.example.com/s/abc123"}}}"#;
        assert_eq!(
            extract_share_url(ok).unwrap(),
            "https://cloud.example.com/s/abc123"
        );
        let err = r#"{"ocs":{"meta":{"message":"Wrong share type"}}}"#;
        assert!(extract_share_url(err)
            .unwrap_err()
            .contains("Wrong share type"));
        assert!(extract_share_url("broken").is_err());
    }

    #[test]
    fn link_line_contains_name_url_and_size() {
        let line = compose_link_line("report.pdf", "https://c.example.com/s/abc", 2_300_000);
        assert!(line.contains("report.pdf"));
        assert!(line.contains("https://c.example.com/s/abc"));
        assert!(line.contains("2.2 MB"));
    }

    #[test]
    fn human_size_units_progress() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(25 * MB), "25.0 MB");
    }

    #[test]
    fn validates_urls_avoids_double_encoding_and_escapes_markdown() {
        assert_eq!(
            validate_base_url("https://cloud.example.com/remote.php/dav").unwrap(),
            "https://cloud.example.com"
        );
        assert!(validate_base_url("file:///c:/secret").is_err());
        assert!(validate_base_url("ftp://cloud.example.com").is_err());

        assert_eq!(
            ocs_share_path("邮件附件/2026", "report 1.pdf"),
            "/邮件附件/2026/report 1.pdf"
        );
        assert_eq!(ocs_share_path("", "report 1.pdf"), "/report 1.pdf");

        let bad_scheme = r#"{"ocs":{"data":{"url":"javascript:alert(1)"}}}"#;
        assert!(extract_share_url(bad_scheme).is_err());

        let same_origin_ok = r#"{"ocs":{"data":{"url":"https://cloud.example.com:443/s/abc"}}}"#;
        assert!(extract_share_url_for_base("https://cloud.example.com", same_origin_ok).is_ok());
        let cross_origin = r#"{"ocs":{"data":{"url":"https://evil.example.com/s/abc"}}}"#;
        assert!(extract_share_url_for_base("https://cloud.example.com", cross_origin).is_err());
        let downgrade = r#"{"ocs":{"data":{"url":"http://cloud.example.com/s/abc"}}}"#;
        assert!(extract_share_url_for_base("https://cloud.example.com", downgrade).is_err());

        let dir = std::env::temp_dir().join(format!("kitemail-nc-dir-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        assert!(open_local_file_with_meta(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);

        let escaped = compose_link_line("a[b](c).pdf", "https://c.example.com/s/(x)[y]", 1024);
        assert!(escaped.contains(r"a\[b\]\(c\).pdf"));
        assert!(escaped.contains("https://c.example.com/s/%28x%29%5By%5D"));
    }
}
