//! MIME inline `cid:` image resolution and reply quote-block splitting.
//!
//! - [`resolve_cid_inline_images`]: extracts `Content-ID` image parts from a
//!   parsed RFC 822 message and rewrites `cid:...` references in the HTML body
//!   to `data:image/...;base64,...` URIs so native `TextView::html` can render
//!   inline pictures offline.
//! - [`split_quoted_html`] / [`split_quoted_plain`]: detects historical reply
//!   quotes (`<blockquote`, `gmail_quote`, `On ... wrote:`, `>` blocks) so the
//!   reader can fold them behind a collapsible `⋯ 显示引用内容 (N 行)` pill.

use std::collections::HashMap;

use base64::Engine as _;
use mail_parser::{Message, MimeHeaders};

/// Result of splitting a message body into its primary content and an optional
/// trailing quoted reply block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuoteSplit {
    /// Primary (top-level) body content.
    pub main: String,
    /// Optional `(quoted_content, estimated_line_count)`.
    pub quoted: Option<(String, usize)>,
}

/// 单张内联图原始字节上限（8 MiB）。
const MAX_CID_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// 单封邮件提取或展开 `data:` URI 的总字节上限（32 MiB），防止重复 `cid:` 引用放大 OOM。
pub(crate) const MAX_CID_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// Normalize a `Content-ID` header value or `cid:` target by trimming
/// whitespace and surrounding `<...>` angle brackets, lowercasing for lookup.
pub(crate) fn normalize_cid(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed);
    stripped.trim().to_ascii_lowercase()
}

fn normalized_safe_bitmap_mime(subtype: Option<&str>) -> Option<String> {
    let sub = subtype?.trim().to_ascii_lowercase();
    match sub.as_str() {
        "png" => Some("image/png".to_string()),
        "jpeg" | "jpg" => Some("image/jpeg".to_string()),
        "gif" => Some("image/gif".to_string()),
        "webp" => Some("image/webp".to_string()),
        "bmp" => Some("image/bmp".to_string()),
        "avif" => Some("image/avif".to_string()),
        _ => None,
    }
}

/// Infer an `image/...` MIME type for an inline part when the declared type is
/// missing or generic `application/octet-stream` (excludes `image/svg+xml`).
pub(crate) fn detect_image_mime(
    part_mime: Option<(&str, Option<&str>)>,
    bytes: &[u8],
) -> Option<String> {
    if let Some((ctype, subtype)) = part_mime {
        if ctype.eq_ignore_ascii_case("image") {
            if let Some(mime) = normalized_safe_bitmap_mime(subtype) {
                return Some(mime);
            }
            if subtype.is_some_and(|s| s.eq_ignore_ascii_case("svg+xml")) {
                return None;
            }
        } else if !ctype.eq_ignore_ascii_case("application") {
            return None;
        }
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png".to_string())
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        Some("image/jpeg".to_string())
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif".to_string())
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp".to_string())
    } else if bytes.starts_with(b"BM") {
        Some("image/bmp".to_string())
    } else {
        None
    }
}

/// Build a map from normalized `Content-ID` to `data:image/...;base64,...` URI
/// from all inline image parts in `parsed`.
pub fn extract_cid_data_uris(parsed: &Message<'_>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut total_bytes = 0usize;
    for part in &parsed.parts {
        let Some(cid) = part.content_id() else {
            continue;
        };
        let key = normalize_cid(cid);
        if key.is_empty() {
            continue;
        }
        let bytes = part.contents();
        if bytes.is_empty() || bytes.len() > MAX_CID_IMAGE_BYTES {
            continue;
        }
        let ct = part.content_type().map(|c| (c.ctype(), c.subtype()));
        let Some(mime) = detect_image_mime(ct, bytes) else {
            continue;
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        let data_uri = format!("data:{mime};base64,{b64}");
        if total_bytes.saturating_add(data_uri.len()) > MAX_CID_TOTAL_BYTES {
            break;
        }
        total_bytes += data_uri.len();
        map.insert(key, data_uri);
    }
    map
}

fn lookup_cid<'a>(raw_cid_uri: &str, cid_map: &'a HashMap<String, String>) -> Option<&'a str> {
    let rest = raw_cid_uri.trim();
    if rest.len() < 4 || !rest[..4].eq_ignore_ascii_case("cid:") {
        return None;
    }
    let norm = normalize_cid(&rest[4..]);
    let decoded_norm = normalize_cid(&percent_decode_cid(&rest[4..]));
    cid_map
        .get(&norm)
        .or_else(|| cid_map.get(&decoded_norm))
        .map(String::as_str)
}

fn cid_uri_matches(raw_cid_uri: &str, normalized_cid: &str) -> bool {
    let rest = raw_cid_uri.trim();
    if rest.len() < 4 || !rest[..4].eq_ignore_ascii_case("cid:") {
        return false;
    }
    normalize_cid(&rest[4..]) == normalized_cid
        || normalize_cid(&percent_decode_cid(&rest[4..])) == normalized_cid
}

fn scan_cid_in_css_urls<F>(css: &str, on_cid: &mut F) -> bool
where
    F: FnMut(&str) -> bool,
{
    let lower = css.to_ascii_lowercase();
    if !lower.contains("cid:") || !lower.contains("url(") {
        return false;
    }
    let mut pos = 0usize;
    let bytes = css.as_bytes();
    while let Some(rel) = lower[pos..].find("url(") {
        let call_start = pos + rel;
        let boundary_ok = call_start == 0
            || !(bytes[call_start - 1].is_ascii_alphanumeric()
                || bytes[call_start - 1] == b'-'
                || bytes[call_start - 1] == b'_');
        if !boundary_ok {
            pos = call_start + 4;
            continue;
        }
        let open = call_start + 4;
        let after = &css[open..];
        let trimmed = after.trim_start();
        let ws = after.len() - trimmed.len();
        let (quote, body_start) = match trimmed.as_bytes().first().copied() {
            Some(q @ (b'"' | b'\'')) => (Some(q), open + ws + 1),
            _ => (None, open + ws),
        };
        let rest = &css[body_start..];
        let end_rel = match quote {
            Some(q) => rest.find(q as char),
            None => rest.find(')'),
        };
        let Some(end_rel) = end_rel else {
            return false;
        };
        let raw_val = rest[..end_rel].trim();
        if raw_val.len() >= 4 && raw_val[..4].eq_ignore_ascii_case("cid:") && on_cid(raw_val) {
            return true;
        }
        pos = body_start + end_rel;
    }
    false
}

fn scan_cid_in_tag_attrs<F>(tag_inner: &str, on_cid: &mut F) -> bool
where
    F: FnMut(&str) -> bool,
{
    let bytes = tag_inner.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
        i += 1;
    }
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name = &tag_inner[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let v_start = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let raw_val = &tag_inner[v_start..i];
                if name.eq_ignore_ascii_case("src") {
                    let trimmed = raw_val.trim();
                    if trimmed.len() >= 4
                        && trimmed[..4].eq_ignore_ascii_case("cid:")
                        && on_cid(trimmed)
                    {
                        return true;
                    }
                } else if name.eq_ignore_ascii_case("style")
                    && scan_cid_in_css_urls(raw_val, on_cid)
                {
                    return true;
                }
                if i < len {
                    i += 1;
                }
            } else {
                let v_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let raw_val = &tag_inner[v_start..i];
                if name.eq_ignore_ascii_case("src") {
                    let trimmed = raw_val.trim();
                    if trimmed.len() >= 4
                        && trimmed[..4].eq_ignore_ascii_case("cid:")
                        && on_cid(trimmed)
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// 扫描 HTML 中真实有效的 `cid:` 引用（仅限 `src` 属性与 CSS `url(...)`，跳过注释与非目标上下文）。
fn scan_html_cid_refs<F>(html: &str, mut on_cid: F) -> bool
where
    F: FnMut(&str) -> bool,
{
    if html.is_empty()
        || !html
            .as_bytes()
            .windows(4)
            .any(|w| w.eq_ignore_ascii_case(b"cid:"))
    {
        return false;
    }
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut cursor = 0usize;
    while cursor < html.len() {
        let Some(rel_lt) = html[cursor..].find('<') else {
            break;
        };
        let tag_start = cursor + rel_lt;
        if html[tag_start..].starts_with("<!--") {
            cursor = html[tag_start + 4..]
                .find("-->")
                .map(|r| tag_start + 4 + r + 3)
                .unwrap_or(html.len());
            continue;
        }
        let mut i = tag_start + 1;
        let mut quote: Option<u8> = None;
        let mut tag_end = None;
        while i < bytes.len() {
            let b = bytes[i];
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None if b == b'"' || b == b'\'' => quote = Some(b),
                None if b == b'>' => {
                    tag_end = Some(i);
                    break;
                }
                None => {}
            }
            i += 1;
        }
        let Some(tag_end) = tag_end else {
            break;
        };
        let inner = &html[tag_start + 1..tag_end];
        let trimmed = inner.trim_start();
        let is_closing = trimmed.starts_with('/');
        let is_special = trimmed.starts_with('!') || trimmed.starts_with('?');
        let name_end = trimmed
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(trimmed.len());
        let tag_name = &trimmed[..name_end];
        if !is_closing && !is_special {
            if inner
                .as_bytes()
                .windows(4)
                .any(|w| w.eq_ignore_ascii_case(b"cid:"))
                && scan_cid_in_tag_attrs(inner, &mut on_cid)
            {
                return true;
            }
            if tag_name.eq_ignore_ascii_case("style") {
                cursor = tag_end + 1;
                if let Some(rel_close) = lower[cursor..].find("</style") {
                    let css_end = cursor + rel_close;
                    if scan_cid_in_css_urls(&html[cursor..css_end], &mut on_cid) {
                        return true;
                    }
                    cursor = css_end;
                    continue;
                }
                break;
            }
        }
        cursor = tag_end + 1;
    }
    false
}

fn replace_cid_in_css_urls(
    css: &str,
    cid_map: &HashMap<String, String>,
    expanded_bytes: &mut usize,
) -> String {
    let lower = css.to_ascii_lowercase();
    if !lower.contains("cid:") || !lower.contains("url(") {
        return css.to_string();
    }
    let mut out = String::with_capacity(css.len());
    let mut pos = 0usize;
    let bytes = css.as_bytes();
    while let Some(rel) = lower[pos..].find("url(") {
        let call_start = pos + rel;
        let boundary_ok = call_start == 0
            || !(bytes[call_start - 1].is_ascii_alphanumeric()
                || bytes[call_start - 1] == b'-'
                || bytes[call_start - 1] == b'_');
        if !boundary_ok {
            out.push_str(&css[pos..call_start + 4]);
            pos = call_start + 4;
            continue;
        }
        let open = call_start + 4;
        let after = &css[open..];
        let trimmed = after.trim_start();
        let ws = after.len() - trimmed.len();
        let (quote, body_start) = match trimmed.as_bytes().first().copied() {
            Some(q @ (b'"' | b'\'')) => (Some(q), open + ws + 1),
            _ => (None, open + ws),
        };
        let rest = &css[body_start..];
        let end_rel = match quote {
            Some(q) => rest.find(q as char),
            None => rest.find(')'),
        };
        let Some(end_rel) = end_rel else {
            out.push_str(&css[pos..]);
            return out;
        };
        let raw_val = &rest[..end_rel];
        if let Some(data_uri) = lookup_cid(raw_val, cid_map) {
            if expanded_bytes.saturating_add(data_uri.len()) <= MAX_CID_TOTAL_BYTES {
                *expanded_bytes += data_uri.len();
                out.push_str(&css[pos..body_start]);
                out.push_str(data_uri);
                pos = body_start + end_rel;
                continue;
            }
        }
        out.push_str(&css[pos..body_start + end_rel]);
        pos = body_start + end_rel;
    }
    out.push_str(&css[pos..]);
    out
}

fn replace_cid_in_tag_attrs(
    tag_inner: &str,
    cid_map: &HashMap<String, String>,
    expanded_bytes: &mut usize,
) -> String {
    let bytes = tag_inner.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(tag_inner.len());
    let mut i = 0usize;

    // 保留标签名及前缀。
    while i < len && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
        i += 1;
    }
    out.push_str(&tag_inner[..i]);

    while i < len {
        let sep_start = i;
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        out.push_str(&tag_inner[sep_start..i]);
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name = &tag_inner[name_start..i];
        out.push_str(name);

        let ws_start = i;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        out.push_str(&tag_inner[ws_start..i]);

        if i < len && bytes[i] == b'=' {
            out.push('=');
            i += 1;
            let val_ws_start = i;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push_str(&tag_inner[val_ws_start..i]);
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                out.push(q as char);
                i += 1;
                let v_start = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let raw_val = &tag_inner[v_start..i];
                if name.eq_ignore_ascii_case("src") {
                    if let Some(data_uri) = lookup_cid(raw_val, cid_map) {
                        if expanded_bytes.saturating_add(data_uri.len()) <= MAX_CID_TOTAL_BYTES {
                            *expanded_bytes += data_uri.len();
                            out.push_str(data_uri);
                        } else {
                            out.push_str(raw_val);
                        }
                    } else {
                        out.push_str(raw_val);
                    }
                } else if name.eq_ignore_ascii_case("style") {
                    out.push_str(&replace_cid_in_css_urls(raw_val, cid_map, expanded_bytes));
                } else {
                    out.push_str(raw_val);
                }
                if i < len {
                    out.push(q as char);
                    i += 1;
                }
            } else {
                let v_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let raw_val = &tag_inner[v_start..i];
                if name.eq_ignore_ascii_case("src") {
                    if let Some(data_uri) = lookup_cid(raw_val, cid_map) {
                        if expanded_bytes.saturating_add(data_uri.len()) <= MAX_CID_TOTAL_BYTES {
                            *expanded_bytes += data_uri.len();
                            out.push_str(data_uri);
                        } else {
                            out.push_str(raw_val);
                        }
                    } else {
                        out.push_str(raw_val);
                    }
                } else {
                    out.push_str(raw_val);
                }
            }
        }
    }
    out
}

/// Replace `cid:<id>` references in `html` using `cid_map` (keys must be
/// normalized via lowercase without angle brackets), restricted to `src`
/// attribute and CSS `url(...)` contexts within a total expansion byte budget.
pub fn replace_cid_urls(html: String, cid_map: &HashMap<String, String>) -> String {
    if cid_map.is_empty() || html.is_empty() {
        return html;
    }
    let lower = html.to_ascii_lowercase();
    if !lower.contains("cid:") {
        return html;
    }

    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;
    let mut expanded_bytes = 0usize;
    let bytes = html.as_bytes();

    while cursor < html.len() {
        let Some(rel_lt) = html[cursor..].find('<') else {
            out.push_str(&html[cursor..]);
            break;
        };
        let tag_start = cursor + rel_lt;
        out.push_str(&html[cursor..tag_start]);

        if html[tag_start..].starts_with("<!--") {
            let end = html[tag_start + 4..]
                .find("-->")
                .map(|r| tag_start + 4 + r + 3)
                .unwrap_or(html.len());
            out.push_str(&html[tag_start..end]);
            cursor = end;
            continue;
        }

        // 查找引号感知的 `>`。
        let mut i = tag_start + 1;
        let mut quote: Option<u8> = None;
        let mut tag_end = None;
        while i < bytes.len() {
            let b = bytes[i];
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None if b == b'"' || b == b'\'' => quote = Some(b),
                None if b == b'>' => {
                    tag_end = Some(i);
                    break;
                }
                None => {}
            }
            i += 1;
        }
        let Some(tag_end) = tag_end else {
            out.push_str(&html[tag_start..]);
            break;
        };

        let inner = &html[tag_start + 1..tag_end];
        let trimmed = inner.trim_start();
        let is_closing = trimmed.starts_with('/');
        let is_special = trimmed.starts_with('!') || trimmed.starts_with('?');
        let name_end = trimmed
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(trimmed.len());
        let tag_name = &trimmed[..name_end];

        if !is_closing && !is_special && tag_name.eq_ignore_ascii_case("style") {
            out.push('<');
            out.push_str(&replace_cid_in_tag_attrs(
                inner,
                cid_map,
                &mut expanded_bytes,
            ));
            out.push('>');
            cursor = tag_end + 1;
            if let Some(rel_close) = lower[cursor..].find("</style") {
                let css_end = cursor + rel_close;
                out.push_str(&replace_cid_in_css_urls(
                    &html[cursor..css_end],
                    cid_map,
                    &mut expanded_bytes,
                ));
                cursor = css_end;
            }
            continue;
        }

        if is_closing || is_special || !inner.to_ascii_lowercase().contains("cid:") {
            out.push_str(&html[tag_start..=tag_end]);
        } else {
            out.push('<');
            out.push_str(&replace_cid_in_tag_attrs(
                inner,
                cid_map,
                &mut expanded_bytes,
            ));
            out.push('>');
        }
        cursor = tag_end + 1;
    }

    out
}

/// Decode simple `%XX` sequences in a CID string (e.g. `%40` -> `@`).
fn percent_decode_cid(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let mut out = Vec::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_ascii_lowercase()
}

/// 检测 HTML 中是否包含位于 `src` 属性或 CSS `url(...)` 内的有效 `cid:` 引用。
pub(crate) fn html_has_cid_ref(html: &str) -> bool {
    scan_html_cid_refs(html, |_| true)
}

/// 判断 HTML 中是否引用了指定的标准化 `normalized_cid`（兼容大小写、尖括号与 `%XX` 编码，限定 `src` / CSS `url(...)`）。
pub(crate) fn html_references_cid(html: &str, normalized_cid: &str) -> bool {
    if normalized_cid.is_empty() {
        return false;
    }
    scan_html_cid_refs(html, |uri| cid_uri_matches(uri, normalized_cid))
}

/// Extract `Content-ID` inline images from `parsed` and rewrite `cid:` URIs in
/// `html` into `data:image/...;base64,...` URIs.
pub fn resolve_cid_inline_images(parsed: &Message<'_>, html: String) -> String {
    let map = extract_cid_data_uris(parsed);
    replace_cid_urls(html, &map)
}

/// Estimate visible line count from an HTML fragment (for the fold pill label).
fn count_html_lines(html: &str) -> usize {
    let text = crate::imap_client::html_to_readable_text(html);
    text.lines().filter(|l| !l.trim().is_empty()).count().max(1)
}

/// Find the earliest quote marker in sanitized/raw HTML and split the document
/// into `(main_html, Some((quoted_html, line_count)))`.
///
/// Recognizes:
/// - `<div class="gmail_quote"...`
/// - `<div id="divRplyFwdMsg"...` / `<div id="appendonsend"...`
/// - `<blockquote...` (when preceded by non-empty main content)
pub fn split_quoted_html(html: &str) -> QuoteSplit {
    let lower = html.to_ascii_lowercase();
    let markers = [
        "<div class=\"gmail_quote\"",
        "<div class='gmail_quote'",
        "<div id=\"divrplyfwdmsg\"",
        "<div id=\"appendonsend\"",
        "<blockquote",
    ];

    let split_at = markers.iter().filter_map(|m| lower.find(m)).min();

    let Some(idx) = split_at else {
        return QuoteSplit {
            main: html.to_string(),
            quoted: None,
        };
    };

    let main_part = html[..idx].trim_end();
    let quoted_part = html[idx..].trim();

    // Only fold if there is actual content before AND inside the quote.
    let main_readable = crate::imap_client::html_to_readable_text(main_part);
    if main_readable.trim().is_empty() || quoted_part.is_empty() {
        return QuoteSplit {
            main: html.to_string(),
            quoted: None,
        };
    }

    let lines = count_html_lines(quoted_part);
    QuoteSplit {
        main: main_part.to_string(),
        quoted: Some((quoted_part.to_string(), lines)),
    }
}

/// Returns `true` if `line` looks like a reply attribution header
/// (e.g., `On Mon, Jan 1, 2026, Alice wrote:` or `在 2026年... 写道：` or `-----Original Message-----`).
fn is_attribution_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    (lower.starts_with("on ") && (lower.ends_with("wrote:") || lower.ends_with("wrote：")))
        || (t.starts_with("在 ") && (t.ends_with("写道：") || t.ends_with("写道:")))
        || lower.contains("-----original message-----")
        || lower.contains("--- original message ---")
        || lower.contains("原始邮件")
}

/// Split a plain-text message body into primary content and trailing quoted
/// reply block (`On ... wrote:` / `>` lines).
pub fn split_quoted_plain(text: &str) -> QuoteSplit {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() < 3 {
        return QuoteSplit {
            main: text.to_string(),
            quoted: None,
        };
    }

    // Look for an attribution line followed by `>` lines or quote content,
    // or a contiguous trailing block of >= 2 `>`-prefixed lines.
    let mut split_idx: Option<usize> = None;

    for (i, line) in lines.iter().enumerate() {
        if i == 0 {
            continue;
        }
        if is_attribution_line(line) {
            let remaining = lines[i + 1..]
                .iter()
                .filter(|l| !l.trim().is_empty())
                .count();
            if remaining >= 1 {
                split_idx = Some(i);
                break;
            }
        }
    }

    if split_idx.is_none() {
        // Check for trailing `>` block (allow blank lines inside the block).
        let mut first_quote = None;
        let mut quote_count = 0usize;
        for (i, line) in lines.iter().enumerate().rev() {
            let trimmed = line.trim_start();
            if trimmed.starts_with('>') {
                first_quote = Some(i);
                quote_count += 1;
            } else if trimmed.is_empty() {
                continue;
            } else {
                break;
            }
        }
        if quote_count >= 2 {
            if let Some(fq) = first_quote {
                if fq > 0 {
                    // Include an immediately preceding attribution line if present.
                    let prev_non_empty = lines[..fq].iter().rposition(|l| !l.trim().is_empty());
                    if let Some(p) = prev_non_empty {
                        if p > 0 && is_attribution_line(lines[p]) {
                            split_idx = Some(p);
                        } else {
                            split_idx = Some(fq);
                        }
                    } else {
                        split_idx = Some(fq);
                    }
                }
            }
        }
    }

    let Some(idx) = split_idx else {
        return QuoteSplit {
            main: text.to_string(),
            quoted: None,
        };
    };

    let main_lines = &lines[..idx];
    let quoted_lines = &lines[idx..];
    if main_lines.iter().all(|l| l.trim().is_empty()) {
        return QuoteSplit {
            main: text.to_string(),
            quoted: None,
        };
    }

    let main_str = main_lines.join("\n").trim_end().to_string();
    let quoted_str = quoted_lines.join("\n").trim().to_string();
    let count = quoted_lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .count()
        .max(1);

    QuoteSplit {
        main: main_str,
        quoted: Some((quoted_str, count)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_cid_urls_rewrites_matching_inline_images() {
        let mut map = HashMap::new();
        map.insert(
            "logo123@example.com".to_string(),
            "data:image/png;base64,AAAA".to_string(),
        );
        let html = r#"<p>Hello</p><img src="cid:logo123@example.com" alt="logo"><img src="cid:missing@x">"#
            .to_string();
        let out = replace_cid_urls(html, &map);
        assert!(out.contains(r#"src="data:image/png;base64,AAAA""#));
        assert!(out.contains(r#"src="cid:missing@x""#));
    }

    #[test]
    fn resolve_cid_inline_images_parses_rfc822_multipart_related() {
        let raw = concat!(
            "From: a@example.com\r\n",
            "To: b@example.com\r\n",
            "Subject: CID test\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/related; boundary=\"rel1\"\r\n\r\n",
            "--rel1\r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<p>Hi <img src=\"cid:img1@test\"></p>\r\n",
            "--rel1\r\n",
            "Content-Type: image/png\r\n",
            "Content-ID: <img1@test>\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "iVBORw0KGgo=\r\n",
            "--rel1--\r\n",
        );
        let parsed = mail_parser::MessageParser::default()
            .parse(raw.as_bytes())
            .unwrap();
        let html = parsed.body_html(0).unwrap().into_owned();
        let resolved = resolve_cid_inline_images(&parsed, html);
        assert!(
            resolved.contains("data:image/png;base64,"),
            "expected data URI in {resolved}"
        );
    }

    #[test]
    fn split_quoted_html_folds_gmail_quote() {
        let html = r#"<div>Thanks!</div><div class="gmail_quote"><div>On Mon, Alice wrote:</div><blockquote><p>Line 1</p><p>Line 2</p></blockquote></div>"#;
        let split = split_quoted_html(html);
        assert_eq!(split.main, "<div>Thanks!</div>");
        let (q, lines) = split.quoted.expect("should split gmail_quote");
        assert!(q.contains("Line 1"));
        assert!(lines >= 2);
    }

    #[test]
    fn split_quoted_plain_folds_attribution_and_gt_lines() {
        let text = "Sounds good, see you tomorrow.\n\nOn Mon, Jan 1, Alice wrote:\n> Hello\n> Are we meeting?";
        let split = split_quoted_plain(text);
        assert_eq!(split.main, "Sounds good, see you tomorrow.");
        let (q, lines) = split.quoted.expect("should split plain quote");
        assert!(q.starts_with("On Mon, Jan 1, Alice wrote:"));
        assert_eq!(lines, 3);
    }

    #[test]
    fn cid_resolution_excludes_svg_restricts_context_and_caps_expansion() {
        let raw = concat!(
            "From: a@example.com\r\n",
            "To: b@example.com\r\n",
            "Subject: SVG CID test\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/related; boundary=\"rel2\"\r\n\r\n",
            "--rel2\r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<p>Hi</p>\r\n",
            "--rel2\r\n",
            "Content-Type: image/svg+xml\r\n",
            "Content-ID: <svg1@test>\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "PHN2Zy8+\r\n",
            "--rel2--\r\n",
        );
        let parsed = mail_parser::MessageParser::default()
            .parse(raw.as_bytes())
            .unwrap();
        assert!(extract_cid_data_uris(&parsed).is_empty());

        let mut map = HashMap::new();
        map.insert("a@x".to_string(), "data:image/png;base64,AA==".to_string());
        let html = concat!(
            "<p>text cid:a@x url(cid:a@x)</p>",
            "<a href=\"cid:a@x\">link</a>",
            "<img src=\"cid:a@x\">",
            "<div style=\"background:url('cid:a@x')\">bg</div>",
            "<style>.x{background:url(cid:a@x)}</style>",
        )
        .to_string();
        let out = replace_cid_urls(html, &map);
        assert!(out.contains("<p>text cid:a@x url(cid:a@x)</p>"), "{out}");
        assert!(out.contains("<a href=\"cid:a@x\">"), "{out}");
        assert!(
            out.contains("<img src=\"data:image/png;base64,AA==\">"),
            "{out}"
        );
        assert!(out.contains("url('data:image/png;base64,AA==')"), "{out}");
        assert!(
            out.contains("<style>.x{background:url(data:image/png;base64,AA==)}</style>"),
            "{out}"
        );

        let mut big_map = HashMap::new();
        let big_uri = format!("data:image/png;base64,{}", "A".repeat(4 * 1024 * 1024));
        big_map.insert("big@x".to_string(), big_uri);
        let repeated = "<img src=\"cid:big@x\">".repeat(12);
        let capped = replace_cid_urls(repeated, &big_map);
        assert!(capped.len() < 40 * 1024 * 1024);
        assert!(capped.contains("cid:big@x"));
    }

    #[test]
    fn html_cid_detection_handles_case_brackets_and_percent_encoding() {
        assert!(!html_has_cid_ref("<p>no inline images here</p>"));
        assert!(html_has_cid_ref(
            r#"<img src="CID:kitemail-a70e067abb7229f8@inline">"#
        ));
        assert!(html_references_cid(
            r#"<img src="cid:kitemail-a70e067abb7229f8@inline" alt="截图-2">"#,
            "kitemail-a70e067abb7229f8@inline"
        ));
        assert!(html_references_cid(
            r#"<img src="CID:%3Ckitemail-a70e067abb7229f8%40inline%3E">"#,
            "kitemail-a70e067abb7229f8@inline"
        ));
        assert!(!html_references_cid(
            r#"<img src="cid:other@inline">"#,
            "kitemail-a70e067abb7229f8@inline"
        ));
        assert!(!html_has_cid_ref(
            r#"<p>mention kitemail-a70e067abb7229f8@inline without scheme</p>"#
        ));
        // 误报防护：正文单词/普通文本/href/注释中的 cid: 不应命中。
        assert!(!html_has_cid_ref("<p>acid: 1, lucid: true</p>"));
        assert!(!html_has_cid_ref("<p>cid:kitemail-a@inline</p>"));
        assert!(!html_has_cid_ref(
            r#"<a href="cid:kitemail-a@inline">x</a>"#
        ));
        assert!(!html_has_cid_ref(
            r#"<!-- <img src="cid:kitemail-a@inline"> -->"#
        ));
        // 字面尖括号与百分号编码尖括号在检测与替换间保持一致。
        let cid = "kitemail-a70e067abb7229f8@inline";
        let mut map = HashMap::new();
        map.insert(cid.to_string(), "data:image/png;base64,AA==".to_string());
        let literal_html = r#"<img src="cid:<kitemail-a70e067abb7229f8@inline>">"#;
        assert!(html_references_cid(literal_html, cid));
        let replaced_literal = replace_cid_urls(literal_html.to_string(), &map);
        assert!(
            replaced_literal.contains("data:image/png;base64,AA=="),
            "{replaced_literal}"
        );
        let encoded_html = r#"<img src="CID:%3Ckitemail-a70e067abb7229f8%40inline%3E">"#;
        assert!(html_references_cid(encoded_html, cid));
        let replaced_encoded = replace_cid_urls(encoded_html.to_string(), &map);
        assert!(
            replaced_encoded.contains("data:image/png;base64,AA=="),
            "{replaced_encoded}"
        );
        // CSS url(cid:...)（行内 style 与 <style> 块）。
        let inline_css =
            r#"<div style="background:url(cid:kitemail-a70e067abb7229f8@inline)"></div>"#;
        assert!(html_has_cid_ref(inline_css));
        assert!(html_references_cid(inline_css, cid));
        let style_block = r#"<style>.bg{background-image:url('CID:%3Ckitemail-a70e067abb7229f8%40inline%3E')}</style>"#;
        assert!(html_has_cid_ref(style_block));
        assert!(html_references_cid(style_block, cid));
    }
}
