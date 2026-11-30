//! KiteMail 邮件正文的 Blitz 离屏渲染原型。
//!
//! 本 crate 只做一件事：把一段 HTML 排版并栅格化成 RGBA 像素，交给调用方合成到
//! GPUI 正文区域。它不依赖任何 UI、窗口或事件循环，render 是纯函数，调用方可以
//! 直接在后台线程里执行。
//!
//! 渲染链路：
//!
//! 1. blitz-html 解析 HTML（不加载脚本引擎）；
//! 2. blitz-dom 做样式与排版；
//! 3. blitz-paint 生成绘制命令；
//! 4. anyrender-vello-cpu 用 Vello CPU 后端栅格化成像素。
//!
//! 资源限制：文档不允许访问任何外部资源。图片只能来自调用方通过
//! RenderRequest::images 传入的内存图片，且要按 mime 与像素预算校验；远程 URL、
//! CSS 外链、外部字体、file:// 等一律拦截，并记录到
//! RenderOutput::blocked_resources 便于诊断。
//!
//! 像素格式：Vello CPU 输出的是预乘 alpha 的 RGBA8，行优先、无行填充，
//! 尺寸等于请求的视口物理像素尺寸。合成到不透明背景时按
//! out = src + dst * (1 - src.a) 计算。

use std::sync::Arc;

use anyrender::ImageRenderer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{local_name, BaseDocument, DocumentConfig, Node, NodeId, Point};
use blitz_html::HtmlDocument;
use blitz_traits::net::NetProvider;
use blitz_traits::shell::{ColorScheme as BlitzColorScheme, Viewport};
use parley::PositionedLayoutItem;

mod image;
mod net;
mod selection;

pub use image::{BlockedReason, BlockedResource};
pub use selection::{SelectionRect, TextIndex, TextSelection};

/// 相对 URL 的基准地址。使用不会对应任何真实协议的自定义 scheme，
/// 相对路径会被解析成 inline://mail/<path>，只有调用方显式提供了同名 key 才能命中。
const BASE_URL: &str = "inline://mail/";

/// 邮件正文的明暗偏好，等价于 CSS prefers-color-scheme。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorScheme {
    /// 浅色信纸。
    #[default]
    Light,
    /// 深色信纸。
    Dark,
}

/// 渲染视口。宽度和高度都按物理像素给出，排版尺寸由 scale_factor 换算。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportSpec {
    /// 画布宽度（物理像素）。
    pub width: u32,
    /// 画布高度（物理像素）。当前只渲染这一块可见区域，内容更高时由调用方分块。
    pub height: u32,
    /// 系统 DPI 缩放与阅读器字号缩放相乘后的总缩放。
    pub scale_factor: f32,
    /// 明暗偏好。
    pub color_scheme: ColorScheme,
    /// 纵向滚动位置（CSS px），画布从该位置开始绘制。
    pub scroll_y: f32,
}

impl Default for ViewportSpec {
    fn default() -> Self {
        Self {
            width: 800,
            height: 1200,
            scale_factor: 1.0,
            color_scheme: ColorScheme::Light,
            scroll_y: 0.0,
        }
    }
}

/// 调用方传入的内存图片。
#[derive(Debug, Clone)]
pub struct InlineImage {
    /// 正文里引用这张图片的 URL，必须与解析后的 URL 完全一致。
    ///
    /// 支持 cid:、data: 和 inline: 三种 scheme；相对路径会被解析成
    /// inline://mail/<path>，也可以直接用它作为 key。
    pub url: String,
    /// 声明的 mime，只接受 png / jpeg / gif / webp / bmp，且必须与图片头一致。
    pub mime: String,
    /// 图片编码后的原始字节。
    pub bytes: Vec<u8>,
}

/// 渲染预算。所有上限都按"超出即拒绝"处理，不会截断后继续渲染。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderLimits {
    /// HTML 字节数上限。
    pub max_html_bytes: usize,
    /// 单张图片字节数上限。
    pub max_image_bytes: usize,
    /// 所有图片字节数之和上限。
    pub max_total_image_bytes: usize,
    /// 单张图片宽或高上限（像素）。
    pub max_image_dimension: u32,
    /// 单张图片像素数上限。
    pub max_image_pixels: u64,
    /// 画布像素数上限（宽 × 高）。
    pub max_canvas_pixels: u64,
}

impl Default for RenderLimits {
    fn default() -> Self {
        Self {
            max_html_bytes: 2 * 1024 * 1024,
            max_image_bytes: 4 * 1024 * 1024,
            max_total_image_bytes: 16 * 1024 * 1024,
            max_image_dimension: 8192,
            max_image_pixels: 8_000_000,
            max_canvas_pixels: 16_000_000,
        }
    }
}

/// 一次渲染请求。
#[derive(Debug, Clone)]
pub struct RenderRequest {
    /// 邮件正文 HTML。调用方负责先做基础清洗（去掉脚本、表单、事件属性等）。
    pub html: String,
    /// 视口。
    pub viewport: ViewportSpec,
    /// 允许加载的内联图片表。
    pub images: Vec<InlineImage>,
    /// 预算。
    pub limits: RenderLimits,
}

/// 链接命中区域，坐标是 CSS px 的文档坐标（与滚动位置、DPI 无关）。
#[derive(Debug, Clone, PartialEq)]
pub struct LinkRect {
    /// 原始 href。
    pub href: String,
    /// 左边缘。
    pub x: f32,
    /// 上边缘。
    pub y: f32,
    /// 宽度。
    pub width: f32,
    /// 高度。
    pub height: f32,
}

/// 渲染结果。
#[derive(Debug, Clone)]
pub struct RenderOutput {
    /// 画布宽度（物理像素），与请求一致。
    pub width: u32,
    /// 画布高度（物理像素），与请求一致。
    pub height: u32,
    /// 预乘 alpha 的 RGBA8 像素，长度 width * height * 4。
    pub pixels: Vec<u8>,
    /// 文档内容高度（CSS px），用于计算滚动范围。
    pub content_height: f32,
    /// 文档中的链接。
    pub links: Vec<LinkRect>,
    /// 文档中的可选择文本索引。
    pub text_index: TextIndex,
    /// 被拦截或校验未通过的资源。
    pub blocked_resources: Vec<BlockedResource>,
}

/// 渲染失败原因。只覆盖调用方需要区分的情况；排版/绘制内部错误由 Blitz 自身处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// HTML 超过预算。
    HtmlTooLarge {
        /// 实际字节数。
        bytes: usize,
        /// 上限。
        limit: usize,
    },
    /// 视口尺寸非法（宽高为 0、超出画布预算或超过像素格式上限）。
    InvalidViewport {
        /// 请求宽度。
        width: u32,
        /// 请求高度。
        height: u32,
        /// 具体原因，供日志使用。
        reason: &'static str,
    },
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HtmlTooLarge { bytes, limit } => {
                write!(f, "HTML 过大：{bytes} 字节，上限 {limit}")
            }
            Self::InvalidViewport {
                width,
                height,
                reason,
            } => write!(f, "视口非法：{width}x{height}，{reason}"),
        }
    }
}

impl std::error::Error for RenderError {}

/// 把 HTML 排版并栅格化成 RGBA 像素。纯函数，可在任意后台线程调用。
pub fn render(request: &RenderRequest) -> Result<RenderOutput, RenderError> {
    let limits = &request.limits;
    if request.html.len() > limits.max_html_bytes {
        return Err(RenderError::HtmlTooLarge {
            bytes: request.html.len(),
            limit: limits.max_html_bytes,
        });
    }
    validate_viewport(request.viewport, limits)?;

    let (images, mut blocked) = image::prepare(request.images.as_slice(), limits);

    // 资源入口只认调用方提供的内存图片；请求响应由 Blitz 自己的 handler
    // 转成 DocumentEvent，解析完统一 drain 给文档。
    let provider = net::InlineImageProvider::new(images);
    let blocked_handle = provider.blocked_handle();

    let viewport = Viewport {
        color_scheme: match request.viewport.color_scheme {
            ColorScheme::Light => BlitzColorScheme::Light,
            ColorScheme::Dark => BlitzColorScheme::Dark,
        },
        window_size: (request.viewport.width, request.viewport.height),
        hidpi_scale: request.viewport.scale_factor,
        zoom: 1.0,
    };

    let mut document = HtmlDocument::from_html(
        &request.html,
        DocumentConfig {
            viewport: Some(viewport),
            base_url: Some(BASE_URL.to_owned()),
            net_provider: Some(Arc::new(provider) as Arc<dyn NetProvider>),
            ..Default::default()
        },
    );

    document.handle_messages();
    document.resolve(0.0);
    // CSS background-image 等样式触发的图片请求在首次 resolve 时才发出，
    // 同步资源表会立刻回包，再收一次消息并重算即可让图片在首帧生效。
    document.handle_messages();
    document.resolve(0.0);

    if request.viewport.scroll_y > 0.0 {
        document.set_viewport_scroll(Point {
            x: 0.0,
            y: request.viewport.scroll_y as f64,
        });
    }

    let content_height = document.root_element().final_layout().size.height;
    let links = collect_links(&document);
    let text_index = TextIndex::collect(&document);

    blocked.append(&mut std::mem::take(&mut *blocked_handle.lock().unwrap()));

    let scale = document.viewport().scale_f64();
    let (width, height) = (request.viewport.width, request.viewport.height);
    let mut renderer = VelloCpuImageRenderer::new(width, height);
    let mut pixels = Vec::new();
    renderer.render_to_vec(
        |scene| blitz_paint::paint_scene(scene, &mut document, scale, width, height, 0, 0),
        &mut pixels,
    );

    Ok(RenderOutput {
        width,
        height,
        pixels,
        content_height,
        links,
        text_index,
        blocked_resources: blocked,
    })
}

fn validate_viewport(viewport: ViewportSpec, limits: &RenderLimits) -> Result<(), RenderError> {
    let (width, height) = (viewport.width, viewport.height);
    let reason = if width == 0 || height == 0 {
        Some("宽高不能为 0")
    } else if width.max(height) > u16::MAX as u32 {
        // Vello CPU 内部用 u16 保存画布尺寸。
        Some("宽高超过 65535 像素")
    } else if width as u64 * height as u64 > limits.max_canvas_pixels {
        Some("画布像素数超过预算")
    } else if !(viewport.scale_factor.is_finite() && viewport.scale_factor > 0.0) {
        Some("scale_factor 非法")
    } else {
        None
    };

    match reason {
        Some(reason) => Err(RenderError::InvalidViewport {
            width,
            height,
            reason,
        }),
        None => Ok(()),
    }
}

/// 收集文档里所有带 href 的 a 元素的矩形（文档坐标，CSS px）。
fn collect_links(document: &BaseDocument) -> Vec<LinkRect> {
    let mut links = Vec::new();
    for (_, node) in document.tree().iter() {
        if !node.data.is_element_with_tag_name(&local_name!("a")) {
            continue;
        }
        let Some(href) = node.attr(local_name!("href")) else {
            continue;
        };
        if href.is_empty() {
            continue;
        }
        if let Some(link) = link_rect(document, node, href) {
            links.push(link);
        }
    }
    links
}

/// 块级链接直接用排版尺寸；内联链接在 taffy 里的尺寸是 0，要从内联文本布局里取包围盒。
fn link_rect(document: &BaseDocument, anchor: &Node, href: &str) -> Option<LinkRect> {
    let size = anchor.final_layout().size;
    if size.width > 0.0 && size.height > 0.0 {
        let position = anchor.absolute_position(0.0, 0.0);
        return Some(LinkRect {
            href: href.to_owned(),
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
        });
    }

    let root = inline_root(document, anchor)?;
    let text_layout = root.element_data()?.inline_layout_data.as_deref()?;
    let scale = text_layout.layout.scale() as f64;
    if !(scale.is_finite() && scale > 0.0) {
        return None;
    }

    let origin = root.absolute_position(0.0, 0.0);
    let padding_border = root.final_layout().padding + root.final_layout().border;
    let origin_x = origin.x as f64 + padding_border.left as f64;
    let origin_y = origin.y as f64 + padding_border.top as f64;

    let mut bounds: Option<(f64, f64, f64, f64)> = None;
    for line in text_layout.layout.lines() {
        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };
            if !is_inside(document, glyph_run.style().brush.id, anchor.id) {
                continue;
            }
            let metrics = glyph_run.run().font_metrics();
            let x0 = origin_x + glyph_run.offset() as f64 / scale;
            let x1 = x0 + glyph_run.advance() as f64 / scale;
            let baseline = origin_y + glyph_run.baseline() as f64 / scale;
            let y0 = baseline - metrics.ascent as f64 / scale;
            let y1 = baseline + metrics.descent as f64 / scale;
            bounds = Some(match bounds {
                Some((left, top, right, bottom)) => {
                    (left.min(x0), top.min(y0), right.max(x1), bottom.max(y1))
                }
                None => (x0, y0, x1, y1),
            });
        }
    }

    let (left, top, right, bottom) = bounds?;
    Some(LinkRect {
        href: href.to_owned(),
        x: left as f32,
        y: top as f32,
        width: (right - left) as f32,
        height: (bottom - top) as f32,
    })
}

/// 从节点向上找到最近的内联布局根。
fn inline_root<'doc>(document: &'doc BaseDocument, node: &'doc Node) -> Option<&'doc Node> {
    let mut current = node;
    loop {
        if current.flags.is_inline_root() {
            return Some(current);
        }
        current = document.get_node(current.parent?)?;
    }
}

/// node_id 是否就是 ancestor_id 本身或其后代（链接里嵌套 span 时文字 run 记在内层节点上）。
fn is_inside(document: &BaseDocument, node_id: NodeId, ancestor_id: NodeId) -> bool {
    let mut current = document.get_node(node_id);
    while let Some(node) = current {
        if node.id == ancestor_id {
            return true;
        }
        current = node.parent.and_then(|parent| document.get_node(parent));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut buf = Vec::new();
        let img = ::image::RgbaImage::from_pixel(width, height, ::image::Rgba(rgba));
        img.write_to(
            &mut std::io::Cursor::new(&mut buf),
            ::image::ImageFormat::Png,
        )
        .unwrap();
        buf
    }

    #[test]
    fn renders_inline_mapped_img_and_css_background_while_keeping_styles() {
        let html = r#"<!DOCTYPE html>
<html>
<head><style>
  body { margin: 0; background: #101010; }
  .bg { width: 24px; height: 24px; background-image: url("inline://mail/remote-1"); }
</style></head>
<body>
  <img src="inline://mail/remote-0" width="20" height="20">
  <div class="bg"></div>
  <img src="inline://mail/missing" width="10" height="10">
</body>
</html>"#;
        let output = render(&RenderRequest {
            html: html.to_owned(),
            viewport: ViewportSpec {
                width: 100,
                height: 100,
                scale_factor: 1.0,
                color_scheme: ColorScheme::Dark,
                scroll_y: 0.0,
            },
            images: vec![
                InlineImage {
                    url: "inline://mail/remote-0".to_owned(),
                    mime: "image/png".to_owned(),
                    bytes: solid_png(20, 20, [255, 0, 0, 255]),
                },
                InlineImage {
                    url: "inline://mail/remote-1".to_owned(),
                    mime: "image/png".to_owned(),
                    bytes: solid_png(24, 24, [0, 255, 0, 255]),
                },
            ],
            limits: RenderLimits::default(),
        })
        .unwrap();

        // <img> 占 20px + .bg 占 24px + 缺失占位，内容高度应至少覆盖前两块图。
        assert!(output.content_height >= 44.0);
        // 像素中既有背景色 #101010，也有红图与绿图。
        let has_red = output
            .pixels
            .chunks_exact(4)
            .any(|px| px[0] > 240 && px[1] < 20 && px[2] < 20 && px[3] > 240);
        let has_green = output
            .pixels
            .chunks_exact(4)
            .any(|px| px[0] < 20 && px[1] > 240 && px[2] < 20 && px[3] > 240);
        assert!(
            has_red,
            "expected red pixels from inline://mail/remote-0 img"
        );
        assert!(
            has_green,
            "expected green pixels from inline://mail/remote-1 css background-image"
        );
    }
}
