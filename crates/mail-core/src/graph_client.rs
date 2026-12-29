//! Microsoft Graph REST mail client (folders, messages, attachments, flags, sendMail).

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use base64::Engine;

use crate::cache::{CachedAttachmentInput, CachedHeaderInput, RemoteFolder};
use crate::imap_client::html_to_readable_text;
use crate::smtp_client::SendOutcome;
use crate::{FetchedMessageBody, AUTO_CACHE_ATTACHMENT_MAX_BYTES};

const MAX_INLINE_CID_BYTES: usize = 5 * 1024 * 1024;

const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0/me";

fn validate_graph_url(value: &str) -> Result<(), String> {
    let url = url::Url::parse(value).map_err(|_| "无效的 Graph 分页地址".to_string())?;
    if url.scheme() != "https"
        || url.host_str() != Some("graph.microsoft.com")
        || url.port().is_some_and(|p| p != 443)
        || !url.username().is_empty()
        || url.password().is_some()
        || !url.path().starts_with("/v1.0/")
    {
        return Err("不可信的 Graph 分页地址".to_string());
    }
    Ok(())
}

/// 按当前代理配置缓存并复用共享 `ureq::Agent`，实现 HTTP Keep-Alive 与 TLS 会话复用；
/// 代理配置变化时立即重建，确保实时生效。
fn graph_agent() -> ureq::Agent {
    static CACHED: std::sync::OnceLock<std::sync::Mutex<Option<(String, ureq::Agent)>>> =
        std::sync::OnceLock::new();
    let resolved = crate::proxy::resolve(GRAPH_BASE);
    let key = resolved
        .as_ref()
        .map(|p| p.cache_key.as_str())
        .unwrap_or("")
        .to_string();
    let cache = CACHED.get_or_init(|| std::sync::Mutex::new(None));
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((ref cached_key, ref agent)) = *guard {
        if *cached_key == key {
            return agent.clone();
        }
    }
    let (builder, _) = crate::proxy::agent_builder_from_resolved(resolved);
    let agent = builder
        .https_only(true)
        .redirects(0)
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout_read(std::time::Duration::from_secs(30))
        .timeout_write(std::time::Duration::from_secs(30))
        .build();
    *guard = Some((key, agent.clone()));
    agent
}

fn require_graph_success(response: ureq::Response) -> Result<ureq::Response, String> {
    let status = response.status();
    if !(200..300).contains(&status) {
        return Err(format!("Graph API 返回非成功状态 (HTTP {status})"));
    }
    Ok(response)
}

fn graph_send_success(response: ureq::Response) -> SendOutcome {
    let status = response.status();
    if (200..300).contains(&status) {
        SendOutcome::Accepted
    } else {
        SendOutcome::Uncertain(format!("Graph 发送结果待确认 (HTTP {status})"))
    }
}

fn format_graph_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => format!("Graph API 错误 (HTTP {code})"),
        ureq::Error::Transport(t) => format!("Graph API 网络错误: {:?}", t.kind()),
    }
}

/// Stable positive 32-bit local UID derived from a Graph message ID string.
pub(crate) fn remote_id_uid(remote_id: &str) -> u32 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in remote_id.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let val = (hash as u32) ^ ((hash >> 32) as u32);
    if val == 0 {
        1
    } else {
        val
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum GraphWellKnownRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
}

impl GraphWellKnownRole {
    const ALL: [(&'static str, Self); 6] = [
        ("inbox", Self::Inbox),
        ("sentitems", Self::Sent),
        ("drafts", Self::Drafts),
        ("deleteditems", Self::Trash),
        ("junkemail", Self::Junk),
        ("archive", Self::Archive),
    ];

    fn friendly_name(self) -> &'static str {
        match self {
            Self::Inbox => "收件箱",
            Self::Sent => "已发送",
            Self::Drafts => "草稿箱",
            Self::Trash => "已删除",
            Self::Junk => "垃圾邮件",
            Self::Archive => "归档",
        }
    }

    fn from_display_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "inbox" | "收件箱" => Some(Self::Inbox),
            "sent items" | "sent" | "已发送邮件" | "已发送" => Some(Self::Sent),
            "drafts" | "草稿" => Some(Self::Drafts),
            "deleted items" | "trash" | "已删除邮件" => Some(Self::Trash),
            "junk email" | "spam" | "垃圾邮件" => Some(Self::Junk),
            "archive" | "存档" => Some(Self::Archive),
            _ => None,
        }
    }
}

/// 查询 Graph 系统保留角色文件夹 ID（`inbox` / `sentitems` / `drafts` / `deleteditems` /
/// `junkemail` / `archive`），用于在列表存在同名自定义文件夹（如第三方客户端建的 `Trash`）时
/// 准确识别系统文件夹，避免冒充标准角色。单项 404 或网络失败静默跳过。
fn fetch_well_known_roles(access_token: &str) -> HashMap<String, GraphWellKnownRole> {
    let agent = graph_agent();
    let auth = format!("Bearer {access_token}");
    let mut roles = HashMap::new();
    // 分两批每批最多 3 并发，低于 Exchange Online 单邮箱 4 并发上限，避免触发 429 限流。
    for chunk in GraphWellKnownRole::ALL.chunks(3) {
        let batch: Vec<(String, GraphWellKnownRole)> = std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|&(wk, role)| {
                    let agent = &agent;
                    let auth = &auth;
                    s.spawn(move || {
                        let url = format!("{GRAPH_BASE}/mailFolders/{wk}?$select=id");
                        let resp = agent
                            .get(&url)
                            .timeout(std::time::Duration::from_secs(10))
                            .set("Authorization", auth)
                            .call()
                            .ok()
                            .and_then(|r| require_graph_success(r).ok())?;
                        let json: serde_json::Value = resp.into_json().ok()?;
                        let id = json["id"].as_str()?.trim();
                        if id.is_empty() {
                            return None;
                        }
                        Some((id.to_string(), role))
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok().flatten())
                .collect()
        });
        for (id, role) in batch {
            roles.insert(id, role);
        }
    }
    roles
}

fn resolve_graph_folder_name(
    id: &str,
    raw_name: &str,
    well_known_by_id: &HashMap<String, GraphWellKnownRole>,
    present_roles: &HashSet<GraphWellKnownRole>,
) -> (String, bool) {
    if let Some(&role) = well_known_by_id.get(id) {
        return (
            role.friendly_name().to_string(),
            role == GraphWellKnownRole::Inbox,
        );
    }
    if let Some(candidate) = GraphWellKnownRole::from_display_name(raw_name) {
        // 该角色没有实际存在的系统保留文件夹时，回退按名称映射以保持旧行为兼容；
        // 已有真正系统文件夹时保留原始名称，防止非系统文件夹冒充标准角色。
        if !present_roles.contains(&candidate) {
            return (
                candidate.friendly_name().to_string(),
                candidate == GraphWellKnownRole::Inbox,
            );
        }
    }
    (raw_name.to_string(), false)
}

const MAX_GRAPH_FOLDER_PAGES: usize = 20;

fn parse_graph_folder_items(
    items: &[serde_json::Value],
    well_known_by_id: &HashMap<String, GraphWellKnownRole>,
) -> Vec<(RemoteFolder, bool)> {
    let present_roles: HashSet<GraphWellKnownRole> = items
        .iter()
        .filter_map(|item| item["id"].as_str())
        .filter_map(|id| well_known_by_id.get(id).copied())
        .collect();

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item["id"].as_str() else {
            continue;
        };
        let raw_name = item["displayName"].as_str().unwrap_or("Folder");
        let (friendly, is_inbox) =
            resolve_graph_folder_name(id, raw_name, well_known_by_id, &present_roles);
        let unread = item["unreadItemCount"].as_u64().unwrap_or(0) as u32;
        let total = item["totalItemCount"].as_u64().unwrap_or(0) as usize;
        out.push((
            RemoteFolder {
                name: friendly,
                path: id.to_string(),
                unread_count: unread,
                total_count: total,
            },
            is_inbox,
        ));
    }
    out
}

#[cfg(test)]
fn parse_graph_folders_json(
    json: &serde_json::Value,
    well_known_by_id: &HashMap<String, GraphWellKnownRole>,
) -> Vec<(RemoteFolder, bool)> {
    let Some(arr) = json["value"].as_array() else {
        return Vec::new();
    };
    parse_graph_folder_items(arr, well_known_by_id)
}

/// Fetch mail folders via Microsoft Graph (following `@odata.nextLink` up to
/// [`MAX_GRAPH_FOLDER_PAGES`] pages so large mailboxes are never truncated).
pub fn fetch_folders(access_token: &str) -> Result<Vec<(RemoteFolder, bool)>, String> {
    let agent = graph_agent();
    let auth = format!("Bearer {access_token}");
    let mut next_url = Some(format!(
        "{GRAPH_BASE}/mailFolders?$top=100&$select=id,displayName,unreadItemCount,totalItemCount"
    ));
    let mut seen_urls = HashSet::new();
    let mut all_items = Vec::new();

    for _ in 0..MAX_GRAPH_FOLDER_PAGES {
        let Some(url) = next_url.take() else {
            break;
        };
        if !seen_urls.insert(url.clone()) {
            break;
        }
        validate_graph_url(&url)?;
        let resp = agent
            .get(&url)
            .timeout(std::time::Duration::from_secs(15))
            .set("Authorization", &auth)
            .call()
            .map_err(format_graph_error)
            .and_then(require_graph_success)?;
        let json: serde_json::Value = resp
            .into_json()
            .map_err(|e| format!("解析 Graph 文件夹响应失败: {e}"))?;
        if let Some(arr) = json["value"].as_array() {
            all_items.extend(arr.iter().cloned());
        }
        next_url = json["@odata.nextLink"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
    }

    let well_known = fetch_well_known_roles(access_token);
    Ok(parse_graph_folder_items(&all_items, &well_known))
}

/// Fetch inbox unread/total counts via a single lightweight Graph well-known query.
pub(crate) fn fetch_inbox_counts(access_token: &str) -> Result<(u32, usize), String> {
    let url = format!("{GRAPH_BASE}/mailFolders/inbox?$select=unreadItemCount,totalItemCount");
    let resp = graph_agent()
        .get(&url)
        .timeout(std::time::Duration::from_secs(15))
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;
    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析 Graph 收件箱计数失败: {e}"))?;
    let unread = json["unreadItemCount"].as_u64().unwrap_or(0) as u32;
    let total = json["totalItemCount"].as_u64().unwrap_or(0) as usize;
    Ok((unread, total))
}

/// Fetch recent message headers from a Graph folder.
pub type GraphHeaderPage = (Vec<(CachedHeaderInput, String)>, Option<String>);

/// Returns `(items, next_link)` where `next_link` is Graph's `@odata.nextLink` when more pages exist.
///
/// `since` 是历史下载窗口（审计第 6 项）的 `receivedDateTime` 下限（RFC 3339）：
/// 设了就把 `$filter` 带进首页请求，后续 `@odata.nextLink` 会原样保留它，
/// 因此后台分页自然停在下限处；`None` 表示不限（全部历史，用户显式请求也走这条）。
pub fn fetch_folder_headers(
    access_token: &str,
    folder_graph_id: &str,
    since: Option<&str>,
) -> Result<GraphHeaderPage, String> {
    let encoded_folder = urlencoding_segment(folder_graph_id);
    let filter = match since {
        Some(floor) => format!(
            "&$filter={}",
            urlencoding_segment(&format!("receivedDateTime ge {floor}"))
        ),
        None => String::new(),
    };
    let url = format!(
        "{GRAPH_BASE}/mailFolders/{encoded_folder}/messages?\
         $top=100&$orderby=receivedDateTime%20desc{filter}&\
         $select=id,subject,from,toRecipients,ccRecipients,receivedDateTime,isRead,flag,hasAttachments,bodyPreview,internetMessageId,conversationId"
    );
    fetch_headers_from_url(access_token, &url)
}

/// Fetch the next page of message headers from a Graph `@odata.nextLink` URL.
pub fn fetch_folder_headers_next(
    access_token: &str,
    next_link_url: &str,
) -> Result<GraphHeaderPage, String> {
    fetch_headers_from_url(access_token, next_link_url)
}

fn headers_before_url(folder_graph_id: &str, before: &str, limit: usize) -> String {
    let encoded_folder = urlencoding_segment(folder_graph_id);
    let top = limit.clamp(1, 100);
    let filter = urlencoding_segment(&format!("receivedDateTime lt {before}"));
    format!(
        "{GRAPH_BASE}/mailFolders/{encoded_folder}/messages?\
         $top={top}&$orderby=receivedDateTime%20desc&$filter={filter}&\
         $select=id,subject,from,toRecipients,ccRecipients,receivedDateTime,isRead,flag,hasAttachments,bodyPreview,internetMessageId,conversationId"
    )
}

/// 无窗口拉取早于 `before`（RFC 3339）的历史邮件头（审计 H-7：用于带窗口首次同步
/// 返回 `next_link = None` 后扩大窗口或手动加载更早历史时继续分页）。
pub fn fetch_folder_headers_before(
    access_token: &str,
    folder_graph_id: &str,
    before: &str,
    limit: usize,
) -> Result<GraphHeaderPage, String> {
    let url = headers_before_url(folder_graph_id, before, limit);
    fetch_headers_from_url(access_token, &url)
}

#[derive(Clone, Debug)]
pub struct GraphSearchHit {
    pub header: CachedHeaderInput,
    pub remote_id: String,
    pub parent_folder_id: String,
}

fn search_messages_url(query: &str, limit: usize) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let sanitized = trimmed.replace('"', " ");
    let quoted = format!("\"{sanitized}\"");
    let encoded_search = urlencoding_segment(&quoted);
    let top = limit.clamp(1, 100);
    Some(format!(
        "{GRAPH_BASE}/messages?$search={encoded_search}&$top={top}&\
         $select=id,parentFolderId,subject,from,toRecipients,ccRecipients,receivedDateTime,isRead,flag,hasAttachments,bodyPreview,internetMessageId"
    ))
}

/// Search messages across the mailbox using Microsoft Graph `$search` with timeout protection.
pub fn search_messages(
    access_token: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<GraphSearchHit>, String> {
    let Some(url) = search_messages_url(query, limit) else {
        return Ok(Vec::new());
    };
    let resp = graph_agent()
        .get(&url)
        .timeout(std::time::Duration::from_secs(15))
        .set("Authorization", &format!("Bearer {access_token}"))
        .set("ConsistencyLevel", "eventual")
        .call()
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;

    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析 Graph 搜索结果失败: {e}"))?;

    Ok(parse_graph_search_json(&json))
}

fn fetch_headers_from_url(access_token: &str, url: &str) -> Result<GraphHeaderPage, String> {
    // 任务四：历史批次跑在后台，请求必须有限超时（对齐 search_messages 的 15 秒），
    // 避免一次卡住的响应占住单队列。
    validate_graph_url(url)?;
    let resp = graph_agent()
        .get(url)
        .timeout(std::time::Duration::from_secs(15))
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;

    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析 Graph 邮件列表失败: {e}"))?;

    Ok(parse_graph_messages_json(&json))
}

fn parse_graph_message_item(msg: &serde_json::Value) -> Option<GraphSearchHit> {
    let remote_id = msg["id"].as_str()?;
    let parent_folder_id = msg["parentFolderId"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    let uid = remote_id_uid(remote_id);
    let message_id = msg["internetMessageId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let conversation_id = msg["conversationId"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    let sender = format_graph_address(&msg["from"]["emailAddress"]);
    let recipients = msg["toRecipients"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|r| format_graph_address(&r["emailAddress"]))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let cc = msg["ccRecipients"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|r| format_graph_address(&r["emailAddress"]))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let subject = msg["subject"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(无主题)")
        .to_string();
    let preview = msg["bodyPreview"]
        .as_str()
        .unwrap_or_default()
        .replace(['\r', '\n'], " ");

    let received = msg["receivedDateTime"].as_str().unwrap_or_default();
    let (date_ts, date_display) = chrono::DateTime::parse_from_rfc3339(received)
        .map(|dt| {
            let ts = dt.timestamp();
            let disp = dt
                .with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string();
            (ts, disp)
        })
        .unwrap_or((uid as i64, String::new()));

    let unread = !msg["isRead"].as_bool().unwrap_or(false);
    let flagged = msg["flag"]["flagStatus"].as_str() == Some("flagged");
    let has_attachment = msg["hasAttachments"].as_bool().unwrap_or(false);

    Some(GraphSearchHit {
        header: CachedHeaderInput {
            uid,
            message_id,
            in_reply_to: String::new(),
            references_header: conversation_id,
            sender,
            recipients,
            cc,
            subject,
            preview,
            date_ts,
            date_display,
            unread,
            flagged,
            has_attachment,
        },
        remote_id: remote_id.to_string(),
        parent_folder_id,
    })
}

fn parse_graph_search_json(json: &serde_json::Value) -> Vec<GraphSearchHit> {
    json["value"]
        .as_array()
        .map(|arr| arr.iter().filter_map(parse_graph_message_item).collect())
        .unwrap_or_default()
}

fn parse_graph_messages_json(
    json: &serde_json::Value,
) -> (Vec<(CachedHeaderInput, String)>, Option<String>) {
    let next_link = json["@odata.nextLink"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let items = parse_graph_search_json(json)
        .into_iter()
        .map(|hit| (hit.header, hit.remote_id))
        .collect();

    (items, next_link)
}

/// Fetch message body, inline `cid:` images, and auto-cached small attachments via Microsoft Graph.
/// Attachments larger than `AUTO_CACHE_ATTACHMENT_MAX_BYTES` store metadata only (`content: None`).
pub fn fetch_message_body(
    access_token: &str,
    remote_id: &str,
    trusted_receivers: &[String],
) -> Result<FetchedMessageBody, String> {
    fetch_message_body_inner(access_token, remote_id, trusted_receivers, false)
        .map(|(body, _)| body)
}

/// 与 [`fetch_message_body`] 相同，并在识别到可能包含 PGP/MIME 或内联 PGP 时顺带拉取原始 MIME（受大小上限约束）。
pub fn fetch_message_body_with_pgp_raw(
    access_token: &str,
    remote_id: &str,
    trusted_receivers: &[String],
) -> Result<(FetchedMessageBody, Option<Vec<u8>>), String> {
    fetch_message_body_inner(access_token, remote_id, trusted_receivers, true)
}

/// 纯函数：判断 Graph 返回的正文/附件/信头是否可能是 OpenPGP 保护邮件（PGP/MIME 或内联 PGP）。
pub(crate) fn is_pgp_mime_candidate(
    body_text: &str,
    attachments: &[CachedAttachmentInput],
    internet_headers: &serde_json::Value,
) -> bool {
    if body_text.contains("-----BEGIN PGP MESSAGE-----")
        || body_text.contains("-----BEGIN PGP SIGNED MESSAGE-----")
    {
        return true;
    }
    if let Some(arr) = internet_headers.as_array() {
        for h in arr {
            let name = h["name"].as_str().unwrap_or("").trim();
            if name.eq_ignore_ascii_case("content-type") {
                let val = h["value"].as_str().unwrap_or("").to_ascii_lowercase();
                if val.contains("multipart/encrypted")
                    || val.contains("multipart/signed")
                    || val.contains("application/pgp-encrypted")
                    || val.contains("application/pgp-signature")
                {
                    return true;
                }
            }
        }
    }
    for att in attachments {
        let mime = att.mime_type.trim().to_ascii_lowercase();
        if mime == "application/pgp-encrypted" || mime == "application/pgp-signature" {
            return true;
        }
        let name = att.filename.trim().to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "encrypted.asc" | "signature.asc" | "openpgp-encrypted-message.asc"
        ) || name.ends_with(".pgp")
            || name.ends_with(".gpg")
        {
            return true;
        }
    }
    false
}

/// 判断 Graph 拉取正文时是否需要请求 `/attachments` 列表。
/// Microsoft Graph 在邮件仅含内联 `cid:` 图片而无普通附件时，常返回 `hasAttachments: false`。
pub(crate) fn should_fetch_graph_attachments(
    has_attachments: bool,
    body_html: Option<&str>,
) -> bool {
    has_attachments || body_html.is_some_and(crate::mime::html_has_cid_ref)
}

/// 判断 Graph 后台搜索索引是否可直接将当前正文作为完整正文缓存。
/// 若 HTML 正文包含 `cid:` 引用，必须留待完整拉取流程解析内联图片，避免将未替换的 `cid:` 写入缓存。
pub(crate) fn should_cache_graph_index_full_body(
    has_attachments: bool,
    is_html: bool,
    content: &str,
) -> bool {
    !has_attachments && !(is_html && crate::mime::html_has_cid_ref(content))
}

fn decode_graph_content_bytes(item_json: &serde_json::Value) -> Option<Vec<u8>> {
    let raw_b64 = item_json["contentBytes"].as_str()?;
    let clean_b64: String = raw_b64
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if clean_b64.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD
        .decode(clean_b64)
        .ok()
}

fn split_mime_type(raw: &str) -> Option<(&str, Option<&str>)> {
    let base = raw.split(';').next()?.trim();
    if base.is_empty() {
        return None;
    }
    match base.split_once('/') {
        Some((ctype, sub)) => Some((ctype.trim(), Some(sub.trim()))),
        None => Some((base, None)),
    }
}

fn extract_graph_inline_cid_from_bytes(
    item_json: &serde_json::Value,
    bytes: &[u8],
    fallback_mime: &str,
) -> Option<(String, String)> {
    let cid = crate::mime::normalize_cid(item_json["contentId"].as_str()?);
    if cid.is_empty() || bytes.is_empty() || bytes.len() > MAX_INLINE_CID_BYTES {
        return None;
    }
    let declared_mime = item_json["contentType"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback_mime);
    let mime = crate::mime::detect_image_mime(split_mime_type(declared_mime), bytes)?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some((cid, format!("data:{mime};base64,{b64}")))
}

/// 从 Graph 附件详情 JSON 中提取 `(normalized_cid, data_uri)`（仅限安全位图并支持魔数嗅探）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn extract_graph_inline_cid(
    item_json: &serde_json::Value,
    fallback_mime: &str,
) -> Option<(String, String)> {
    let bytes = decode_graph_content_bytes(item_json)?;
    extract_graph_inline_cid_from_bytes(item_json, &bytes, fallback_mime)
}

const MAX_GRAPH_ATTACHMENT_ITEM_JSON_BYTES: u64 = 10 * 1024 * 1024;

fn fetch_graph_attachment_item(
    access_token: &str,
    encoded_msg_id: &str,
    att_id: &str,
) -> Result<serde_json::Value, String> {
    let encoded_att_id = urlencoding_segment(att_id);
    let item_url = format!("{GRAPH_BASE}/messages/{encoded_msg_id}/attachments/{encoded_att_id}");
    let item_resp = graph_agent()
        .get(&item_url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;
    let mut buf = Vec::new();
    item_resp
        .into_reader()
        .take(MAX_GRAPH_ATTACHMENT_ITEM_JSON_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取 Graph 附件详情失败: {e}"))?;
    if buf.len() as u64 > MAX_GRAPH_ATTACHMENT_ITEM_JSON_BYTES {
        return Err("Graph 附件详情响应超过大小上限".to_string());
    }
    serde_json::from_slice(&buf).map_err(|e| format!("解析 Graph 附件详情失败: {e}"))
}

fn fetch_message_body_inner(
    access_token: &str,
    remote_id: &str,
    trusted_receivers: &[String],
    fetch_pgp_raw: bool,
) -> Result<(FetchedMessageBody, Option<Vec<u8>>), String> {
    let encoded_id = urlencoding_segment(remote_id);
    let url = format!(
        "{GRAPH_BASE}/messages/{encoded_id}?$select=body,hasAttachments,internetMessageHeaders"
    );
    let resp = graph_agent()
        .get(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;

    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析 Graph 邮件正文失败: {e}"))?;

    let content_type = json["body"]["contentType"].as_str().unwrap_or("text");
    let raw_content = json["body"]["content"].as_str().unwrap_or("");
    let is_html = content_type.eq_ignore_ascii_case("html");
    let mut body_html = if is_html {
        Some(raw_content.to_string())
    } else {
        None
    };

    let mut cid_map: HashMap<String, String> = HashMap::new();
    let mut cid_total_bytes: usize = 0;
    let mut attachments = Vec::new();
    let has_attachments = json["hasAttachments"].as_bool().unwrap_or(false);
    let has_cid_refs = body_html
        .as_deref()
        .is_some_and(crate::mime::html_has_cid_ref);
    if should_fetch_graph_attachments(has_attachments, body_html.as_deref()) {
        let att_url = format!(
            "{GRAPH_BASE}/messages/{encoded_id}/attachments?$select=id,name,contentType,size,isInline"
        );
        let att_resp = graph_agent()
            .get(&att_url)
            .set("Authorization", &format!("Bearer {access_token}"))
            .call()
            .map_err(format_graph_error)
            .and_then(require_graph_success)?;
        let att_json: serde_json::Value = att_resp
            .into_json()
            .map_err(|e| format!("解析 Graph 附件元数据失败: {e}"))?;
        if let Some(arr) = att_json["value"].as_array() {
            for att in arr {
                let att_id = att["id"].as_str().unwrap_or("").trim();
                let filename = att["name"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("attachment.bin")
                    .to_string();
                let mime_type = att["contentType"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("application/octet-stream")
                    .to_string();
                let size_bytes = att["size"].as_u64().unwrap_or(0) as usize;
                let is_inline = att["isInline"].as_bool().unwrap_or(false);

                if is_inline {
                    if size_bytes <= MAX_INLINE_CID_BYTES && !att_id.is_empty() {
                        if let Ok(item_json) =
                            fetch_graph_attachment_item(access_token, &encoded_id, att_id)
                        {
                            if let Some(bytes) = decode_graph_content_bytes(&item_json) {
                                if let Some((cid, data_uri)) = extract_graph_inline_cid_from_bytes(
                                    &item_json, &bytes, &mime_type,
                                ) {
                                    let is_referenced = body_html.as_deref().is_some_and(|html| {
                                        crate::mime::html_references_cid(html, &cid)
                                    });
                                    if is_referenced
                                        && cid_total_bytes.saturating_add(data_uri.len())
                                            <= crate::mime::MAX_CID_TOTAL_BYTES
                                    {
                                        cid_total_bytes += data_uri.len();
                                        cid_map.insert(cid, data_uri);
                                        continue;
                                    }
                                }
                                if bytes.len() <= AUTO_CACHE_ATTACHMENT_MAX_BYTES {
                                    attachments.push(CachedAttachmentInput::downloaded(
                                        filename, mime_type, bytes,
                                    ));
                                    continue;
                                }
                            }
                        }
                    }
                    if !att_id.is_empty() {
                        attachments.push(CachedAttachmentInput {
                            filename,
                            mime_type,
                            size_bytes,
                            content: None,
                            remote_part: att_id.to_string(),
                            transfer_encoding: "graph".to_string(),
                        });
                    }
                    continue;
                }

                if !att_id.is_empty() {
                    if has_cid_refs && size_bytes <= MAX_INLINE_CID_BYTES {
                        if let Ok(item_json) =
                            fetch_graph_attachment_item(access_token, &encoded_id, att_id)
                        {
                            if let Some(bytes) = decode_graph_content_bytes(&item_json) {
                                if let Some((cid, data_uri)) = extract_graph_inline_cid_from_bytes(
                                    &item_json, &bytes, &mime_type,
                                ) {
                                    let is_referenced = body_html.as_deref().is_some_and(|html| {
                                        crate::mime::html_references_cid(html, &cid)
                                    });
                                    if is_referenced
                                        && cid_total_bytes.saturating_add(data_uri.len())
                                            <= crate::mime::MAX_CID_TOTAL_BYTES
                                    {
                                        cid_total_bytes += data_uri.len();
                                        cid_map.insert(cid, data_uri);
                                        continue;
                                    }
                                }
                                if bytes.len() <= AUTO_CACHE_ATTACHMENT_MAX_BYTES {
                                    attachments.push(CachedAttachmentInput::downloaded(
                                        filename, mime_type, bytes,
                                    ));
                                    continue;
                                }
                            }
                        }
                    } else if !has_cid_refs && size_bytes <= AUTO_CACHE_ATTACHMENT_MAX_BYTES {
                        if let Ok(bytes) = fetch_attachment_content(access_token, remote_id, att_id)
                        {
                            if bytes.len() <= AUTO_CACHE_ATTACHMENT_MAX_BYTES {
                                attachments.push(CachedAttachmentInput::downloaded(
                                    filename, mime_type, bytes,
                                ));
                                continue;
                            }
                        }
                    }
                }

                if !att_id.is_empty() {
                    attachments.push(CachedAttachmentInput {
                        filename,
                        mime_type,
                        size_bytes,
                        content: None,
                        remote_part: att_id.to_string(),
                        transfer_encoding: "graph".to_string(),
                    });
                }
            }
        }
    }

    if !cid_map.is_empty() {
        body_html = body_html.map(|html| crate::mime::replace_cid_urls(html, &cid_map));
    }
    let body_text = if let Some(ref html) = body_html {
        html_to_readable_text(html)
    } else {
        raw_content.to_string()
    };

    // F-7 一键退订：internetMessageHeaders 中查找退订相关头（名称大小写不敏感）。
    let (unsubscribe_url, unsubscribe_one_click, auth_results, receipt, sender_headers) =
        parse_graph_headers(&json["internetMessageHeaders"]);

    let raw_mime = if fetch_pgp_raw
        && is_pgp_mime_candidate(&body_text, &attachments, &json["internetMessageHeaders"])
    {
        fetch_raw_message_limited(access_token, remote_id, crate::pgp::MAX_PGP_PAYLOAD_BYTES).ok()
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
            sender_check: Some(crate::verify::check_headers(
                &sender_headers,
                trusted_receivers,
            )),
            pgp_status: None,
        },
        raw_mime,
    ))
}

fn parse_graph_headers(
    headers: &serde_json::Value,
) -> (
    Option<String>,
    bool,
    Option<String>,
    Option<crate::receipt::ReceiptRequest>,
    crate::verify::SenderHeaders,
) {
    let header_value = |name: &str| -> Option<String> {
        headers
            .as_array()?
            .iter()
            .find(|h| {
                h["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
            .and_then(|h| h["value"].as_str().map(str::trim).map(ToString::to_string))
    };
    let unsubscribe_url =
        header_value("List-Unsubscribe").and_then(|v| crate::cache::extract_unsubscribe_url(&v));
    let unsubscribe_one_click = header_value("List-Unsubscribe-Post")
        .map(|v| crate::cache::is_one_click_post(&v))
        .unwrap_or(false);
    let auth_results = header_value("Authentication-Results").filter(|v| !v.is_empty());
    // 已读回执：Graph 只在 internetMessageHeaders 上暴露真实信头，解析入口与 IMAP 一致。
    let receipt = crate::receipt::from_headers(
        header_value("Disposition-Notification-To").as_deref(),
        header_value("Return-Path").as_deref(),
        header_value("Original-Recipient").as_deref(),
        header_value("Message-ID").as_deref().unwrap_or_default(),
    );
    // 发件人仿冒判定所需的结构化信头（与回执共用同一信头来源）。
    let sender_headers = crate::verify::SenderHeaders::from_parts(
        header_value("From").as_deref().unwrap_or_default(),
        header_value("Reply-To").as_deref(),
        header_value("Return-Path").as_deref(),
        auth_results.as_deref(),
    );
    (
        unsubscribe_url,
        unsubscribe_one_click,
        auth_results,
        receipt,
        sender_headers,
    )
}

/// On-demand download of a single Graph file attachment's raw bytes.
pub fn fetch_attachment_content(
    access_token: &str,
    remote_msg_id: &str,
    remote_att_id: &str,
) -> Result<Vec<u8>, String> {
    let encoded_msg = urlencoding_segment(remote_msg_id);
    let encoded_att = urlencoding_segment(remote_att_id);
    let url = format!("{GRAPH_BASE}/messages/{encoded_msg}/attachments/{encoded_att}");
    let resp = graph_agent()
        .get(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .timeout(std::time::Duration::from_secs(180))
        .call()
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;
    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析 Graph 附件内容失败: {e}"))?;
    decode_graph_content_bytes(&json)
        .ok_or_else(|| "Graph 附件未包含可下载或合法的 Base64 字节内容".to_string())
}

/// 只取正文供搜索索引；无附件且响应未超限时顺便返回完整 [`FetchedMessageBody`] 供缓存。
pub fn fetch_index_text(
    access_token: &str,
    remote_id: &str,
    trusted_receivers: &[String],
) -> Result<(String, Option<FetchedMessageBody>), String> {
    const MAX_BYTES: usize = 262_144;
    let encoded_id = urlencoding_segment(remote_id);
    let url = format!(
        "{GRAPH_BASE}/messages/{encoded_id}?$select=body,hasAttachments,internetMessageHeaders"
    );
    let response = graph_agent()
        .get(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .timeout(std::time::Duration::from_secs(20))
        .call()
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取 Graph 索引正文失败: {e}"))?;
    if bytes.len() > MAX_BYTES {
        return Ok((String::new(), None));
    }
    let json: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("解析 Graph 索引正文失败: {e}"))?;
    let content = json["body"]["content"].as_str().unwrap_or("");
    let is_html = json["body"]["contentType"]
        .as_str()
        .unwrap_or("text")
        .eq_ignore_ascii_case("html");
    let text = if is_html {
        html_to_readable_text(content)
    } else {
        content.to_string()
    };
    if is_pgp_mime_candidate(&text, &[], &json["internetMessageHeaders"]) {
        return Ok((String::new(), None));
    }
    let has_attachments = json["hasAttachments"].as_bool().unwrap_or(false);
    let full = if should_cache_graph_index_full_body(has_attachments, is_html, content) {
        let (unsubscribe_url, unsubscribe_one_click, auth_results, receipt, sender_headers) =
            parse_graph_headers(&json["internetMessageHeaders"]);
        Some(FetchedMessageBody {
            body_text: text.clone(),
            body_html: is_html.then(|| content.to_string()),
            attachments: Vec::new(),
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check: Some(crate::verify::check_headers(
                &sender_headers,
                trusted_receivers,
            )),
            pgp_status: None,
        })
    } else {
        None
    };
    Ok((text, full))
}

/// Fetch the complete raw MIME message via Graph `/$value` (used for .eml export).
pub fn fetch_raw_message(access_token: &str, remote_id: &str) -> Result<Vec<u8>, String> {
    let encoded_id = urlencoding_segment(remote_id);
    let url = format!("{GRAPH_BASE}/messages/{encoded_id}/$value");
    let resp = graph_agent()
        .get(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;
    let mut reader = resp.into_reader();
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取 Graph 原始邮件失败: {e}"))?;
    Ok(bytes)
}

/// 带字节上限地拉取 Graph `/$value` 原始 MIME（用于 OpenPGP 收件解密/验签，防超大附件 OOM）。
pub fn fetch_raw_message_limited(
    access_token: &str,
    remote_id: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let encoded_id = urlencoding_segment(remote_id);
    let url = format!("{GRAPH_BASE}/messages/{encoded_id}/$value");
    let resp = graph_agent()
        .get(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取 Graph 原始邮件失败: {e}"))?;
    if bytes.len() > max_bytes {
        return Err("Graph 原始邮件体积超过 OpenPGP 处理上限".to_string());
    }
    Ok(bytes)
}

/// 在 `folder` 内永久删除一封邮件（`permanentDelete`，需要 `Mail.ReadWrite`）。
///
/// 只有服务端返回 `204 No Content` 才算成功：其他状态（含 4xx/5xx）一律按错误返回，
/// 由调用方保留本地记录、下一轮再试。`folder` 出现在路径里，删除动作被限定在
/// 目标文件夹内的这一封邮件上。
pub fn permanent_delete_in_folder(
    access_token: &str,
    folder_id: &str,
    remote_id: &str,
) -> Result<(), String> {
    let encoded_folder = urlencoding_segment(folder_id);
    let encoded_id = urlencoding_segment(remote_id);
    let url =
        format!("{GRAPH_BASE}/mailFolders/{encoded_folder}/messages/{encoded_id}/permanentDelete");
    let resp = graph_agent()
        .post(&url)
        .timeout(std::time::Duration::from_secs(20))
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(format_graph_error)?;
    permanent_delete_outcome(resp.status())
}

/// [`permanent_delete_in_folder`] 的状态判定：只有 `204 No Content` 才算服务端确认删除。
///
/// 其他状态（`200`、`202`、4xx、5xx、3xx）一律按「未确认」处理，调用方必须保留本地
/// 记录、下一轮再试——这样「`204` 之后才清缓存」是一条可单测的纯决策。
pub(crate) fn permanent_delete_outcome(status: u16) -> Result<(), String> {
    if status == 204 {
        Ok(())
    } else {
        Err(format!("Graph 永久删除未返回 204 (HTTP {status})"))
    }
}

fn build_undo_move_filter(rfc_message_id: &str) -> String {
    let escaped = rfc_message_id.replace('\'', "''");
    format!("internetMessageId eq '{escaped}'")
}

/// F-3 撤销：按 `internetMessageId` 在 `current_folder_id` 中检索邮件并移回
/// `original_folder_id`（移动 / 删除后的邮件已不在本地缓存，需服务端检索定位）。
pub fn undo_move_by_message_id(
    access_token: &str,
    current_folder_id: &str,
    rfc_message_id: &str,
    original_folder_id: &str,
) -> Result<(), String> {
    let id = rfc_message_id.trim();
    if id.is_empty() {
        return Err("缺少 Message-ID，无法撤销移动".to_string());
    }
    let encoded_folder = urlencoding_segment(current_folder_id);
    let filter = build_undo_move_filter(id);
    let encoded_filter = urlencoding_segment(&filter);
    let url = format!(
        "{GRAPH_BASE}/mailFolders/{encoded_folder}/messages?$filter={encoded_filter}&$select=id&$top=1"
    );
    let resp = graph_agent()
        .get(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;
    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析 Graph 撤销检索结果失败: {e}"))?;
    let Some(remote_id) = json["value"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|msg| msg["id"].as_str())
        .map(str::to_string)
    else {
        return Err("在当前文件夹中未找到该邮件，无法撤销移动".to_string());
    };
    move_message(access_token, &remote_id, original_folder_id)
}

/// Update read (`isRead`) state on Microsoft Graph.
pub fn set_seen(access_token: &str, remote_id: &str, seen: bool) -> Result<(), String> {
    let encoded_id = urlencoding_segment(remote_id);
    let url = format!("{GRAPH_BASE}/messages/{encoded_id}");
    graph_agent()
        .patch(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .send_json(serde_json::json!({ "isRead": seen }))
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;
    Ok(())
}

/// Update flagged (`flag.flagStatus`) state on Microsoft Graph.
pub fn set_flagged(access_token: &str, remote_id: &str, flagged: bool) -> Result<(), String> {
    let encoded_id = urlencoding_segment(remote_id);
    let url = format!("{GRAPH_BASE}/messages/{encoded_id}");
    let status = if flagged { "flagged" } else { "notFlagged" };
    graph_agent()
        .patch(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .send_json(serde_json::json!({ "flag": { "flagStatus": status } }))
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;
    Ok(())
}

/// Move a message to another folder via Microsoft Graph.
/// `dest_folder_id` accepts a Graph folder ID or a well-known folder name
/// such as `deleteditems`.
pub fn move_message(
    access_token: &str,
    remote_id: &str,
    dest_folder_id: &str,
) -> Result<(), String> {
    if dest_folder_id.trim().is_empty() {
        return Err("目标文件夹 ID 不能为空".to_string());
    }
    let encoded_id = urlencoding_segment(remote_id);
    let url = format!("{GRAPH_BASE}/messages/{encoded_id}/move");
    graph_agent()
        .post(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .send_json(serde_json::json!({ "destinationId": dest_folder_id }))
        .map_err(format_graph_error)
        .and_then(require_graph_success)?;
    Ok(())
}

/// 内存附件描述（用于 Graph JSON `sendMail` 直接附带已加密的 `.pgp` 附件等场景）。
pub struct GraphRawAttachment {
    pub filename: String,
    pub bytes: Vec<u8>,
}

/// Send an email (with optional attachments) via Microsoft Graph `sendMail`.
#[allow(clippy::too_many_arguments)]
pub fn send_message(
    access_token: &str,
    to_addr: &str,
    cc_addrs: &str,
    bcc_addrs: &str,
    reply_to: Option<&str>,
    subject: &str,
    body_text: &str,
    // WP-10-3：按正文格式预先算好的 HTML；`Some` 时以 `contentType: Html` 发送。
    body_html: Option<&str>,
    attachment_paths: &[String],
) -> SendOutcome {
    send_message_inner(
        access_token,
        to_addr,
        cc_addrs,
        bcc_addrs,
        reply_to,
        subject,
        body_text,
        body_html,
        attachment_paths,
        &[],
    )
}

/// 通过 Microsoft Graph `sendMail` 发送邮件，支持同时传入文件路径附件与内存字节附件。
#[allow(clippy::too_many_arguments)]
pub fn send_message_with_raw_attachments(
    access_token: &str,
    to_addr: &str,
    cc_addrs: &str,
    bcc_addrs: &str,
    reply_to: Option<&str>,
    subject: &str,
    body_text: &str,
    body_html: Option<&str>,
    attachment_paths: &[String],
    raw_attachments: &[GraphRawAttachment],
) -> SendOutcome {
    send_message_inner(
        access_token,
        to_addr,
        cc_addrs,
        bcc_addrs,
        reply_to,
        subject,
        body_text,
        body_html,
        attachment_paths,
        raw_attachments,
    )
}

#[allow(clippy::too_many_arguments)]
fn send_message_inner(
    access_token: &str,
    to_addr: &str,
    cc_addrs: &str,
    bcc_addrs: &str,
    reply_to: Option<&str>,
    subject: &str,
    body_text: &str,
    body_html: Option<&str>,
    attachment_paths: &[String],
    raw_attachments: &[GraphRawAttachment],
) -> SendOutcome {
    let to_list = match graph_recipient_array(to_addr, "收件人") {
        Ok(list) => list,
        Err(e) => return SendOutcome::Failed(e),
    };
    if to_list.is_empty() {
        return SendOutcome::Failed("Recipient address is empty".to_string());
    }

    let mut graph_attachments = Vec::new();
    for path_str in attachment_paths {
        let path = Path::new(path_str);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment.bin")
            .to_string();
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                return SendOutcome::Failed(format!("读取附件失败 ({}): {e}", path.display()))
            }
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        graph_attachments.push(serde_json::json!({
            "@odata.type": "#microsoft.graph.fileAttachment",
            "name": name,
            "contentType": crate::jmap::guess_mime_type(path),
            "contentBytes": b64
        }));
    }
    for att in raw_attachments {
        let b64 = base64::engine::general_purpose::STANDARD.encode(&att.bytes);
        graph_attachments.push(serde_json::json!({
            "@odata.type": "#microsoft.graph.fileAttachment",
            "name": att.filename,
            "contentType": crate::jmap::guess_mime_type(Path::new(&att.filename)),
            "contentBytes": b64
        }));
    }

    // 正文里的 data: 图片提升成 cid: 内联附件；Graph 用 contentId + isInline
    // 把附件标成内联，否则收件端只会看到红叉。
    let (body_html, inline_images) = match body_html {
        Some(html) => {
            let (html, images) = crate::inline::extract_data_images(html);
            (Some(html), images)
        }
        None => (None, Vec::new()),
    };
    for image in inline_images {
        graph_attachments.push(serde_json::json!({
            "@odata.type": "#microsoft.graph.fileAttachment",
            "name": image.filename,
            "contentType": image.mime,
            "contentId": image.content_id,
            "isInline": true,
            "contentBytes": base64::engine::general_purpose::STANDARD.encode(&image.data)
        }));
    }

    // 有 HTML 正文时按 HTML 发送（Graph 的 body.contentType 只有 Text / Html 两种）。
    let (content_type, content) = match body_html.as_deref() {
        Some(html) => ("Html", html),
        None => ("Text", body_text),
    };
    let mut message_obj = serde_json::json!({
        "subject": subject,
        "body": {
            "contentType": content_type,
            "content": content
        },
        "toRecipients": serde_json::Value::Array(to_list)
    });

    if !graph_attachments.is_empty() {
        message_obj["attachments"] = serde_json::Value::Array(graph_attachments);
    }

    let cc_recipients = match graph_recipient_array(cc_addrs, "抄送") {
        Ok(list) => list,
        Err(e) => return SendOutcome::Failed(e),
    };
    if !cc_recipients.is_empty() {
        message_obj["ccRecipients"] = serde_json::Value::Array(cc_recipients);
    }
    let bcc_recipients = match graph_recipient_array(bcc_addrs, "密送") {
        Ok(list) => list,
        Err(e) => return SendOutcome::Failed(e),
    };
    if !bcc_recipients.is_empty() {
        message_obj["bccRecipients"] = serde_json::Value::Array(bcc_recipients);
    }
    if let Some(rt) = reply_to {
        let reply_to_recipients = match graph_recipient_array(rt, "Reply-To") {
            Ok(list) => list,
            Err(e) => return SendOutcome::Failed(e),
        };
        if !reply_to_recipients.is_empty() {
            message_obj["replyTo"] = serde_json::Value::Array(reply_to_recipients);
        }
    }

    let payload = serde_json::json!({
        "message": message_obj,
        "saveToSentItems": true
    });

    let url = format!("{GRAPH_BASE}/sendMail");
    match graph_agent()
        .post(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .send_json(payload)
    {
        Ok(response) => graph_send_success(response),
        Err(ureq::Error::Status(code, _)) => {
            if code >= 500 {
                SendOutcome::Uncertain(format!("Graph 发送结果待确认 (HTTP {code})"))
            } else {
                SendOutcome::Failed(format!("Graph 发信被拒绝 (HTTP {code})"))
            }
        }
        Err(ureq::Error::Transport(t)) => {
            SendOutcome::Uncertain(format!("Graph 网络中断，发送结果待确认: {:?}", t.kind()))
        }
    }
}

/// 发送一段已构造好的原始 MIME（RFC 8098 的 MDN 回执）。
///
/// Microsoft Graph 的 `sendMail` 支持直接用 MIME：请求体是 Base64 编码的整封 MIME，
/// `Content-Type` 必须是 `text/plain`（见 Graph「发送 MIME 邮件」文档）。
pub fn send_raw_mime(access_token: &str, mime: &[u8]) -> SendOutcome {
    let body = base64::engine::general_purpose::STANDARD.encode(mime);
    let url = format!("{GRAPH_BASE}/sendMail");
    match graph_agent()
        .post(&url)
        .timeout(std::time::Duration::from_secs(30))
        .set("Authorization", &format!("Bearer {access_token}"))
        .set("Content-Type", "text/plain")
        .send_string(&body)
    {
        Ok(response) => graph_send_success(response),
        Err(ureq::Error::Status(code, _)) => {
            if code >= 500 {
                SendOutcome::Uncertain(format!("Graph 回执发送结果待确认 (HTTP {code})"))
            } else {
                SendOutcome::Failed(format!("Graph 拒绝回执 (HTTP {code})"))
            }
        }
        Err(ureq::Error::Transport(t)) => SendOutcome::Uncertain(format!(
            "Graph 网络中断，回执发送结果待确认: {:?}",
            t.kind()
        )),
    }
}

fn format_graph_address(addr: &serde_json::Value) -> String {
    let name = addr["name"].as_str().unwrap_or("").trim();
    let email = addr["address"].as_str().unwrap_or("").trim();
    if !name.is_empty() && !email.is_empty() {
        format!("{name} <{email}>")
    } else if !email.is_empty() {
        email.to_string()
    } else {
        "(未知)".to_string()
    }
}

fn extract_email_address(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if let (Some(start), Some(end)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if start < end && trimmed[end + 1..].trim().is_empty() {
            return Some(trimmed[start + 1..end].trim().to_string());
        }
        return None;
    }
    if trimmed.contains('<') || trimmed.contains('>') {
        return None;
    }
    Some(trimmed.to_string())
}

/// Build a Graph `toRecipients` / `ccRecipients` / `bccRecipients` array from a
/// quote-aware comma-separated address list, returning `Err` on invalid addresses.
fn graph_recipient_array(raw: &str, label: &str) -> Result<Vec<serde_json::Value>, String> {
    let mut recipients = Vec::new();
    for part in crate::smtp_client::split_address_list(raw) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let address = extract_email_address(trimmed)
            .filter(|addr| addr.parse::<lettre::Address>().is_ok())
            .ok_or_else(|| format!("{label}地址格式无效 ({trimmed})"))?;
        recipients.push(serde_json::json!({
            "emailAddress": { "address": address }
        }));
    }
    Ok(recipients)
}

fn urlencoding_segment(input: &str) -> String {
    match input {
        "." => "%2E".to_string(),
        ".." => "%2E%2E".to_string(),
        _ => url::form_urlencoded::byte_serialize(input.as_bytes()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_recipient_array_keeps_every_address_in_comma_list() {
        // To 栏逗号分隔的多个收件人必须全部保留（修复多收件人漏发），且保留引号内逗号。
        let addrs = graph_recipient_array(
            "\"Doe, John\" <john@example.com>, Alice <alice@example.com>, bob@example.com ,  ",
            "收件人",
        )
        .unwrap();
        let emails: Vec<&str> = addrs
            .iter()
            .map(|v| v["emailAddress"]["address"].as_str().unwrap())
            .collect();
        assert_eq!(
            emails,
            vec!["john@example.com", "alice@example.com", "bob@example.com"]
        );

        // 纯空白返回空集合；非法地址显式报错而不是静默丢弃。
        assert!(graph_recipient_array("   ", "收件人").unwrap().is_empty());
        assert!(graph_recipient_array("notaaddress", "收件人").is_err());
        assert!(graph_recipient_array("Alice <alice@example.com>, bad@", "收件人").is_err());
    }

    #[test]
    fn undo_move_filter_escapes_single_quotes_and_search_selects_parent_folder() {
        assert_eq!(
            build_undo_move_filter("<a'b@example.com>"),
            "internetMessageId eq '<a''b@example.com>'"
        );
        let url = search_messages_url("hello", 25).unwrap();
        assert!(url.contains("parentFolderId"), "{url}");

        let json = serde_json::json!({
            "value": [
                {
                    "id": "msg-1",
                    "parentFolderId": "sent-folder-id",
                    "subject": "Hi",
                    "from": { "emailAddress": { "name": "Alice", "address": "alice@example.com" } }
                }
            ]
        });
        let hits = parse_graph_search_json(&json);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].remote_id, "msg-1");
        assert_eq!(hits[0].parent_folder_id, "sent-folder-id");
    }

    #[test]
    fn custom_trash_or_role_namesakes_keep_original_name_when_well_known_exists() {
        let json = serde_json::json!({
            "value": [
                { "id": "custom_trash", "displayName": "Trash", "unreadItemCount": 0, "totalItemCount": 5 },
                { "id": "custom_deleted", "displayName": "Deleted Items", "unreadItemCount": 0, "totalItemCount": 1 },
                { "id": "custom_sent", "displayName": "Sent", "unreadItemCount": 0, "totalItemCount": 2 },
                { "id": "custom_drafts", "displayName": "Drafts", "unreadItemCount": 0, "totalItemCount": 3 },
                { "id": "custom_spam", "displayName": "Spam", "unreadItemCount": 0, "totalItemCount": 4 },
                { "id": "custom_archive", "displayName": "Archive", "unreadItemCount": 0, "totalItemCount": 6 },
                { "id": "sys_inbox", "displayName": "收件箱", "unreadItemCount": 10, "totalItemCount": 2444 },
                { "id": "sys_deleted", "displayName": "已删除邮件", "unreadItemCount": 0, "totalItemCount": 4 },
                { "id": "sys_sent", "displayName": "已发送邮件", "unreadItemCount": 0, "totalItemCount": 55 },
                { "id": "sys_drafts", "displayName": "草稿", "unreadItemCount": 0, "totalItemCount": 2 },
                { "id": "sys_junk", "displayName": "垃圾邮件", "unreadItemCount": 0, "totalItemCount": 19 },
                { "id": "sys_archive", "displayName": "存档", "unreadItemCount": 0, "totalItemCount": 0 }
            ]
        });
        let well_known = HashMap::from([
            ("sys_inbox".to_string(), GraphWellKnownRole::Inbox),
            ("sys_deleted".to_string(), GraphWellKnownRole::Trash),
            ("sys_sent".to_string(), GraphWellKnownRole::Sent),
            ("sys_drafts".to_string(), GraphWellKnownRole::Drafts),
            ("sys_junk".to_string(), GraphWellKnownRole::Junk),
            ("sys_archive".to_string(), GraphWellKnownRole::Archive),
        ]);

        let parsed = parse_graph_folders_json(&json, &well_known);
        let by_id: HashMap<&str, (&str, bool, usize)> = parsed
            .iter()
            .map(|(f, is_inbox)| (f.path.as_str(), (f.name.as_str(), *is_inbox, f.total_count)))
            .collect();

        assert_eq!(by_id["sys_inbox"], ("收件箱", true, 2444));
        assert_eq!(by_id["sys_deleted"], ("已删除", false, 4));
        assert_eq!(by_id["sys_sent"], ("已发送", false, 55));
        assert_eq!(by_id["sys_drafts"], ("草稿箱", false, 2));
        assert_eq!(by_id["sys_junk"], ("垃圾邮件", false, 19));
        assert_eq!(by_id["sys_archive"], ("归档", false, 0));

        assert_eq!(by_id["custom_trash"], ("Trash", false, 5));
        assert_eq!(by_id["custom_deleted"], ("Deleted Items", false, 1));
        assert_eq!(by_id["custom_sent"], ("Sent", false, 2));
        assert_eq!(by_id["custom_drafts"], ("Drafts", false, 3));
        assert_eq!(by_id["custom_spam"], ("Spam", false, 4));
        assert_eq!(by_id["custom_archive"], ("Archive", false, 6));
    }

    #[test]
    fn well_known_ids_map_non_english_and_non_chinese_system_folders() {
        let json = serde_json::json!({
            "value": [
                { "id": "de_inbox", "displayName": "Posteingang", "unreadItemCount": 3, "totalItemCount": 10 },
                { "id": "de_trash", "displayName": "Gelöschte Elemente", "unreadItemCount": 1, "totalItemCount": 2 }
            ]
        });
        let well_known = HashMap::from([
            ("de_inbox".to_string(), GraphWellKnownRole::Inbox),
            ("de_trash".to_string(), GraphWellKnownRole::Trash),
        ]);

        let parsed = parse_graph_folders_json(&json, &well_known);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0.name, "收件箱");
        assert!(parsed[0].1);
        assert_eq!(parsed[1].0.name, "已删除");
        assert!(!parsed[1].1);
    }

    #[test]
    fn missing_well_known_role_falls_back_to_display_name_mapping() {
        let json = serde_json::json!({
            "value": [
                { "id": "f1", "displayName": "Inbox", "unreadItemCount": 1, "totalItemCount": 5 },
                { "id": "f2", "displayName": "已删除邮件", "unreadItemCount": 0, "totalItemCount": 2 },
                { "id": "f3", "displayName": "Archive", "unreadItemCount": 0, "totalItemCount": 3 }
            ]
        });

        let parsed = parse_graph_folders_json(&json, &HashMap::new());
        assert_eq!(parsed[0].0.name, "收件箱");
        assert!(parsed[0].1);
        assert_eq!(parsed[1].0.name, "已删除");
        assert!(!parsed[1].1);
        assert_eq!(parsed[2].0.name, "归档");
        assert!(!parsed[2].1);

        // well_known_by_id 中即使有 id 但不在返回的 value 列表中，也不抑制回退映射。
        let partial_wk =
            HashMap::from([("absent_archive".to_string(), GraphWellKnownRole::Archive)]);
        let parsed_partial = parse_graph_folders_json(&json, &partial_wk);
        assert_eq!(parsed_partial[2].0.name, "归档");
    }

    #[test]
    fn parse_graph_folders_handles_missing_fields_and_empty_value() {
        let empty = serde_json::json!({});
        assert!(parse_graph_folders_json(&empty, &HashMap::new()).is_empty());

        let edge = serde_json::json!({
            "value": [
                { "displayName": "NoIdFolder", "unreadItemCount": 1, "totalItemCount": 1 },
                { "id": "only_id", "unreadItemCount": 2, "totalItemCount": 7 }
            ]
        });
        let parsed = parse_graph_folders_json(&edge, &HashMap::new());
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0.path, "only_id");
        assert_eq!(parsed[0].0.name, "Folder");
        assert_eq!(parsed[0].0.unread_count, 2);
        assert_eq!(parsed[0].0.total_count, 7);
        assert!(!parsed[0].1);
    }
}

#[cfg(test)]
mod graph_url_security_tests {
    use super::*;
    #[test]
    fn graph_error_does_not_copy_reply_body() {
        let response = ureq::Response::new(404, "Not Found", "synthetic private text").unwrap();
        assert_eq!(
            format_graph_error(ureq::Error::Status(404, response)),
            "Graph API 错误 (HTTP 404)"
        );
    }

    #[test]
    fn redirect_is_never_success_but_accepted_status_is() {
        assert!(require_graph_success(ureq::Response::new(302, "Found", "").unwrap()).is_err());
        assert!(require_graph_success(ureq::Response::new(202, "Accepted", "").unwrap()).is_ok());
        assert!(matches!(
            graph_send_success(ureq::Response::new(302, "Found", "").unwrap()),
            SendOutcome::Uncertain(_)
        ));
        assert!(matches!(
            graph_send_success(ureq::Response::new(202, "Accepted", "").unwrap()),
            SendOutcome::Accepted
        ));
    }

    #[test]
    fn pagination_rejects_untrusted_origins() {
        assert!(validate_graph_url("https://graph.microsoft.com/v1.0/me/messages?$skip=1").is_ok());
        for url in [
            "http://graph.microsoft.com/v1.0/me",
            "https://graph.microsoft.com.evil.test/v1.0/me",
            "https://graph.microsoft.com@evil.test/v1.0/me",
            "https://graph.microsoft.com:444/v1.0/me",
            "https://user@graph.microsoft.com/v1.0/me",
            "https://graph.microsoft.com/other/endpoint",
        ] {
            assert!(validate_graph_url(url).is_err(), "{url}");
        }
        assert_eq!(urlencoding_segment("."), "%2E");
        assert_eq!(urlencoding_segment(".."), "%2E%2E");
        assert!(fetch_folder_headers_next("secret", "https://evil.test/").is_err());
    }

    /// 自动清空：只有 `204 No Content` 才算服务端确认永久删除，
    /// 其他状态一律视为未确认（调用方据此保留本地缓存与计数）。
    #[test]
    fn auto_empty_permanent_delete_requires_204() {
        assert!(permanent_delete_outcome(204).is_ok());
        for status in [200, 202, 301, 400, 403, 404, 429, 500, 503] {
            assert!(
                permanent_delete_outcome(status).is_err(),
                "HTTP {status} 不应被视为已删除"
            );
        }
    }

    #[test]
    fn headers_before_url_queries_strictly_older_without_floor() {
        let url = headers_before_url("inbox", "2026-08-01T00:00:00Z", 200);
        assert!(url.contains("$top=100"), "{url}");
        assert!(
            url.contains("$filter=receivedDateTime+lt+2026-08-01T00%3A00%3A00Z"),
            "{url}"
        );
        assert!(!url.contains("+ge+"), "{url}");
    }

    #[test]
    fn pgp_mime_candidate_detects_headers_attachments_and_inline() {
        let hdr_enc = serde_json::json!([
            { "name": "Content-Type", "value": "multipart/encrypted; protocol=\"application/pgp-encrypted\"" }
        ]);
        assert!(is_pgp_mime_candidate("", &[], &hdr_enc));

        let hdr_sig = serde_json::json!([
            { "name": "content-type", "value": "multipart/signed; protocol=\"application/pgp-signature\"" }
        ]);
        assert!(is_pgp_mime_candidate("", &[], &hdr_sig));

        let att_sig = vec![CachedAttachmentInput {
            filename: "signature.asc".to_string(),
            mime_type: "application/pgp-signature".to_string(),
            size_bytes: 128,
            content: None,
            remote_part: "1".to_string(),
            transfer_encoding: "graph".to_string(),
        }];
        assert!(is_pgp_mime_candidate("", &att_sig, &serde_json::json!([])));

        assert!(is_pgp_mime_candidate(
            "-----BEGIN PGP SIGNED MESSAGE-----\nhi\n-----BEGIN PGP SIGNATURE-----\n...",
            &[],
            &serde_json::json!([])
        ));
        assert!(!is_pgp_mime_candidate(
            "hello plain world",
            &[],
            &serde_json::json!([{ "name": "Content-Type", "value": "text/plain" }])
        ));
    }

    #[test]
    fn inline_cid_triggers_attachment_fetch_and_skips_premature_index_cache() {
        let html = r#"<div><img src="cid:kitemail-a70e067abb7229f8@inline" alt="截图-2"></div>"#;
        assert!(should_fetch_graph_attachments(false, Some(html)));
        assert!(!should_cache_graph_index_full_body(false, true, html));

        assert!(!should_fetch_graph_attachments(false, Some("<p>plain</p>")));
        assert!(should_cache_graph_index_full_body(
            false,
            true,
            "<p>plain</p>"
        ));
        assert!(should_fetch_graph_attachments(true, Some("<p>plain</p>")));
        assert!(!should_cache_graph_index_full_body(
            true,
            true,
            "<p>plain</p>"
        ));
    }

    #[test]
    fn extract_graph_inline_cid_handles_generic_mime_angles_and_rejects_svg() {
        const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let item_octet = serde_json::json!({
            "contentId": "<KiteMail-A70E067ABB7229F8@inline>",
            "contentType": "application/octet-stream",
            "contentBytes": format!("{}\r\n{}", &PNG_B64[..16], &PNG_B64[16..])
        });
        let (cid, uri) =
            extract_graph_inline_cid(&item_octet, "application/octet-stream").expect("png sniffed");
        assert_eq!(cid, "kitemail-a70e067abb7229f8@inline");
        assert_eq!(uri, format!("data:image/png;base64,{PNG_B64}"));

        let item_svg = serde_json::json!({
            "contentId": "<svg@inline>",
            "contentType": "image/svg+xml",
            "contentBytes": base64::engine::general_purpose::STANDARD.encode(b"<svg/>")
        });
        assert!(extract_graph_inline_cid(&item_svg, "image/svg+xml").is_none());
    }
}
