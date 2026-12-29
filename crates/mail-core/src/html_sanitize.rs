//! HTML5 DOM parsing, HTML/CSS display sanitization, tracking-parameter stripping,
//! and shared URI/CSS/entity security primitives for `mail-core`.

use std::fmt::Write as _;

use html5ever::interface::QualName;
use html5ever::tree_builder::TreeBuilderOpts;
use html5ever::{parse_document, parse_fragment, tendril::TendrilSink, Attribute, ParseOpts};
use markup5ever_rcdom::{Handle, NodeData, RcDom};

pub(crate) const MAX_DOM_DEPTH: usize = 256;
pub(crate) const HTML_NS: &str = "http://www.w3.org/1999/xhtml";
const SVG_NS: &str = "http://www.w3.org/2000/svg";
const XLINK_NS: &str = "http://www.w3.org/1999/xlink";

fn html5_parse_opts() -> ParseOpts {
    ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    }
}

pub(crate) fn parse_html_document(html: &str) -> RcDom {
    parse_document(RcDom::default(), html5_parse_opts()).one(html)
}

pub(crate) fn parse_html_fragment(html: &str) -> RcDom {
    parse_fragment(
        RcDom::default(),
        html5_parse_opts(),
        QualName::new(
            None,
            html5ever::Namespace::from(HTML_NS),
            html5ever::LocalName::from("body"),
        ),
        Vec::new(),
    )
    .one(html)
}

pub(crate) fn fragment_root_children(dom: &RcDom) -> Vec<Handle> {
    let doc_children = dom.document.children.borrow();
    if let Some(first) = doc_children.first() {
        if matches!(&first.data, NodeData::Element { name, .. } if name.local.as_ref().eq_ignore_ascii_case("html"))
        {
            return first.children.borrow().clone();
        }
    }
    doc_children.clone()
}

/// Iteratively drain all node children so deeply nested DOM trees drop without stack overflow.
pub(crate) fn drop_rcdom(dom: RcDom) {
    let mut stack = vec![dom.document.clone()];
    drop(dom);
    while let Some(node) = stack.pop() {
        let children = std::mem::take(&mut *node.children.borrow_mut());
        stack.extend(children);
        if let NodeData::Element {
            template_contents, ..
        } = &node.data
        {
            if let Some(tpl) = template_contents.borrow_mut().take() {
                stack.push(tpl);
            }
        }
    }
}

pub(crate) fn contains_document_shell(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = lower[i..].find('<') else {
            break;
        };
        let pos = i + rel;
        let rest = &lower[pos..];
        if let Some(after_comment) = rest.strip_prefix("<!--") {
            let Some(end_rel) = after_comment.find("-->") else {
                break;
            };
            i = pos + 4 + end_rel + 3;
            continue;
        }
        for pat in ["<!doctype", "<html", "<head", "<body"] {
            if let Some(after) = rest.strip_prefix(pat) {
                if after
                    .chars()
                    .next()
                    .is_some_and(|c| c == '>' || c.is_ascii_whitespace() || c == '/')
                {
                    return true;
                }
            }
        }
        i = pos + 1;
    }
    false
}

pub(crate) fn escape_html_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn escape_html_attr(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn is_void_html_tag(tag_lower: &str) -> bool {
    matches!(
        tag_lower,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

pub(crate) fn attr_name_str(attr: &Attribute) -> String {
    if attr.name.ns.as_ref() == XLINK_NS {
        format!("xlink:{}", attr.name.local.as_ref())
    } else if let Some(prefix) = attr.name.prefix.as_ref() {
        format!("{}:{}", prefix.as_ref(), attr.name.local.as_ref())
    } else {
        attr.name.local.as_ref().to_string()
    }
}

pub(crate) fn find_attr<'a>(attrs: &'a [Attribute], name_lower: &str) -> Option<&'a str> {
    attrs.iter().find_map(|attr| {
        if attr_name_str(attr).eq_ignore_ascii_case(name_lower) {
            Some(attr.value.as_ref())
        } else {
            None
        }
    })
}

pub(crate) fn collect_text_content(node: &Handle) -> String {
    let mut out = String::new();
    for child in node.children.borrow().iter() {
        if let NodeData::Text { contents } = &child.data {
            out.push_str(&contents.borrow());
        }
    }
    out
}

pub(crate) fn is_event_handler_attr(name_lower: &str) -> bool {
    name_lower.starts_with("on")
        && name_lower
            .as_bytes()
            .get(2)
            .is_some_and(u8::is_ascii_alphabetic)
}

/// 统一 HTML 实体还原（命名实体 + 十进制 / 十六进制数字实体，兼容无分号与零填充）。
pub(crate) fn decode_html_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start + 1..];
        if let Some(after_hash) = rest.strip_prefix('#') {
            let (hex, digits_src) = match after_hash.strip_prefix(['x', 'X']) {
                Some(h) => (true, h),
                None => (false, after_hash),
            };
            let len = digits_src
                .bytes()
                .take_while(|b| {
                    if hex {
                        b.is_ascii_hexdigit()
                    } else {
                        b.is_ascii_digit()
                    }
                })
                .count();
            if len > 0 {
                let trimmed_digits = digits_src[..len].trim_start_matches('0');
                let code = if trimmed_digits.is_empty() || trimmed_digits.len() > 8 {
                    None
                } else {
                    u32::from_str_radix(trimmed_digits, if hex { 16 } else { 10 }).ok()
                };
                if let Some(ch) = code.and_then(|n| (n != 0).then(|| char::from_u32(n)).flatten()) {
                    out.push(ch);
                }
                rest = digits_src[len..]
                    .strip_prefix(';')
                    .unwrap_or(&digits_src[len..]);
                continue;
            }
            out.push('&');
            continue;
        }

        if let Some(semi) = rest
            .as_bytes()
            .iter()
            .take(17)
            .position(|&b| b == b';')
            .filter(|&i| i > 0 && i <= 16)
        {
            let entity = &rest[..semi];
            let decoded = match entity {
                "hellip" => Some('…'),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "ldquo" => Some('“'),
                "rdquo" => Some('”'),
                "lsquo" => Some('‘'),
                "rsquo" => Some('’'),
                _ => match entity.to_ascii_lowercase().as_str() {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    "colon" => Some(':'),
                    "sol" => Some('/'),
                    "tab" => Some('\t'),
                    "newline" => Some('\n'),
                    _ => None,
                },
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
    }
    out.push_str(rest);
    out
}

pub(crate) fn normalized_uri_for_scheme_check(raw: &str, decode_entities_first: bool) -> String {
    let decoded = if decode_entities_first {
        decode_html_entities(raw)
    } else {
        raw.to_string()
    };
    decoded
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
}

pub(crate) fn is_safe_data_image_uri(norm_lower: &str) -> bool {
    let Some(rest) = norm_lower.strip_prefix("data:image/") else {
        return false;
    };
    ["png", "jpeg", "jpg", "gif", "webp", "bmp", "avif"]
        .iter()
        .any(|ext| {
            rest.strip_prefix(ext)
                .is_some_and(|after| after.starts_with(';') || after.starts_with(','))
        })
}

pub(crate) fn is_remote_url_token(url: &str) -> bool {
    let cleaned: String = url
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r' | '\x00'..='\x1f' | '\x7f'))
        .collect();
    let b = cleaned.trim_start().as_bytes();
    (b.len() >= 2 && matches!(b[0], b'/' | b'\\') && matches!(b[1], b'/' | b'\\'))
        || (b.len() >= 7
            && b[..5].eq_ignore_ascii_case(b"http:")
            && matches!(b[5], b'/' | b'\\')
            && matches!(b[6], b'/' | b'\\'))
        || (b.len() >= 8
            && b[..6].eq_ignore_ascii_case(b"https:")
            && matches!(b[6], b'/' | b'\\')
            && matches!(b[7], b'/' | b'\\'))
}

pub(crate) fn is_safe_http_mailto_uri(raw: &str, decode_entities_first: bool) -> bool {
    let norm = normalized_uri_for_scheme_check(raw, decode_entities_first);
    norm.starts_with("http://") || norm.starts_with("https://") || norm.starts_with("mailto:")
}

pub(crate) fn is_safe_markdown_image_uri(raw: &str) -> bool {
    let norm = normalized_uri_for_scheme_check(raw, true);
    norm.starts_with("http://") || norm.starts_with("https://") || is_safe_data_image_uri(&norm)
}

pub(crate) fn is_safe_embed_attr_uri(attr_name: &str, raw: &str) -> bool {
    let norm = normalized_uri_for_scheme_check(raw, true);
    if norm.is_empty() {
        return true;
    }
    if attr_name == "href" || attr_name == "xlink:href" {
        norm.starts_with("http://")
            || norm.starts_with("https://")
            || norm.starts_with("mailto:")
            || norm.starts_with('#')
    } else {
        norm.starts_with("http://")
            || norm.starts_with("https://")
            || norm.starts_with("cid:")
            || is_safe_data_image_uri(&norm)
    }
}

/// 仅允许显式安全协议（`http:`/`https:`/`mailto:`/`tel:`/`cid:`）与安全位图 `data:` URI；
/// 拒绝协议相对 `//evil.com` 与无协议相对路径。
pub(crate) fn is_safe_signature_url(value: &str) -> bool {
    let lower = normalized_uri_for_scheme_check(value, true);
    if lower.is_empty() || lower.starts_with("//") || lower.starts_with("\\\\") {
        return false;
    }
    let Some(colon) = lower.find(':') else {
        return false;
    };
    let scheme = &lower[..colon];
    if scheme.is_empty() || scheme.contains('/') || scheme.contains('?') || scheme.contains('#') {
        return false;
    }
    match scheme {
        "http" | "https" | "mailto" | "tel" | "cid" => true,
        "data" => is_safe_data_image_uri(&lower),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// 共享 CSS 解析与净化原语
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CssSanitizeMode {
    /// 仅拦截远程 `http(s)://` / `//`（`url(...)`、`image-set(...)`、远程 `@import`），保留其余样式。
    RemoteUrlsOnly,
    /// 内嵌 HTML 严格净化：拦截全部 `@import`、`expression(...)`、`behavior`、`-moz-binding`、
    /// `position: fixed -> static`，以及非 `#` / `cid:` / 安全位图 `data:image/*` 的 `url(...)`。
    EmbedSafe,
}

pub(crate) fn decode_css_escapes(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let rest = &raw[idx + 1..];
        if rest.is_empty() {
            break;
        }
        if rest.starts_with("\r\n") {
            chars.next();
            chars.next();
            continue;
        }
        if rest.starts_with('\n') || rest.starts_with('\r') {
            chars.next();
            continue;
        }
        let mut hex_len = 0usize;
        for b in rest.bytes().take(6) {
            if b.is_ascii_hexdigit() {
                hex_len += 1;
            } else {
                break;
            }
        }
        if hex_len > 0 {
            if let Ok(code) = u32::from_str_radix(&rest[..hex_len], 16) {
                if let Some(decoded) = char::from_u32(code).filter(|c| *c != '\0') {
                    out.push(decoded);
                    for _ in 0..hex_len {
                        chars.next();
                    }
                    if let Some((_, next_ch)) = chars.peek().copied() {
                        if next_ch == '\r' {
                            chars.next();
                            if chars.peek().is_some_and(|(_, c)| *c == '\n') {
                                chars.next();
                            }
                        } else if next_ch.is_ascii_whitespace() {
                            chars.next();
                        }
                    }
                    continue;
                }
            }
        }
        if let Some((_, escaped)) = chars.next() {
            out.push(escaped);
        }
    }
    out
}

pub(crate) fn strip_css_comments_and_escapes(raw: &str) -> String {
    let mut no_comments = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i = raw[i + 2..]
                .find("*/")
                .map(|rel| i + 2 + rel + 2)
                .unwrap_or(bytes.len());
            continue;
        }
        let ch = raw[i..].chars().next().unwrap();
        no_comments.push(ch);
        i += ch.len_utf8();
    }
    decode_css_escapes(&no_comments)
}

pub(crate) fn has_dangerous_inline_css(css: &str) -> bool {
    let decoded_css = strip_css_comments_and_escapes(css);
    let norm_style: String = decoded_css
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    norm_style.contains("javascript:")
        || norm_style.contains("vbscript:")
        || norm_style.contains("expression(")
        || norm_style.contains("-moz-binding")
        || norm_style.contains("behavior:")
}

fn strip_matching_css_quotes(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn read_css_ident(css: &str, start: usize) -> Option<(String, usize)> {
    let bytes = css.as_bytes();
    let mut i = start;
    let mut ident = String::new();
    while i < bytes.len() && ident.len() < 32 {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            ident.push(b.to_ascii_lowercase() as char);
            i += 1;
        } else if b == b'\\' {
            let rest = &css[i + 1..];
            if rest.is_empty() || rest.starts_with('\n') || rest.starts_with('\r') {
                return None;
            }
            let mut hex_len = 0usize;
            for hb in rest.bytes().take(6) {
                if hb.is_ascii_hexdigit() {
                    hex_len += 1;
                } else {
                    break;
                }
            }
            if hex_len > 0 {
                let code = u32::from_str_radix(&rest[..hex_len], 16).ok()?;
                let ch = char::from_u32(code).filter(|c| *c != '\0')?;
                ident.push(ch.to_ascii_lowercase());
                i += 1 + hex_len;
                if i < bytes.len() && bytes[i] == b'\r' {
                    i += 1;
                    if i < bytes.len() && bytes[i] == b'\n' {
                        i += 1;
                    }
                } else if i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            } else {
                let ch = rest.chars().next()?;
                ident.push(ch.to_ascii_lowercase());
                i += 1 + ch.len_utf8();
            }
        } else {
            break;
        }
    }
    if ident.is_empty() {
        None
    } else {
        Some((ident, i))
    }
}

fn find_css_paren_end_or_eof(css: &str, open_paren_pos: usize) -> (usize, bool) {
    let bytes = css.as_bytes();
    let mut j = open_paren_pos + 1;
    let mut quote: Option<u8> = None;
    let mut depth = 1usize;
    while j < bytes.len() {
        let b = bytes[j];
        match quote {
            Some(_) if b == b'\\' && j + 1 < bytes.len() => j += 2,
            Some(q) if b == q => {
                quote = None;
                j += 1;
            }
            Some(_) => j += 1,
            None if j + 1 < bytes.len() && b == b'/' && bytes[j + 1] == b'*' => {
                j = css[j + 2..]
                    .find("*/")
                    .map(|rel| j + 2 + rel + 2)
                    .unwrap_or(bytes.len());
            }
            None if b == b'"' || b == b'\'' => {
                quote = Some(b);
                j += 1;
            }
            None if b == b'(' => {
                depth += 1;
                j += 1;
            }
            None if b == b')' => {
                depth -= 1;
                if depth == 0 {
                    return (j + 1, true);
                }
                j += 1;
            }
            None => j += 1,
        }
    }
    (bytes.len(), false)
}

fn find_css_decl_or_stmt_end(
    css: &str,
    start: usize,
    stop_at_newline: bool,
) -> (usize, Option<u8>) {
    let bytes = css.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    let mut paren_depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(_) if b == b'\\' && i + 1 < bytes.len() => i += 2,
            Some(q) if b == q => {
                quote = None;
                i += 1;
            }
            Some(_) => i += 1,
            None if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'*' => {
                i = css[i + 2..]
                    .find("*/")
                    .map(|rel| i + 2 + rel + 2)
                    .unwrap_or(bytes.len());
            }
            None if b == b'"' || b == b'\'' => {
                quote = Some(b);
                i += 1;
            }
            None if b == b'(' => {
                paren_depth += 1;
                i += 1;
            }
            None if b == b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            None if paren_depth == 0 && (b == b';' || b == b'}' || b == b'{') => {
                return (i, Some(b));
            }
            None if paren_depth == 0 && stop_at_newline && (b == b'\n' || b == b'\r') => {
                return (i, Some(b));
            }
            None => i += 1,
        }
    }
    (bytes.len(), None)
}

fn match_css_url_call(css: &str, start: usize) -> Option<(usize, usize, usize, usize)> {
    let bytes = css.as_bytes();
    if start > 0
        && (bytes[start - 1].is_ascii_alphanumeric()
            || bytes[start - 1] == b'-'
            || bytes[start - 1] == b'_')
    {
        return None;
    }
    let (ident, mut i) = read_css_ident(css, start)?;
    if ident != "url" {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i).copied() != Some(b'(') {
        return None;
    }
    let (call_end, closed) = find_css_paren_end_or_eof(css, i);
    let inner_end = if closed { call_end - 1 } else { call_end };
    Some((i, i + 1, inner_end, call_end))
}

fn strip_css_comments_outside_quotes(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(_) if b == b'\\' && i + 1 < bytes.len() => {
                let first = s[i..].chars().next().unwrap();
                out.push(first);
                i += first.len_utf8();
                if i < bytes.len() {
                    let second = s[i..].chars().next().unwrap();
                    out.push(second);
                    i += second.len_utf8();
                }
            }
            Some(q) if b == q => {
                quote = None;
                out.push(q as char);
                i += 1;
            }
            Some(_) => {
                let ch = s[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
            None if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'*' => {
                i = s[i + 2..]
                    .find("*/")
                    .map(|rel| i + 2 + rel + 2)
                    .unwrap_or(bytes.len());
            }
            None if b == b'"' || b == b'\'' => {
                quote = Some(b);
                out.push(b as char);
                i += 1;
            }
            None => {
                let ch = s[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

fn css_import_has_remote_url(body: &str) -> bool {
    let stripped = strip_css_comments_outside_quotes(body);
    let trimmed = stripped.trim();
    if let Some((_, inner_start, inner_end, _)) = match_css_url_call(trimmed, 0) {
        let inner_stripped = strip_css_comments_outside_quotes(&trimmed[inner_start..inner_end]);
        let arg = strip_matching_css_quotes(inner_stripped.trim());
        return is_remote_url_token(&decode_css_escapes(arg));
    }
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        let q = trimmed.as_bytes()[0];
        let mut i = 1usize;
        let bytes = trimmed.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                return is_remote_url_token(&decode_css_escapes(&trimmed[1..i]));
            }
            i += 1;
        }
        return is_remote_url_token(&decode_css_escapes(&trimmed[1..]));
    }
    false
}

fn is_safe_css_embed_url_value(raw_arg: &str) -> bool {
    let no_comments = strip_css_comments_outside_quotes(raw_arg);
    let unquoted = strip_matching_css_quotes(no_comments.trim());
    let decoded = decode_css_escapes(unquoted);
    let compact: String = decoded
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if compact.is_empty() {
        return true;
    }
    compact.starts_with('#') || compact.starts_with("cid:") || is_safe_data_image_uri(&compact)
}

fn has_unclosed_leading_css_quote(trimmed: &str) -> bool {
    let b = trimmed.as_bytes();
    matches!(b.first(), Some(b'"' | b'\'')) && (b.len() < 2 || b.last() != b.first())
}

fn is_allowed_css_url(raw_arg: &str, mode: CssSanitizeMode) -> bool {
    match mode {
        CssSanitizeMode::RemoteUrlsOnly => {
            let no_comments = strip_css_comments_outside_quotes(raw_arg);
            let trimmed = no_comments.trim();
            if has_unclosed_leading_css_quote(trimmed) {
                return false;
            }
            let unquoted = strip_matching_css_quotes(trimmed);
            !is_remote_url_token(&decode_css_escapes(unquoted))
        }
        CssSanitizeMode::EmbedSafe => is_safe_css_embed_url_value(raw_arg),
    }
}

fn image_set_has_disallowed_string(inner: &str, mode: CssSanitizeMode) -> bool {
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i = inner[i + 2..]
                .find("*/")
                .map(|rel| i + 2 + rel + 2)
                .unwrap_or(bytes.len());
            continue;
        }
        if b == b'"' || b == b'\'' {
            let before = inner[..i].trim_end();
            let in_type = before.to_ascii_lowercase().ends_with("type(");
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if bytes[j] == b {
                    break;
                }
                j += 1;
            }
            let lit = &inner[i + 1..j.min(bytes.len())];
            if !in_type && !is_allowed_css_url(lit, mode) {
                return true;
            }
            i = (j + 1).min(bytes.len());
            continue;
        }
        i += 1;
    }
    false
}

/// 阻断 `<style>` 内容中任何可能触发标签闭合逃逸的 `<`（如经净化拼接出的 `</style>`）。
pub(crate) fn escape_css_for_style_tag(css: &str) -> String {
    if !css.contains('<') {
        return css.to_string();
    }
    css.replace('<', "\\3c ")
}

const MAX_CSS_DEPTH: usize = 32;

pub(crate) fn sanitize_css(css: &str, mode: CssSanitizeMode) -> (String, usize) {
    sanitize_css_with_depth(css, mode, MAX_CSS_DEPTH)
}

fn sanitize_css_with_depth(
    css: &str,
    mode: CssSanitizeMode,
    remaining_depth: usize,
) -> (String, usize) {
    let mut out = String::with_capacity(css.len());
    let mut blocked = 0usize;
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut at_decl_start = true;

    while i < len {
        // 保留 CSS 注释原文，避免注释内的示例触发误报。
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let end = css[i + 2..]
                .find("*/")
                .map(|rel| i + 2 + rel + 2)
                .unwrap_or(len);
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }

        if bytes[i].is_ascii_whitespace() {
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }

        if bytes[i] == b'{' || bytes[i] == b';' || bytes[i] == b'}' {
            out.push(bytes[i] as char);
            at_decl_start = true;
            i += 1;
            continue;
        }

        // 拦截 @import（含 @\69mport / @\import 等 CSS 转义形式）。
        if bytes[i] == b'@' {
            if let Some((kw, after_kw)) = read_css_ident(css, i + 1) {
                if kw == "import"
                    && bytes.get(after_kw).is_some_and(|b| {
                        b.is_ascii_whitespace() || *b == b'"' || *b == b'\'' || *b == b'/'
                    })
                {
                    let (stmt_end, delim) = find_css_decl_or_stmt_end(css, after_kw, true);
                    let consume_to = if delim == Some(b';') {
                        stmt_end + 1
                    } else {
                        stmt_end
                    };
                    let drop_stmt = match mode {
                        CssSanitizeMode::EmbedSafe => true,
                        CssSanitizeMode::RemoteUrlsOnly => {
                            css_import_has_remote_url(&css[after_kw..consume_to])
                        }
                    };
                    if drop_stmt {
                        blocked += 1;
                        i = consume_to;
                        at_decl_start = true;
                        continue;
                    }
                    if !css[after_kw..consume_to].contains('(') {
                        out.push_str(&css[i..consume_to]);
                        i = consume_to;
                        at_decl_start = true;
                        continue;
                    }
                }
            }
        }

        let is_ident_boundary = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric()
                || bytes[i - 1] == b'-'
                || bytes[i - 1] == b'_');
        if is_ident_boundary {
            if let Some((ident, after_ident)) = read_css_ident(css, i) {
                let mut k = after_ident;
                loop {
                    while k < len && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k + 1 < len && bytes[k] == b'/' && bytes[k + 1] == b'*' {
                        k = css[k + 2..]
                            .find("*/")
                            .map(|rel| k + 2 + rel + 2)
                            .unwrap_or(len);
                        continue;
                    }
                    break;
                }

                // EmbedSafe 模式下拦截声明级的 position:fixed / behavior / -moz-binding。
                if mode == CssSanitizeMode::EmbedSafe
                    && at_decl_start
                    && k < len
                    && bytes[k] == b':'
                {
                    let (val_end, delim) = find_css_decl_or_stmt_end(css, k + 1, false);
                    if delim != Some(b'{') {
                        if ident == "behavior" || ident == "-moz-binding" {
                            blocked += 1;
                            i = if delim == Some(b';') {
                                val_end + 1
                            } else {
                                val_end
                            };
                            at_decl_start = true;
                            continue;
                        }
                        if ident == "position" {
                            let val_decoded = strip_css_comments_and_escapes(&css[k + 1..val_end]);
                            let val_norm = val_decoded.trim().to_ascii_lowercase();
                            let val_core = val_norm
                                .strip_suffix("important")
                                .map(|s| s.trim_end().strip_suffix('!').unwrap_or(s).trim_end())
                                .unwrap_or(val_norm.as_str());
                            if val_core == "fixed" {
                                out.push_str("position: static");
                                if delim == Some(b';') {
                                    out.push(';');
                                    i = val_end + 1;
                                } else {
                                    i = val_end;
                                }
                                at_decl_start = true;
                                continue;
                            }
                        }
                    }
                }

                // 拦截 url(...) / expression(...) / image-set(...) / -webkit-image-set(...)。
                if k < len
                    && bytes[k] == b'('
                    && ((ident == "expression" && mode == CssSanitizeMode::EmbedSafe)
                        || ident == "url"
                        || ident == "image-set"
                        || ident == "-webkit-image-set")
                {
                    let (call_end, closed) = find_css_paren_end_or_eof(css, k);
                    let inner_end = if closed { call_end - 1 } else { call_end };
                    if ident == "expression" {
                        out.push_str("none");
                        blocked += 1;
                        i = call_end;
                        at_decl_start = false;
                        continue;
                    }
                    if ident == "url" {
                        let inner = &css[k + 1..inner_end];
                        if is_allowed_css_url(inner, mode) {
                            out.push_str(&css[i..call_end]);
                        } else {
                            out.push_str("none");
                            blocked += 1;
                        }
                        i = call_end;
                        at_decl_start = false;
                        continue;
                    }
                    if ident == "image-set" || ident == "-webkit-image-set" {
                        if remaining_depth == 0 {
                            out.push_str("none");
                            blocked += 1;
                            i = call_end;
                            at_decl_start = false;
                            continue;
                        }
                        let inner = &css[k + 1..inner_end];
                        let (clean_inner, inner_blocked) =
                            sanitize_css_with_depth(inner, mode, remaining_depth - 1);
                        let bad_str = image_set_has_disallowed_string(&clean_inner, mode);
                        if inner_blocked > 0 || bad_str {
                            out.push_str("none");
                            blocked += if inner_blocked > 0 { inner_blocked } else { 1 };
                        } else {
                            out.push_str(&css[i..k + 1]);
                            out.push_str(&clean_inner);
                            if closed {
                                out.push(')');
                            }
                        }
                        i = call_end;
                        at_decl_start = false;
                        continue;
                    }
                }
            }
        }

        at_decl_start = false;
        let ch = css[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, blocked)
}

// ---------------------------------------------------------------------------
// 1. HTML -> 可读纯文本
// ---------------------------------------------------------------------------

/// Convert HTML-only messages into readable plain text while stripping scripts/styles.
pub fn html_to_readable_text(html: &str) -> String {
    fn walk(node: &Handle, out: &mut String, remaining_depth: usize) {
        if remaining_depth == 0 {
            return;
        }
        match &node.data {
            NodeData::Text { contents } => {
                let raw = contents.borrow();
                for ch in raw.chars() {
                    if ch == '\u{00A0}' {
                        out.push(' ');
                    } else {
                        out.push(ch);
                    }
                }
            }
            NodeData::Element { name, .. } => {
                let tag = name.local.as_ref().to_ascii_lowercase();
                if matches!(
                    tag.as_str(),
                    "script"
                        | "style"
                        | "head"
                        | "noscript"
                        | "template"
                        | "svg"
                        | "math"
                        | "iframe"
                        | "object"
                ) {
                    return;
                }
                let is_break_before = matches!(
                    tag.as_str(),
                    "br" | "hr"
                        | "p"
                        | "div"
                        | "tr"
                        | "li"
                        | "blockquote"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                );
                let is_break_after = matches!(
                    tag.as_str(),
                    "p" | "div"
                        | "li"
                        | "tr"
                        | "table"
                        | "blockquote"
                        | "section"
                        | "article"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                );
                if is_break_before && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                for child in node.children.borrow().iter() {
                    walk(child, out, remaining_depth - 1);
                }
                if is_break_after && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            NodeData::Document | NodeData::Doctype { .. } => {
                for child in node.children.borrow().iter() {
                    walk(child, out, remaining_depth - 1);
                }
            }
            NodeData::Comment { .. } | NodeData::ProcessingInstruction { .. } => {}
        }
    }

    let dom = parse_html_document(html);
    let mut raw = String::with_capacity(html.len() / 2);
    walk(&dom.document, &mut raw, MAX_DOM_DEPTH);
    drop_rcdom(dom);

    let mut normalized = String::with_capacity(raw.len());
    let mut empty_run = 0usize;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            empty_run += 1;
            if empty_run <= 1 && !normalized.is_empty() {
                normalized.push('\n');
            }
        } else {
            if !normalized.is_empty() {
                normalized.push('\n');
            }
            normalized.push_str(trimmed);
            empty_run = 0;
        }
    }
    normalized
}

/// Strip redirectors (up to 4 layers) and common tracking query parameters from
/// `http(s)://` URLs while preserving legitimate parameters and URL fragments.
pub fn strip_tracking_params(raw_url: &str) -> String {
    crate::link_clean::clean_link(raw_url)
}

// ---------------------------------------------------------------------------
// 2. 属性与远程资源检测原语
// ---------------------------------------------------------------------------

fn style_prop<'a>(style: &'a str, prop: &str) -> Option<&'a str> {
    for decl in style.split(';') {
        let Some((name, val)) = decl.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(prop) {
            return Some(val.trim());
        }
    }
    None
}

fn css_zero_value(val: &str) -> bool {
    let v = val.trim().trim_end_matches("!important").trim();
    matches!(
        v.to_ascii_lowercase().as_str(),
        "0" | "0px" | "0em" | "0rem" | "0pt" | "0%"
    )
}

pub(crate) fn is_hidden_html_element(attrs: &[Attribute]) -> bool {
    if attrs
        .iter()
        .any(|a| a.name.local.as_ref().eq_ignore_ascii_case("hidden"))
    {
        return true;
    }
    let Some(style) = find_attr(attrs, "style") else {
        return false;
    };
    if let Some(display) = style_prop(style, "display") {
        let v = display.trim().trim_end_matches("!important").trim();
        if v.eq_ignore_ascii_case("none") {
            return true;
        }
    }
    if let Some(vis) = style_prop(style, "visibility") {
        let v = vis.trim().trim_end_matches("!important").trim();
        if v.eq_ignore_ascii_case("hidden") {
            return true;
        }
    }
    style_prop(style, "font-size").is_some_and(css_zero_value)
        && (style_prop(style, "max-height").is_some_and(css_zero_value)
            || style_prop(style, "opacity").is_some_and(css_zero_value))
}

fn srcset_has_remote_url(val: &str) -> bool {
    val.split(',').any(|part| {
        part.split_whitespace()
            .next()
            .is_some_and(is_remote_url_token)
    })
}

fn img_attrs_have_remote_url(attrs: &[Attribute]) -> bool {
    for attr in attrs {
        let name = attr_name_str(attr).to_ascii_lowercase();
        let val = attr.value.as_ref();
        match name.as_str() {
            "src" | "data-src" | "data-original" | "lowsrc" | "dynsrc" | "background"
                if is_remote_url_token(val) =>
            {
                return true;
            }
            "srcset" if srcset_has_remote_url(val) => return true,
            "style" if sanitize_css(val, CssSanitizeMode::RemoteUrlsOnly).1 > 0 => return true,
            _ => {}
        }
    }
    false
}

fn source_attrs_have_remote_url(attrs: &[Attribute]) -> bool {
    for attr in attrs {
        let name = attr_name_str(attr).to_ascii_lowercase();
        let val = attr.value.as_ref();
        match name.as_str() {
            "src" | "data-src" if is_remote_url_token(val) => return true,
            "srcset" if srcset_has_remote_url(val) => return true,
            _ => {}
        }
    }
    false
}

fn link_attrs_have_remote_url(attrs: &[Attribute]) -> bool {
    for attr in attrs {
        let name = attr_name_str(attr).to_ascii_lowercase();
        let val = attr.value.as_ref();
        match name.as_str() {
            "href" if is_remote_url_token(val) => return true,
            "imagesrcset" if srcset_has_remote_url(val) => return true,
            _ => {}
        }
    }
    false
}

fn input_image_attrs_have_remote_url(attrs: &[Attribute]) -> bool {
    let is_image_type =
        find_attr(attrs, "type").is_some_and(|val| val.trim().eq_ignore_ascii_case("image"));
    if !is_image_type {
        return false;
    }
    attrs.iter().any(|attr| {
        let name = attr_name_str(attr).to_ascii_lowercase();
        matches!(
            name.as_str(),
            "src" | "data-src" | "data-original" | "lowsrc"
        ) && is_remote_url_token(attr.value.as_ref())
    })
}

fn svg_image_attrs_have_remote_url(attrs: &[Attribute]) -> bool {
    for attr in attrs {
        let name = attr_name_str(attr).to_ascii_lowercase();
        let val = attr.value.as_ref();
        match name.as_str() {
            "href" | "xlink:href" | "src" | "data-src" if is_remote_url_token(val) => return true,
            "style" if sanitize_css(val, CssSanitizeMode::RemoteUrlsOnly).1 > 0 => return true,
            _ => {}
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 3. 原生阅读器显示净化（基于 html5ever DOM）
// ---------------------------------------------------------------------------

fn has_bold_font_weight(style: &str) -> bool {
    let Some(val) = style_prop(style, "font-weight") else {
        return false;
    };
    let v = val.trim().trim_end_matches("!important").trim();
    if v.eq_ignore_ascii_case("bold") || v.eq_ignore_ascii_case("bolder") {
        return true;
    }
    v.parse::<u32>().is_ok_and(|n| n >= 600)
}

fn large_font_heading(style: &str) -> Option<&'static str> {
    let val = style_prop(style, "font-size")?;
    let v = val.trim().trim_end_matches("!important").trim();
    let lower = v.to_ascii_lowercase();
    let px = if let Some(num) = lower.strip_suffix("px") {
        num.trim().parse::<f32>().ok()?
    } else {
        lower.strip_suffix("pt")?.trim().parse::<f32>().ok()? * 1.333
    };
    if px >= 20.0 {
        Some("h3")
    } else if px >= 17.0 {
        Some("h4")
    } else {
        None
    }
}

fn is_layout_table_node(table_node: &Handle) -> bool {
    if let NodeData::Element { attrs, .. } = &table_node.data {
        if let Some(role) = find_attr(&attrs.borrow(), "role") {
            let role_l = role.trim().to_ascii_lowercase();
            if role_l == "presentation" || role_l == "none" {
                return true;
            }
        }
    }

    fn inspect_table_contents(
        node: &Handle,
        has_nested: &mut bool,
        max_cols: &mut usize,
        remaining_depth: usize,
    ) {
        if remaining_depth == 0 || *has_nested {
            return;
        }
        for child in node.children.borrow().iter() {
            let NodeData::Element { name, .. } = &child.data else {
                continue;
            };
            let tag = name.local.as_ref().to_ascii_lowercase();
            match tag.as_str() {
                "table" => {
                    *has_nested = true;
                    return;
                }
                "tr" => {
                    let mut row_cols = 0usize;
                    for cell in child.children.borrow().iter() {
                        if let NodeData::Element { name: c_name, .. } = &cell.data {
                            let c_tag = c_name.local.as_ref().to_ascii_lowercase();
                            if c_tag == "td" || c_tag == "th" {
                                row_cols += 1;
                            }
                        }
                    }
                    *max_cols = (*max_cols).max(row_cols);
                }
                "thead" | "tbody" | "tfoot" => {
                    inspect_table_contents(child, has_nested, max_cols, remaining_depth - 1);
                }
                _ => {}
            }
        }
    }

    let mut has_nested = false;
    let mut max_cols = 0usize;
    inspect_table_contents(table_node, &mut has_nested, &mut max_cols, 32);
    has_nested || max_cols <= 1
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TableDisplayMode {
    None,
    Layout,
    Data,
}

fn count_blocked_links_in_subtree(node: &Handle, blocked: &mut usize, remaining_depth: usize) {
    if remaining_depth == 0 {
        return;
    }
    if let NodeData::Element { name, attrs, .. } = &node.data {
        if name.local.as_ref().eq_ignore_ascii_case("link")
            && link_attrs_have_remote_url(&attrs.borrow())
        {
            *blocked += 1;
        }
    }
    for child in node.children.borrow().iter() {
        count_blocked_links_in_subtree(child, blocked, remaining_depth - 1);
    }
}

fn count_blocked_svg_images_in_subtree(node: &Handle, blocked: &mut usize, remaining_depth: usize) {
    if remaining_depth == 0 {
        return;
    }
    if let NodeData::Element { name, attrs, .. } = &node.data {
        let tag = name.local.as_ref().to_ascii_lowercase();
        if matches!(tag.as_str(), "image" | "feimage")
            && svg_image_attrs_have_remote_url(&attrs.borrow())
        {
            *blocked += 1;
        }
    }
    for child in node.children.borrow().iter() {
        count_blocked_svg_images_in_subtree(child, blocked, remaining_depth - 1);
    }
}

fn count_blocked_attr_urls(attrs: &[Attribute], blocked: &mut usize) {
    for attr in attrs {
        let name_lower = attr_name_str(attr).to_ascii_lowercase();
        let val = attr.value.as_ref();
        if name_lower == "background" && is_remote_url_token(val) {
            *blocked += 1;
        } else if name_lower == "style" {
            *blocked += sanitize_css(val, CssSanitizeMode::RemoteUrlsOnly).1;
        }
    }
}

fn is_safe_display_attr_uri(attr_name_lower: &str, raw: &str) -> bool {
    let norm = normalized_uri_for_scheme_check(raw, true);
    if norm.is_empty() {
        return true;
    }
    if matches!(attr_name_lower, "href" | "xlink:href") {
        norm.starts_with("http://")
            || norm.starts_with("https://")
            || norm.starts_with("mailto:")
            || norm.starts_with("tel:")
            || norm.starts_with('#')
    } else {
        norm.starts_with("http://")
            || norm.starts_with("https://")
            || norm.starts_with("cid:")
            || is_safe_data_image_uri(&norm)
    }
}

fn is_safe_display_srcset(val: &str) -> bool {
    let mut rest = val;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            return true;
        }
        let is_data = rest.len() >= 5 && rest[..5].eq_ignore_ascii_case("data:");
        let url_end = if is_data {
            rest.find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(rest.len())
        } else {
            rest.find(|c: char| c.is_ascii_whitespace() || c == ',')
                .unwrap_or(rest.len())
        };
        let url = &rest[..url_end];
        if !is_safe_display_attr_uri("src", url) {
            return false;
        }
        rest = &rest[url_end..];
        if let Some(comma) = rest.find(',') {
            rest = &rest[comma + 1..];
        } else {
            return true;
        }
    }
}

fn write_display_attrs(
    out: &mut String,
    tag_lower: &str,
    attrs: &[Attribute],
    block_remote_images: bool,
    clean_links: bool,
    blocked: &mut usize,
) {
    let is_video = tag_lower == "video";
    for attr in attrs {
        let name = attr_name_str(attr);
        let name_lower = name.to_ascii_lowercase();
        if is_event_handler_attr(&name_lower) || name_lower == "srcdoc" {
            continue;
        }
        let val = attr.value.as_ref();
        if block_remote_images {
            if name_lower == "background" && is_remote_url_token(val) {
                *blocked += 1;
                continue;
            }
            if is_video
                && matches!(name_lower.as_str(), "poster" | "src" | "data-src")
                && is_remote_url_token(val)
            {
                *blocked += 1;
                continue;
            }
        }
        if name_lower == "style" {
            if has_dangerous_inline_css(val) {
                continue;
            }
            if block_remote_images {
                let (clean_css, n) = sanitize_css(val, CssSanitizeMode::RemoteUrlsOnly);
                *blocked += n;
                let _ = write!(out, " style=\"{}\"", escape_html_attr(&clean_css));
                continue;
            }
            let _ = write!(out, " style=\"{}\"", escape_html_attr(val));
            continue;
        }
        if matches!(
            name_lower.as_str(),
            "href"
                | "xlink:href"
                | "src"
                | "action"
                | "formaction"
                | "poster"
                | "background"
                | "data-src"
                | "data-original"
                | "lowsrc"
                | "dynsrc"
        ) && !is_safe_display_attr_uri(&name_lower, val)
        {
            continue;
        }
        if name_lower == "srcset" && !is_safe_display_srcset(val) {
            continue;
        }
        let cleaned_val;
        let final_val = if clean_links && tag_lower == "a" && name_lower == "href" {
            cleaned_val = strip_tracking_params(val);
            cleaned_val.as_str()
        } else {
            val
        };
        let _ = write!(out, " {}=\"{}\"", name, escape_html_attr(final_val));
    }
}

/// Sanitize HTML email bodies for safe native display:
/// strips `<script>`, `<style>`, `<head>`, `<iframe>`, `<object>`, `<link>`, HTML comments,
/// and elements hidden via `hidden` / `display: none` / `visibility: hidden`,
/// optionally removes remote images (`<img>`, `<source>`, `<input type="image">`, SVG `<image>`/`<feImage>`),
/// unwraps layout tables for GPUI display, and optionally strips tracking parameters from `<a href="...">`.
/// Returns `(sanitized_html, blocked_remote_image_count)`.
pub fn sanitize_html_for_display_with_options(
    html: &str,
    block_remote_images: bool,
    clean_links: bool,
) -> (String, usize) {
    struct Ctx {
        block_remote_images: bool,
        clean_links: bool,
        table_mode: TableDisplayMode,
        in_data_cell: bool,
    }

    fn walk(
        node: &Handle,
        out: &mut String,
        blocked: &mut usize,
        ctx: Ctx,
        data_cell_has_content: &mut bool,
        remaining_depth: usize,
    ) {
        if remaining_depth == 0 {
            return;
        }
        match &node.data {
            NodeData::Document | NodeData::Doctype { .. } => {
                for child in node.children.borrow().iter() {
                    walk(
                        child,
                        out,
                        blocked,
                        Ctx { ..ctx },
                        data_cell_has_content,
                        remaining_depth - 1,
                    );
                }
            }
            NodeData::Text { contents } => {
                let text = contents.borrow();
                if ctx.in_data_cell && !text.trim().is_empty() {
                    *data_cell_has_content = true;
                }
                out.push_str(&escape_html_text(&text));
            }
            NodeData::Comment { .. } | NodeData::ProcessingInstruction { .. } => {}
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.as_ref().to_ascii_lowercase();
                let attrs_ref = attrs.borrow();

                if tag == "head" {
                    if ctx.block_remote_images {
                        count_blocked_links_in_subtree(node, blocked, remaining_depth - 1);
                    }
                    return;
                }
                if tag == "svg" {
                    if ctx.block_remote_images {
                        count_blocked_svg_images_in_subtree(node, blocked, remaining_depth - 1);
                    }
                    return;
                }
                if matches!(
                    tag.as_str(),
                    "script"
                        | "style"
                        | "iframe"
                        | "object"
                        | "embed"
                        | "noscript"
                        | "template"
                        | "form"
                        | "meta"
                        | "base"
                        | "math"
                ) {
                    return;
                }
                if tag == "link" {
                    if ctx.block_remote_images && link_attrs_have_remote_url(&attrs_ref) {
                        *blocked += 1;
                    }
                    return;
                }
                if is_hidden_html_element(&attrs_ref) {
                    return;
                }
                if ctx.block_remote_images {
                    let blocked_img = match tag.as_str() {
                        "img" => img_attrs_have_remote_url(&attrs_ref),
                        "source" => source_attrs_have_remote_url(&attrs_ref),
                        "input" => input_image_attrs_have_remote_url(&attrs_ref),
                        "image" | "feimage" => svg_image_attrs_have_remote_url(&attrs_ref),
                        _ => false,
                    };
                    if blocked_img {
                        *blocked += 1;
                        return;
                    }
                }

                if matches!(tag.as_str(), "html" | "body") {
                    for child in node.children.borrow().iter() {
                        walk(
                            child,
                            out,
                            blocked,
                            Ctx { ..ctx },
                            data_cell_has_content,
                            remaining_depth - 1,
                        );
                    }
                    return;
                }

                if tag == "center" {
                    out.push_str("<div>");
                    for child in node.children.borrow().iter() {
                        walk(
                            child,
                            out,
                            blocked,
                            Ctx { ..ctx },
                            data_cell_has_content,
                            remaining_depth - 1,
                        );
                    }
                    out.push_str("</div>");
                    return;
                }

                if tag == "table" {
                    if is_layout_table_node(node) {
                        if ctx.block_remote_images {
                            count_blocked_attr_urls(&attrs_ref, blocked);
                        }
                        let bold = find_attr(&attrs_ref, "style").is_some_and(has_bold_font_weight);
                        out.push_str("<div>");
                        if bold {
                            out.push_str("<b>");
                        }
                        for child in node.children.borrow().iter() {
                            walk(
                                child,
                                out,
                                blocked,
                                Ctx {
                                    table_mode: TableDisplayMode::Layout,
                                    in_data_cell: false,
                                    ..ctx
                                },
                                &mut false,
                                remaining_depth - 1,
                            );
                        }
                        if bold {
                            out.push_str("</b>");
                        }
                        out.push_str("</div>");
                    } else {
                        out.push_str("<table");
                        write_display_attrs(
                            out,
                            "table",
                            &attrs_ref,
                            ctx.block_remote_images,
                            ctx.clean_links,
                            blocked,
                        );
                        out.push('>');
                        for child in node.children.borrow().iter() {
                            walk(
                                child,
                                out,
                                blocked,
                                Ctx {
                                    table_mode: TableDisplayMode::Data,
                                    in_data_cell: false,
                                    ..ctx
                                },
                                &mut false,
                                remaining_depth - 1,
                            );
                        }
                        out.push_str("</table>");
                    }
                    return;
                }

                match ctx.table_mode {
                    TableDisplayMode::Layout => match tag.as_str() {
                        "tr" | "td" | "th" => {
                            if ctx.block_remote_images {
                                count_blocked_attr_urls(&attrs_ref, blocked);
                            }
                            let bold =
                                find_attr(&attrs_ref, "style").is_some_and(has_bold_font_weight);
                            out.push_str("<div>");
                            if bold {
                                out.push_str("<b>");
                            }
                            for child in node.children.borrow().iter() {
                                walk(
                                    child,
                                    out,
                                    blocked,
                                    Ctx { ..ctx },
                                    data_cell_has_content,
                                    remaining_depth - 1,
                                );
                            }
                            if bold {
                                out.push_str("</b>");
                            }
                            out.push_str("</div>");
                            return;
                        }
                        "thead" | "tbody" | "tfoot" => {
                            for child in node.children.borrow().iter() {
                                walk(
                                    child,
                                    out,
                                    blocked,
                                    Ctx { ..ctx },
                                    data_cell_has_content,
                                    remaining_depth - 1,
                                );
                            }
                            return;
                        }
                        _ => {}
                    },
                    TableDisplayMode::Data => match tag.as_str() {
                        "tbody" if attrs_ref.is_empty() => {
                            for child in node.children.borrow().iter() {
                                walk(
                                    child,
                                    out,
                                    blocked,
                                    Ctx { ..ctx },
                                    data_cell_has_content,
                                    remaining_depth - 1,
                                );
                            }
                            return;
                        }
                        "td" | "th" => {
                            out.push('<');
                            out.push_str(&tag);
                            write_display_attrs(
                                out,
                                &tag,
                                &attrs_ref,
                                ctx.block_remote_images,
                                ctx.clean_links,
                                blocked,
                            );
                            out.push('>');
                            let mut cell_has_content = false;
                            for child in node.children.borrow().iter() {
                                walk(
                                    child,
                                    out,
                                    blocked,
                                    Ctx {
                                        in_data_cell: true,
                                        ..ctx
                                    },
                                    &mut cell_has_content,
                                    remaining_depth - 1,
                                );
                            }
                            out.push_str("</");
                            out.push_str(&tag);
                            out.push('>');
                            return;
                        }
                        "div" | "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                            if ctx.in_data_cell =>
                        {
                            if ctx.block_remote_images {
                                count_blocked_attr_urls(&attrs_ref, blocked);
                            }
                            let bold = tag.starts_with('h')
                                || find_attr(&attrs_ref, "style").is_some_and(has_bold_font_weight);
                            if bold {
                                out.push_str("<b>");
                            }
                            for child in node.children.borrow().iter() {
                                walk(
                                    child,
                                    out,
                                    blocked,
                                    Ctx { ..ctx },
                                    data_cell_has_content,
                                    remaining_depth - 1,
                                );
                            }
                            if bold {
                                out.push_str("</b>");
                            }
                            if *data_cell_has_content {
                                out.push_str("<br>");
                                *data_cell_has_content = false;
                            }
                            return;
                        }
                        _ => {}
                    },
                    TableDisplayMode::None => {}
                }

                let style = find_attr(&attrs_ref, "style");
                let heading = if !ctx.in_data_cell && matches!(tag.as_str(), "div" | "p") {
                    style.and_then(large_font_heading)
                } else {
                    None
                };
                if let Some(h) = heading {
                    if ctx.block_remote_images {
                        count_blocked_attr_urls(&attrs_ref, blocked);
                    }
                    let _ = write!(out, "<{h}>");
                    for child in node.children.borrow().iter() {
                        walk(
                            child,
                            out,
                            blocked,
                            Ctx { ..ctx },
                            data_cell_has_content,
                            remaining_depth - 1,
                        );
                    }
                    let _ = write!(out, "</{h}>");
                    return;
                }

                let already_bold = matches!(
                    tag.as_str(),
                    "b" | "strong" | "th" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                );
                let bold = !already_bold && style.is_some_and(has_bold_font_weight);
                out.push('<');
                out.push_str(&tag);
                write_display_attrs(
                    out,
                    &tag,
                    &attrs_ref,
                    ctx.block_remote_images,
                    ctx.clean_links,
                    blocked,
                );
                out.push('>');
                if !is_void_html_tag(&tag) {
                    if bold {
                        out.push_str("<b>");
                    }
                    for child in node.children.borrow().iter() {
                        walk(
                            child,
                            out,
                            blocked,
                            Ctx { ..ctx },
                            data_cell_has_content,
                            remaining_depth - 1,
                        );
                    }
                    if bold {
                        out.push_str("</b>");
                    }
                    out.push_str("</");
                    out.push_str(&tag);
                    out.push('>');
                }
            }
        }
    }

    let dom = parse_html_document(html);
    let mut out = String::with_capacity(html.len());
    let mut blocked = 0usize;
    let mut cell_content = false;
    walk(
        &dom.document,
        &mut out,
        &mut blocked,
        Ctx {
            block_remote_images,
            clean_links,
            table_mode: TableDisplayMode::None,
            in_data_cell: false,
        },
        &mut cell_content,
        MAX_DOM_DEPTH,
    );
    drop_rcdom(dom);
    (out, blocked)
}

/// Sanitize HTML email bodies for safe native display (legacy default without link cleaning).
pub fn sanitize_html_for_display(html: &str, block_remote_images: bool) -> (String, usize) {
    sanitize_html_for_display_with_options(html, block_remote_images, false)
}

// ---------------------------------------------------------------------------
// 4. WebView2 沙箱远程图片/CSS 剥离（基于 html5ever DOM）
// ---------------------------------------------------------------------------

fn has_unclosed_trailing_comment(html: &str) -> bool {
    let Some(last_open) = html.rfind("<!--") else {
        return false;
    };
    !html[last_open + 4..].contains("-->")
}

/// Strip remote `<img>`, `<source srcset>`, `<svg><image>`, remote `background` attributes,
/// remote CSS `url(...)` / `@import` inside `style`/`<style>`, and `<script>` blocks from HTML
/// while preserving `<head>`, safe `<style>`, `<table>`, safe inline styles, and `data:`/`cid:`
/// images for sandboxed WebView2 thread rendering.
pub fn strip_remote_images_for_webview(html: &str) -> (String, usize) {
    struct WalkCfg<'a> {
        emit_doctype: bool,
        doctype_kw: &'a str,
        unclosed_trailing_comment: bool,
    }

    fn walk(
        node: &Handle,
        out: &mut String,
        blocked: &mut usize,
        cfg: &WalkCfg<'_>,
        remaining_depth: usize,
        is_tail: bool,
    ) {
        if remaining_depth == 0 {
            return;
        }
        match &node.data {
            NodeData::Document => {
                let children = node.children.borrow();
                let len = children.len();
                for (idx, child) in children.iter().enumerate() {
                    walk(
                        child,
                        out,
                        blocked,
                        cfg,
                        remaining_depth - 1,
                        is_tail && idx + 1 == len,
                    );
                }
            }
            NodeData::Doctype { name, .. } => {
                if cfg.emit_doctype && !name.is_empty() {
                    let _ = write!(out, "<!{} {}>", cfg.doctype_kw, name.as_ref());
                }
            }
            NodeData::Text { contents } => {
                out.push_str(&escape_html_text(&contents.borrow()));
            }
            NodeData::Comment { contents } => {
                let raw = contents.as_ref();
                if is_tail && cfg.unclosed_trailing_comment && !raw.contains("-->") {
                    let _ = write!(out, "<!--{raw}");
                } else {
                    let safe_comment = raw.replace("-->", "--&gt;").replace("--!>", "--!&gt;");
                    let _ = write!(out, "<!--{safe_comment}-->");
                }
            }
            NodeData::ProcessingInstruction { .. } => {}
            NodeData::Element { name, attrs, .. } => {
                let tag_local = name.local.as_ref();
                let tag_lower = tag_local.to_ascii_lowercase();
                let attrs_ref = attrs.borrow();

                if tag_lower == "script" {
                    return;
                }
                if tag_lower == "noscript" {
                    let mut discarded = String::new();
                    for child in node.children.borrow().iter() {
                        walk(
                            child,
                            &mut discarded,
                            blocked,
                            cfg,
                            remaining_depth - 1,
                            false,
                        );
                    }
                    return;
                }
                if tag_lower == "meta"
                    && find_attr(&attrs_ref, "http-equiv")
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"))
                {
                    return;
                }
                if tag_lower == "link" {
                    if link_attrs_have_remote_url(&attrs_ref) {
                        *blocked += 1;
                    }
                    return;
                }
                let drop_remote = match tag_lower.as_str() {
                    "img" => img_attrs_have_remote_url(&attrs_ref),
                    "input" => input_image_attrs_have_remote_url(&attrs_ref),
                    "source" => source_attrs_have_remote_url(&attrs_ref),
                    "image" | "feimage" => svg_image_attrs_have_remote_url(&attrs_ref),
                    _ => false,
                };
                if drop_remote {
                    *blocked += 1;
                    return;
                }

                if tag_lower == "style" {
                    // 非 HTML 命名空间（例如 <svg><style>）会触发实体解码并改变 rawtext 语义，直接剥离防止逃逸。
                    if name.ns.as_ref() != HTML_NS {
                        return;
                    }
                    out.push_str("<style");
                    for attr in attrs_ref.iter() {
                        let attr_name = attr_name_str(attr);
                        let attr_lower = attr_name.to_ascii_lowercase();
                        if is_event_handler_attr(&attr_lower) {
                            continue;
                        }
                        let _ = write!(
                            out,
                            " {}=\"{}\"",
                            attr_name,
                            escape_html_attr(attr.value.as_ref())
                        );
                    }
                    out.push('>');
                    let raw_css = collect_text_content(node);
                    let (clean_css, css_blocked) =
                        sanitize_css(&raw_css, CssSanitizeMode::RemoteUrlsOnly);
                    *blocked += css_blocked;
                    out.push_str(&escape_css_for_style_tag(&clean_css));
                    out.push_str("</style>");
                    return;
                }

                let is_video = tag_lower == "video";
                out.push('<');
                out.push_str(tag_local);
                for attr in attrs_ref.iter() {
                    let attr_name = attr_name_str(attr);
                    let attr_lower = attr_name.to_ascii_lowercase();
                    let val = attr.value.as_ref();
                    if attr_lower == "background" && is_remote_url_token(val) {
                        *blocked += 1;
                        continue;
                    }
                    if is_video
                        && matches!(attr_lower.as_str(), "poster" | "src" | "data-src")
                        && is_remote_url_token(val)
                    {
                        *blocked += 1;
                        continue;
                    }
                    if attr_lower == "style" {
                        let (clean_css, n) = sanitize_css(val, CssSanitizeMode::RemoteUrlsOnly);
                        *blocked += n;
                        let _ = write!(out, " style=\"{}\"", escape_html_attr(&clean_css));
                        continue;
                    }
                    let _ = write!(out, " {}=\"{}\"", attr_name, escape_html_attr(val));
                }

                let is_svg = name.ns.as_ref() == SVG_NS;
                let children = node.children.borrow();
                if is_svg && children.is_empty() {
                    out.push_str(" />");
                    return;
                }
                out.push('>');
                if !is_void_html_tag(&tag_lower) {
                    let len = children.len();
                    for (idx, child) in children.iter().enumerate() {
                        walk(
                            child,
                            out,
                            blocked,
                            cfg,
                            remaining_depth - 1,
                            is_tail && idx + 1 == len,
                        );
                    }
                    out.push_str("</");
                    out.push_str(tag_local);
                    out.push('>');
                }
            }
        }
    }

    let is_full_doc = contains_document_shell(html);
    let doctype_kw = if html.contains("<!doctype") {
        "doctype"
    } else {
        "DOCTYPE"
    };
    let unclosed_trailing_comment = has_unclosed_trailing_comment(html);
    let mut out = String::with_capacity(html.len());
    let mut blocked = 0usize;
    if is_full_doc {
        let dom = parse_html_document(html);
        let cfg = WalkCfg {
            emit_doctype: true,
            doctype_kw,
            unclosed_trailing_comment,
        };
        walk(
            &dom.document,
            &mut out,
            &mut blocked,
            &cfg,
            MAX_DOM_DEPTH,
            true,
        );
        drop_rcdom(dom);
    } else {
        let dom = parse_html_fragment(html);
        let cfg = WalkCfg {
            emit_doctype: false,
            doctype_kw,
            unclosed_trailing_comment,
        };
        let children = fragment_root_children(&dom);
        let len = children.len();
        for (idx, child) in children.iter().enumerate() {
            walk(
                child,
                &mut out,
                &mut blocked,
                &cfg,
                MAX_DOM_DEPTH,
                idx + 1 == len,
            );
        }
        drop(children);
        drop_rcdom(dom);
    }
    (out, blocked)
}

/// Convert plain text into escaped HTML paragraphs so it can be rendered in a
/// selectable rich-text view without accidental Markdown interpretation.
pub fn plain_text_to_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    for para in text.split("\n\n") {
        out.push_str("<p>");
        let mut first_line = true;
        for line in para.lines() {
            if !first_line {
                out.push_str("<br>");
            }
            first_line = false;
            for ch in line.chars() {
                match ch {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    _ => out.push(ch),
                }
            }
        }
        out.push_str("</p>");
    }
    if out.is_empty() {
        "<p></p>".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_stripping_preserves_readable_lines() {
        let html = "<html><head><style>body{color:red}</style></head><body><p>你好，世界</p><p>第二行 &amp; 测试</p></body></html>";
        let text = html_to_readable_text(html);
        assert!(text.contains("你好，世界"));
        assert!(text.contains("第二行 & 测试"));
        assert!(!text.contains("color:red"));
    }

    #[test]
    fn html_stripping_separates_adjacent_blocks_and_table_rows() {
        let html = "<div>You authored the thread.</div><p>Message ID: &lt;abc@github.com&gt;</p>";
        let text = html_to_readable_text(html);
        assert_eq!(
            text,
            "You authored the thread.\nMessage ID: <abc@github.com>"
        );
    }

    #[test]
    fn sanitize_html_blocks_remote_images_and_scripts() {
        let raw = "<html><head><style>x{}</style></head><body><script>alert(1)</script><p>正文</p><img src=\"https://tracker.example/p.png\"></body></html>";
        let (clean, blocked) = sanitize_html_for_display(raw, true);
        assert_eq!(blocked, 1);
        assert!(clean.contains("<p>正文</p>"));
        assert!(!clean.contains("alert(1)"));
        assert!(!clean.contains("tracker.example"));

        let (allowed, blocked2) = sanitize_html_for_display(raw, false);
        assert_eq!(blocked2, 0);
        assert!(allowed.contains("tracker.example"));
    }

    #[test]
    fn plain_text_to_html_escapes_special_chars() {
        assert_eq!(
            plain_text_to_html("a < b & c\nline2"),
            "<p>a &lt; b &amp; c<br>line2</p>"
        );
    }

    #[test]
    fn strip_tracking_params_keeps_legit_params_and_cleans_html_links() {
        assert_eq!(
            strip_tracking_params(
                "https://example.com/post?id=42&utm_source=mail&fbclid=xyz#section"
            ),
            "https://example.com/post?id=42#section"
        );
        assert_eq!(
            strip_tracking_params("https://example.com/post?gclid=123&utm_medium=email"),
            "https://example.com/post"
        );
        assert_eq!(
            strip_tracking_params("mailto:alice@example.com"),
            "mailto:alice@example.com"
        );

        let raw = r#"<p><a href="https://example.com/doc?page=2&utm_campaign=spring&msclkid=9">Link</a></p>"#;
        let (cleaned, _) = sanitize_html_for_display_with_options(raw, true, true);
        assert!(cleaned.contains("https://example.com/doc?page=2\""));
        assert!(!cleaned.contains("utm_campaign"));
        assert!(!cleaned.contains("msclkid"));
    }

    #[test]
    fn unwraps_layout_tables_and_preserves_data_table_cell_breaks() {
        let raw = r#"<table role="presentation"><tbody><tr><td><h3>Title</h3><center>Sub</center><table><tr><th>Status</th><th>Job</th></tr><tr><td>Fail</td><td><div>Build</div><div>1m</div></td></tr></table></td></tr></tbody></table>"#;
        let (cleaned, _) = sanitize_html_for_display_with_options(raw, false, false);
        assert!(cleaned.contains("<h3>Title</h3>"));
        assert!(cleaned.contains("<div>Sub</div>"));
        assert!(cleaned.contains("<table><tr><th>Status</th><th>Job</th></tr>"));
        assert!(cleaned.contains("<td>Build<br>1m<br></td>"));
    }

    #[test]
    fn maps_inline_font_weight_and_large_font_size() {
        let raw = r#"<div style="font-size: 20px; font-weight: 600;">Heading</div><p style="font-size: 18px;">Subhead</p><span style="font-weight: bold;">Bold</span><table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td><div style="font-weight: 700;">Build</div><div>1m</div></td></tr></table>"#;
        let (cleaned, _) = sanitize_html_for_display_with_options(raw, false, false);
        assert!(cleaned.contains("<h3>Heading</h3>"), "got: {cleaned}");
        assert!(cleaned.contains("<h4>Subhead</h4>"), "got: {cleaned}");
        assert!(
            cleaned.contains(r#"<span style="font-weight: bold;"><b>Bold</b></span>"#),
            "got: {cleaned}"
        );
        assert!(
            cleaned.contains("<td><b>Build</b><br>1m<br></td>"),
            "got: {cleaned}"
        );
    }

    #[test]
    fn sanitize_html_strips_hidden_preheader_elements() {
        let raw = r#"<div style="display:none;max-height:0px;overflow:hidden;"><span>Hidden preheader</span></div><div style="visibility: hidden !important;">Also hidden</div><p hidden>Attr hidden</p><div style="font-size:0;opacity:0;">Zero hidden</div><p style="display:block;">Visible body</p>"#;
        let (clean, _) = sanitize_html_for_display_with_options(raw, false, false);
        assert!(!clean.contains("Hidden preheader"), "got: {clean}");
        assert!(!clean.contains("Also hidden"), "got: {clean}");
        assert!(!clean.contains("Attr hidden"), "got: {clean}");
        assert!(!clean.contains("Zero hidden"), "got: {clean}");
        assert!(clean.contains("Visible body"), "got: {clean}");
    }

    #[test]
    fn sanitize_html_recovers_from_unclosed_hidden_tags_at_boundaries() {
        let raw = concat!(
            r#"<table><tr><td><div style="display:none">Preheader<span>unclosed</td><td><p>Cell body</p></td></tr></table>"#,
            r#"<p style="display:none">Hidden p<p>Next p</p>"#,
            r#"<div style="display:none"><span>unclosed inner</div><p>After outer div</p>"#,
        );
        let (clean, _) = sanitize_html_for_display_with_options(raw, false, false);
        assert!(!clean.contains("Preheader"), "got: {clean}");
        assert!(!clean.contains("unclosed"), "got: {clean}");
        assert!(!clean.contains("Hidden p"), "got: {clean}");
        assert!(clean.contains("Cell body"), "got: {clean}");
        assert!(clean.contains("<p>Next p</p>"), "got: {clean}");
        assert!(clean.contains("<p>After outer div</p>"), "got: {clean}");
    }

    #[test]
    fn strip_remote_images_for_webview_preserves_styles_tables_and_inline_images() {
        let raw = concat!(
            "<html><head><style>.card { color: red; } /* <img src=\"https://fake\"> */</style></head>",
            "<body><!-- <img src=\"https://comment.example/a.png\"> -->",
            "<script>alert(1)</script>",
            "<table width=\"600\"><tr><td>",
            "<img alt=\"1 > 0\" SRC=\"HTTPS://tracker.example/pixel.png\" />",
            "<img srcset=\"data:image/png;base64,AAA 1x, https://cdn.example/b.png 2x\">",
            "<img alt=\"https://safe-alt.example\" src=\"data:image/png;base64,BBB\">",
            "<img src=\"cid:logo@example.com\">",
            "<p style=\"color: blue\">正文</p>",
            "</td></tr></table></body></html>"
        );
        let (stripped, blocked) = strip_remote_images_for_webview(raw);
        assert_eq!(blocked, 2, "stripped: {stripped}");
        assert!(stripped.contains("<style>.card { color: red; }"));
        assert!(stripped.contains("<table width=\"600\">"));
        assert!(stripped.contains("<p style=\"color: blue\">正文</p>"));
        assert!(stripped.contains("src=\"data:image/png;base64,BBB\""));
        assert!(stripped.contains("src=\"cid:logo@example.com\""));
        assert!(!stripped.contains("tracker.example"));
        assert!(!stripped.contains("cdn.example/b.png"));
        assert!(!stripped.contains("<script>"));
    }

    #[test]
    fn strip_remote_images_blocks_entities_css_background_source_and_svg_image() {
        let raw = concat!(
            "<html><head><style>",
            ".bg { background-image: url(\"https://tracker.example/style.png\"); }",
            "/* url(https://comment.example/ignored.png) */",
            ".safe { background-image: url(data:image/png;base64,AAA); }",
            "</style></head><body>",
            "<img src=\"&#104;&#116;&#116;&#112;&#115;&#58;//tracker.example/ent.png\">",
            "<img src=\"ht&#9;tp://tracker.example/tab.png\">",
            "<div style=\"background-image: url(&#x68;ttps://tracker.example/inline.png); color: red\">hi</div>",
            "<table background=\"https://tracker.example/tbl.png\"><tr><td background=\"//tracker.example/td.png\">ok</td></tr></table>",
            "<picture><source srcset=\"https://tracker.example/hi.webp 2x\"><img src=\"cid:logo@example.com\"></picture>",
            "<svg><image href=\"https://tracker.example/svg.png\" /><image xlink:href=\"data:image/png;base64,BBB\" /></svg>",
            "</body></html>"
        );
        let (stripped, blocked) = super::strip_remote_images_for_webview(raw);
        assert_eq!(blocked, 8, "stripped: {stripped}");
        assert!(
            !stripped.contains("tracker.example"),
            "stripped: {stripped}"
        );
        assert!(stripped.contains("url(data:image/png;base64,AAA)"));
        assert!(stripped.contains("/* url(https://comment.example/ignored.png) */"));
        assert!(stripped.contains("color: red"));
        assert!(stripped.contains("src=\"cid:logo@example.com\""));
        assert!(stripped.contains("xlink:href=\"data:image/png;base64,BBB\""));
        assert!(stripped.contains("<td>ok</td>"));
    }

    #[test]
    fn strip_remote_images_and_display_sanitizer_block_css_escapes_links_inputs_video_feimage_and_entities(
    ) {
        let raw = concat!(
            "<html><head>",
            "<link rel=\"dns-prefetch\" href=\"//dns.tracker.example\">",
            "<style>",
            "@\\import \"https://css.tracker.example/a.css\";",
            ".a { background: u\\rl(https://css.tracker.example/b.png); }",
            ".b { background-image: image-set(\"https://css.tracker.example/c.png\" 1x); }",
            ".c { background-image: image-set(\"data:image/png;base64,AAA\" 1x); }",
            "</style></head><body>",
            "<input type=\"image\" src=\"https://form.tracker.example/btn.png\">",
            "<video poster=\"https://vid.tracker.example/p.jpg\"><source src=\"https://vid.tracker.example/v.mp4\">Video</video>",
            "<svg><feImage href=\"https://svg.tracker.example/f.png\" /></svg>",
            "</body></html>"
        );
        let (stripped, blocked) = super::strip_remote_images_for_webview(raw);
        assert_eq!(blocked, 8, "stripped: {stripped}");
        assert!(!stripped.contains("tracker.example"), "{stripped}");
        assert!(!stripped.contains("<link"), "{stripped}");
        assert!(!stripped.contains("poster="), "{stripped}");
        assert!(!stripped.contains("feImage"), "{stripped}");
        assert!(
            stripped.contains("image-set(\"data:image/png;base64,AAA\" 1x)"),
            "{stripped}"
        );
        assert!(stripped.contains("Video</video>"), "{stripped}");

        let display_raw = concat!(
            "<link rel=\"dns-prefetch\" href=\"//dns.tracker.example\">",
            "<img src=\"//proto.tracker.example/p.png\">",
            "<img src=\"&#0000000000104;ttps://ent.tracker.example/e.png\">",
            "<img src=\"data:image/png;base64,BBB\">",
            "<p>Body</p>"
        );
        let (clean, disp_blocked) =
            super::sanitize_html_for_display_with_options(display_raw, true, false);
        assert_eq!(disp_blocked, 3, "clean: {clean}");
        assert!(!clean.contains("tracker.example"), "{clean}");
        assert!(!clean.contains("<link"), "{clean}");
        assert!(clean.contains("data:image/png;base64,BBB"), "{clean}");
        assert!(clean.contains("<p>Body</p>"), "{clean}");
    }

    #[test]
    fn strip_remote_images_blocks_style_breakout_css_bypasses_and_preserves_body_after_comment() {
        let raw = concat!(
            "<!-- normal comment --><p>Real body</p>",
            "<style></st@import \"https://css.tracker.example/x.css\";yle><script>alert(1)</script></style>",
            "<svg><style>&lt;/style&gt;&lt;img src=\"https://svg.tracker.example/x.png\"&gt;&lt;script&gt;alert(2)&lt;/script&gt;</style></svg>",
            "<meta http-equiv=\"Refresh\" content=\"0;url=https://meta.tracker.example/\">",
            "<style>",
            ".c1{background:url(/*c*/\"https://c1.tracker.example/a.png\");}",
            ".c2{background:url(/*)*/\"https://c2.tracker.example/b.png\");}",
            ".c3{background:u\\72\r\nl(https://c3.tracker.example/c.png);}",
            ".c4{background:image-set(/* \" */ \"https://c4.tracker.example/d.png\" 1x);}",
            "</style>",
            "<img src=\"https:\\\\bs.tracker.example\\p.png\"><!--"
        );
        let (stripped, blocked) = super::strip_remote_images_for_webview(raw);
        assert!(stripped.contains("<p>Real body</p>"), "{stripped}");
        assert!(!stripped.contains("</style><script>"), "{stripped}");
        assert!(!stripped.contains("<script>"), "{stripped}");
        assert!(!stripped.contains("alert(2)"), "{stripped}");
        assert!(!stripped.contains("tracker.example"), "{stripped}");
        assert!(!stripped.contains("http-equiv"), "{stripped}");
        assert!(blocked >= 6, "blocked={blocked}, stripped={stripped}");
    }

    #[test]
    fn display_sanitizer_blocks_remote_video_background_style_and_unsafe_uris_tags() {
        let raw = concat!(
            "<meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<base href=\"https://evil.example/\">",
            "<form action=\"https://evil.example/post\"><input type=\"text\"></form>",
            "<svg><image href=\"https://tracker.example/svg.png\" /><script>alert(1)</script></svg>",
            "<video poster=\"https://tracker.example/poster.jpg\" src=\"https://tracker.example/v.mp4\">Video</video>",
            "<table background=\"https://tracker.example/tbl.png\"><tr><td background=\"//tracker.example/td.png\">A</td><td>B</td></tr></table>",
            "<div style=\"background-image: url(&#x68;ttps://tracker.example/bg.png); color: red\">Styled</div>",
            "<div style=\"background-image: url(data:image/png;base64,AAA)\">InlineBg</div>",
            "<a href=\"javascript:alert(1)\">js</a>",
            "<a href=\"&#106;avascript:alert(2)\">ent</a>",
            "<a href=\"vbscript:msgbox(1)\">vbs</a>",
            "<a href=\"https://safe.example/doc?utm_source=x\">ok</a>",
            "<a href=\"mailto:a@example.com\">mail</a>",
            "<img src=\"data:text/html,<script>1</script>\">",
            "<img src=\"data:image/png;base64,BBB\">"
        );
        let (clean, blocked) = sanitize_html_for_display_with_options(raw, true, true);
        assert_eq!(blocked, 6, "clean: {clean}");
        assert!(!clean.contains("<meta"), "{clean}");
        assert!(!clean.contains("<base"), "{clean}");
        assert!(!clean.contains("<form"), "{clean}");
        assert!(!clean.contains("<svg"), "{clean}");
        assert!(!clean.contains("tracker.example"), "{clean}");
        assert!(!clean.contains("poster="), "{clean}");
        assert!(!clean.contains("background="), "{clean}");
        assert!(!clean.contains("javascript:"), "{clean}");
        assert!(!clean.contains("vbscript:"), "{clean}");
        assert!(!clean.contains("data:text/html"), "{clean}");
        assert!(clean.contains("Video</video>"), "{clean}");
        assert!(clean.contains("color: red"), "{clean}");
        assert!(clean.contains("url(data:image/png;base64,AAA)"), "{clean}");
        assert!(
            clean.contains("href=\"https://safe.example/doc\""),
            "{clean}"
        );
        assert!(clean.contains("href=\"mailto:a@example.com\""), "{clean}");
        assert!(
            clean.contains("src=\"data:image/png;base64,BBB\""),
            "{clean}"
        );

        let (allowed, allowed_blocked) = sanitize_html_for_display_with_options(
            "<video poster=\"https://cdn.example/p.jpg\">V</video><div style=\"background:url(https://cdn.example/b.png)\">D</div>",
            false,
            false,
        );
        assert_eq!(allowed_blocked, 0);
        assert!(
            allowed.contains("poster=\"https://cdn.example/p.jpg\""),
            "{allowed}"
        );
        assert!(
            allowed.contains("url(https://cdn.example/b.png)"),
            "{allowed}"
        );
    }

    fn assert_sanitized_dom_has_no_xss_vectors(sanitized: &str) {
        fn check_node(node: &Handle, depth: usize, sanitized: &str) {
            if depth == 0 {
                return;
            }
            if let NodeData::Element { name, attrs, .. } = &node.data {
                let tag = name.local.as_ref().to_ascii_lowercase();
                assert!(
                    !matches!(
                        tag.as_str(),
                        "script"
                            | "style"
                            | "iframe"
                            | "object"
                            | "embed"
                            | "noscript"
                            | "template"
                            | "form"
                            | "meta"
                            | "base"
                            | "svg"
                            | "math"
                    ),
                    "dangerous tag `{tag}` survived in sanitized output: {sanitized}"
                );
                for attr in attrs.borrow().iter() {
                    let attr_name = attr_name_str(attr).to_ascii_lowercase();
                    assert!(
                        !is_event_handler_attr(&attr_name) && attr_name != "srcdoc",
                        "dangerous attribute `{attr_name}` survived in: {sanitized}"
                    );
                    let val = attr.value.as_ref();
                    if matches!(
                        attr_name.as_str(),
                        "href"
                            | "xlink:href"
                            | "src"
                            | "action"
                            | "formaction"
                            | "poster"
                            | "background"
                            | "data-src"
                            | "data-original"
                            | "lowsrc"
                            | "dynsrc"
                    ) {
                        assert!(
                            is_safe_display_attr_uri(&attr_name, val),
                            "unsafe URI in `{attr_name}={val:?}` survived in: {sanitized}"
                        );
                    }
                    if attr_name == "srcset" {
                        assert!(
                            is_safe_display_srcset(val),
                            "unsafe srcset `{val:?}` survived in: {sanitized}"
                        );
                    }
                    if attr_name == "style" {
                        assert!(
                            !has_dangerous_inline_css(val),
                            "dangerous inline CSS `{val:?}` survived in: {sanitized}"
                        );
                    }
                }
            }
            for child in node.children.borrow().iter() {
                check_node(child, depth - 1, sanitized);
            }
        }

        let dom = parse_html_document(sanitized);
        check_node(&dom.document, MAX_DOM_DEPTH + 16, sanitized);
        drop_rcdom(dom);
    }

    #[test]
    fn security_regression_mxss_and_hidden_parse_contexts() {
        let mxss_cases = [
            // <noscript> scripting-flag differential mXSS
            r#"<noscript><p title="</noscript><img src=https://tracker.example/nos1.png onerror=alert(1)>"></noscript>"#,
            r#"<noscript><p title="</noscript><script>alert(1)</script>"></noscript>"#,
            // <template> inert content / pseudo-closing breakout
            r#"<template><img src="https://tracker.example/tpl.png" onerror="alert(1)"></template>"#,
            r#"<template><p title="</template><script>alert(1)</script>"></template>"#,
            // RAWTEXT / RCDATA contexts with pseudo-closing or encoded closing tags
            r#"<xmp><img src="https://tracker.example/xmp.png" onerror="alert(1)"></xmp>"#,
            r#"<xmp><p title="</xmp><script>alert(1)</script>"></xmp>"#,
            r#"<noembed><p title="</noembed><script>alert(1)</script>"></noembed>"#,
            r#"<noembed><img src="https://tracker.example/noemb.png" onerror="alert(1)"></noembed>"#,
            r#"<textarea>&lt;/textarea&gt;<script>alert(1)</script></textarea>"#,
            r#"<textarea></textarea><img src="https://tracker.example/ta.png" onerror="alert(1)"></textarea>"#,
            r#"<title>&lt;/title&gt;<script>alert(1)</script></title>"#,
            r#"<body><title>&lt;/title&gt;<img src="https://tracker.example/ti.png" onerror="alert(1)"></title><p>ok</p></body>"#,
            // HTML5 comment abrupt-close and --!> close escapes
            r#"<!--><script>alert(1)</script><p>safe</p>"#,
            r#"<!--><img src="https://tracker.example/c1.png" onerror="alert(1)">"#,
            r#"<!-- --!><script>alert(2)</script><img src="https://tracker.example/c2.png">"#,
            r#"<!---> <iframe src="javascript:alert(1)"></iframe>"#,
        ];

        for raw in mxss_cases {
            let (disp, _) = sanitize_html_for_display_with_options(raw, true, true);
            assert_sanitized_dom_has_no_xss_vectors(&disp);
            assert!(!disp.contains("<script"), "disp leaked script: {disp}");
            assert!(!disp.contains("<img"), "disp leaked img: {disp}");

            let (wv, _) = strip_remote_images_for_webview(raw);
            assert!(!wv.contains("<script"), "webview kept script: {wv}");
            assert!(!wv.contains("<noscript"), "webview kept noscript: {wv}");
            assert!(!wv.contains("<img"), "webview leaked img: {wv}");
            // Re-parse webview output and ensure no <script>, <noscript>, or remote <img> exists.
            let dom = parse_html_document(&wv);
            let mut stack = vec![dom.document.clone()];
            while let Some(node) = stack.pop() {
                if let NodeData::Element { name, attrs, .. } = &node.data {
                    let tag = name.local.as_ref().to_ascii_lowercase();
                    assert_ne!(tag, "script", "reparsed webview has script: {wv}");
                    assert_ne!(tag, "noscript", "reparsed webview has noscript: {wv}");
                    if tag == "img" {
                        assert!(
                            !img_attrs_have_remote_url(&attrs.borrow()),
                            "reparsed webview has remote img: {wv}"
                        );
                    }
                }
                stack.extend(node.children.borrow().iter().cloned());
            }
            drop_rcdom(dom);
        }

        // Comment serialization must neutralize both `-->` and `--!>`
        let (wv_comment, _) = strip_remote_images_for_webview("<!-- a --!><p>ok</p><!-- b -->");
        assert!(wv_comment.contains("<p>ok</p>"), "{wv_comment}");
    }

    #[test]
    fn security_regression_svg_mathml_and_dangerous_embed_tags() {
        let cases = [
            r#"<svg><script>alert(1)</script></svg>"#,
            r#"<svg onload="alert(1)"><circle cx="5" cy="5" r="4"/></svg>"#,
            r#"<svg><foreignObject><body onload="alert(1)"><script>alert(2)</script></body></foreignObject></svg>"#,
            r#"<foreignObject onload="alert(1)"><script>alert(2)</script></foreignObject>"#,
            r#"<math><mtext><table><mglyph><style><!--</style><img title="--><img src=x onerror=alert(1)>"></mglyph></table></mtext></math>"#,
            r#"<math><annotation-xml encoding="text/html"><script>alert(1)</script></annotation-xml></math>"#,
            r#"<iframe src="https://evil.example/" srcdoc="<script>alert(1)</script>"></iframe>"#,
            r#"<div srcdoc="<script>alert(1)</script>">content</div>"#,
            r#"<object data="data:text/html,<script>alert(1)</script>"></object>"#,
            r#"<embed src="javascript:alert(1)" type="text/html">"#,
            r#"<base href="https://evil.example/base/">"#,
            r#"<meta HTTP-EQUIV="  Refresh " content="0;url=javascript:alert(1)">"#,
            r#"<form action="javascript:alert(1)"><button formaction="vbscript:msgbox(1)">Go</button></form>"#,
            r#"<button formaction="&#x6a;avascript:alert(1)">Go</button>"#,
        ];

        for raw in cases {
            let (clean, _) = sanitize_html_for_display_with_options(raw, true, true);
            assert_sanitized_dom_has_no_xss_vectors(&clean);
            assert!(!clean.contains("alert("), "raw={raw}, clean={clean}");
            assert!(!clean.contains("msgbox("), "raw={raw}, clean={clean}");
            assert!(!clean.contains("evil.example"), "raw={raw}, clean={clean}");
        }
    }

    #[test]
    fn security_regression_attr_and_uri_scheme_obfuscation() {
        let cases = [
            // Event handler case, leading newlines/tabs/slash
            "<img src=\"data:image/png;base64,AA\" OnErRoR=\"alert(1)\">",
            "<img\nsrc=\"data:image/png;base64,AA\"\tonload=\"alert(1)\">",
            "<div\r\n  oNmOuSeOvEr=\"alert(1)\">hover</div>",
            "<a/ONCLICK=\"alert(1)\" href=\"https://safe.example\">link</a>",
            // href / xlink:href obfuscations
            "<a href=\"javascript:alert(1)\">js</a>",
            "<a href=\"JaVaScRiPt:alert(1)\">js2</a>",
            "<a href=\"vbscript:msgbox(1)\">vbs</a>",
            "<a href=\"data:text/html,<script>alert(1)</script>\">datahtml</a>",
            "<a href=\"&#x6a;avascript:alert(1)\">hex</a>",
            "<a href=\"&#106;avascript:alert(1)\">dec</a>",
            "<a href=\"&#0000106&#x00061vascript:alert(1)\">nosemi</a>",
            "<a href=\"java&#x09;script:alert(1)\">tabent</a>",
            "<a href=\"java\tscript:alert(1)\">tab</a>",
            "<a href=\"java\nscript:alert(1)\">lf</a>",
            "<a href=\"java\rscript:alert(1)\">cr</a>",
            "<a href=\"&#x01;javascript:alert(1)\">ctrl</a>",
            "<a href=\"&#x00;javascript:alert(1)\">nul</a>",
            "<a href=\"javascript&colon;alert(1)\">colon</a>",
            "<a xlink:href=\"&#x6a;avascript:alert(1)\">xlink</a>",
            // src / poster / srcset obfuscations
            "<img src=\"data:text/html,<script>alert(1)</script>\">",
            "<img src=\"data:image/svg+xml,<svg onload=alert(1)>\">",
            "<img src=\"&#x6a;avascript:alert(1)\">",
            "<video poster=\"java&#x0a;script:alert(1)\">V</video>",
            "<video poster=\"vbscript:msgbox(1)\">V</video>",
            "<img srcset=\"https://safe.example/a.png 1x, &#x6a;avascript:alert(1) 2x\">",
            "<img srcset=\"data:image/png;base64,AA 1x, data:text/html,<script>1</script> 2x\">",
            "<img srcset=\"java\tscript:alert(1) 1x\">",
            "<img srcset=\"&#x64;ata:image/svg+xml,<svg onload=alert(1)> 1x\">",
        ];

        for raw in cases {
            let (clean, _) = sanitize_html_for_display_with_options(raw, false, true);
            assert_sanitized_dom_has_no_xss_vectors(&clean);
            assert!(!clean.contains("alert(1)"), "raw={raw}, clean={clean}");
            assert!(!clean.contains("msgbox(1)"), "raw={raw}, clean={clean}");
        }

        // Direct checks on shared URI primitives
        assert!(!is_safe_embed_attr_uri("href", "&#x6a;avascript:alert(1)"));
        assert!(!is_safe_embed_attr_uri(
            "xlink:href",
            "java\tscript:alert(1)"
        ));
        assert!(!is_safe_embed_attr_uri("poster", "vbscript:msgbox(1)"));
        assert!(!is_safe_embed_attr_uri(
            "src",
            "data:text/html,<script>1</script>"
        ));
        assert!(!is_safe_signature_url("&#0000106;avascript:alert(1)"));
        assert!(!is_safe_signature_url("java\tscript:alert(1)"));
        assert!(!is_safe_signature_url("data:text/html,hi"));
    }

    #[test]
    fn security_regression_css_injection_breakout_and_unclosed_calls() {
        // Inline style attribute bypass attempts
        let inline_cases = [
            r#"<div style="width: expression(alert(1))">x</div>"#,
            r#"<div style="width: expr/*x*/ession(alert(1))">x</div>"#,
            r#"<div style="width: ex\70 ression(alert(1))">x</div>"#,
            r#"<div style="width: expression(alert(1)">x</div>"#,
            r#"<div style="background: url(javascript:alert(1))">x</div>"#,
            r#"<div style="background: url(java/*x*/script:alert(1))">x</div>"#,
            r#"<div style="background: url(\6a avascript:alert(1))">x</div>"#,
            r#"<div style="background: url(vbscript:msgbox(1))">x</div>"#,
            r#"<div style="behavior: url(#default#VML)">x</div>"#,
            r#"<div style="-moz-binding: url(https://evil.example/x.xml)">x</div>"#,
        ];
        for raw in inline_cases {
            let (clean, _) = sanitize_html_for_display_with_options(raw, true, true);
            assert_sanitized_dom_has_no_xss_vectors(&clean);
            assert!(!clean.contains("style="), "raw={raw}, clean={clean}");
        }

        // EmbedSafe sanitize_css checks
        let embed_css_cases = [
            r#"@import "https://evil.example/a.css"; .a{color:red}"#,
            r#"@\69mport url(https://evil.example/b.css); .a{color:red}"#,
            r#"@import "https://evil.example/unclosed"#,
            r#".a{width:expression(alert(1));color:red}"#,
            r#".a{width:expression/*x*/(alert(1));color:red}"#,
            r#".a{width:ex\70ression(alert(1));color:red}"#,
            r#".a{width:expression(alert(1)"#,
            r#".a{background:url(javascript:alert(1));color:red}"#,
            r#".a{background:url(java/*x*/script:alert(1));color:red}"#,
            r#".a{background:url("https://evil.example/unclosed);color:red}"#,
            r#".a{background:url(https://evil.example/unclosed"#,
            r#".a{behavior:url(#default#VML);-moz-binding:url(cid:x);color:red}"#,
            r#".a{background:image-set("javascript:alert(1)" 1x);color:red}"#,
        ];
        for css in embed_css_cases {
            let (clean, blocked) = sanitize_css(css, CssSanitizeMode::EmbedSafe);
            assert!(blocked >= 1, "expected blocked >= 1 for {css}, got {clean}");
            assert!(!clean.contains("@import"), "css={css}, clean={clean}");
            assert!(!clean.contains("expression("), "css={css}, clean={clean}");
            assert!(!clean.contains("javascript:"), "css={css}, clean={clean}");
            assert!(!clean.contains("evil.example"), "css={css}, clean={clean}");
            assert!(!clean.contains("behavior:"), "css={css}, clean={clean}");
            assert!(!clean.contains("-moz-binding"), "css={css}, clean={clean}");
        }
        let (pos_clean, _) = sanitize_css(
            ".a{position/*c*/:fixed !important;color:red}",
            CssSanitizeMode::EmbedSafe,
        );
        assert!(pos_clean.contains("position: static;"), "{pos_clean}");
        assert!(!pos_clean.contains("fixed"), "{pos_clean}");

        // Unclosed remote url() / @import in RemoteUrlsOnly mode + </style> escape
        let (wv_unclosed, wv_blocked) = strip_remote_images_for_webview(
            "<style>body{background:url(https://tracker.example/leak</style>",
        );
        assert_eq!(wv_blocked, 1, "wv={wv_unclosed}");
        assert!(!wv_unclosed.contains("tracker.example"), "{wv_unclosed}");

        let (wv_unclosed_quote, wv_blocked2) = strip_remote_images_for_webview(
            "<style>body{background:url(\"https://tracker.example/leak)</style>",
        );
        assert_eq!(wv_blocked2, 1, "wv={wv_unclosed_quote}");
        assert!(
            !wv_unclosed_quote.contains("tracker.example"),
            "{wv_unclosed_quote}"
        );

        let (wv_breakout, _) = strip_remote_images_for_webview(
            "<style></st@import \"https://tracker.example/x.css\";yle><script>alert(1)</script></style>",
        );
        assert!(!wv_breakout.contains("</style><script>"), "{wv_breakout}");
        assert!(wv_breakout.contains("\\3c /style>"), "{wv_breakout}");
    }

    #[test]
    fn security_robustness_deep_nesting_and_linear_complexity_bounds() {
        let start = std::time::Instant::now();

        // 1. 2,000-level deep nesting must not stack overflow in any DOM entry point.
        let deep_html = format!(
            "{}<p>leaf</p>{}",
            "<div>".repeat(2000),
            "</div>".repeat(2000)
        );
        let (disp_out, _) = sanitize_html_for_display_with_options(&deep_html, true, true);
        assert!(!disp_out.is_empty());
        let (wv_out, _) = strip_remote_images_for_webview(&deep_html);
        assert!(!wv_out.is_empty());
        let _ = html_to_readable_text(&deep_html);

        // 2. Large malformed entity string without semicolons must run in linear time.
        let many_amps = "&".repeat(50_000);
        let decoded = decode_html_entities(&many_amps);
        assert_eq!(decoded.len(), 50_000);
        let norm_uri = normalized_uri_for_scheme_check(&many_amps, true);
        assert_eq!(norm_uri.len(), 50_000);

        // 3. Repeated unclosed CSS calls / @import / deeply nested image-set must not hang or overflow.
        let many_unclosed_urls = "url(".repeat(20_000);
        let (c1, b1) = sanitize_css(&many_unclosed_urls, CssSanitizeMode::EmbedSafe);
        assert_eq!(b1, 1);
        assert_eq!(c1, "none");

        let many_unclosed_expr = "expression(".repeat(20_000);
        let (c2, b2) = sanitize_css(&many_unclosed_expr, CssSanitizeMode::RemoteUrlsOnly);
        assert_eq!(b2, 0);
        assert_eq!(c2.len(), many_unclosed_expr.len());

        let many_local_imports = "@import \"a\" ".repeat(20_000);
        let (c3, b3) = sanitize_css(&many_local_imports, CssSanitizeMode::RemoteUrlsOnly);
        assert_eq!(b3, 0);
        assert_eq!(c3.len(), many_local_imports.len());

        let deep_image_set = format!("{}{}", "image-set(".repeat(1000), ")".repeat(1000));
        let (c4, b4) = sanitize_css(&deep_image_set, CssSanitizeMode::EmbedSafe);
        assert!(b4 >= 1, "c4={c4}");

        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "robustness checks took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn deterministic_mutation_corpus_maintains_sanitizer_invariants() {
        struct SplitMix64(u64);
        impl SplitMix64 {
            fn next_u64(&mut self) -> u64 {
                self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^ (z >> 31)
            }
            fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
                &items[(self.next_u64() as usize) % items.len()]
            }
        }

        let wrappers = [
            ("", ""),
            ("<noscript>", "</noscript>"),
            ("<template>", "</template>"),
            ("<xmp>", "</xmp>"),
            ("<noembed>", "</noembed>"),
            ("<textarea>", "</textarea>"),
            ("<svg>", "</svg>"),
            ("<math><mtext>", "</mtext></math>"),
            ("<!-->", "-->"),
            ("<!-- --!>", ""),
        ];
        let payload_frags = [
            r#"<script>alert(1)</script>"#,
            r#"<img src="&#x6a;avascript:alert(1)" ONERROR="alert(1)">"#,
            r#"<img/onload=alert(1) src="https://tracker.example/a.png">"#,
            r#"<a href="java&#x09;script:alert(1)">x</a>"#,
            r#"<a href="vbscript:msgbox(1)">v</a>"#,
            r#"<a xlink:href="&#0000106&#x00061vascript:alert(1)">xl</a>"#,
            r#"<img srcset="https://safe.example/a.png 1x, data:text/html,<script>1</script> 2x">"#,
            r#"<video poster="java&#x0a;script:alert(1)">V</video>"#,
            r#"<iframe srcdoc="<script>alert(1)</script>"></iframe>"#,
            r#"<object data="data:text/html,<script>1</script>"></object>"#,
            r#"<embed src="javascript:alert(1)">"#,
            r#"<base href="https://evil.example/">"#,
            r#"<meta http-equiv="refresh" content="0;url=javascript:alert(1)">"#,
            r#"<form action="javascript:alert(1)"><input type="submit"></form>"#,
            r#"<div style="width:expr/*x*/ession(alert(1))">s1</div>"#,
            r#"<div style="background:url(java/*x*/script:alert(1))">s2</div>"#,
            r#"<style></st@import "https://tracker.example/x.css";yle><script>alert(1)</script></style>"#,
        ];
        let noise_tokens = [
            "",
            "\t",
            "\n",
            "<!--> ",
            "</noscript>",
            "</style>",
            "&lt;script&gt;",
            "<p>safe</p>",
        ];

        // Systematic wrapper x payload cartesian matrix
        for &(open, close) in &wrappers {
            for &frag in &payload_frags {
                let mut combined =
                    String::with_capacity(open.len() + frag.len() + close.len() + 32);
                combined.push_str(open);
                combined.push_str(frag);
                combined.push_str(close);
                let (clean, _) = sanitize_html_for_display_with_options(&combined, true, true);
                assert_sanitized_dom_has_no_xss_vectors(&clean);
                let (wv, _) = strip_remote_images_for_webview(&combined);
                assert!(!wv.contains("<script"), "wv={wv}");
                assert!(!wv.contains("<noscript"), "wv={wv}");
            }
        }

        // Deterministic PRNG mutation loop (256 compound documents)
        let mut rng = SplitMix64(0x5EED_C0DE_2026_1215);
        for _ in 0..256 {
            let mut doc = String::new();
            let parts = 2 + (rng.next_u64() as usize % 5);
            for _ in 0..parts {
                let &(open, close) = rng.pick(&wrappers);
                let frag = *rng.pick(&payload_frags);
                let noise = *rng.pick(&noise_tokens);
                doc.push_str(open);
                doc.push_str(noise);
                doc.push_str(frag);
                if (rng.next_u64() & 1) == 0 {
                    doc.push_str(close);
                }
            }
            let (clean, _) = sanitize_html_for_display_with_options(&doc, true, true);
            assert_sanitized_dom_has_no_xss_vectors(&clean);

            let (wv, _) = strip_remote_images_for_webview(&doc);
            let wv_dom = parse_html_document(&wv);
            let mut stack = vec![wv_dom.document.clone()];
            while let Some(node) = stack.pop() {
                if let NodeData::Element { name, .. } = &node.data {
                    let tag = name.local.as_ref().to_ascii_lowercase();
                    assert_ne!(tag, "script", "mutated webview leaked <script>: {wv}");
                    assert_ne!(tag, "noscript", "mutated webview leaked <noscript>: {wv}");
                }
                stack.extend(node.children.borrow().iter().cloned());
            }
            drop_rcdom(wv_dom);
        }
    }
}
