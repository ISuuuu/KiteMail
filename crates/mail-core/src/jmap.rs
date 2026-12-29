//! JMAP client (RFC 8620 / RFC 8621) over HTTPS (`ureq` + `serde_json`).
//!
//! # 模块接线状态与边界说明
//! - **当前状态**：已开放并接入 `worker` 与账号向导 UI（支持会话发现、同步、读写操作与发信投递）。
//! - **安全与代理边界**：
//!   - 全部 HTTP 请求经 [`crate::proxy::agent_builder`] 路由系统/手动代理，强制 `.redirects(0)` 禁止跨源重定向泄露凭据；
//!   - `apiUrl`、`downloadUrl`、`uploadUrl` 统一校验同源且禁止内嵌凭据与非回环明文 `http://`；
//!   - URI 模板参数（`accountId`、`blobId`、`name`、`type`）执行严格合法性校验与 RFC 3986 编码，防止路径穿越与 query 注入；
//!   - JSON 响应与 Blob 下载均施加有界读取上限，防止恶意大响应导致 OOM；
//!   - 任何错误消息与 `Debug` 输出均不回显认证凭据。

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cache::{CachedAttachmentInput, CachedHeaderInput, RemoteFolder};
use crate::{FetchedMessageBody, AUTO_CACHE_ATTACHMENT_MAX_BYTES};

/// 内联 `cid:` 图片自动内嵌大小上限（2 MiB）。
const MAX_INLINE_CID_BYTES: usize = 2 * 1024 * 1024;
/// 搜索索引正文抓取上限（128 KiB）。
const MAX_INDEX_TEXT_BYTES: usize = 128 * 1024;

/// JMAP JSON 响应（会话发现与 RPC）读取上限：16 MiB。
pub const MAX_JMAP_JSON_BYTES: usize = 16 * 1024 * 1024;
/// JMAP Blob 下载与上传大小上限：32 MiB。
pub const MAX_JMAP_BLOB_BYTES: usize = 32 * 1024 * 1024;
/// 单段正文 `bodyValues` 服务端截断建议上限：2 MiB。
const MAX_JMAP_BODY_VALUE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JmapSession {
    pub api_url: String,
    pub download_url: String,
    pub upload_url: String,
    pub account_id: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapMailbox {
    pub id: String,
    pub name: String,
    pub role: Option<String>,
    pub total_emails: u64,
    pub unread_emails: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapEmailSummary {
    pub id: String,
    pub blob_id: String,
    pub thread_id: String,
    pub subject: String,
    pub from: String,
    pub received_at: String,
    pub preview: String,
    pub unread: bool,
    pub flagged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapEmailAddress {
    pub name: Option<String>,
    pub email: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapBodyPart {
    pub part_id: Option<String>,
    pub blob_id: Option<String>,
    pub size: u64,
    pub name: Option<String>,
    pub mime_type: String,
    pub charset: Option<String>,
    pub disposition: Option<String>,
    pub cid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapBodyValue {
    pub value: String,
    pub is_encoding_problem: bool,
    pub is_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapIdentity {
    pub id: String,
    pub name: String,
    pub email: String,
    #[serde(default)]
    pub reply_to: Vec<JmapEmailAddress>,
    #[serde(default)]
    pub may_delete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapEmail {
    pub id: String,
    pub blob_id: String,
    pub thread_id: String,
    pub mailbox_ids: HashMap<String, bool>,
    pub keywords: HashMap<String, bool>,
    pub subject: String,
    pub from: Vec<JmapEmailAddress>,
    pub to: Vec<JmapEmailAddress>,
    pub cc: Vec<JmapEmailAddress>,
    pub received_at: String,
    pub preview: String,
    pub has_attachment: bool,
    #[serde(default)]
    pub message_id: Vec<String>,
    #[serde(default)]
    pub in_reply_to: Vec<String>,
    #[serde(default)]
    pub references: Vec<String>,
    pub text_body: Vec<JmapBodyPart>,
    pub html_body: Vec<JmapBodyPart>,
    pub attachments: Vec<JmapBodyPart>,
    pub body_values: HashMap<String, JmapBodyValue>,
    #[serde(default)]
    pub headers: Vec<JmapHeader>,
}

impl JmapEmail {
    /// 转换为轻量摘要结构，兼容既有列表视图字段。
    pub fn to_summary(&self) -> JmapEmailSummary {
        let (unread, flagged) = parse_keywords(&self.keywords);
        JmapEmailSummary {
            id: self.id.clone(),
            blob_id: self.blob_id.clone(),
            thread_id: self.thread_id.clone(),
            subject: self.subject.clone(),
            from: format_email_addresses(&self.from),
            received_at: self.received_at.clone(),
            preview: self.preview.clone(),
            unread,
            flagged,
        }
    }

    /// 提取第一段可用的纯文本正文内容（来自 `bodyValues`）。
    pub fn text_body_content(&self) -> Option<String> {
        extract_body_content(&self.text_body, &self.body_values)
    }

    /// 提取第一段可用的 HTML 正文内容（来自 `bodyValues`）。
    pub fn html_body_content(&self) -> Option<String> {
        extract_body_content(&self.html_body, &self.body_values)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapEmailQueryResult {
    pub account_id: String,
    pub query_state: String,
    pub can_calculate_changes: bool,
    pub position: u64,
    pub total: Option<u64>,
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapEmailGetResult {
    pub account_id: String,
    pub state: String,
    pub list: Vec<JmapEmail>,
    pub not_found: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JmapEmailUpdate {
    pub seen: Option<bool>,
    pub flagged: Option<bool>,
    /// 替换邮件所属邮箱列表（用于移动邮件到目标邮箱）。
    pub move_to_mailboxes: Option<Vec<String>>,
    /// 额外关键词更新（`true` 置位，`false` 清除）。
    pub extra_keywords: BTreeMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapSetError {
    pub error_type: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapSetResult {
    pub account_id: String,
    pub old_state: Option<String>,
    pub new_state: Option<String>,
    pub created: HashMap<String, Value>,
    pub updated: Vec<String>,
    pub destroyed: Vec<String>,
    pub not_created: HashMap<String, JmapSetError>,
    pub not_updated: HashMap<String, JmapSetError>,
    pub not_destroyed: HashMap<String, JmapSetError>,
}

impl JmapSetResult {
    /// 当存在未创建/未更新/未销毁条目时返回可读错误。
    pub fn ensure_all_succeeded(&self) -> Result<(), String> {
        if let Some((id, err)) = self.not_created.iter().next() {
            return Err(format_set_error("创建", id, err));
        }
        if let Some((id, err)) = self.not_updated.iter().next() {
            return Err(format_set_error("更新", id, err));
        }
        if let Some((id, err)) = self.not_destroyed.iter().next() {
            return Err(format_set_error("销毁", id, err));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapChangesResult {
    pub account_id: String,
    pub old_state: String,
    pub new_state: String,
    pub has_more_changes: bool,
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub destroyed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapUploadResult {
    pub account_id: String,
    pub blob_id: String,
    pub content_type: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapOutgoingAttachment {
    pub blob_id: String,
    pub mime_type: String,
    pub name: String,
    pub disposition: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapSubmitEmailRequest {
    /// 新建邮件初始挂载的邮箱 ID（如草稿箱或已发送）。
    pub mailbox_id: String,
    /// 投递成功后自动迁移的目标邮箱 ID（通常为已发送邮箱）。
    pub sent_mailbox_id: Option<String>,
    /// JMAP 发件身份 ID（可选，服务端支持按身份发信时传入）。
    pub identity_id: Option<String>,
    pub from: Vec<JmapEmailAddress>,
    pub to: Vec<JmapEmailAddress>,
    pub cc: Vec<JmapEmailAddress>,
    pub bcc: Vec<JmapEmailAddress>,
    pub reply_to: Vec<JmapEmailAddress>,
    pub subject: String,
    pub text_body: String,
    pub html_body: Option<String>,
    pub attachments: Vec<JmapOutgoingAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapSubmitEmailResult {
    pub email_id: String,
    pub submission_id: String,
    pub thread_id: Option<String>,
    pub send_at: Option<String>,
}

fn validate_auth_header(auth_header: &str) -> Result<&str, String> {
    if auth_header.trim().is_empty() {
        return Err("JMAP 认证头不能为空".to_string());
    }
    if auth_header
        .chars()
        .any(|c| matches!(c, '\r' | '\n' | '\0') || c.is_control())
    {
        return Err("JMAP 认证头包含非法控制字符".to_string());
    }
    Ok(auth_header)
}

fn validate_header_value<'a>(value: &'a str, label: &str) -> Result<&'a str, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("JMAP {label} 不能为空"));
    }
    if trimmed
        .chars()
        .any(|c| matches!(c, '\r' | '\n' | '\0') || c.is_control())
    {
        return Err(format!("JMAP {label} 包含非法控制字符"));
    }
    Ok(trimmed)
}

/// 校验 JMAP 服务器 URL（允许 `https://`，仅回环允许 `http://`，禁止内嵌凭据与空白控制字符）。
pub fn validate_jmap_url(raw_url: &str) -> Result<String, String> {
    validate_jmap_endpoint(raw_url).map(|u| u.to_string())
}

/// 构造 JMAP HTTP `Authorization` 头：
/// - `username` 为空时按 Bearer Token 处理（自动剥离多余的 `Bearer ` 前缀）；
/// - `username` 非空时按 HTTP Basic Auth（`username:secret`）处理。
pub fn build_auth_header(username: &str, secret: &str) -> Result<String, String> {
    let trimmed_secret = secret.trim();
    if trimmed_secret.is_empty() {
        return Err("请输入 JMAP 访问令牌或密码".to_string());
    }
    if secret
        .chars()
        .any(|c| matches!(c, '\r' | '\n' | '\0') || c.is_control())
    {
        return Err("JMAP 凭据包含非法控制字符".to_string());
    }
    let trimmed_user = username.trim();
    if trimmed_user.is_empty() {
        let token = if trimmed_secret
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
        {
            trimmed_secret[7..].trim()
        } else {
            trimmed_secret
        };
        if token.is_empty() {
            return Err("请输入有效的 JMAP Bearer Token".to_string());
        }
        return Ok(format!("Bearer {token}"));
    }
    if trimmed_user
        .chars()
        .any(|c| matches!(c, '\r' | '\n' | '\0' | ':') || c.is_control())
    {
        return Err("JMAP 用户名包含非法字符".to_string());
    }
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(format!("{trimmed_user}:{secret}"));
    Ok(format!("Basic {encoded}"))
}

fn validate_jmap_endpoint(raw_url: &str) -> Result<url::Url, String> {
    let trimmed = raw_url.trim();
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("JMAP 端点地址包含非法空白或控制字符".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| "JMAP 端点地址格式无效".to_string())?;
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return Err("JMAP 端点缺少主机名".to_string());
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("JMAP 端点禁止内嵌凭据".to_string());
    }
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if crate::proxy::is_loopback_host(host) => Ok(parsed),
        "http" => Err("JMAP 非回环端点禁止使用明文 http://，请改用 https://".to_string()),
        _ => Err("JMAP 端点仅支持 https:// 协议".to_string()),
    }
}

/// 剥离/替换 URI 模板占位符 `{...}` 后返回可解析 URL，禁止在协议或主机部分使用占位符。
fn strip_template_placeholders(raw_template: &str, field_name: &str) -> Result<String, String> {
    let trimmed = raw_template.trim();
    if trimmed.is_empty() {
        return Err(format!("JMAP {field_name} 不能为空"));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("JMAP {field_name} 包含非法空白或控制字符"));
    }
    let Some(scheme_end) = trimmed.find("://") else {
        return Err(format!("JMAP {field_name} 地址格式无效"));
    };
    let authority_start = scheme_end + 3;
    let authority_end = trimmed[authority_start..]
        .find(['/', '?', '#'])
        .map(|idx| authority_start + idx)
        .unwrap_or(trimmed.len());
    if trimmed[..authority_end].contains(['{', '}']) {
        return Err(format!(
            "JMAP {field_name} 禁止在协议、凭据或主机部分使用模板占位符"
        ));
    }

    let mut out = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                let mut has_inner = false;
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '}' {
                        closed = true;
                        break;
                    }
                    if inner == '{' {
                        return Err(format!("JMAP {field_name} 包含非法嵌套模板占位符"));
                    }
                    has_inner = true;
                }
                if !closed || !has_inner {
                    return Err(format!("JMAP {field_name} 包含未闭合或空的模板占位符"));
                }
                out.push_str("placeholder");
            }
            '}' => return Err(format!("JMAP {field_name} 包含多余的模板结束符")),
            _ => out.push(ch),
        }
    }
    Ok(out)
}

fn ensure_same_origin_for(
    base: &url::Url,
    target: &str,
    field_name: &str,
) -> Result<url::Url, String> {
    let parsed = validate_jmap_endpoint(target)?;
    let same = parsed.scheme().eq_ignore_ascii_case(base.scheme())
        && parsed.host() == base.host()
        && parsed.port_or_known_default() == base.port_or_known_default();
    if !same {
        return Err(format!("已拦截跨源或协议降级的 JMAP {field_name}"));
    }
    Ok(parsed)
}

fn ensure_same_origin(base: &url::Url, target: &str) -> Result<url::Url, String> {
    ensure_same_origin_for(base, target, "apiUrl")
}

fn ensure_template_same_origin(
    base: &url::Url,
    template: &str,
    field_name: &str,
) -> Result<url::Url, String> {
    let stripped = strip_template_placeholders(template, field_name)?;
    ensure_same_origin_for(base, &stripped, field_name)
}

fn percent_encode_rfc3986(input: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'
        ) {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn validate_and_encode_id_param(value: &str, label: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err(format!("JMAP {label} 参数不能为空"));
    }
    if value == "." || value == ".." || value.contains("..") {
        return Err(format!("JMAP {label} 参数包含非法路径穿越序列"));
    }
    if value.chars().any(|c| {
        c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '&' | '=' | '%')
    }) {
        return Err(format!("JMAP {label} 参数包含非法路径或查询分隔字符"));
    }
    Ok(percent_encode_rfc3986(value))
}

fn validate_and_encode_name_param(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err("JMAP 下载文件名不能为空".to_string());
    }
    if value == "." || value == ".." || value.contains("..") {
        return Err("JMAP 下载文件名包含非法路径穿越序列".to_string());
    }
    if value
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '&' | '%'))
    {
        return Err("JMAP 下载文件名包含非法路径或查询分隔字符".to_string());
    }
    Ok(percent_encode_rfc3986(value))
}

fn validate_and_encode_type_param(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, '?' | '#' | '&' | '=' | '\\' | '%'))
    {
        return Err("JMAP MIME type 参数包含非法查询或控制字符".to_string());
    }
    Ok(percent_encode_rfc3986(trimmed))
}

/// 安全展开 `uploadUrl`（替换 `{accountId}` 并执行严格同源校验）。
pub fn expand_upload_url(session: &JmapSession) -> Result<String, String> {
    let api = validate_jmap_endpoint(&session.api_url)?;
    ensure_template_same_origin(&api, &session.upload_url, "uploadUrl")?;
    let encoded_account = validate_and_encode_id_param(&session.account_id, "accountId")?;
    let expanded = session
        .upload_url
        .trim()
        .replace("{accountId}", &encoded_account);
    if expanded.contains(['{', '}']) {
        return Err("JMAP uploadUrl 包含未识别的模板占位符".to_string());
    }
    ensure_same_origin_for(&api, &expanded, "uploadUrl")?;
    Ok(expanded)
}

/// 安全展开 `downloadUrl`（替换 `{accountId}`、`{blobId}`、`{name}`、`{type}` 并执行严格同源校验）。
pub fn expand_download_url(
    session: &JmapSession,
    blob_id: &str,
    name: &str,
    content_type: &str,
) -> Result<String, String> {
    let api = validate_jmap_endpoint(&session.api_url)?;
    ensure_template_same_origin(&api, &session.download_url, "downloadUrl")?;
    let encoded_account = validate_and_encode_id_param(&session.account_id, "accountId")?;
    let encoded_blob = validate_and_encode_id_param(blob_id, "blobId")?;
    let encoded_name = validate_and_encode_name_param(name)?;
    let encoded_type = validate_and_encode_type_param(content_type)?;

    let mut expanded = session
        .download_url
        .trim()
        .replace("{accountId}", &encoded_account)
        .replace("{blobId}", &encoded_blob)
        .replace("{name}", &encoded_name);

    if expanded.contains("{?type}") {
        let replacement = if encoded_type.is_empty() {
            String::new()
        } else {
            format!("?type={encoded_type}")
        };
        expanded = expanded.replace("{?type}", &replacement);
    }
    if expanded.contains("{type}") {
        let fallback_type = if encoded_type.is_empty() {
            "application%2Foctet-stream"
        } else {
            &encoded_type
        };
        expanded = expanded.replace("{type}", fallback_type);
    }

    if expanded.contains(['{', '}']) {
        return Err("JMAP downloadUrl 包含未识别的模板占位符".to_string());
    }
    ensure_same_origin_for(&api, &expanded, "downloadUrl")?;
    Ok(expanded)
}

fn jmap_agent(target_url: &str, timeout: Duration) -> Result<ureq::Agent, String> {
    let parsed = validate_jmap_endpoint(target_url)?;
    let (builder, _) = crate::proxy::agent_builder(parsed.as_str());
    Ok(builder
        .https_only(parsed.scheme().eq_ignore_ascii_case("https"))
        .redirects(0)
        .timeout(timeout)
        .build())
}

fn format_jmap_http_error(context: &str, err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => format!("{context} (HTTP {code})"),
        ureq::Error::Transport(t) => format!("{context}: 网络传输错误 ({:?})", t.kind()),
    }
}

fn read_bytes_bounded(
    resp: ureq::Response,
    max_bytes: usize,
    context: &str,
) -> Result<Vec<u8>, String> {
    let status = resp.status();
    if !(200..300).contains(&status) {
        return Err(format!("{context} (HTTP {status})"));
    }
    if let Some(len) = resp
        .header("Content-Length")
        .and_then(|raw| raw.trim().parse::<u64>().ok())
    {
        if len > max_bytes as u64 {
            return Err(format!("{context}: 响应体超过 {max_bytes} 字节安全上限"));
        }
    }
    let mut buf = Vec::new();
    resp.into_reader()
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("{context}: 读取响应体失败: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("{context}: 响应体超过 {max_bytes} 字节安全上限"));
    }
    Ok(buf)
}

fn read_json_bounded(
    resp: ureq::Response,
    max_bytes: usize,
    context: &str,
) -> Result<Value, String> {
    let bytes = read_bytes_bounded(resp, max_bytes, context)?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{context}: JSON 解析失败: {e}"))
}

pub fn discover_session(base_url: &str, bearer_or_basic_auth: &str) -> Result<JmapSession, String> {
    let auth = validate_auth_header(bearer_or_basic_auth)?;
    let base = validate_jmap_endpoint(base_url)?;
    let trimmed = base.as_str().trim_end_matches('/');
    let url = if base
        .path()
        .trim_end_matches('/')
        .ends_with("/.well-known/jmap")
    {
        trimmed.to_string()
    } else {
        format!("{trimmed}/.well-known/jmap")
    };
    let agent = jmap_agent(&url, Duration::from_secs(15))?;
    let resp = agent
        .get(&url)
        .set("Authorization", auth)
        .set("Accept", "application/json")
        .call()
        .map_err(|e| format_jmap_http_error("JMAP 会话发现失败", e))?;
    let body = read_json_bounded(resp, MAX_JMAP_JSON_BYTES, "JMAP 会话 JSON 解析失败")?;
    parse_session_for_base(&body, base_url)
}

pub fn parse_session_for_base(body: &Value, base_url: &str) -> Result<JmapSession, String> {
    let base = validate_jmap_endpoint(base_url)?;
    let session = parse_session(body)?;
    ensure_same_origin(&base, &session.api_url)?;
    if !session.download_url.trim().is_empty() {
        ensure_template_same_origin(&base, &session.download_url, "downloadUrl")?;
    }
    if !session.upload_url.trim().is_empty() {
        ensure_template_same_origin(&base, &session.upload_url, "uploadUrl")?;
    }
    Ok(session)
}

pub fn parse_session(body: &Value) -> Result<JmapSession, String> {
    let api_url = body
        .get("apiUrl")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "JMAP 会话缺少 apiUrl".to_string())?
        .to_string();
    validate_jmap_endpoint(&api_url)?;
    let download_url = body
        .get("downloadUrl")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if !download_url.trim().is_empty() {
        let stripped = strip_template_placeholders(&download_url, "downloadUrl")?;
        validate_jmap_endpoint(&stripped)?;
    }
    let upload_url = body
        .get("uploadUrl")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if !upload_url.trim().is_empty() {
        let stripped = strip_template_placeholders(&upload_url, "uploadUrl")?;
        validate_jmap_endpoint(&stripped)?;
    }
    let primary_mail = body
        .pointer("/primaryAccounts/urn:ietf:params:jmap:mail")
        .and_then(|v| v.as_str())
        .or_else(|| {
            body.get("accounts")
                .and_then(|a| a.as_object())
                .and_then(|m| m.keys().next().map(String::as_str))
        })
        .ok_or_else(|| "JMAP 会话缺少主邮件账号".to_string())?
        .to_string();
    let capabilities = body
        .get("capabilities")
        .and_then(|c| c.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    Ok(JmapSession {
        api_url,
        download_url,
        upload_url,
        account_id: primary_mail,
        capabilities,
    })
}

pub fn jmap_call_for_base(
    session: &JmapSession,
    base_url: &str,
    auth_header: &str,
    method_calls: Vec<Value>,
) -> Result<Value, String> {
    let base = validate_jmap_endpoint(base_url)?;
    ensure_same_origin(&base, &session.api_url)?;
    jmap_call(session, auth_header, method_calls)
}

pub fn jmap_call(
    session: &JmapSession,
    auth_header: &str,
    method_calls: Vec<Value>,
) -> Result<Value, String> {
    let auth = validate_auth_header(auth_header)?;
    validate_jmap_endpoint(&session.api_url)?;
    let payload = json!({
        "using": [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission"
        ],
        "methodCalls": method_calls,
    });
    let agent = jmap_agent(&session.api_url, Duration::from_secs(20))?;
    let resp = agent
        .post(&session.api_url)
        .set("Authorization", auth)
        .set("Content-Type", "application/json")
        .send_json(payload)
        .map_err(|e| format_jmap_http_error("JMAP RPC 请求失败", e))?;
    read_json_bounded(resp, MAX_JMAP_JSON_BYTES, "JMAP RPC 响应解析失败")
}

/// 校验 JMAP `methodResponses` 是否包含协议级错误或方法级 `["error", ...]` 响应。
pub fn check_method_responses(response: &Value) -> Result<(), String> {
    let Some(responses) = response.get("methodResponses").and_then(|v| v.as_array()) else {
        if let Some(err_type) = response.get("type").and_then(|v| v.as_str()) {
            let detail = response
                .get("detail")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if detail.is_empty() {
                return Err(format!("JMAP 请求级错误: {err_type}"));
            }
            return Err(format!("JMAP 请求级错误: {err_type} - {detail}"));
        }
        return Err("JMAP 响应缺少 methodResponses 数组".to_string());
    };

    for entry in responses {
        let Some(tuple) = entry.as_array() else {
            return Err("JMAP methodResponses 条目格式无效".to_string());
        };
        let method = tuple.first().and_then(|v| v.as_str()).unwrap_or("");
        if method == "error" {
            let args = tuple.get(1).unwrap_or(&Value::Null);
            let call_id = tuple.get(2).and_then(|v| v.as_str()).unwrap_or("?");
            let err_type = args
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("unknownError");
            let desc = args
                .get("description")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            return match desc {
                Some(d) => Err(format!("JMAP 方法错误 [{call_id}]: {err_type} - {d}")),
                None => Err(format!("JMAP 方法错误 [{call_id}]: {err_type}")),
            };
        }
    }
    Ok(())
}

fn find_method_response<'a>(
    response: &'a Value,
    expected_method: &str,
    expected_call_id: Option<&str>,
) -> Result<&'a Value, String> {
    check_method_responses(response)?;
    let responses = response
        .get("methodResponses")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "JMAP 响应缺少 methodResponses 数组".to_string())?;
    for entry in responses {
        let Some(tuple) = entry.as_array() else {
            continue;
        };
        let method = tuple.first().and_then(|v| v.as_str()).unwrap_or("");
        let call_id = tuple.get(2).and_then(|v| v.as_str()).unwrap_or("");
        if method == expected_method && expected_call_id.is_none_or(|id| id == call_id) {
            return tuple
                .get(1)
                .ok_or_else(|| format!("JMAP {expected_method} 响应缺少结果对象"));
        }
    }
    Err(format!("JMAP 响应未包含 {expected_method} 结果"))
}

pub fn parse_mailboxes(response: &Value) -> Vec<JmapMailbox> {
    let Some(list) = response
        .pointer("/methodResponses/0/1/list")
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|item| {
            Some(JmapMailbox {
                id: item.get("id")?.as_str()?.to_string(),
                name: item.get("name")?.as_str()?.to_string(),
                role: item
                    .get("role")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                total_emails: item
                    .get("totalEmails")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                unread_emails: item
                    .get("unreadEmails")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
            })
        })
        .collect()
}

pub fn get_mailboxes(session: &JmapSession, auth_header: &str) -> Result<Vec<JmapMailbox>, String> {
    let resp = jmap_call(
        session,
        auth_header,
        vec![json!(["Mailbox/get", { "accountId": session.account_id }, "m0"])],
    )?;
    check_method_responses(&resp)?;
    Ok(parse_mailboxes(&resp))
}

pub fn parse_keywords(keywords: &HashMap<String, bool>) -> (bool, bool) {
    let seen = keywords.get("$seen").copied().unwrap_or(false);
    let flagged = keywords.get("$flagged").copied().unwrap_or(false);
    (!seen, flagged)
}

/// 构造 `Email/query` 方法调用（支持按 `inMailbox` 过滤、分页与按 `receivedAt desc` 排序）。
pub fn build_email_query_call(
    account_id: &str,
    mailbox_id: Option<&str>,
    position: u64,
    limit: u64,
    call_id: &str,
) -> Result<Value, String> {
    if account_id.trim().is_empty() {
        return Err("JMAP accountId 不能为空".to_string());
    }
    if limit == 0 {
        return Err("Email/query 分页 limit 必须大于 0".to_string());
    }
    let mut args = serde_json::Map::new();
    args.insert("accountId".to_string(), json!(account_id));
    if let Some(mb) = mailbox_id.map(str::trim).filter(|s| !s.is_empty()) {
        args.insert("filter".to_string(), json!({ "inMailbox": mb }));
    }
    args.insert(
        "sort".to_string(),
        json!([{ "property": "receivedAt", "isAscending": false }]),
    );
    args.insert("position".to_string(), json!(position));
    args.insert("limit".to_string(), json!(limit));
    args.insert("calculateTotal".to_string(), json!(true));
    Ok(json!(["Email/query", Value::Object(args), call_id]))
}

/// 解析 `Email/query` 响应。
pub fn parse_email_query_response(response: &Value) -> Result<JmapEmailQueryResult, String> {
    let args = find_method_response(response, "Email/query", None)?;
    let account_id = args
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let query_state = args
        .get("queryState")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Email/query 响应缺少 queryState".to_string())?
        .to_string();
    let can_calculate_changes = args
        .get("canCalculateChanges")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
    let total = args.get("total").and_then(|v| v.as_u64());
    let ids = args
        .get("ids")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Email/query 响应缺少 ids 数组".to_string())?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    Ok(JmapEmailQueryResult {
        account_id,
        query_state,
        can_calculate_changes,
        position,
        total,
        ids,
    })
}

/// 执行 `Email/query` 查询邮件 ID 列表。
pub fn query_emails(
    session: &JmapSession,
    auth_header: &str,
    mailbox_id: Option<&str>,
    position: u64,
    limit: u64,
) -> Result<JmapEmailQueryResult, String> {
    let call = build_email_query_call(&session.account_id, mailbox_id, position, limit, "q0")?;
    let resp = jmap_call(session, auth_header, vec![call])?;
    parse_email_query_response(&resp)
}

/// 构造 `Email/get` 方法调用。
pub fn build_email_get_call(
    account_id: &str,
    ids: &[String],
    fetch_body_values: bool,
    call_id: &str,
) -> Value {
    let mut args = serde_json::Map::new();
    args.insert("accountId".to_string(), json!(account_id));
    args.insert("ids".to_string(), json!(ids));
    let mut props = vec![
        "id",
        "blobId",
        "threadId",
        "mailboxIds",
        "keywords",
        "subject",
        "from",
        "to",
        "cc",
        "receivedAt",
        "preview",
        "hasAttachment",
        "messageId",
        "inReplyTo",
        "references",
    ];
    if fetch_body_values {
        props.extend([
            "textBody",
            "htmlBody",
            "attachments",
            "bodyValues",
            "headers",
        ]);
        args.insert("fetchTextBodyValues".to_string(), json!(true));
        args.insert("fetchHTMLBodyValues".to_string(), json!(true));
        args.insert(
            "maxBodyValueBytes".to_string(),
            json!(MAX_JMAP_BODY_VALUE_BYTES),
        );
    }
    args.insert("properties".to_string(), json!(props));
    json!(["Email/get", Value::Object(args), call_id])
}

/// 解析 `Email/get` 响应。
pub fn parse_email_get_response(response: &Value) -> Result<JmapEmailGetResult, String> {
    let args = find_method_response(response, "Email/get", None)?;
    let account_id = args
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let state = args
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let not_found = args
        .get("notFound")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let list_arr = args
        .get("list")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Email/get 响应缺少 list 数组".to_string())?;
    let list = list_arr.iter().filter_map(parse_single_email).collect();
    Ok(JmapEmailGetResult {
        account_id,
        state,
        list,
        not_found,
    })
}

/// 批量获取邮件详情（元数据与可选正文）。
pub fn get_emails(
    session: &JmapSession,
    auth_header: &str,
    ids: &[String],
    fetch_body_values: bool,
) -> Result<JmapEmailGetResult, String> {
    if ids.is_empty() {
        return Ok(JmapEmailGetResult {
            account_id: session.account_id.clone(),
            state: String::new(),
            list: Vec::new(),
            not_found: Vec::new(),
        });
    }
    let call = build_email_get_call(&session.account_id, ids, fetch_body_values, "g0");
    let resp = jmap_call(session, auth_header, vec![call])?;
    parse_email_get_response(&resp)
}

/// 构造 `Email/set` 更新/销毁调用。
pub fn build_email_set_call(
    account_id: &str,
    if_in_state: Option<&str>,
    updates: &HashMap<String, JmapEmailUpdate>,
    destroy: &[String],
    call_id: &str,
) -> Result<Value, String> {
    if account_id.trim().is_empty() {
        return Err("JMAP accountId 不能为空".to_string());
    }
    let mut args = serde_json::Map::new();
    args.insert("accountId".to_string(), json!(account_id));
    if let Some(state) = if_in_state.map(str::trim).filter(|s| !s.is_empty()) {
        args.insert("ifInState".to_string(), json!(state));
    }
    if !updates.is_empty() {
        let mut update_map = serde_json::Map::new();
        let mut sorted_ids: Vec<&String> = updates.keys().collect();
        sorted_ids.sort();
        for email_id in sorted_ids {
            let patch_spec = &updates[email_id];
            let mut patch = serde_json::Map::new();
            if let Some(seen) = patch_spec.seen {
                patch.insert(
                    "keywords/$seen".to_string(),
                    if seen { json!(true) } else { Value::Null },
                );
            }
            if let Some(flagged) = patch_spec.flagged {
                patch.insert(
                    "keywords/$flagged".to_string(),
                    if flagged { json!(true) } else { Value::Null },
                );
            }
            for (kw, enabled) in &patch_spec.extra_keywords {
                if kw.trim().is_empty() || kw.contains('/') {
                    return Err("JMAP 关键词名称无效".to_string());
                }
                patch.insert(
                    format!("keywords/{kw}"),
                    if *enabled { json!(true) } else { Value::Null },
                );
            }
            if let Some(ref target_mailboxes) = patch_spec.move_to_mailboxes {
                if target_mailboxes.is_empty()
                    || target_mailboxes.iter().any(|m| m.trim().is_empty())
                {
                    return Err("移动邮件时的目标 mailboxIds 不能为空".to_string());
                }
                let mut mbox_obj = serde_json::Map::new();
                for mb in target_mailboxes {
                    mbox_obj.insert(mb.clone(), json!(true));
                }
                patch.insert("mailboxIds".to_string(), Value::Object(mbox_obj));
            }
            if !patch.is_empty() {
                update_map.insert(email_id.clone(), Value::Object(patch));
            }
        }
        if !update_map.is_empty() {
            args.insert("update".to_string(), Value::Object(update_map));
        }
    }
    if !destroy.is_empty() {
        args.insert("destroy".to_string(), json!(destroy));
    }
    Ok(json!(["Email/set", Value::Object(args), call_id]))
}

/// 解析 `Email/set` 或 `EmailSubmission/set` 等 `*/set` 响应。
pub fn parse_set_response(
    response: &Value,
    expected_method: &str,
    expected_call_id: Option<&str>,
) -> Result<JmapSetResult, String> {
    let args = find_method_response(response, expected_method, expected_call_id)?;
    let account_id = args
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let old_state = args
        .get("oldState")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let new_state = args
        .get("newState")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let created = args
        .get("created")
        .and_then(|v| v.as_object())
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    let updated = args
        .get("updated")
        .and_then(|v| v.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let destroyed = args
        .get("destroyed")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let not_created = parse_set_errors(args.get("notCreated"));
    let not_updated = parse_set_errors(args.get("notUpdated"));
    let not_destroyed = parse_set_errors(args.get("notDestroyed"));
    Ok(JmapSetResult {
        account_id,
        old_state,
        new_state,
        created,
        updated,
        destroyed,
        not_created,
        not_updated,
        not_destroyed,
    })
}

/// 更新邮件标记（`$seen`/`$flagged`）、移动邮箱（`mailboxIds`）或销毁邮件。
pub fn set_emails(
    session: &JmapSession,
    auth_header: &str,
    if_in_state: Option<&str>,
    updates: &HashMap<String, JmapEmailUpdate>,
    destroy: &[String],
) -> Result<JmapSetResult, String> {
    if updates.is_empty() && destroy.is_empty() {
        return Ok(JmapSetResult {
            account_id: session.account_id.clone(),
            ..JmapSetResult::default()
        });
    }
    let call = build_email_set_call(&session.account_id, if_in_state, updates, destroy, "s0")?;
    let resp = jmap_call(session, auth_header, vec![call])?;
    parse_set_response(&resp, "Email/set", Some("s0"))
}

fn build_changes_call(
    method: &str,
    account_id: &str,
    since_state: &str,
    max_changes: Option<u64>,
    call_id: &str,
) -> Result<Value, String> {
    if account_id.trim().is_empty() {
        return Err("JMAP accountId 不能为空".to_string());
    }
    if since_state.trim().is_empty() {
        return Err(format!("{method} 的 sinceState 不能为空"));
    }
    let mut args = serde_json::Map::new();
    args.insert("accountId".to_string(), json!(account_id));
    args.insert("sinceState".to_string(), json!(since_state));
    if let Some(max) = max_changes {
        args.insert("maxChanges".to_string(), json!(max));
    }
    Ok(json!([method, Value::Object(args), call_id]))
}

pub fn build_mailbox_changes_call(
    account_id: &str,
    since_state: &str,
    max_changes: Option<u64>,
    call_id: &str,
) -> Result<Value, String> {
    build_changes_call(
        "Mailbox/changes",
        account_id,
        since_state,
        max_changes,
        call_id,
    )
}

pub fn build_email_changes_call(
    account_id: &str,
    since_state: &str,
    max_changes: Option<u64>,
    call_id: &str,
) -> Result<Value, String> {
    build_changes_call(
        "Email/changes",
        account_id,
        since_state,
        max_changes,
        call_id,
    )
}

/// 解析 `Mailbox/changes` 或 `Email/changes` 响应。
pub fn parse_changes_response(
    response: &Value,
    expected_method: &str,
) -> Result<JmapChangesResult, String> {
    let args = find_method_response(response, expected_method, None)?;
    let account_id = args
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let old_state = args
        .get("oldState")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("{expected_method} 响应缺少 oldState"))?
        .to_string();
    let new_state = args
        .get("newState")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("{expected_method} 响应缺少 newState"))?
        .to_string();
    let has_more_changes = args
        .get("hasMoreChanges")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(JmapChangesResult {
        account_id,
        old_state,
        new_state,
        has_more_changes,
        created: parse_string_array(args.get("created")),
        updated: parse_string_array(args.get("updated")),
        destroyed: parse_string_array(args.get("destroyed")),
    })
}

/// `Mailbox/changes` 增量状态游标同步。
pub fn changes_mailboxes(
    session: &JmapSession,
    auth_header: &str,
    since_state: &str,
    max_changes: Option<u64>,
) -> Result<JmapChangesResult, String> {
    let call = build_mailbox_changes_call(&session.account_id, since_state, max_changes, "mc0")?;
    let resp = jmap_call(session, auth_header, vec![call])?;
    parse_changes_response(&resp, "Mailbox/changes")
}

/// `Email/changes` 增量状态游标同步。
pub fn changes_emails(
    session: &JmapSession,
    auth_header: &str,
    since_state: &str,
    max_changes: Option<u64>,
) -> Result<JmapChangesResult, String> {
    let call = build_email_changes_call(&session.account_id, since_state, max_changes, "ec0")?;
    let resp = jmap_call(session, auth_header, vec![call])?;
    parse_changes_response(&resp, "Email/changes")
}

/// 解析 Blob 上传 JSON 响应。
pub fn parse_upload_response(body: &Value) -> Result<JmapUploadResult, String> {
    let account_id = body
        .get("accountId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let blob_id = body
        .get("blobId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "JMAP 上传响应缺少 blobId".to_string())?
        .to_string();
    let content_type = body
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("application/octet-stream")
        .to_string();
    let size = body.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
    Ok(JmapUploadResult {
        account_id,
        blob_id,
        content_type,
        size,
    })
}

/// 上传 Blob 到 `uploadUrl`（经同源校验、代理路由与体积上限保护）。
pub fn upload_blob(
    session: &JmapSession,
    auth_header: &str,
    content_type: &str,
    data: &[u8],
) -> Result<JmapUploadResult, String> {
    let auth = validate_auth_header(auth_header)?;
    let mime = validate_header_value(content_type, "Content-Type")?;
    if data.len() > MAX_JMAP_BLOB_BYTES {
        return Err(format!(
            "JMAP Blob 上传体积超过 {MAX_JMAP_BLOB_BYTES} 字节安全上限"
        ));
    }
    let url = expand_upload_url(session)?;
    let agent = jmap_agent(&url, Duration::from_secs(60))?;
    let resp = agent
        .post(&url)
        .set("Authorization", auth)
        .set("Content-Type", mime)
        .send_bytes(data)
        .map_err(|e| format_jmap_http_error("JMAP Blob 上传失败", e))?;
    let body = read_json_bounded(resp, MAX_JMAP_JSON_BYTES, "JMAP Blob 上传响应解析失败")?;
    parse_upload_response(&body)
}

/// 从 `downloadUrl` 下载 Blob（默认上限 `MAX_JMAP_BLOB_BYTES`）。
pub fn download_blob(
    session: &JmapSession,
    auth_header: &str,
    blob_id: &str,
    name: &str,
    content_type: &str,
) -> Result<Vec<u8>, String> {
    download_blob_limited(
        session,
        auth_header,
        blob_id,
        name,
        content_type,
        MAX_JMAP_BLOB_BYTES,
    )
}

/// 从 `downloadUrl` 下载 Blob 并施加显式字节上限。
pub fn download_blob_limited(
    session: &JmapSession,
    auth_header: &str,
    blob_id: &str,
    name: &str,
    content_type: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let auth = validate_auth_header(auth_header)?;
    let url = expand_download_url(session, blob_id, name, content_type)?;
    let agent = jmap_agent(&url, Duration::from_secs(60))?;
    let resp = agent
        .get(&url)
        .set("Authorization", auth)
        .call()
        .map_err(|e| format_jmap_http_error("JMAP Blob 下载失败", e))?;
    read_bytes_bounded(resp, max_bytes, "JMAP Blob 下载失败")
}

/// 构造 `Email/set` create + `EmailSubmission/set` 投递调用序列。
pub fn build_submit_email_calls(
    account_id: &str,
    req: &JmapSubmitEmailRequest,
) -> Result<Vec<Value>, String> {
    if account_id.trim().is_empty() {
        return Err("JMAP accountId 不能为空".to_string());
    }
    if req.mailbox_id.trim().is_empty() {
        return Err("发信草稿关联的 mailboxId 不能为空".to_string());
    }
    if req.from.is_empty() || req.from.iter().any(|a| a.email.trim().is_empty()) {
        return Err("发件人地址不能为空".to_string());
    }
    let all_rcpts: Vec<&JmapEmailAddress> = req
        .to
        .iter()
        .chain(req.cc.iter())
        .chain(req.bcc.iter())
        .collect();
    if all_rcpts.is_empty() || all_rcpts.iter().any(|a| a.email.trim().is_empty()) {
        return Err("收件人地址列表不能为空且必须包含有效邮箱".to_string());
    }

    let mut email_obj = serde_json::Map::new();
    email_obj.insert(
        "mailboxIds".to_string(),
        json!({ req.mailbox_id.trim(): true }),
    );
    email_obj.insert(
        "keywords".to_string(),
        json!({ "$seen": true, "$draft": true }),
    );
    email_obj.insert("from".to_string(), encode_email_addresses(&req.from));
    if !req.to.is_empty() {
        email_obj.insert("to".to_string(), encode_email_addresses(&req.to));
    }
    if !req.cc.is_empty() {
        email_obj.insert("cc".to_string(), encode_email_addresses(&req.cc));
    }
    if !req.bcc.is_empty() {
        email_obj.insert("bcc".to_string(), encode_email_addresses(&req.bcc));
    }
    if !req.reply_to.is_empty() {
        email_obj.insert("replyTo".to_string(), encode_email_addresses(&req.reply_to));
    }
    email_obj.insert("subject".to_string(), json!(req.subject));

    let mut body_values = serde_json::Map::new();
    email_obj.insert(
        "textBody".to_string(),
        json!([{ "partId": "text0", "type": "text/plain" }]),
    );
    body_values.insert(
        "text0".to_string(),
        json!({ "value": req.text_body, "charset": "utf-8" }),
    );
    if let Some(ref html) = req.html_body {
        email_obj.insert(
            "htmlBody".to_string(),
            json!([{ "partId": "html0", "type": "text/html" }]),
        );
        body_values.insert(
            "html0".to_string(),
            json!({ "value": html, "charset": "utf-8" }),
        );
    }
    email_obj.insert("bodyValues".to_string(), Value::Object(body_values));

    if !req.attachments.is_empty() {
        let mut att_arr = Vec::with_capacity(req.attachments.len());
        for att in &req.attachments {
            if att.blob_id.trim().is_empty() {
                return Err("附件 blobId 不能为空".to_string());
            }
            att_arr.push(json!({
                "blobId": att.blob_id,
                "type": att.mime_type,
                "name": att.name,
                "disposition": att.disposition.as_deref().unwrap_or("attachment"),
            }));
        }
        email_obj.insert("attachments".to_string(), Value::Array(att_arr));
    }

    let email_set_call = json!([
        "Email/set",
        {
            "accountId": account_id,
            "create": {
                "draft0": Value::Object(email_obj)
            }
        },
        "e0"
    ]);

    let rcpt_to: Vec<Value> = all_rcpts
        .iter()
        .map(|a| json!({ "email": a.email.trim() }))
        .collect();
    let mut sub_obj = serde_json::Map::new();
    sub_obj.insert("emailId".to_string(), json!("#draft0"));
    if let Some(ref identity_id) = req
        .identity_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sub_obj.insert("identityId".to_string(), json!(identity_id));
    }
    sub_obj.insert(
        "envelope".to_string(),
        json!({
            "mailFrom": { "email": req.from[0].email.trim() },
            "rcptTo": rcpt_to
        }),
    );

    let on_success_patch = match req
        .sent_mailbox_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sent_id) => json!({
            "mailboxIds": { sent_id: true },
            "keywords/$draft": null,
            "keywords/$seen": true
        }),
        None => json!({
            "keywords/$draft": null,
            "keywords/$seen": true
        }),
    };

    let submission_set_call = json!([
        "EmailSubmission/set",
        {
            "accountId": account_id,
            "create": {
                "sub0": Value::Object(sub_obj)
            },
            "onSuccessUpdateEmail": {
                "#sub0": on_success_patch
            }
        },
        "s0"
    ]);

    Ok(vec![email_set_call, submission_set_call])
}

/// 解析 `Email/set` create + `EmailSubmission/set` 组合响应。
pub fn parse_submit_email_response(response: &Value) -> Result<JmapSubmitEmailResult, String> {
    let email_set = parse_set_response(response, "Email/set", Some("e0"))?;
    if let Some(err) = email_set.not_created.get("draft0") {
        return Err(format_set_error("创建待发邮件", "draft0", err));
    }
    let created_email = email_set
        .created
        .get("draft0")
        .ok_or_else(|| "Email/set 响应缺少 created.draft0".to_string())?;
    let email_id = created_email
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Email/set created.draft0 缺少 id".to_string())?
        .to_string();
    let thread_id = created_email
        .get("threadId")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let submission_set = parse_set_response(response, "EmailSubmission/set", Some("s0"))?;
    if let Some(err) = submission_set.not_created.get("sub0") {
        return Err(format_set_error("提交投递", "sub0", err));
    }
    let created_sub = submission_set
        .created
        .get("sub0")
        .ok_or_else(|| "EmailSubmission/set 响应缺少 created.sub0".to_string())?;
    let submission_id = created_sub
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "EmailSubmission/set created.sub0 缺少 id".to_string())?
        .to_string();
    let send_at = created_sub
        .get("sendAt")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    Ok(JmapSubmitEmailResult {
        email_id,
        submission_id,
        thread_id,
        send_at,
    })
}

/// 创建并投递邮件（`Email/set` create + `EmailSubmission/set`）。
pub fn submit_email(
    session: &JmapSession,
    auth_header: &str,
    req: &JmapSubmitEmailRequest,
) -> Result<JmapSubmitEmailResult, String> {
    let calls = build_submit_email_calls(&session.account_id, req)?;
    let resp = jmap_call(session, auth_header, calls)?;
    parse_submit_email_response(&resp)
}

fn parse_single_email(item: &Value) -> Option<JmapEmail> {
    let id = item.get("id")?.as_str()?.to_string();
    let blob_id = item
        .get("blobId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let thread_id = item
        .get("threadId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let mailbox_ids = parse_bool_map(item.get("mailboxIds"));
    let keywords = parse_bool_map(item.get("keywords"));
    let subject = item
        .get("subject")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let from = parse_email_addresses(item.get("from"));
    let to = parse_email_addresses(item.get("to"));
    let cc = parse_email_addresses(item.get("cc"));
    let received_at = item
        .get("receivedAt")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let preview = item
        .get("preview")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let has_attachment = item
        .get("hasAttachment")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let message_id = parse_string_array(item.get("messageId"));
    let in_reply_to = parse_string_array(item.get("inReplyTo"));
    let references = parse_string_array(item.get("references"));
    let text_body = parse_body_parts(item.get("textBody"));
    let html_body = parse_body_parts(item.get("htmlBody"));
    let attachments = parse_body_parts(item.get("attachments"));
    let body_values = parse_body_values(item.get("bodyValues"));
    let headers = parse_headers(item.get("headers"));
    Some(JmapEmail {
        id,
        blob_id,
        thread_id,
        mailbox_ids,
        keywords,
        subject,
        from,
        to,
        cc,
        received_at,
        preview,
        has_attachment,
        message_id,
        in_reply_to,
        references,
        text_body,
        html_body,
        attachments,
        body_values,
        headers,
    })
}

fn parse_bool_map(val: Option<&Value>) -> HashMap<String, bool> {
    val.and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_bool().map(|b| (k.clone(), b)))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_email_addresses(val: Option<&Value>) -> Vec<JmapEmailAddress> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|entry| {
            let email = entry.get("email")?.as_str()?.trim().to_string();
            if email.is_empty() {
                return None;
            }
            let name = entry
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Some(JmapEmailAddress { name, email })
        })
        .collect()
}

fn encode_email_addresses(addrs: &[JmapEmailAddress]) -> Value {
    let list: Vec<Value> = addrs
        .iter()
        .map(
            |a| match a.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(name) => json!({ "name": name, "email": a.email.trim() }),
                None => json!({ "email": a.email.trim() }),
            },
        )
        .collect();
    Value::Array(list)
}

fn format_email_addresses(addrs: &[JmapEmailAddress]) -> String {
    addrs
        .iter()
        .map(|a| match a.name.as_deref().filter(|s| !s.is_empty()) {
            Some(name) => format!("{name} <{}>", a.email),
            None => a.email.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_body_parts(val: Option<&Value>) -> Vec<JmapBodyPart> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .map(|item| JmapBodyPart {
            part_id: item
                .get("partId")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            blob_id: item
                .get("blobId")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            size: item.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
            name: item
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            mime_type: item
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("application/octet-stream")
                .to_string(),
            charset: item
                .get("charset")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            disposition: item
                .get("disposition")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            cid: item.get("cid").and_then(|v| v.as_str()).map(str::to_string),
        })
        .collect()
}

fn parse_body_values(val: Option<&Value>) -> HashMap<String, JmapBodyValue> {
    let Some(obj) = val.and_then(|v| v.as_object()) else {
        return HashMap::new();
    };
    obj.iter()
        .filter_map(|(part_id, entry)| {
            let value = entry.get("value")?.as_str()?.to_string();
            let is_encoding_problem = entry
                .get("isEncodingProblem")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let is_truncated = entry
                .get("isTruncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Some((
                part_id.clone(),
                JmapBodyValue {
                    value,
                    is_encoding_problem,
                    is_truncated,
                },
            ))
        })
        .collect()
}

fn extract_body_content(
    parts: &[JmapBodyPart],
    body_values: &HashMap<String, JmapBodyValue>,
) -> Option<String> {
    for part in parts {
        if let Some(ref pid) = part.part_id {
            if let Some(bv) = body_values.get(pid) {
                return Some(bv.value.clone());
            }
        }
    }
    None
}

fn parse_set_errors(val: Option<&Value>) -> HashMap<String, JmapSetError> {
    let Some(obj) = val.and_then(|v| v.as_object()) else {
        return HashMap::new();
    };
    obj.iter()
        .map(|(id, entry)| {
            let error_type = entry
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("unknownError")
                .to_string();
            let description = entry
                .get("description")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
            (
                id.clone(),
                JmapSetError {
                    error_type,
                    description,
                },
            )
        })
        .collect()
}

fn format_set_error(action: &str, id: &str, err: &JmapSetError) -> String {
    match &err.description {
        Some(desc) => format!("JMAP {action} [{id}] 失败: {} - {desc}", err.error_type),
        None => format!("JMAP {action} [{id}] 失败: {}", err.error_type),
    }
}

fn parse_string_array(val: Option<&Value>) -> Vec<String> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_headers(val: Option<&Value>) -> Vec<JmapHeader> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.trim().to_string();
                    let value = item.get("value")?.as_str()?.trim().to_string();
                    (!name.is_empty()).then_some(JmapHeader { name, value })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 验证 JMAP 会话发现与基础邮箱读取是否成功。
pub fn verify_connection(
    base_url: &str,
    username: &str,
    secret: &str,
) -> Result<JmapSession, String> {
    let auth = build_auth_header(username, secret)?;
    let session = discover_session(base_url, &auth)?;
    let _ = get_mailboxes(&session, &auth)?;
    Ok(session)
}

/// 解析 `Identity/get` 响应列表。
pub fn parse_identities(response: &Value) -> Result<Vec<JmapIdentity>, String> {
    let args = find_method_response(response, "Identity/get", None)?;
    let list = args
        .get("list")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Identity/get 响应缺少 list 数组".to_string())?;
    Ok(list
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.to_string();
            let email = item.get("email")?.as_str()?.trim().to_string();
            if email.is_empty() {
                return None;
            }
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            let reply_to = parse_email_addresses(item.get("replyTo"));
            let may_delete = item
                .get("mayDelete")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Some(JmapIdentity {
                id,
                name,
                email,
                reply_to,
                may_delete,
            })
        })
        .collect())
}

/// 获取账号在 JMAP 服务端配置的发信身份列表（`Identity/get`）。
pub fn get_identities(
    session: &JmapSession,
    auth_header: &str,
) -> Result<Vec<JmapIdentity>, String> {
    let resp = jmap_call(
        session,
        auth_header,
        vec![json!(["Identity/get", { "accountId": session.account_id }, "id0"])],
    )?;
    parse_identities(&resp)
}

/// 将 JMAP 邮箱列表映射为本地缓存 `RemoteFolder` 与 `is_inbox` 标记。
pub fn mailboxes_to_remote_folders(mailboxes: &[JmapMailbox]) -> Vec<(RemoteFolder, bool)> {
    let has_explicit_inbox = mailboxes.iter().any(|m| {
        m.role
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case("inbox"))
    });
    mailboxes
        .iter()
        .map(|mb| {
            let role = mb.role.as_deref().map(|r| r.trim().to_ascii_lowercase());
            let (name, is_inbox) = match role.as_deref() {
                Some("inbox") => ("收件箱".to_string(), true),
                Some("sent") => ("已发送".to_string(), false),
                Some("drafts") => ("草稿箱".to_string(), false),
                Some("trash") => ("已删除".to_string(), false),
                Some("junk") => ("垃圾邮件".to_string(), false),
                Some("archive") => ("归档".to_string(), false),
                _ => {
                    let fallback_inbox =
                        !has_explicit_inbox && mb.name.trim().eq_ignore_ascii_case("INBOX");
                    let display = if fallback_inbox {
                        "收件箱".to_string()
                    } else {
                        mb.name.clone()
                    };
                    (display, fallback_inbox)
                }
            };
            (
                RemoteFolder {
                    name,
                    path: mb.id.clone(),
                    unread_count: mb.unread_emails.min(u32::MAX as u64) as u32,
                    total_count: mb.total_emails as usize,
                },
                is_inbox,
            )
        })
        .collect()
}

/// 通过 `Mailbox/set` 在服务端新建邮箱文件夹，返回新建邮箱 ID。
pub fn create_mailbox(
    session: &JmapSession,
    auth_header: &str,
    name: &str,
    parent_id: Option<&str>,
) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("文件夹名称不能为空".to_string());
    }
    let mut obj = serde_json::Map::new();
    obj.insert("name".to_string(), json!(trimmed));
    if let Some(pid) = parent_id.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("parentId".to_string(), json!(pid));
    }
    let resp = jmap_call(
        session,
        auth_header,
        vec![json!([
            "Mailbox/set",
            {
                "accountId": session.account_id,
                "create": { "mb0": Value::Object(obj) }
            },
            "mc0"
        ])],
    )?;
    let set_res = parse_set_response(&resp, "Mailbox/set", Some("mc0"))?;
    set_res.ensure_all_succeeded()?;
    set_res
        .created
        .get("mb0")
        .and_then(|v| v.get("id"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| "Mailbox/set 创建成功但未返回邮箱 ID".to_string())
}

/// 通过 `Mailbox/set` 重命名服务端邮箱文件夹。
pub fn rename_mailbox(
    session: &JmapSession,
    auth_header: &str,
    mailbox_id: &str,
    new_name: &str,
) -> Result<(), String> {
    let trimmed_id = mailbox_id.trim();
    let trimmed_name = new_name.trim();
    if trimmed_id.is_empty() || trimmed_name.is_empty() {
        return Err("邮箱 ID 与新名称不能为空".to_string());
    }
    let mut updates = serde_json::Map::new();
    updates.insert(trimmed_id.to_string(), json!({ "name": trimmed_name }));
    let resp = jmap_call(
        session,
        auth_header,
        vec![json!([
            "Mailbox/set",
            {
                "accountId": session.account_id,
                "update": Value::Object(updates)
            },
            "mu0"
        ])],
    )?;
    let set_res = parse_set_response(&resp, "Mailbox/set", Some("mu0"))?;
    set_res.ensure_all_succeeded()
}

/// 通过 `Mailbox/set` 删除服务端邮箱文件夹。
pub fn delete_mailbox(
    session: &JmapSession,
    auth_header: &str,
    mailbox_id: &str,
) -> Result<(), String> {
    let trimmed_id = mailbox_id.trim();
    if trimmed_id.is_empty() {
        return Err("邮箱 ID 不能为空".to_string());
    }
    let resp = jmap_call(
        session,
        auth_header,
        vec![json!([
            "Mailbox/set",
            {
                "accountId": session.account_id,
                "destroy": [trimmed_id],
                "onDestroyRemoveEmails": false
            },
            "md0"
        ])],
    )?;
    let set_res = parse_set_response(&resp, "Mailbox/set", Some("md0"))?;
    set_res.ensure_all_succeeded()
}

/// 为 JMAP 字符串 ID 生成稳定的非零 31 位局部 UID（碰撞由 `AccountDb` 探测处理）。
fn stable_uid_for_jmap_id(id: &str) -> u32 {
    let mut hash: u32 = 2_166_136_261;
    for b in id.as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(16_777_619);
    }
    (hash & 0x7fff_ffff).max(1)
}

fn format_rfc_message_id_bracketed(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('<') && trimmed.ends_with('>') {
        trimmed.to_string()
    } else {
        format!("<{trimmed}>")
    }
}

/// 将 `JmapEmail` 转换为本地缓存 `CachedHeaderInput` 与远端 `remote_id`。
pub fn email_to_cached_header(email: &JmapEmail) -> (CachedHeaderInput, String) {
    let uid = stable_uid_for_jmap_id(&email.id);
    let (unread, flagged) = parse_keywords(&email.keywords);
    let (date_ts, date_display) = chrono::DateTime::parse_from_rfc3339(email.received_at.trim())
        .map(|dt| {
            let ts = dt.timestamp();
            let disp = dt
                .with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string();
            (ts, disp)
        })
        .unwrap_or((uid as i64, String::new()));

    let message_id = email
        .message_id
        .first()
        .map(|s| format_rfc_message_id_bracketed(s))
        .unwrap_or_default();
    let in_reply_to = email
        .in_reply_to
        .first()
        .map(|s| format_rfc_message_id_bracketed(s))
        .unwrap_or_default();
    let references_header = if !email.references.is_empty() {
        email
            .references
            .iter()
            .map(|s| format_rfc_message_id_bracketed(s))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        email.thread_id.clone()
    };

    let header = CachedHeaderInput {
        uid,
        message_id,
        in_reply_to,
        references_header,
        sender: format_email_addresses(&email.from),
        recipients: format_email_addresses(&email.to),
        cc: format_email_addresses(&email.cc),
        subject: email.subject.clone(),
        preview: email.preview.replace(['\r', '\n'], " "),
        date_ts,
        date_display,
        unread,
        flagged,
        has_attachment: email.has_attachment,
    };
    (header, email.id.clone())
}

/// 构造带过滤条件的 `Email/query` 与回引 `Email/get` 管道调用序列。
#[allow(clippy::too_many_arguments)]
pub fn build_query_and_get_calls(
    account_id: &str,
    mailbox_id: Option<&str>,
    after_rfc3339: Option<&str>,
    before_rfc3339: Option<&str>,
    text_query: Option<&str>,
    position: u64,
    limit: u64,
    fetch_body_values: bool,
) -> Result<Vec<Value>, String> {
    if account_id.trim().is_empty() {
        return Err("JMAP accountId 不能为空".to_string());
    }
    if limit == 0 {
        return Err("Email/query 分页 limit 必须大于 0".to_string());
    }
    let mut filter = serde_json::Map::new();
    if let Some(mb) = mailbox_id.map(str::trim).filter(|s| !s.is_empty()) {
        filter.insert("inMailbox".to_string(), json!(mb));
    }
    if let Some(after) = after_rfc3339.map(str::trim).filter(|s| !s.is_empty()) {
        filter.insert("after".to_string(), json!(after));
    }
    if let Some(before) = before_rfc3339.map(str::trim).filter(|s| !s.is_empty()) {
        filter.insert("before".to_string(), json!(before));
    }
    if let Some(text) = text_query.map(str::trim).filter(|s| !s.is_empty()) {
        filter.insert("text".to_string(), json!(text));
    }

    let mut q_args = serde_json::Map::new();
    q_args.insert("accountId".to_string(), json!(account_id));
    if !filter.is_empty() {
        q_args.insert("filter".to_string(), Value::Object(filter));
    }
    q_args.insert(
        "sort".to_string(),
        json!([{ "property": "receivedAt", "isAscending": false }]),
    );
    q_args.insert("position".to_string(), json!(position));
    q_args.insert("limit".to_string(), json!(limit));
    q_args.insert("calculateTotal".to_string(), json!(true));
    let query_call = json!(["Email/query", Value::Object(q_args), "q0"]);

    let mut get_call = build_email_get_call(account_id, &[], fetch_body_values, "g0");
    if let Some(args) = get_call.get_mut(1).and_then(|v| v.as_object_mut()) {
        args.remove("ids");
        args.insert(
            "#ids".to_string(),
            json!({
                "resultOf": "q0",
                "name": "Email/query",
                "path": "/ids"
            }),
        );
    }

    Ok(vec![query_call, get_call])
}

/// 解析管道化的 `Email/query` + `Email/get` 响应，返回 `(邮件列表, 下一页 position)`。
pub fn parse_query_and_get_response(
    response: &Value,
    limit: u64,
) -> Result<(Vec<JmapEmail>, Option<u64>), String> {
    let q_res = parse_email_query_response(response)?;
    let g_res = parse_email_get_response(response)?;
    let fetched_len = q_res.ids.len() as u64;
    let next_pos = q_res.position.saturating_add(fetched_len);
    let has_more = match q_res.total {
        Some(total) => next_pos < total,
        None => fetched_len >= limit && fetched_len > 0,
    };
    Ok((g_res.list, has_more.then_some(next_pos)))
}

/// 分页拉取 JMAP 邮件头的结果类型：`(CachedHeaderInput 与 remote_id 列表, 下一页偏移量)`。
pub type JmapHeaderPage = (Vec<(CachedHeaderInput, String)>, Option<u64>);

/// 分页拉取指定 JMAP 邮箱中的邮件头，返回 `(CachedHeaderInput 与 remote_id 列表, 下一页偏移量)`。
pub fn fetch_folder_headers(
    session: &JmapSession,
    auth_header: &str,
    mailbox_id: &str,
    after_rfc3339: Option<&str>,
    before_rfc3339: Option<&str>,
    position: u64,
    limit: u64,
) -> Result<JmapHeaderPage, String> {
    let calls = build_query_and_get_calls(
        &session.account_id,
        Some(mailbox_id),
        after_rfc3339,
        before_rfc3339,
        None,
        position,
        limit,
        false,
    )?;
    let resp = jmap_call(session, auth_header, calls)?;
    let (emails, next_pos) = parse_query_and_get_response(&resp, limit)?;
    let items = emails.iter().map(email_to_cached_header).collect();
    Ok((items, next_pos))
}

/// 服务端全文/关键词搜索邮件。
pub fn search_emails(
    session: &JmapSession,
    auth_header: &str,
    query_text: &str,
    limit: u64,
) -> Result<Vec<JmapEmail>, String> {
    let trimmed = query_text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let calls = build_query_and_get_calls(
        &session.account_id,
        None,
        None,
        None,
        Some(trimmed),
        0,
        limit.max(1),
        false,
    )?;
    let resp = jmap_call(session, auth_header, calls)?;
    let (emails, _) = parse_query_and_get_response(&resp, limit.max(1))?;
    Ok(emails)
}

/// 按 RFC `Message-ID` 在指定邮箱中查找对应 JMAP 邮件 ID（用于撤销移动）。
pub fn find_email_id_by_rfc_message_id(
    session: &JmapSession,
    auth_header: &str,
    mailbox_id: &str,
    rfc_message_id: &str,
) -> Result<Option<String>, String> {
    let trimmed = rfc_message_id.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut candidates = vec![trimmed.to_string()];
    let stripped = trimmed.trim_start_matches('<').trim_end_matches('>');
    if !stripped.is_empty() && stripped != trimmed {
        candidates.push(stripped.to_string());
    }
    for candidate in candidates {
        let call = json!([
            "Email/query",
            {
                "accountId": session.account_id,
                "filter": {
                    "inMailbox": mailbox_id,
                    "header": ["Message-ID", candidate]
                },
                "limit": 1
            },
            "q0"
        ]);
        let resp = jmap_call(session, auth_header, vec![call])?;
        let res = parse_email_query_response(&resp)?;
        if let Some(first) = res.ids.into_iter().next() {
            return Ok(Some(first));
        }
    }
    Ok(None)
}

fn find_jmap_header<'a>(headers: &'a [JmapHeader], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.trim())
        .filter(|s| !s.is_empty())
}

fn is_jmap_pgp_candidate(
    body_text: &str,
    attachments: &[CachedAttachmentInput],
    headers: &[JmapHeader],
) -> bool {
    if crate::pgp::is_pgp_protected_candidate(body_text, None) {
        return true;
    }
    if let Some(ct) = find_jmap_header(headers, "Content-Type") {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("multipart/encrypted")
            || lower.contains("multipart/signed")
            || lower.contains("application/pgp-encrypted")
            || lower.contains("application/pgp-signature")
        {
            return true;
        }
    }
    attachments.iter().any(|att| {
        let mime = att.mime_type.trim().to_ascii_lowercase();
        let name = att.filename.trim().to_ascii_lowercase();
        mime == "application/pgp-encrypted"
            || mime == "application/pgp-signature"
            || matches!(
                name.as_str(),
                "encrypted.asc" | "signature.asc" | "openpgp-encrypted-message.asc"
            )
            || name.ends_with(".pgp")
            || name.ends_with(".gpg")
    })
}

/// 获取单封 JMAP 邮件正文、内联 `cid:` 图片、附件（小附件自动缓存，大附件懒加载）及可选 PGP 原文。
pub fn fetch_message_body_with_pgp_raw(
    session: &JmapSession,
    auth_header: &str,
    email_id: &str,
    trusted_receivers: &[String],
    fetch_pgp_raw: bool,
) -> Result<(FetchedMessageBody, Option<Vec<u8>>), String> {
    let res = get_emails(session, auth_header, &[email_id.to_string()], true)?;
    let email = res
        .list
        .into_iter()
        .next()
        .ok_or_else(|| format!("JMAP 服务端未找到邮件 ({email_id})"))?;

    let mut body_html = email.html_body_content();
    let plain_text = email.text_body_content();

    let mut cid_map: HashMap<String, String> = HashMap::new();
    let mut attachments: Vec<CachedAttachmentInput> = Vec::new();
    for att in &email.attachments {
        let filename = att
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("attachment.bin")
            .to_string();
        let mime_type = if att.mime_type.trim().is_empty() {
            "application/octet-stream".to_string()
        } else {
            att.mime_type.trim().to_string()
        };
        let size_bytes = att.size as usize;
        let is_inline = att
            .disposition
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case("inline"));
        let Some(blob_id) = att
            .blob_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        if is_inline {
            if let Some(cid_raw) = att.cid.as_deref() {
                let cid = cid_raw
                    .trim()
                    .trim_matches(|c| c == '<' || c == '>')
                    .to_ascii_lowercase();
                if !cid.is_empty()
                    && mime_type.to_ascii_lowercase().starts_with("image/")
                    && size_bytes <= MAX_INLINE_CID_BYTES
                {
                    if let Ok(bytes) = download_blob_limited(
                        session,
                        auth_header,
                        blob_id,
                        &filename,
                        &mime_type,
                        MAX_INLINE_CID_BYTES,
                    ) {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        cid_map.insert(cid, format!("data:{mime_type};base64,{b64}"));
                        continue;
                    }
                }
            }
        }

        if size_bytes <= AUTO_CACHE_ATTACHMENT_MAX_BYTES {
            if let Ok(bytes) = download_blob_limited(
                session,
                auth_header,
                blob_id,
                &filename,
                &mime_type,
                AUTO_CACHE_ATTACHMENT_MAX_BYTES,
            ) {
                attachments.push(CachedAttachmentInput::downloaded(
                    filename, mime_type, bytes,
                ));
                continue;
            }
        }

        attachments.push(CachedAttachmentInput {
            filename,
            mime_type,
            size_bytes,
            content: None,
            remote_part: blob_id.to_string(),
            transfer_encoding: "jmap".to_string(),
        });
    }

    if !cid_map.is_empty() {
        body_html = body_html.map(|html| crate::mime::replace_cid_urls(html, &cid_map));
    }

    let body_text = match (&plain_text, &body_html) {
        (Some(text), _) if !text.trim().is_empty() => text.clone(),
        (_, Some(html)) => crate::imap_client::html_to_readable_text(html),
        (Some(text), None) => text.clone(),
        (None, None) => email.preview.clone(),
    };

    let unsubscribe_url = find_jmap_header(&email.headers, "List-Unsubscribe")
        .and_then(crate::cache::extract_unsubscribe_url);
    let unsubscribe_one_click = find_jmap_header(&email.headers, "List-Unsubscribe-Post")
        .is_some_and(crate::cache::is_one_click_post);
    let auth_results =
        find_jmap_header(&email.headers, "Authentication-Results").map(str::to_string);
    let receipt = crate::receipt::from_headers(
        find_jmap_header(&email.headers, "Disposition-Notification-To"),
        find_jmap_header(&email.headers, "Return-Path"),
        find_jmap_header(&email.headers, "Original-Recipient"),
        email
            .message_id
            .first()
            .map(String::as_str)
            .unwrap_or_default(),
    );
    let from_hdr = find_jmap_header(&email.headers, "From")
        .map(str::to_string)
        .unwrap_or_else(|| format_email_addresses(&email.from));
    let sender_headers = crate::verify::SenderHeaders::from_parts(
        &from_hdr,
        find_jmap_header(&email.headers, "Reply-To"),
        find_jmap_header(&email.headers, "Return-Path"),
        auth_results.as_deref(),
    );
    let sender_check = Some(crate::verify::check_headers(
        &sender_headers,
        trusted_receivers,
    ));

    let raw_mime = if fetch_pgp_raw
        && !email.blob_id.trim().is_empty()
        && is_jmap_pgp_candidate(&body_text, &attachments, &email.headers)
    {
        download_blob_limited(
            session,
            auth_header,
            &email.blob_id,
            "message.eml",
            "message/rfc822",
            crate::pgp::MAX_PGP_PAYLOAD_BYTES,
        )
        .ok()
    } else {
        None
    };

    Ok((
        FetchedMessageBody {
            body_text,
            body_html,
            attachments,
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check,
            pgp_status: None,
        },
        raw_mime,
    ))
}

/// 为后台 FTS 索引拉取单封 JMAP 邮件正文文本；无附件且非 PGP 时顺便返回完整缓存体。
pub fn fetch_index_text(
    session: &JmapSession,
    auth_header: &str,
    email_id: &str,
    trusted_receivers: &[String],
) -> Result<(String, Option<FetchedMessageBody>), String> {
    let (body, _) =
        fetch_message_body_with_pgp_raw(session, auth_header, email_id, trusted_receivers, false)?;
    let mut index_text = body.body_text.clone();
    if index_text.len() > MAX_INDEX_TEXT_BYTES {
        let mut end = MAX_INDEX_TEXT_BYTES;
        while !index_text.is_char_boundary(end) {
            end -= 1;
        }
        index_text.truncate(end);
    }
    let full = if body.attachments.is_empty()
        && !crate::pgp::is_pgp_protected_candidate(&body.body_text, None)
    {
        Some(body)
    } else {
        None
    };
    Ok((index_text, full))
}

/// 获取指定 JMAP 邮件的原始 RFC 5322 报文字节（`.eml` 导出）。
pub fn fetch_raw_message(
    session: &JmapSession,
    auth_header: &str,
    email_id: &str,
) -> Result<Vec<u8>, String> {
    let res = get_emails(session, auth_header, &[email_id.to_string()], false)?;
    let email = res
        .list
        .into_iter()
        .next()
        .ok_or_else(|| format!("JMAP 服务端未找到邮件 ({email_id})"))?;
    if email.blob_id.trim().is_empty() {
        return Err("JMAP 邮件缺少 blobId，无法导出原文".to_string());
    }
    download_blob(
        session,
        auth_header,
        &email.blob_id,
        "message.eml",
        "message/rfc822",
    )
}

/// 根据文件扩展名推断 JMAP 上传附件的 MIME 类型。
pub fn guess_mime_type(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "txt" | "log" | "md" => "text/plain",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "ics" => "text/calendar",
        "xml" => "application/xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "eml" => "message/rfc822",
        "asc" | "pgp" => "application/pgp-encrypted",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_and_mailboxes() {
        let sess_json = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "downloadUrl": "https://mail.example/jmap/download/{accountId}/{blobId}/{name}",
            "uploadUrl": "https://mail.example/jmap/upload/{accountId}/",
            "primaryAccounts": {
                "urn:ietf:params:jmap:mail": "u123"
            },
            "capabilities": {
                "urn:ietf:params:jmap:core": {},
                "urn:ietf:params:jmap:mail": {}
            }
        });
        let sess = parse_session(&sess_json).unwrap();
        assert_eq!(sess.account_id, "u123");
        assert_eq!(sess.capabilities.len(), 2);

        let mbox_resp = json!({
            "methodResponses": [[
                "Mailbox/get",
                {
                    "list": [{
                        "id": "mb-inbox",
                        "name": "Inbox",
                        "role": "inbox",
                        "totalEmails": 42,
                        "unreadEmails": 3
                    }]
                },
                "m0"
            ]]
        });
        let boxes = parse_mailboxes(&mbox_resp);
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].role.as_deref(), Some("inbox"));
        assert_eq!(boxes[0].unread_emails, 3);
    }

    #[test]
    fn parse_session_fallbacks_errors_and_keywords() {
        let fallback = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "accounts": {
                "acc-1": { "name": "Main" }
            }
        });
        let sess = parse_session(&fallback).unwrap();
        assert_eq!(sess.account_id, "acc-1");
        assert!(sess.download_url.is_empty());
        assert!(sess.capabilities.is_empty());

        assert!(parse_session(&json!({})).is_err());
        assert!(parse_session(&json!({ "apiUrl": "https://mail.example/api" })).is_err());

        let malformed_mbox = json!({
            "methodResponses": [[
                "Mailbox/get",
                {
                    "list": [
                        { "id": "only-id" },
                        { "id": "m1", "name": "Sent" }
                    ]
                },
                "m0"
            ]]
        });
        let parsed_boxes = parse_mailboxes(&malformed_mbox);
        assert_eq!(parsed_boxes.len(), 1);
        assert_eq!(parsed_boxes[0].id, "m1");
        assert_eq!(parsed_boxes[0].role, None);
        assert!(parse_mailboxes(&json!({})).is_empty());

        let mut kw = HashMap::new();
        assert_eq!(parse_keywords(&kw), (true, false));
        kw.insert("$seen".to_string(), true);
        kw.insert("$flagged".to_string(), true);
        assert_eq!(parse_keywords(&kw), (false, true));
    }

    #[test]
    fn validates_https_same_origin_and_allows_loopback_http() {
        let sess_body = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session_for_base(&sess_body, "https://mail.example").is_ok());

        // 拒绝非回环明文 http:// 与跨源/端口不一致/协议降级 apiUrl。
        let http_body = json!({
            "apiUrl": "http://mail.example/jmap/api/",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session(&http_body).is_err());
        assert!(parse_session_for_base(&sess_body, "https://evil.example").is_err());
        assert!(parse_session_for_base(&sess_body, "https://mail.example:8443").is_err());

        // 回环测试允许 http:// 同源。
        let loopback_body = json!({
            "apiUrl": "http://127.0.0.1:8080/jmap/api/",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        let local_sess = parse_session_for_base(&loopback_body, "http://127.0.0.1:8080").unwrap();
        assert_eq!(local_sess.account_id, "u1");
        assert!(parse_session_for_base(&loopback_body, "http://127.0.0.1:9090").is_err());

        // jmap_call 直接校验 session.api_url。
        let insecure = JmapSession {
            api_url: "http://evil.example/api".to_string(),
            download_url: String::new(),
            upload_url: String::new(),
            account_id: "u1".to_string(),
            capabilities: Vec::new(),
        };
        assert!(jmap_call(&insecure, "Bearer tok", vec![]).is_err());
        let valid_sess = parse_session(&sess_body).unwrap();
        assert!(
            jmap_call_for_base(&valid_sess, "https://other.example", "Bearer tok", vec![]).is_err()
        );
    }

    #[test]
    fn parse_session_for_base_blocks_cross_origin_and_downgrade_on_download_and_upload() {
        let base = "https://mail.example";
        let valid = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "downloadUrl": "https://mail.example/jmap/download/{accountId}/{blobId}/{name}?type={type}",
            "uploadUrl": "https://mail.example/jmap/upload/{accountId}/",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session_for_base(&valid, base).is_ok());

        // downloadUrl 跨源
        let cross_dl = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "downloadUrl": "https://cdn.evil.example/dl/{accountId}/{blobId}/{name}",
            "uploadUrl": "https://mail.example/jmap/upload/{accountId}/",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session_for_base(&cross_dl, base).is_err());

        // downloadUrl 协议降级（https -> http，包括回环地址降级）
        let downgrade_dl = json!({
            "apiUrl": "https://127.0.0.1:8443/jmap/api/",
            "downloadUrl": "http://127.0.0.1:8443/jmap/download/{accountId}/{blobId}/{name}",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session_for_base(&downgrade_dl, "https://127.0.0.1:8443").is_err());

        // uploadUrl 跨源 / 端口不一致 / 非回环明文 http
        let cross_ul = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "uploadUrl": "https://mail.example:9443/jmap/upload/{accountId}/",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session_for_base(&cross_ul, base).is_err());

        let http_ul = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "uploadUrl": "http://mail.example/jmap/upload/{accountId}/",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session_for_base(&http_ul, base).is_err());

        // 禁止在 authority 中注入模板变量或内嵌凭据
        let host_placeholder = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "downloadUrl": "https://{accountId}.mail.example/dl/{blobId}/{name}",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session_for_base(&host_placeholder, base).is_err());

        let creds_in_dl = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "downloadUrl": "https://user:pass@mail.example/dl/{accountId}/{blobId}/{name}",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session_for_base(&creds_in_dl, base).is_err());
    }

    #[test]
    fn url_template_expansion_blocks_traversal_and_query_injection() {
        let sess = JmapSession {
            api_url: "https://mail.example/jmap/api/".to_string(),
            download_url:
                "https://mail.example/jmap/download/{accountId}/{blobId}/{name}?type={type}"
                    .to_string(),
            upload_url: "https://mail.example/jmap/upload/{accountId}/".to_string(),
            account_id: "acc_01".to_string(),
            capabilities: Vec::new(),
        };

        let ul = expand_upload_url(&sess).unwrap();
        assert_eq!(ul, "https://mail.example/jmap/upload/acc_01/");

        let dl = expand_download_url(&sess, "b-123", "report (1).pdf", "application/pdf").unwrap();
        assert_eq!(
            dl,
            "https://mail.example/jmap/download/acc_01/b-123/report%20%281%29.pdf?type=application%2Fpdf"
        );

        // 支持 RFC 6570 {?type} 语法
        let rfc6570_sess = JmapSession {
            download_url: "https://mail.example/jmap/download/{accountId}/{blobId}/{name}{?type}"
                .to_string(),
            ..sess.clone()
        };
        assert_eq!(
            expand_download_url(&rfc6570_sess, "b1", "a.txt", "").unwrap(),
            "https://mail.example/jmap/download/acc_01/b1/a.txt"
        );
        assert_eq!(
            expand_download_url(&rfc6570_sess, "b1", "a.txt", "text/plain").unwrap(),
            "https://mail.example/jmap/download/acc_01/b1/a.txt?type=text%2Fplain"
        );

        // 拦截路径穿越与 query/fragment 注入
        assert!(expand_download_url(&sess, "../other", "a.txt", "text/plain").is_err());
        assert!(expand_download_url(&sess, "b1/sub", "a.txt", "text/plain").is_err());
        assert!(expand_download_url(&sess, "b1?admin=1", "a.txt", "text/plain").is_err());
        assert!(expand_download_url(&sess, "b1", "../../etc/passwd", "text/plain").is_err());
        assert!(expand_download_url(&sess, "b1", "..", "text/plain").is_err());
        assert!(expand_download_url(&sess, "b1", "a.txt#frag", "text/plain").is_err());
        assert!(expand_download_url(&sess, "b1", "a.txt", "text/plain&evil=1").is_err());

        let traversal_acct = JmapSession {
            account_id: "../admin".to_string(),
            ..sess.clone()
        };
        assert!(expand_upload_url(&traversal_acct).is_err());
        assert!(expand_download_url(&traversal_acct, "b1", "a.txt", "text/plain").is_err());

        // 未展开未知占位符也应拦截
        let unknown_var = JmapSession {
            download_url: "https://mail.example/jmap/download/{accountId}/{unknown}/{name}"
                .to_string(),
            ..sess
        };
        assert!(expand_download_url(&unknown_var, "b1", "a.txt", "text/plain").is_err());
    }

    #[test]
    fn parses_method_response_errors_and_request_errors() {
        let method_err = json!({
            "methodResponses": [[
                "error",
                {
                    "type": "cannotCalculateChanges",
                    "description": "State token expired"
                },
                "ec0"
            ]]
        });
        let err = check_method_responses(&method_err).unwrap_err();
        assert!(err.contains("cannotCalculateChanges"), "{err}");
        assert!(err.contains("State token expired"), "{err}");
        assert!(err.contains("ec0"), "{err}");

        // parse_email_query_response / parse_changes_response 也会触发错误校验
        assert!(parse_email_query_response(&method_err).is_err());
        assert!(parse_changes_response(&method_err, "Email/changes").is_err());

        // 顶层 RFC 7807 请求级错误
        let req_err = json!({
            "type": "urn:ietf:params:jmap:error:limit",
            "status": 400,
            "detail": "Too many method calls"
        });
        let err = check_method_responses(&req_err).unwrap_err();
        assert!(err.contains("Too many method calls"), "{err}");
    }

    #[test]
    fn builds_and_parses_email_query_and_email_get() {
        let query_call = build_email_query_call("u1", Some("mb-inbox"), 20, 50, "q0").unwrap();
        assert_eq!(query_call[0], "Email/query");
        assert_eq!(query_call[1]["filter"]["inMailbox"], "mb-inbox");
        assert_eq!(query_call[1]["sort"][0]["property"], "receivedAt");
        assert_eq!(query_call[1]["sort"][0]["isAscending"], false);
        assert_eq!(query_call[1]["position"], 20);
        assert_eq!(query_call[1]["limit"], 50);
        assert_eq!(query_call[1]["calculateTotal"], true);
        assert!(build_email_query_call("u1", None, 0, 0, "q0").is_err());

        let query_resp = json!({
            "methodResponses": [[
                "Email/query",
                {
                    "accountId": "u1",
                    "queryState": "qs-99",
                    "canCalculateChanges": true,
                    "position": 20,
                    "total": 142,
                    "ids": ["e1", "e2"]
                },
                "q0"
            ]]
        });
        let qres = parse_email_query_response(&query_resp).unwrap();
        assert_eq!(qres.query_state, "qs-99");
        assert_eq!(qres.total, Some(142));
        assert_eq!(qres.ids, vec!["e1", "e2"]);
        assert!(qres.can_calculate_changes);

        let get_call = build_email_get_call("u1", &["e1".to_string()], true, "g0");
        assert_eq!(get_call[0], "Email/get");
        assert_eq!(get_call[1]["fetchTextBodyValues"], true);
        assert_eq!(get_call[1]["fetchHTMLBodyValues"], true);

        let get_resp = json!({
            "methodResponses": [[
                "Email/get",
                {
                    "accountId": "u1",
                    "state": "st-10",
                    "list": [{
                        "id": "e1",
                        "blobId": "b1",
                        "threadId": "t1",
                        "mailboxIds": { "mb-inbox": true },
                        "keywords": { "$flagged": true },
                        "subject": "Quarterly Report",
                        "from": [{ "name": "Alice", "email": "alice@example.com" }],
                        "to": [{ "email": "bob@example.com" }],
                        "receivedAt": "2026-12-01T10:00:00Z",
                        "preview": "Attached is the Q4 report.",
                        "hasAttachment": true,
                        "textBody": [{ "partId": "p1", "type": "text/plain", "size": 24 }],
                        "htmlBody": [{ "partId": "p2", "type": "text/html", "size": 48 }],
                        "attachments": [{
                            "blobId": "att-b1",
                            "type": "application/pdf",
                            "name": "q4.pdf",
                            "size": 1024,
                            "disposition": "attachment"
                        }],
                        "bodyValues": {
                            "p1": { "value": "Plain text body", "isEncodingProblem": false, "isTruncated": false },
                            "p2": { "value": "<p>HTML body</p>", "isEncodingProblem": false, "isTruncated": false }
                        }
                    }],
                    "notFound": ["missing-1"]
                },
                "g0"
            ]]
        });
        let gres = parse_email_get_response(&get_resp).unwrap();
        assert_eq!(gres.state, "st-10");
        assert_eq!(gres.not_found, vec!["missing-1"]);
        assert_eq!(gres.list.len(), 1);
        let mail = &gres.list[0];
        assert_eq!(mail.subject, "Quarterly Report");
        assert!(mail.has_attachment);
        assert_eq!(mail.attachments.len(), 1);
        assert_eq!(mail.attachments[0].name.as_deref(), Some("q4.pdf"));
        assert_eq!(mail.text_body_content().as_deref(), Some("Plain text body"));
        assert_eq!(
            mail.html_body_content().as_deref(),
            Some("<p>HTML body</p>")
        );
        let summary = mail.to_summary();
        assert!(summary.unread);
        assert!(summary.flagged);
        assert_eq!(summary.from, "Alice <alice@example.com>");
    }

    #[test]
    fn builds_and_parses_email_set_and_changes() {
        let mut updates = HashMap::new();
        updates.insert(
            "e1".to_string(),
            JmapEmailUpdate {
                seen: Some(true),
                flagged: Some(false),
                move_to_mailboxes: Some(vec!["mb-archive".to_string()]),
                ..JmapEmailUpdate::default()
            },
        );
        let set_call =
            build_email_set_call("u1", Some("st-10"), &updates, &["e2".to_string()], "s0").unwrap();
        assert_eq!(set_call[0], "Email/set");
        assert_eq!(set_call[1]["ifInState"], "st-10");
        assert_eq!(set_call[1]["update"]["e1"]["keywords/$seen"], true);
        assert_eq!(
            set_call[1]["update"]["e1"]["keywords/$flagged"],
            Value::Null
        );
        assert_eq!(
            set_call[1]["update"]["e1"]["mailboxIds"],
            json!({ "mb-archive": true })
        );
        assert_eq!(set_call[1]["destroy"], json!(["e2"]));

        let set_resp = json!({
            "methodResponses": [[
                "Email/set",
                {
                    "accountId": "u1",
                    "oldState": "st-10",
                    "newState": "st-11",
                    "updated": { "e1": null },
                    "destroyed": ["e2"]
                },
                "s0"
            ]]
        });
        let sres = parse_set_response(&set_resp, "Email/set", Some("s0")).unwrap();
        assert_eq!(sres.new_state.as_deref(), Some("st-11"));
        assert_eq!(sres.updated, vec!["e1"]);
        assert_eq!(sres.destroyed, vec!["e2"]);
        assert!(sres.ensure_all_succeeded().is_ok());

        let partial_fail = json!({
            "methodResponses": [[
                "Email/set",
                {
                    "accountId": "u1",
                    "notUpdated": {
                        "e1": { "type": "notFound", "description": "Email disappeared" }
                    }
                },
                "s0"
            ]]
        });
        let sres_fail = parse_set_response(&partial_fail, "Email/set", Some("s0")).unwrap();
        assert!(sres_fail.ensure_all_succeeded().is_err());

        // Email/changes & Mailbox/changes
        let ec_call = build_email_changes_call("u1", "st-10", Some(100), "ec0").unwrap();
        assert_eq!(ec_call[0], "Email/changes");
        assert_eq!(ec_call[1]["sinceState"], "st-10");
        assert_eq!(ec_call[1]["maxChanges"], 100);
        assert!(build_mailbox_changes_call("u1", "", None, "mc0").is_err());

        let ec_resp = json!({
            "methodResponses": [[
                "Email/changes",
                {
                    "accountId": "u1",
                    "oldState": "st-10",
                    "newState": "st-12",
                    "hasMoreChanges": false,
                    "created": ["e3"],
                    "updated": ["e1"],
                    "destroyed": ["e2"]
                },
                "ec0"
            ]]
        });
        let cres = parse_changes_response(&ec_resp, "Email/changes").unwrap();
        assert_eq!(cres.old_state, "st-10");
        assert_eq!(cres.new_state, "st-12");
        assert!(!cres.has_more_changes);
        assert_eq!(cres.created, vec!["e3"]);
        assert_eq!(cres.updated, vec!["e1"]);
        assert_eq!(cres.destroyed, vec!["e2"]);
    }

    #[test]
    fn builds_and_parses_submit_email() {
        let req = JmapSubmitEmailRequest {
            mailbox_id: "mb-drafts".to_string(),
            sent_mailbox_id: Some("mb-sent".to_string()),
            identity_id: Some("id-1".to_string()),
            from: vec![JmapEmailAddress {
                name: Some("Alice".to_string()),
                email: "alice@example.com".to_string(),
            }],
            to: vec![JmapEmailAddress {
                name: None,
                email: "bob@example.com".to_string(),
            }],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: "Hello JMAP".to_string(),
            text_body: "Body text".to_string(),
            html_body: Some("<p>Body text</p>".to_string()),
            attachments: vec![JmapOutgoingAttachment {
                blob_id: "blob-att".to_string(),
                mime_type: "text/plain".to_string(),
                name: "note.txt".to_string(),
                disposition: None,
            }],
        };
        let calls = build_submit_email_calls("u1", &req).unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0][0], "Email/set");
        assert_eq!(calls[1][0], "EmailSubmission/set");
        assert_eq!(calls[1][1]["create"]["sub0"]["emailId"], "#draft0");
        assert_eq!(calls[1][1]["create"]["sub0"]["identityId"], "id-1");
        assert_eq!(
            calls[1][1]["onSuccessUpdateEmail"]["#sub0"]["mailboxIds"]["mb-sent"],
            true
        );

        let resp = json!({
            "methodResponses": [
                [
                    "Email/set",
                    {
                        "accountId": "u1",
                        "created": {
                            "draft0": { "id": "em-777", "threadId": "th-77", "size": 512 }
                        }
                    },
                    "e0"
                ],
                [
                    "EmailSubmission/set",
                    {
                        "accountId": "u1",
                        "created": {
                            "sub0": { "id": "sub-999", "sendAt": "2026-12-01T12:00:00Z" }
                        }
                    },
                    "s0"
                ]
            ]
        });
        let submitted = parse_submit_email_response(&resp).unwrap();
        assert_eq!(submitted.email_id, "em-777");
        assert_eq!(submitted.submission_id, "sub-999");
        assert_eq!(submitted.thread_id.as_deref(), Some("th-77"));
        assert_eq!(submitted.send_at.as_deref(), Some("2026-12-01T12:00:00Z"));

        // EmailSubmission/set notCreated 应返回明确错误
        let fail_resp = json!({
            "methodResponses": [
                [
                    "Email/set",
                    {
                        "accountId": "u1",
                        "created": { "draft0": { "id": "em-777" } }
                    },
                    "e0"
                ],
                [
                    "EmailSubmission/set",
                    {
                        "accountId": "u1",
                        "notCreated": {
                            "sub0": { "type": "forbiddenFrom", "description": "Sender not allowed" }
                        }
                    },
                    "s0"
                ]
            ]
        });
        let err = parse_submit_email_response(&fail_resp).unwrap_err();
        assert!(err.contains("forbiddenFrom"), "{err}");
    }

    #[test]
    fn enforces_bounded_reads_and_redacts_auth_header_in_errors() {
        let oversized = "x".repeat(128);
        let resp = ureq::Response::new(200, "OK", &oversized).unwrap();
        let err = read_bytes_bounded(resp, 64, "测试有界读取").unwrap_err();
        assert!(err.contains("安全上限"), "{err}");

        let ok_resp = ureq::Response::new(200, "OK", r#"{"ok":true}"#).unwrap();
        let val = read_json_bounded(ok_resp, 64, "测试JSON").unwrap();
        assert_eq!(val["ok"], true);

        // 验证任何错误路径均不会回显 auth_header 凭据
        let secret_auth = "Bearer super-secret-jmap-token-9999";
        let insecure_sess = JmapSession {
            api_url: "http://evil.example/jmap/api".to_string(),
            download_url: "https://evil.example/dl/{accountId}/{blobId}/{name}".to_string(),
            upload_url: "https://evil.example/ul/{accountId}/".to_string(),
            account_id: "u1".to_string(),
            capabilities: Vec::new(),
        };
        for err in [
            discover_session("http://evil.example", secret_auth).unwrap_err(),
            jmap_call(&insecure_sess, secret_auth, vec![]).unwrap_err(),
            download_blob(&insecure_sess, secret_auth, "b1", "a.txt", "text/plain").unwrap_err(),
            upload_blob(&insecure_sess, secret_auth, "text/plain", b"hi").unwrap_err(),
            discover_session("https://mail.example", "Bearer bad\r\nInjected: 1").unwrap_err(),
            format_jmap_http_error(
                "JMAP 请求失败",
                ureq::Error::Status(
                    401,
                    ureq::Response::new(401, "Unauthorized", secret_auth).unwrap(),
                ),
            ),
        ] {
            assert!(!err.contains(secret_auth), "错误消息泄露了凭据: {err}");
            assert!(!err.contains("Injected"), "错误消息泄露了输入凭据: {err}");
        }
    }

    #[test]
    fn builds_bearer_and_basic_auth_headers() {
        assert_eq!(
            build_auth_header("", "fmu1-secret-token").unwrap(),
            "Bearer fmu1-secret-token"
        );
        assert_eq!(
            build_auth_header("  ", "Bearer already-prefixed").unwrap(),
            "Bearer already-prefixed"
        );
        assert_eq!(
            build_auth_header("alice@example.com", "s3cr3t").unwrap(),
            "Basic YWxpY2VAZXhhbXBsZS5jb206czNjcjN0"
        );
        assert!(build_auth_header("", "   ").is_err());
        assert!(build_auth_header("alice:bad", "pass").is_err());
        assert!(build_auth_header("", "tok\r\nX: 1").is_err());
    }

    #[test]
    fn maps_jmap_mailboxes_and_email_headers() {
        let mailboxes = vec![
            JmapMailbox {
                id: "mb-inbox".to_string(),
                name: "Inbox".to_string(),
                role: Some("inbox".to_string()),
                total_emails: 12,
                unread_emails: 3,
            },
            JmapMailbox {
                id: "mb-sent".to_string(),
                name: "Sent Items".to_string(),
                role: Some("sent".to_string()),
                total_emails: 5,
                unread_emails: 0,
            },
            JmapMailbox {
                id: "mb-custom".to_string(),
                name: "Work".to_string(),
                role: None,
                total_emails: 2,
                unread_emails: 1,
            },
        ];
        let mapped = mailboxes_to_remote_folders(&mailboxes);
        assert_eq!(mapped.len(), 3);
        assert_eq!(mapped[0].0.name, "收件箱");
        assert_eq!(mapped[0].0.path, "mb-inbox");
        assert!(mapped[0].1);
        assert_eq!(mapped[1].0.name, "已发送");
        assert!(!mapped[1].1);
        assert_eq!(mapped[2].0.name, "Work");
        assert!(!mapped[2].1);

        let email = JmapEmail {
            id: "em-42".to_string(),
            blob_id: "b-42".to_string(),
            thread_id: "th-42".to_string(),
            mailbox_ids: HashMap::from([("mb-inbox".to_string(), true)]),
            keywords: HashMap::from([("$flagged".to_string(), true)]),
            subject: "Re: JMAP Sync".to_string(),
            from: vec![JmapEmailAddress {
                name: Some("Alice".to_string()),
                email: "alice@example.com".to_string(),
            }],
            to: vec![JmapEmailAddress {
                name: None,
                email: "bob@example.com".to_string(),
            }],
            cc: Vec::new(),
            received_at: "2026-12-16T08:30:00Z".to_string(),
            preview: "Line1\nLine2".to_string(),
            has_attachment: true,
            message_id: vec!["msg-2@example.com".to_string()],
            in_reply_to: vec!["<msg-1@example.com>".to_string()],
            references: vec![
                "msg-0@example.com".to_string(),
                "<msg-1@example.com>".to_string(),
            ],
            text_body: Vec::new(),
            html_body: Vec::new(),
            attachments: Vec::new(),
            body_values: HashMap::new(),
            headers: Vec::new(),
        };
        let (hdr, remote_id) = email_to_cached_header(&email);
        assert_eq!(remote_id, "em-42");
        assert!(hdr.uid >= 1);
        assert_eq!(hdr.message_id, "<msg-2@example.com>");
        assert_eq!(hdr.in_reply_to, "<msg-1@example.com>");
        assert_eq!(
            hdr.references_header,
            "<msg-0@example.com> <msg-1@example.com>"
        );
        assert_eq!(hdr.sender, "Alice <alice@example.com>");
        assert_eq!(hdr.recipients, "bob@example.com");
        assert_eq!(hdr.preview, "Line1 Line2");
        assert!(hdr.unread);
        assert!(hdr.flagged);
        assert!(hdr.has_attachment);
        assert!(hdr.date_ts > 0);
    }

    #[test]
    fn builds_and_parses_pipelined_query_get_and_identities() {
        let calls = build_query_and_get_calls(
            "u1",
            Some("mb-1"),
            Some("2026-11-01T00:00:00Z"),
            None,
            None,
            0,
            50,
            false,
        )
        .unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0][0], "Email/query");
        assert_eq!(calls[0][1]["filter"]["inMailbox"], "mb-1");
        assert_eq!(calls[0][1]["filter"]["after"], "2026-11-01T00:00:00Z");
        assert_eq!(calls[1][0], "Email/get");
        assert_eq!(calls[1][1]["#ids"]["resultOf"], "q0");

        let resp = json!({
            "methodResponses": [
                [
                    "Email/query",
                    {
                        "accountId": "u1",
                        "queryState": "qs-1",
                        "canCalculateChanges": true,
                        "position": 0,
                        "total": 2,
                        "ids": ["e1"]
                    },
                    "q0"
                ],
                [
                    "Email/get",
                    {
                        "accountId": "u1",
                        "state": "st-1",
                        "list": [{
                            "id": "e1",
                            "blobId": "b1",
                            "threadId": "t1",
                            "subject": "Hi",
                            "messageId": ["m1@example.com"]
                        }],
                        "notFound": []
                    },
                    "g0"
                ]
            ]
        });
        let (emails, next_pos) = parse_query_and_get_response(&resp, 1).unwrap();
        assert_eq!(emails.len(), 1);
        assert_eq!(emails[0].message_id, vec!["m1@example.com"]);
        assert_eq!(next_pos, Some(1));

        let id_resp = json!({
            "methodResponses": [[
                "Identity/get",
                {
                    "accountId": "u1",
                    "list": [{
                        "id": "id-1",
                        "name": "Alice",
                        "email": "alice@example.com",
                        "mayDelete": false
                    }]
                },
                "id0"
            ]]
        });
        let ids = parse_identities(&id_resp).unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0].id, "id-1");
        assert_eq!(ids[0].email, "alice@example.com");
    }

    #[test]
    fn guess_mime_type_covers_common_office_archive_and_media_extensions() {
        use std::path::Path;

        assert_eq!(
            guess_mime_type(Path::new("report.doc")),
            "application/msword"
        );
        assert_eq!(
            guess_mime_type(Path::new("report.DOCX")),
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        );
        assert_eq!(
            guess_mime_type(Path::new("sheet.xls")),
            "application/vnd.ms-excel"
        );
        assert_eq!(
            guess_mime_type(Path::new("sheet.xlsx")),
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        );
        assert_eq!(
            guess_mime_type(Path::new("deck.ppt")),
            "application/vnd.ms-powerpoint"
        );
        assert_eq!(
            guess_mime_type(Path::new("deck.pptx")),
            "application/vnd.openxmlformats-officedocument.presentationml.presentation"
        );
        assert_eq!(guess_mime_type(Path::new("invite.ics")), "text/calendar");
        assert_eq!(guess_mime_type(Path::new("data.xml")), "application/xml");
        assert_eq!(guess_mime_type(Path::new("scan.bmp")), "image/bmp");
        assert_eq!(
            guess_mime_type(Path::new("bundle.7z")),
            "application/x-7z-compressed"
        );
        assert_eq!(
            guess_mime_type(Path::new("bundle.rar")),
            "application/vnd.rar"
        );
        assert_eq!(guess_mime_type(Path::new("bundle.gz")), "application/gzip");
        assert_eq!(guess_mime_type(Path::new("bundle.tgz")), "application/gzip");
        assert_eq!(
            guess_mime_type(Path::new("bundle.tar")),
            "application/x-tar"
        );
        assert_eq!(guess_mime_type(Path::new("clip.mp3")), "audio/mpeg");
        assert_eq!(guess_mime_type(Path::new("clip.wav")), "audio/wav");
        assert_eq!(guess_mime_type(Path::new("demo.MP4")), "video/mp4");
        assert_eq!(guess_mime_type(Path::new("spec.pdf")), "application/pdf");
        assert_eq!(
            guess_mime_type(Path::new("archive.unknownext")),
            "application/octet-stream"
        );
        assert_eq!(
            guess_mime_type(Path::new("no_extension")),
            "application/octet-stream"
        );
    }
}
