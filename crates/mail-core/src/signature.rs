//! 邮件签名：外部 HTML / 纯文本的清洗，以及按写信正文格式给出可插入的文本。
//!
//! 对齐 Linux 原版 `src/ui/rich_editor/signature.rs` 与 `src/ui/compose/signature.rs`：
//! - 纯文本签名转义后换行变 `<br>`；
//! - 外部 HTML（导入的文件、粘贴的源码）过白名单清洗：脚本、样式块、事件属性、
//!   危险协议与内联样式一律丢掉，表格保留；
//! - 导入目录内的本地图片内联成 `data:` URI，远程与目录外图片不自动加载；
//! - 插入正文时 HTML 正文给 `<div class="hylki-sig">` 块，Markdown / 纯文本正文
//!   先转换到对应表示，避免把标签当文字发出去。

use std::path::Path;

use base64::Engine as _;
use markup5ever_rcdom::{Handle, NodeData};

use crate::html_sanitize;
use crate::markup::{self, ComposeFormat};

/// 清洗后保留的标签（对齐原版 ammonia 白名单，外加常见行内/块级标签）。
const ALLOWED_TAGS: &[&str] = &[
    "a",
    "b",
    "big",
    "blockquote",
    "br",
    "caption",
    "center",
    "code",
    "col",
    "colgroup",
    "dd",
    "del",
    "div",
    "dl",
    "dt",
    "em",
    "font",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "i",
    "img",
    "ins",
    "li",
    "ol",
    "p",
    "pre",
    "s",
    "small",
    "span",
    "strike",
    "strong",
    "sub",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "tt",
    "u",
    "ul",
];

/// 整块丢弃（连同内容）的标签：能执行、能重排版式的东西。
const DROP_WITH_CONTENT: &[&str] = &[
    "script", "style", "head", "iframe", "object", "embed", "noscript", "template", "svg", "math",
];

/// 任何标签上都可以保留的属性（原版 `.add_generic_attributes`）。
const GENERIC_ATTRS: &[&str] = &[
    "class",
    "title",
    "dir",
    "lang",
    "width",
    "height",
    "align",
    "valign",
    "bgcolor",
    "border",
    "cellpadding",
    "cellspacing",
    "color",
    "face",
    "size",
];

const A_ATTRS: &[&str] = &["href", "title", "target"];
const IMG_ATTRS: &[&str] = &["src", "alt", "width", "height", "border"];

/// 本地图片的大小上限，超过就保持原样不内联。
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

/// 一段签名的 HTML 表示：纯文本转义并把换行变成 `<br>`，HTML 原样返回。
pub fn signature_to_html(sig: &str, is_html: bool) -> String {
    if is_html {
        sig.to_string()
    } else {
        escape_text(sig)
    }
}

/// 外部来源（导入的 HTML / 文本文件，或粘贴进源码框的内容）转成签名 HTML：
/// 看起来像 HTML 就清洗，否则按纯文本转义。
pub fn signature_from_source(source: &str, base: Option<&Path>) -> String {
    if !markup::looks_like_html(source) {
        return signature_to_html(source.trim_end(), false);
    }
    sanitize_with_base(source, base)
}

/// 清洗外部 HTML 签名；本地图片内联成 `data:` URI。
pub fn sanitize_signature_html(html: &str) -> String {
    sanitize_with_base(html, None)
}

/// 签名块（HTML），带 `-- ` 分隔符与 `.kitemail-sig` 包裹，与原版一致。
pub fn signature_block_html(sig: &str, is_html: bool, dashes: bool) -> String {
    let body = signature_to_html(sig, is_html);
    if body.trim().is_empty() {
        return String::new();
    }
    let dashes = if dashes { "-- <br>" } else { "" };
    format!("<div class=\"kitemail-sig\"><br>{dashes}{body}</div>")
}

/// 生成带 `data-km-sig="1"` 定位标记的 HTML 签名块，供 WebView2 富文本编辑器精准渲染与切换账号替换。
pub fn signature_block_html_marked(sig: &str, is_html: bool, dashes: bool) -> String {
    let body = if is_html {
        sanitize_signature_html(sig)
    } else {
        signature_to_html(sig, false)
    };
    if body.trim().is_empty() {
        return String::new();
    }
    if is_html {
        let lower = body.to_ascii_lowercase();
        let has_rich = lower.contains("<img") || lower.contains("<hr") || lower.contains("<table");
        if markup::html_to_plain(&body).trim().is_empty() && !has_rich {
            return String::new();
        }
    }
    let dashes = if dashes { "-- <br>" } else { "" };
    format!("<div class=\"kitemail-sig\" data-km-sig=\"1\">{dashes}{body}</div>")
}

/// 按正文格式给出可直接放进编辑区的签名文本；空签名返回空串。
///
/// - HTML 正文：原版同款 `<div class="hylki-sig">` 块（含真实标签与样式）；
/// - Markdown / 富文本 / 纯文本正文：HTML 签名先转换到该表示（桌面端编辑区是
///   多行文本框，原样塞标签只会被当成文字），纯文本签名保持原样。
pub fn signature_for(format: ComposeFormat, sig: &str, is_html: bool, dashes: bool) -> String {
    if sig.trim().is_empty() {
        return String::new();
    }
    if format == ComposeFormat::Html {
        return signature_block_html(sig, is_html, dashes);
    }
    if !is_html {
        let separator = if dashes { "-- \n" } else { "" };
        return format!("{separator}{}", sig.trim_end());
    }
    let html = signature_to_html(sig, true);
    let text = match format {
        ComposeFormat::Plain => markup::html_to_plain(&html),
        _ => markup::html_to_markdown(&html),
    };
    let text = text.trim_end();
    if text.trim().is_empty() {
        return String::new();
    }
    let separator = if dashes { "-- \n" } else { "" };
    format!("{separator}{text}")
}

/// 纯文本 → 转义后的 HTML，换行变 `<br>`。
fn escape_text(text: &str) -> String {
    html_sanitize::escape_html_attr(&text.replace("\r\n", "\n")).replace('\n', "<br>")
}

/// 基于 HTML5 DOM 清洗 HTML；`base` 用来解析相对路径的本地图片。
fn sanitize_with_base(html: &str, base: Option<&Path>) -> String {
    fn walk(node: &Handle, base: Option<&Path>, out: &mut String, remaining_depth: usize) {
        if remaining_depth == 0 {
            return;
        }
        match &node.data {
            NodeData::Document | NodeData::Doctype { .. } => {
                for child in node.children.borrow().iter() {
                    walk(child, base, out, remaining_depth - 1);
                }
            }
            NodeData::Text { contents } => {
                out.push_str(&html_sanitize::escape_html_text(&contents.borrow()));
            }
            NodeData::Comment { .. } | NodeData::ProcessingInstruction { .. } => {}
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.as_ref().to_ascii_lowercase();
                if DROP_WITH_CONTENT.contains(&tag.as_str()) {
                    return;
                }
                if !ALLOWED_TAGS.contains(&tag.as_str()) {
                    // 不认识的标签只丢标签本身，内容留着。
                    for child in node.children.borrow().iter() {
                        walk(child, base, out, remaining_depth - 1);
                    }
                    return;
                }
                out.push('<');
                out.push_str(&tag);
                for attr in attrs.borrow().iter() {
                    let key = html_sanitize::attr_name_str(attr).to_ascii_lowercase();
                    if key.starts_with("on") || key == "style" {
                        continue;
                    }
                    let allowed = GENERIC_ATTRS.contains(&key.as_str())
                        || (tag == "a" && A_ATTRS.contains(&key.as_str()))
                        || (tag == "img" && IMG_ATTRS.contains(&key.as_str()));
                    if !allowed {
                        continue;
                    }
                    let raw_val = attr.value.as_ref();
                    let value = if key == "src" {
                        let Some(value) = local_image_data_uri(raw_val, base).or_else(|| {
                            raw_val
                                .trim()
                                .to_ascii_lowercase()
                                .starts_with("data:image/")
                                .then(|| raw_val.to_string())
                        }) else {
                            continue;
                        };
                        value
                    } else {
                        raw_val.to_string()
                    };
                    if (key == "href" || key == "src")
                        && !html_sanitize::is_safe_signature_url(&value)
                    {
                        continue;
                    }
                    out.push(' ');
                    out.push_str(&key);
                    out.push_str("=\"");
                    out.push_str(&html_sanitize::escape_html_attr(&value));
                    out.push('"');
                }
                out.push('>');
                if !html_sanitize::is_void_html_tag(&tag) {
                    for child in node.children.borrow().iter() {
                        walk(child, base, out, remaining_depth - 1);
                    }
                    out.push_str("</");
                    out.push_str(&tag);
                    out.push('>');
                }
            }
        }
    }

    let mut out = String::with_capacity(html.len());
    if html_sanitize::contains_document_shell(html) {
        let dom = html_sanitize::parse_html_document(html);
        walk(&dom.document, base, &mut out, html_sanitize::MAX_DOM_DEPTH);
    } else {
        let dom = html_sanitize::parse_html_fragment(html);
        for child in html_sanitize::fragment_root_children(&dom) {
            walk(&child, base, &mut out, html_sanitize::MAX_DOM_DEPTH);
        }
    }
    out.trim().to_string()
}

fn is_unc_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let lower = s.to_ascii_lowercase();
    lower.starts_with(r"\\?\unc\")
        || lower.starts_with(r"//?/unc/")
        || (s.starts_with(r"\\") && !s.starts_with(r"\\?\") && !s.starts_with(r"\\.\"))
        || s.starts_with("//")
}

fn is_reparse_or_symlink(path: &Path) -> Option<bool> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        return Some(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Some(true);
        }
    }
    Some(false)
}

/// `src` 指向本地图片文件时读成 `data:` URI；URL 与读不到的路径返回 `None`。
fn local_image_data_uri(value: &str, base: Option<&Path>) -> Option<String> {
    let v = value.trim();
    if v.is_empty() || has_url_scheme(v) {
        return None;
    }
    if v.starts_with('/') || v.starts_with('\\') || v.contains(':') {
        return None;
    }
    let base = base?;
    if is_unc_path(base) || is_reparse_or_symlink(base) != Some(false) {
        return None;
    }
    let base = base.canonicalize().ok()?;
    if is_unc_path(&base) {
        return None;
    }
    let mut candidate = base.clone();
    for component in Path::new(v).components() {
        match component {
            std::path::Component::Normal(part) => candidate.push(part),
            _ => return None,
        }
        if is_reparse_or_symlink(&candidate) != Some(false) {
            return None;
        }
    }
    let path = candidate.canonicalize().ok()?;
    if is_unc_path(&path) || !path.starts_with(&base) {
        return None;
    }
    let mime = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        _ => return None,
    };
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    Some(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

/// 是否带协议头（`http://`、`data:`、`cid:` …）；Windows 盘符 `C:\` 不算。
fn has_url_scheme(value: &str) -> bool {
    let Some(colon) = value.find(':') else {
        return false;
    };
    let scheme = &value[..colon];
    if scheme.is_empty() || scheme.contains('/') || scheme.contains('\\') {
        return false;
    }
    if scheme.len() == 1 && scheme.chars().all(|c| c.is_ascii_alphabetic()) {
        let rest = &value[colon + 1..];
        if rest.starts_with('/') || rest.starts_with('\\') {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_escaped_like_a_typed_signature() {
        assert_eq!(
            signature_to_html("Ada & Co\nCEO", false),
            "Ada &amp; Co<br>CEO"
        );
        assert_eq!(
            signature_from_source("Ada & Co\nCEO\n", None),
            "Ada &amp; Co<br>CEO"
        );
    }

    #[test]
    fn html_keeps_structure_and_styles_but_not_scripts() {
        let src = "<html><head><style>body{color:red}</style></head><body>\
                   <table style=\"border:0\"><tr><td style=\"color:#333\" onclick=\"x()\">\
                   <b>Ada</b> <a href=\"https://example.com\">site</a></td></tr></table>\
                   <script>alert(1)</script></body></html>";
        let out = sanitize_signature_html(src);
        assert!(out.contains("<table>"), "{out}");
        assert!(out.contains("<td>"), "{out}");
        assert!(
            out.contains("<a href=\"https://example.com\">site</a>"),
            "{out}"
        );
        assert!(!out.contains("onclick"), "{out}");
        assert!(!out.contains("script"), "{out}");
        assert!(!out.contains("color:red"), "{out}");
    }

    #[test]
    fn dangerous_urls_and_styles_are_dropped() {
        let out = sanitize_signature_html(
            "<a href=\"javascript:alert(1)\">x</a>\
             <a href=\"&#106;avascript:alert(1)\">e1</a>\
             <a href=\"&#x6a;avascript:alert(1)\">e2</a>\
             <a href=\"java&#x09;script:alert(1)\">e3</a>\
             <a href=\"https://example.com\">y</a>\
             <img src=\"data:text/html;base64,AAA\">\
             <p style=\"background:url(javascript:alert(1))\">z</p>",
        );
        assert!(!out.contains("javascript"), "{out}");
        assert!(!out.contains("&#106;"), "{out}");
        assert!(!out.contains("&#x6a;"), "{out}");
        assert!(!out.contains("&#x09;"), "{out}");
        assert!(out.contains("href=\"https://example.com\""), "{out}");
        assert!(!out.contains("text/html"), "{out}");
        assert!(!out.contains("background"), "{out}");
    }

    #[cfg(windows)]
    #[test]
    fn local_image_import_rejects_junctions() {
        let root = std::env::temp_dir().join(format!("hylki-sig-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sig_dir = root.join("sig");
        let outside = root.join("outside");
        std::fs::create_dir_all(&sig_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.png"), [0x89, b'P', b'N', b'G']).unwrap();
        let junction = sig_dir.join("j");
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .status()
            .unwrap();
        assert!(status.success());

        let out = signature_from_source("<img src=\"j/secret.png\">", Some(&sig_dir));
        assert!(!out.contains("data:image/png"), "{out}");
        assert!(!out.contains("src="), "{out}");

        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_images_are_embedded_and_remote_ones_blocked() {
        let dir = std::env::temp_dir().join(format!("hylki-sig-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("logo.png"), [0x89, b'P', b'N', b'G']).unwrap();
        let src = "<p><img src=\"logo.png\" width=\"80\"> \
                   <img src=\"https://x.example/a.png\"> <img src=\"missing.png\"></p>";
        let out = signature_from_source(src, Some(&dir));
        std::fs::remove_dir_all(&dir).ok();
        assert!(out.contains("src=\"data:image/png;base64,"), "{out}");
        assert!(out.contains("width=\"80\""), "{out}");
        assert!(!out.contains("src=\"https://x.example/a.png\""), "{out}");
        assert!(!out.contains("src=\"missing.png\""), "{out}");
        let escaped = signature_from_source(
            "<img src=\"../outside.png\"><p style=\"background:url(https://evil.test/x)\">x</p>",
            Some(&dir),
        );
        assert!(!escaped.contains("src="));
        assert!(!escaped.contains("style="));
    }

    #[test]
    fn html_signature_lands_in_html_body_under_dashes() {
        let out = signature_for(ComposeFormat::Html, "<p><b>Ada</b></p>", true, true);
        assert_eq!(
            out,
            "<div class=\"kitemail-sig\"><br>-- <br><p><b>Ada</b></p></div>"
        );
        assert_eq!(
            signature_for(ComposeFormat::Html, "<p>Ada</p>", true, false),
            "<div class=\"kitemail-sig\"><br><p>Ada</p></div>"
        );
        assert_eq!(signature_block_html_marked("   ", false, true), "");
        assert_eq!(
            signature_block_html_marked("<p><b>Ada</b></p>", true, true),
            "<div class=\"kitemail-sig\" data-km-sig=\"1\">-- <br><p><b>Ada</b></p></div>"
        );
        assert_eq!(
            signature_block_html_marked("张三\n研发部", false, false),
            "<div class=\"kitemail-sig\" data-km-sig=\"1\">张三<br>研发部</div>"
        );
        // 空白 HTML 签名不产生孤立分隔符。
        assert_eq!(
            signature_block_html_marked("<div><br></div>", true, true),
            ""
        );
        assert_eq!(signature_block_html_marked("<p>&nbsp;</p>", true, true), "");
        // 恶意脚本与未闭合 </div> 会被清洗配平。
        let sanitized = signature_block_html_marked(
            "</div><script>alert(1)</script><p><b>Sig</b></p>",
            true,
            true,
        );
        assert!(!sanitized.contains("alert(1)"), "{sanitized}");
        assert!(!sanitized.contains("<script"), "{sanitized}");
        assert!(
            sanitized.starts_with("<div class=\"kitemail-sig\" data-km-sig=\"1\">-- <br>"),
            "{sanitized}"
        );
        assert!(sanitized.ends_with("</div>"), "{sanitized}");
        // Windows CRLF 纯文本签名不应残留裸 \r。
        let crlf_sig = signature_block_html_marked("Line1\r\nLine2", false, false);
        assert!(!crlf_sig.contains('\r'), "{crlf_sig}");
        assert!(crlf_sig.contains("Line1<br>Line2"), "{crlf_sig}");
    }

    #[test]
    fn html_signature_is_converted_for_text_bodies() {
        let sig = "<p><strong>Ada</strong></p>";
        let md = signature_for(ComposeFormat::Markdown, sig, true, true);
        assert!(md.starts_with("-- \n"), "{md}");
        assert!(md.contains("**Ada**"), "{md}");

        let plain = signature_for(ComposeFormat::Plain, sig, true, false);
        assert_eq!(plain.trim(), "Ada");

        // 纯文本签名保持原样，不会因为换行被当成 HTML。
        let text = signature_for(ComposeFormat::Plain, "张三\n研发部", false, true);
        assert_eq!(text, "-- \n张三\n研发部");
    }

    #[test]
    fn sanitizer_handles_gt_in_quotes_self_closing_svg_and_protocol_relative_urls() {
        let html = concat!(
            "<a title=\"1 > 0\" onclick=\"alert(1)\" href=\"https://safe.example\">ok</a>",
            "<a href=\"//evil.com/phish\">rel</a>",
            "<a href=\"relative/path\">rel2</a>",
            "<svg/><p>after svg</p>",
            "<svg><g><rect/></g><script>alert(1)</script></svg><p>after block</p>"
        );
        let out = sanitize_signature_html(html);
        assert!(out.contains("title=\"1 &gt; 0\""), "{out}");
        assert!(!out.contains("onclick"), "{out}");
        assert!(!out.contains("//evil.com"), "{out}");
        assert!(!out.contains("relative/path"), "{out}");
        assert!(out.contains("href=\"https://safe.example\""), "{out}");
        assert!(out.contains("<p>after svg</p>"), "{out}");
        assert!(out.contains("<p>after block</p>"), "{out}");
        assert!(!out.contains("alert(1)"), "{out}");
    }
}
