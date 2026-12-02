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
//! 只支持 vCard 的 FN / N / EMAIL / TEL 最小子集；quoted-printable 编码的
//! 属性值保守跳过。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::cache::global_db::RemoteContactRow;
use crate::cache::CacheStore;
use crate::config::ContactSourceEntry;

/// 探测/枚举请求超时；联系人集合通常不大，全量拉取放宽到 2 分钟。
const PROBE_TIMEOUT_SECS: u64 = 30;
const FETCH_TIMEOUT_SECS: u64 = 120;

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

/// 严格同源校验（相同 scheme + host + 有效端口），防止跨源重定向与 `https -> http` 降级泄露 Basic Auth。
pub fn ensure_same_origin(base: &url::Url, target: &str) -> Result<String, String> {
    let parsed =
        url::Url::parse(target).map_err(|_| "CardDAV 返回的跳转地址格式无效".to_string())?;
    let same = parsed.scheme().eq_ignore_ascii_case(base.scheme())
        && parsed.host() == base.host()
        && parsed.port_or_known_default() == base.port_or_known_default();
    if !same {
        return Err("已拦截跨源或协议降级的 CardDAV 目标地址".to_string());
    }
    Ok(target.to_string())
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

/// 从一张 vCard 解析出的最小联系人信息。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedVCard {
    pub display_name: String,
    pub emails: Vec<String>,
    pub phone: String,
}

/// 解析单张 vCard 文本：支持折叠行（续行以空格 / 制表符开头）、
/// 属性参数（`EMAIL;TYPE=INTERNET:…`）、多个 EMAIL 与 TEL、
/// 缺 FN 时用 N（`Last;First`）推导显示名；quoted-printable 编码的
/// 属性值保守跳过。没有可用邮箱时返回 `None`（调用方丢弃该名片）。
pub fn parse_vcard(text: &str) -> Option<ParsedVCard> {
    let raw = crate::contacts_io::parse_raw_vcards(
        text,
        crate::contacts_io::VCardParseOptions {
            decode_quoted_printable: false,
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
        display_name,
        emails,
        phone: raw.phone,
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

/// 发一个 DAV 请求并读取正文；401 / 404 与其余错误都给出中文提示。
fn dav_request(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    authz: &str,
    depth: &str,
    body: &str,
) -> Result<String, String> {
    match agent
        .request(method, url)
        .set("Authorization", authz)
        .set("Depth", depth)
        .set("Content-Type", "application/xml; charset=utf-8")
        .send_string(body)
    {
        Ok(resp) => {
            if !(200..300).contains(&resp.status()) {
                return Err(format!(
                    "{method} 请求返回非成功状态码（HTTP {}）",
                    resp.status()
                ));
            }
            resp.into_string()
                .map_err(|e| format!("无法读取服务端应答：{e}"))
        }
        Err(ureq::Error::Status(401, _)) => Err("用户名或密码不正确".to_string()),
        Err(ureq::Error::Status(404, _)) => Err(format!("服务端未找到该地址（404）：{url}")),
        Err(ureq::Error::Status(code, _)) => Err(format!("{method} 请求失败（HTTP {code}）")),
        Err(ureq::Error::Transport(t)) => Err(format!("{method} 请求失败：{t}")),
    }
}

/// 验证凭据：`PROPFIND` `Depth: 0` 请求 `current-user-principal`，
/// 能拿到多状态应答（含 principal href）即视为鉴权通过。
pub fn verify_credentials(server_url: &str, username: &str, password: &str) -> Result<(), String> {
    let (base, _) = validate_server_url(server_url)?;
    let body = dav_request(
        &http_agent(&base, PROBE_TIMEOUT_SECS),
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
    let principal_body = dav_request(
        &agent,
        "PROPFIND",
        &base,
        &authz,
        "0",
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-principal/></d:prop></d:propfind>"#,
    )?;
    if let Some(principal_href) = extract_principal_href(&principal_body) {
        let resolved_principal = resolve_href(&base, &principal_href);
        if let Ok(principal_url) = ensure_same_origin(&base_url, &resolved_principal) {
            if let Ok(home_body) = dav_request(
                &agent,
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
                    let resolved_home = resolve_href(&principal_url, &href);
                    if let Ok(home_url) = ensure_same_origin(&base_url, &resolved_home) {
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
            let Ok(listing) = dav_request(
                &agent,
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
                let resolved_book = resolve_href(candidate, &href);
                let Ok(book_url) = ensure_same_origin(&base_url, &resolved_book) else {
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
        collect_from_candidate(&base, &mut books, &mut seen_books);
    }
    Ok(books)
}

const ADDRESSBOOK_QUERY_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<c:addressbook-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav">
  <d:prop>
    <d:getetag/>
    <c:address-data>
      <c:prop name="FN"/>
      <c:prop name="N"/>
      <c:prop name="EMAIL"/>
      <c:prop name="TEL"/>
    </c:address-data>
  </d:prop>
</c:addressbook-query>"#;

/// 用 `addressbook-query` REPORT 拉取地址簿全量 vCard，返回 `(资源 UID, vCard 文本)`。
pub fn fetch_vcards(
    addressbook_url: &str,
    username: &str,
    password: &str,
) -> Result<Vec<(String, String)>, String> {
    let (validated_url, _) = validate_server_url(addressbook_url)?;
    let authz = basic_auth_header(username, password);
    let body = dav_request(
        &http_agent(&validated_url, FETCH_TIMEOUT_SECS),
        "REPORT",
        &validated_url,
        &authz,
        "1",
        ADDRESSBOOK_QUERY_BODY,
    )?;
    let mut out = Vec::new();
    for block in find_elements(&body, "response") {
        let Some(href) = first_inner(&block, "href") else {
            continue;
        };
        let Some(vcard) = first_inner(&block, "address-data") else {
            continue;
        };
        if vcard.trim().is_empty() {
            continue;
        }
        out.push((href, vcard));
    }
    Ok(out)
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
        let book_url = ensure_same_origin(&base_url, book_url)?;
        let vcards = fetch_vcards(&book_url, &source.username, password)?;
        for (uid, text) in vcards {
            let Some(card) = parse_vcard(&text) else {
                continue;
            };
            for email in card.emails {
                rows.push(RemoteContactRow {
                    remote_uid: uid.clone(),
                    display_name: card.display_name.clone(),
                    email,
                    phone: card.phone.clone(),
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
    fn vcard_parse_skips_quoted_printable_values() {
        // quoted-printable 编码的 FN 无法就地解码：整条属性跳过，N 兜底。
        let text = "BEGIN:VCARD\r\nFN;ENCODING=QUOTED-PRINTABLE:=E6=9E=97=E6=99=93=E6=98=8E\r\nN:Li;San\r\nEMAIL;ENCODING=QUOTED-PRINTABLE:qp@example.com\r\nEMAIL:plain@example.com\r\nEND:VCARD";
        let card = parse_vcard(text).expect("has plain email");
        assert_eq!(card.display_name, "San Li");
        assert_eq!(card.emails, vec!["plain@example.com".to_string()]);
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
        assert!(ADDRESSBOOK_QUERY_BODY.contains(r#"name="FN""#));
        assert!(ADDRESSBOOK_QUERY_BODY.contains(r#"name="EMAIL""#));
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
}
