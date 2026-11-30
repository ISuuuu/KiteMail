//! Blitz 正文（实验功能）：后台离屏渲染一帧正文图像，主窗口按图显示。
//!
//! 生命周期与现有 WebView2 正文一致：切信、改主题 / 缩放 / DPI 都会换 key，
//! 旧 key 在途的结果按请求编号丢弃。预检不通过或后台渲染失败时，本模块只负责
//! 记录失败 key 并让调用方退回 GPUI 简化正文；Toast 与日志在 `HylkiApp` 里发出。
//!
//! 首期按固定逻辑宽度排版，整封正文渲染成一张图，垂直滚动交给外层容器；
//! 长正文超过画布预算时按 `resource_limit` 回退。

use std::sync::Arc;
use std::time::Instant;

use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::{
    div, px, Context, ImageSource, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, StyledImage as _,
};
use kitemail_mail_core::config::MailBodyRenderer;
use kitemail_mail_core::mail_body;

use crate::mail_renderer::{BlitzFallbackReason, MailBodyKey};
use crate::theme;
use crate::HylkiApp;

/// 正文排版用的逻辑宽度（CSS px）。首期固定，避免在布局阶段才能确定可用宽度。
pub(crate) const BODY_CSS_WIDTH: f32 = 680.0;

/// 单张正文图允许的最大内容高度（CSS px），超过按资源超限回退，避免一张图占满内存。
const MAX_BODY_CSS_HEIGHT: f32 = 5000.0;

/// 当前可展示的 Blitz 正文帧。
pub(crate) struct BlitzBody {
    /// 渲染请求编号（邮件、正文版本、外观、宽度、DPI 的哈希）。
    pub(crate) key: u64,
    /// 已编码的像素；`img()` 会在绘制时按当前渲染器栅格化。
    pub(crate) image: Arc<gpui_kit::Image>,
    /// 排版逻辑宽度（CSS px）。
    pub(crate) css_width: f32,
    /// 内容高度（CSS px）。
    pub(crate) css_height: f32,
    /// 链接命中矩形，坐标是 CSS px 的文档坐标。
    pub(crate) links: Vec<blitz_render::LinkRect>,
}

/// 调用方根据它决定正文走 Blitz、等待还是已经回退。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlitzView {
    /// 当前帧已就绪。
    Show,
    /// 后台正在渲染。
    Pending,
    /// 预检或渲染失败，已回退到 GPUI 简化正文。
    Fallback,
}

/// 后台渲染结果。
struct Rendered {
    bmp: Vec<u8>,
    css_height: f32,
    links: Vec<blitz_render::LinkRect>,
}

/// 渲染任务输入。全部字段都可跨线程移动。
struct Job {
    html: String,
    images: Vec<blitz_render::InlineImage>,
    /// 画布宽度（物理像素）。
    width_px: u32,
    /// 物理像素 / CSS 像素。
    scale: f32,
    /// 信纸背景色，用于把预乘 alpha 的像素合成成不透明图。
    background: (u8, u8, u8),
    dark: bool,
}

/// 单封正文的渲染引擎选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyRoute {
    /// 原生 GPUI 正文（正文不可渲染，或需要显示已授权的远程图片）。
    Native,
    /// 离屏 Blitz 渲染；不兼容或渲染失败时由 `BlitzView::Fallback` 回到 GPUI。
    Blitz,
    /// WebView2 文档。
    Webview2,
}

/// 三路选择：有效引擎、正文资格与远程图片授权。
///
/// 已授权的远图交给原生正文（沿用现有图片授权与计费策略）；未授权时仍尝试
/// Blitz，由预处理和资源入口拦截外部请求。外链样式和字体不算原生远图，
/// 一并留给 Blitz 拦截。
pub(crate) fn body_route(
    renderer: MailBodyRenderer,
    html: Option<&str>,
    eligible: bool,
    remote_images_allowed: bool,
) -> BodyRoute {
    if !eligible {
        return BodyRoute::Native;
    }
    if renderer.resolve() != MailBodyRenderer::Blitz {
        return BodyRoute::Webview2;
    }
    if remote_images_allowed && html.is_some_and(mail_body::has_native_remote_images) {
        return BodyRoute::Native;
    }
    BodyRoute::Blitz
}

/// 计算渲染请求编号；外观、宽度与 DPI 变化都要重新渲染。
pub(crate) fn request_key(
    message_id: u32,
    revision: u64,
    dark: bool,
    zoom_percent: u32,
    dpi: f32,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    message_id.hash(&mut hasher);
    revision.hash(&mut hasher);
    dark.hash(&mut hasher);
    zoom_percent.hash(&mut hasher);
    dpi.to_bits().hash(&mut hasher);
    hasher.finish()
}

/// 取当前帧，必要时启动后台渲染。
pub(crate) fn request_body(
    app: &mut HylkiApp,
    key: u64,
    message_id: u32,
    revision: u64,
    html: &str,
    dark: bool,
    zoom_percent: u32,
    dpi: f32,
    cx: &mut Context<HylkiApp>,
) -> BlitzView {
    if app
        .reader_blitz
        .as_ref()
        .is_some_and(|body| body.key == key)
    {
        return BlitzView::Show;
    }
    if app.reader_blitz_failed == Some(key) {
        return BlitzView::Fallback;
    }
    if app.reader_blitz_request == Some(key) {
        return BlitzView::Pending;
    }

    // 预检：超出预算或命中已知排版缺口直接回退，不进入后台渲染。
    let prepared = mail_body::preprocess_for_blitz(html);
    if prepared.over_budget {
        return app.blitz_fallback(
            key,
            message_id,
            revision,
            BlitzFallbackReason::ResourceLimit,
            0,
            cx,
        );
    }
    let scale = (dpi * (zoom_percent.clamp(50, 250) as f32) / 100.0).max(0.5);
    let background = theme::reader_body_colors(dark).0.to_rgb();
    let job = Job {
        html: prepared.html.clone(),
        images: inline_images(&prepared.html),
        width_px: (BODY_CSS_WIDTH * scale).round().max(1.0) as u32,
        scale,
        background: (
            (background.r * 255.0).round().clamp(0.0, 255.0) as u8,
            (background.g * 255.0).round().clamp(0.0, 255.0) as u8,
            (background.b * 255.0).round().clamp(0.0, 255.0) as u8,
        ),
        dark,
    };

    app.reader_blitz_request = Some(key);
    let started = Instant::now();
    let handle = cx
        .background_executor()
        .spawn(async move { render_job(job) });
    cx.spawn(async move |this, cx| {
        let result = handle.await;
        let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let _ = this.update(cx, |app, cx| {
            app.finish_blitz_body(key, message_id, revision, result, elapsed_ms, cx);
        });
    })
    .detach();
    BlitzView::Pending
}

impl HylkiApp {
    /// 后台渲染结束：按请求编号决定更新正文还是丢弃。
    fn finish_blitz_body(
        &mut self,
        key: u64,
        message_id: u32,
        revision: u64,
        result: Result<Rendered, BlitzFallbackReason>,
        elapsed_ms: u64,
        cx: &mut Context<Self>,
    ) {
        if crate::mail_renderer::should_discard_result(self.reader_blitz_request.unwrap_or(0), key)
        {
            return;
        }
        self.reader_blitz_request = None;
        match result {
            Ok(rendered) => {
                self.reader_blitz = Some(BlitzBody {
                    key,
                    image: Arc::new(gpui_kit::Image::from_bytes(
                        gpui_kit::ImageFormat::Bmp,
                        rendered.bmp,
                    )),
                    css_width: BODY_CSS_WIDTH,
                    css_height: rendered.css_height,
                    links: rendered.links,
                });
                cx.notify();
            }
            Err(reason) => {
                let _ = self.blitz_fallback(key, message_id, revision, reason, elapsed_ms, cx);
            }
        }
    }

    /// 记录失败 key 并发出回退提示；同一份正文只提示一次。
    fn blitz_fallback(
        &mut self,
        key: u64,
        message_id: u32,
        revision: u64,
        reason: BlitzFallbackReason,
        elapsed_ms: u64,
        cx: &mut Context<Self>,
    ) -> BlitzView {
        self.reader_blitz_request = None;
        self.reader_blitz_failed = Some(key);
        let dedup_key = MailBodyKey::new(message_id.to_string(), revision);
        if self.reader_blitz_dedup.allow(&dedup_key) {
            self.push_blitz_fallback_toast(reason, elapsed_ms, cx);
        }
        BlitzView::Fallback
    }
}

/// 正文图像与链接热区（调用方保证当前帧存在且 key 匹配）。
pub(crate) fn render_body(
    app: &HylkiApp,
    zoom_percent: u32,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let Some(body) = app.reader_blitz.as_ref() else {
        return div().into_any_element();
    };
    let zoom = (zoom_percent.clamp(50, 250) as f32) / 100.0;
    let width = px(body.css_width * zoom);
    let height = px(body.css_height.max(1.0) * zoom);

    let image = gpui_kit::img(ImageSource::Image(body.image.clone()))
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .w(width)
        .h(height)
        .object_fit(ObjectFit::Fill);

    let mut frame = div().relative().w(width).h(height).child(image);
    for (index, link) in body.links.iter().enumerate() {
        let href = SharedString::from(link.href.clone());
        let weak = cx.entity().downgrade();
        frame = frame.child(
            div()
                .id(("blitz-link", index))
                .absolute()
                .left(px(link.x * zoom))
                .top(px(link.y * zoom))
                .w(px(link.width * zoom))
                .h(px(link.height * zoom))
                .on_click(move |event, _window, cx| {
                    HylkiApp::open_clicked_mail_link(&weak, &href, event, cx);
                }),
        );
    }

    div()
        .id("reader-blitz-scroll")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scrollbar()
        .child(frame)
        .into_any_element()
}

/// 在后台线程完成两遍渲染：先量内容高度，再按实际高度出图并合成背景。
fn render_job(job: Job) -> Result<Rendered, BlitzFallbackReason> {
    let limits = blitz_render::RenderLimits {
        max_canvas_pixels: 20_000_000,
        ..Default::default()
    };
    let probe = blitz_render::render(&blitz_render::RenderRequest {
        html: job.html.clone(),
        viewport: blitz_render::ViewportSpec {
            width: job.width_px,
            height: (job.width_px as f32 * 0.75).round().max(1.0) as u32,
            scale_factor: job.scale,
            color_scheme: if job.dark {
                blitz_render::ColorScheme::Dark
            } else {
                blitz_render::ColorScheme::Light
            },
            scroll_y: 0.0,
        },
        images: job.images.clone(),
        limits,
    })
    .map_err(map_error)?;

    let css_height = probe.content_height.max(1.0);
    if css_height > MAX_BODY_CSS_HEIGHT {
        return Err(BlitzFallbackReason::ResourceLimit);
    }
    let height_px = (css_height * job.scale).ceil() as u32 + 2;

    let output = blitz_render::render(&blitz_render::RenderRequest {
        html: job.html,
        viewport: blitz_render::ViewportSpec {
            width: job.width_px,
            height: height_px,
            scale_factor: job.scale,
            color_scheme: if job.dark {
                blitz_render::ColorScheme::Dark
            } else {
                blitz_render::ColorScheme::Light
            },
            scroll_y: 0.0,
        },
        images: job.images,
        limits,
    })
    .map_err(map_error)?;

    let bmp =
        bmp_from_premultiplied_rgba(output.width, output.height, &output.pixels, job.background)
            .ok_or(BlitzFallbackReason::RenderError)?;

    Ok(Rendered {
        bmp,
        css_height: output.content_height.max(1.0),
        links: output.links,
    })
}

/// 把渲染错误映射成回退原因码。当前只有输入超限与视口非法两类可确定原因。
fn map_error(error: blitz_render::RenderError) -> BlitzFallbackReason {
    match error {
        blitz_render::RenderError::HtmlTooLarge { .. } => BlitzFallbackReason::ResourceLimit,
        blitz_render::RenderError::InvalidViewport { .. } => BlitzFallbackReason::RenderError,
    }
}

/// 从清洗后的 HTML 里取 `data:` 内联图片，作为 Blitz 资源表。
///
/// `cid:` 图片在 MIME 阶段已被转换成 data URL，这里只按 data URL 收集；
/// 远程图片在上游判定为远图邮件，不会进入本路径。
fn inline_images(html: &str) -> Vec<blitz_render::InlineImage> {
    let mut images = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find("data:image/") {
        rest = &rest[pos..];
        let end = rest
            .find(|c: char| c == '"' || c == '\'' || c == ')' || c.is_whitespace())
            .unwrap_or(rest.len());
        let url = &rest[..end];
        rest = &rest[end..];
        if images
            .iter()
            .any(|image: &blitz_render::InlineImage| image.url == url)
        {
            continue;
        }
        let Ok(data) = data_url::DataUrl::process(url) else {
            continue;
        };
        let Ok((bytes, _)) = data.decode_to_vec() else {
            continue;
        };
        let mime = format!("{}/{}", data.mime_type().type_, data.mime_type().subtype);
        if bytes.len() > mail_body::BLITZ_MAX_INLINE_IMAGE_BYTES {
            continue;
        }
        images.push(blitz_render::InlineImage {
            url: url.to_owned(),
            mime,
            bytes,
        });
        if images.len() >= mail_body::BLITZ_MAX_INLINE_IMAGES {
            break;
        }
    }
    images
}

/// 把预乘 alpha 的 RGBA 合成到信纸背景上，打包成 32 位 BGRA 未压缩 BMP。
fn bmp_from_premultiplied_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    background: (u8, u8, u8),
) -> Option<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if rgba.len() != expected || width == 0 || height == 0 {
        return None;
    }
    let total_size = 54u32.checked_add(u32::try_from(expected).ok()?)?;
    let mut bmp = Vec::with_capacity(total_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&total_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&54u32.to_le_bytes());
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&(width as i32).to_le_bytes());
    // 负高度表示 top-down 行序，与 Vello 输出一致。
    bmp.extend_from_slice(&(-(height as i32)).to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&32u16.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&(expected as u32).to_le_bytes());
    bmp.extend_from_slice(&[0u8; 16]);
    let (bg_r, bg_g, bg_b) = (
        background.0 as u32,
        background.1 as u32,
        background.2 as u32,
    );
    bmp.reserve(expected);
    for pixel in rgba.chunks_exact(4) {
        let alpha = pixel[3] as u32;
        let inv = 255 - alpha;
        let r = (pixel[0] as u32 + bg_r * inv / 255).min(255) as u8;
        let g = (pixel[1] as u32 + bg_g * inv / 255).min(255) as u8;
        let b = (pixel[2] as u32 + bg_b * inv / 255).min(255) as u8;
        bmp.push(b);
        bmp.push(g);
        bmp.push(r);
        bmp.push(255);
    }
    Some(bmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = "<p>hello</p>";
    const REMOTE: &str = r#"<p><img src="https://example.com/a.png"></p>"#;
    const CSS_ONLY: &str = "<link rel=\"stylesheet\" href=\"https://example.com/a.css\"><style>p{background:url(https://example.com/b.png)}</style><p>x</p>";

    #[test]
    fn engine_choice_follows_effective_renderer() {
        assert_eq!(
            body_route(MailBodyRenderer::FollowDefault, Some(PLAIN), true, false),
            BodyRoute::Webview2
        );
        assert_eq!(
            body_route(MailBodyRenderer::Webview2, Some(PLAIN), true, false),
            BodyRoute::Webview2
        );
        assert_eq!(
            body_route(MailBodyRenderer::Blitz, Some(PLAIN), true, false),
            BodyRoute::Blitz
        );
    }

    #[test]
    fn ineligible_body_stays_native_in_every_engine() {
        for renderer in [
            MailBodyRenderer::FollowDefault,
            MailBodyRenderer::Blitz,
            MailBodyRenderer::Webview2,
        ] {
            assert_eq!(
                body_route(renderer, Some(PLAIN), false, true),
                BodyRoute::Native
            );
            assert_eq!(body_route(renderer, None, false, true), BodyRoute::Native);
        }
    }

    #[test]
    fn blitz_hands_allowed_remote_images_to_native() {
        // 未授权：仍走 Blitz，外链由预处理和资源入口拦截。
        assert_eq!(
            body_route(MailBodyRenderer::Blitz, Some(REMOTE), true, false),
            BodyRoute::Blitz
        );
        // 已授权：交回 GPUI 原生正文加载图片。
        assert_eq!(
            body_route(MailBodyRenderer::Blitz, Some(REMOTE), true, true),
            BodyRoute::Native
        );
        // WebView2 引擎不参与这三路分流。
        assert_eq!(
            body_route(MailBodyRenderer::Webview2, Some(REMOTE), true, true),
            BodyRoute::Webview2
        );
    }

    #[test]
    fn external_stylesheet_or_css_url_stays_in_blitz() {
        assert_eq!(
            body_route(MailBodyRenderer::Blitz, Some(CSS_ONLY), true, true),
            BodyRoute::Blitz
        );
    }
}
