//! 云存储统一抽象层与多后端实现（Nextcloud / WebDAV / Amazon S3 兼容 / Dropbox）。
//!
//! 所有网络请求统一经 [`crate::proxy::agent_builder`]（禁用自动重定向）发送，
//! API 应答体读取强制限制在 [`MAX_API_RESPONSE_BYTES`] 以内，非回环主机禁止
//! 明文 `http://` 传输凭据，分享链接须校验协议合法性。

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use ring::hmac;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cloud_nextcloud::{
    self, ensure_2xx, http_agent, http_err, make_folders, open_local_file_with_meta,
    percent_encode_segment, stamped_file_name, HTTP_TIMEOUT_SECS, PROBE_TIMEOUT_SECS,
};
use crate::config::CloudStorageAccount;

/// API JSON/文本响应体最大读取字节数（2 MiB），防止异常/畸形大应答导致 OOM。
pub const MAX_API_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// S3 Presigned GET URL 默认与最大有效期（7 天 = 604800 秒）。
pub const DEFAULT_S3_PRESIGN_EXPIRES_SECS: u64 = 7 * 24 * 3600;
/// Dropbox 单次直传上限（140 MiB，留出低于官方 150 MiB 硬限的安全余量）。
pub const DROPBOX_SINGLE_UPLOAD_MAX_BYTES: u64 = 140 * 1024 * 1024;
/// Dropbox 分片会话默认单片大小（8 MiB）。
pub const DROPBOX_CHUNK_SIZE_BYTES: u64 = 8 * 1024 * 1024;

const EMPTY_SHA256_HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const DROPBOX_CURRENT_ACCOUNT_URL: &str = "https://api.dropboxapi.com/2/users/get_current_account";
const DROPBOX_UPLOAD_URL: &str = "https://content.dropboxapi.com/2/files/upload";
const DROPBOX_UPLOAD_SESSION_START_URL: &str =
    "https://content.dropboxapi.com/2/files/upload_session/start";
const DROPBOX_UPLOAD_SESSION_APPEND_URL: &str =
    "https://content.dropboxapi.com/2/files/upload_session/append_v2";
const DROPBOX_UPLOAD_SESSION_FINISH_URL: &str =
    "https://content.dropboxapi.com/2/files/upload_session/finish";
const DROPBOX_CREATE_SHARED_LINK_URL: &str =
    "https://api.dropboxapi.com/2/sharing/create_shared_link_with_settings";
const DROPBOX_LIST_SHARED_LINKS_URL: &str =
    "https://api.dropboxapi.com/2/sharing/list_shared_links";

/// 支持的云存储后端类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudProviderKind {
    Nextcloud,
    WebDav,
    S3,
    Dropbox,
}

impl CloudProviderKind {
    /// 按配置字符串解析云存储后端（大小写不敏感）。
    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "nextcloud" => Some(Self::Nextcloud),
            "webdav" => Some(Self::WebDav),
            "s3" | "amazon s3" | "amazons3" | "aws s3" | "aws-s3" => Some(Self::S3),
            "dropbox" => Some(Self::Dropbox),
            _ => None,
        }
    }

    /// 持久化配置中使用的标准提供商标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nextcloud => "Nextcloud",
            Self::WebDav => "WebDAV",
            Self::S3 => "S3",
            Self::Dropbox => "Dropbox",
        }
    }

    /// 界面展示名称。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Nextcloud => "Nextcloud",
            Self::WebDav => "WebDAV",
            Self::S3 => "Amazon S3",
            Self::Dropbox => "Dropbox",
        }
    }
}

/// 统一上传并生成分享链接的输出结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudUploadOutcome {
    pub file_name: String,
    pub size_bytes: u64,
    pub share_url: String,
    pub expires_at: Option<String>,
    pub provider: CloudProviderKind,
}

/// 校验账号配置的关键字段是否已填写且合法。
pub fn is_cloud_account_configured(account: &CloudStorageAccount) -> bool {
    let Some(kind) = CloudProviderKind::parse(&account.provider) else {
        return false;
    };
    match kind {
        CloudProviderKind::Nextcloud => {
            cloud_nextcloud::validate_base_url(&account.server_url).is_ok()
                && !account.username.trim().is_empty()
        }
        CloudProviderKind::WebDav => {
            validate_service_url(&account.server_url, "WebDAV 服务器地址").is_ok()
                && !account.username.trim().is_empty()
                && parse_webdav_target(&account.bucket_or_path).is_ok()
        }
        CloudProviderKind::S3 => {
            validate_service_url(&account.server_url, "S3 端点地址").is_ok()
                && !account.username.trim().is_empty()
                && parse_s3_target(&account.bucket_or_path).is_ok()
        }
        CloudProviderKind::Dropbox => !account.username.trim().is_empty(),
    }
}

/// 统一验证云盘账号连通性与凭据有效性。
pub fn verify_cloud_account(account: &CloudStorageAccount, secret: &str) -> Result<String, String> {
    let kind = CloudProviderKind::parse(&account.provider)
        .ok_or_else(|| format!("不支持的云存储类型：{}", account.provider.trim()))?;
    match kind {
        CloudProviderKind::Nextcloud => {
            cloud_nextcloud::verify_nextcloud(&account.server_url, &account.username, secret)
        }
        CloudProviderKind::WebDav => verify_webdav(&account.server_url, &account.username, secret),
        CloudProviderKind::S3 => verify_s3(
            &account.server_url,
            &account.username,
            secret,
            &account.bucket_or_path,
        ),
        CloudProviderKind::Dropbox => verify_dropbox(&account.username, secret),
    }
}

/// 统一上传本地文件并生成公开分享（或预签名）链接。
pub fn upload_and_share_cloud_account(
    account: &CloudStorageAccount,
    secret: &str,
    path: &Path,
) -> Result<CloudUploadOutcome, String> {
    let kind = CloudProviderKind::parse(&account.provider)
        .ok_or_else(|| format!("不支持的云存储类型：{}", account.provider.trim()))?;
    match kind {
        CloudProviderKind::Nextcloud => {
            let outcome = cloud_nextcloud::upload_and_share(
                &account.server_url,
                &account.username,
                &account.bucket_or_path,
                secret,
                path,
            )?;
            Ok(CloudUploadOutcome {
                file_name: outcome.file_name,
                size_bytes: outcome.size_bytes,
                share_url: outcome.url,
                expires_at: None,
                provider: CloudProviderKind::Nextcloud,
            })
        }
        CloudProviderKind::WebDav => upload_and_share_webdav(
            &account.server_url,
            &account.username,
            &account.bucket_or_path,
            secret,
            path,
        ),
        CloudProviderKind::S3 => upload_and_share_s3(
            &account.server_url,
            &account.username,
            secret,
            &account.bucket_or_path,
            path,
        ),
        CloudProviderKind::Dropbox => {
            upload_and_share_dropbox(&account.username, &account.bucket_or_path, secret, path)
        }
    }
}

// ---------------------------------------------------------------------------
// 通用安全校验与响应读取辅助
// ---------------------------------------------------------------------------

fn validate_service_url(raw: &str, label: &str) -> Result<url::Url, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(format!("请先填写{label}"));
    }
    let parsed =
        url::Url::parse(trimmed).map_err(|_| format!("请填写有效的{label}（需为 https://）"))?;
    let Some(host) = parsed.host_str() else {
        return Err(format!("{label}缺少有效主机名"));
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("{label}仅支持 http:// 或 https:// 协议"));
    }
    if parsed.scheme().eq_ignore_ascii_case("http") && !crate::proxy::is_loopback_host(host) {
        return Err(format!(
            "非本地回环主机禁止通过明文 http:// 连接{label}，请改用 https://"
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(format!("{label}不能包含查询参数或片段标识"));
    }
    Ok(parsed)
}

fn format_normalized_base_url(parsed: &url::Url) -> String {
    let mut s = parsed.as_str().trim_end_matches('/').to_string();
    while s.ends_with('/') {
        s.pop();
    }
    s
}

fn validate_share_url(raw: &str, require_https: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    let parsed =
        url::Url::parse(trimmed).map_err(|_| "服务端返回的分享链接格式无效".to_string())?;
    let Some(host) = parsed.host_str() else {
        return Err("服务端返回的分享链接缺少主机名".to_string());
    };
    if require_https {
        if !parsed.scheme().eq_ignore_ascii_case("https") {
            return Err("服务端返回的分享链接必须使用 https:// 协议".to_string());
        }
    } else if !matches!(parsed.scheme(), "http" | "https") {
        return Err("服务端返回的分享链接协议不受支持（仅允许 http/https）".to_string());
    } else if parsed.scheme().eq_ignore_ascii_case("http") && !crate::proxy::is_loopback_host(host)
    {
        // 非回环分享链接仅要求 http(s)://，此处保持对 http(s) 的基础合法性放行
    }
    Ok(trimmed.to_string())
}

fn read_response_string_bounded(resp: ureq::Response, context: &str) -> Result<String, String> {
    let mut buf = Vec::new();
    resp.into_reader()
        .take((MAX_API_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{context}：无法读取服务端应答：{e}"))?;
    if buf.len() > MAX_API_RESPONSE_BYTES {
        return Err(format!(
            "{context}：服务端应答体超过 {MAX_API_RESPONSE_BYTES} 字节限制"
        ));
    }
    String::from_utf8(buf).map_err(|e| format!("{context}：服务端应答不是有效 UTF-8：{e}"))
}

fn url_host_header(parsed: &url::Url) -> Result<String, String> {
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL 缺少主机名".to_string())?;
    Ok(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

// ---------------------------------------------------------------------------
// WebDAV 后端
// ---------------------------------------------------------------------------

/// 解析后的 WebDAV 目标配置（上传目录 + 可选公开下载前缀）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebDavTarget {
    pub encoded_dir: String,
    pub public_base_url: Option<String>,
}

/// 解析 WebDAV `bucket_or_path`：支持 `<upload_dir>` 或 `<upload_dir>|<public_base_url>`。
///
/// 会自动净化路径中的 `.` / `..` 段防止目录穿越，并对非回环明文 `http://` 公开前缀予以拒绝。
pub fn parse_webdav_target(bucket_or_path: &str) -> Result<WebDavTarget, String> {
    let (dir_part, public_part) = match bucket_or_path.split_once('|') {
        Some((d, p)) => (d, Some(p)),
        None => (bucket_or_path, None),
    };
    let encoded_dir = cloud_nextcloud::encoded_remote_dir(dir_part);
    let public_base_url = match public_part {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed = validate_service_url(raw, "WebDAV 公开下载前缀")?;
            Some(format_normalized_base_url(&parsed))
        }
        _ => None,
    };
    Ok(WebDavTarget {
        encoded_dir,
        public_base_url,
    })
}

/// 验证 WebDAV 连通性与 Basic 认证（优先 `PROPFIND Depth: 0`，不支持时回退 `OPTIONS`）。
pub fn verify_webdav(server_url: &str, username: &str, password: &str) -> Result<String, String> {
    if username.trim().is_empty() || password.is_empty() {
        return Err("请先填写 WebDAV 用户名与密码".to_string());
    }
    let base_parsed = validate_service_url(server_url, "WebDAV 服务器地址")?;
    let base = format_normalized_base_url(&base_parsed);
    let authz = cloud_nextcloud::basic_auth_header(username, password);
    let agent = http_agent(&base, PROBE_TIMEOUT_SECS);

    let propfind_res = agent
        .request("PROPFIND", &base)
        .set("Authorization", &authz)
        .set("Depth", "0")
        .call();

    match propfind_res {
        Ok(resp) => {
            let resp = ensure_2xx("连接 WebDAV", resp)?;
            let _ = read_response_string_bounded(resp, "连接 WebDAV")?;
            Ok(format!("{} ({})", base, username.trim()))
        }
        Err(ureq::Error::Status(401 | 403, _)) => {
            Err("WebDAV 认证失败：用户名或密码不正确".to_string())
        }
        Err(ureq::Error::Status(405 | 501, _)) => {
            let opt_resp = agent
                .request("OPTIONS", &base)
                .set("Authorization", &authz)
                .call()
                .map_err(|e| match e {
                    ureq::Error::Status(401 | 403, _) => {
                        "WebDAV 认证失败：用户名或密码不正确".to_string()
                    }
                    other => http_err("连接 WebDAV", other),
                })?;
            let opt_resp = ensure_2xx("连接 WebDAV", opt_resp)?;
            let _ = read_response_string_bounded(opt_resp, "连接 WebDAV")?;
            Ok(format!("{} ({})", base, username.trim()))
        }
        Err(e) => Err(http_err("连接 WebDAV", e)),
    }
}

/// 上传文件到 WebDAV 目录并生成公开下载链接（有公开前缀时使用公开前缀，否则返回只读 WebDAV 文件地址）。
pub fn upload_and_share_webdav(
    server_url: &str,
    username: &str,
    bucket_or_path: &str,
    password: &str,
    path: &Path,
) -> Result<CloudUploadOutcome, String> {
    if username.trim().is_empty() || password.is_empty() {
        return Err("WebDAV 账号配置不完整：缺少用户名或密码".to_string());
    }
    let base_parsed = validate_service_url(server_url, "WebDAV 服务器地址")?;
    let base = format_normalized_base_url(&base_parsed);
    let target = parse_webdav_target(bucket_or_path)?;
    let (mut file, name, size) = open_local_file_with_meta(path)?;
    let authz = cloud_nextcloud::basic_auth_header(username, password);
    let probe_agent = http_agent(&base, PROBE_TIMEOUT_SECS);
    let upload_agent = http_agent(&base, HTTP_TIMEOUT_SECS);

    make_folders(&probe_agent, &base, &target.encoded_dir, &authz)?;

    let mut remote_name = name.clone();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut uploaded_url = None;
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
        let encoded_name = percent_encode_segment(&remote_name);
        let put_url = format!("{base}{}/{encoded_name}", target.encoded_dir);
        match upload_agent
            .put(&put_url)
            .set("Authorization", &authz)
            .set("If-None-Match", "*")
            .set("Content-Length", &size.to_string())
            .set("Content-Type", "application/octet-stream")
            .send(&mut file)
        {
            Ok(resp) => {
                ensure_2xx(&format!("上传 {name}"), resp)?;
                uploaded_url = Some(put_url);
                break;
            }
            Err(ureq::Error::Status(412, _)) if attempt < 3 => continue,
            Err(e) => return Err(http_err(&format!("上传 {name}"), e)),
        }
    }
    let dav_file_url = uploaded_url.ok_or_else(|| format!("上传 {name} 失败：云端同名文件冲突"))?;
    let raw_share_url = match target.public_base_url {
        Some(pub_base) => format!(
            "{pub_base}{}/{}",
            target.encoded_dir,
            percent_encode_segment(&remote_name)
        ),
        None => dav_file_url,
    };
    let share_url = validate_share_url(&raw_share_url, false)?;
    Ok(CloudUploadOutcome {
        file_name: remote_name,
        size_bytes: size,
        share_url,
        expires_at: None,
        provider: CloudProviderKind::WebDav,
    })
}

// ---------------------------------------------------------------------------
// Amazon S3 / 兼容对象存储（AWS Signature Version 4）
// ---------------------------------------------------------------------------

/// 解析后的 S3 目标参数（Bucket、Region 与可选对象键前缀）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3Target {
    pub bucket: String,
    pub region: String,
    pub prefix: String,
}

fn is_valid_s3_bucket(bucket: &str) -> bool {
    let bytes = bucket.as_bytes();
    if !(3..=63).contains(&bytes.len()) || bucket.contains("..") {
        return false;
    }
    let valid_chars = bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.'));
    let ends_alnum = bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric);
    valid_chars && ends_alnum
}

fn is_valid_s3_region(region: &str) -> bool {
    !region.is_empty()
        && region.len() <= 64
        && region
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-'))
}

/// 解析 S3 `bucket_or_path`：支持 `bucket`、`bucket@region`、`bucket@region/prefix`、`bucket/prefix`。
pub fn parse_s3_target(bucket_or_path: &str) -> Result<S3Target, String> {
    let trimmed = bucket_or_path.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return Err("请填写 S3 Bucket 名称".to_string());
    }
    let (head, raw_prefix) = match trimmed.split_once('/') {
        Some((h, p)) => (h, p),
        None => (trimmed, ""),
    };
    let (bucket_raw, region_raw) = match head.split_once('@') {
        Some((b, r)) => (b, Some(r)),
        None => (head, None),
    };
    let bucket = bucket_raw.trim();
    if !is_valid_s3_bucket(bucket) {
        return Err(
            "S3 Bucket 名称无效（需 3-63 个小写字母/数字/点/连字符，且不能包含 ..）".to_string(),
        );
    }
    let region = match region_raw {
        Some(r) => {
            let r = r.trim();
            if !is_valid_s3_region(r) {
                return Err("S3 Region 格式无效".to_string());
            }
            r.to_string()
        }
        None => "us-east-1".to_string(),
    };
    let prefix_parts: Vec<&str> = raw_prefix
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect();
    let prefix = prefix_parts.join("/");
    Ok(S3Target {
        bucket: bucket.to_string(),
        region,
        prefix,
    })
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let signing_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&signing_key, data).as_ref().to_vec()
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    hex_lower(&Sha256::digest(data))
}

/// RFC 3986 URI 编码（AWS SigV4 规范）；`encode_slash = false` 用于路径，`true` 用于查询参数。
pub fn aws_uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'~' | b'.' => {
                out.push(*byte as char);
            }
            b'/' if !encode_slash => out.push('/'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 派生 AWS Signature Version 4 签名密钥（`kSigning`）。
pub fn aws_sigv4_signing_key(
    secret_key: &str,
    date_stamp: &str,
    region: &str,
    service: &str,
) -> Vec<u8> {
    let k_secret = format!("AWS4{secret_key}");
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

fn collapse_header_whitespace(val: &str) -> String {
    let mut out = String::new();
    for part in val.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

/// 构造 AWS SigV4 规范请求（Canonical Request）与已签名头列表（`SignedHeaders`）。
pub fn aws_sigv4_canonical_request(
    method: &str,
    canonical_uri: &str,
    query_params: &[(&str, &str)],
    headers: &[(&str, &str)],
    payload_hash: &str,
) -> (String, String) {
    let mut encoded_params: Vec<(String, String)> = query_params
        .iter()
        .map(|(k, v)| (aws_uri_encode(k, true), aws_uri_encode(v, true)))
        .collect();
    encoded_params.sort();
    let canonical_query = encoded_params
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    let mut normalized_headers: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), collapse_header_whitespace(v)))
        .collect();
    normalized_headers.sort_by(|a, b| a.0.cmp(&b.0));

    let mut canonical_headers = String::new();
    let mut signed_header_names = Vec::with_capacity(normalized_headers.len());
    for (name, val) in normalized_headers {
        canonical_headers.push_str(&name);
        canonical_headers.push(':');
        canonical_headers.push_str(&val);
        canonical_headers.push('\n');
        signed_header_names.push(name);
    }
    let signed_headers = signed_header_names.join(";");

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        canonical_uri,
        canonical_query,
        canonical_headers,
        signed_headers,
        payload_hash
    );
    (canonical_request, signed_headers)
}

/// 计算 AWS SigV4 请求签名（返回十六进制小写签名，以及完整 Canonical Request 供测试校验）。
pub fn aws_sigv4_sign_parts(
    secret_key: &str,
    amz_date: &str,
    region: &str,
    service: &str,
    canonical_request: &str,
) -> String {
    let date_stamp = &amz_date[..8];
    let scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date,
        scope,
        sha256_hex(canonical_request.as_bytes())
    );
    let signing_key = aws_sigv4_signing_key(secret_key, date_stamp, region, service);
    hex_lower(&hmac_sha256(&signing_key, string_to_sign.as_bytes()))
}

fn build_s3_object_uri_and_url(
    endpoint: &url::Url,
    bucket: &str,
    object_key: Option<&str>,
) -> (String, String) {
    let base_path = endpoint.path().trim_end_matches('/');
    let mut canonical_uri = format!("{base_path}/{}", aws_uri_encode(bucket, true));
    if let Some(key) = object_key {
        for seg in key.split('/').filter(|s| !s.is_empty()) {
            canonical_uri.push('/');
            canonical_uri.push_str(&aws_uri_encode(seg, true));
        }
    }
    let origin = format!(
        "{}://{}",
        endpoint.scheme(),
        url_host_header(endpoint).unwrap_or_default()
    );
    let full_url = format!("{origin}{canonical_uri}");
    (canonical_uri, full_url)
}

#[allow(clippy::too_many_arguments)]
fn build_s3_authorization_header(
    method: &str,
    canonical_uri: &str,
    host_header: &str,
    amz_date: &str,
    payload_hash: &str,
    access_key: &str,
    secret_key: &str,
    region: &str,
) -> String {
    let headers = [
        ("host", host_header),
        ("x-amz-content-sha256", payload_hash),
        ("x-amz-date", amz_date),
    ];
    let (canonical_request, signed_headers) =
        aws_sigv4_canonical_request(method, canonical_uri, &[], &headers, payload_hash);
    let signature = aws_sigv4_sign_parts(secret_key, amz_date, region, "s3", &canonical_request);
    let date_stamp = &amz_date[..8];
    format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{date_stamp}/{region}/s3/aws4_request, SignedHeaders={signed_headers}, Signature={signature}"
    )
}

/// 生成标准 Path-Style S3 Presigned GET URL（有效期自动截断至 `1..=604800` 秒）。
#[allow(clippy::too_many_arguments)]
pub fn presign_s3_get_url_at(
    endpoint_url: &str,
    access_key: &str,
    secret_key: &str,
    bucket: &str,
    region: &str,
    object_key: &str,
    expires_secs: u64,
    now: DateTime<Utc>,
) -> Result<(String, String), String> {
    let access_key = access_key.trim();
    if access_key.is_empty() || secret_key.is_empty() {
        return Err("S3 Access Key 或 Secret Key 不能为空".to_string());
    }
    if !is_valid_s3_bucket(bucket) {
        return Err("S3 Bucket 名称无效".to_string());
    }
    if !is_valid_s3_region(region) {
        return Err("S3 Region 格式无效".to_string());
    }
    let endpoint = validate_service_url(endpoint_url, "S3 端点地址")?;
    let host_header = url_host_header(&endpoint)?;
    let clamped_expires = expires_secs.clamp(1, DEFAULT_S3_PRESIGN_EXPIRES_SECS);

    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let credential = format!("{access_key}/{date_stamp}/{region}/s3/aws4_request");
    let expires_str = clamped_expires.to_string();

    let (canonical_uri, base_object_url) =
        build_s3_object_uri_and_url(&endpoint, bucket, Some(object_key));

    let query_params = [
        ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
        ("X-Amz-Credential", credential.as_str()),
        ("X-Amz-Date", amz_date.as_str()),
        ("X-Amz-Expires", expires_str.as_str()),
        ("X-Amz-SignedHeaders", "host"),
    ];
    let headers = [("host", host_header.as_str())];
    let (canonical_request, _) = aws_sigv4_canonical_request(
        "GET",
        &canonical_uri,
        &query_params,
        &headers,
        "UNSIGNED-PAYLOAD",
    );
    let signature = aws_sigv4_sign_parts(secret_key, &amz_date, region, "s3", &canonical_request);

    let mut encoded_query: Vec<(String, String)> = query_params
        .iter()
        .map(|(k, v)| (aws_uri_encode(k, true), aws_uri_encode(v, true)))
        .collect();
    encoded_query.sort();
    let mut query_str = encoded_query
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    query_str.push_str(&format!("&X-Amz-Signature={signature}"));

    let presigned_url = format!("{base_object_url}?{query_str}");
    let expires_at = (now + ChronoDuration::seconds(clamped_expires as i64))
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    Ok((presigned_url, expires_at))
}

/// 使用当前 UTC 时间生成标准 Path-Style S3 Presigned GET URL。
pub fn presign_s3_get_url(
    endpoint_url: &str,
    access_key: &str,
    secret_key: &str,
    bucket: &str,
    region: &str,
    object_key: &str,
    expires_secs: u64,
) -> Result<(String, String), String> {
    presign_s3_get_url_at(
        endpoint_url,
        access_key,
        secret_key,
        bucket,
        region,
        object_key,
        expires_secs,
        Utc::now(),
    )
}

/// 验证 S3 Bucket 可达性与 Access Key / Secret Key 签名有效（发送签名 `HEAD {endpoint}/{bucket}`）。
pub fn verify_s3(
    server_url: &str,
    access_key: &str,
    secret_key: &str,
    bucket_or_path: &str,
) -> Result<String, String> {
    let access_key = access_key.trim();
    if access_key.is_empty() || secret_key.is_empty() {
        return Err("请先填写 S3 Access Key 与 Secret Key".to_string());
    }
    let endpoint = validate_service_url(server_url, "S3 端点地址")?;
    let target = parse_s3_target(bucket_or_path)?;
    let host_header = url_host_header(&endpoint)?;
    let (canonical_uri, head_url) = build_s3_object_uri_and_url(&endpoint, &target.bucket, None);
    let amz_date = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let authz = build_s3_authorization_header(
        "HEAD",
        &canonical_uri,
        &host_header,
        &amz_date,
        EMPTY_SHA256_HEX,
        access_key,
        secret_key,
        &target.region,
    );

    let resp = http_agent(&head_url, PROBE_TIMEOUT_SECS)
        .head(&head_url)
        .set("Host", &host_header)
        .set("x-amz-date", &amz_date)
        .set("x-amz-content-sha256", EMPTY_SHA256_HEX)
        .set("Authorization", &authz)
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(401 | 403, _) => {
                "S3 认证失败：Access Key / Secret Key 无效或无权访问该 Bucket".to_string()
            }
            ureq::Error::Status(404, _) => {
                format!("S3 Bucket 不存在：{}", target.bucket)
            }
            other => http_err("连接 S3", other),
        })?;
    ensure_2xx("连接 S3", resp)?;
    Ok(format!(
        "{} ({} / {})",
        target.bucket,
        target.region,
        format_normalized_base_url(&endpoint)
    ))
}

/// 流式上传文件到 S3（`UNSIGNED-PAYLOAD`）并生成 7 天有效期的 Presigned GET URL。
pub fn upload_and_share_s3(
    server_url: &str,
    access_key: &str,
    secret_key: &str,
    bucket_or_path: &str,
    path: &Path,
) -> Result<CloudUploadOutcome, String> {
    let access_key = access_key.trim();
    if access_key.is_empty() || secret_key.is_empty() {
        return Err("S3 账号配置不完整：缺少 Access Key 或 Secret Key".to_string());
    }
    let endpoint = validate_service_url(server_url, "S3 端点地址")?;
    let target = parse_s3_target(bucket_or_path)?;
    let (mut file, name, size) = open_local_file_with_meta(path)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let remote_name = stamped_file_name(&name, &stamp);
    let object_key = if target.prefix.is_empty() {
        remote_name.clone()
    } else {
        format!("{}/{}", target.prefix, remote_name)
    };

    let host_header = url_host_header(&endpoint)?;
    let (canonical_uri, put_url) =
        build_s3_object_uri_and_url(&endpoint, &target.bucket, Some(&object_key));
    let now = Utc::now();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let authz = build_s3_authorization_header(
        "PUT",
        &canonical_uri,
        &host_header,
        &amz_date,
        "UNSIGNED-PAYLOAD",
        access_key,
        secret_key,
        &target.region,
    );

    let resp = http_agent(&put_url, HTTP_TIMEOUT_SECS)
        .put(&put_url)
        .set("Host", &host_header)
        .set("x-amz-date", &amz_date)
        .set("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .set("Authorization", &authz)
        .set("Content-Length", &size.to_string())
        .set("Content-Type", "application/octet-stream")
        .send(&mut file)
        .map_err(|e| http_err(&format!("上传 {name}"), e))?;
    ensure_2xx(&format!("上传 {name}"), resp)?;

    let (raw_share_url, expires_at) = presign_s3_get_url(
        &format_normalized_base_url(&endpoint),
        access_key,
        secret_key,
        &target.bucket,
        &target.region,
        &object_key,
        DEFAULT_S3_PRESIGN_EXPIRES_SECS,
    )?;
    let share_url = validate_share_url(&raw_share_url, false)?;

    Ok(CloudUploadOutcome {
        file_name: remote_name,
        size_bytes: size,
        share_url,
        expires_at: Some(expires_at),
        provider: CloudProviderKind::S3,
    })
}

// ---------------------------------------------------------------------------
// Dropbox 后端（OAuth2 Refresh Token + Content Upload + Sharing API）
// ---------------------------------------------------------------------------

/// Dropbox 单个分片范围。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropboxUploadChunk {
    pub offset: u64,
    pub len: u64,
}

/// Dropbox 上传方案（小文件单次上传 / 大文件分片会话上传）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DropboxUploadPlan {
    Single {
        size_bytes: u64,
    },
    Session {
        chunks: Vec<DropboxUploadChunk>,
        total_bytes: u64,
    },
}

/// 按文件大小规划 Dropbox 上传策略：`<= 140 MiB` 走单次直传，否则按 `chunk_size` 分片。
pub fn plan_dropbox_upload_chunks(total_bytes: u64, chunk_size: u64) -> DropboxUploadPlan {
    if total_bytes <= DROPBOX_SINGLE_UPLOAD_MAX_BYTES {
        return DropboxUploadPlan::Single {
            size_bytes: total_bytes,
        };
    }
    let effective_chunk = if chunk_size == 0 {
        DROPBOX_CHUNK_SIZE_BYTES
    } else {
        chunk_size
    };
    let mut chunks = Vec::new();
    let mut offset = 0u64;
    while offset < total_bytes {
        let len = (total_bytes - offset).min(effective_chunk);
        chunks.push(DropboxUploadChunk { offset, len });
        offset += len;
    }
    DropboxUploadPlan::Session {
        chunks,
        total_bytes,
    }
}

/// 将 JSON 序列化为安全的 `Dropbox-API-Arg` HTTP 头值：所有 `>= 0x7F` 字符均按 `\uXXXX`（BMP 外使用 UTF-16 代理对）转义。
pub fn encode_dropbox_api_arg_header(value: &Value) -> Result<String, String> {
    let json_str =
        serde_json::to_string(value).map_err(|e| format!("序列化 Dropbox API 参数失败：{e}"))?;
    let mut out = String::with_capacity(json_str.len());
    for ch in json_str.chars() {
        if (ch as u32) >= 0x7F {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn build_dropbox_remote_path(remote_dir: &str, file_name: &str) -> Result<String, String> {
    let clean_name = file_name.trim();
    if clean_name.is_empty()
        || clean_name == "."
        || clean_name == ".."
        || clean_name.contains(['/', '\\'])
    {
        return Err("Dropbox 目标文件名无效".to_string());
    }
    let mut parts: Vec<&str> = remote_dir
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect();
    parts.push(clean_name);
    Ok(format!("/{}", parts.join("/")))
}

/// 判断 Dropbox 创建分享链接失败应答是否为 `shared_link_already_exists`。
pub fn is_dropbox_shared_link_already_exists(status: u16, body: &str) -> bool {
    if status != 409 {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    if v.get("error")
        .and_then(|e| e.get(".tag"))
        .and_then(Value::as_str)
        == Some("shared_link_already_exists")
    {
        return true;
    }
    v.get("error_summary")
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("shared_link_already_exists"))
}

/// 从 `/2/sharing/create_shared_link_with_settings` 响应体提取 `https://` 分享链接。
pub fn parse_dropbox_shared_link_url(body: &str) -> Result<String, String> {
    let v: Value =
        serde_json::from_str(body).map_err(|e| format!("无法解析 Dropbox 分享应答：{e}"))?;
    let url = v
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| "Dropbox 分享应答缺少 url 字段".to_string())?;
    validate_share_url(url, true)
}

/// 从 `/2/sharing/list_shared_links` 响应体提取已有 `https://` 分享链接。
pub fn parse_dropbox_list_shared_links_url(body: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| format!("无法解析 Dropbox 已有分享链接列表：{e}"))?;
    let links = v
        .get("links")
        .and_then(Value::as_array)
        .ok_or_else(|| "Dropbox 分享链接列表缺少 links 字段".to_string())?;
    let url = links
        .iter()
        .find_map(|item| item.get("url").and_then(Value::as_str))
        .ok_or_else(|| "Dropbox 未返回可用的已有分享链接".to_string())?;
    validate_share_url(url, true)
}

/// 验证 Dropbox 凭据有效性（刷新 Access Token 并查询当前账号信息）。
pub fn verify_dropbox(app_key: &str, refresh_token: &str) -> Result<String, String> {
    let app_key = app_key.trim();
    if app_key.is_empty() || refresh_token.trim().is_empty() {
        return Err("请先填写 Dropbox App Key 并完成 OAuth 授权".to_string());
    }
    let refreshed = crate::oauth::refresh_dropbox_access_token(app_key, refresh_token)?;
    let resp = http_agent(DROPBOX_CURRENT_ACCOUNT_URL, PROBE_TIMEOUT_SECS)
        .post(DROPBOX_CURRENT_ACCOUNT_URL)
        .set(
            "Authorization",
            &format!("Bearer {}", refreshed.access_token),
        )
        .call()
        .map_err(|e| http_err("连接 Dropbox", e))?;
    let resp = ensure_2xx("连接 Dropbox", resp)?;
    let body = read_response_string_bounded(resp, "连接 Dropbox")?;
    let v: Value =
        serde_json::from_str(&body).map_err(|e| format!("无法解析 Dropbox 账号信息：{e}"))?;
    let display_name = v["name"]["display_name"].as_str().unwrap_or("").trim();
    let email = v["email"].as_str().unwrap_or("").trim();
    let label = match (display_name.is_empty(), email.is_empty()) {
        (false, false) => format!("{display_name} ({email})"),
        (false, true) => display_name.to_string(),
        (true, false) => email.to_string(),
        (true, true) => "Dropbox 已连接".to_string(),
    };
    Ok(label)
}

fn parse_dropbox_upload_metadata(
    body: &str,
    fallback_path: &str,
    fallback_name: &str,
) -> Result<(String, String), String> {
    let v: Value =
        serde_json::from_str(body).map_err(|e| format!("无法解析 Dropbox 上传响应：{e}"))?;
    let actual_path = v
        .get("path_display")
        .or_else(|| v.get("path_lower"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_path)
        .to_string();
    let actual_name = v
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_name)
        .to_string();
    Ok((actual_path, actual_name))
}

fn dropbox_upload_file_contents(
    agent: &ureq::Agent,
    access_token: &str,
    file: &mut std::fs::File,
    dropbox_path: &str,
    local_name: &str,
    plan: &DropboxUploadPlan,
) -> Result<(String, String), String> {
    let authz = format!("Bearer {access_token}");
    match plan {
        DropboxUploadPlan::Single { size_bytes } => {
            let arg = encode_dropbox_api_arg_header(&json!({
                "path": dropbox_path,
                "mode": "add",
                "autorename": true,
                "mute": false,
            }))?;
            let resp = agent
                .post(DROPBOX_UPLOAD_URL)
                .set("Authorization", &authz)
                .set("Dropbox-API-Arg", &arg)
                .set("Content-Type", "application/octet-stream")
                .set("Content-Length", &size_bytes.to_string())
                .send(file)
                .map_err(|e| http_err(&format!("上传 {local_name}"), e))?;
            let resp = ensure_2xx(&format!("上传 {local_name}"), resp)?;
            let body = read_response_string_bounded(resp, &format!("上传 {local_name}"))?;
            parse_dropbox_upload_metadata(&body, dropbox_path, local_name)
        }
        DropboxUploadPlan::Session { chunks, .. } => {
            let first = chunks
                .first()
                .ok_or_else(|| "Dropbox 分片上传计划为空".to_string())?;
            file.seek(SeekFrom::Start(first.offset))
                .map_err(|e| format!("读取本地文件分片失败：{e}"))?;
            let start_arg = encode_dropbox_api_arg_header(&json!({ "close": false }))?;
            let start_resp = agent
                .post(DROPBOX_UPLOAD_SESSION_START_URL)
                .set("Authorization", &authz)
                .set("Dropbox-API-Arg", &start_arg)
                .set("Content-Type", "application/octet-stream")
                .set("Content-Length", &first.len.to_string())
                .send(file.take(first.len))
                .map_err(|e| http_err(&format!("启动 Dropbox 分片上传 {local_name}"), e))?;
            let start_resp =
                ensure_2xx(&format!("启动 Dropbox 分片上传 {local_name}"), start_resp)?;
            let start_body = read_response_string_bounded(start_resp, "启动 Dropbox 分片上传")?;
            let start_json: Value = serde_json::from_str(&start_body)
                .map_err(|e| format!("无法解析 Dropbox 分片会话 ID：{e}"))?;
            let session_id = start_json["session_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Dropbox 未返回 session_id".to_string())?
                .to_string();

            if chunks.len() == 1 {
                let finish_arg = encode_dropbox_api_arg_header(&json!({
                    "cursor": { "session_id": session_id, "offset": first.len },
                    "commit": {
                        "path": dropbox_path,
                        "mode": "add",
                        "autorename": true,
                        "mute": false,
                    }
                }))?;
                let finish_resp = agent
                    .post(DROPBOX_UPLOAD_SESSION_FINISH_URL)
                    .set("Authorization", &authz)
                    .set("Dropbox-API-Arg", &finish_arg)
                    .set("Content-Type", "application/octet-stream")
                    .set("Content-Length", "0")
                    .send_bytes(&[])
                    .map_err(|e| http_err(&format!("完成 Dropbox 上传 {local_name}"), e))?;
                let finish_resp =
                    ensure_2xx(&format!("完成 Dropbox 上传 {local_name}"), finish_resp)?;
                let finish_body = read_response_string_bounded(finish_resp, "完成 Dropbox 上传")?;
                return parse_dropbox_upload_metadata(&finish_body, dropbox_path, local_name);
            }

            let last_idx = chunks.len() - 1;
            for chunk in &chunks[1..last_idx] {
                file.seek(SeekFrom::Start(chunk.offset))
                    .map_err(|e| format!("读取本地文件分片失败：{e}"))?;
                let append_arg = encode_dropbox_api_arg_header(&json!({
                    "cursor": { "session_id": &session_id, "offset": chunk.offset },
                    "close": false,
                }))?;
                let append_resp = agent
                    .post(DROPBOX_UPLOAD_SESSION_APPEND_URL)
                    .set("Authorization", &authz)
                    .set("Dropbox-API-Arg", &append_arg)
                    .set("Content-Type", "application/octet-stream")
                    .set("Content-Length", &chunk.len.to_string())
                    .send(file.take(chunk.len))
                    .map_err(|e| http_err(&format!("上传 Dropbox 分片 {local_name}"), e))?;
                ensure_2xx(&format!("上传 Dropbox 分片 {local_name}"), append_resp)?;
            }

            let last = &chunks[last_idx];
            file.seek(SeekFrom::Start(last.offset))
                .map_err(|e| format!("读取本地文件末尾分片失败：{e}"))?;
            let finish_arg = encode_dropbox_api_arg_header(&json!({
                "cursor": { "session_id": session_id, "offset": last.offset },
                "commit": {
                    "path": dropbox_path,
                    "mode": "add",
                    "autorename": true,
                    "mute": false,
                }
            }))?;
            let finish_resp = agent
                .post(DROPBOX_UPLOAD_SESSION_FINISH_URL)
                .set("Authorization", &authz)
                .set("Dropbox-API-Arg", &finish_arg)
                .set("Content-Type", "application/octet-stream")
                .set("Content-Length", &last.len.to_string())
                .send(file.take(last.len))
                .map_err(|e| http_err(&format!("完成 Dropbox 上传 {local_name}"), e))?;
            let finish_resp = ensure_2xx(&format!("完成 Dropbox 上传 {local_name}"), finish_resp)?;
            let finish_body = read_response_string_bounded(finish_resp, "完成 Dropbox 上传")?;
            parse_dropbox_upload_metadata(&finish_body, dropbox_path, local_name)
        }
    }
}

/// 上传文件到 Dropbox 并创建公开只读分享链接（已存在链接时自动查询已有链接）。
pub fn upload_and_share_dropbox(
    app_key: &str,
    remote_dir: &str,
    refresh_token: &str,
    path: &Path,
) -> Result<CloudUploadOutcome, String> {
    let app_key = app_key.trim();
    if app_key.is_empty() || refresh_token.trim().is_empty() {
        return Err("Dropbox 账号配置不完整：缺少 App Key 或授权令牌".to_string());
    }
    let (mut file, name, size) = open_local_file_with_meta(path)?;
    let dropbox_path = build_dropbox_remote_path(remote_dir, &name)?;
    let refreshed = crate::oauth::refresh_dropbox_access_token(app_key, refresh_token)?;

    let plan = plan_dropbox_upload_chunks(size, DROPBOX_CHUNK_SIZE_BYTES);
    let upload_agent = http_agent(DROPBOX_UPLOAD_URL, HTTP_TIMEOUT_SECS);
    let (actual_path, actual_name) = dropbox_upload_file_contents(
        &upload_agent,
        &refreshed.access_token,
        &mut file,
        &dropbox_path,
        &name,
        &plan,
    )?;

    let api_agent = http_agent(DROPBOX_CREATE_SHARED_LINK_URL, PROBE_TIMEOUT_SECS);
    let authz = format!("Bearer {}", refreshed.access_token);
    let create_payload = serde_json::to_string(&json!({
        "path": actual_path,
        "settings": {
            "requested_visibility": "public",
            "audience": "public",
            "access": "viewer",
        }
    }))
    .map_err(|e| format!("构造 Dropbox 分享请求失败：{e}"))?;

    let share_url = match api_agent
        .post(DROPBOX_CREATE_SHARED_LINK_URL)
        .set("Authorization", &authz)
        .set("Content-Type", "application/json")
        .send_string(&create_payload)
    {
        Ok(resp) => {
            let resp = ensure_2xx("已上传，但创建 Dropbox 分享链接", resp)?;
            let body = read_response_string_bounded(resp, "创建 Dropbox 分享链接")?;
            parse_dropbox_shared_link_url(&body)?
        }
        Err(ureq::Error::Status(409, resp)) => {
            let err_body = read_response_string_bounded(resp, "创建 Dropbox 分享链接")?;
            if !is_dropbox_shared_link_already_exists(409, &err_body) {
                return Err("已上传，但创建 Dropbox 分享链接失败（HTTP 409）".to_string());
            }
            let list_payload = serde_json::to_string(&json!({
                "path": actual_path,
                "direct_only": true,
            }))
            .map_err(|e| format!("构造 Dropbox 分享查询请求失败：{e}"))?;
            let list_resp = api_agent
                .post(DROPBOX_LIST_SHARED_LINKS_URL)
                .set("Authorization", &authz)
                .set("Content-Type", "application/json")
                .send_string(&list_payload)
                .map_err(|e| http_err("已上传，但查询 Dropbox 已有分享链接", e))?;
            let list_resp = ensure_2xx("已上传，但查询 Dropbox 已有分享链接", list_resp)?;
            let list_body = read_response_string_bounded(list_resp, "查询 Dropbox 已有分享链接")?;
            parse_dropbox_list_shared_links_url(&list_body)?
        }
        Err(e) => return Err(http_err("已上传，但创建 Dropbox 分享链接", e)),
    };

    Ok(CloudUploadOutcome {
        file_name: actual_name,
        size_bytes: size,
        share_url,
        expires_at: None,
        provider: CloudProviderKind::Dropbox,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn provider_kind_parse_and_display_handles_aliases_and_rejects_unknown() {
        assert_eq!(
            CloudProviderKind::parse("Nextcloud"),
            Some(CloudProviderKind::Nextcloud)
        );
        assert_eq!(
            CloudProviderKind::parse("  nextcloud "),
            Some(CloudProviderKind::Nextcloud)
        );
        assert_eq!(
            CloudProviderKind::parse("WebDAV"),
            Some(CloudProviderKind::WebDav)
        );
        assert_eq!(
            CloudProviderKind::parse("webdav"),
            Some(CloudProviderKind::WebDav)
        );
        assert_eq!(CloudProviderKind::parse("S3"), Some(CloudProviderKind::S3));
        assert_eq!(
            CloudProviderKind::parse("Amazon S3"),
            Some(CloudProviderKind::S3)
        );
        assert_eq!(
            CloudProviderKind::parse("amazon s3"),
            Some(CloudProviderKind::S3)
        );
        assert_eq!(
            CloudProviderKind::parse("Dropbox"),
            Some(CloudProviderKind::Dropbox)
        );
        assert_eq!(
            CloudProviderKind::parse("dropbox"),
            Some(CloudProviderKind::Dropbox)
        );
        assert_eq!(CloudProviderKind::parse("OneDrive"), None);
        assert_eq!(CloudProviderKind::parse(""), None);

        assert_eq!(CloudProviderKind::Nextcloud.as_str(), "Nextcloud");
        assert_eq!(CloudProviderKind::WebDav.as_str(), "WebDAV");
        assert_eq!(CloudProviderKind::S3.as_str(), "S3");
        assert_eq!(CloudProviderKind::Dropbox.as_str(), "Dropbox");

        assert_eq!(CloudProviderKind::Nextcloud.display_name(), "Nextcloud");
        assert_eq!(CloudProviderKind::WebDav.display_name(), "WebDAV");
        assert_eq!(CloudProviderKind::S3.display_name(), "Amazon S3");
        assert_eq!(CloudProviderKind::Dropbox.display_name(), "Dropbox");
    }

    #[test]
    fn is_cloud_account_configured_covers_all_four_providers() {
        let nextcloud = CloudStorageAccount {
            provider: "Nextcloud".into(),
            server_url: "https://cloud.example.com".into(),
            username: "alice".into(),
            ..Default::default()
        };
        assert!(is_cloud_account_configured(&nextcloud));
        assert!(!is_cloud_account_configured(&CloudStorageAccount {
            username: "".into(),
            ..nextcloud.clone()
        }));

        let webdav = CloudStorageAccount {
            provider: "WebDAV".into(),
            server_url: "https://dav.example.com/files".into(),
            username: "alice".into(),
            bucket_or_path: "mail|https://cdn.example.com".into(),
            ..Default::default()
        };
        assert!(is_cloud_account_configured(&webdav));
        assert!(!is_cloud_account_configured(&CloudStorageAccount {
            server_url: "http://dav.example.com/files".into(),
            ..webdav.clone()
        }));
        assert!(!is_cloud_account_configured(&CloudStorageAccount {
            bucket_or_path: "mail|http://cdn.example.com".into(),
            ..webdav
        }));

        let s3 = CloudStorageAccount {
            provider: "Amazon S3".into(),
            server_url: "https://s3.us-west-2.amazonaws.com".into(),
            username: "AKIAEXAMPLE".into(),
            bucket_or_path: "my-bucket@us-west-2/attachments".into(),
            ..Default::default()
        };
        assert!(is_cloud_account_configured(&s3));
        assert!(!is_cloud_account_configured(&CloudStorageAccount {
            bucket_or_path: "bad..bucket".into(),
            ..s3
        }));

        let dropbox = CloudStorageAccount {
            provider: "Dropbox".into(),
            username: "dbx-app-key".into(),
            ..Default::default()
        };
        assert!(is_cloud_account_configured(&dropbox));
        assert!(!is_cloud_account_configured(&CloudStorageAccount {
            username: "  ".into(),
            ..dropbox
        }));

        assert!(!is_cloud_account_configured(&CloudStorageAccount {
            provider: "Unknown".into(),
            username: "user".into(),
            ..Default::default()
        }));
    }

    #[test]
    fn aws_sigv4_matches_official_iam_and_s3_presign_test_vectors() {
        // 1. AWS 官方 SigV4 文档测试向量（IAM Get / ListUsers, 20150830T123600Z）
        let signing_key = aws_sigv4_signing_key(
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "20150830",
            "us-east-1",
            "iam",
        );
        assert_eq!(
            hex_lower(&signing_key),
            "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
        );

        let (canonical_iam, signed_headers_iam) = aws_sigv4_canonical_request(
            "GET",
            "/",
            &[("Action", "ListUsers"), ("Version", "2010-05-08")],
            &[
                (
                    "Content-Type",
                    "application/x-www-form-urlencoded; charset=utf-8",
                ),
                ("Host", "iam.amazonaws.com"),
                ("X-Amz-Date", "20150830T123600Z"),
            ],
            EMPTY_SHA256_HEX,
        );
        assert_eq!(signed_headers_iam, "content-type;host;x-amz-date");
        let sig_iam = aws_sigv4_sign_parts(
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "20150830T123600Z",
            "us-east-1",
            "iam",
            &canonical_iam,
        );
        assert_eq!(
            sig_iam,
            "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );

        // 2. AWS S3 Query Presigned GET 向量（20130524T000000Z, us-east-1/s3, UNSIGNED-PAYLOAD）
        let s3_signing_key = aws_sigv4_signing_key(
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "20130524",
            "us-east-1",
            "s3",
        );
        assert_eq!(
            hex_lower(&s3_signing_key),
            "f117494eff5d09da21cbf7f0339559ea04fc9582d31299cb992be70a6b27c97a"
        );
        let (canonical_s3, signed_headers_s3) = aws_sigv4_canonical_request(
            "GET",
            "/test.txt",
            &[
                ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
                (
                    "X-Amz-Credential",
                    "AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request",
                ),
                ("X-Amz-Date", "20130524T000000Z"),
                ("X-Amz-Expires", "86400"),
                ("X-Amz-SignedHeaders", "host"),
            ],
            &[("host", "examplebucket.s3.amazonaws.com")],
            "UNSIGNED-PAYLOAD",
        );
        assert_eq!(signed_headers_s3, "host");
        let sig_s3 = aws_sigv4_sign_parts(
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "20130524T000000Z",
            "us-east-1",
            "s3",
            &canonical_s3,
        );
        assert_eq!(
            sig_s3,
            "3ed0be64024db54d5574a27da223529635c383f911f80e636f0ccc13890053d2"
        );

        // 3. Path-Style S3 Presigned GET URL 端到端签名一致
        let s3_dt = Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap();
        let (path_style_url, path_style_exp) = presign_s3_get_url_at(
            "https://s3.amazonaws.com",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "examplebucket",
            "us-east-1",
            "test.txt",
            86400,
            s3_dt,
        )
        .unwrap();
        assert_eq!(path_style_exp, "2013-05-25T00:00:00Z");
        assert!(path_style_url.ends_with(
            "&X-Amz-Signature=ae6011057c8f11107b5c7e484c0ae75a22797a48a32f48592f3fa1b9cd55cb40"
        ));
    }

    #[test]
    fn s3_target_parsing_sanitizes_prefixes_and_rejects_invalid_buckets() {
        assert_eq!(
            parse_s3_target("my-bucket").unwrap(),
            S3Target {
                bucket: "my-bucket".into(),
                region: "us-east-1".into(),
                prefix: "".into(),
            }
        );
        assert_eq!(
            parse_s3_target("my-bucket@ap-southeast-1").unwrap(),
            S3Target {
                bucket: "my-bucket".into(),
                region: "ap-southeast-1".into(),
                prefix: "".into(),
            }
        );
        assert_eq!(
            parse_s3_target("my-bucket@eu-central-1/mail/../2026/./att/").unwrap(),
            S3Target {
                bucket: "my-bucket".into(),
                region: "eu-central-1".into(),
                prefix: "mail/2026/att".into(),
            }
        );
        assert_eq!(
            parse_s3_target("my.bucket-1/folder\\sub").unwrap(),
            S3Target {
                bucket: "my.bucket-1".into(),
                region: "us-east-1".into(),
                prefix: "folder/sub".into(),
            }
        );

        assert!(parse_s3_target("").is_err());
        assert!(parse_s3_target("ab").is_err());
        assert!(parse_s3_target(&"a".repeat(64)).is_err());
        assert!(parse_s3_target("bad..bucket").is_err());
        assert!(parse_s3_target("BadBucket").is_err());
        assert!(parse_s3_target("bad\nbucket").is_err());
        assert!(parse_s3_target("my-bucket@").is_err());
        assert!(parse_s3_target("my-bucket@us east 1").is_err());
    }

    #[test]
    fn s3_presign_get_url_enforces_7_day_cap_and_path_style_format() {
        let now = Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap();
        let (url, expires_at) = presign_s3_get_url_at(
            "http://127.0.0.1:9000/",
            "AKIAEXAMPLE",
            "secret-key",
            "mail-attachments",
            "us-east-1",
            "2026/中文 报告.pdf",
            999_999, // 超过 7 天上限，应截断为 604800
            now,
        )
        .unwrap();
        assert!(url.starts_with(
            "http://127.0.0.1:9000/mail-attachments/2026/%E4%B8%AD%E6%96%87%20%E6%8A%A5%E5%91%8A.pdf?"
        ));
        let parsed = url::Url::parse(&url).unwrap();
        let params: std::collections::HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            params.get("X-Amz-Algorithm").map(String::as_str),
            Some("AWS4-HMAC-SHA256")
        );
        assert_eq!(
            params.get("X-Amz-Credential").map(String::as_str),
            Some("AKIAEXAMPLE/20260501/us-east-1/s3/aws4_request")
        );
        assert_eq!(
            params.get("X-Amz-Date").map(String::as_str),
            Some("20260501T120000Z")
        );
        assert_eq!(
            params.get("X-Amz-Expires").map(String::as_str),
            Some("604800")
        );
        assert_eq!(
            params.get("X-Amz-SignedHeaders").map(String::as_str),
            Some("host")
        );
        assert_eq!(params.get("X-Amz-Signature").map(String::len), Some(64));
        assert_eq!(expires_at, "2026-05-08T12:00:00Z");

        // 0 秒应截断到 1 秒
        let (url_min, exp_min) = presign_s3_get_url_at(
            "https://s3.amazonaws.com",
            "AKIAEXAMPLE",
            "secret-key",
            "mail-attachments",
            "us-east-1",
            "a.bin",
            0,
            now,
        )
        .unwrap();
        assert!(url_min.contains("X-Amz-Expires=1"));
        assert_eq!(exp_min, "2026-05-01T12:00:01Z");

        // 非回环明文 http:// 应被拒绝
        assert!(presign_s3_get_url_at(
            "http://s3.example.com",
            "AKIAEXAMPLE",
            "secret-key",
            "mail-attachments",
            "us-east-1",
            "a.bin",
            3600,
            now,
        )
        .is_err());
    }

    #[test]
    fn webdav_target_encodes_paths_prevents_traversal_and_rejects_plaintext_http() {
        let target =
            parse_webdav_target("邮件附件/../2026/./sub|https://dl.example.com/pub/").unwrap();
        assert_eq!(
            target.encoded_dir,
            "/%E9%82%AE%E4%BB%B6%E9%99%84%E4%BB%B6/2026/sub"
        );
        assert!(!target.encoded_dir.contains(".."));
        assert_eq!(
            target.public_base_url.as_deref(),
            Some("https://dl.example.com/pub")
        );

        let local_http = parse_webdav_target("files|http://127.0.0.1:8080/public").unwrap();
        assert_eq!(
            local_http.public_base_url.as_deref(),
            Some("http://127.0.0.1:8080/public")
        );

        assert!(parse_webdav_target("files|http://dl.example.com/pub").is_err());
        assert!(parse_webdav_target("files|ftp://dl.example.com/pub").is_err());
        assert!(verify_webdav("http://dav.example.com/dav", "alice", "pw").is_err());
        assert!(verify_webdav("http://127.0.0.1:8080/dav", "", "pw").is_err());
    }

    #[test]
    fn dropbox_upload_plan_handles_zero_small_boundary_and_large_files() {
        assert_eq!(
            plan_dropbox_upload_chunks(0, DROPBOX_CHUNK_SIZE_BYTES),
            DropboxUploadPlan::Single { size_bytes: 0 }
        );
        assert_eq!(
            plan_dropbox_upload_chunks(1024, DROPBOX_CHUNK_SIZE_BYTES),
            DropboxUploadPlan::Single { size_bytes: 1024 }
        );
        assert_eq!(
            plan_dropbox_upload_chunks(DROPBOX_SINGLE_UPLOAD_MAX_BYTES, DROPBOX_CHUNK_SIZE_BYTES),
            DropboxUploadPlan::Single {
                size_bytes: DROPBOX_SINGLE_UPLOAD_MAX_BYTES
            }
        );

        let large = DROPBOX_SINGLE_UPLOAD_MAX_BYTES + 1;
        let plan = plan_dropbox_upload_chunks(large, DROPBOX_CHUNK_SIZE_BYTES);
        match plan {
            DropboxUploadPlan::Session {
                chunks,
                total_bytes,
            } => {
                assert_eq!(total_bytes, large);
                assert_eq!(chunks.len(), 18); // 17 * 8 MiB + 4 MiB + 1 byte? 140/8 = 17.5 -> 17*8=136, 18th=4MiB+1
                assert_eq!(
                    chunks[0],
                    DropboxUploadChunk {
                        offset: 0,
                        len: 8 * 1024 * 1024
                    }
                );
                let sum: u64 = chunks.iter().map(|c| c.len).sum();
                assert_eq!(sum, large);
                assert_eq!(
                    chunks.last().unwrap(),
                    &DropboxUploadChunk {
                        offset: 17 * 8 * 1024 * 1024,
                        len: 4 * 1024 * 1024 + 1,
                    }
                );
            }
            other => panic!("expected session plan, got {other:?}"),
        }
    }

    #[test]
    fn dropbox_api_arg_escapes_non_ascii_and_surrogate_pairs_and_parses_share_errors() {
        let arg = encode_dropbox_api_arg_header(&json!({
            "path": "/邮件附件/报告 📎.pdf",
            "mode": "add",
            "autorename": true,
        }))
        .unwrap();
        assert!(arg.is_ascii(), "Dropbox-API-Arg must be pure ASCII: {arg}");
        assert!(arg.bytes().all(|b| (0x20..0x7F).contains(&b)));
        // '邮' = U+90AE, '📎' = U+1F4CE -> surrogate pair \ud83d\udcce
        assert!(arg.contains("\\u90ae"));
        assert!(arg.contains("\\ud83d\\udcce"));
        // 转义后仍须是合法 JSON，解码后还原原文。
        let decoded: Value = serde_json::from_str(&arg).unwrap();
        assert_eq!(decoded["path"].as_str(), Some("/邮件附件/报告 📎.pdf"));

        let already_exists_body = r#"{
            "error_summary": "shared_link_already_exists/...",
            "error": {".tag": "shared_link_already_exists"}
        }"#;
        assert!(is_dropbox_shared_link_already_exists(
            409,
            already_exists_body
        ));
        assert!(!is_dropbox_shared_link_already_exists(
            400,
            already_exists_body
        ));
        assert!(!is_dropbox_shared_link_already_exists(
            409,
            r#"{"error":{".tag":"path"}}"#
        ));

        let created_ok = r#"{"url":"https://www.dropbox.com/s/abc123/report.pdf?dl=0"}"#;
        assert_eq!(
            parse_dropbox_shared_link_url(created_ok).unwrap(),
            "https://www.dropbox.com/s/abc123/report.pdf?dl=0"
        );
        // Dropbox 分享链接必须强制 https://
        assert!(
            parse_dropbox_shared_link_url(r#"{"url":"http://www.dropbox.com/s/abc"}"#).is_err()
        );

        let listed_ok = r#"{
            "links": [
                {"url": "https://www.dropbox.com/scl/fi/xyz/report.pdf?rlkey=123&dl=0"}
            ],
            "has_more": false
        }"#;
        assert_eq!(
            parse_dropbox_list_shared_links_url(listed_ok).unwrap(),
            "https://www.dropbox.com/scl/fi/xyz/report.pdf?rlkey=123&dl=0"
        );
        assert!(parse_dropbox_list_shared_links_url(r#"{"links":[]}"#).is_err());
    }
}
