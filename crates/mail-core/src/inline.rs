//! 正文里的内联图片：把 `data:` URI 提升成随信发送的 `cid:` 附件。
//!
//! 签名里的本地 logo、正文里粘贴的图片，在写信链路里都是
//! `data:image/…;base64,…`。原样发出去会被 Gmail / Outlook 拦掉（它们只认
//! `cid:` 引用 + `multipart/related` 里的内联段），所以发送前把字节抽出来，
//! HTML 里换成 `cid:`，由 SMTP / Graph 各自作为 inline 附件带上。
//!
//! 处理两处：`<img src="data:…">` 与 `style="…url(data:…)"` 里的背景图。
//!
//! 对齐 Linux 原版：签名导入时把本地图片读成 `data:`，发送时再提升为
//! `cid:` part 的做法。

use base64::Engine as _;
use sha2::{Digest, Sha256};

/// 单张内联图的上限；超过就留在原文里不动，至少不会把整封信卡死。
const MAX_INLINE_BYTES: usize = 8 * 1024 * 1024;

/// 一张待随信发送的内联图片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    /// 不带尖括号的 Content-ID；HTML 里写作 `cid:{content_id}`。
    pub content_id: String,
    pub filename: String,
    pub mime: String,
    pub data: Vec<u8>,
}

fn has_tag_prefix_ci(slice: &str, prefix: &str) -> bool {
    let bytes = slice.as_bytes();
    let p = prefix.as_bytes();
    bytes.len() >= p.len()
        && bytes[..p.len()].eq_ignore_ascii_case(p)
        && bytes
            .get(p.len())
            .is_none_or(|b| *b == b'>' || b.is_ascii_whitespace() || *b == b'/')
}

fn find_tag_end_quote_aware(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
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

/// 把 HTML 里的 `data:image/…;base64,…` 换成 `cid:…`（跳过 `<pre>` / `<code>` 与非标签文本）。
///
/// 返回改写后的 HTML 和要去重发送的图片；相同字节只保留一张。非图片
/// `data:`、解不出来的 base64、过大的图片与 `image/svg+xml` 一律保持原样。
pub fn extract_data_images(html: &str) -> (String, Vec<InlineImage>) {
    let mut images: Vec<InlineImage> = Vec::new();
    let out = rewrite_html_attrs(html, |kind, value| match kind {
        Attr::Src => image_from_data_uri(value)
            .map(|(mime, data)| format!("cid:{}", add_image(mime, data, &mut images))),
        Attr::Style => {
            let mut found: Vec<InlineImage> = Vec::new();
            let rewritten = rewrite_css_urls_with(value, |uri| {
                let (mime, data) = image_from_data_uri(uri)?;
                Some(format!("cid:{}", add_image(mime, data, &mut found)))
            })?;
            for image in found {
                if !images.iter().any(|img| img.content_id == image.content_id) {
                    images.push(image);
                }
            }
            Some(rewritten)
        }
    });
    (out, images)
}

/// 将 HTML 标签属性中的 `kitemail-inline://<id>` 占位符替换为 `data:<mime>;base64,...`。
///
/// - 仅扫描真实标签的 `src` 与 `style` 的 `url(...)`（跳过 `<pre>` / `<code>` 与注释）；
/// - 仅允许安全位图 MIME（`image/png`、`image/jpeg`、`image/gif`、`image/webp`，拦截 `image/svg+xml`）；
/// - 校验 `bytes.len() <= MAX_INLINE_BYTES` 且非空；
/// - 供后续 [`extract_data_images`] 统一提取为 `cid:` 并去重。
pub fn resolve_inline_placeholders<'a, F>(html: &str, mut lookup: F) -> String
where
    F: FnMut(&str) -> Option<(&'a str, &'a [u8])>,
{
    rewrite_html_attrs(html, |kind, value| match kind {
        Attr::Src => data_uri_from_placeholder(value, &mut lookup),
        Attr::Style => {
            rewrite_css_urls_with(value, |uri| data_uri_from_placeholder(uri, &mut lookup))
        }
    })
}

const INLINE_PLACEHOLDER_SCHEME: &str = "kitemail-inline://";

/// 将安全位图 MIME 与字节编码为 `data:<mime>;base64,...`（供草稿持久化与占位符替换共用）。
///
/// 仅允许 `image/png`、`image/jpeg`（含 `image/jpg` 归一化）、`image/gif`、`image/webp`，
/// 且要求字节数在 `1..=MAX_INLINE_BYTES` 范围内。
pub fn encode_inline_data_uri(mime: &str, bytes: &[u8]) -> Option<String> {
    let mime = allowed_placeholder_mime(mime)?;
    if bytes.is_empty() || bytes.len() > MAX_INLINE_BYTES {
        return None;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{mime};base64,{encoded}"))
}

/// 将 `data:image/...;base64,...` 解码为安全位图 `(mime, bytes)`（供草稿重开还原内联图片使用）。
///
/// 仅允许 `image/png`、`image/jpeg`、`image/gif`、`image/webp`，拦截 `image/svg+xml`、
/// 非法 base64 以及空或超限（`> MAX_INLINE_BYTES`）数据。
pub fn decode_inline_data_uri(uri: &str) -> Option<(&'static str, Vec<u8>)> {
    let (mime, data) = image_from_data_uri(uri)?;
    let static_mime = allowed_placeholder_mime(&mime)?;
    Some((static_mime, data))
}

fn data_uri_from_placeholder<'a, F>(value: &str, lookup: &mut F) -> Option<String>
where
    F: FnMut(&str) -> Option<(&'a str, &'a [u8])>,
{
    let v = value.trim();
    let prefix = v.get(..INLINE_PLACEHOLDER_SCHEME.len())?;
    if !prefix.eq_ignore_ascii_case(INLINE_PLACEHOLDER_SCHEME) {
        return None;
    }
    let id = &v[INLINE_PLACEHOLDER_SCHEME.len()..];
    if id.is_empty()
        || id
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    let (mime, bytes) = lookup(id)?;
    encode_inline_data_uri(mime, bytes)
}

fn allowed_placeholder_mime(mime: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

fn rewrite_html_attrs(html: &str, mut rewrite: impl FnMut(Attr, &str) -> Option<String>) -> String {
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut cursor = 0usize;
    let mut pre_depth = 0usize;
    let mut code_depth = 0usize;

    while cursor < html.len() {
        let Some(rel_lt) = html[cursor..].find('<') else {
            out.push_str(&html[cursor..]);
            break;
        };
        let tag_start = cursor + rel_lt;
        out.push_str(&html[cursor..tag_start]);

        if pre_depth > 0 || code_depth > 0 {
            let candidate = &html[tag_start..];
            let is_pre_or_code_tag = has_tag_prefix_ci(candidate, "</pre")
                || has_tag_prefix_ci(candidate, "</code")
                || has_tag_prefix_ci(candidate, "<pre")
                || has_tag_prefix_ci(candidate, "<code");
            if !is_pre_or_code_tag {
                out.push('<');
                cursor = tag_start + 1;
                continue;
            }
            let is_closing = candidate.as_bytes().get(1) == Some(&b'/');
            let tag_end = if is_closing {
                candidate.find('>').map(|rel| tag_start + rel)
            } else {
                find_tag_end_quote_aware(bytes, tag_start + 1)
            };
            let Some(tag_end) = tag_end else {
                out.push_str(candidate);
                break;
            };
            let inner = &html[tag_start + 1..tag_end];
            let trimmed = inner.trim();
            let self_closing = !is_closing && trimmed.ends_with('/');
            if has_tag_prefix_ci(candidate, "</pre") {
                pre_depth = pre_depth.saturating_sub(1);
            } else if has_tag_prefix_ci(candidate, "</code") {
                code_depth = code_depth.saturating_sub(1);
            } else if has_tag_prefix_ci(candidate, "<pre") && !self_closing {
                pre_depth += 1;
            } else if has_tag_prefix_ci(candidate, "<code") && !self_closing {
                code_depth += 1;
            }
            out.push_str(&html[tag_start..=tag_end]);
            cursor = tag_end + 1;
            continue;
        }

        if html[tag_start..].starts_with("<!--") {
            let end = html[tag_start + 4..]
                .find("-->")
                .map(|r| tag_start + 4 + r + 3)
                .unwrap_or(html.len());
            out.push_str(&html[tag_start..end]);
            cursor = end;
            continue;
        }

        let Some(tag_end) = find_tag_end_quote_aware(bytes, tag_start + 1) else {
            out.push_str(&html[tag_start..]);
            break;
        };

        let inner = &html[tag_start + 1..tag_end];
        let trimmed = inner.trim_start();
        let is_closing = trimmed.starts_with('/');
        let after_slash = if is_closing {
            trimmed[1..].trim_start()
        } else {
            trimmed
        };
        let name_end = after_slash
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(after_slash.len());
        let tag_name = after_slash[..name_end].to_ascii_lowercase();
        let self_closing = !is_closing && trimmed.trim_end().ends_with('/');

        if tag_name == "pre" {
            if is_closing {
                pre_depth = pre_depth.saturating_sub(1);
            } else if !self_closing {
                pre_depth += 1;
            }
        } else if tag_name == "code" {
            if is_closing {
                code_depth = code_depth.saturating_sub(1);
            } else if !self_closing {
                code_depth += 1;
            }
        }

        if is_closing || trimmed.starts_with('!') || trimmed.starts_with('?') {
            out.push_str(&html[tag_start..=tag_end]);
        } else {
            out.push('<');
            out.push_str(&rewrite_tag_attrs(inner, &mut rewrite));
            out.push('>');
        }
        cursor = tag_end + 1;
    }
    out
}

fn rewrite_tag_attrs(
    inner: &str,
    rewrite: &mut impl FnMut(Attr, &str) -> Option<String>,
) -> String {
    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut emitted = 0usize;

    let mut pos = 0usize;
    while pos < len && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    while pos < len && !bytes[pos].is_ascii_whitespace() && bytes[pos] != b'/' {
        pos += 1;
    }

    while pos < len {
        while pos < len && (bytes[pos].is_ascii_whitespace() || bytes[pos] == b'/') {
            pos += 1;
        }
        if pos >= len {
            break;
        }

        let name_start = pos;
        while pos < len
            && !bytes[pos].is_ascii_whitespace()
            && bytes[pos] != b'='
            && bytes[pos] != b'/'
        {
            pos += 1;
        }
        let attr_name = &inner[name_start..pos];
        let kind = if attr_name.eq_ignore_ascii_case("src") {
            Some(Attr::Src)
        } else if attr_name.eq_ignore_ascii_case("style") {
            Some(Attr::Style)
        } else {
            None
        };

        let mut eq_scan = pos;
        while eq_scan < len && bytes[eq_scan].is_ascii_whitespace() {
            eq_scan += 1;
        }
        if eq_scan >= len || bytes[eq_scan] != b'=' {
            continue;
        }

        pos = eq_scan + 1;
        while pos < len && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= len {
            break;
        }

        let quote = bytes[pos];
        if quote == b'"' || quote == b'\'' {
            let value_start = pos + 1;
            let Some(rel_close) = inner[value_start..].find(quote as char) else {
                break;
            };
            let value_end = value_start + rel_close;
            let value = &inner[value_start..value_end];
            if let Some(kind) = kind {
                if let Some(rewritten) = rewrite(kind, value) {
                    out.push_str(&inner[emitted..value_start]);
                    out.push_str(&rewritten);
                    out.push(quote as char);
                    emitted = value_end + 1;
                }
            }
            pos = value_end + 1;
        } else {
            while pos < len && !bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
        }
    }

    out.push_str(&inner[emitted..]);
    out
}

/// 会被改写的属性。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Attr {
    /// `<img src="data:…">`
    Src,
    /// `style="…url(data:…)…"`
    Style,
}

/// style 里每个匹配到的 `url(...)` 用 `rewrite_uri` 替换；没有可换的返回 `None`。
///
/// 解析到一半失败时整段放弃（调用方写回原值），不会留下只换了一半的 style。
fn rewrite_css_urls_with(
    style: &str,
    mut rewrite_uri: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    let lower = style.to_ascii_lowercase();
    let mut out = String::with_capacity(style.len());
    let mut pos = 0usize;
    let mut changed = false;

    while let Some(i) = lower.get(pos..).and_then(|s| s.find("url(")) {
        let open = pos + i + 4;
        let after = style.get(open..)?;
        let trimmed = after.trim_start();
        let spaces = after.len() - trimmed.len();
        let (quote, body_start) = match trimmed.chars().next() {
            Some(quote @ ('"' | '\'')) => (Some(quote), open + spaces + quote.len_utf8()),
            _ => (None, open + spaces),
        };
        let rest = style.get(body_start..)?;
        let end = match quote {
            Some(quote) => rest.find(quote)?,
            None => rest.find(')')?,
        };
        match rewrite_uri(&rest[..end]) {
            Some(replacement) => {
                out.push_str(&style[pos..body_start]);
                out.push_str(&replacement);
                changed = true;
            }
            None => out.push_str(&style[pos..body_start + end]),
        }
        pos = body_start + end;
    }
    out.push_str(&style[pos..]);

    changed.then_some(out)
}

/// 记录一张图片并返回它的 Content-ID；相同字节复用同一个 id。
fn add_image(mime: String, data: Vec<u8>, images: &mut Vec<InlineImage>) -> String {
    let content_id = content_id(&data);
    if !images.iter().any(|img| img.content_id == content_id) {
        images.push(InlineImage {
            filename: filename_for(&content_id, &mime),
            content_id: content_id.clone(),
            mime,
            data,
        });
    }
    content_id
}

/// `data:image/…;base64,…` 解出 MIME 与字节；不是图片 data URI 时返回 `None`。
fn image_from_data_uri(value: &str) -> Option<(String, Vec<u8>)> {
    let v = value.trim();
    let scheme = v.get(..5)?;
    if !scheme.eq_ignore_ascii_case("data:") {
        return None;
    }
    let comma = v.find(',')?;
    let meta = v[5..comma].to_ascii_lowercase();
    let mime = meta.strip_suffix(";base64")?.trim();
    let mime = normalized_image_mime(mime)?;
    let payload: String = v[comma + 1..]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let data = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    if data.is_empty() || data.len() > MAX_INLINE_BYTES {
        return None;
    }
    Some((mime, data))
}

/// 只认邮件里常见的安全位图类型；`image/jpg` 归一成 `image/jpeg`，排除 `image/svg+xml`。
fn normalized_image_mime(mime: &str) -> Option<String> {
    let mime = match mime {
        "image/jpg" => "image/jpeg",
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp" | "image/avif" => {
            mime
        }
        _ => return None,
    };
    Some(mime.to_string())
}

/// 由图片字节算出的稳定 Content-ID：同图重复出现时自动去重。
fn content_id(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut hex = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("kitemail-{hex}@inline")
}

fn filename_for(content_id: &str, mime: &str) -> String {
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        _ => "avif",
    };
    let stem = content_id
        .strip_prefix("kitemail-")
        .and_then(|s| s.split('@').next())
        .unwrap_or("image");
    format!("image-{stem}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1×1 PNG 的 base64，足够当夹具。
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    #[test]
    fn data_image_becomes_cid_reference() {
        let html = format!(r#"<p><img src="data:image/png;base64,{PNG}" width="10"></p>"#);
        let (out, images) = extract_data_images(&html);
        assert!(!out.contains("data:"), "{out}");
        assert_eq!(images.len(), 1);
        assert!(out.contains(&format!("src=\"cid:{}\"", images[0].content_id)));
        assert_eq!(images[0].mime, "image/png");
        assert!(out.contains("width=\"10\""), "{out}");
        assert!(!images[0].data.is_empty());
    }

    #[test]
    fn css_background_image_is_lifted() {
        let html = format!(
            r#"<div style="background-image:url(data:image/png;base64,{PNG});color:#333">x</div>"#
        );
        let (out, images) = extract_data_images(&html);
        assert_eq!(images.len(), 1);
        assert!(out.contains("url(cid:"), "{out}");
        assert!(!out.contains("data:"), "{out}");
        assert!(out.contains("color:#333"), "其余样式应保留: {out}");

        // 带引号的 url('…') 同样处理。
        let quoted =
            format!(r#"<div style="background:url('data:image/png;base64,{PNG}')"></div>"#);
        let (out, images) = extract_data_images(&quoted);
        assert_eq!(images.len(), 1);
        assert!(out.contains("url('cid:"), "{out}");
    }

    #[test]
    fn identical_images_are_sent_once() {
        let html = format!(
            r#"<img src="data:image/png;base64,{PNG}"><img src='data:image/png;base64,{PNG}'>"#
        );
        let (out, images) = extract_data_images(&html);
        assert_eq!(images.len(), 1);
        assert_eq!(out.matches("cid:").count(), 2, "{out}");
    }

    #[test]
    fn non_image_and_broken_data_uris_are_left_alone() {
        let html = r#"<a href="data:text/html;base64,PGI+eA==">x</a>
            <img src="data:image/png;base64,!!!!">
            <img src="https://x.example/a.png">
            <img src="logo.png">
            <p style="color:red">y</p>"#;
        let (out, images) = extract_data_images(html);
        assert!(images.is_empty());
        assert_eq!(out, html);
    }

    #[test]
    fn unquoted_src_is_skipped_without_corrupting_html() {
        let html = "<img src=data:image/png;base64,AAAA><p>after</p>";
        let (out, images) = extract_data_images(html);
        assert!(images.is_empty());
        assert_eq!(out, html);
    }

    #[test]
    fn skips_svg_and_pre_or_code_examples() {
        let svg_b64 = base64::engine::general_purpose::STANDARD.encode(b"<svg/>");
        let html = format!(
            "<img src=\"data:image/svg+xml;base64,{svg_b64}\">\
             <pre><img src=\"data:image/png;base64,{PNG}\"></pre>\
             <code><div style=\"background:url(data:image/png;base64,{PNG})\"></div></code>\
             <p> src=\"data:image/png;base64,{PNG}\"</p>"
        );
        let (out, images) = extract_data_images(&html);
        assert!(images.is_empty(), "{out}");
        assert_eq!(out, html);
    }

    #[test]
    fn quote_aware_attr_scan_and_pre_quote_recovery() {
        let html = format!(
            "<img alt=\"demo src='data:image/png;base64,{PNG}'\" title='style=\"background:url(data:image/png;base64,{PNG})\"' src=\"data:image/png;base64,{PNG}\">\
             <pre>if a < b && s == \"foo</pre>\
             <code>if c < d && t == 'bar</code>\
             <pre><code>nested < tag && x == \"y</code></pre>\
             <div style=\"background-image:url(data:image/png;base64,{PNG})\">after</div>"
        );
        let (out, images) = extract_data_images(&html);
        assert_eq!(images.len(), 1, "{out}");
        let cid = &images[0].content_id;
        // `alt` 和 `title` 内的普通文本保持原样，仅真正属性 `src` 与 `<pre>/<code>` 之后的 `style` 被替换。
        assert!(
            out.contains(&format!("alt=\"demo src='data:image/png;base64,{PNG}'\"")),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "title='style=\"background:url(data:image/png;base64,{PNG})\"'"
            )),
            "{out}"
        );
        assert!(out.contains(&format!("src=\"cid:{cid}\"")), "{out}");
        assert!(out.contains(&format!("url(cid:{cid})")), "{out}");
        assert!(out.contains("<pre>if a < b && s == \"foo</pre>"), "{out}");
    }

    #[test]
    fn resolve_inline_placeholders_chains_into_extract_data_images() {
        let png_bytes = base64::engine::general_purpose::STANDARD
            .decode(PNG)
            .unwrap();
        let mut store: std::collections::HashMap<&str, (&str, Vec<u8>)> =
            std::collections::HashMap::new();
        store.insert("a", ("image/png", png_bytes.clone()));
        store.insert("b", ("image/png", png_bytes));
        store.insert("missing", ("image/webp", vec![1, 2, 3]));
        let _ = store.remove("missing");

        let html = concat!(
            "<p><img src=\"kitemail-inline://a\" alt=\"图1\">",
            "<img src='kitemail-inline://b' alt=\"图2\">",
            "<img src=\"kitemail-inline://missing\" alt=\"缺\"></p>",
            "<div style=\"background-image:url(kitemail-inline://a)\">bg</div>"
        );
        let resolved =
            resolve_inline_placeholders(html, |id| store.get(id).map(|(m, d)| (*m, d.as_slice())));
        assert!(
            resolved.contains(&format!("src=\"data:image/png;base64,{PNG}\"")),
            "{resolved}"
        );
        assert!(
            resolved.contains(&format!("src='data:image/png;base64,{PNG}'")),
            "{resolved}"
        );
        assert!(
            resolved.contains(&format!("url(data:image/png;base64,{PNG})")),
            "{resolved}"
        );
        assert!(
            resolved.contains("src=\"kitemail-inline://missing\""),
            "{resolved}"
        );

        let (cid_html, images) = extract_data_images(&resolved);
        assert_eq!(images.len(), 1, "{cid_html}");
        assert_eq!(images[0].mime, "image/png");
        assert_eq!(cid_html.matches("cid:").count(), 3, "{cid_html}");
        assert!(
            cid_html.contains("src=\"kitemail-inline://missing\""),
            "{cid_html}"
        );
    }

    #[test]
    fn resolve_inline_placeholders_blocks_svg_oversized_and_code_blocks() {
        let png_bytes = base64::engine::general_purpose::STANDARD
            .decode(PNG)
            .unwrap();
        let oversized = vec![0u8; MAX_INLINE_BYTES + 1];
        let svg_bytes = b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec();
        let html = concat!(
            "<img src=\"kitemail-inline://svg\">",
            "<img src=\"kitemail-inline://big\">",
            "<img src=\"kitemail-inline://bmp\">",
            "<img src=\"kitemail-inline://empty\">",
            "<pre><img src=\"kitemail-inline://ok\"></pre>",
            "<code><img src=\"kitemail-inline://ok\"></code>",
            "<p>kitemail-inline://ok</p>",
            "<img alt=\"src='kitemail-inline://ok'\" src=\"kitemail-inline://ok\">"
        );
        let mut ok_calls = 0usize;
        let out = resolve_inline_placeholders(html, |id| match id {
            "svg" => Some(("image/svg+xml", svg_bytes.as_slice())),
            "big" => Some(("image/png", oversized.as_slice())),
            "bmp" => Some(("image/bmp", png_bytes.as_slice())),
            "empty" => Some(("image/png", &[])),
            "ok" => {
                ok_calls += 1;
                Some(("image/jpeg", png_bytes.as_slice()))
            }
            _ => None,
        });
        assert_eq!(ok_calls, 1, "{out}");
        assert!(out.contains("src=\"kitemail-inline://svg\""), "{out}");
        assert!(out.contains("src=\"kitemail-inline://big\""), "{out}");
        assert!(out.contains("src=\"kitemail-inline://bmp\""), "{out}");
        assert!(out.contains("src=\"kitemail-inline://empty\""), "{out}");
        assert!(
            out.contains("<pre><img src=\"kitemail-inline://ok\"></pre>"),
            "{out}"
        );
        assert!(
            out.contains("<code><img src=\"kitemail-inline://ok\"></code>"),
            "{out}"
        );
        assert!(out.contains("<p>kitemail-inline://ok</p>"), "{out}");
        assert!(out.contains("alt=\"src='kitemail-inline://ok'\""), "{out}");
        assert!(
            out.contains(&format!("src=\"data:image/jpeg;base64,{PNG}\"")),
            "{out}"
        );
    }

    #[test]
    fn encode_and_decode_inline_data_uri_round_trips_and_guards() {
        let png_bytes = base64::engine::general_purpose::STANDARD
            .decode(PNG)
            .unwrap();
        let uri = encode_inline_data_uri("image/jpg", &png_bytes).expect("encode jpeg");
        assert!(uri.starts_with("data:image/jpeg;base64,"), "{uri}");
        let (mime, decoded) = decode_inline_data_uri(&uri).expect("decode jpeg");
        assert_eq!(mime, "image/jpeg");
        assert_eq!(decoded, png_bytes);

        let png_uri = encode_inline_data_uri("image/png", &png_bytes).expect("encode png");
        let (mime, decoded) = decode_inline_data_uri(&png_uri).expect("decode png");
        assert_eq!(mime, "image/png");
        assert_eq!(decoded, png_bytes);

        let oversized = vec![1u8; MAX_INLINE_BYTES + 1];
        assert!(encode_inline_data_uri("image/png", &oversized).is_none());
        assert!(encode_inline_data_uri("image/png", &[]).is_none());
        assert!(encode_inline_data_uri("image/svg+xml", b"<svg/>").is_none());
        assert!(encode_inline_data_uri("image/bmp", &png_bytes).is_none());

        assert!(decode_inline_data_uri("data:image/svg+xml;base64,PHN2Zy8+").is_none());
        assert!(decode_inline_data_uri("data:image/bmp;base64,AAAA").is_none());
        assert!(decode_inline_data_uri("data:image/png;base64,!!!!").is_none());
        assert!(decode_inline_data_uri("data:image/png;base64,").is_none());
        let big_b64 = base64::engine::general_purpose::STANDARD.encode(&oversized);
        assert!(decode_inline_data_uri(&format!("data:image/png;base64,{big_b64}")).is_none());
    }
}
