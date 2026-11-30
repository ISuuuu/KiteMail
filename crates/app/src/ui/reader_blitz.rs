//! Blitz 正文（实验功能）：后台离屏渲染一帧正文图像，主窗口按图显示。
//!
//! 生命周期与现有 WebView2 正文一致：切信、改主题 / 缩放 / DPI 都会换 key，
//! 旧 key 在途的结果按请求编号丢弃。预检不通过或后台渲染失败时，本模块只负责
//! 记录失败 key 并让调用方退回 GPUI 简化正文；Toast 与日志在 `HylkiApp` 里发出。
//!
//! 首期按固定逻辑宽度排版，整封正文渲染成一张图，垂直滚动交给外层容器；
//! 长正文超过画布预算时按 `resource_limit` 回退。

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::{
    div, px, Context, ImageSource, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, ObjectFit, ParentElement, Pixels, Point, SharedString,
    StatefulInteractiveElement, Styled, StyledImage as _, Window,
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
    /// 渲染请求编号（邮件、正文版本、外观、宽度、DPI、远图授权的哈希）。
    pub(crate) key: u64,
    /// 该帧对应的邮件 ID 与正文版本，用于同一封邮件重绘期间保留旧帧避免白屏闪烁。
    pub(crate) message_id: u32,
    pub(crate) revision: u64,
    /// 已编码的像素；`img()` 会在绘制时按当前渲染器栅格化。
    pub(crate) image: Arc<gpui_kit::Image>,
    /// 排版逻辑宽度（CSS px）。
    pub(crate) css_width: f32,
    /// 内容高度（CSS px）。
    pub(crate) css_height: f32,
    /// 链接命中矩形，坐标是 CSS px 的文档坐标。
    pub(crate) links: Vec<blitz_render::LinkRect>,
    /// 可选择文本索引。
    pub(crate) text_index: Arc<blitz_render::TextIndex>,
    /// 最近一次绘制时画框左上角在窗口中的坐标，用于鼠标坐标换算。
    pub(crate) frame_origin: Rc<Cell<Option<Point<Pixels>>>>,
}

/// Blitz 正文的文本选区与拖拽状态。
#[derive(Default)]
pub(crate) struct BlitzSelectionState {
    body_key: u64,
    anchor: Option<(f32, f32)>,
    dragging: bool,
    moved: bool,
    press_window_pos: Option<Point<Pixels>>,
    selection: Option<blitz_render::TextSelection>,
}

impl BlitzSelectionState {
    fn active_selection(&self, body_key: u64) -> Option<&blitz_render::TextSelection> {
        (self.body_key == body_key)
            .then_some(self.selection.as_ref())
            .flatten()
            .filter(|sel| !sel.is_empty())
    }

    pub(crate) fn should_suppress_link_click(&self, body_key: u64) -> bool {
        self.body_key == body_key
            && (self.moved || self.selection.as_ref().is_some_and(|s| !s.is_empty()))
    }

    fn clear(&mut self) {
        self.anchor = None;
        self.dragging = false;
        self.moved = false;
        self.press_window_pos = None;
        self.selection = None;
    }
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
    text_index: blitz_render::TextIndex,
}

/// 渲染任务输入。全部字段都可跨线程移动。
struct Job {
    html: String,
    images: Vec<blitz_render::InlineImage>,
    remote_images: Vec<mail_body::RemoteImageRef>,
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
    /// 原生 GPUI 正文（正文不可渲染，或失败回退）。
    Native,
    /// 离屏 Blitz 渲染；不兼容或渲染失败时由 `BlitzView::Fallback` 回到 GPUI。
    Blitz,
    /// WebView2 文档。
    Webview2,
}

/// 三路选择：正文资格与有效引擎。
///
/// 无论是否允许远程图片，可渲染的 HTML 在 Blitz 模式下都留在 Blitz：
/// 未授权时拦截外链，已授权时在后台代取远图并保留完整 CSS 样式排版。
pub(crate) fn body_route(renderer: MailBodyRenderer, eligible: bool) -> BodyRoute {
    if !eligible {
        return BodyRoute::Native;
    }
    if renderer.resolve() != MailBodyRenderer::Blitz {
        return BodyRoute::Webview2;
    }
    BodyRoute::Blitz
}

/// 计算渲染请求编号；外观、宽度、DPI 与远程图片放行状态变化都要重新渲染。
pub(crate) fn request_key(
    message_id: u32,
    revision: u64,
    dark: bool,
    zoom_percent: u32,
    dpi: f32,
    allow_remote_images: bool,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    message_id.hash(&mut hasher);
    revision.hash(&mut hasher);
    dark.hash(&mut hasher);
    zoom_percent.hash(&mut hasher);
    dpi.to_bits().hash(&mut hasher);
    allow_remote_images.hash(&mut hasher);
    hasher.finish()
}

/// 取当前帧，必要时启动后台渲染。
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_body(
    app: &mut HylkiApp,
    key: u64,
    message_id: u32,
    revision: u64,
    html: &str,
    dark: bool,
    zoom_percent: u32,
    dpi: f32,
    allow_remote_images: bool,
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
        return pending_view(app.reader_blitz.as_ref(), message_id, revision);
    }

    // 预检：超出预算直接回退，不进入后台渲染。
    let prepared = mail_body::preprocess_for_blitz_with_options(html, allow_remote_images);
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
    let images = inline_images(&prepared.html);
    let job = Job {
        html: prepared.html,
        images,
        remote_images: prepared.remote_images,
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
    pending_view(app.reader_blitz.as_ref(), message_id, revision)
}

/// 后台重新渲染期间：同一封邮件（如点「显示本次图片」、改主题/缩放）继续展示上一帧，
/// 切到其他邮件时再显示空白加载占位，避免页面先闪白再出图。
fn pending_view(current: Option<&BlitzBody>, message_id: u32, revision: u64) -> BlitzView {
    if current.is_some_and(|body| body.message_id == message_id && body.revision == revision) {
        BlitzView::Show
    } else {
        BlitzView::Pending
    }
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
                    message_id,
                    revision,
                    image: Arc::new(gpui_kit::Image::from_bytes(
                        gpui_kit::ImageFormat::Bmp,
                        rendered.bmp,
                    )),
                    css_width: BODY_CSS_WIDTH,
                    css_height: rendered.css_height,
                    links: rendered.links,
                    text_index: Arc::new(rendered.text_index),
                    frame_origin: Rc::new(Cell::new(None)),
                });
                if self.reader_blitz_selection.body_key != key {
                    self.reader_blitz_selection.body_key = key;
                    self.reader_blitz_selection.clear();
                }
                cx.notify();
            }
            Err(reason) => {
                let _ = self.blitz_fallback(key, message_id, revision, reason, elapsed_ms, cx);
                cx.notify();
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

    fn blitz_doc_point(&self, window_pos: Point<Pixels>, zoom: f32) -> Option<(u64, f32, f32)> {
        let body = self.reader_blitz.as_ref()?;
        let origin = body.frame_origin.get()?;
        let x = ((window_pos.x - origin.x).as_f32() / zoom).clamp(0.0, body.css_width);
        let y = ((window_pos.y - origin.y).as_f32() / zoom).clamp(0.0, body.css_height);
        Some((body.key, x, y))
    }

    fn blitz_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        zoom: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reader_blitz_focus.focus(window, cx);
        let Some((key, doc_x, doc_y)) = self.blitz_doc_point(event.position, zoom) else {
            return;
        };
        let Some(body) = self.reader_blitz.as_ref() else {
            return;
        };
        self.reader_blitz_selection.body_key = key;
        self.reader_blitz_selection.clear();
        self.reader_blitz_selection.press_window_pos = Some(event.position);

        if event.click_count >= 3 {
            self.reader_blitz_selection.selection = Some(body.text_index.select_line(doc_x, doc_y));
        } else if event.click_count == 2 {
            self.reader_blitz_selection.selection = Some(body.text_index.select_word(doc_x, doc_y));
        } else {
            self.reader_blitz_selection.anchor = Some((doc_x, doc_y));
            self.reader_blitz_selection.dragging = true;
        }
        cx.notify();
    }

    fn blitz_mouse_move(&mut self, event: &MouseMoveEvent, zoom: f32, cx: &mut Context<Self>) {
        if !self.reader_blitz_selection.dragging {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.reader_blitz_selection.dragging = false;
            return;
        }
        let Some((key, doc_x, doc_y)) = self.blitz_doc_point(event.position, zoom) else {
            return;
        };
        if self.reader_blitz_selection.body_key != key {
            self.reader_blitz_selection.dragging = false;
            return;
        }
        let Some((ax, ay)) = self.reader_blitz_selection.anchor else {
            return;
        };
        if let Some(press_pos) = self.reader_blitz_selection.press_window_pos {
            let dx = (event.position.x - press_pos.x).as_f32();
            let dy = (event.position.y - press_pos.y).as_f32();
            if dx * dx + dy * dy > 16.0 {
                self.reader_blitz_selection.moved = true;
            }
        }
        let Some(body) = self.reader_blitz.as_ref() else {
            return;
        };
        self.reader_blitz_selection.selection =
            Some(body.text_index.select_range(ax, ay, doc_x, doc_y));
        cx.notify();
    }

    fn blitz_mouse_up(&mut self, _cx: &mut Context<Self>) {
        self.reader_blitz_selection.dragging = false;
    }

    fn reader_blitz_selected_text(&self) -> Option<String> {
        let body = self.reader_blitz.as_ref()?;
        self.reader_blitz_selection
            .active_selection(body.key)
            .map(|sel| sel.text.clone())
    }

    fn select_all_blitz_body(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(body) = self.reader_blitz.as_ref() else {
            return false;
        };
        self.reader_blitz_selection.body_key = body.key;
        self.reader_blitz_selection.clear();
        self.reader_blitz_selection.selection = Some(body.text_index.select_all());
        cx.notify();
        true
    }

    fn clear_blitz_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(body) = self.reader_blitz.as_ref() else {
            return false;
        };
        if self
            .reader_blitz_selection
            .active_selection(body.key)
            .is_none()
        {
            return false;
        }
        self.reader_blitz_selection.clear();
        cx.notify();
        true
    }
}

/// 正文图像、文本选区与链接热区（调用方保证当前帧存在且 key 匹配）。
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
    let body_key = body.key;
    let frame_origin = body.frame_origin.clone();
    let selection_bg = theme::palette_for(app.theme_id, app.dark_mode)
        .accent
        .opacity(0.28);

    let image = gpui_kit::img(ImageSource::Image(body.image.clone()))
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .w(width)
        .h(height)
        .object_fit(ObjectFit::Fill);

    let origin_tracker = gpui_kit::canvas(
        move |bounds, _, _| {
            frame_origin.set(Some(bounds.origin));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .left(px(0.0))
    .top(px(0.0))
    .w(width)
    .h(height);

    let mut frame = div()
        .id("reader-blitz-frame")
        .relative()
        .w(width)
        .h(height)
        .cursor_text()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                this.blitz_mouse_down(event, zoom, window, cx);
            }),
        )
        .on_mouse_move(
            cx.listener(move |this, event: &MouseMoveEvent, _window, cx| {
                this.blitz_mouse_move(event, zoom, cx);
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _event, _window, cx| {
                this.blitz_mouse_up(cx);
            }),
        )
        .child(origin_tracker)
        .child(image);

    if let Some(selection) = app.reader_blitz_selection.active_selection(body_key) {
        for rect in &selection.rects {
            frame = frame.child(
                div()
                    .absolute()
                    .left(px(rect.x * zoom))
                    .top(px(rect.y * zoom))
                    .w(px(rect.width * zoom))
                    .h(px(rect.height * zoom))
                    .bg(selection_bg),
            );
        }
    }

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
                .cursor_pointer()
                .on_click(move |event, _window, cx| {
                    let suppressed = weak.upgrade().is_some_and(|app| {
                        app.read(cx)
                            .reader_blitz_selection
                            .should_suppress_link_click(body_key)
                    });
                    if !suppressed {
                        HylkiApp::open_clicked_mail_link(&weak, &href, event, cx);
                    }
                }),
        );
    }

    div()
        .id("reader-blitz-scroll")
        .track_focus(&app.reader_blitz_focus)
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
            let mods = &event.keystroke.modifiers;
            let action_mod = mods.control || mods.platform;
            if action_mod
                && !mods.alt
                && !mods.shift
                && event.keystroke.key.eq_ignore_ascii_case("c")
            {
                if let Some(text) = this.reader_blitz_selected_text() {
                    this.copy_text_to_clipboard(text, cx);
                    cx.stop_propagation();
                }
            } else if action_mod
                && !mods.alt
                && !mods.shift
                && event.keystroke.key.eq_ignore_ascii_case("a")
            {
                if this.select_all_blitz_body(cx) {
                    cx.stop_propagation();
                }
            } else if event.keystroke.key == "escape" && this.clear_blitz_selection(cx) {
                cx.stop_propagation();
            }
        }))
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scrollbar()
        .child(frame)
        .into_any_element()
}

/// 在后台线程完成远程图片拉取与两遍渲染：先量内容高度，再按实际高度出图并合成背景。
fn render_job(mut job: Job) -> Result<Rendered, BlitzFallbackReason> {
    if !job.remote_images.is_empty() {
        let remaining = mail_body::BLITZ_MAX_INLINE_IMAGES.saturating_sub(job.images.len());
        if remaining > 0 {
            job.images
                .extend(fetch_remote_images(&job.remote_images, remaining));
        }
    }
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
        text_index: output.text_index,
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

/// 并发拉取已授权的远程图片并按头部嗅探格式；单张失败时静默跳过，不中断正文渲染。
fn fetch_remote_images(
    refs: &[mail_body::RemoteImageRef],
    max_count: usize,
) -> Vec<blitz_render::InlineImage> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    const MAX_CONCURRENT_FETCHES: usize = 6;

    let limit = refs.len().min(max_count);
    if limit == 0 {
        return Vec::new();
    }
    let slice = &refs[..limit];
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<blitz_render::InlineImage>>> =
        Mutex::new(vec![None; slice.len()]);

    let workers = slice.len().min(MAX_CONCURRENT_FETCHES);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                if idx >= slice.len() {
                    break;
                }
                let item = &slice[idx];
                let Ok((status, _content_type, bytes)) =
                    kitemail_mail_core::remote_http::fetch_remote_image(&item.remote_url)
                else {
                    continue;
                };
                if !(200..300).contains(&status)
                    || bytes.is_empty()
                    || bytes.len() > mail_body::BLITZ_MAX_INLINE_IMAGE_BYTES
                {
                    continue;
                }
                let Some(mime) = sniff_image_mime(&bytes) else {
                    continue;
                };
                if let Ok(mut guard) = results.lock() {
                    guard[idx] = Some(blitz_render::InlineImage {
                        url: item.inline_url.clone(),
                        mime: mime.to_owned(),
                        bytes,
                    });
                }
            });
        }
    });

    results
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .collect()
}

fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"BM") {
        return Some("image/bmp");
    }
    None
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

    #[test]
    fn engine_choice_follows_effective_renderer() {
        assert_eq!(
            body_route(MailBodyRenderer::FollowDefault, true),
            BodyRoute::Webview2
        );
        assert_eq!(
            body_route(MailBodyRenderer::Webview2, true),
            BodyRoute::Webview2
        );
        assert_eq!(body_route(MailBodyRenderer::Blitz, true), BodyRoute::Blitz);
    }

    #[test]
    fn ineligible_body_stays_native_in_every_engine() {
        for renderer in [
            MailBodyRenderer::FollowDefault,
            MailBodyRenderer::Blitz,
            MailBodyRenderer::Webview2,
        ] {
            assert_eq!(body_route(renderer, false), BodyRoute::Native);
        }
    }

    #[test]
    fn request_key_changes_when_remote_images_allowed_changes() {
        let blocked = request_key(10, 1, false, 100, 1.0, false);
        let allowed = request_key(10, 1, false, 100, 1.0, true);
        assert_ne!(blocked, allowed);
    }

    #[test]
    fn sniffs_supported_image_formats() {
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_image_mime(b"GIF89a..."), Some("image/gif"));
        assert_eq!(sniff_image_mime(b"RIFF1234WEBP"), Some("image/webp"));
        assert_eq!(sniff_image_mime(b"BM1234"), Some("image/bmp"));
        assert_eq!(sniff_image_mime(b"<svg></svg>"), None);
        assert_eq!(sniff_image_mime(b"<html>404</html>"), None);
    }

    #[test]
    fn pending_view_keeps_same_message_frame_without_blank_flash() {
        let frame = BlitzBody {
            key: 1,
            message_id: 42,
            revision: 3,
            image: Arc::new(gpui_kit::Image::from_bytes(
                gpui_kit::ImageFormat::Png,
                Vec::new(),
            )),
            css_width: BODY_CSS_WIDTH,
            css_height: 100.0,
            links: Vec::new(),
            text_index: Arc::new(blitz_render::TextIndex::default()),
            frame_origin: Rc::new(Cell::new(None)),
        };
        assert_eq!(pending_view(Some(&frame), 42, 3), BlitzView::Show);
        assert_eq!(pending_view(Some(&frame), 43, 3), BlitzView::Pending);
        assert_eq!(pending_view(Some(&frame), 42, 4), BlitzView::Pending);
        assert_eq!(pending_view(None, 42, 3), BlitzView::Pending);
    }
}
