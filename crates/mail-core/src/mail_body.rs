//! Blitz 正文预处理与资源预算：给实验期的 Blitz 渲染器准备可安全排版的 HTML
//! 和只读内联图片。
//!
//! 这里不依赖 blitz，也不碰现有 WebView2 / 简化阅读链路：
//!
//! - [`preprocess_for_blitz`] 保留 `<style>`（含清洗后的 CSS）和行内样式，
//!   去掉脚本、事件属性、表单、嵌入文档、自动跳转、`javascript:` 链接和外链
//!   CSS / 字体；`cid:` 内联图片引用原样保留，交给资源入口查表。
//! - [`BlitzResources`] 只接收通过格式校验、且在大小和像素预算内的内联图片，
//!   供 Blitz 自定义资源入口按 `cid:` 取字节。
//! - [`has_native_remote_images`] / [`has_unsupported_layout`] 给调用方做分流与诊断：
//!   含已授权远图的邮件交回 GPUI 原生正文；嵌套表格等排版缺口只记录，不再预先回退。

/// 允许加载远程图片时，需要由调用方代取并映射进 Blitz 的远程图片条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteImageRef {
    /// 改写后写入 HTML/CSS 的内联占位 URL（如 `inline://mail/remote-0`）。
    pub inline_url: String,
    /// 解码 HTML 实体并补全协议后的实际远程 HTTP(S) URL。
    pub remote_url: String,
}

/// 预处理后交给 Blitz 排版的正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedBody {
    /// 清洗后的 HTML。
    pub html: String,
    /// 预处理时拦下的外链图片数量（`<img>`、`srcset`、CSS `url()`）。
    pub blocked_remote_images: usize,
    /// 允许加载远程图片时，被改写为 `inline://mail/remote-*` 的待取远程图片表（按首次出现顺序去重）。
    pub remote_images: Vec<RemoteImageRef>,
    /// 是否含嵌套表格这类已知不兼容的排版；仅作诊断，不再据此预先回退。
    pub unsupported_layout: bool,
    /// 清洗后的正文字节数是否仍超出 [`BLITZ_MAX_HTML_BYTES`]。
    pub over_budget: bool,
}

/// 单封正文的 HTML 大小上限（清洗后）。
pub const BLITZ_MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
/// 单张内联图片的字节上限。
pub const BLITZ_MAX_INLINE_IMAGE_BYTES: usize = 4 * 1024 * 1024;
/// 所有内联图片的字节上限。
pub const BLITZ_MAX_TOTAL_INLINE_IMAGE_BYTES: usize = 12 * 1024 * 1024;
/// 单张内联图片的像素上限（约 4000×4000）。
pub const BLITZ_MAX_INLINE_IMAGE_PIXELS: u64 = 16_000_000;
/// 所有内联图片的像素上限。
pub const BLITZ_MAX_TOTAL_INLINE_IMAGE_PIXELS: u64 = 48_000_000;
/// 单封正文的内联图片张数上限。
pub const BLITZ_MAX_INLINE_IMAGES: usize = 64;

/// 清洗 HTML 供 Blitz 排版（默认拦截所有远程图片）。
///
/// 保留结构与样式（`<style>`、`style=`、`<table>`），只移除会执行代码、
/// 提交表单、自动导航或外发请求的部分。`cid:` 与 `data:` 图片保留。
pub fn preprocess_for_blitz(html: &str) -> PreparedBody {
    preprocess_for_blitz_with_options(html, false)
}

/// 清洗 HTML 供 Blitz 排版；`allow_remote_images` 为 `true` 时，把远程
/// HTTP(S) 图片改写成 `inline://mail/remote-*` 占位地址并登记在 `remote_images`
/// 中，保留完整标签与 CSS 样式，交由调用方代取后喂给 Blitz 内存资源表。
pub fn preprocess_for_blitz_with_options(html: &str, allow_remote_images: bool) -> PreparedBody {
    let mut out = String::with_capacity(html.len() + 32);
    // 统一补上 HTML5 文档声明：没有 DOCTYPE 的正文会让解析器在 Initial 模式
    // 先看到 <html> 而记一条恢复错误；统一成标准 HTML5 文档头最省事。
    out.push_str("<!DOCTYPE html>\n");
    let mut blocked_remote_images = 0usize;
    let mut remote_images = Vec::new();
    let mut table_depth = 0usize;
    let mut unsupported_layout = false;
    let mut pos = 0usize;

    while pos < html.len() {
        let Some(rel) = html[pos..].find('<') else {
            out.push_str(&html[pos..]);
            break;
        };
        out.push_str(&html[pos..pos + rel]);
        let start = pos + rel;

        if html[start..].starts_with("<!--") {
            let end = html[start + 4..]
                .find("-->")
                .map(|d| start + 4 + d + 3)
                .unwrap_or(html.len());
            out.push_str(&html[start..end]);
            pos = end;
            continue;
        }

        let Some(tag_end) = find_tag_end(html, start + 1) else {
            // 被截断的标签整段丢弃，避免把其中的外链带进正文。
            let next = html[start + 1..].chars().next();
            if !next.is_some_and(|c| c.is_ascii_alphabetic() || c == '/') {
                out.push_str(&html[start..]);
            }
            break;
        };
        let inner = &html[start + 1..tag_end - 1];
        let trimmed = inner.trim_start();

        if trimmed.starts_with('/') {
            let closing_name = tag_name(trimmed);
            if closing_name == "form" {
                pos = tag_end;
                continue;
            }
            if closing_name == "table" {
                table_depth = table_depth.saturating_sub(1);
            }
            out.push_str(&html[start..tag_end]);
            pos = tag_end;
            continue;
        }

        let name = tag_name(trimmed);
        let tag = sanitize_open_tag(
            inner,
            &name,
            allow_remote_images,
            &mut blocked_remote_images,
            &mut remote_images,
        );

        match name.as_str() {
            // XML 声明和 XHTML DOCTYPE 一律按 HTML5 处理，原文声明直接丢弃。
            "?xml" => {
                pos = tag_end;
                continue;
            }
            "!doctype" => {
                // 文档声明已统一补在开头，这里丢弃原始 DOCTYPE（Blitz 本身也会丢掉它）。
                pos = tag_end;
                continue;
            }
            // 脚本和嵌入文档整块丢弃，连同其中的回退内容。
            "script" => {
                pos = skip_raw_block(html, tag_end, b"</script");
                continue;
            }
            "iframe" => {
                pos = skip_raw_block(html, tag_end, b"</iframe");
                continue;
            }
            "object" => {
                pos = skip_raw_block(html, tag_end, b"</object");
                continue;
            }
            "embed" | "link" | "base" => {
                pos = tag_end;
                continue;
            }
            // 只去掉表单标签本身，内容照常显示。
            "form" => {
                pos = tag_end;
                continue;
            }
            "meta" => {
                if is_meta_refresh(inner) {
                    pos = tag_end;
                    continue;
                }
                // charset 之类的 meta 原样保留。
                out.push_str(&html[start..tag_end]);
                pos = tag_end;
                continue;
            }
            "style" => {
                let css_start = tag_end;
                let (css, after) = match find_raw_close(html, css_start, b"</style") {
                    Some(at) => (&html[css_start..at], Some(at)),
                    None => (&html[css_start..], None),
                };
                out.push('<');
                out.push_str(&tag.text);
                out.push('>');
                out.push_str(&sanitize_css(
                    css,
                    allow_remote_images,
                    &mut blocked_remote_images,
                    &mut remote_images,
                ));
                out.push_str("</style>");
                pos = match after {
                    Some(at) => find_tag_end(html, at + 1).unwrap_or(html.len()),
                    None => html.len(),
                };
                continue;
            }
            // 被拦下的远图整条丢弃，只留 cid:/data:/已改写的内联引用。
            "img" | "source" if tag.external_source => {
                pos = tag_end;
                continue;
            }
            _ => {}
        }

        if name == "table" {
            table_depth += 1;
            if table_depth > 1 {
                unsupported_layout = true;
            }
        }
        out.push('<');
        out.push_str(&tag.text);
        out.push('>');
        pos = tag_end;
    }

    let over_budget = out.len() > BLITZ_MAX_HTML_BYTES;
    PreparedBody {
        html: out,
        blocked_remote_images,
        remote_images,
        unsupported_layout,
        over_budget,
    }
}

/// 正文是否引用了远程图片（`<img>`/`srcset`、CSS `url()`）。
///
/// 调用方据此把邮件交给现有 GPUI 正文路径，按当前图片授权决定是否加载。
pub fn has_remote_images(html: &str) -> bool {
    let mut pos = 0usize;
    while pos < html.len() {
        let Some(rel) = html[pos..].find('<') else {
            return false;
        };
        let start = pos + rel;
        if html[start..].starts_with("<!--") {
            pos = html[start + 4..]
                .find("-->")
                .map(|d| start + 4 + d + 3)
                .unwrap_or(html.len());
            continue;
        }
        let Some(tag_end) = find_tag_end(html, start + 1) else {
            return false;
        };
        let inner = &html[start + 1..tag_end - 1];
        let trimmed = inner.trim_start();
        let name = tag_name(trimmed);

        if !trimmed.starts_with('/') {
            if name == "style" {
                let css_start = tag_end;
                let css = match find_raw_close(html, css_start, b"</style") {
                    Some(at) => &html[css_start..at],
                    None => return css_has_remote_image(&html[css_start..]),
                };
                if css_has_remote_image(css) {
                    return true;
                }
            } else if name == "link" {
                if attr_value_is_external(inner, "href") {
                    return true;
                }
            } else if tag_has_remote_image(inner) {
                return true;
            }
        }
        pos = tag_end;
    }
    false
}

/// 正文是否引用了原生正文视图会去加载的远程图片（<img> 的 src / srcset 等）。
///
/// 与 [`has_remote_images`] 的区别：外链 <link> 和 CSS url() 不算，它们交给
/// Blitz 的资源入口拦截；这里只判断原生正文确实会取图的引用，供 GPUI 分流使用。
pub fn has_native_remote_images(html: &str) -> bool {
    let mut pos = 0usize;
    while pos < html.len() {
        let Some(rel) = html[pos..].find('<') else {
            return false;
        };
        let start = pos + rel;
        if html[start..].starts_with("<!--") {
            pos = html[start + 4..]
                .find("-->")
                .map(|d| start + 4 + d + 3)
                .unwrap_or(html.len());
            continue;
        }
        let Some(tag_end) = find_tag_end(html, start + 1) else {
            return false;
        };
        let inner = &html[start + 1..tag_end - 1];
        let trimmed = inner.trim_start();
        if !trimmed.starts_with('/') && tag_name(trimmed) == "img" && img_has_remote_source(inner) {
            return true;
        }
        pos = tag_end;
    }
    false
}

/// <img> 的资源属性是否指向外部地址。
fn img_has_remote_source(inner: &str) -> bool {
    let mut found = false;
    each_attr(inner, |name, value| {
        if found {
            return;
        }
        let Some(value) = value.map(str::trim) else {
            return;
        };
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "src" | "srcset" | "data-src" | "data-original" | "lowsrc" | "dynsrc"
        ) {
            found = attr_is_external(&lower, value);
        }
    });
    found
}

/// 正文是否含嵌套表格等已知不兼容的排版。
///
/// 首期只识别表格嵌套：Blitz 的表格布局仍标为部分支持，嵌套模板最容易错位。
pub fn has_unsupported_layout(html: &str) -> bool {
    let mut depth = 0usize;
    let mut pos = 0usize;
    while pos < html.len() {
        let Some(rel) = html[pos..].find('<') else {
            return false;
        };
        let start = pos + rel;
        if html[start..].starts_with("<!--") {
            pos = html[start + 4..]
                .find("-->")
                .map(|d| start + 4 + d + 3)
                .unwrap_or(html.len());
            continue;
        }
        let Some(tag_end) = find_tag_end(html, start + 1) else {
            return false;
        };
        let trimmed = html[start + 1..tag_end - 1].trim_start();
        if tag_name(trimmed) == "table" {
            if trimmed.starts_with('/') {
                depth = depth.saturating_sub(1);
            } else if !trimmed.ends_with('/') {
                depth += 1;
                if depth > 1 {
                    return true;
                }
            }
        }
        pos = tag_end;
    }
    false
}

/// 一张已通过校验、在预算内的内联图片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlitzImage {
    /// 不带尖括号的 Content-ID；HTML 里写作 `cid:{content_id}`。
    pub content_id: String,
    pub mime: String,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// 内联图片被拒的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageReject {
    /// 不支持的图片格式（首期只收 PNG / JPEG / GIF）。
    UnsupportedFormat,
    /// 声明的 MIME 与字节内容不符，或头部读不出尺寸。
    UnreadableImage,
    /// 单张图片字节数超限。
    TooLarge,
    /// 单张图片像素数超限。
    TooManyPixels,
    /// 图片张数超限。
    TooManyImages,
    /// 累计字节或像素超限。
    TotalBudgetExceeded,
}

/// Blitz 资源入口的只读图片表：按 `cid:` 查已校验的内联图片。
#[derive(Debug, Default)]
pub struct BlitzResources {
    images: Vec<BlitzImage>,
    total_bytes: usize,
    total_pixels: u64,
}

impl BlitzResources {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一张内联图片；超出格式、大小或像素预算时拒绝并保持原状态。
    pub fn insert(
        &mut self,
        content_id: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<(), ImageReject> {
        let mime = mime.trim().to_ascii_lowercase();
        if !matches!(mime.as_str(), "image/png" | "image/jpeg" | "image/gif") {
            return Err(ImageReject::UnsupportedFormat);
        }
        if bytes.len() > BLITZ_MAX_INLINE_IMAGE_BYTES {
            return Err(ImageReject::TooLarge);
        }
        if self.images.iter().any(|i| i.content_id == content_id) {
            return Ok(());
        }
        if self.images.len() >= BLITZ_MAX_INLINE_IMAGES {
            return Err(ImageReject::TooManyImages);
        }
        let (width, height) = image_size(&mime, bytes).ok_or(ImageReject::UnreadableImage)?;
        let pixels = u64::from(width) * u64::from(height);
        if pixels > BLITZ_MAX_INLINE_IMAGE_PIXELS {
            return Err(ImageReject::TooManyPixels);
        }
        let total_bytes = self.total_bytes + bytes.len();
        let total_pixels = self.total_pixels + pixels;
        if total_bytes > BLITZ_MAX_TOTAL_INLINE_IMAGE_BYTES
            || total_pixels > BLITZ_MAX_TOTAL_INLINE_IMAGE_PIXELS
        {
            return Err(ImageReject::TotalBudgetExceeded);
        }
        self.total_bytes = total_bytes;
        self.total_pixels = total_pixels;
        self.images.push(BlitzImage {
            content_id: content_id.to_string(),
            mime,
            bytes: bytes.to_vec(),
            width,
            height,
        });
        Ok(())
    }

    pub fn get(&self, content_id: &str) -> Option<&BlitzImage> {
        self.images.iter().find(|i| i.content_id == content_id)
    }

    pub fn len(&self) -> usize {
        self.images.len()
    }

    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// 一个清洗过的开标签。
struct SanitizedTag {
    text: String,
    /// `src`/`srcset` 之类资源属性指向外链（`<img>` 整条丢弃）。
    external_source: bool,
}

/// 重建开标签属性：去掉事件属性、脚本地址；外链图片按 `allow_remote_images` 拦截或改写。
fn sanitize_open_tag(
    inner: &str,
    tag_name: &str,
    allow_remote_images: bool,
    blocked_remote_images: &mut usize,
    remote_images: &mut Vec<RemoteImageRef>,
) -> SanitizedTag {
    let name_end = inner
        .find(|c: char| c.is_ascii_whitespace() || c == '/')
        .unwrap_or(inner.len());
    let mut out = String::with_capacity(inner.len());
    out.push_str(&inner[..name_end]);
    let mut external_source = false;
    let has_src = allow_remote_images && has_attr(inner, "src");

    each_attr(inner, |name, value| {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("on") && lower.len() > 2 {
            return;
        }
        let Some(value) = value else {
            out.push(' ');
            out.push_str(name);
            return;
        };
        let value = value.trim();
        if is_script_url(value) {
            return;
        }
        if lower == "style" {
            let css = sanitize_css(
                value,
                allow_remote_images,
                blocked_remote_images,
                remote_images,
            );
            push_attr(&mut out, name, &css);
            return;
        }
        if is_resource_attr(&lower) && attr_is_external(&lower, value) {
            if allow_remote_images {
                if lower == "srcset" {
                    if has_src {
                        // 已有 src 时只取 src，避免 srcset 的多倍图被重复下载或绕过映射。
                        return;
                    }
                    if let Some(candidate) = first_srcset_url(value) {
                        if let Some(inline_url) = register_remote_image(remote_images, candidate) {
                            let target_attr = if tag_name == "img" { "src" } else { name };
                            push_attr(&mut out, target_attr, &inline_url);
                            return;
                        }
                    }
                } else if matches!(lower.as_str(), "src" | "poster" | "background") {
                    if let Some(inline_url) = register_remote_image(remote_images, value) {
                        push_attr(&mut out, name, &inline_url);
                        return;
                    }
                }
            }
            *blocked_remote_images += 1;
            if matches!(
                lower.as_str(),
                "src" | "srcset" | "poster" | "background" | "data"
            ) {
                external_source = true;
            }
            return;
        }
        push_attr(&mut out, name, value);
    });

    SanitizedTag {
        text: out,
        external_source,
    }
}

/// 清洗 CSS：去掉 `@import`，外链 `url(...)` 按 `allow_remote_images` 换成 `none` 或 `inline://mail/remote-*`。
fn sanitize_css(
    css: &str,
    allow_remote_images: bool,
    blocked_remote_images: &mut usize,
    remote_images: &mut Vec<RemoteImageRef>,
) -> String {
    let lower = css.to_ascii_lowercase();
    let mut out = String::with_capacity(css.len());
    let mut pos = 0usize;
    let mut in_font_face = false;
    while pos < css.len() {
        let rest = &lower[pos..];
        let import = rest.find("@import");
        let url = rest.find("url(");
        let next = match (import, url) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let Some(rel) = next else {
            out.push_str(&css[pos..]);
            break;
        };
        let at = pos + rel;
        update_font_face_state(&lower[pos..at], &mut in_font_face);
        out.push_str(&css[pos..at]);
        if import == Some(rel) {
            // @import 整条规则丢掉，直到分号。
            pos = css[at..].find(';').map(|d| at + d + 1).unwrap_or(css.len());
            continue;
        }
        let open = at + 4;
        let close = css[open..]
            .find(')')
            .map(|d| open + d + 1)
            .unwrap_or(css.len());
        let raw_target = css[open..close.saturating_sub(1)].trim();
        let target = trim_css_url_quotes(raw_target);
        if is_external_ref(target) {
            if allow_remote_images && !in_font_face {
                if let Some(inline_url) = register_remote_image(remote_images, target) {
                    out.push_str("url(\"");
                    out.push_str(&inline_url);
                    out.push_str("\")");
                    pos = close;
                    continue;
                }
            }
            *blocked_remote_images += 1;
            out.push_str("none");
        } else {
            out.push_str(&css[at..close]);
        }
        pos = close;
    }
    out
}

fn css_has_remote_image(css: &str) -> bool {
    let mut count = 0usize;
    let mut dummy = Vec::new();
    let _ = sanitize_css(css, false, &mut count, &mut dummy);
    count > 0
}

fn update_font_face_state(gap_lower: &str, in_font_face: &mut bool) {
    let mut rest = gap_lower;
    while !rest.is_empty() {
        if *in_font_face {
            if let Some(end) = rest.find('}') {
                *in_font_face = false;
                rest = &rest[end + 1..];
            } else {
                break;
            }
        } else if let Some(at) = rest.find("@font-face") {
            let after = &rest[at + "@font-face".len()..];
            if let Some(close) = after.find('}') {
                if after[..close].contains('{') {
                    rest = &after[close + 1..];
                    continue;
                }
            }
            *in_font_face = true;
            break;
        } else {
            break;
        }
    }
}

fn has_attr(inner: &str, target: &str) -> bool {
    let mut found = false;
    each_attr(inner, |name, value| {
        if !found
            && name.eq_ignore_ascii_case(target)
            && value.is_some_and(|v| !v.trim().is_empty())
        {
            found = true;
        }
    });
    found
}

fn first_srcset_url(value: &str) -> Option<&str> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| entry.split_whitespace().next())
        .next()
}

fn trim_css_url_quotes(mut raw: &str) -> &str {
    loop {
        let trimmed = raw.trim();
        let next = if let Some(inner) = trimmed
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| {
                trimmed
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
            })
            .or_else(|| {
                trimmed
                    .strip_prefix("&quot;")
                    .and_then(|s| s.strip_suffix("&quot;"))
            })
            .or_else(|| {
                trimmed
                    .strip_prefix("&#39;")
                    .and_then(|s| s.strip_suffix("&#39;"))
            })
            .or_else(|| {
                trimmed
                    .strip_prefix("&apos;")
                    .and_then(|s| s.strip_suffix("&apos;"))
            })
            .or_else(|| {
                trimmed
                    .strip_prefix("&#x27;")
                    .and_then(|s| s.strip_suffix("&#x27;"))
            }) {
            inner
        } else {
            return trimmed;
        };
        raw = next;
    }
}

fn register_remote_image(remote_images: &mut Vec<RemoteImageRef>, raw_url: &str) -> Option<String> {
    let decoded = decode_html_entities(raw_url);
    let trimmed = decoded.trim_matches(|c: char| c.is_control() || c.is_whitespace());
    let lower = trimmed.to_ascii_lowercase();
    let remote_url = if lower.starts_with("http://") || lower.starts_with("https://") {
        trimmed.to_owned()
    } else if lower.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        return None;
    };
    if is_non_image_asset_url(&remote_url) {
        return None;
    }
    if let Some(existing) = remote_images
        .iter()
        .find(|item| item.remote_url == remote_url)
    {
        return Some(existing.inline_url.clone());
    }
    if remote_images.len() >= BLITZ_MAX_INLINE_IMAGES {
        return None;
    }
    let inline_url = format!("inline://mail/remote-{}", remote_images.len());
    remote_images.push(RemoteImageRef {
        inline_url: inline_url.clone(),
        remote_url,
    });
    Some(inline_url)
}

fn is_non_image_asset_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let lower = path.to_ascii_lowercase();
    [".woff2", ".woff", ".ttf", ".otf", ".eot", ".css", ".js"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        let matched = if after.starts_with("&amp;") || after.starts_with("&AMP;") {
            Some(("&", 5))
        } else if after.starts_with("&#38;") {
            Some(("&", 5))
        } else if after.starts_with("&#x26;") || after.starts_with("&#X26;") {
            Some(("&", 6))
        } else if after.starts_with("&quot;") || after.starts_with("&QUOT;") {
            Some(("\"", 6))
        } else if after.starts_with("&#39;") {
            Some(("'", 5))
        } else if after.starts_with("&#x27;") || after.starts_with("&#X27;") {
            Some(("'", 6))
        } else if after.starts_with("&apos;") {
            Some(("'", 6))
        } else if after.starts_with("&lt;") {
            Some(("<", 4))
        } else if after.starts_with("&gt;") {
            Some((">", 4))
        } else {
            None
        };
        if let Some((ch, len)) = matched {
            out.push_str(ch);
            rest = &after[len..];
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

/// 标签里是否有指向外链的图片属性（`src`、`srcset`、`poster`、`style` 里的 url）。
fn tag_has_remote_image(inner: &str) -> bool {
    let mut found = false;
    each_attr(inner, |name, value| {
        if found {
            return;
        }
        let Some(value) = value.map(str::trim) else {
            return;
        };
        let lower = name.to_ascii_lowercase();
        if lower == "style" {
            found = css_has_remote_image(value);
        } else if matches!(lower.as_str(), "src" | "srcset" | "poster" | "background")
            && attr_is_external(&lower, value)
        {
            found = true;
        }
    });
    found
}

fn attr_value_is_external(inner: &str, needle: &str) -> bool {
    let mut found = false;
    each_attr(inner, |name, value| {
        if found || !name.eq_ignore_ascii_case(needle) {
            return;
        }
        found = value.is_some_and(|v| attr_is_external(&name.to_ascii_lowercase(), v));
    });
    found
}

/// 属性值是否指向外部资源。`cid:`、`data:` 与相对路径都不算。
fn attr_is_external(lower_name: &str, value: &str) -> bool {
    if lower_name == "srcset" {
        // srcset 只有一张图时也按整体判断，含 http 直接丢弃。
        let value = value.to_ascii_lowercase();
        return value.contains("http") || value.contains("//");
    }
    is_external_ref(value)
}

fn is_external_ref(value: &str) -> bool {
    let value = value
        .trim_start_matches(|c: char| c.is_control() || c.is_whitespace())
        .to_ascii_lowercase();
    value.starts_with("http://")
        || value.starts_with("https://")
        || value.starts_with("//")
        || value.starts_with("file:")
        || value.starts_with("ftp://")
}

fn is_script_url(value: &str) -> bool {
    let value = value
        .trim_start_matches(|c: char| c.is_control() || c.is_whitespace())
        .to_ascii_lowercase();
    value.starts_with("javascript:") || value.starts_with("vbscript:")
}

/// 会被当成外部资源改写的属性。
fn is_resource_attr(lower: &str) -> bool {
    matches!(
        lower,
        "src"
            | "srcset"
            | "poster"
            | "background"
            | "data"
            | "xlink:href"
            | "action"
            | "formaction"
    )
}

fn is_meta_refresh(inner: &str) -> bool {
    let lower = inner.to_ascii_lowercase();
    lower.contains("http-equiv") && lower.contains("refresh")
}

fn tag_name(trimmed_after_lt: &str) -> String {
    let body = trimmed_after_lt.trim_start_matches('/');
    let end = body
        .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        .unwrap_or(body.len());
    body[..end].to_ascii_lowercase()
}

/// 遍历标签内属性（跳过标签名），值已去掉引号。
fn each_attr<'a>(inner: &'a str, mut f: impl FnMut(&'a str, Option<&'a str>)) {
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return;
        }
        if bytes[i] == b'/' {
            i += 1;
            continue;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if name_start == i {
            i += 1;
            continue;
        }
        let name = &inner[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = None;
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let value_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = Some(&inner[value_start..i]);
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let value_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value = Some(&inner[value_start..i]);
            }
        }
        f(name, value);
    }
}

fn push_attr(out: &mut String, name: &str, value: &str) {
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    for ch in value.chars() {
        if ch == '"' {
            out.push_str("&quot;");
        } else {
            out.push(ch);
        }
    }
    out.push('"');
}

/// 找标签结尾 `>` 之后的位置，跳过引号里的 `>`。
fn find_tag_end(html: &str, from: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote: Option<u8> = None;
    for i in from..bytes.len() {
        match quote {
            Some(q) if bytes[i] == q => quote = None,
            Some(_) => {}
            None => match bytes[i] {
                b'"' | b'\'' => quote = Some(bytes[i]),
                b'>' => return Some(i + 1),
                _ => {}
            },
        }
    }
    None
}

/// 大小写不敏感地找 `close_prefix`（如 `</script`）的出现位置。
fn find_raw_close(html: &str, from: usize, close_prefix: &[u8]) -> Option<usize> {
    let bytes = html.as_bytes();
    if from >= bytes.len() || bytes.len() - from < close_prefix.len() {
        return None;
    }
    (from..=bytes.len() - close_prefix.len())
        .find(|&i| bytes[i..i + close_prefix.len()].eq_ignore_ascii_case(close_prefix))
}

/// 跳过整块原始文本（脚本、表单、嵌入文档），返回闭合标签之后的位置。
fn skip_raw_block(html: &str, from: usize, close_prefix: &[u8]) -> usize {
    match find_raw_close(html, from, close_prefix) {
        Some(at) => find_tag_end(html, at + 1).unwrap_or(html.len()),
        None => html.len(),
    }
}

/// 按 MIME 读取内联图片的像素尺寸；读不出返回 `None`。
fn image_size(mime: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    match mime {
        "image/png" => png_size(bytes),
        "image/gif" => gif_size(bytes),
        "image/jpeg" => jpeg_size(bytes),
        _ => None,
    }
}

fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.len() < 24 || bytes[..8] != SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

fn gif_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 || !bytes.starts_with(b"GIF87a") && !bytes.starts_with(b"GIF89a") {
        return None;
    }
    let width = u16::from_le_bytes(bytes[6..8].try_into().ok()?);
    let height = u16::from_le_bytes(bytes[8..10].try_into().ok()?);
    Some((u32::from(width), u32::from(height)))
}

fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[..2] != [0xff, 0xd8] {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < bytes.len() {
        if bytes[i] != 0xff {
            i += 1;
            continue;
        }
        let marker = bytes[i + 1];
        // 填充字节和独立标记没有长度段。
        if marker == 0xff || marker == 0x01 || (0xd0..=0xd9).contains(&marker) {
            i += 2;
            continue;
        }
        let len = usize::from(u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]));
        // SOF0…SOF15，排除 DHT/JPG/DAC 三个非 SOF 标记。
        let is_sof = (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc);
        if is_sof && i + 9 <= bytes.len() {
            let height = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            let width = u32::from(u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]));
            return Some((width, height));
        }
        i += 2 + len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只含签名的 PNG 头部，足够读出尺寸。
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes
    }

    #[test]
    fn keeps_styles_and_drops_scripts_and_event_attributes() {
        let html = r#"<html><head><style>.card { color: #123456; }</style></head><body onload="boot()"><script>alert(1)</script><p class="card" onclick="x()" onmouseover='y()'>你好，世界 🌿</p></body></html>"#;
        let body = preprocess_for_blitz(html);
        assert!(!body.html.contains("<script"));
        assert!(!body.html.contains("alert(1)"));
        assert!(!body.html.contains("onload"));
        assert!(!body.html.contains("onclick"));
        assert!(!body.html.contains("onmouseover"));
        assert!(body
            .html
            .contains("<style>.card { color: #123456; }</style>"));
        assert!(body.html.contains("你好，世界 🌿"));
        assert_eq!(body.blocked_remote_images, 0);
        assert!(!body.unsupported_layout);
        assert!(!body.over_budget);
    }

    #[test]
    fn drops_forms_frames_and_automatic_navigation() {
        let html = r#"<head><meta http-equiv="refresh" content="0;url=https://evil.example"><link rel="stylesheet" href="https://cdn.example/a.css"><style>@import url("https://cdn.example/b.css"); p { color: red; }</style></head><body><iframe src="https://evil.example/f"></iframe><object data="https://evil.example/o"><p>回退内容</p></object><embed src="https://evil.example/e"><form action="https://evil.example"><input name="q"><button>提交</button></form><a href="javascript:alert(1)">点我</a><a href="https://ok.example/p">正常链接</a></body>"#;
        let body = preprocess_for_blitz(html);
        assert!(!body.html.contains("refresh"));
        assert!(!body.html.contains("<link"));
        assert!(!body.html.contains("@import"));
        assert!(!body.html.contains("iframe"));
        assert!(!body.html.contains("object"));
        assert!(!body.html.contains("<embed"));
        assert!(!body.html.contains("<form"));
        assert!(!body.html.contains("</form"));
        assert!(body.html.contains("提交"));
        assert!(!body.html.contains("javascript:"));
        assert!(body
            .html
            .contains(r#"<a href="https://ok.example/p">正常链接</a>"#));
        assert!(body.html.contains("p { color: red; }"));
    }

    #[test]
    fn blocks_remote_images_and_keeps_cid_references() {
        let html = r#"<p><img src="https://tracker.example/p.png" width="1" height="1"><img src="cid:logo@kitemail"><img src="data:image/png;base64,AAAA"></p><div style="background-image: url('https://cdn.example/bg.png')">x</div>"#;
        let body = preprocess_for_blitz(html);
        assert!(!body.html.contains("tracker.example"));
        assert!(!body.html.contains("cdn.example"));
        assert_eq!(body.blocked_remote_images, 2);
        assert!(body.html.contains(r#"src="cid:logo@kitemail""#));
        assert!(body.html.contains("data:image/png;base64,AAAA"));
        assert!(body.html.contains("background-image: none"));
        assert!(has_remote_images(html));
        assert!(!has_remote_images(&body.html));
        assert!(body.remote_images.is_empty());
    }

    #[test]
    fn rewrites_allowed_remote_images_while_preserving_styles_and_blocking_unsafe_urls() {
        let html = r#"<style>@font-face{font-family:F;src:url('https://cdn.example/f.woff2') format('woff2')}.hero{background-image:url(https://cdn.example/bg.png)}</style><p><img src="https://cdn.example/logo.png?w=200&amp;h=50" srcset="https://cdn.example/logo@2x.png 2x" width="200"><img src="https://cdn.example/logo.png?w=200&amp;h=50"><img srcset="//cdn.example/lazy.webp 1x, //cdn.example/lazy@2x.webp 2x"><img src="file:///C:/secret.png"></p><div style="background: url(&quot;https://cdn.example/bg.png&quot;)">ok</div>"#;
        let body = preprocess_for_blitz_with_options(html, true);
        assert_eq!(body.remote_images.len(), 3);
        assert_eq!(
            body.remote_images[0],
            RemoteImageRef {
                inline_url: "inline://mail/remote-0".to_string(),
                remote_url: "https://cdn.example/bg.png".to_string(),
            }
        );
        assert_eq!(
            body.remote_images[1],
            RemoteImageRef {
                inline_url: "inline://mail/remote-1".to_string(),
                remote_url: "https://cdn.example/logo.png?w=200&h=50".to_string(),
            }
        );
        assert_eq!(
            body.remote_images[2],
            RemoteImageRef {
                inline_url: "inline://mail/remote-2".to_string(),
                remote_url: "https://cdn.example/lazy.webp".to_string(),
            }
        );
        // 字体和 file:// 依然拦截。
        assert_eq!(body.blocked_remote_images, 2);
        assert!(!body.html.contains("cdn.example"));
        assert!(!body.html.contains("secret.png"));
        assert!(body
            .html
            .contains(r#"<img src="inline://mail/remote-1" width="200">"#));
        assert!(body.html.contains(r#"<img src="inline://mail/remote-2">"#));
        assert!(body
            .html
            .contains(r#"background-image:url("inline://mail/remote-0")"#));
        assert!(body
            .html
            .contains(r#"style="background: url(&quot;inline://mail/remote-0&quot;)""#));
    }

    #[test]
    fn native_remote_images_ignore_stylesheets_and_css_urls() {
        assert!(has_native_remote_images(
            r#"<p><img src="https://tracker.example/p.png"></p>"#
        ));
        assert!(has_native_remote_images(
            r#"<p><img src="cid:logo@kitemail" srcset="https://cdn.example/a.png 2x"></p>"#
        ));
        assert!(!has_native_remote_images(
            r#"<link rel="stylesheet" href="https://cdn.example/a.css"><style>p{background:url(https://cdn.example/b.png)}</style><p>x</p>"#
        ));
        assert!(!has_native_remote_images(
            r#"<p><img src="cid:logo@kitemail"></p>"#
        ));
        assert!(!has_native_remote_images(
            r#"<!-- <img src="https://tracker.example/p.png"> -->"#
        ));
    }

    #[test]
    fn adds_html5_doctype_when_missing() {
        let body =
            preprocess_for_blitz("<html><body><table><tr><td>x</td></tr></table></body></html>");
        assert!(body.html.starts_with("<!DOCTYPE html>\n"));
        assert_eq!(body.html.matches("<!DOCTYPE").count(), 1);
    }

    #[test]
    fn normalizes_doctype_and_xml_prolog_for_html5_parsing() {
        let html = "<?xml version=\"1.0\"?><!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\" \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd\"><html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>x</p></body></html>";
        let body = preprocess_for_blitz(html);
        // DOCTYPE 必须独占首行，且首行不能带 xhtml（统一按 HTML5 解析）。
        let first = body.html.lines().next().unwrap_or_default();
        assert_eq!(first, "<!DOCTYPE html>");
        assert!(!first.to_ascii_lowercase().contains("xhtml"));
        assert!(!body.html.to_ascii_lowercase().starts_with("<?xml"));
        assert!(body.html.contains("<p>x</p>"));
    }

    #[test]
    fn detects_nested_tables_as_unsupported_layout() {
        let nested = "<table><tr><td><table><tr><td>x</td></tr></table></td></tr></table>";
        let flat = "<table><tr><td>a</td><td>b</td></tr></table>";
        assert!(has_unsupported_layout(nested));
        assert!(preprocess_for_blitz(nested).unsupported_layout);
        assert!(!has_unsupported_layout(flat));
        assert!(!preprocess_for_blitz(flat).unsupported_layout);
    }

    #[test]
    fn accepts_images_within_budget() {
        let mut resources = BlitzResources::new();
        resources
            .insert("logo@kitemail", "image/png", &png(120, 40))
            .unwrap();
        let image = resources.get("logo@kitemail").unwrap();
        assert_eq!((image.width, image.height), (120, 40));
        assert_eq!(resources.len(), 1);
        assert_eq!(image.mime, "image/png");
        // 同一 Content-ID 重复登记是幂等的。
        resources
            .insert("logo@kitemail", "image/png", &png(120, 40))
            .unwrap();
        assert_eq!(resources.len(), 1);
    }

    #[test]
    fn rejects_unsupported_format_and_broken_bytes() {
        let mut resources = BlitzResources::new();
        assert_eq!(
            resources.insert("a", "image/svg+xml", b"<svg/>"),
            Err(ImageReject::UnsupportedFormat)
        );
        assert_eq!(
            resources.insert("b", "image/png", b"not a png"),
            Err(ImageReject::UnreadableImage)
        );
        assert!(resources.is_empty());
    }

    #[test]
    fn rejects_images_over_size_and_pixel_budget() {
        let mut resources = BlitzResources::new();
        let too_many_bytes = vec![0u8; BLITZ_MAX_INLINE_IMAGE_BYTES + 1];
        assert_eq!(
            resources.insert("big-bytes", "image/png", &too_many_bytes),
            Err(ImageReject::TooLarge)
        );
        // 5000×5000 = 2500 万像素，超过单张上限。
        assert_eq!(
            resources.insert("big-pixels", "image/png", &png(5000, 5000)),
            Err(ImageReject::TooManyPixels)
        );
        assert!(resources.is_empty());
        assert_eq!(resources.total_bytes(), 0);
    }

    #[test]
    fn rejects_images_over_total_budget() {
        let mut resources = BlitzResources::new();
        let image = png(4000, 3500); // 1400 万像素
        for index in 0..3 {
            resources
                .insert(&format!("img{index}"), "image/png", &image)
                .unwrap();
        }
        // 三张 4200 万像素，第四张超出累计上限。
        assert_eq!(
            resources.insert("img3", "image/png", &image),
            Err(ImageReject::TotalBudgetExceeded)
        );
        assert_eq!(resources.len(), 3);
    }

    #[test]
    fn rejects_too_many_images() {
        let mut resources = BlitzResources::new();
        let image = png(1, 1);
        for index in 0..BLITZ_MAX_INLINE_IMAGES {
            resources
                .insert(&format!("img{index}"), "image/png", &image)
                .unwrap();
        }
        assert_eq!(
            resources.insert("extra", "image/png", &image),
            Err(ImageReject::TooManyImages)
        );
    }

    #[test]
    fn tolerates_truncated_markup() {
        // 被截断的标签整段丢弃，不会把其中的外链带进正文。
        let body = preprocess_for_blitz(r#"<p>正文</p><img src="https://x.example/a.png""#);
        assert!(body.html.contains("正文"));
        assert!(!body.html.contains("x.example"));
        // 标签闭合但 CSS 没写完，也照常保留正文。
        let body = preprocess_for_blitz("<style>p { color: red</style><p>x</p>");
        assert!(body.html.contains("color: red"));
        assert!(body.html.contains("<p>x</p>"));
    }
}
