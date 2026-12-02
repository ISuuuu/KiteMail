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
    let mut out = String::with_capacity(html.len());
    let mut images: Vec<InlineImage> = Vec::new();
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
            out.push_str(&rewrite_tag_attrs(inner, &mut images));
            out.push('>');
        }
        cursor = tag_end + 1;
    }
    (out, images)
}

fn rewrite_tag_attrs(inner: &str, images: &mut Vec<InlineImage>) -> String {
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
                let rewritten = match kind {
                    Attr::Src => image_from_data_uri(value)
                        .map(|(mime, data)| format!("cid:{}", add_image(mime, data, images))),
                    Attr::Style => rewrite_css_urls(value, images),
                };
                if let Some(rewritten) = rewritten {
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

/// style 里每个 `url(data:image/…)` 换成 `url(cid:…)`；没有可换的返回 `None`。
///
/// 解析到一半失败时整段放弃（调用方写回原值），不会留下只换了一半的 style。
fn rewrite_css_urls(style: &str, images: &mut Vec<InlineImage>) -> Option<String> {
    let lower = style.to_ascii_lowercase();
    let mut found: Vec<InlineImage> = Vec::new();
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
        match image_from_data_uri(&rest[..end]) {
            Some((mime, data)) => {
                out.push_str(&style[pos..body_start]);
                out.push_str("cid:");
                out.push_str(&add_image(mime, data, &mut found));
                changed = true;
            }
            None => out.push_str(&style[pos..body_start + end]),
        }
        pos = body_start + end;
    }
    out.push_str(&style[pos..]);

    if !changed {
        return None;
    }
    for image in found {
        if !images.iter().any(|img| img.content_id == image.content_id) {
            images.push(image);
        }
    }
    Some(out)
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
}
