//! 审计第 20 项：CardDAV 通讯录同步最小闭环（凭据验证 → 发现地址簿 → 拉取 vCard）。
//!
//! 与设置页解耦：界面层在后台线程调用 [`test_connection`] / [`sync_source_in_data_dir`]，
//! worker 在账号同步成功后经 [`sync_enabled_sources_auto`] 自动触发（带冷却期）。
//! 纯函数（XML 片段提取、vCard 解析、冷却判定）均可单测。凭据由 [`crate::secrets`]
//! 按来源 ID 存入 Windows 凭据管理器，不落配置文件、不随备份导出（备份只打包
//! TOML 配置文件）。
//!
//! 参考 Linux 原版实现（hylki 415fd1b `src/contacts/carddav.rs`）：
//! * 验证：`PROPFIND {base}` `Depth: 0`，`current-user-principal`。
//! * 发现：`PROPFIND {principal}` `Depth: 0` 取 `addressbook-home-set`，
//!   再 `PROPFIND {home-set}` `Depth: 1` 列出含 `addressbook` 资源类型的集合；
//!   直接给出地址簿 URL 时回退对 `{base}` 做 `Depth: 1` 枚举。
//! * 拉取：对地址簿发 `REPORT`（`addressbook-query`，`Depth: 1`）取全量 vCard。
//!
//! 只支持 vCard 的 FN / N / EMAIL / TEL 最小子集，支持 quoted-printable 编码解码。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::cache::global_db::RemoteContactRow;
use crate::cache::CacheStore;
use crate::config::ContactSourceEntry;
use crate::UserContact;

/// 探测/枚举请求超时；联系人集合通常不大，全量拉取放宽到 2 分钟。
const PROBE_TIMEOUT_SECS: u64 = 30;
const FETCH_TIMEOUT_SECS: u64 = 120;
const MAX_REDIRECTS: usize = 3;

/// 自动同步成功后的最短间隔（30 分钟），避免每次账号同步都全量拉取。
const AUTO_SUCCESS_COOLDOWN_SECS: u64 = 30 * 60;
/// 自动同步失败后的冷却期（5 分钟），失败重试有节制。
const AUTO_FAILURE_COOLDOWN_SECS: u64 = 5 * 60;

/// 与某个 CardDAV 来源建立会话所需的最小信息（不含密码，密码从凭据管理器读取）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardDavSource {
    pub id: u32,
    pub server_url: String,
    pub username: String,
}

impl CardDavSource {
    pub fn from_entry(entry: &ContactSourceEntry) -> Self {
        Self {
            id: entry.id,
            server_url: entry.server_url.trim().trim_end_matches('/').to_string(),
            username: entry.username.trim().to_string(),
        }
    }
}

/// 一次 CardDAV 同步的结果统计。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardDavSyncOutcome {
    /// 成功解析出联系人的名片数。
    pub cards: usize,
    /// 写入本地远端联系人缓存的邮箱条目数。
    pub contacts: usize,
}

// ---------------------------------------------------------------------------
// URL 与 XML 纯函数
// ---------------------------------------------------------------------------

/// 规范化 CardDAV 服务地址：去首尾空白与结尾斜杠（保留用户给出的完整路径）。
pub fn normalize_server_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// 校验并解析 CardDAV 服务地址：仅允许 `http://` 与 `https://` 且必须包含有效主机名；
/// 非本地回环主机默认拒绝明文 `http://` 传输凭据，除非显式允许。
pub fn validate_server_url_with_options(
    raw: &str,
    allow_insecure_http: bool,
) -> Result<(String, url::Url), String> {
    let base = normalize_server_url(raw);
    if base.is_empty() {
        return Err("请先填写有效的 CardDAV 服务器地址".to_string());
    }
    let parsed = url::Url::parse(&base)
        .map_err(|_| "请先填写有效的 CardDAV 服务器地址（需为 http:// 或 https://）".to_string())?;
    let Some(host) = parsed.host_str() else {
        return Err("CardDAV 服务器地址仅支持 http:// 或 https:// 协议".to_string());
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("CardDAV 服务器地址仅支持 http:// 或 https:// 协议".to_string());
    }
    if parsed.scheme().eq_ignore_ascii_case("http")
        && !allow_insecure_http
        && !crate::proxy::is_loopback_host(host)
    {
        return Err(
            "非本地回环主机禁止通过明文 http:// 传输 CardDAV 凭据，请改用 https://".to_string(),
        );
    }
    Ok((base, parsed))
}

/// 校验并解析 CardDAV 服务地址：非回环主机要求 `https://`。
pub fn validate_server_url(raw: &str) -> Result<(String, url::Url), String> {
    validate_server_url_with_options(raw, false)
}

fn is_same_origin(base: &url::Url, parsed: &url::Url) -> bool {
    parsed.scheme().eq_ignore_ascii_case(base.scheme())
        && parsed.host() == base.host()
        && parsed.port_or_known_default() == base.port_or_known_default()
}

fn is_same_registrable_https_domain(base: &url::Url, parsed: &url::Url) -> bool {
    if !base.scheme().eq_ignore_ascii_case("https")
        || !parsed.scheme().eq_ignore_ascii_case("https")
    {
        return false;
    }
    if parsed.port_or_known_default() != base.port_or_known_default() {
        return false;
    }
    match (base.host(), parsed.host()) {
        (Some(url::Host::Domain(b_host)), Some(url::Host::Domain(t_host))) => {
            let b_clean = b_host.trim_end_matches('.');
            let t_clean = t_host.trim_end_matches('.');
            if !b_clean.contains('.') || !t_clean.contains('.') {
                return false;
            }
            let b_reg = crate::verify::registrable(b_clean);
            let t_reg = crate::verify::registrable(t_clean);
            !b_reg.is_empty() && b_reg == t_reg
        }
        _ => false,
    }
}

/// 严格同源校验（相同 scheme + host + 有效端口），防止跨源重定向与 `https -> http` 降级泄露 Basic Auth。
pub fn ensure_same_origin(base: &url::Url, target: &str) -> Result<String, String> {
    let parsed =
        url::Url::parse(target).map_err(|_| "CardDAV 返回的跳转地址格式无效".to_string())?;
    if !is_same_origin(base, &parsed) {
        return Err("已拦截跨源或协议降级的 CardDAV 目标地址".to_string());
    }
    Ok(target.to_string())
}

/// 可信 CardDAV 目标校验：同源直接放行；HTTPS 下同注册主域的子域切换
/// （如 `contacts.icloud.com` → `p42-contacts.icloud.com`）允许放行；
/// 拦截 `https -> http` 协议降级及跳往无关第三方域名的目标。
pub fn ensure_trusted_dav_target(base: &url::Url, target: &str) -> Result<String, String> {
    let parsed =
        url::Url::parse(target).map_err(|_| "CardDAV 返回的跳转地址格式无效".to_string())?;
    if is_same_origin(base, &parsed) || is_same_registrable_https_domain(base, &parsed) {
        return Ok(target.to_string());
    }
    Err("已拦截跨源或协议降级的 CardDAV 目标地址".to_string())
}

/// 判定重定向后是否允许继续转发 Basic Auth 认证头：
/// 禁止 `https -> http` 降级，且仅对同源或 HTTPS 同注册主域转发。
pub fn should_forward_auth(base: &url::Url, target: &url::Url) -> bool {
    if base.scheme().eq_ignore_ascii_case("https") && !target.scheme().eq_ignore_ascii_case("https")
    {
        return false;
    }
    is_same_origin(base, target) || is_same_registrable_https_domain(base, target)
}

fn validate_redirect_target(
    initial: &url::Url,
    current: &url::Url,
    location: &str,
) -> Result<url::Url, String> {
    let next = current
        .join(location.trim())
        .map_err(|_| "CardDAV 返回的重定向地址格式无效".to_string())?;
    if !matches!(next.scheme(), "http" | "https") {
        return Err("已拦截非 http/https 协议的 CardDAV 重定向".to_string());
    }
    if (initial.scheme().eq_ignore_ascii_case("https")
        || current.scheme().eq_ignore_ascii_case("https"))
        && !next.scheme().eq_ignore_ascii_case("https")
    {
        return Err("已拦截从 HTTPS 降级到 HTTP 的 CardDAV 重定向".to_string());
    }
    ensure_trusted_dav_target(initial, next.as_str())?;
    Ok(next)
}

/// 用基准 URL 解析多状态应答里的相对 `href`，解析失败时回退字符串拼接。
pub fn resolve_href(base: &str, href: &str) -> String {
    let href = href.trim();
    if href.is_empty() {
        return base.to_string();
    }
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_string();
    }
    if let Ok(parsed) = url::Url::parse(base) {
        if let Ok(joined) = parsed.join(href) {
            return joined.to_string();
        }
    }
    let base = normalize_server_url(base);
    if let Some(stripped) = href.strip_prefix('/') {
        format!("{base}/{stripped}")
    } else {
        format!("{base}/{href}")
    }
}

/// 取标签名的本地部分（`d:response` → `response`，忽略命名空间前缀与属性）。
fn local_tag_name(tag: &str) -> &str {
    let name = tag.split_whitespace().next().unwrap_or(tag);
    name.rsplit(':').next().unwrap_or(name)
}

/// 跳过 XML 注释、CDATA、处理指令或 DOCTYPE，返回非普通标签块之后的索引。
fn skip_xml_non_element(xml: &str, start: usize) -> Option<usize> {
    let rest = &xml[start..];
    if let Some(after) = rest.strip_prefix("<!--") {
        let end = after.find("-->")?;
        return Some(start + 4 + end + 3);
    }
    if let Some(after) = rest.strip_prefix("<![CDATA[") {
        let end = after.find("]]>")?;
        return Some(start + 9 + end + 3);
    }
    if let Some(after) = rest.strip_prefix("<?") {
        let end = after.find("?>")?;
        return Some(start + 2 + end + 2);
    }
    if let Some(after) = rest.strip_prefix("<!") {
        let end = after.find('>')?;
        return Some(start + 2 + end + 1);
    }
    None
}

fn find_tag_gt(xml: &str, from: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut i = from;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

/// 在 `xml` 中查找下一个开标签（正确跳过闭合标签 / 注释 / CDATA / 处理指令），
/// 返回 `(起始偏移, 标签 `>` 偏移, 是否自闭合)`。
fn find_open_tag(xml: &str, local: &str) -> Option<(usize, usize, bool)> {
    let mut search_from = 0;
    while let Some(rel) = xml[search_from..].find('<') {
        let start = search_from + rel;
        let after = &xml[start + 1..];
        if after.starts_with('!') || after.starts_with('?') {
            search_from = skip_xml_non_element(xml, start)?;
            continue;
        }
        if after.starts_with('/') {
            let gt = find_tag_gt(xml, start + 2)?;
            search_from = gt + 1;
            continue;
        }
        let gt = find_tag_gt(xml, start + 1)?;
        let raw_tag = &xml[start + 1..gt];
        let self_closing = raw_tag.ends_with('/');
        let raw_tag = raw_tag.trim_end_matches('/');
        if local_tag_name(raw_tag).eq_ignore_ascii_case(local) {
            return Some((start, gt, self_closing));
        }
        search_from = gt + 1;
    }
    None
}

/// 在 `xml` 中查找匹配本地名的闭合标签起始偏移（跳过注释与 CDATA）。
fn find_close_tag(xml: &str, local: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(rel) = xml[from..].find('<') {
        let at = from + rel;
        let after = &xml[at + 1..];
        if after.starts_with('!') || after.starts_with('?') {
            from = skip_xml_non_element(xml, at)?;
            continue;
        }
        if after.starts_with('/') {
            let gt = find_tag_gt(xml, at + 2)?;
            let raw = xml[at + 2..gt].trim();
            if local_tag_name(raw).eq_ignore_ascii_case(local) {
                return Some(at);
            }
            from = gt + 1;
            continue;
        }
        let gt = find_tag_gt(xml, at + 1)?;
        from = gt + 1;
    }
    None
}

/// 提取所有本地名为 `local` 的元素的内部文本（忽略命名空间前缀；
/// 自闭合元素返回空串）。CardDAV 多状态应答的同名元素不嵌套，足够用。
pub fn find_elements(xml: &str, local: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some((_, tag_end, self_closing)) = find_open_tag(rest, local) {
        if self_closing {
            out.push(String::new());
            rest = &rest[tag_end + 1..];
            continue;
        }
        let body_start = tag_end + 1;
        match find_close_tag(&rest[body_start..], local) {
            Some(close_rel) => {
                out.push(rest[body_start..body_start + close_rel].to_string());
                rest = &rest[body_start + close_rel..];
            }
            None => break,
        }
    }
    out
}

/// 取第一个匹配元素的内部文本（仅对非 CDATA 文本片段执行 XML 反转义）。
pub fn first_inner(xml: &str, local: &str) -> Option<String> {
    let raw = find_elements(xml, local).into_iter().next()?;
    Some(decode_xml_text(&raw))
}

/// 解析元素内部文本：`<![CDATA[...]]>` 片段按字面保留，其余片段执行 XML 实体反转义。
fn decode_xml_text(s: &str) -> String {
    let mut rest = s.trim();
    if !rest.contains("<![CDATA[") {
        return unescape_xml(rest);
    }
    let mut out = String::with_capacity(rest.len());
    while let Some(start) = rest.find("<![CDATA[") {
        if start > 0 {
            out.push_str(&unescape_xml(&rest[..start]));
        }
        let after_open = &rest[start + "<![CDATA[".len()..];
        let Some(end) = after_open.find("]]>") else {
            out.push_str(&unescape_xml(&rest[start..]));
            rest = "";
            break;
        };
        out.push_str(&after_open[..end]);
        rest = &after_open[end + "]]>".len()..];
    }
    if !rest.is_empty() {
        out.push_str(&unescape_xml(rest));
    }
    out
}

/// 最小 XML 反转义（CardDAV 应答用到的五个预定义实体）。
pub fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    // `&amp;` 放最后，避免把刚还原出来的实体再解一遍。
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

// ---------------------------------------------------------------------------
// vCard 解析（FN / N / EMAIL / TEL 最小子集）
// ---------------------------------------------------------------------------

/// 从一张 vCard 解析出的联系人信息。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedVCard {
    pub uid: String,
    pub display_name: String,
    pub emails: Vec<String>,
    pub phone: String,
    pub organization: String,
    pub job_title: String,
    pub notes: String,
    pub birthday: String,
}

/// 从 CardDAV `addressbook-query` 应答提取的单张 vCard 及其元数据。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchedVCard {
    pub href: String,
    pub etag: String,
    pub vcard: String,
}

/// 剥离单行字段中的控制字符（`\r`、`\n`、`\0`）并去除首尾空白，防 CRLF 注入。
fn sanitize_single_line(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

/// 按 RFC 2426 / 6350 转义 vCard 文本值中的 `\`、`,`、`;` 与换行，并彻底过滤 `\r` / `\0` 防 CRLF 注入。
fn escape_vcard_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ',' => out.push_str("\\,"),
            ';' => out.push_str("\\;"),
            '\n' => out.push_str("\\n"),
            '\r' | '\0' => {}
            other => out.push(other),
        }
    }
    out
}

/// 反转义 vCard 文本值中的 `\\`、`\n`/`\N`、`\,`、`\;`、`\:`。
fn unescape_vcard_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(',') => out.push(','),
                Some(';') => out.push(';'),
                Some(':') => out.push(':'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// 从原始 vCard 文本中提取 `UID` 属性值（支持 RFC 6350/2426 折行与群组前缀）。
fn extract_vcard_uid(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.trim_end_matches('\r');
        if (raw.starts_with(' ') || raw.starts_with('\t')) && !lines.is_empty() {
            if let Some(last) = lines.last_mut() {
                last.push_str(raw[1..].trim_end());
            }
        } else {
            lines.push(raw.trim_end().to_string());
        }
    }
    for line in lines {
        let Some((prop, raw_val)) = line.split_once(':') else {
            continue;
        };
        let prop_name = prop.split(';').next().unwrap_or("").trim();
        let base_prop = prop_name
            .rsplit_once('.')
            .map(|(_, p)| p)
            .unwrap_or(prop_name);
        if base_prop.eq_ignore_ascii_case("UID") {
            return sanitize_single_line(&unescape_vcard_text(raw_val));
        }
    }
    String::new()
}

/// 构造用于 CardDAV `PUT` 回写的标准 vCard 3.0 文本。
///
/// 包含 `UID` / `FN` / `N` / `EMAIL` / `TEL` / `ORG` / `TITLE` / `NOTE` / `BDAY`，
/// 规范转义 `,` `;` `\` `\n` 并过滤 `\r` / `\0` 防止 CRLF 注入。
pub fn build_vcard_for_carddav(uid: &str, contact: &UserContact) -> String {
    let clean_uid = sanitize_single_line(uid);
    let display_name = sanitize_single_line(&contact.display_name);
    let (given, family) = match display_name.split_once(' ') {
        Some((first, rest)) => (first.trim(), rest.trim()),
        None => ("", display_name.as_str()),
    };
    let email = sanitize_single_line(&contact.email);
    let phone = sanitize_single_line(&contact.phone);
    let organization = sanitize_single_line(&contact.organization);
    let job_title = sanitize_single_line(&contact.job_title);
    let notes = escape_vcard_text(contact.notes.trim());
    let birthday = sanitize_single_line(&contact.birthday);

    let mut out = String::new();
    out.push_str("BEGIN:VCARD\r\n");
    out.push_str("VERSION:3.0\r\n");
    if !clean_uid.is_empty() {
        out.push_str("UID:");
        out.push_str(&escape_vcard_text(&clean_uid));
        out.push_str("\r\n");
    }
    out.push_str("FN:");
    out.push_str(&escape_vcard_text(&display_name));
    out.push_str("\r\n");
    out.push_str("N:");
    out.push_str(&escape_vcard_text(family));
    out.push(';');
    out.push_str(&escape_vcard_text(given));
    out.push_str(";;;\r\n");
    if !email.is_empty() {
        out.push_str("EMAIL;TYPE=INTERNET:");
        out.push_str(&escape_vcard_text(&email));
        out.push_str("\r\n");
    }
    if !phone.is_empty() {
        out.push_str("TEL;TYPE=CELL:");
        out.push_str(&escape_vcard_text(&phone));
        out.push_str("\r\n");
    }
    if !organization.is_empty() {
        out.push_str("ORG:");
        out.push_str(&escape_vcard_text(&organization));
        out.push_str("\r\n");
    }
    if !job_title.is_empty() {
        out.push_str("TITLE:");
        out.push_str(&escape_vcard_text(&job_title));
        out.push_str("\r\n");
    }
    if !notes.is_empty() {
        out.push_str("NOTE:");
        out.push_str(&notes);
        out.push_str("\r\n");
    }
    if !birthday.is_empty() {
        out.push_str("BDAY:");
        out.push_str(&escape_vcard_text(&birthday));
        out.push_str("\r\n");
    }
    out.push_str("END:VCARD\r\n");
    out
}

/// 在保留原 vCard 未知属性（`PHOTO`/`ADR`/`URL`/`CATEGORIES`/`X-*`、原 `UID` 及次要 `EMAIL`/`TEL`）的前提下，
/// 将 `contact` 的可编辑字段合并进 `existing_vcard`，生成用于 CardDAV `PUT` 更新的 vCard 文本。
///
/// 若 `existing_vcard` 缺少有效的 `BEGIN:VCARD` / `END:VCARD` 包裹，回退到 [`build_vcard_for_carddav`]。
pub fn merge_vcard_for_carddav(
    existing_vcard: &str,
    uid_fallback: &str,
    contact: &UserContact,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    for raw in existing_vcard.split('\n') {
        let raw = raw.trim_end_matches('\r');
        if (raw.starts_with(' ') || raw.starts_with('\t')) && !lines.is_empty() {
            if let Some(last) = lines.last_mut() {
                last.push_str(raw[1..].trim_end());
            }
        } else if !raw.trim().is_empty() {
            lines.push(raw.trim_end().to_string());
        }
    }

    let line_base_prop = |line: &str| -> Option<String> {
        let (prop, _) = line.split_once(':')?;
        let prop_name = prop.split(';').next().unwrap_or("").trim();
        let base = prop_name
            .rsplit_once('.')
            .map(|(_, p)| p)
            .unwrap_or(prop_name);
        Some(base.to_ascii_uppercase())
    };
    let is_begin = |line: &str| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("BEGIN") && v.trim().eq_ignore_ascii_case("VCARD")
        })
    };
    let is_end = |line: &str| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("END") && v.trim().eq_ignore_ascii_case("VCARD")
        })
    };

    let Some(end_idx) = lines.iter().rposition(|l| is_end(l)) else {
        return build_vcard_for_carddav(uid_fallback, contact);
    };
    if !lines.iter().take(end_idx).any(|l| is_begin(l)) {
        return build_vcard_for_carddav(uid_fallback, contact);
    }
    // 仅保留首个 BEGIN:VCARD ..= END:VCARD 范围，避免尾随杂项。
    lines.truncate(end_idx + 1);

    let replace_or_insert = |lines: &mut Vec<String>, prop_upper: &str, new_line: String| {
        if let Some(pos) = lines
            .iter()
            .position(|l| line_base_prop(l).as_deref() == Some(prop_upper))
        {
            lines[pos] = new_line;
        } else if let Some(end_pos) = lines.iter().rposition(|l| is_end(l)) {
            lines.insert(end_pos, new_line);
        }
    };

    let set_optional_single =
        |lines: &mut Vec<String>, prop_upper: &str, new_line: Option<String>| match new_line {
            Some(line) => replace_or_insert(lines, prop_upper, line),
            None => {
                if let Some(pos) = lines
                    .iter()
                    .position(|l| line_base_prop(l).as_deref() == Some(prop_upper))
                {
                    lines.remove(pos);
                }
            }
        };

    // 若原 vCard 缺少 UID 且存在回退 UID，补在 VERSION 之后（或 END:VCARD 之前）。
    let has_uid = lines
        .iter()
        .any(|l| line_base_prop(l).as_deref() == Some("UID"));
    let clean_uid = sanitize_single_line(uid_fallback);
    if !has_uid && !clean_uid.is_empty() {
        let uid_line = format!("UID:{}", escape_vcard_text(&clean_uid));
        if let Some(ver_pos) = lines
            .iter()
            .position(|l| line_base_prop(l).as_deref() == Some("VERSION"))
        {
            lines.insert(ver_pos + 1, uid_line);
        } else if let Some(end_pos) = lines.iter().rposition(|l| is_end(l)) {
            lines.insert(end_pos, uid_line);
        }
    }

    let display_name = sanitize_single_line(&contact.display_name);
    let (given, family) = match display_name.split_once(' ') {
        Some((first, rest)) => (first.trim(), rest.trim()),
        None => ("", display_name.as_str()),
    };
    replace_or_insert(
        &mut lines,
        "FN",
        format!("FN:{}", escape_vcard_text(&display_name)),
    );
    replace_or_insert(
        &mut lines,
        "N",
        format!(
            "N:{};{};;;",
            escape_vcard_text(family),
            escape_vcard_text(given)
        ),
    );

    // EMAIL：若原名片已包含该邮箱（忽略大小写），保留全部 EMAIL 行；否则仅替换首个 EMAIL 行。
    let email = sanitize_single_line(&contact.email);
    if !email.is_empty() {
        let already_present = lines.iter().any(|l| {
            if line_base_prop(l).as_deref() != Some("EMAIL") {
                return false;
            }
            l.split_once(':')
                .is_some_and(|(_, v)| unescape_vcard_text(v).trim().eq_ignore_ascii_case(&email))
        });
        if !already_present {
            replace_or_insert(
                &mut lines,
                "EMAIL",
                format!("EMAIL;TYPE=INTERNET:{}", escape_vcard_text(&email)),
            );
        }
    }

    let phone = sanitize_single_line(&contact.phone);
    set_optional_single(
        &mut lines,
        "TEL",
        (!phone.is_empty()).then(|| format!("TEL;TYPE=CELL:{}", escape_vcard_text(&phone))),
    );
    let organization = sanitize_single_line(&contact.organization);
    set_optional_single(
        &mut lines,
        "ORG",
        (!organization.is_empty()).then(|| format!("ORG:{}", escape_vcard_text(&organization))),
    );
    let job_title = sanitize_single_line(&contact.job_title);
    set_optional_single(
        &mut lines,
        "TITLE",
        (!job_title.is_empty()).then(|| format!("TITLE:{}", escape_vcard_text(&job_title))),
    );
    let notes = escape_vcard_text(contact.notes.trim());
    set_optional_single(
        &mut lines,
        "NOTE",
        (!notes.is_empty()).then(|| format!("NOTE:{notes}")),
    );
    let birthday = sanitize_single_line(&contact.birthday);
    set_optional_single(
        &mut lines,
        "BDAY",
        (!birthday.is_empty()).then(|| format!("BDAY:{}", escape_vcard_text(&birthday))),
    );

    let mut out = lines.join("\r\n");
    out.push_str("\r\n");
    out
}

/// 生成 RFC 4122 v4 随机 UUID，用作新建联系人的 CardDAV `UID` 与文件名。
fn generate_vcard_uid() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| format!("生成联系人 UID 失败：{e}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ))
}

/// 从资源 URL 末段提取联系人 UID（去除 `.vcf` 后缀）。
fn uid_from_href(href: &str) -> Option<String> {
    let parsed = url::Url::parse(href).ok()?;
    let last = parsed.path_segments()?.rfind(|s| !s.is_empty())?;
    let stem = last
        .strip_suffix(".vcf")
        .or_else(|| last.strip_suffix(".VCF"))
        .unwrap_or(last);
    let clean = sanitize_single_line(stem);
    (!clean.is_empty()).then_some(clean)
}

/// 解析单张 vCard 文本：支持折叠行（续行以空格 / 制表符开头）、
/// 属性参数（`EMAIL;TYPE=INTERNET:…`）、多个 EMAIL 与 TEL、
/// 缺 FN 时用 N（`Last;First`）推导显示名，并解码 quoted-printable 属性值。
/// 没有可用邮箱时返回 `None`（调用方丢弃该名片）。
pub fn parse_vcard(text: &str) -> Option<ParsedVCard> {
    let raw = crate::contacts_io::parse_raw_vcards(
        text,
        crate::contacts_io::VCardParseOptions {
            decode_quoted_printable: true,
            require_envelope: false,
        },
    )
    .into_iter()
    .next()?;

    let emails: Vec<String> = raw
        .emails
        .into_iter()
        .filter(|value| value.contains('@') && !value.contains(' '))
        .collect();
    if emails.is_empty() {
        return None;
    }

    let mut display_name = raw.display_name;
    if display_name.is_empty() {
        display_name = display_name_from_n(&raw.n_raw);
    }

    Some(ParsedVCard {
        uid: extract_vcard_uid(text),
        display_name,
        emails,
        phone: raw.phone,
        organization: raw.organization,
        job_title: raw.job_title,
        notes: raw.notes.join("\n"),
        birthday: raw.birthday,
    })
}

/// 从 `N` 结构化名（`Last;First;Middle;Prefix;Suffix`）推导显示名。
pub fn display_name_from_n(n: &str) -> String {
    let parts = crate::contacts_io::split_unescaped_vcard(n, ';');
    let last = parts.first().map(|s| s.trim()).unwrap_or("");
    let first = parts.get(1).map(|s| s.trim()).unwrap_or("");
    match (first.is_empty(), last.is_empty()) {
        (false, false) => format!("{first} {last}"),
        (false, true) => first.to_string(),
        (true, false) => last.to_string(),
        (true, true) => String::new(),
    }
}

// ---------------------------------------------------------------------------
// HTTP（PROPFIND / REPORT）
// ---------------------------------------------------------------------------

fn http_agent(target_url: &str, timeout_secs: u64) -> ureq::Agent {
    let (builder, _) = crate::proxy::agent_builder(target_url);
    builder
        .timeout(Duration::from_secs(timeout_secs))
        .redirects(0)
        .build()
}

fn basic_auth_header(username: &str, password: &str) -> String {
    use base64::Engine as _;
    let raw = format!("{}:{}", username.trim(), password);
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
    )
}

/// 发一个 DAV 请求并读取正文与最终生效 URL；支持最多 3 次安全重定向（拦截 HTTPS 降级且仅对同注册主域转发认证头）。
fn dav_request(
    initial_agent: &ureq::Agent,
    timeout_secs: u64,
    method: &str,
    url: &str,
    authz: &str,
    depth: &str,
    body: &str,
) -> Result<(String, String), String> {
    let initial_url = url::Url::parse(url).map_err(|_| "CardDAV 请求地址格式无效".to_string())?;
    let mut current_url = url.to_string();

    for hop in 0..=MAX_REDIRECTS {
        let current_parsed =
            url::Url::parse(&current_url).map_err(|_| "CardDAV 请求地址格式无效".to_string())?;
        let owned_agent;
        let agent = if hop == 0 {
            initial_agent
        } else {
            owned_agent = http_agent(&current_url, timeout_secs);
            &owned_agent
        };

        let mut req = agent
            .request(method, &current_url)
            .set("Depth", depth)
            .set("Content-Type", "application/xml; charset=utf-8");
        if hop == 0 || should_forward_auth(&initial_url, &current_parsed) {
            req = req.set("Authorization", authz);
        }

        let resp = match req.send_string(body) {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, resp)) if (300..400).contains(&code) => resp,
            Err(ureq::Error::Status(401, _)) => return Err("用户名或密码不正确".to_string()),
            Err(ureq::Error::Status(404, _)) => {
                return Err(format!("服务端未找到该地址（404）：{current_url}"))
            }
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!("{method} 请求失败（HTTP {code}）"))
            }
            Err(ureq::Error::Transport(t)) => return Err(format!("{method} 请求失败：{t}")),
        };

        let status = resp.status();
        if (300..400).contains(&status) {
            let Some(location) = resp.header("Location") else {
                return Err(format!(
                    "{method} 重定向响应缺少 Location 头（HTTP {status}）"
                ));
            };
            if hop == MAX_REDIRECTS {
                return Err(format!(
                    "{method} 请求重定向次数超过上限（最多 {MAX_REDIRECTS} 次）"
                ));
            }
            let next = validate_redirect_target(&initial_url, &current_parsed, location)?;
            current_url = next.to_string();
            continue;
        }

        if !(200..300).contains(&status) {
            return Err(format!("{method} 请求返回非成功状态码（HTTP {status}）"));
        }
        let text = resp
            .into_string()
            .map_err(|e| format!("无法读取服务端应答：{e}"))?;
        return Ok((text, current_url));
    }

    Err(format!(
        "{method} 请求重定向次数超过上限（最多 {MAX_REDIRECTS} 次）"
    ))
}

/// 验证凭据：`PROPFIND` `Depth: 0` 请求 `current-user-principal`，
/// 能拿到多状态应答（含 principal href）即视为鉴权通过。
pub fn verify_credentials(server_url: &str, username: &str, password: &str) -> Result<(), String> {
    let (base, _) = validate_server_url(server_url)?;
    let (body, _) = dav_request(
        &http_agent(&base, PROBE_TIMEOUT_SECS),
        PROBE_TIMEOUT_SECS,
        "PROPFIND",
        &base,
        &basic_auth_header(username, password),
        "0",
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-principal/></d:prop></d:propfind>"#,
    )?;
    if first_inner(&body, "current-user-principal").is_none() {
        return Err(
            "服务端有应答，但不是 CardDAV 格式，请确认地址指向 CardDAV 服务根目录".to_string(),
        );
    }
    Ok(())
}

/// 从 `current-user-principal` 块内部提取 `<href>`，避免误取多状态应答顶层的 `<href>`。
fn extract_principal_href(xml: &str) -> Option<String> {
    let block = find_elements(xml, "current-user-principal")
        .into_iter()
        .next()?;
    first_inner(&block, "href")
}

/// 从 `addressbook-home-set` 块内部提取全部 `<href>`（同一 `addressbook-home-set` 可包含多个 `<href>`）。
fn extract_home_set_hrefs(xml: &str) -> Vec<String> {
    let mut hrefs = Vec::new();
    for block in find_elements(xml, "addressbook-home-set") {
        for raw_href in find_elements(&block, "href") {
            let href = decode_xml_text(&raw_href);
            if !href.is_empty() {
                hrefs.push(href);
            }
        }
    }
    hrefs
}

/// 发现地址簿：优先走 principal → `addressbook-home-set` → `Depth: 1` 枚举；
/// 服务器直接给出地址簿 URL 时回退对服务地址本身做 `Depth: 1` 枚举。
/// 返回 `(地址簿 URL, 显示名)` 列表。
pub fn discover_addressbooks(
    server_url: &str,
    username: &str,
    password: &str,
) -> Result<Vec<(String, String)>, String> {
    let (base, base_url) = validate_server_url(server_url)?;
    let authz = basic_auth_header(username, password);
    let agent = http_agent(&base, PROBE_TIMEOUT_SECS);

    let mut home_candidates: Vec<String> = Vec::new();
    let (principal_body, effective_base) = dav_request(
        &agent,
        PROBE_TIMEOUT_SECS,
        "PROPFIND",
        &base,
        &authz,
        "0",
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-principal/></d:prop></d:propfind>"#,
    )?;
    if let Some(principal_href) = extract_principal_href(&principal_body) {
        let resolved_principal = resolve_href(&effective_base, &principal_href);
        if let Ok(principal_url) = ensure_trusted_dav_target(&base_url, &resolved_principal) {
            if let Ok((home_body, effective_principal)) = dav_request(
                &agent,
                PROBE_TIMEOUT_SECS,
                "PROPFIND",
                &principal_url,
                &authz,
                "0",
                r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav">
  <d:prop><card:addressbook-home-set/></d:prop>
</d:propfind>"#,
            ) {
                for href in extract_home_set_hrefs(&home_body) {
                    let resolved_home = resolve_href(&effective_principal, &href);
                    if let Ok(home_url) = ensure_trusted_dav_target(&base_url, &resolved_home) {
                        if !home_candidates.contains(&home_url) {
                            home_candidates.push(home_url);
                        }
                    }
                }
            }
        }
    }

    let mut books = Vec::new();
    let mut seen_books = HashSet::new();
    let collect_from_candidate =
        |candidate: &str, books: &mut Vec<(String, String)>, seen_books: &mut HashSet<String>| {
            let Ok((listing, effective_candidate)) = dav_request(
                &agent,
                PROBE_TIMEOUT_SECS,
                "PROPFIND",
                candidate,
                &authz,
                "1",
                r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:displayname/></d:prop></d:propfind>"#,
            ) else {
                return;
            };
            for block in find_elements(&listing, "response") {
                if find_open_tag(&block, "addressbook").is_none() {
                    continue;
                }
                let href = match first_inner(&block, "href") {
                    Some(href) => href,
                    None => continue,
                };
                let resolved_book = resolve_href(&effective_candidate, &href);
                let Ok(book_url) = ensure_trusted_dav_target(&base_url, &resolved_book) else {
                    continue;
                };
                if !seen_books.insert(book_url.clone()) {
                    continue;
                }
                let name = first_inner(&block, "displayname").unwrap_or_default();
                books.push((book_url, name));
            }
        };

    for candidate in &home_candidates {
        collect_from_candidate(candidate, &mut books, &mut seen_books);
    }
    if books.is_empty() {
        collect_from_candidate(&effective_base, &mut books, &mut seen_books);
    }
    Ok(books)
}

const CONFLICT_412_MSG: &str = "联系人已在服务器上被修改（412 冲突），请先刷新通讯录后再重试";

/// 发送 CardDAV `GET` 请求读取远端 vCard 原文（支持安全重定向与同注册主域认证）。
fn dav_get_request(
    url: &str,
    base_url: &url::Url,
    authz: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    let resolved_initial = ensure_trusted_dav_target(base_url, url)?;
    let initial_url =
        url::Url::parse(&resolved_initial).map_err(|_| "CardDAV 请求地址格式无效".to_string())?;
    let mut current_url = resolved_initial;

    for hop in 0..=MAX_REDIRECTS {
        let current_parsed =
            url::Url::parse(&current_url).map_err(|_| "CardDAV 请求地址格式无效".to_string())?;
        let agent = http_agent(&current_url, timeout_secs);
        let mut req = agent.get(&current_url);
        if hop == 0 || should_forward_auth(&initial_url, &current_parsed) {
            req = req.set("Authorization", authz);
        }
        let resp = match req.call() {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, resp)) if (300..400).contains(&code) => resp,
            Err(ureq::Error::Status(401, _)) => return Err("用户名或密码不正确".to_string()),
            Err(ureq::Error::Status(404 | 410, _)) => {
                return Err("远端联系人已不存在（404），请先刷新通讯录".to_string())
            }
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!("GET 请求失败（HTTP {code}）"))
            }
            Err(ureq::Error::Transport(t)) => return Err(format!("GET 请求失败：{t}")),
        };
        let status = resp.status();
        if (300..400).contains(&status) {
            let Some(location) = resp.header("Location") else {
                return Err(format!("GET 重定向响应缺少 Location 头（HTTP {status}）"));
            };
            if hop == MAX_REDIRECTS {
                return Err(format!(
                    "GET 请求重定向次数超过上限（最多 {MAX_REDIRECTS} 次）"
                ));
            }
            let next = validate_redirect_target(&initial_url, &current_parsed, location)?;
            ensure_trusted_dav_target(base_url, next.as_str())?;
            current_url = next.to_string();
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(format!("GET 请求返回非成功状态码（HTTP {status}）"));
        }
        return resp
            .into_string()
            .map_err(|e| format!("无法读取远端联系人内容：{e}"));
    }

    Err(format!(
        "GET 请求重定向次数超过上限（最多 {MAX_REDIRECTS} 次）"
    ))
}

/// 尽力通过 `HEAD` 请求回补响应头中的 `ETag`（`PUT` 204 省略 `ETag` 时调用；任何错误返回 `None`）。
fn dav_head_etag(url: &str, base_url: &url::Url, authz: &str, timeout_secs: u64) -> Option<String> {
    let resolved_initial = ensure_trusted_dav_target(base_url, url).ok()?;
    let initial_url = url::Url::parse(&resolved_initial).ok()?;
    let mut current_url = resolved_initial;

    for hop in 0..=MAX_REDIRECTS {
        let current_parsed = url::Url::parse(&current_url).ok()?;
        let agent = http_agent(&current_url, timeout_secs);
        let mut req = agent.head(&current_url);
        if hop == 0 || should_forward_auth(&initial_url, &current_parsed) {
            req = req.set("Authorization", authz);
        }
        let resp = match req.call() {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, resp)) if (300..400).contains(&code) => resp,
            Err(_) => return None,
        };
        let status = resp.status();
        if (300..400).contains(&status) {
            if hop == MAX_REDIRECTS {
                return None;
            }
            let location = resp.header("Location")?;
            let next = validate_redirect_target(&initial_url, &current_parsed, location).ok()?;
            ensure_trusted_dav_target(base_url, next.as_str()).ok()?;
            current_url = next.to_string();
            continue;
        }
        if (200..300).contains(&status) {
            let etag = resp.header("ETag").unwrap_or("").trim();
            return (!etag.is_empty()).then(|| etag.to_string());
        }
        return None;
    }
    None
}

/// 发送 CardDAV `PUT` / `DELETE` 写请求并支持最多 3 次安全重定向（拦截 HTTPS 降级且仅对同注册主域转发认证头）。
///
/// 返回 `(HTTP 状态码, 最终生效 URL, 响应 ETag)`。
#[allow(clippy::too_many_arguments)]
fn dav_write_request(
    method: &str,
    url: &str,
    base_url: &url::Url,
    authz: &str,
    content_type: Option<&str>,
    if_match: Option<&str>,
    if_none_match: Option<&str>,
    body: Option<&str>,
    timeout_secs: u64,
) -> Result<(u16, String, String), String> {
    let resolved_initial = ensure_trusted_dav_target(base_url, url)?;
    let initial_url =
        url::Url::parse(&resolved_initial).map_err(|_| "CardDAV 请求地址格式无效".to_string())?;
    let mut current_url = resolved_initial;

    for hop in 0..=MAX_REDIRECTS {
        let current_parsed =
            url::Url::parse(&current_url).map_err(|_| "CardDAV 请求地址格式无效".to_string())?;
        let agent = http_agent(&current_url, timeout_secs);

        let mut req = agent.request(method, &current_url);
        if let Some(ct) = content_type {
            req = req.set("Content-Type", ct);
        }
        if let Some(etag) = if_match.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.set("If-Match", etag);
        }
        if let Some(inm) = if_none_match.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.set("If-None-Match", inm);
        }
        if hop == 0 || should_forward_auth(&initial_url, &current_parsed) {
            req = req.set("Authorization", authz);
        }

        let send_res = match body {
            Some(payload) => req.send_string(payload),
            None => req.call(),
        };
        let resp = match send_res {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, resp)) if (300..400).contains(&code) => resp,
            Err(ureq::Error::Status(401, _)) => return Err("用户名或密码不正确".to_string()),
            Err(ureq::Error::Status(412, _)) => return Err(CONFLICT_412_MSG.to_string()),
            Err(ureq::Error::Status(status @ (404 | 410), _)) if method == "DELETE" => {
                return Ok((status, current_url, String::new()));
            }
            Err(ureq::Error::Status(404, _)) => {
                return Err(format!("服务端未找到该联系人地址（404）：{current_url}"))
            }
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!("{method} 请求失败（HTTP {code}）"))
            }
            Err(ureq::Error::Transport(t)) => return Err(format!("{method} 请求失败：{t}")),
        };

        let status = resp.status();
        if (300..400).contains(&status) {
            let Some(location) = resp.header("Location") else {
                return Err(format!(
                    "{method} 重定向响应缺少 Location 头（HTTP {status}）"
                ));
            };
            if hop == MAX_REDIRECTS {
                return Err(format!(
                    "{method} 请求重定向次数超过上限（最多 {MAX_REDIRECTS} 次）"
                ));
            }
            let next = validate_redirect_target(&initial_url, &current_parsed, location)?;
            ensure_trusted_dav_target(base_url, next.as_str())?;
            current_url = next.to_string();
            continue;
        }

        let etag = resp.header("ETag").unwrap_or("").trim().to_string();
        if (200..300).contains(&status) {
            return Ok((status, current_url, etag));
        }
        return Err(format!("{method} 请求返回非成功状态码（HTTP {status}）"));
    }

    Err(format!(
        "{method} 请求重定向次数超过上限（最多 {MAX_REDIRECTS} 次）"
    ))
}

const ADDRESSBOOK_QUERY_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<c:addressbook-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav">
  <d:prop>
    <d:getetag/>
    <c:address-data>
      <c:prop name="UID"/>
      <c:prop name="FN"/>
      <c:prop name="N"/>
      <c:prop name="EMAIL"/>
      <c:prop name="TEL"/>
      <c:prop name="ORG"/>
      <c:prop name="TITLE"/>
      <c:prop name="NOTE"/>
      <c:prop name="BDAY"/>
    </c:address-data>
  </d:prop>
</c:addressbook-query>"#;

/// 从 `addressbook-query` REPORT 的 XML 应答解析出带 `href`、`etag` 与正文文本的 vCard 列表。
fn parse_fetched_vcards(xml: &str, base_url: &str) -> Vec<FetchedVCard> {
    let mut out = Vec::new();
    for block in find_elements(xml, "response") {
        let Some(raw_href) = first_inner(&block, "href") else {
            continue;
        };
        let Some(vcard) = first_inner(&block, "address-data") else {
            continue;
        };
        if vcard.trim().is_empty() {
            continue;
        }
        let href = resolve_href(base_url, &raw_href);
        let etag = first_inner(&block, "getetag").unwrap_or_default();
        out.push(FetchedVCard { href, etag, vcard });
    }
    out
}

/// 用 `addressbook-query` REPORT 拉取地址簿全量 vCard（含 `href` / `etag`）。
pub fn fetch_vcard_entries(
    addressbook_url: &str,
    username: &str,
    password: &str,
) -> Result<Vec<FetchedVCard>, String> {
    let (validated_url, _) = validate_server_url(addressbook_url)?;
    let authz = basic_auth_header(username, password);
    let (body, effective_url) = dav_request(
        &http_agent(&validated_url, FETCH_TIMEOUT_SECS),
        FETCH_TIMEOUT_SECS,
        "REPORT",
        &validated_url,
        &authz,
        "1",
        ADDRESSBOOK_QUERY_BODY,
    )?;
    Ok(parse_fetched_vcards(&body, &effective_url))
}

/// 用 `addressbook-query` REPORT 拉取地址簿全量 vCard，返回 `(资源 URL, vCard 文本)`。
pub fn fetch_vcards(
    addressbook_url: &str,
    username: &str,
    password: &str,
) -> Result<Vec<(String, String)>, String> {
    Ok(fetch_vcard_entries(addressbook_url, username, password)?
        .into_iter()
        .map(|entry| (entry.href, entry.vcard))
        .collect())
}

/// 在指定 URL 执行 CardDAV `PUT`（新建带 `If-None-Match: *`，更新带可选 `If-Match`）。
#[allow(clippy::too_many_arguments)]
fn put_vcard_request(
    target_url: &str,
    base_url: &url::Url,
    username: &str,
    password: &str,
    is_create: bool,
    existing_etag: Option<&str>,
    vcard: &str,
) -> Result<(String, String), String> {
    let authz = basic_auth_header(username, password);
    let (if_match, if_none_match) = if is_create {
        (None, Some("*"))
    } else {
        (existing_etag.map(str::trim).filter(|s| !s.is_empty()), None)
    };
    let (_, final_url, etag) = dav_write_request(
        "PUT",
        target_url,
        base_url,
        &authz,
        Some("text/vcard; charset=utf-8"),
        if_match,
        if_none_match,
        Some(vcard),
        PROBE_TIMEOUT_SECS,
    )?;
    Ok((final_url, etag))
}

/// 在指定 URL 执行 CardDAV `DELETE`（可选 `If-Match`，`404` / `410` 视为已删除）。
fn delete_vcard_request(
    target_url: &str,
    base_url: &url::Url,
    username: &str,
    password: &str,
    etag: Option<&str>,
) -> Result<(), String> {
    let authz = basic_auth_header(username, password);
    dav_write_request(
        "DELETE",
        target_url,
        base_url,
        &authz,
        None,
        etag.map(str::trim).filter(|s| !s.is_empty()),
        None,
        None,
        PROBE_TIMEOUT_SECS,
    )?;
    Ok(())
}

/// 向指定 CardDAV 来源新建或更新联系人。
///
/// - 新建（`existing_href` 为空或 `None`）：发现首个地址簿后 `PUT {book_url}/{uid}.vcf` 并带 `If-None-Match: *`；
/// - 更新（有 `existing_href`）：经 `ensure_trusted_dav_target` 校验同主域后发 `PUT`，
///   若 `existing_etag` 非空则附带 `If-Match`，遇到 `412` 返回明确冲突提示。
pub fn put_contact_in_source(
    source: &ContactSourceEntry,
    existing_href: Option<&str>,
    existing_etag: Option<&str>,
    contact: &UserContact,
) -> Result<RemoteContactRow, String> {
    let email = sanitize_single_line(&contact.email);
    if !email.contains('@') {
        return Err("联系人邮箱地址不合法".to_string());
    }
    let src = CardDavSource::from_entry(source);
    let (base, base_url) = validate_server_url(&src.server_url)?;
    let password =
        crate::secrets::load_carddav_secret_bound(src.id, &src.server_url, &src.username)?
            .unwrap_or_default();

    let authz = basic_auth_header(&src.username, &password);
    let clean_existing_href = existing_href.map(str::trim).filter(|s| !s.is_empty());
    let (target_url, uid, vcard, is_create) = match clean_existing_href {
        Some(raw_href) => {
            let resolved = resolve_href(&base, raw_href);
            let trusted = ensure_trusted_dav_target(&base_url, &resolved)?;
            let existing_vcard = dav_get_request(&trusted, &base_url, &authz, PROBE_TIMEOUT_SECS)?;
            let existing_uid = extract_vcard_uid(&existing_vcard);
            let uid = if !existing_uid.is_empty() {
                existing_uid
            } else {
                match uid_from_href(&trusted) {
                    Some(u) => u,
                    None => generate_vcard_uid()?,
                }
            };
            let merged = merge_vcard_for_carddav(&existing_vcard, &uid, contact);
            (trusted, uid, merged, false)
        }
        None => {
            let books = discover_addressbooks(&src.server_url, &src.username, &password)?;
            let Some((book_url, _)) = books.into_iter().next() else {
                return Err("服务器上未发现可用的地址簿".to_string());
            };
            let trusted_book = ensure_trusted_dav_target(&base_url, &book_url)?;
            let uid = generate_vcard_uid()?;
            let target = format!("{}/{uid}.vcf", trusted_book.trim_end_matches('/'));
            let trusted_target = ensure_trusted_dav_target(&base_url, &target)?;
            let vcard = build_vcard_for_carddav(&uid, contact);
            (trusted_target, uid, vcard, true)
        }
    };

    let (final_url, mut etag) = put_vcard_request(
        &target_url,
        &base_url,
        &src.username,
        &password,
        is_create,
        existing_etag,
        &vcard,
    )?;
    if etag.is_empty() {
        if let Some(fetched) = dav_head_etag(&final_url, &base_url, &authz, PROBE_TIMEOUT_SECS) {
            etag = fetched;
        }
    }

    Ok(RemoteContactRow {
        remote_uid: uid,
        href: final_url,
        etag,
        display_name: sanitize_single_line(&contact.display_name),
        email,
        phone: sanitize_single_line(&contact.phone),
        notes: contact.notes.trim().to_string(),
        organization: sanitize_single_line(&contact.organization),
        job_title: sanitize_single_line(&contact.job_title),
        birthday: sanitize_single_line(&contact.birthday),
    })
}

/// 从指定 CardDAV 来源删除联系人。
///
/// 经 `ensure_trusted_dav_target` 校验后发送 `DELETE`（有 `etag` 则带 `If-Match`）；
/// `404` / `410` 视为远端已删除返回 `Ok(())`，`412` 返回冲突错误提示。
pub fn delete_contact_in_source(
    source: &ContactSourceEntry,
    href: &str,
    etag: Option<&str>,
) -> Result<(), String> {
    let raw_href = href.trim();
    if raw_href.is_empty() {
        return Err("缺少要删除的远端联系人地址".to_string());
    }
    let src = CardDavSource::from_entry(source);
    let (base, base_url) = validate_server_url(&src.server_url)?;
    let resolved = resolve_href(&base, raw_href);
    let trusted = ensure_trusted_dav_target(&base_url, &resolved)?;
    let password =
        crate::secrets::load_carddav_secret_bound(src.id, &src.server_url, &src.username)?
            .unwrap_or_default();

    delete_vcard_request(&trusted, &base_url, &src.username, &password, etag)
}

// ---------------------------------------------------------------------------
// 同步编排（凭据管理器 + 本地远端联系人缓存）
// ---------------------------------------------------------------------------

/// 测试连接（设置页「测试连接」）：凭据从凭据管理器读取，
/// 成功返回发现的地址簿数量。
pub fn test_connection(source: &ContactSourceEntry) -> Result<usize, String> {
    let src = CardDavSource::from_entry(source);
    let password =
        crate::secrets::load_carddav_secret_bound(src.id, &src.server_url, &src.username)?
            .unwrap_or_default();
    verify_credentials(&src.server_url, &src.username, &password)?;
    let books = discover_addressbooks(&src.server_url, &src.username, &password)?;
    Ok(books.len())
}

/// 拉取并解析远端 vCard（不落库），返回待写入的远端联系人行（遍历全部已发现的地址簿）。
fn fetch_remote_rows(
    source: &CardDavSource,
    password: &str,
) -> Result<Vec<RemoteContactRow>, String> {
    let (_, base_url) = validate_server_url(&source.server_url)?;
    verify_credentials(&source.server_url, &source.username, password)?;
    let books = discover_addressbooks(&source.server_url, &source.username, password)?;
    if books.is_empty() {
        return Err("服务器上未发现可用的地址簿".to_string());
    }
    let mut rows = Vec::new();
    for (book_url, _) in &books {
        let book_url = ensure_trusted_dav_target(&base_url, book_url)?;
        let vcards = fetch_vcard_entries(&book_url, &source.username, password)?;
        for entry in vcards {
            let Some(card) = parse_vcard(&entry.vcard) else {
                continue;
            };
            let remote_uid = if card.uid.trim().is_empty() {
                entry.href.clone()
            } else {
                card.uid.clone()
            };
            for email in card.emails {
                rows.push(RemoteContactRow {
                    remote_uid: remote_uid.clone(),
                    href: entry.href.clone(),
                    etag: entry.etag.clone(),
                    display_name: card.display_name.clone(),
                    email,
                    phone: card.phone.clone(),
                    notes: card.notes.clone(),
                    organization: card.organization.clone(),
                    job_title: card.job_title.clone(),
                    birthday: card.birthday.clone(),
                });
            }
        }
    }
    Ok(rows)
}

/// 立即同步单个来源到本地缓存（设置页「立即同步」）；
/// 打开独立的缓存连接写入 `remote_contacts` 表，返回中文结果摘要。
pub fn sync_source_in_data_dir(
    source: &ContactSourceEntry,
    data_dir: &Path,
) -> Result<String, String> {
    let src = CardDavSource::from_entry(source);
    let password =
        crate::secrets::load_carddav_secret_bound(src.id, &src.server_url, &src.username)?
            .unwrap_or_default();
    let mut cache = CacheStore::open_for_data_dir(data_dir)?;
    let rows = fetch_remote_rows(&src, &password)?;
    let stored = cache.replace_remote_contacts(src.id, &rows)?;
    Ok(format!(
        "同步完成：{} 个联系人条目（新增/更新 {} 条）",
        rows.len(),
        stored
    ))
}

/// 删除来源时的本地清理：移除该来源的远端联系人缓存
/// （凭据由调用方一并经 [`crate::secrets::delete_carddav_secret`] 删除）。
/// 停用（不删除）不走这里：缓存保留，只是查询不再纳入该来源。
pub fn delete_source_local_cache(source_id: u32, data_dir: &Path) -> Result<(), String> {
    let mut cache = CacheStore::open_for_data_dir(data_dir)?;
    cache.delete_remote_contacts_for_source(source_id)
}

#[derive(Default)]
struct AutoSyncCoordinator {
    last_attempt: HashMap<u32, (Instant, bool)>,
    in_flight: HashSet<u32>,
}

/// 自动同步冷却与并发占位状态：来源 ID → 最近尝试 + 进行中集合。
fn auto_coordinator() -> &'static std::sync::Mutex<AutoSyncCoordinator> {
    static COORD: std::sync::OnceLock<std::sync::Mutex<AutoSyncCoordinator>> =
        std::sync::OnceLock::new();
    COORD.get_or_init(|| std::sync::Mutex::new(AutoSyncCoordinator::default()))
}

struct InFlightSourceGuard {
    source_id: u32,
}

impl Drop for InFlightSourceGuard {
    fn drop(&mut self) {
        if let Ok(mut coord) = auto_coordinator().lock() {
            coord.in_flight.remove(&self.source_id);
        }
    }
}

fn try_claim_auto_sync(source_id: u32, now: Instant) -> Option<InFlightSourceGuard> {
    let mut coord = auto_coordinator().lock().ok()?;
    if coord.in_flight.contains(&source_id) {
        return None;
    }
    let last = coord.last_attempt.get(&source_id).copied();
    if !auto_sync_due(
        last,
        now,
        Duration::from_secs(AUTO_SUCCESS_COOLDOWN_SECS),
        Duration::from_secs(AUTO_FAILURE_COOLDOWN_SECS),
    ) {
        return None;
    }
    coord.in_flight.insert(source_id);
    Some(InFlightSourceGuard { source_id })
}

/// 冷却判定（纯函数，可单测）：上次成功后 30 分钟内、上次失败后 5 分钟内
/// 不再自动重试；`last` 为 `None` 表示从未尝试。
pub fn auto_sync_due(
    last: Option<(Instant, bool)>,
    now: Instant,
    success_cooldown: Duration,
    failure_cooldown: Duration,
) -> bool {
    match last {
        None => true,
        Some((at, ok)) => {
            let cooldown = if ok {
                success_cooldown
            } else {
                failure_cooldown
            };
            now.duration_since(at) >= cooldown
        }
    }
}

/// worker 侧自动同步全部启用的 CardDAV 来源：在账号同步成功后调用，
/// 带冷却期与并发占位；每个来源的结果经 `notify` 回报（中文状态行）。
pub fn sync_enabled_sources_auto(
    sources: &[ContactSourceEntry],
    data_dir: &Path,
    notify: &dyn Fn(String),
) {
    let enabled: Vec<&ContactSourceEntry> = sources.iter().filter(|s| s.enabled).collect();
    if enabled.is_empty() {
        return;
    }
    let mut fetched = Vec::new();
    for source in enabled {
        let Some(in_flight) = try_claim_auto_sync(source.id, Instant::now()) else {
            continue;
        };
        let src = CardDavSource::from_entry(source);
        let result = (|| -> Result<Vec<RemoteContactRow>, String> {
            let password =
                crate::secrets::load_carddav_secret_bound(src.id, &src.server_url, &src.username)?
                    .unwrap_or_default();
            fetch_remote_rows(&src, &password)
        })();
        match result {
            Ok(rows) => fetched.push((source, in_flight, rows)),
            Err(e) => {
                record_auto_attempt(source.id, false);
                drop(in_flight);
                notify(format!("通讯录「{}」同步失败：{e}", source.name));
            }
        }
    }
    if fetched.is_empty() {
        return;
    }
    let mut cache = match CacheStore::open_for_data_dir(data_dir) {
        Ok(c) => c,
        Err(e) => {
            for (_, in_flight, _) in fetched {
                record_auto_attempt(in_flight.source_id, false);
                drop(in_flight);
            }
            notify(format!("通讯录同步失败：{e}"));
            return;
        }
    };
    for (source, in_flight, rows) in fetched {
        let result = cache.replace_remote_contacts(source.id, &rows);
        match result {
            Ok(stored) => {
                record_auto_attempt(source.id, true);
                drop(in_flight);
                notify(format!(
                    "通讯录「{}」自动同步完成：更新 {} 条",
                    source.name, stored
                ));
            }
            Err(e) => {
                record_auto_attempt(source.id, false);
                drop(in_flight);
                notify(format!("通讯录「{}」同步失败：{e}", source.name));
            }
        }
    }
    drop(cache);
}

fn record_auto_attempt(source_id: u32, ok: bool) {
    if let Ok(mut coord) = auto_coordinator().lock() {
        coord.last_attempt.insert(source_id, (Instant::now(), ok));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_url_normalization_trims_slashes_and_whitespace() {
        assert_eq!(
            normalize_server_url(" https://dav.example.com/ "),
            "https://dav.example.com"
        );
        assert_eq!(
            normalize_server_url("https://host/remote.php/dav/addressbooks/user/"),
            "https://host/remote.php/dav/addressbooks/user"
        );
    }

    #[test]
    fn href_resolution_handles_absolute_relative_and_rooted() {
        let base = "https://dav.example.com/remote.php/dav";
        assert_eq!(
            resolve_href(base, "https://other.example.com/x"),
            "https://other.example.com/x"
        );
        assert_eq!(
            resolve_href(base, "/remote.php/dav/addressbooks/u/contacts/"),
            "https://dav.example.com/remote.php/dav/addressbooks/u/contacts/"
        );
        // RFC 3986 相对引用：基准路径无尾斜杠时替换最后一段。
        assert_eq!(
            resolve_href(base, "a/b"),
            "https://dav.example.com/remote.php/a/b"
        );
    }

    #[test]
    fn xml_helpers_ignore_prefixes_and_unescape() {
        let xml = r#"<d:multistatus>
  <d:response><d:href>/a</d:href><d:propstat><d:prop><d:displayname>A &amp; B</d:displayname></d:prop></d:propstat></d:response>
  <d:response><d:href>/b</d:href></d:response>
</d:multistatus>"#;
        let responses = find_elements(xml, "response");
        assert_eq!(responses.len(), 2);
        assert_eq!(
            first_inner(&responses[0], "displayname").as_deref(),
            Some("A & B")
        );
        assert_eq!(first_inner(&responses[0], "href").as_deref(), Some("/a"));
        assert_eq!(first_inner(&responses[1], "href").as_deref(), Some("/b"));
        assert_eq!(find_elements(xml, "current-user-principal").len(), 0);
    }

    #[test]
    fn xml_helpers_handle_self_closing_and_cdata() {
        let xml = "<d:propfind xmlns:d=\"DAV:\"><d:prop><d:current-user-principal/></d:prop></d:propfind>";
        assert_eq!(
            find_elements(xml, "current-user-principal"),
            vec![String::new()]
        );
        let cdata = "<card:address-data><![CDATA[BEGIN:VCARD]]></card:address-data>";
        assert_eq!(
            first_inner(cdata, "address-data").as_deref(),
            Some("BEGIN:VCARD")
        );
        let cdata_entities =
            "<card:address-data><![CDATA[FN:A &amp; B &lt;tag&gt;]]></card:address-data>";
        assert_eq!(
            first_inner(cdata_entities, "address-data").as_deref(),
            Some("FN:A &amp; B &lt;tag&gt;")
        );
        let mixed =
            "<d:displayname>Pre &amp; <![CDATA[Mid &amp; Lit]]> &lt;Post&gt;</d:displayname>";
        assert_eq!(
            first_inner(mixed, "displayname").as_deref(),
            Some("Pre & Mid &amp; Lit <Post>")
        );
    }

    #[test]
    fn home_set_extraction_collects_all_hrefs_within_same_element() {
        let xml = r#"<d:multistatus><d:response><d:propstat><d:prop>
            <card:addressbook-home-set>
                <d:href>/addressbooks/personal/</d:href>
                <d:href>/addressbooks/shared/</d:href>
            </card:addressbook-home-set>
            <card:addressbook-home-set>
                <d:href>/addressbooks/team/</d:href>
            </card:addressbook-home-set>
        </d:prop></d:propstat></d:response></d:multistatus>"#;
        assert_eq!(
            extract_home_set_hrefs(xml),
            vec![
                "/addressbooks/personal/".to_string(),
                "/addressbooks/shared/".to_string(),
                "/addressbooks/team/".to_string(),
            ]
        );
    }

    #[test]
    fn vcard_parse_supports_multiple_emails_and_params() {
        let text = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:林晓明\r\nN:林;晓明;;;\r\nEMAIL;TYPE=INTERNET:xm@example.com\r\nEMAIL;TYPE=HOME:xm@example.org\r\nTEL;TYPE=CELL:+86 138 0000 0000\r\nEND:VCARD";
        let card = parse_vcard(text).expect("has emails");
        assert_eq!(card.display_name, "林晓明");
        assert_eq!(
            card.emails,
            vec!["xm@example.com".to_string(), "xm@example.org".to_string()]
        );
        assert_eq!(card.phone, "+86 138 0000 0000");
    }

    #[test]
    fn vcard_parse_falls_back_to_structured_name_and_unfolds_lines() {
        let text = "BEGIN:VCARD\r\nVERSION:4.0\r\nN:Chen;Xiao\r\nEMAIL:x@example.com\r\nEND:VCARD";
        let card = parse_vcard(text).expect("has email");
        assert_eq!(card.display_name, "Xiao Chen");
        assert_eq!(card.emails, vec!["x@example.com".to_string()]);
    }

    #[test]
    fn vcard_parse_decodes_quoted_printable_chinese_values() {
        let text = "BEGIN:VCARD\r\nFN;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:=E6=9E=97=E6=99=93=E6=98=8E\r\nN;ENCODING=QUOTED-PRINTABLE:=E5=BC=A0;=E4=B8=89;;;\r\nEMAIL;ENCODING=QUOTED-PRINTABLE:qp@example.com\r\nEMAIL:plain@example.com\r\nEND:VCARD";
        let card = parse_vcard(text).expect("has emails");
        assert_eq!(card.display_name, "林晓明");
        assert_eq!(
            card.emails,
            vec![
                "qp@example.com".to_string(),
                "plain@example.com".to_string()
            ]
        );

        let n_only = "BEGIN:VCARD\r\nN;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:=E5=BC=A0;=E4=B8=89;;;\r\nEMAIL:san@example.com\r\nEND:VCARD";
        let card_n = parse_vcard(n_only).expect("has email");
        assert_eq!(card_n.display_name, "三 张");
    }

    #[test]
    fn vcard_parse_rejects_cards_without_usable_email() {
        assert_eq!(parse_vcard("BEGIN:VCARD\r\nFN:无邮箱\r\nEND:VCARD"), None);
        assert_eq!(parse_vcard(""), None);
        // 缺 FN 且缺 N：显示名回空，但仍可用邮箱补全。
        let card = parse_vcard("BEGIN:VCARD\r\nEMAIL:bare@example.com\r\nEND:VCARD").expect("bare");
        assert_eq!(card.display_name, "");
        assert_eq!(card.emails, vec!["bare@example.com".to_string()]);
    }

    #[test]
    fn auto_sync_cooldown_is_spared_for_recent_attempts() {
        let success_cooldown = Duration::from_secs(1800);
        let failure_cooldown = Duration::from_secs(300);
        let now = Instant::now();
        assert!(auto_sync_due(None, now, success_cooldown, failure_cooldown));
        // 上次失败：5 分钟冷却期内不重试，期满再试。
        assert!(!auto_sync_due(
            Some((now - Duration::from_secs(299), false)),
            now,
            success_cooldown,
            failure_cooldown
        ));
        assert!(auto_sync_due(
            Some((now - Duration::from_secs(301), false)),
            now,
            success_cooldown,
            failure_cooldown
        ));
        // 上次成功：30 分钟冷却期内不重试，期满再试。
        assert!(!auto_sync_due(
            Some((now - Duration::from_secs(1799), true)),
            now,
            success_cooldown,
            failure_cooldown
        ));
        assert!(auto_sync_due(
            Some((now - Duration::from_secs(1801), true)),
            now,
            success_cooldown,
            failure_cooldown
        ));
    }

    #[test]
    fn source_entry_mapping_trims_fields() {
        let entry = ContactSourceEntry {
            id: 3,
            provider: "CardDAV".into(),
            name: "通讯录".into(),
            server_url: " https://dav.example.com/ ".into(),
            username: " alice ".into(),
            enabled: true,
        };
        let src = CardDavSource::from_entry(&entry);
        assert_eq!(src.id, 3);
        assert_eq!(src.server_url, "https://dav.example.com");
        assert_eq!(src.username, "alice");
    }

    #[test]
    fn url_validation_and_same_origin_block_cross_origin_and_downgrade() {
        let (_, base) = validate_server_url("https://dav.example.com/remote.php/dav").unwrap();
        assert!(validate_server_url("file:///etc/passwd").is_err());
        assert!(validate_server_url("ftp://dav.example.com").is_err());
        assert!(ensure_same_origin(&base, "https://dav.example.com:443/principals/u/").is_ok());
        assert!(ensure_same_origin(&base, "http://dav.example.com/principals/u/").is_err());
        assert!(ensure_same_origin(&base, "https://evil.example.com/principals/u/").is_err());
        assert!(ensure_same_origin(&base, "https://dav.example.com:8443/x").is_err());
    }

    #[test]
    fn principal_href_is_scoped_inside_current_user_principal_and_query_avoids_photo() {
        let xml = r#"<d:multistatus><d:response>
            <d:href>/wrong/top/href/</d:href>
            <d:propstat><d:prop>
                <d:current-user-principal><d:href>/principals/users/alice/</d:href></d:current-user-principal>
            </d:prop></d:propstat>
        </d:response></d:multistatus>"#;
        assert_eq!(
            extract_principal_href(xml).as_deref(),
            Some("/principals/users/alice/")
        );
        assert!(ADDRESSBOOK_QUERY_BODY.contains("<d:getetag/>"));
        for prop in [
            "UID", "FN", "N", "EMAIL", "TEL", "ORG", "TITLE", "NOTE", "BDAY",
        ] {
            let needle = format!(r#"name="{prop}""#);
            assert!(
                ADDRESSBOOK_QUERY_BODY.contains(&needle),
                "missing {needle} in ADDRESSBOOK_QUERY_BODY"
            );
        }
        assert!(!ADDRESSBOOK_QUERY_BODY.contains("PHOTO"));
    }

    #[test]
    fn in_flight_claim_blocks_concurrent_duplicate_sync_and_releases_on_drop() {
        let now = Instant::now();
        let guard = try_claim_auto_sync(999_001, now).expect("首次占位应成功");
        assert!(try_claim_auto_sync(999_001, now).is_none());
        drop(guard);
        assert!(try_claim_auto_sync(999_001, now).is_some());
    }

    #[test]
    fn xml_tag_search_ignores_comments_cdata_and_quoted_gt() {
        let xml = r#"<d:multistatus>
            <!-- <d:addressbook/> <d:response><d:href>/commented</d:href></d:response> -->
            <d:note><![CDATA[<d:addressbook/>]]></d:note>
            <d:response data-expr="a>b">
                <d:href>/real-book/</d:href>
                <d:resourcetype><d:collection/><card:addressbook/></d:resourcetype>
            </d:response>
        </d:multistatus>"#;
        let responses = find_elements(xml, "response");
        assert_eq!(responses.len(), 1);
        assert_eq!(
            first_inner(&responses[0], "href").as_deref(),
            Some("/real-book/")
        );
        assert!(find_open_tag(&responses[0], "addressbook").is_some());

        let only_comment =
            r#"<!-- <card:addressbook/> --><note><![CDATA[<card:addressbook/>]]></note>"#;
        assert!(find_open_tag(only_comment, "addressbook").is_none());
    }

    #[test]
    fn vcard_parse_supports_grouped_props_escapes_and_skips_photo() {
        let text = concat!(
            "BEGIN:VCARD\r\n",
            "FN:Doe\\, Alice\\; PhD\r\n",
            "item1.EMAIL;TYPE=INTERNET:alice@example.com\r\n",
            "PHOTO;ENCODING=BASE64;TYPE=PNG:AAAA\r\n",
            "TEL:+86\\,138\r\n",
            "END:VCARD\r\n"
        );
        let card = parse_vcard(text).expect("has grouped email");
        assert_eq!(card.display_name, "Doe, Alice; PhD");
        assert_eq!(card.emails, vec!["alice@example.com"]);
        assert_eq!(card.phone, "+86,138");
    }

    #[test]
    fn rejects_plaintext_http_for_non_loopback_unless_explicitly_allowed() {
        assert!(validate_server_url("https://dav.example.com/dav").is_ok());
        assert!(validate_server_url("http://127.0.0.1:5232/alice").is_ok());
        assert!(validate_server_url("http://localhost:5232/alice").is_ok());
        assert!(validate_server_url("http://[::1]:5232/alice").is_ok());
        assert!(validate_server_url("http://dav.example.com/dav").is_err());
        assert!(validate_server_url_with_options("http://dav.example.com/dav", true).is_ok());
    }

    #[test]
    fn trusted_dav_target_allows_https_same_registrable_subdomains_and_blocks_third_party() {
        let (_, icloud) = validate_server_url("https://contacts.icloud.com").unwrap();
        assert_eq!(
            ensure_trusted_dav_target(&icloud, "https://p42-contacts.icloud.com/123/carddavhome/")
                .as_deref(),
            Ok("https://p42-contacts.icloud.com/123/carddavhome/")
        );
        assert!(ensure_trusted_dav_target(&icloud, "https://evil.example/").is_err());
        assert!(ensure_trusted_dav_target(&icloud, "http://p42-contacts.icloud.com/123/").is_err());
        assert!(
            ensure_trusted_dav_target(&icloud, "https://p42-contacts.icloud.com:8443/123/")
                .is_err()
        );

        let (_, sub_a) = validate_server_url("https://a.example.com/dav").unwrap();
        assert!(ensure_trusted_dav_target(&sub_a, "https://b.example.com/principals/").is_ok());

        let (_, multi_tenant) = validate_server_url("https://alice.github.io/dav").unwrap();
        assert!(ensure_trusted_dav_target(&multi_tenant, "https://bob.github.io/dav").is_err());
    }

    #[test]
    fn redirect_guard_blocks_https_downgrade_and_restricts_auth_forwarding() {
        let initial_https =
            url::Url::parse("https://contacts.icloud.com/.well-known/carddav").unwrap();
        let same_reg = url::Url::parse("https://p42-contacts.icloud.com/123/principal/").unwrap();
        let third_party = url::Url::parse("https://evil.example/steal").unwrap();
        let downgraded = url::Url::parse("http://p42-contacts.icloud.com/123/").unwrap();

        assert!(should_forward_auth(&initial_https, &same_reg));
        assert!(!should_forward_auth(&initial_https, &third_party));
        assert!(!should_forward_auth(&initial_https, &downgraded));

        assert!(validate_redirect_target(
            &initial_https,
            &initial_https,
            "https://p42-contacts.icloud.com/123/"
        )
        .is_ok());
        assert!(validate_redirect_target(
            &initial_https,
            &initial_https,
            "http://contacts.icloud.com/123/"
        )
        .is_err());
        assert!(validate_redirect_target(
            &initial_https,
            &initial_https,
            "https://evil.example/123/"
        )
        .is_err());
    }

    #[test]
    fn dav_request_follows_up_to_three_safe_redirects_and_stops_on_fourth() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        /// 读完整请求（含按 Content-Length 计算的正文）；单次 read 可能只拿到部分数据。
        fn read_full_request(stream: &mut std::net::TcpStream) -> String {
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
                let text = String::from_utf8_lossy(&buf).into_owned();
                let Some(head_end) = text.find("\r\n\r\n") else {
                    continue;
                };
                let content_length = text[..head_end]
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= head_end + 4 + content_length {
                    break;
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for hop in 0..=3 {
                let (mut stream, _) = listener.accept().unwrap();
                let req_text = read_full_request(&mut stream);
                assert!(
                    req_text.contains("Authorization: Basic "),
                    "missing auth on hop {hop}: {req_text}"
                );
                if hop < 3 {
                    let next = hop + 1;
                    let resp = format!(
                        "HTTP/1.1 301 Moved Permanently\r\nLocation: /step{next}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let body = r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:"><d:response><d:propstat><d:prop><d:current-user-principal><d:href>/principals/alice/</d:href></d:current-user-principal></d:prop></d:propstat></d:response></d:multistatus>"#;
                    let resp = format!(
                        "HTTP/1.1 207 Multi-Status\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let base = format!("http://{addr}/.well-known/carddav");
        assert!(verify_credentials(&base, "alice", "secret").is_ok());
        handle.join().unwrap();

        // 超过 3 次重定向时应报错。
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let handle2 = std::thread::spawn(move || {
            for hop in 0..=3 {
                let (mut stream, _) = listener2.accept().unwrap();
                let _ = read_full_request(&mut stream);
                let next = hop + 1;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: /loop{next}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });
        let base2 = format!("http://{addr2}/start");
        let err = verify_credentials(&base2, "alice", "secret").unwrap_err();
        assert!(err.contains("重定向次数超过上限"), "unexpected err: {err}");
        handle2.join().unwrap();
    }

    #[test]
    fn parse_fetched_vcards_extracts_resolved_href_etag_and_vcard() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav">
  <d:response>
    <d:href>/dav/addressbooks/alice/contacts/card-1.vcf</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>&quot;etag-1&quot;</d:getetag>
        <c:address-data>BEGIN:VCARD
VERSION:3.0
UID:uid-1
FN:Alice
EMAIL:alice@example.com
END:VCARD</c:address-data>
      </d:prop>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/dav/addressbooks/alice/contacts/empty.vcf</d:href>
    <d:propstat><d:prop><c:address-data>   </c:address-data></d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;

        let entries = parse_fetched_vcards(
            xml,
            "https://dav.example.com/dav/addressbooks/alice/contacts/",
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].href,
            "https://dav.example.com/dav/addressbooks/alice/contacts/card-1.vcf"
        );
        assert_eq!(entries[0].etag, "\"etag-1\"");
        let parsed = parse_vcard(&entries[0].vcard).expect("valid vcard");
        assert_eq!(parsed.uid, "uid-1");
        assert_eq!(parsed.display_name, "Alice");
    }

    #[test]
    fn build_vcard_for_carddav_roundtrips_with_parse_vcard_and_escapes_special_chars() {
        let contact = UserContact {
            id: 0,
            email: "alice@example.com".into(),
            display_name: "Alice Doe, PhD; Jr\\".into(),
            notes: "第一行, 含; 分号\\反斜杠\n第二行".into(),
            phone: "+86 138 0000 0000".into(),
            organization: "Acme; Labs, Inc\\".into(),
            job_title: "Staff, Engineer; Lead".into(),
            birthday: "1990-05-20".into(),
            groups: vec![],
        };
        let vcard = build_vcard_for_carddav("uid-roundtrip-1", &contact);
        assert!(vcard.contains("BEGIN:VCARD\r\n"));
        assert!(vcard.contains("VERSION:3.0\r\n"));
        assert!(vcard.contains("UID:uid-roundtrip-1\r\n"));
        assert!(vcard.contains("NOTE:第一行\\, 含\\; 分号\\\\反斜杠\\n第二行\r\n"));
        assert!(vcard.contains("END:VCARD\r\n"));

        let parsed = parse_vcard(&vcard).expect("roundtrip parse");
        assert_eq!(parsed.uid, "uid-roundtrip-1");
        assert_eq!(parsed.display_name, "Alice Doe, PhD; Jr\\");
        assert_eq!(parsed.emails, vec!["alice@example.com"]);
        assert_eq!(parsed.phone, "+86 138 0000 0000");
        assert_eq!(parsed.organization, "Acme; Labs, Inc\\");
        assert_eq!(parsed.job_title, "Staff, Engineer; Lead");
        assert_eq!(parsed.notes, "第一行, 含; 分号\\反斜杠\n第二行");
        assert_eq!(parsed.birthday, "1990-05-20");
    }

    #[test]
    fn build_vcard_for_carddav_filters_crlf_injection() {
        let injected = "legit\r\nEMAIL:evil@attacker.com\r\nEND:VCARD";
        let contact = UserContact {
            id: 0,
            email: "safe@example.com\r\nEMAIL:evil@attacker.com".into(),
            display_name: injected.into(),
            notes: "ok\r\nEMAIL:evil@attacker.com\nline2".into(),
            phone: "13800001111\r\nTEL:999".into(),
            organization: "Org\r\nORG:Evil".into(),
            job_title: "Title\r\nTITLE:Evil".into(),
            birthday: "2000-01-01\r\nBDAY:1999-01-01".into(),
            groups: vec![],
        };
        let vcard = build_vcard_for_carddav("uid-1\r\nUID:evil", &contact);
        assert!(
            !vcard
                .lines()
                .any(|line| line.starts_with("EMAIL:evil@attacker.com")),
            "CRLF injection leaked EMAIL line:\n{vcard}"
        );
        assert!(
            !vcard.lines().any(|line| line.starts_with("UID:evil")),
            "CRLF injection leaked UID line:\n{vcard}"
        );
        assert!(
            !vcard.lines().any(|line| line.starts_with("TEL:999")),
            "CRLF injection leaked TEL line:\n{vcard}"
        );
        assert_eq!(
            vcard.lines().filter(|line| *line == "END:VCARD").count(),
            1,
            "CRLF injection broke VCARD envelope:\n{vcard}"
        );
        // 合法解析结果中不应出现第二个 EMAIL 行。
        let parsed = parse_vcard(&vcard).expect("should parse");
        assert_eq!(parsed.emails.len(), 1);
    }

    #[test]
    fn put_and_delete_vcard_requests_handle_if_none_match_if_match_412_404_410() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn read_full_http_request(stream: &mut std::net::TcpStream) -> String {
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
                let text = String::from_utf8_lossy(&buf).into_owned();
                let Some(head_end) = text.find("\r\n\r\n") else {
                    continue;
                };
                let content_length = text[..head_end]
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= head_end + 4 + content_length {
                    break;
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        }

        fn header_value<'a>(req: &'a str, name: &str) -> Option<&'a str> {
            let head = req.split("\r\n\r\n").next()?;
            head.lines().skip(1).find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case(name).then(|| v.trim())
            })
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_str = format!("http://{addr}/dav");
        let base_url = url::Url::parse(&base_str).unwrap();
        let target_url = format!("http://{addr}/dav/book/u1.vcf");

        let server = std::thread::spawn(move || {
            let mut captured = Vec::new();
            let responses = [
                // 1. PUT create -> 201 + ETag
                "HTTP/1.1 201 Created\r\nETag: \"etag-v1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                // 2. PUT update -> 204 + ETag
                "HTTP/1.1 204 No Content\r\nETag: \"etag-v2\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                // 3. PUT conflict -> 412
                "HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                // 4. DELETE ok -> 204
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                // 5. DELETE 404 -> idempotent Ok
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                // 6. DELETE 410 -> idempotent Ok
                "HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                // 7. DELETE 412 -> conflict Err
                "HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ];
            for resp in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let req = read_full_http_request(&mut stream);
                captured.push(req);
                stream.write_all(resp.as_bytes()).unwrap();
            }
            captured
        });

        let vcard = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:u1\r\nFN:Alice\r\nN:Alice;;;;\r\nEMAIL:alice@example.com\r\nEND:VCARD\r\n";

        // 1. 新建 PUT
        let (created_url, etag1) =
            put_vcard_request(&target_url, &base_url, "alice", "secret", true, None, vcard)
                .expect("create PUT");
        assert_eq!(created_url, target_url);
        assert_eq!(etag1, "\"etag-v1\"");

        // 2. 更新 PUT
        let (_, etag2) = put_vcard_request(
            &target_url,
            &base_url,
            "alice",
            "secret",
            false,
            Some("\"etag-v1\""),
            vcard,
        )
        .expect("update PUT");
        assert_eq!(etag2, "\"etag-v2\"");

        // 3. 更新 PUT 412 冲突
        let err = put_vcard_request(
            &target_url,
            &base_url,
            "alice",
            "secret",
            false,
            Some("\"stale\""),
            vcard,
        )
        .unwrap_err();
        assert!(err.contains("412"), "expected 412 conflict msg, got: {err}");

        // 4. DELETE 成功
        delete_vcard_request(
            &target_url,
            &base_url,
            "alice",
            "secret",
            Some("\"etag-v2\""),
        )
        .expect("delete 204");
        // 5. DELETE 404 幂等成功
        delete_vcard_request(&target_url, &base_url, "alice", "secret", None)
            .expect("delete 404 should succeed");
        // 6. DELETE 410 幂等成功
        delete_vcard_request(&target_url, &base_url, "alice", "secret", None)
            .expect("delete 410 should succeed");
        // 7. DELETE 412 冲突
        let err =
            delete_vcard_request(&target_url, &base_url, "alice", "secret", Some("\"stale\""))
                .unwrap_err();
        assert!(err.contains("412"), "expected 412 conflict msg, got: {err}");

        // 跨源目标直接拦截，不发请求
        let cross_err = put_vcard_request(
            "https://evil.example/book/u1.vcf",
            &base_url,
            "alice",
            "secret",
            false,
            None,
            vcard,
        )
        .unwrap_err();
        assert!(cross_err.contains("跨源"), "unexpected err: {cross_err}");

        let captured = server.join().unwrap();
        assert!(captured[0].starts_with("PUT /dav/book/u1.vcf "));
        assert_eq!(
            header_value(&captured[0], "Content-Type"),
            Some("text/vcard; charset=utf-8")
        );
        assert_eq!(header_value(&captured[0], "If-None-Match"), Some("*"));
        assert!(header_value(&captured[0], "If-Match").is_none());

        assert!(captured[1].starts_with("PUT /dav/book/u1.vcf "));
        assert_eq!(header_value(&captured[1], "If-Match"), Some("\"etag-v1\""));
        assert!(header_value(&captured[1], "If-None-Match").is_none());

        assert!(captured[3].starts_with("DELETE /dav/book/u1.vcf "));
        assert_eq!(header_value(&captured[3], "If-Match"), Some("\"etag-v2\""));
    }

    #[test]
    fn merge_vcard_preserves_uid_unknown_props_and_secondary_emails() {
        let existing = "\
BEGIN:VCARD\r\n\
VERSION:3.0\r\n\
UID:server-internal-uid-999\r\n\
FN:Old Alice\r\n\
N:Alice;Old;;;\r\n\
EMAIL;TYPE=WORK:alice@example.com\r\n\
item1.EMAIL;TYPE=HOME:alice.home@example.com\r\n\
TEL;TYPE=WORK:111-222\r\n\
TEL;TYPE=HOME:333-444\r\n\
ORG:Old Corp\r\n\
NOTE:old note\r\n\
ADR;TYPE=HOME:;;1 Main St;City;;10000;US\r\n\
PHOTO;ENCODING=b;TYPE=PNG:AAAA\r\n\
CATEGORIES:Friends,VIP\r\n\
X-CUSTOM:keep-me\r\n\
END:VCARD\r\n";

        let edited = UserContact {
            id: 0,
            display_name: "Alice Smith".to_string(),
            email: "ALICE@example.com".to_string(),
            phone: String::new(), // 清空首个电话
            organization: "New Corp".to_string(),
            job_title: "CTO".to_string(),
            notes: String::new(), // 清空备注
            birthday: "1990-01-02".to_string(),
            groups: vec![],
        };
        let merged = merge_vcard_for_carddav(existing, "href-fallback", &edited);
        assert!(
            merged.contains("UID:server-internal-uid-999\r\n"),
            "{merged}"
        );
        assert!(!merged.contains("href-fallback"), "{merged}");
        assert!(merged.contains("FN:Alice Smith\r\n"), "{merged}");
        assert!(merged.contains("N:Smith;Alice;;;\r\n"), "{merged}");
        // 保留双邮箱
        assert!(
            merged.contains("EMAIL;TYPE=WORK:alice@example.com\r\n"),
            "{merged}"
        );
        assert!(
            merged.contains("item1.EMAIL;TYPE=HOME:alice.home@example.com\r\n"),
            "{merged}"
        );
        // 首个 TEL 被清空删除，次要 TEL 保留
        assert!(!merged.contains("111-222"), "{merged}");
        assert!(merged.contains("TEL;TYPE=HOME:333-444\r\n"), "{merged}");
        assert!(merged.contains("ORG:New Corp\r\n"), "{merged}");
        assert!(merged.contains("TITLE:CTO\r\n"), "{merged}");
        assert!(!merged.contains("NOTE:old note"), "{merged}");
        assert!(merged.contains("BDAY:1990-01-02\r\n"), "{merged}");
        // 未建模字段完整保留
        assert!(
            merged.contains("ADR;TYPE=HOME:;;1 Main St;City;;10000;US\r\n"),
            "{merged}"
        );
        assert!(
            merged.contains("PHOTO;ENCODING=b;TYPE=PNG:AAAA\r\n"),
            "{merged}"
        );
        assert!(merged.contains("CATEGORIES:Friends,VIP\r\n"), "{merged}");
        assert!(merged.contains("X-CUSTOM:keep-me\r\n"), "{merged}");

        // 修改邮箱为全新地址时仅替换首个 EMAIL 行，次要 EMAIL 仍保留
        let email_changed = UserContact {
            email: "alice.new@example.com".to_string(),
            ..edited
        };
        let merged2 = merge_vcard_for_carddav(existing, "href-fallback", &email_changed);
        assert!(
            merged2.contains("EMAIL;TYPE=INTERNET:alice.new@example.com\r\n"),
            "{merged2}"
        );
        assert!(!merged2.contains("alice@example.com"), "{merged2}");
        assert!(
            merged2.contains("item1.EMAIL;TYPE=HOME:alice.home@example.com\r\n"),
            "{merged2}"
        );
    }

    #[test]
    fn dav_get_and_head_etag_mock_server() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = url::Url::parse(&format!("http://{addr}/dav")).unwrap();
        let target_url = format!("http://{addr}/dav/book/u1.vcf");

        let server = std::thread::spawn(move || {
            let vcard_body = "BEGIN:VCARD\r\nUID:abc\r\nEND:VCARD\r\n";
            let ok_get = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/vcard\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{vcard_body}",
                vcard_body.len()
            );
            let responses = [
                ok_get.as_str(),
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nETag: \"etag-from-head\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ];
            for resp in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let authz = basic_auth_header("alice", "secret");
        let body = dav_get_request(&target_url, &base_url, &authz, 5).expect("GET 200");
        assert!(body.contains("UID:abc"), "{body}");

        let err404 = dav_get_request(&target_url, &base_url, &authz, 5).unwrap_err();
        assert!(err404.contains("404"), "{err404}");

        let etag = dav_head_etag(&target_url, &base_url, &authz, 5);
        assert_eq!(etag.as_deref(), Some("\"etag-from-head\""));

        let missing = dav_head_etag(&target_url, &base_url, &authz, 5);
        assert_eq!(missing, None);

        server.join().unwrap();
    }
}
