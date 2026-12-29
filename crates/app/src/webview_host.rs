//! 异步 WebView2 宿主。调用方必须在创建父窗口的 STA 线程使用。
#![allow(dead_code)]

use futures::channel::mpsc as futures_mpsc;
use gpui_kit::{AsyncWindowContext, Hsla, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::RefCell,
    hash::{Hash, Hasher},
    os::windows::ffi::OsStrExt,
    rc::{Rc, Weak},
};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, CapturePreviewCompletedHandler,
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    DOMContentLoadedEventHandler, LaunchingExternalUriSchemeEventHandler,
    Microsoft::Web::WebView2::Win32::*, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler,
    TrySuspendCompletedHandler, WebMessageReceivedEventHandler, WebResourceRequestedEventHandler,
};
use windows::{
    core::{w, Interface},
    Win32::{
        Foundation::{HWND, LPARAM, RECT, WPARAM},
        Graphics::Gdi::{
            BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC,
            GetMonitorInfoW, MonitorFromRect, ReleaseDC, SelectObject, BITMAPINFO,
            BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, MONITORINFO,
            MONITOR_DEFAULTTONULL, SRCCOPY,
        },
        System::Com::{IStream, STREAM_SEEK_SET},
        UI::{
            Input::KeyboardAndMouse::{
                GetFocus, GetKeyState, SetFocus, VK_ADD, VK_BACK, VK_BROWSER_BACK,
                VK_BROWSER_FORWARD, VK_BROWSER_HOME, VK_BROWSER_REFRESH, VK_BROWSER_STOP,
                VK_CAPITAL, VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_F1, VK_F10, VK_F11, VK_F12, VK_F3,
                VK_F4, VK_F5, VK_F6, VK_HOME, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN,
                VK_MENU, VK_NUMLOCK, VK_NUMPAD0, VK_OEM_2, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PLUS,
                VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SCROLL,
                VK_SHIFT, VK_SUBTRACT,
            },
            Shell::SHCreateMemStream,
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, GetAncestor, GetForegroundWindow, GetParent,
                GetWindowRect, IsChild, IsWindow, PostMessageW, SetWindowPos, ShowWindow, GA_ROOT,
                SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE,
                WM_KEYDOWN, WM_SYSKEYDOWN, WS_CHILD, WS_CLIPCHILDREN,
            },
        },
    },
};

use crate::webview_dark as dark;

const DOCUMENT_URL: &str = "https://kitemail.invalid/reader";

fn document_url(version: u64) -> String {
    format!("{DOCUMENT_URL}/{version}")
}

fn allow_main_navigation(url: &str, version: u64) -> bool {
    url == document_url(version)
}

fn allow_frame_navigation(url: &str) -> bool {
    matches!(url, "about:srcdoc" | "about:blank")
}

pub(crate) fn parse_external_url(value: &str) -> Option<url::Url> {
    let url = url::Url::parse(value).ok()?;
    let allowed = match url.scheme() {
        "http" | "https" => {
            url.host_str().is_some() && url.username().is_empty() && url.password().is_none()
        }
        "mailto" => !url.path().is_empty(),
        _ => false,
    };
    allowed.then_some(url)
}

pub(crate) fn allowed_external_url(value: &str) -> bool {
    parse_external_url(value).is_some()
}

fn allowed_mail_image_url(value: &str, allow_remote: bool) -> bool {
    allow_remote
        && url::Url::parse(value).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        })
}

/// Apply the same URL policy to native mail images after HTML parsing.
pub(crate) fn mail_image_source(
    uri: &gpui_kit::SharedUri,
    allow_remote: bool,
) -> gpui_kit::ImageSource {
    if let Some((format, bytes)) = decode_inline_mail_image(uri.as_ref()) {
        return gpui_kit::ImageSource::Image(std::sync::Arc::new(gpui_kit::Image::from_bytes(
            format, bytes,
        )));
    }
    if allowed_mail_image_url(uri.as_ref(), allow_remote) {
        uri.clone().into()
    } else {
        gpui_kit::ImageSource::Custom(std::sync::Arc::new(|_, _| None))
    }
}

pub(crate) fn decode_inline_mail_image(value: &str) -> Option<(gpui_kit::ImageFormat, Vec<u8>)> {
    use gpui_kit::ImageFormat;

    let data = data_url::DataUrl::process(value).ok()?;
    let mime = data.mime_type();
    if mime.type_ != "image" {
        return None;
    }
    let format = match mime.subtype.as_str() {
        "png" => ImageFormat::Png,
        "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        "bmp" => ImageFormat::Bmp,
        _ => return None,
    };
    let (bytes, _) = data.decode_to_vec().ok()?;
    Some((format, bytes))
}

pub(crate) fn prepared_mail_link(value: &str, clean: bool) -> Option<String> {
    let url = parse_external_url(value)?;
    let url = if clean {
        parse_external_url(&kitemail_mail_core::link_clean::clean_link(url.as_str()))?
    } else {
        url
    };
    Some(url.into())
}

static CLEAN_LINKS_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn set_clean_links_enabled(enabled: bool) {
    CLEAN_LINKS_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn clean_links_enabled() -> bool {
    CLEAN_LINKS_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

fn decode_basic_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn encode_html_attr_value(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 在 `<a ...>` 标签内查找并净化 `href` 属性值，使悬停预览与右键复制也得到净化。
fn rewrite_anchor_tag_href(tag: &str) -> String {
    let bytes = tag.as_bytes();
    let len = bytes.len();
    // 跳过 `<a` 及其后空白
    let mut i = 2usize;
    while i < len {
        // 跳过空白
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] == b'>' || bytes[i] == b'/' {
            break;
        }
        // 读取属性名
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let attr_name = &tag[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1; // 跳过 '='
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let (val_start, val_end, quote) = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            let s = i + 1;
            let mut e = s;
            while e < len && bytes[e] != q {
                e += 1;
            }
            if e < len {
                i = e + 1;
            } else {
                i = len;
            }
            (s, e, Some(q as char))
        } else {
            let s = i;
            while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            (s, i, None)
        };
        if attr_name.eq_ignore_ascii_case("href") {
            let raw_val = &tag[val_start..val_end];
            let decoded = decode_basic_html_entities(raw_val);
            let trimmed = decoded.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                if let Some(cleaned) = prepared_mail_link(trimmed, true) {
                    let encoded = encode_html_attr_value(&cleaned);
                    let mut out = String::with_capacity(tag.len());
                    out.push_str(&tag[..val_start]);
                    if quote.is_none() && encoded.contains('"') {
                        out.push('"');
                        out.push_str(&encoded);
                        out.push('"');
                    } else {
                        out.push_str(&encoded);
                    }
                    out.push_str(&tag[val_end..]);
                    return out;
                }
            }
            break;
        }
    }
    tag.to_string()
}

/// 预先净化 HTML 中所有 `<a href="...">` 追踪参数（保留 `#` 锚点与非链接内容）。
pub(crate) fn clean_html_links(html: &str) -> String {
    if !html.contains('<') {
        return html.to_string();
    }
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut pos = 0usize;

    while pos < len {
        let Some(rel_lt) = html[pos..].find('<') else {
            out.push_str(&html[pos..]);
            break;
        };
        let lt = pos + rel_lt;
        out.push_str(&html[pos..lt]);

        if html[lt..].starts_with("<!--") {
            let end = html[lt + 4..]
                .find("-->")
                .map(|idx| lt + 4 + idx + 3)
                .unwrap_or(len);
            out.push_str(&html[lt..end]);
            pos = end;
            continue;
        }

        // 查找标签闭合 `>`（跳过引号内字符）
        let mut i = lt + 1;
        let mut quote: Option<u8> = None;
        while i < len {
            let b = bytes[i];
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None if b == b'"' || b == b'\'' => quote = Some(b),
                None if b == b'>' => {
                    i += 1;
                    break;
                }
                None => {}
            }
            i += 1;
        }
        let tag = &html[lt..i];
        let is_anchor = tag.len() >= 3
            && (bytes[lt + 1] == b'a' || bytes[lt + 1] == b'A')
            && bytes[lt + 2].is_ascii_whitespace();
        if is_anchor {
            out.push_str(&rewrite_anchor_tag_href(tag));
        } else {
            out.push_str(tag);
        }
        pos = i;
    }

    out
}

fn document_headers_for_mode(mode: DocumentMode, allow_remote_images: bool) -> String {
    let image_sources = match (mode, allow_remote_images) {
        (DocumentMode::ComposeEditor, true) => "https://kitemail.invalid data: http: https:",
        (DocumentMode::ComposeEditor, false) => "https://kitemail.invalid data:",
        (_, true) => "data: http: https:",
        (_, false) => "data:",
    };
    format!("Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; img-src {image_sources}; style-src 'unsafe-inline'; frame-src 'self'; base-uri 'none'; form-action 'none'\r\n")
}

fn document_headers(allow_remote_images: bool) -> String {
    document_headers_for_mode(DocumentMode::SingleBody, allow_remote_images)
}

fn parse_compose_inline_route(url: &str) -> Option<(u64, u32)> {
    let rest = url.strip_prefix("https://kitemail.invalid/compose-inline/")?;
    let (gen_str, id_str) = rest.split_once('/')?;
    if id_str.contains('/') {
        return None;
    }
    let session_gen = gen_str.parse::<u64>().ok()?;
    let id = id_str.parse::<u32>().ok()?;
    Some((session_gen, id))
}

fn allow_remote_request(
    url: &str,
    context: COREWEBVIEW2_WEB_RESOURCE_CONTEXT,
    allowed: bool,
    referer: &str,
    version: u64,
) -> bool {
    context == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE
        && (referer.is_empty() || referer == document_url(version))
        && allowed_mail_image_url(url, allowed)
}

fn clear_private_image_headers(
    request: &ICoreWebView2WebResourceRequest,
) -> windows::core::Result<()> {
    let headers = unsafe { request.Headers()? };
    for name in [w!("Referer"), w!("Cookie"), w!("Authorization")] {
        let mut present = Default::default();
        unsafe {
            headers.Contains(name, &mut present)?;
        }
        if present.as_bool() {
            unsafe {
                headers.RemoveHeader(name)?;
            }
        }
    }
    Ok(())
}

fn clipped_rects(content: RECT, viewport: RECT) -> Option<(RECT, RECT)> {
    let clip = RECT {
        left: content.left.max(viewport.left),
        top: content.top.max(viewport.top),
        right: content.right.min(viewport.right),
        bottom: content.bottom.min(viewport.bottom),
    };
    if clip.right <= clip.left
        || clip.bottom <= clip.top
        || content.right <= content.left
        || content.bottom <= content.top
    {
        return None;
    }
    let bounds = RECT {
        left: content.left - clip.left,
        top: content.top - clip.top,
        right: content.right - clip.left,
        bottom: content.bottom - clip.top,
    };
    Some((clip, bounds))
}

pub(crate) fn supports_document(html: &str) -> bool {
    !html.trim().is_empty()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DocumentMode {
    #[default]
    SingleBody,
    ThreadContainer,
    ComposeEditor,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct ComposeEditorFormatState {
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) underline: bool,
    pub(crate) strike: bool,
    pub(crate) ul: bool,
    pub(crate) ol: bool,
    pub(crate) blockquote: bool,
    pub(crate) code_block: bool,
    pub(crate) heading: u8,
    pub(crate) has_selection: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ComposeEditorEvent {
    Ready,
    Failed,
    Changed {
        doc_version: u64,
        html: String,
        text_len: usize,
    },
    FormatState {
        state: ComposeEditorFormatState,
        selected_text: String,
    },
    RequestSend,
    RequestSaveDraft,
    RequestOpenLink {
        selected_text: String,
    },
    RequestNativePaste {
        plain_only: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ComposeEditorAppearance {
    pub dark: bool,
    pub zoom_percent: u32,
    pub ui_text_scale_percent: u32,
    pub locale_en: bool,
    pub background: Hsla,
    pub foreground: Hsla,
    pub muted: Hsla,
    pub border: Hsla,
    pub accent: Hsla,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WebViewAction {
    CardFold {
        msg_id: u32,
        collapsed: bool,
    },
    CardReply(u32),
    CardReplyAll(u32),
    CardForward(u32),
    CardMarkUnread(u32),
    CardToggleFlag(u32),
    CardArchive(u32),
    CardDelete(u32),
    CardExportEml(u32),
    CardCopyBody(u32),
    CardToggleRaw(u32),
    CardUnsubscribe(u32),
    CardAllowRemote(u32),
    CardLoadBody(u32),
    CardPgpRetry(u32),
    CardSaveAttachment(u32),
    CardSaveAllAttachments(u32),
    CardIcsReply {
        msg_id: u32,
        status: &'static str,
    },
    CardMdn {
        msg_id: u32,
        send: bool,
    },
    CardTranslate(u32),
    CardTranslateToggle(u32),
    CardTranslateDismiss(u32),
    /// 正文选区复制：由 JS 传回选中文本，交宿主用 GPUI 剪贴板写入系统剪贴板。
    CopySelection(String),
    ScrollAnchor {
        msg_id: u32,
        offset_px: i32,
    },
    /// 页内查找匹配结果：由 JS 回传总匹配数与当前激活下标（0-based）。
    FindResult {
        total: usize,
        active: usize,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct DocumentAppearance {
    pub dark: bool,
    pub zoom_percent: u32,
    pub ui_text_scale_percent: u32,
    pub background: Hsla,
    pub foreground: Hsla,
}

pub(crate) fn build_body_document(html: &str, appearance: DocumentAppearance) -> Vec<u8> {
    build_body_document_with_clean_links(html, appearance, clean_links_enabled())
}

pub(crate) fn build_body_document_with_clean_links(
    html: &str,
    appearance: DocumentAppearance,
    clean_links: bool,
) -> Vec<u8> {
    make_document(html, None, appearance, clean_links)
}

pub(crate) fn build_document(
    html: &str,
    subject: &str,
    sender: &str,
    appearance: DocumentAppearance,
) -> Vec<u8> {
    make_document(
        html,
        Some((subject, sender)),
        appearance,
        clean_links_enabled(),
    )
}

fn make_document(
    html: &str,
    header: Option<(&str, &str)>,
    appearance: DocumentAppearance,
    clean_links: bool,
) -> Vec<u8> {
    let escape = |value: &str| {
        value
            .replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let cleaned = if clean_links {
        Some(clean_html_links(html))
    } else {
        None
    };
    let source_html = cleaned.as_deref().unwrap_or(html);
    let html = if appearance.dark {
        dark::adapt_colors_for_dark(source_html)
    } else {
        source_html.to_string()
    };
    let html = dark::pin_color_scheme(&html, appearance.dark);
    let bg = crate::theme::css_hex_color(appearance.background);
    let fg = crate::theme::css_hex_color(appearance.foreground);
    let scheme = if appearance.dark { "dark" } else { "light" };
    let font = crate::reader_thread_doc::WEBVIEW_SANS_FONT;
    let ui_vars = crate::reader_thread_doc::ui_scale_css_vars(appearance.ui_text_scale_percent);
    let style = format!(
        "<style>:root{{color-scheme:{scheme};zoom:{}%}}:where(body){{background-color:{bg};color:{fg};font-family:{font}}}</style>",
        appearance.zoom_percent.clamp(50, 250)
    );
    let insertion = crate::reader_thread_doc::top_insertion_offset(&html);
    let html = format!("{}{}{}", &html[..insertion], style, &html[insertion..]);
    let escaped = escape(&html);
    let header = header
        .map(|(subject, sender)| {
            format!(
                "<header><h1>{}</h1><div>{}</div></header>",
                escape(subject),
                escape(sender)
            )
        })
        .unwrap_or_default();
    format!("<!doctype html><meta charset=utf-8><style>:root{{color-scheme:{scheme};{ui_vars}}}html,body{{height:100%;margin:0}}body{{display:flex;flex-direction:column;font:14px {font};background:{bg};color:{fg}}}header{{padding:24px 24px 12px}}h1{{font-size:20px;margin:0 0 12px}}iframe{{flex:1;width:100%;border:0;min-height:0}}</style>{header}<iframe sandbox=\"allow-same-origin\" srcdoc=\"{escaped}\"></iframe>").into_bytes()
}

#[derive(Clone)]
pub(crate) struct PopupSnapshot {
    pub(crate) image: std::sync::Arc<gpui_kit::RenderImage>,
    /// 非 `None` 时表示仅截取了裁剪后的 `clip_window` 区域，记录其在内容区内的物理偏移与尺寸
    /// `(offset_x, offset_y, width, height)`；`None` 表示与内容区域 1:1 铺满。
    pub(crate) clipped_rect_px: Option<(i32, i32, i32, i32)>,
}

#[derive(Default)]
struct State {
    controller: Option<ICoreWebView2Controller>,
    parent_window: HWND,
    clip_window: HWND,
    document: Vec<u8>,
    allow_remote_images: bool,
    version: u64,
    navigation_id: Option<u64>,
    loaded: bool,
    links: Vec<(u64, String)>,
    actions: Vec<(u64, WebViewAction)>,
    last_scroll_anchor: Option<(u64, u32, i32)>,
    single_body_fingerprint: Option<u64>,
    single_body_scroll_ratio: Option<(u64, f64)>,
    pending_restore_scroll_ratio: Option<f64>,
    find_query: String,
    find_active_match: usize,
    find_total_matches: usize,
    find_seq: u64,
    editable_focused: bool,
    js_menu_open: bool,
    scroll_window: Option<AsyncWindowContext>,
    svg_renderer: Option<gpui_kit::SvgRenderer>,
    bridge_script_version: u64,
    notifier: Option<futures_mpsc::Sender<()>>,
    mode: DocumentMode,
    clip_rect: RECT,
    bounds: RECT,
    visible: bool,
    has_area: bool,
    window_shown: bool,
    failed: bool,
    closed: bool,
    suspended: bool,
    suspending: bool,
    suspend_after_load: bool,
    popup_open: bool,
    capturing: bool,
    capture_seq: u64,
    snapshot: Option<(u64, PopupSnapshot)>,
    compose_inline_images: std::collections::HashMap<u32, (String, Vec<u8>)>,
    compose_session_gen: u64,
    editor_events: Vec<(u64, ComposeEditorEvent)>,
    pending_editor_init: Option<(String, u64, u64, bool)>,
    pending_editor_appearance: Option<ComposeEditorAppearance>,
    focus_pending: bool,
}

const SINGLE_BODY_SCROLL_CACHE_LIMIT: usize = 16;

thread_local! {
    static SINGLE_BODY_SCROLL_CACHE: RefCell<Vec<(isize, u64, f64)>> =
        const { RefCell::new(Vec::new()) };
}

fn cache_single_body_scroll_ratio(parent_hwnd: isize, fingerprint: u64, ratio: f64) {
    if parent_hwnd == 0 || !ratio.is_finite() {
        return;
    }
    let ratio = ratio.clamp(0.0, 1.0);
    SINGLE_BODY_SCROLL_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(pos) = cache
            .iter()
            .position(|(hwnd, fp, _)| *hwnd == parent_hwnd && *fp == fingerprint)
        {
            let mut entry = cache.remove(pos);
            entry.2 = ratio;
            cache.push(entry);
        } else {
            if cache.len() >= SINGLE_BODY_SCROLL_CACHE_LIMIT {
                cache.remove(0);
            }
            cache.push((parent_hwnd, fingerprint, ratio));
        }
    });
}

fn lookup_single_body_scroll_ratio(parent_hwnd: isize, fingerprint: u64) -> Option<f64> {
    if parent_hwnd == 0 {
        return None;
    }
    SINGLE_BODY_SCROLL_CACHE.with(|cache| {
        cache
            .borrow()
            .iter()
            .rev()
            .find(|(hwnd, fp, _)| *hwnd == parent_hwnd && *fp == fingerprint)
            .map(|(_, _, ratio)| *ratio)
    })
}

fn remove_cached_single_body_scroll_ratio(parent_hwnd: isize, fingerprint: u64) {
    if parent_hwnd == 0 {
        return;
    }
    SINGLE_BODY_SCROLL_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .retain(|(hwnd, fp, _)| !(*hwnd == parent_hwnd && *fp == fingerprint));
    });
}

fn unescape_srcdoc(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

fn extract_tag_attr_ci<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let len = bytes.len();
    let mut i = 1usize;
    while i < len && bytes[i] == b'/' {
        i += 1;
    }
    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
        i += 1;
    }
    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] == b'>' || bytes[i] == b'/' {
            break;
        }
        let attr_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let attr_name = &tag[attr_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let (val_start, val_end) = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            let s = i + 1;
            let mut e = s;
            while e < len && bytes[e] != q {
                e += 1;
            }
            i = if e < len { e + 1 } else { len };
            (s, e)
        } else {
            let s = i;
            while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            (s, i)
        };
        if attr_name.eq_ignore_ascii_case(name) {
            return Some(&tag[val_start..val_end]);
        }
    }
    None
}

fn find_closing_tag_end_ci(html: &str, start: usize, close_tag: &str) -> usize {
    let bytes = html.as_bytes();
    let needle = close_tag.as_bytes();
    let mut i = start;
    while i + needle.len() <= bytes.len() {
        if bytes[i] == b'<' && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let mut end = i + needle.len();
            while end < bytes.len() && bytes[end] != b'>' {
                end += 1;
            }
            return if end < bytes.len() {
                end + 1
            } else {
                bytes.len()
            };
        }
        i += 1;
    }
    bytes.len()
}

fn hash_normalized_html(hasher: &mut impl Hasher, html: &str) {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut pending_space = false;

    while pos < len {
        if bytes[pos] == b'<' {
            if html[pos..].starts_with("<!--") {
                pos = html[pos + 4..]
                    .find("-->")
                    .map(|idx| pos + 4 + idx + 3)
                    .unwrap_or(len);
                continue;
            }
            let mut i = pos + 1;
            let mut quote: Option<u8> = None;
            while i < len {
                let b = bytes[i];
                match quote {
                    Some(q) if b == q => quote = None,
                    Some(_) => {}
                    None if b == b'"' || b == b'\'' => quote = Some(b),
                    None if b == b'>' => {
                        i += 1;
                        break;
                    }
                    None => {}
                }
                i += 1;
            }
            let tag = &html[pos..i];
            let mut name_start = pos + 1;
            let is_close = name_start < i && bytes[name_start] == b'/';
            if is_close {
                name_start += 1;
            }
            let mut name_end = name_start;
            while name_end < i
                && !bytes[name_end].is_ascii_whitespace()
                && bytes[name_end] != b'>'
                && bytes[name_end] != b'/'
            {
                name_end += 1;
            }
            let name = &html[name_start..name_end];
            if !is_close && name.eq_ignore_ascii_case("style") {
                pos = find_closing_tag_end_ci(html, i, "</style");
                continue;
            }
            if !is_close && name.eq_ignore_ascii_case("script") {
                pos = find_closing_tag_end_ci(html, i, "</script");
                continue;
            }
            if name.eq_ignore_ascii_case("meta") {
                pos = i;
                continue;
            }
            0x01u8.hash(hasher);
            is_close.hash(hasher);
            for b in name.bytes() {
                b.to_ascii_lowercase().hash(hasher);
            }
            if !is_close {
                if let Some(href) = extract_tag_attr_ci(tag, "href") {
                    b"href".hash(hasher);
                    href.trim().hash(hasher);
                }
                if let Some(src) = extract_tag_attr_ci(tag, "src") {
                    b"src".hash(hasher);
                    src.trim().hash(hasher);
                }
            }
            pending_space = false;
            pos = i;
        } else {
            let b = bytes[pos];
            if b.is_ascii_whitespace() {
                pending_space = true;
            } else {
                if pending_space {
                    b' '.hash(hasher);
                    pending_space = false;
                }
                b.hash(hasher);
            }
            pos += 1;
        }
    }
}

/// 为 `SingleBody` 包装文档计算与亮暗色、缩放、远程图片权限无关的内容指纹，
/// 用于同封邮件重载时平滑恢复滚动比例，切换邮件时重新从顶部开始。
pub(crate) fn single_body_content_fingerprint(document: &[u8]) -> Option<u64> {
    let doc = std::str::from_utf8(document).ok()?;
    let srcdoc_start = doc.find("srcdoc=\"")? + "srcdoc=\"".len();
    let srcdoc_end = srcdoc_start + doc[srcdoc_start..].find('"')?;
    let inner_html = unescape_srcdoc(&doc[srcdoc_start..srcdoc_end]);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    if let Some(hdr_start) = doc.find("<header>") {
        if let Some(hdr_rel_end) = doc[hdr_start..].find("</header>") {
            hash_normalized_html(
                &mut hasher,
                &doc[hdr_start..hdr_start + hdr_rel_end + "</header>".len()],
            );
        }
    }
    hash_normalized_html(&mut hasher, &inner_html);
    Some(hasher.finish())
}

/// 将 top-down 32 位 BGRA 像素打包成 54 字节未压缩 BMP，供同步生成 `RenderImage`。
fn bmp_from_top_down_bgra(width: i32, height: i32, bgra: &[u8]) -> Option<Vec<u8>> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if bgra.len() != expected {
        return None;
    }
    let total_size = 54u32.checked_add(u32::try_from(expected).ok()?)?;
    let mut bmp = Vec::with_capacity(total_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&total_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&54u32.to_le_bytes());
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&width.to_le_bytes());
    bmp.extend_from_slice(&(-height).to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&32u16.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&(expected as u32).to_le_bytes());
    bmp.extend_from_slice(&[0u8; 16]);
    bmp.extend_from_slice(bgra);
    Some(bmp)
}

/// 读取内存流的全部字节。
fn read_stream(stream: &IStream) -> Option<Vec<u8>> {
    unsafe { stream.Seek(0, STREAM_SEEK_SET, None).ok()? };
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let mut read = 0u32;
        let hr = unsafe {
            stream.Read(
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                Some(&mut read),
            )
        };
        if hr.is_err() {
            return None;
        }
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read as usize]);
    }
    (!bytes.is_empty()).then_some(bytes)
}

/// 快照拍摄结束（成功或失败）：记下已解码的 RenderImage 并唤醒 UI 换帧。
fn finish_capture(
    state: &Rc<RefCell<State>>,
    version: u64,
    seq: u64,
    image: Option<std::sync::Arc<gpui_kit::RenderImage>>,
) {
    let mut inner = state.borrow_mut();
    if inner.capture_seq != seq {
        return;
    }
    inner.capturing = false;
    if let Some(image) =
        image.filter(|_| inner.popup_open && inner.version == version && !inner.closed)
    {
        inner.snapshot = Some((
            version,
            PopupSnapshot {
                image,
                clipped_rect_px: None,
            },
        ));
    }
    inner.notify_ui();
}

impl State {
    fn notify_ui(&mut self) {
        if let Some(tx) = &mut self.notifier {
            let _ = tx.try_send(());
        }
    }
}

fn open_link_message(message: &str) -> Option<&str> {
    let url = message.strip_prefix("open-link:")?;
    parse_external_url(url)?;
    Some(url)
}

fn record_external_link(state: &mut State, url: &str) -> bool {
    if state.closed || !state.loaded || !allowed_external_url(url) {
        return false;
    }
    let version = state.version;
    if !state
        .links
        .last()
        .is_some_and(|(v, last)| *v == version && last == url)
    {
        state.links.push((version, url.to_string()));
        state.notify_ui();
    }
    true
}

fn record_script_link(state: &Rc<RefCell<State>>, source: &str, url: &str) -> bool {
    let mut inner = state.borrow_mut();
    if !allow_main_navigation(source, inner.version) {
        return false;
    }
    record_external_link(&mut inner, url)
}

fn apply_dom_content_loaded(state: &mut State, navigation_id: u64) -> bool {
    if state.navigation_id == Some(navigation_id) && !state.closed {
        state.loaded = true;
        state.failed = false;
        state.notify_ui();
        true
    } else {
        false
    }
}

fn should_allow_main_navigation(state: &State, url: &str) -> bool {
    !state.loaded && allow_main_navigation(url, state.version)
}

fn apply_navigation_completed(state: &mut State, navigation_id: u64, success: bool) -> bool {
    if state.closed {
        return false;
    }
    if state.navigation_id == Some(navigation_id) {
        state.loaded = success;
        state.failed = !success;
        if success {
            state.document.clear();
            state.document.shrink_to_fit();
        }
        state.notify_ui();
        success
    } else {
        false
    }
}

pub(crate) fn encode_js_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) fn build_find_script(query: &str, active_index: usize, seq: u64) -> String {
    format!(
        "window.__kitemailFind&&window.__kitemailFind({},{active_index},{seq});",
        encode_js_string_literal(query)
    )
}

pub(crate) fn build_find_step_script(delta: isize, seq: u64) -> String {
    format!("window.__kitemailFindStep&&window.__kitemailFindStep({delta},{seq});")
}

pub(crate) fn build_clear_find_script(seq: u64) -> String {
    format!("window.__kitemailClearFind&&window.__kitemailClearFind({seq});")
}

fn build_compose_editor_document(
    appearance: ComposeEditorAppearance,
    placeholder: &str,
) -> Vec<u8> {
    let escape = |value: &str| {
        value
            .replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let bg = crate::theme::css_hex_color(appearance.background);
    let fg = crate::theme::css_hex_color(appearance.foreground);
    let muted = crate::theme::css_hex_color(appearance.muted);
    let border = crate::theme::css_hex_color(appearance.border);
    let accent = crate::theme::css_hex_color(appearance.accent);
    let scheme = if appearance.dark { "dark" } else { "light" };
    let font = crate::reader_thread_doc::WEBVIEW_SANS_FONT;
    let ui_vars = crate::reader_thread_doc::ui_scale_css_vars(appearance.ui_text_scale_percent);
    let zoom = appearance.zoom_percent.clamp(50, 250);
    let ph = escape(placeholder);
    format!(
        "<!doctype html><meta charset=utf-8><style>\
:root{{color-scheme:{scheme};{ui_vars}--km-bg:{bg};--km-fg:{fg};--km-muted:{muted};--km-border:{border};--km-accent:{accent};--km-font-size:14px;zoom:{zoom}%}}\
html,body{{height:100%;margin:0;padding:0;background:var(--km-bg);color:var(--km-fg);font-family:{font}}}\
body{{display:flex;flex-direction:column;overflow-y:auto}}\
#km-editor{{position:relative;flex:1;min-height:100%;box-sizing:border-box;padding:12px 14px;outline:none;font-size:var(--km-font-size);line-height:1.6;color:var(--km-fg);background:transparent;word-wrap:break-word;overflow-wrap:break-word}}\
#km-editor.km-empty::before{{content:attr(data-placeholder);color:var(--km-muted);pointer-events:none;position:absolute;opacity:.75}}\
#km-editor a{{color:var(--km-accent);text-decoration:underline}}\
#km-editor blockquote{{margin:8px 0;padding:2px 0 2px 12px;border-left:3px solid var(--km-border);color:var(--km-muted)}}\
#km-editor pre{{margin:0 0 12px;padding:8px 10px;background:rgba(128,128,128,.12);border-radius:4px;overflow:auto;font-family:Consolas,monospace}}\
#km-editor table{{border-collapse:collapse;margin:0 0 12px}}\
#km-editor th,#km-editor td{{border:1px solid var(--km-border);padding:6px 10px;min-width:48px}}\
#km-editor img{{max-width:100%;height:auto;border-radius:4px}}\
#km-editor h1{{font-size:1.5em;margin:10px 0 6px}}\
#km-editor h2{{font-size:1.25em;margin:8px 0 6px}}\
#km-editor h3{{font-size:1.1em;margin:6px 0 4px}}\
.kitemail-sig{{margin-top:12px;color:var(--km-muted)}}\
.kitemail-quote-wrap{{margin-top:14px;padding-top:10px;border-top:1px solid var(--km-border);color:var(--km-muted)}}\
.km-ctx-menu{{position:fixed;z-index:99999;min-width:132px;padding:4px;border-radius:8px;display:flex;flex-direction:column;gap:2px;background:var(--km-bg);color:var(--km-fg);border:1px solid var(--km-border);box-shadow:0 6px 20px rgba(0,0,0,.22);font:var(--km-ui-menu,13px)/1.35 {font}}}\
.km-ctx-menu button{{appearance:none;border:0;background:transparent;color:inherit;text-align:left;padding:6px 12px;border-radius:6px;font:inherit;cursor:pointer;white-space:nowrap}}\
.km-ctx-menu button:hover:not(:disabled){{background:rgba(128,128,128,.16)}}\
.km-ctx-menu button:disabled{{opacity:.45;cursor:default}}\
.km-ctx-sep{{height:1px;background:var(--km-border);margin:3px 6px;opacity:.6}}\
</style><body><div id=\"km-editor\" data-placeholder=\"{ph}\"></div></body>"
    )
    .into_bytes()
}

fn build_editor_appearance_js(appearance: ComposeEditorAppearance) -> String {
    let dark = if appearance.dark { "true" } else { "false" };
    let bg = encode_js_string_literal(&crate::theme::css_hex_color(appearance.background));
    let fg = encode_js_string_literal(&crate::theme::css_hex_color(appearance.foreground));
    let muted = encode_js_string_literal(&crate::theme::css_hex_color(appearance.muted));
    let border = encode_js_string_literal(&crate::theme::css_hex_color(appearance.border));
    let accent = encode_js_string_literal(&crate::theme::css_hex_color(appearance.accent));
    let zoom = appearance.zoom_percent.clamp(50, 250);
    let ui_scale =
        kitemail_mail_core::config::clamp_ui_text_scale(appearance.ui_text_scale_percent);
    let ui_menu_px = ((13.0_f32 * ui_scale as f32) / 100.0).round() as u32;
    let locale = if appearance.locale_en { "en" } else { "zh" };
    let placeholder = encode_js_string_literal(if appearance.locale_en {
        "Write your message… (paste images or files directly)"
    } else {
        "输入邮件正文…（支持直接粘贴截图或文件）"
    });
    format!(
        "window.__kmEditor&&window.__kmEditor.updateAppearance({{\"dark\":{dark},\"bg\":{bg},\"fg\":{fg},\"muted\":{muted},\"border\":{border},\"accent\":{accent},\"zoom\":{zoom},\"uiMenuPx\":{ui_menu_px},\"locale\":\"{locale}\",\"placeholder\":{placeholder}}});"
    )
}

fn build_bridge_script(
    mode: DocumentMode,
    pending_scroll_ratio: Option<f64>,
    pending_find: Option<(&str, usize, u64)>,
) -> String {
    if mode == DocumentMode::ComposeEditor {
        return concat!(
            include_str!("../resources/editor/purify.min.js"),
            "\n;\n",
            include_str!("../resources/editor/squire.min.js"),
            "\n;\n",
            include_str!("compose_editor.js"),
        )
        .to_string();
    }
    // Run the trusted listener in the wrapper. The mail frame stays scriptless.
    let base = match mode {
        DocumentMode::SingleBody => concat!(
            include_str!("reader_bridge_common.js"),
            "\n",
            include_str!("thread_scroll.js")
        ),
        DocumentMode::ThreadContainer => concat!(
            include_str!("reader_bridge_common.js"),
            "\n",
            include_str!("reader_thread.js")
        ),
        DocumentMode::ComposeEditor => "",
    };
    let mut prefix = String::new();
    if let (DocumentMode::SingleBody, Some(ratio)) = (mode, pending_scroll_ratio) {
        if ratio.is_finite() && ratio > 0.0 {
            use std::fmt::Write as _;
            let clamped = ratio.clamp(0.0, 1.0);
            let _ = writeln!(prefix, "window.__kmPendingScrollRatio={clamped:.6};");
        }
    }
    if let Some((query, active, seq)) = pending_find {
        let trimmed = query.trim();
        if !trimmed.is_empty() {
            use std::fmt::Write as _;
            let _ = writeln!(
                prefix,
                "window.__kmPendingFind={{query:{},active:{active},seq:{seq}}};",
                encode_js_string_literal(trimmed)
            );
        }
    }
    if prefix.is_empty() {
        base.to_string()
    } else {
        format!("{prefix}{base}")
    }
}

fn maybe_install_bridge_script(state: &Rc<RefCell<State>>, view: Option<&ICoreWebView2>) {
    let (mode, pending_scroll_ratio, pending_find, pending_init, pending_appearance) = {
        let mut inner = state.borrow_mut();
        let version = inner.version;
        if inner.loaded && inner.bridge_script_version != version {
            inner.bridge_script_version = version;
            let ratio = if inner.mode == DocumentMode::SingleBody {
                inner.pending_restore_scroll_ratio.take()
            } else {
                None
            };
            let find = (!inner.find_query.trim().is_empty()).then(|| {
                (
                    inner.find_query.clone(),
                    inner.find_active_match,
                    inner.find_seq,
                )
            });
            let init = if inner.mode == DocumentMode::ComposeEditor {
                inner.pending_editor_init.take()
            } else {
                None
            };
            let appearance = if inner.mode == DocumentMode::ComposeEditor {
                inner.pending_editor_appearance.take()
            } else {
                None
            };
            (Some(inner.mode), ratio, find, init, appearance)
        } else {
            (None, None, None, None, None)
        }
    };
    if let (Some(view), Some(mode)) = (view, mode) {
        let pending_find_ref = pending_find.as_ref().map(|(q, a, s)| (q.as_str(), *a, *s));
        let mut script = build_bridge_script(mode, pending_scroll_ratio, pending_find_ref);
        if let Some(appearance) = pending_appearance {
            script.push('\n');
            script.push_str(&build_editor_appearance_js(appearance));
        }
        if let Some((html, session_gen, doc_version, focus_top)) = pending_init {
            script.push_str("\nwindow.__kmEditor&&window.__kmEditor.setHtml(");
            script.push_str(&encode_js_string_literal(&html));
            script.push(',');
            script.push_str(&session_gen.to_string());
            script.push(',');
            script.push_str(&doc_version.to_string());
            script.push(',');
            script.push_str(if focus_top { "true" } else { "false" });
            script.push_str(");");
        }
        let script: Vec<u16> = script.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let _ = view.ExecuteScript(
                windows::core::PCWSTR(script.as_ptr()),
                None::<&ICoreWebView2ExecuteScriptCompletedHandler>,
            );
        }
    }
}

#[derive(Default)]
struct SharedEnvironment {
    environment: Option<ICoreWebView2Environment>,
    creating: bool,
    waiters: Vec<(HWND, Weak<RefCell<State>>)>,
}

thread_local! {
    static ENVIRONMENT: RefCell<SharedEnvironment> = RefCell::new(SharedEnvironment::default());
}

fn create_controller(
    environment: &ICoreWebView2Environment,
    parent: HWND,
    weak: Weak<RefCell<State>>,
) {
    let Some(state) = weak.upgrade() else {
        return;
    };
    if state.borrow().closed {
        return;
    }
    let env = environment.clone();
    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |result, controller| {
            let Some(state) = weak.upgrade() else {
                if let Some(controller) = controller {
                    unsafe {
                        let _ = controller.Close();
                    }
                }
                return Ok(());
            };
            let Some(controller) = controller.filter(|_| result.is_ok()) else {
                crate::app_log::log(
                    "WARN",
                    "webview",
                    &format!("创建 WebView2 控制器失败: {result:?}"),
                );
                let mut inner = state.borrow_mut();
                inner.failed = true;
                inner.notify_ui();
                return Ok(());
            };
            if state.borrow().closed {
                unsafe {
                    let _ = controller.Close();
                }
                return Ok(());
            }
            if let Err(err) = unsafe { configure(&env, &controller, Rc::downgrade(&state)) } {
                crate::app_log::log(
                    "WARN",
                    "webview",
                    &format!("配置 WebView2 控制器失败: {err}"),
                );
                unsafe {
                    let _ = controller.Close();
                }
                let mut inner = state.borrow_mut();
                inner.failed = true;
                inner.notify_ui();
                return Ok(());
            }
            let mut inner = state.borrow_mut();
            let bounds = inner.bounds;
            let visible = inner.visible && inner.has_area;
            let clip_window = inner.clip_window;
            let navigate = !inner.document.is_empty();
            let url = document_url(inner.version);
            let version = inner.version;
            let suspend_after_load = inner.suspend_after_load;
            let scroll_window = inner.scroll_window.clone();
            inner.controller = Some(controller.clone());
            drop(inner);
            sync_controller_presentation(&controller, clip_window, bounds, visible);
            if navigate {
                if let Err(err) = unsafe { navigate_to(&controller, &url) } {
                    crate::app_log::log(
                        "WARN",
                        "webview",
                        &format!("WebView2 初始导航失败: {err}"),
                    );
                    let mut inner = state.borrow_mut();
                    inner.failed = true;
                    inner.notify_ui();
                } else if !suspend_after_load {
                    schedule_load_watchdog(
                        &state,
                        scroll_window,
                        version,
                        std::time::Duration::from_secs(10),
                    );
                }
            }
            Ok(())
        },
    ));
    if let Err(err) = unsafe { create_controller_with_inprivate(environment, parent, &handler) } {
        crate::app_log::log(
            "WARN",
            "webview",
            &format!("请求创建 WebView2 控制器失败: {err}"),
        );
        let mut inner = state.borrow_mut();
        inner.failed = true;
        inner.notify_ui();
    }
}

unsafe fn create_controller_with_inprivate(
    environment: &ICoreWebView2Environment,
    parent: HWND,
    handler: &ICoreWebView2CreateCoreWebView2ControllerCompletedHandler,
) -> windows::core::Result<()> {
    if let Ok(env10) = environment.cast::<ICoreWebView2Environment10>() {
        if let Ok(options) = env10.CreateCoreWebView2ControllerOptions() {
            if options.SetIsInPrivateModeEnabled(true).is_ok() {
                return env10.CreateCoreWebView2ControllerWithOptions(parent, &options, handler);
            }
        }
    }
    environment.CreateCoreWebView2Controller(parent, handler)
}

fn clear_webview_cookies(controller: &ICoreWebView2Controller) {
    if let Ok(view) = unsafe { controller.CoreWebView2() } {
        if let Ok(view2) = view.cast::<ICoreWebView2_2>() {
            if let Ok(manager) = unsafe { view2.CookieManager() } {
                unsafe {
                    let _ = manager.DeleteAllCookies();
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BodyView {
    #[default]
    Native,
    Loading,
    Html,
}

impl BodyView {
    pub(crate) fn for_document(
        enabled: bool,
        load_scheduled: bool,
        host: Option<&WebViewHost>,
    ) -> Self {
        match (enabled, load_scheduled) {
            (false, _) => Self::Native,
            (true, true) => Self::Loading,
            (true, false) => host.map_or(Self::Native, |host| host.load_status().1),
        }
    }
}

/// 创建不会阻塞或泵消息；异步完成后可通过 `load_status` 检查。
pub(crate) struct WebViewHost(Rc<RefCell<State>>);

impl WebViewHost {
    fn close_and_retire(&self) {
        let mut state = self.0.borrow_mut();
        state.allow_remote_images = false;
        state.closed = true;
        state.focus_pending = false;
        state.document.clear();
        let controller = state.controller.take();
        let clip_window = state.clip_window;
        drop(state);
        unsafe {
            let _ = ShowWindow(clip_window, SW_HIDE);
        }
        if let Some(controller) = controller {
            clear_webview_cookies(&controller);
            unsafe {
                let _ = controller.Close();
            }
        }
    }

    /// 宿主已进入失败或关闭态时将其淘汰，让上层重新创建健康实例。
    pub(crate) fn retire_if_unhealthy(&self) -> bool {
        let unhealthy = {
            let state = self.0.borrow();
            state.failed || state.closed
        };
        if !unhealthy {
            return false;
        }
        self.close_and_retire();
        true
    }

    pub(crate) fn retire_for_remote_reload(&self, next_allowed: bool) -> bool {
        let should_retire = {
            let state = self.0.borrow();
            state.failed
                || state.closed
                || needs_new_host(state.version != 0, state.allow_remote_images, next_allowed)
        };
        if !should_retire {
            return false;
        }
        self.close_and_retire();
        true
    }
    pub(crate) fn focus_host_window(window: &Window) {
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return;
        };
        if let RawWindowHandle::Win32(raw) = handle.as_raw() {
            let hwnd = HWND(raw.hwnd.get() as *mut _);
            unsafe {
                let _ = SetFocus(Some(hwnd));
            }
        }
    }

    /// 仅当 Win32 键盘焦点滞留在当前宿主窗口的子窗口（如 WebView2）时将其夺回。
    pub(crate) fn reclaim_focus_if_child(window: &Window) {
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return;
        };
        if let RawWindowHandle::Win32(raw) = handle.as_raw() {
            let hwnd = HWND(raw.hwnd.get() as *mut _);
            unsafe {
                let focused = GetFocus();
                if !focused.is_invalid() && focused != hwnd && IsChild(hwnd, focused).as_bool() {
                    let _ = SetFocus(Some(hwnd));
                }
            }
        }
    }

    pub(crate) fn for_window(
        window: &Window,
        scroll_window: Option<AsyncWindowContext>,
    ) -> Option<Self> {
        let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
        else {
            return None;
        };
        let hwnd = HWND(handle.hwnd.get() as *mut _);
        Self::create(hwnd, scroll_window).ok()
    }

    fn create(
        parent: HWND,
        scroll_window: Option<AsyncWindowContext>,
    ) -> windows::core::Result<Self> {
        let clip_window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WS_CHILD | WS_CLIPCHILDREN,
                0,
                0,
                0,
                0,
                Some(parent),
                None,
                None,
                None,
            )?
        };
        let state = Rc::new(RefCell::new(State {
            parent_window: parent,
            clip_window,
            scroll_window,
            ..State::default()
        }));
        let weak = Rc::downgrade(&state);
        let (environment, start) = ENVIRONMENT.with(|shared| {
            let mut shared = shared.borrow_mut();
            if let Some(environment) = &shared.environment {
                return (Some(environment.clone()), false);
            }
            shared.waiters.push((clip_window, weak.clone()));
            let start = !shared.creating;
            shared.creating = true;
            (None, start)
        });
        if let Some(environment) = environment {
            create_controller(&environment, clip_window, weak);
            return Ok(Self(state));
        }
        if !start {
            return Ok(Self(state));
        }
        let callback = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |result, environment| {
                let environment = environment.filter(|_| result.is_ok());
                if environment.is_none() {
                    crate::app_log::log(
                        "WARN",
                        "webview",
                        &format!("初始化 WebView2 环境失败: {result:?}"),
                    );
                }
                let waiters = ENVIRONMENT.with(|shared| {
                    let mut shared = shared.borrow_mut();
                    shared.creating = false;
                    shared.environment = environment.clone();
                    std::mem::take(&mut shared.waiters)
                });
                for (parent, weak) in waiters {
                    if let Some(environment) = &environment {
                        create_controller(environment, parent, weak);
                    } else if let Some(state) = weak.upgrade() {
                        let mut inner = state.borrow_mut();
                        inner.failed = true;
                        inner.notify_ui();
                    }
                }
                Ok(())
            },
        ));
        let data_dir = Some(kitemail_mail_core::config::data_dir().join("WebView2"));
        let data_dir: Vec<u16> = data_dir
            .as_deref()
            .map(|path| path.as_os_str().encode_wide().chain(Some(0)).collect())
            .unwrap_or_default();
        let data_dir = if data_dir.is_empty() {
            windows::core::PCWSTR::null()
        } else {
            windows::core::PCWSTR(data_dir.as_ptr())
        };
        let options = webview2_com::CoreWebView2EnvironmentOptions::default();
        // This opts out of Windows sending WebView crash data to Microsoft.
        unsafe { options.set_is_custom_crash_reporting_enabled(true) };
        let options = ICoreWebView2EnvironmentOptions::from(options);
        let result = unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                windows::core::PCWSTR::null(),
                data_dir,
                &options,
                &callback,
            )
        };
        if let Err(error) = result {
            crate::app_log::log(
                "WARN",
                "webview",
                &format!("启动 WebView2 环境创建失败: {error}"),
            );
            let waiters = ENVIRONMENT.with(|shared| {
                let mut shared = shared.borrow_mut();
                shared.creating = false;
                std::mem::take(&mut shared.waiters)
            });
            for (_, weak) in waiters {
                if let Some(state) = weak.upgrade() {
                    let mut inner = state.borrow_mut();
                    inner.failed = true;
                    inner.notify_ui();
                }
            }
            unsafe {
                let _ = DestroyWindow(clip_window);
            }
            return Err(error);
        }
        Ok(Self(state))
    }

    pub(crate) fn set_notifier(&self, tx: futures_mpsc::Sender<()>) {
        self.0.borrow_mut().notifier = Some(tx);
    }

    pub(crate) fn set_svg_renderer(&self, renderer: gpui_kit::SvgRenderer) {
        self.0.borrow_mut().svg_renderer = Some(renderer);
    }

    pub(crate) fn load_status(&self) -> (u64, BodyView) {
        let state = self.0.borrow();
        let view = if state.failed || state.closed {
            BodyView::Native
        } else if state.loaded {
            BodyView::Html
        } else {
            BodyView::Loading
        };
        (state.version, view)
    }
    pub(crate) fn take_links(&self) -> Vec<String> {
        let mut state = self.0.borrow_mut();
        let version = state.version;
        std::mem::take(&mut state.links)
            .into_iter()
            .filter_map(|(v, url)| (v == version).then_some(url))
            .collect()
    }
    pub(crate) fn take_actions(&self) -> Vec<WebViewAction> {
        let mut state = self.0.borrow_mut();
        let version = state.version;
        std::mem::take(&mut state.actions)
            .into_iter()
            .filter_map(|(v, action)| (v == version).then_some(action))
            .collect()
    }
    pub(crate) fn take_editor_events(&self) -> Vec<ComposeEditorEvent> {
        let mut state = self.0.borrow_mut();
        let version = state.version;
        std::mem::take(&mut state.editor_events)
            .into_iter()
            .filter_map(|(v, ev)| (v == version).then_some(ev))
            .collect()
    }
    /// 仅取出已到达的正文变更事件，保留其余动作事件供主事件循环继续派发。
    pub(crate) fn drain_editor_changes(&self) -> Vec<(u64, String, usize)> {
        let mut state = self.0.borrow_mut();
        let version = state.version;
        let mut changes = Vec::new();
        let mut keep = Vec::new();
        for (v, ev) in std::mem::take(&mut state.editor_events) {
            if v == version {
                if let ComposeEditorEvent::Changed {
                    doc_version,
                    html,
                    text_len,
                } = ev
                {
                    changes.push((doc_version, html, text_len));
                    continue;
                }
            }
            keep.push((v, ev));
        }
        state.editor_events = keep;
        changes
    }
    pub(crate) fn sync_compose_inline_images(
        &self,
        session_gen: u64,
        images: &[(u32, String, Vec<u8>)],
    ) {
        let mut state = self.0.borrow_mut();
        state.compose_session_gen = session_gen;
        state.compose_inline_images.clear();
        for (id, mime, bytes) in images {
            state
                .compose_inline_images
                .insert(*id, (mime.clone(), bytes.clone()));
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn load_compose_editor(
        &self,
        appearance: ComposeEditorAppearance,
        placeholder: &str,
        initial_html: String,
        session_gen: u64,
        doc_version: u64,
        focus_top: bool,
        allow_remote_images: bool,
    ) -> windows::core::Result<()> {
        {
            let mut state = self.0.borrow_mut();
            state.compose_session_gen = session_gen;
            state.pending_editor_init = Some((initial_html, session_gen, doc_version, focus_top));
            state.pending_editor_appearance = Some(appearance);
            state.editor_events.clear();
        }
        let doc = build_compose_editor_document(appearance, placeholder);
        self.load_document(doc, allow_remote_images, DocumentMode::ComposeEditor)
    }
    pub(crate) fn set_editor_html(
        &self,
        html: &str,
        session_gen: u64,
        doc_version: u64,
        focus_top: bool,
    ) {
        let ready = {
            let mut state = self.0.borrow_mut();
            state.compose_session_gen = session_gen;
            if state.closed {
                return;
            }
            if state.loaded && state.bridge_script_version == state.version {
                state.pending_editor_init = None;
                true
            } else {
                state.pending_editor_init =
                    Some((html.to_string(), session_gen, doc_version, focus_top));
                false
            }
        };
        if ready {
            let script = format!(
                "window.__kmEditor&&window.__kmEditor.setHtml({},{session_gen},{doc_version},{});",
                encode_js_string_literal(html),
                if focus_top { "true" } else { "false" }
            );
            self.execute_script(&script);
        }
    }
    pub(crate) fn exec_editor_command(&self, cmd: &str, arg_json: &str) {
        let script = format!(
            "window.__kmEditor&&window.__kmEditor.exec({},{});",
            encode_js_string_literal(cmd),
            arg_json
        );
        self.execute_script(&script);
    }
    pub(crate) fn update_editor_appearance(&self, appearance: ComposeEditorAppearance) {
        let ready = {
            let mut state = self.0.borrow_mut();
            if state.closed {
                return;
            }
            if state.loaded && state.bridge_script_version == state.version {
                state.pending_editor_appearance = None;
                true
            } else {
                state.pending_editor_appearance = Some(appearance);
                false
            }
        };
        if ready {
            let script = build_editor_appearance_js(appearance);
            self.execute_script(&script);
        }
    }
    /// 将焦点移入编辑器；若宿主尚未加载完成或尚未显示，则记录待处理请求，
    /// 等真正可见后自动补一次聚焦，避免焦点落在隐藏的降级文本框上导致无法输入。
    pub(crate) fn focus_editor(&self) {
        {
            let mut state = self.0.borrow_mut();
            if state.closed {
                return;
            }
            state.focus_pending = true;
        }
        self.apply_pending_focus_if_ready();
    }
    /// 取消尚未执行的异步聚焦请求，避免用户切回 GPUI 输入框后被晚到的 WebView2 聚焦抢回。
    pub(crate) fn cancel_pending_focus(&self) {
        self.0.borrow_mut().focus_pending = false;
    }
    fn apply_pending_focus_if_ready(&self) {
        let controller = {
            let mut state = self.0.borrow_mut();
            if state.closed || state.failed || !state.focus_pending {
                return;
            }
            if !state.loaded || !state.visible || !state.window_shown {
                return;
            }
            state.focus_pending = false;
            state.controller.clone()
        };
        if let Some(controller) = controller {
            unsafe {
                let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
        }
        self.execute_script("window.__kmEditor&&window.__kmEditor.focus();");
    }
    pub(crate) fn last_scroll_anchor(&self) -> Option<(u32, i32)> {
        let state = self.0.borrow();
        state
            .last_scroll_anchor
            .filter(|(v, _, _)| *v == state.version)
            .map(|(_, id, offset)| (id, offset))
    }
    pub(crate) fn execute_script(&self, script: &str) {
        let controller = {
            let state = self.0.borrow();
            if state.closed || !state.loaded {
                return;
            }
            state.controller.clone()
        };
        if let Some(controller) = controller {
            if let Ok(view) = unsafe { controller.CoreWebView2() } {
                let wide: Vec<u16> = script.encode_utf16().chain(Some(0)).collect();
                unsafe {
                    let _ = view.ExecuteScript(
                        windows::core::PCWSTR(wide.as_ptr()),
                        None::<&ICoreWebView2ExecuteScriptCompletedHandler>,
                    );
                }
            }
        }
    }
    pub(crate) fn set_find_query(&self, query: &str, active_match: usize) {
        let trimmed = query.trim();
        let script = {
            let mut state = self.0.borrow_mut();
            if state.closed {
                return;
            }
            if trimmed.is_empty() {
                if state.find_query.is_empty() && state.find_total_matches == 0 {
                    return;
                }
                state.find_query.clear();
                state.find_active_match = 0;
                state.find_total_matches = 0;
                state.find_seq = state.find_seq.wrapping_add(1);
                let seq = state.find_seq;
                state.loaded.then(|| build_clear_find_script(seq))
            } else {
                state.find_query = trimmed.to_string();
                state.find_active_match = active_match;
                state.find_seq = state.find_seq.wrapping_add(1);
                let seq = state.find_seq;
                state
                    .loaded
                    .then(|| build_find_script(trimmed, active_match, seq))
            }
        };
        if let Some(script) = script {
            self.execute_script(&script);
        }
    }
    pub(crate) fn step_find(&self, delta: isize) {
        let script = {
            let mut state = self.0.borrow_mut();
            if state.closed || state.find_query.is_empty() {
                return;
            }
            if state.find_total_matches > 0 {
                let len = state.find_total_matches as isize;
                state.find_active_match =
                    ((state.find_active_match as isize + delta).rem_euclid(len)) as usize;
            }
            state.find_seq = state.find_seq.wrapping_add(1);
            let seq = state.find_seq;
            state.loaded.then(|| build_find_step_script(delta, seq))
        };
        if let Some(script) = script {
            self.execute_script(&script);
        }
    }
    pub(crate) fn clear_find(&self) {
        let script = {
            let mut state = self.0.borrow_mut();
            if state.closed {
                return;
            }
            let had_find = !state.find_query.is_empty() || state.find_total_matches > 0;
            state.find_query.clear();
            state.find_active_match = 0;
            state.find_total_matches = 0;
            state.find_seq = state.find_seq.wrapping_add(1);
            let seq = state.find_seq;
            (had_find && state.loaded).then(|| build_clear_find_script(seq))
        };
        if let Some(script) = script {
            self.execute_script(&script);
        }
    }
    pub(crate) fn try_suspend(&self) {
        try_suspend_state(&self.0);
    }

    fn resume_if_needed(&self, controller: &ICoreWebView2Controller) {
        resume_controller(&self.0, controller);
    }
    pub(crate) fn set_bounds(&self, bounds: RECT) {
        self.set_clipped_bounds(bounds, bounds);
    }
    pub(crate) fn set_clipped_bounds(&self, content: RECT, viewport: RECT) {
        let result = clipped_rects(content, viewport);
        let has_area = result.is_some();
        let (clip, bounds) = result.unwrap_or_default();
        let mut state = self.0.borrow_mut();
        let prev_has_area = state.has_area;
        let clip_changed = has_area && (!prev_has_area || state.clip_rect != clip);
        let bounds_changed = state.bounds != bounds || (has_area && !prev_has_area);
        state.clip_rect = clip;
        state.bounds = bounds;
        state.has_area = has_area;
        let controller = state.controller.clone();
        let clip_window = state.clip_window;
        let visible = state.visible && has_area;
        let visibility_changed = state.window_shown != visible;
        state.window_shown = visible;
        drop(state);
        if visibility_changed && visible {
            if let Some(controller) = &controller {
                self.resume_if_needed(controller);
            }
        }
        unsafe {
            if clip_changed {
                let _ = SetWindowPos(
                    clip_window,
                    None,
                    clip.left,
                    clip.top,
                    clip.right - clip.left,
                    clip.bottom - clip.top,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            if visibility_changed {
                let _ = ShowWindow(
                    clip_window,
                    if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
                );
            }
        }
        if let Some(controller) = controller {
            unsafe {
                if bounds_changed {
                    let _ = controller.SetBounds(bounds);
                }
                if visibility_changed {
                    let _ = controller.SetIsVisible(visible);
                    if visible {
                        let _ = controller.NotifyParentWindowPositionChanged();
                    }
                }
            }
        }
        self.apply_pending_focus_if_ready();
    }
    pub(crate) fn set_visible(&self, visible: bool) {
        let mut state = self.0.borrow_mut();
        state.visible = visible;
        let controller = state.controller.clone();
        let clip_window = state.clip_window;
        let bounds = state.bounds;
        let visible = visible && state.has_area;
        let visibility_changed = state.window_shown != visible;
        state.window_shown = visible;
        drop(state);
        if !visibility_changed {
            return;
        }
        if visible {
            if let Some(controller) = &controller {
                self.resume_if_needed(controller);
            }
        }
        if !visible {
            unsafe {
                let focused = GetFocus();
                if !focused.is_invalid()
                    && (focused == clip_window || IsChild(clip_window, focused).as_bool())
                {
                    if let Ok(parent) = GetParent(clip_window) {
                        if !parent.is_invalid() {
                            let _ = SetFocus(Some(parent));
                        }
                    }
                }
            }
        }
        unsafe {
            let _ = ShowWindow(
                clip_window,
                if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
            );
        }
        if let Some(controller) = controller {
            unsafe {
                if visible {
                    let _ = controller.SetBounds(bounds);
                }
                let _ = controller.SetIsVisible(visible);
                if visible {
                    let _ = controller.NotifyParentWindowPositionChanged();
                }
            }
        }
        self.apply_pending_focus_if_ready();
    }
    /// 窗口内浮层（菜单 / 弹层）开关。
    ///
    /// 浮层画在窗口自己的绘制层里，会被正文的 WebView2 子窗口盖住。打开时优先在点击
    /// 当下同步截取 `clip_window` 屏幕像素，在第一帧渲染前就就绪快照，避免异步
    /// `CapturePreview` 等待期内浮层被 WebView2 遮挡以及随后的切图闪烁；不满足
    /// 同步截屏条件时再回退到异步 `CapturePreview`。关闭时按需立即放回子窗口。
    pub(crate) fn set_popup_open(&self, open: bool, restore_visible: bool) {
        {
            let mut state = self.0.borrow_mut();
            state.popup_open = open;
            state.capture_seq = state.capture_seq.wrapping_add(1);
            state.capturing = false;
            // 旧快照一律作废：再次打开要重新拍（正文可能滚动过）。
            state.snapshot = None;
        }
        if open {
            if let Some((version, snap)) = self.capture_clip_window_sync() {
                let mut state = self.0.borrow_mut();
                if state.popup_open && state.version == version && !state.closed {
                    state.snapshot = Some((version, snap));
                }
            } else {
                self.capture_preview();
            }
        } else if restore_visible && self.0.borrow().loaded {
            self.set_visible(true);
        }
    }
    /// 浮层打开且快照已拍完（或没得拍）：子窗口该让位给快照了。
    /// 拍摄及解码期间子窗口必须保持可见，否则会拍到空白或出现白屏闪烁。
    pub(crate) fn popup_settled(&self) -> bool {
        let state = self.0.borrow();
        state.popup_open && !state.capturing
    }
    /// 当前文档的浮层快照（没有或已过期返回 None）。
    pub(crate) fn popup_snapshot(&self) -> Option<PopupSnapshot> {
        let state = self.0.borrow();
        if !state.popup_open {
            return None;
        }
        state
            .snapshot
            .as_ref()
            .filter(|(version, _)| *version == state.version)
            .map(|(_, snap)| snap.clone())
    }
    fn capture_clip_window_sync(&self) -> Option<(u64, PopupSnapshot)> {
        let (clip_window, version, bounds, renderer) = {
            let state = self.0.borrow();
            if !state.loaded || !state.window_shown || state.closed {
                return None;
            }
            (
                state.clip_window,
                state.version,
                state.bounds,
                state.svg_renderer.clone()?,
            )
        };
        let mut clip_rect = RECT::default();
        if unsafe { GetWindowRect(clip_window, &mut clip_rect) }.is_err() {
            return None;
        }
        let width = clip_rect.right - clip_rect.left;
        let height = clip_rect.bottom - clip_rect.top;
        if width <= 0 || height <= 0 {
            return None;
        }
        // 仅当宿主窗口处于前台且完整落在显示器内时，桌面 DC 才准确对应 WebView2 画面。
        let root = unsafe { GetAncestor(clip_window, GA_ROOT) };
        if root.is_invalid() || root != unsafe { GetForegroundWindow() } {
            return None;
        }
        let monitor = unsafe { MonitorFromRect(&clip_rect, MONITOR_DEFAULTTONULL) };
        if monitor.is_invalid() {
            return None;
        }
        let mut monitor_info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut monitor_info) }.as_bool() {
            return None;
        }
        let mon = monitor_info.rcMonitor;
        if clip_rect.left < mon.left
            || clip_rect.top < mon.top
            || clip_rect.right > mon.right
            || clip_rect.bottom > mon.bottom
        {
            return None;
        }

        let byte_len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;

        struct ScreenDcGuard(HDC);
        impl Drop for ScreenDcGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = ReleaseDC(None, self.0);
                }
            }
        }
        struct MemDcGuard(HDC);
        impl Drop for MemDcGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = DeleteDC(self.0);
                }
            }
        }
        struct BitmapGuard(HBITMAP);
        impl Drop for BitmapGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = DeleteObject(self.0.into());
                }
            }
        }
        struct SelectObjectGuard {
            mem_dc: HDC,
            old: HGDIOBJ,
        }
        impl Drop for SelectObjectGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = SelectObject(self.mem_dc, self.old);
                }
            }
        }

        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            return None;
        }
        let screen_dc = ScreenDcGuard(screen_dc);

        let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc.0)) };
        if mem_dc.is_invalid() {
            return None;
        }
        let mem_dc = MemDcGuard(mem_dc);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let hbitmap = unsafe {
            CreateDIBSection(Some(screen_dc.0), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        }
        .ok()?;
        let hbitmap = BitmapGuard(hbitmap);

        let old = unsafe { SelectObject(mem_dc.0, hbitmap.0.into()) };
        if old.is_invalid() || old.0 as isize == -1 {
            return None;
        }
        let _select_guard = SelectObjectGuard {
            mem_dc: mem_dc.0,
            old,
        };

        let blt_ok = unsafe {
            BitBlt(
                mem_dc.0,
                0,
                0,
                width,
                height,
                Some(screen_dc.0),
                clip_rect.left,
                clip_rect.top,
                SRCCOPY,
            )
        }
        .is_ok();
        let bgra = if blt_ok && !bits.is_null() {
            unsafe {
                let _ = GdiFlush();
            }
            Some(unsafe { std::slice::from_raw_parts(bits as *const u8, byte_len) }.to_vec())
        } else {
            None
        };
        drop(_select_guard);
        drop(hbitmap);
        drop(mem_dc);
        drop(screen_dc);
        let bmp = bmp_from_top_down_bgra(width, height, &bgra?)?;
        let image = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Bmp, bmp)
            .to_image_data(renderer)
            .ok()?;
        let unclipped =
            bounds.left == 0 && bounds.top == 0 && bounds.right == width && bounds.bottom == height;
        let clipped_rect_px = (!unclipped).then_some((-bounds.left, -bounds.top, width, height));
        Some((
            version,
            PopupSnapshot {
                image,
                clipped_rect_px,
            },
        ))
    }
    fn capture_preview(&self) {
        let (controller, version, seq) = {
            let mut state = self.0.borrow_mut();
            // 子窗口没显示出来时 CapturePreview 拍到的是空白，直接跳过。
            if !state.loaded || !state.window_shown {
                return;
            }
            if state.capturing {
                return;
            }
            state.capturing = true;
            (state.controller.clone(), state.version, state.capture_seq)
        };
        let weak = Rc::downgrade(&self.0);
        let fail = move || {
            if let Some(state) = weak.upgrade() {
                finish_capture(&state, version, seq, None);
            }
        };
        let Some(stream) = (unsafe { SHCreateMemStream(None) }) else {
            fail();
            return;
        };
        let capture_state = Rc::downgrade(&self.0);
        let capture_stream = stream.clone();
        let handler = CapturePreviewCompletedHandler::create(Box::new(
            move |result: windows::core::Result<()>| {
                let bytes = result.ok().and_then(|_| read_stream(&capture_stream));
                let Some(state) = capture_state.upgrade() else {
                    return Ok(());
                };
                let (active, window, renderer) = {
                    let inner = state.borrow();
                    let active = inner.popup_open
                        && inner.version == version
                        && inner.capture_seq == seq
                        && !inner.closed;
                    (
                        active,
                        inner.scroll_window.clone(),
                        inner.svg_renderer.clone(),
                    )
                };
                let (Some(bytes), true, Some(renderer)) = (bytes, active, renderer) else {
                    finish_capture(&state, version, seq, None);
                    return Ok(());
                };
                if let Some(window) = window {
                    let decode_state = Rc::downgrade(&state);
                    window
                        .spawn(async move |cx| {
                            let image = cx
                                .background_executor()
                                .spawn(async move {
                                    gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, bytes)
                                        .to_image_data(renderer)
                                        .ok()
                                })
                                .await;
                            if let Some(state) = decode_state.upgrade() {
                                finish_capture(&state, version, seq, image);
                            }
                        })
                        .detach();
                } else {
                    let image = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, bytes)
                        .to_image_data(renderer)
                        .ok();
                    finish_capture(&state, version, seq, image);
                }
                Ok(())
            },
        ));
        let Some(controller) = controller else {
            fail();
            return;
        };
        let captured = unsafe {
            controller.CoreWebView2().and_then(|view| {
                view.CapturePreview(
                    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                    &stream,
                    &handler,
                )
            })
        };
        if captured.is_err() {
            fail();
        }
    }
    pub(crate) fn load(&self, document: Vec<u8>) -> windows::core::Result<()> {
        self.load_with_remote(document, false)
    }
    pub(crate) fn load_with_remote(
        &self,
        document: Vec<u8>,
        allow_remote_images: bool,
    ) -> windows::core::Result<()> {
        self.load_document(document, allow_remote_images, DocumentMode::SingleBody)
    }
    pub(crate) fn unload_and_suspend(&self) {
        let _ = self.load_document_with_suspend(
            b"<!doctype html>".to_vec(),
            false,
            DocumentMode::SingleBody,
            true,
        );
    }
    pub(crate) fn load_document(
        &self,
        document: Vec<u8>,
        allow_remote_images: bool,
        mode: DocumentMode,
    ) -> windows::core::Result<()> {
        self.load_document_with_suspend(document, allow_remote_images, mode, false)
    }
    fn load_document_with_suspend(
        &self,
        document: Vec<u8>,
        allow_remote_images: bool,
        mode: DocumentMode,
        suspend_after_load: bool,
    ) -> windows::core::Result<()> {
        {
            let mut state = self.0.borrow_mut();
            if state.closed || state.failed {
                state.failed = true;
                state.notify_ui();
                return Ok(());
            }
        }
        self.set_visible(false);
        let mut state = self.0.borrow_mut();
        let prev_allowed = state.allow_remote_images;
        let next_fp = if mode == DocumentMode::SingleBody && !suspend_after_load {
            single_body_content_fingerprint(&document)
        } else {
            None
        };
        let prev_fp = state.single_body_fingerprint;
        let parent_hwnd = state.parent_window.0 as isize;
        let restored_ratio = match next_fp {
            Some(fp) if prev_fp == Some(fp) => state
                .single_body_scroll_ratio
                .map(|(_, ratio)| ratio)
                .or_else(|| lookup_single_body_scroll_ratio(parent_hwnd, fp)),
            Some(fp) => {
                if let Some(old_fp) = prev_fp {
                    remove_cached_single_body_scroll_ratio(parent_hwnd, old_fp);
                }
                lookup_single_body_scroll_ratio(parent_hwnd, fp)
            }
            None => None,
        };
        state.document = document;
        state.allow_remote_images = false;
        state.mode = mode;
        state.suspend_after_load = suspend_after_load;
        state.version = state.version.wrapping_add(1);
        state.loaded = false;
        state.navigation_id = None;
        state.snapshot = None;
        state.actions.clear();
        state.last_scroll_anchor = None;
        state.single_body_fingerprint = next_fp;
        state.pending_restore_scroll_ratio = restored_ratio;
        let next_version = state.version;
        state.single_body_scroll_ratio = restored_ratio.map(|ratio| (next_version, ratio));
        state.find_total_matches = 0;
        state.find_seq = state.find_seq.wrapping_add(1);
        if suspend_after_load {
            state.find_query.clear();
            state.find_active_match = 0;
        }
        state.editable_focused = false;
        state.focus_pending = false;
        state.js_menu_open = false;
        let version = state.version;
        let url = document_url(version);
        let controller = state.controller.clone();
        let scroll_window = state.scroll_window.clone();
        drop(state);
        if let Some(controller) = &controller {
            self.resume_if_needed(controller);
            if self.0.borrow().failed {
                return Ok(());
            }
            if let Ok(view) = unsafe { controller.CoreWebView2() } {
                let _ = unsafe { view.Stop() };
            }
            if prev_allowed || allow_remote_images {
                clear_webview_cookies(controller);
            }
        }
        self.0.borrow_mut().allow_remote_images = allow_remote_images;
        if let Some(controller) = controller {
            if let Err(error) = unsafe { navigate_to(&controller, &url) } {
                crate::app_log::log(
                    "WARN",
                    "webview",
                    &format!("WebView2 导航失败 (version={version}): {error}"),
                );
                let mut state = self.0.borrow_mut();
                state.navigation_id = None;
                state.suspend_after_load = false;
                state.failed = true;
                state.notify_ui();
                return Err(error);
            }
            if !suspend_after_load {
                schedule_load_watchdog(
                    &self.0,
                    scroll_window,
                    version,
                    std::time::Duration::from_secs(5),
                );
            }
        } else if !suspend_after_load {
            schedule_load_watchdog(
                &self.0,
                scroll_window,
                version,
                std::time::Duration::from_secs(10),
            );
        }
        Ok(())
    }
}

fn sync_controller_presentation(
    controller: &ICoreWebView2Controller,
    clip_window: HWND,
    bounds: RECT,
    visible: bool,
) {
    unsafe {
        let _ = ShowWindow(
            clip_window,
            if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
        );
        let _ = controller.SetBounds(bounds);
        let _ = controller.SetIsVisible(visible);
        if visible {
            let _ = controller.NotifyParentWindowPositionChanged();
        }
    }
}

fn schedule_load_watchdog(
    state: &Rc<RefCell<State>>,
    window: Option<AsyncWindowContext>,
    version: u64,
    timeout: std::time::Duration,
) {
    let Some(window) = window else {
        return;
    };
    let weak = Rc::downgrade(state);
    window
        .spawn(async move |cx| {
            cx.background_executor().timer(timeout).await;
            let Some(state) = weak.upgrade() else {
                return;
            };
            let mut inner = state.borrow_mut();
            if inner.version == version
                && !inner.loaded
                && !inner.failed
                && !inner.closed
                && !inner.suspend_after_load
            {
                crate::app_log::log(
                    "WARN",
                    "webview",
                    &format!("WebView2 正文加载超时 (version={version})，已降级为原生视图"),
                );
                inner.failed = true;
                inner.notify_ui();
            }
        })
        .detach();
}

fn needs_new_host(has_document: bool, old_allowed: bool, new_allowed: bool) -> bool {
    has_document && (old_allowed || new_allowed)
}

fn retired_resource_handler(state: &Weak<RefCell<State>>) -> bool {
    state.upgrade().is_none_or(|state| state.borrow().closed)
}

unsafe fn navigate_to(
    controller: &ICoreWebView2Controller,
    url: &str,
) -> windows::core::Result<()> {
    let url: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
    controller
        .CoreWebView2()?
        .Navigate(windows::core::PCWSTR(url.as_ptr()))
}

fn resume_controller(state: &Rc<RefCell<State>>, controller: &ICoreWebView2Controller) {
    {
        let mut inner = state.borrow_mut();
        inner.suspended = false;
        inner.suspending = false;
    }
    if let Ok(view) = unsafe { controller.CoreWebView2() } {
        if let Ok(view3) = view.cast::<ICoreWebView2_3>() {
            let mut is_suspended = windows::core::BOOL::default();
            if unsafe { view3.IsSuspended(&mut is_suspended) }.is_ok() && is_suspended.as_bool() {
                if let Err(err) = unsafe { view3.Resume() } {
                    crate::app_log::log(
                        "WARN",
                        "webview",
                        &format!("WebView2 唤醒恢复失败: {err}"),
                    );
                    let mut inner = state.borrow_mut();
                    inner.loaded = false;
                    inner.failed = true;
                    inner.notify_ui();
                }
            }
        }
    }
}

fn try_suspend_state(state: &Rc<RefCell<State>>) {
    let (controller, version) = {
        let mut inner = state.borrow_mut();
        if inner.closed || inner.visible || inner.popup_open || inner.suspended || inner.suspending
        {
            return;
        }
        let Some(controller) = inner.controller.clone() else {
            return;
        };
        inner.suspending = true;
        (controller, inner.version)
    };
    let Ok(view) = (unsafe { controller.CoreWebView2() }) else {
        state.borrow_mut().suspending = false;
        return;
    };
    let Ok(view3) = view.cast::<ICoreWebView2_3>() else {
        state.borrow_mut().suspending = false;
        return;
    };
    let weak = Rc::downgrade(state);
    let handler = TrySuspendCompletedHandler::create(Box::new(move |result, succeeded| {
        if let Some(state) = weak.upgrade() {
            if let Err(err) = &result {
                crate::app_log::log(
                    "WARN",
                    "webview",
                    &format!("WebView2 TrySuspend 返回错误: {err}"),
                );
            }
            let did_suspend = result.is_ok() && succeeded;
            let resume_ctrl = {
                let mut inner = state.borrow_mut();
                inner.suspending = false;
                if inner.closed {
                    None
                } else if inner.version == version && !inner.visible && !inner.popup_open {
                    inner.suspended = did_suspend;
                    None
                } else {
                    inner.suspended = false;
                    did_suspend.then(|| inner.controller.clone()).flatten()
                }
            };
            if let Some(ctrl) = resume_ctrl {
                resume_controller(&state, &ctrl);
                let (clip_window, bounds, should_show) = {
                    let inner = state.borrow();
                    (
                        inner.clip_window,
                        inner.bounds,
                        !inner.closed && !inner.failed && inner.visible && inner.has_area,
                    )
                };
                if should_show {
                    sync_controller_presentation(&ctrl, clip_window, bounds, true);
                }
            }
        }
        Ok(())
    }));
    if let Err(err) = unsafe { view3.TrySuspend(&handler) } {
        crate::app_log::log(
            "WARN",
            "webview",
            &format!("调用 WebView2 TrySuspend 失败: {err}"),
        );
        state.borrow_mut().suspending = false;
    }
}

impl Drop for WebViewHost {
    fn drop(&mut self) {
        let mut state = self.0.borrow_mut();
        state.closed = true;
        state.document.clear();
        let controller = state.controller.take();
        let clip_window = state.clip_window;
        drop(state);
        if let Some(controller) = controller {
            clear_webview_cookies(&controller);
            unsafe {
                let _ = controller.Close();
            }
        }
        unsafe {
            if IsWindow(Some(clip_window)).as_bool() {
                let _ = DestroyWindow(clip_window);
            }
        }
    }
}

pub(crate) fn parse_thread_action(message: &str) -> Option<WebViewAction> {
    let mut parts = message.split(':');
    let verb = parts.next()?;
    let id: u32 = parts.next()?.parse().ok()?;
    let third = parts.next();
    if parts.next().is_some() {
        return None;
    }
    match (verb, third) {
        ("card-fold", Some("1")) => Some(WebViewAction::CardFold {
            msg_id: id,
            collapsed: true,
        }),
        ("card-fold", Some("0")) => Some(WebViewAction::CardFold {
            msg_id: id,
            collapsed: false,
        }),
        ("card-reply", None) => Some(WebViewAction::CardReply(id)),
        ("card-reply-all", None) => Some(WebViewAction::CardReplyAll(id)),
        ("card-forward", None) => Some(WebViewAction::CardForward(id)),
        ("card-mark-unread", None) => Some(WebViewAction::CardMarkUnread(id)),
        ("card-toggle-flag", None) => Some(WebViewAction::CardToggleFlag(id)),
        ("card-archive", None) => Some(WebViewAction::CardArchive(id)),
        ("card-delete", None) => Some(WebViewAction::CardDelete(id)),
        ("card-export-eml", None) => Some(WebViewAction::CardExportEml(id)),
        ("card-copy-body", None) => Some(WebViewAction::CardCopyBody(id)),
        ("card-toggle-raw", None) => Some(WebViewAction::CardToggleRaw(id)),
        ("card-unsub", None) => Some(WebViewAction::CardUnsubscribe(id)),
        ("card-allow-remote", None) => Some(WebViewAction::CardAllowRemote(id)),
        ("card-load-body", None) => Some(WebViewAction::CardLoadBody(id)),
        ("card-pgp-retry", None) => Some(WebViewAction::CardPgpRetry(id)),
        ("card-save-att", None) => Some(WebViewAction::CardSaveAttachment(id)),
        ("card-save-all-atts", None) => Some(WebViewAction::CardSaveAllAttachments(id)),
        ("card-ics", Some("ACCEPTED")) => Some(WebViewAction::CardIcsReply {
            msg_id: id,
            status: "ACCEPTED",
        }),
        ("card-ics", Some("TENTATIVE")) => Some(WebViewAction::CardIcsReply {
            msg_id: id,
            status: "TENTATIVE",
        }),
        ("card-ics", Some("DECLINED")) => Some(WebViewAction::CardIcsReply {
            msg_id: id,
            status: "DECLINED",
        }),
        ("card-mdn", Some("send")) => Some(WebViewAction::CardMdn {
            msg_id: id,
            send: true,
        }),
        ("card-mdn", Some("ignore")) => Some(WebViewAction::CardMdn {
            msg_id: id,
            send: false,
        }),
        ("card-translate", None) => Some(WebViewAction::CardTranslate(id)),
        ("card-translate-toggle", None) => Some(WebViewAction::CardTranslateToggle(id)),
        ("card-translate-dismiss", None) => Some(WebViewAction::CardTranslateDismiss(id)),
        ("scroll-anchor", Some(raw_offset)) => {
            let offset: i32 = raw_offset.parse().ok()?;
            (offset >= 0).then(|| WebViewAction::ScrollAnchor {
                msg_id: id,
                offset_px: offset.min(200_000),
            })
        }
        _ => None,
    }
}

/// 记录正文选区复制（单封与线程模式均可用）。来源必须是当前版本文档。
fn record_copy_selection(state: &Rc<RefCell<State>>, source: &str, text: String) -> bool {
    if text.is_empty() {
        return false;
    }
    let mut inner = state.borrow_mut();
    if inner.closed || !inner.loaded || !allow_main_navigation(source, inner.version) {
        return false;
    }
    let version = inner.version;
    inner
        .actions
        .push((version, WebViewAction::CopySelection(text)));
    inner.notify_ui();
    true
}

fn parse_scroll_ratio(message: &str) -> Option<f64> {
    let raw = message.strip_prefix("scroll-ratio:")?;
    let ratio: f64 = raw.parse().ok()?;
    (ratio.is_finite() && (0.0..=1.0).contains(&ratio)).then_some(ratio)
}

fn parse_bool_flag(message: &str, prefix: &str) -> Option<bool> {
    match message.strip_prefix(prefix)? {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

fn record_single_body_scroll_ratio(
    state: &Rc<RefCell<State>>,
    source: &str,
    message: &str,
) -> bool {
    let Some(ratio) = parse_scroll_ratio(message) else {
        return false;
    };
    let mut inner = state.borrow_mut();
    if inner.closed
        || !inner.loaded
        || inner.mode != DocumentMode::SingleBody
        || !allow_main_navigation(source, inner.version)
    {
        return false;
    }
    let version = inner.version;
    inner.single_body_scroll_ratio = Some((version, ratio));
    if let Some(fp) = inner.single_body_fingerprint {
        cache_single_body_scroll_ratio(inner.parent_window.0 as isize, fp, ratio);
    }
    true
}

fn record_editable_focus(state: &Rc<RefCell<State>>, source: &str, focused: bool) -> bool {
    let mut inner = state.borrow_mut();
    if inner.closed || !inner.loaded || !allow_main_navigation(source, inner.version) {
        return false;
    }
    inner.editable_focused = focused;
    true
}

fn record_js_menu_open(state: &Rc<RefCell<State>>, source: &str, open: bool) -> bool {
    let mut inner = state.borrow_mut();
    if inner.closed || !inner.loaded || !allow_main_navigation(source, inner.version) {
        return false;
    }
    inner.js_menu_open = open;
    true
}

fn parse_find_result(message: &str) -> Option<(u64, usize, usize)> {
    let rest = message.strip_prefix("find-result:")?;
    let mut parts = rest.split(':');
    let seq: u64 = parts.next()?.parse().ok()?;
    let total: usize = parts.next()?.parse().ok()?;
    let raw_active: usize = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let active = if total == 0 || raw_active >= total {
        0
    } else {
        raw_active
    };
    Some((seq, total, active))
}

fn record_find_result(state: &Rc<RefCell<State>>, source: &str, message: &str) -> bool {
    let Some((seq, total, active)) = parse_find_result(message) else {
        return false;
    };
    let mut inner = state.borrow_mut();
    if inner.closed
        || !inner.loaded
        || !allow_main_navigation(source, inner.version)
        || seq != inner.find_seq
        || inner.find_query.trim().is_empty()
    {
        return false;
    }
    inner.find_total_matches = total;
    inner.find_active_match = active;
    let version = inner.version;
    inner
        .actions
        .push((version, WebViewAction::FindResult { total, active }));
    inner.notify_ui();
    true
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct KeyModifiers {
    ctrl: bool,
    shift: bool,
    alt: bool,
    win: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AcceleratorDecision {
    AllowWebView,
    ConsumeOnly,
    ForwardToParent { transfer_focus: bool },
}

fn is_vk_down(vk: u16) -> bool {
    unsafe { GetKeyState(vk as i32) < 0 }
}

fn current_key_modifiers(menu_key_down: bool) -> KeyModifiers {
    KeyModifiers {
        ctrl: is_vk_down(VK_CONTROL.0) || is_vk_down(VK_LCONTROL.0) || is_vk_down(VK_RCONTROL.0),
        shift: is_vk_down(VK_SHIFT.0) || is_vk_down(VK_LSHIFT.0) || is_vk_down(VK_RSHIFT.0),
        alt: menu_key_down
            || is_vk_down(VK_MENU.0)
            || is_vk_down(VK_LMENU.0)
            || is_vk_down(VK_RMENU.0),
        win: is_vk_down(VK_LWIN.0) || is_vk_down(VK_RWIN.0),
    }
}

fn is_modifier_vk(vk: u32) -> bool {
    matches!(
        vk,
        x if x == VK_SHIFT.0 as u32
            || x == VK_CONTROL.0 as u32
            || x == VK_MENU.0 as u32
            || x == VK_LSHIFT.0 as u32
            || x == VK_RSHIFT.0 as u32
            || x == VK_LCONTROL.0 as u32
            || x == VK_RCONTROL.0 as u32
            || x == VK_LMENU.0 as u32
            || x == VK_RMENU.0 as u32
            || x == VK_LWIN.0 as u32
            || x == VK_RWIN.0 as u32
            || x == VK_CAPITAL.0 as u32
            || x == VK_NUMLOCK.0 as u32
            || x == VK_SCROLL.0 as u32
    )
}

fn classify_accelerator_key(
    vk: u32,
    mods: KeyModifiers,
    mode: DocumentMode,
    editable_focused: bool,
    js_menu_open: bool,
) -> AcceleratorDecision {
    if is_modifier_vk(vk) || mods.win {
        return AcceleratorDecision::AllowWebView;
    }

    if mode == DocumentMode::ComposeEditor {
        if mods.ctrl && mods.alt {
            if !mods.shift
                && matches!(vk, x if x == b'1' as u32 || x == b'2' as u32 || x == b'3' as u32)
            {
                return AcceleratorDecision::ForwardToParent {
                    transfer_focus: false,
                };
            }
            return AcceleratorDecision::AllowWebView;
        }
        if mods.alt {
            if !mods.ctrl
                && (vk == VK_LEFT.0 as u32
                    || vk == VK_RIGHT.0 as u32
                    || vk == VK_HOME.0 as u32
                    || (!mods.shift && vk == b'D' as u32))
            {
                return AcceleratorDecision::ConsumeOnly;
            }
            return AcceleratorDecision::AllowWebView;
        }
        if mods.ctrl {
            return match vk {
                // 富文本编辑快捷键与 Ctrl+Enter/Ctrl+S/Ctrl+K（由 compose_editor.js 先 flush 再通知宿主）。
                x if !mods.shift
                    && matches!(
                        x,
                        x if x == b'B' as u32
                            || x == b'I' as u32
                            || x == b'U' as u32
                            || x == b'Z' as u32
                            || x == b'Y' as u32
                            || x == b'C' as u32
                            || x == b'X' as u32
                            || x == b'V' as u32
                            || x == b'A' as u32
                            || x == b'K' as u32
                            || x == b'S' as u32
                            || x == VK_RETURN.0 as u32
                    ) =>
                {
                    AcceleratorDecision::AllowWebView
                }
                x if mods.shift && (x == b'Z' as u32 || x == b'X' as u32) => {
                    AcceleratorDecision::AllowWebView
                }
                x if mods.shift && x == b'K' as u32 => AcceleratorDecision::ForwardToParent {
                    transfer_focus: true,
                },
                x if mods.shift && (x == b'I' as u32 || x == b'J' as u32 || x == b'C' as u32) => {
                    AcceleratorDecision::ConsumeOnly
                }
                x if x == b'R' as u32
                    || x == b'W' as u32
                    || x == b'N' as u32
                    || x == b'F' as u32
                    || x == b'P' as u32
                    || x == b'O' as u32
                    || x == b'G' as u32
                    || x == b'H' as u32
                    || x == b'J' as u32
                    || x == b'D' as u32
                    || x == b'L' as u32
                    || x == b'T' as u32
                    || x == VK_OEM_PLUS.0 as u32
                    || x == VK_ADD.0 as u32
                    || x == VK_OEM_MINUS.0 as u32
                    || x == VK_SUBTRACT.0 as u32
                    || x == b'0' as u32
                    || x == VK_NUMPAD0.0 as u32
                    || x == VK_F4.0 as u32
                    || x == VK_F5.0 as u32 =>
                {
                    AcceleratorDecision::ConsumeOnly
                }
                _ => AcceleratorDecision::AllowWebView,
            };
        }
        if vk == VK_ESCAPE.0 as u32 && !mods.shift {
            return if js_menu_open {
                AcceleratorDecision::AllowWebView
            } else {
                AcceleratorDecision::ForwardToParent {
                    transfer_focus: false,
                }
            };
        }
        if vk == VK_F1.0 as u32 && !mods.shift {
            return AcceleratorDecision::ForwardToParent {
                transfer_focus: true,
            };
        }
        if vk == VK_F11.0 as u32 && !mods.shift {
            return AcceleratorDecision::ForwardToParent {
                transfer_focus: false,
            };
        }
        if vk == VK_F3.0 as u32
            || vk == VK_F5.0 as u32
            || vk == VK_F6.0 as u32
            || vk == VK_F10.0 as u32
            || vk == VK_F12.0 as u32
            || vk == VK_BROWSER_BACK.0 as u32
            || vk == VK_BROWSER_FORWARD.0 as u32
            || vk == VK_BROWSER_REFRESH.0 as u32
            || vk == VK_BROWSER_STOP.0 as u32
            || vk == VK_BROWSER_HOME.0 as u32
        {
            return AcceleratorDecision::ConsumeOnly;
        }
        return AcceleratorDecision::AllowWebView;
    }

    if mods.ctrl && mods.alt {
        if !mods.shift
            && matches!(vk, x if x == b'1' as u32 || x == b'2' as u32 || x == b'3' as u32)
        {
            return AcceleratorDecision::ForwardToParent {
                transfer_focus: false,
            };
        }
        return AcceleratorDecision::AllowWebView;
    }

    if mods.alt {
        if !mods.ctrl
            && (vk == VK_LEFT.0 as u32
                || vk == VK_RIGHT.0 as u32
                || vk == VK_HOME.0 as u32
                || (!mods.shift && vk == b'D' as u32))
        {
            return AcceleratorDecision::ConsumeOnly;
        }
        return AcceleratorDecision::AllowWebView;
    }

    if mods.ctrl {
        return match vk {
            // 文本选区复制/全选/剪切/粘贴绝不劫持。
            x if !mods.shift
                && (x == b'C' as u32
                    || x == b'A' as u32
                    || x == b'V' as u32
                    || x == b'X' as u32) =>
            {
                AcceleratorDecision::AllowWebView
            }
            x if !mods.shift && x == b'Z' as u32 => {
                if editable_focused {
                    AcceleratorDecision::AllowWebView
                } else {
                    AcceleratorDecision::ForwardToParent {
                        transfer_focus: false,
                    }
                }
            }
            // 应用级 Ctrl 组合键（同时屏蔽 Chromium 刷新/查找/查看源码/缩放/关闭标签）。
            x if !mods.shift && (x == b'F' as u32 || x == b'N' as u32) => {
                AcceleratorDecision::ForwardToParent {
                    transfer_focus: true,
                }
            }
            x if x == b'K' as u32 || x == b'R' as u32 => AcceleratorDecision::ForwardToParent {
                transfer_focus: true,
            },
            x if !mods.shift && x == VK_OEM_COMMA.0 as u32 => {
                AcceleratorDecision::ForwardToParent {
                    transfer_focus: true,
                }
            }
            x if !mods.shift
                && (x == b'W' as u32
                    || x == b'U' as u32
                    || x == b'Q' as u32
                    || x == VK_RETURN.0 as u32) =>
            {
                AcceleratorDecision::ForwardToParent {
                    transfer_focus: false,
                }
            }
            x if mods.shift && (x == b'A' as u32 || x == b'F' as u32 || x == b'L' as u32) => {
                AcceleratorDecision::ForwardToParent {
                    transfer_focus: false,
                }
            }
            x if !mods.shift
                && (x == VK_OEM_PLUS.0 as u32
                    || x == VK_ADD.0 as u32
                    || x == VK_OEM_MINUS.0 as u32
                    || x == VK_SUBTRACT.0 as u32
                    || x == b'0' as u32
                    || x == VK_NUMPAD0.0 as u32) =>
            {
                AcceleratorDecision::ForwardToParent {
                    transfer_focus: false,
                }
            }
            // 屏蔽 WebView2 默认缩放/打印/保存/打开/页内查找/开发者工具/刷新/历史/标签热键。
            x if x == VK_OEM_PLUS.0 as u32
                || x == VK_ADD.0 as u32
                || x == VK_OEM_MINUS.0 as u32
                || x == VK_SUBTRACT.0 as u32
                || x == b'0' as u32
                || x == VK_NUMPAD0.0 as u32
                || x == b'P' as u32
                || x == b'S' as u32
                || x == b'O' as u32
                || x == b'G' as u32
                || x == b'H' as u32
                || x == b'J' as u32
                || x == b'D' as u32
                || x == b'L' as u32
                || x == b'T' as u32
                || x == VK_F4.0 as u32
                || x == VK_F5.0 as u32
                || (mods.shift
                    && (x == b'C' as u32
                        || x == b'I' as u32
                        || x == b'J' as u32
                        || x == b'N' as u32
                        || x == b'U' as u32
                        || x == b'W' as u32
                        || x == VK_DELETE.0 as u32)) =>
            {
                AcceleratorDecision::ConsumeOnly
            }
            _ => AcceleratorDecision::AllowWebView,
        };
    }

    // 无 Ctrl / Alt / Win 修饰键：
    if vk == VK_ESCAPE.0 as u32 && !mods.shift {
        return if js_menu_open {
            AcceleratorDecision::AllowWebView
        } else {
            AcceleratorDecision::ForwardToParent {
                transfer_focus: false,
            }
        };
    }

    if vk == VK_F1.0 as u32 && !mods.shift {
        return AcceleratorDecision::ForwardToParent {
            transfer_focus: true,
        };
    }
    if vk == VK_F5.0 as u32 {
        return if !mods.shift {
            AcceleratorDecision::ForwardToParent {
                transfer_focus: false,
            }
        } else {
            AcceleratorDecision::ConsumeOnly
        };
    }
    if vk == VK_F11.0 as u32 && !mods.shift {
        return AcceleratorDecision::ForwardToParent {
            transfer_focus: false,
        };
    }
    if vk == VK_F3.0 as u32
        || vk == VK_F6.0 as u32
        || vk == VK_F10.0 as u32
        || vk == VK_F12.0 as u32
        || vk == VK_BROWSER_BACK.0 as u32
        || vk == VK_BROWSER_FORWARD.0 as u32
        || vk == VK_BROWSER_REFRESH.0 as u32
        || vk == VK_BROWSER_STOP.0 as u32
        || vk == VK_BROWSER_HOME.0 as u32
    {
        return AcceleratorDecision::ConsumeOnly;
    }

    if editable_focused {
        return AcceleratorDecision::AllowWebView;
    }

    if !mods.shift {
        if vk == b'R' as u32 || vk == b'F' as u32 || vk == b'C' as u32 || vk == VK_OEM_2.0 as u32 {
            return AcceleratorDecision::ForwardToParent {
                transfer_focus: true,
            };
        }
        if matches!(
            vk,
            x if x == b'J' as u32
                || x == b'K' as u32
                || x == b'A' as u32
                || x == b'D' as u32
                || x == b'S' as u32
                || x == b'M' as u32
                || x == b'W' as u32
                || x == b'B' as u32
                || x == b'U' as u32
                || x == VK_DELETE.0 as u32
                || x == VK_BACK.0 as u32
                || (b'1' as u32..=b'9' as u32).contains(&x)
        ) {
            return AcceleratorDecision::ForwardToParent {
                transfer_focus: false,
            };
        }
    } else {
        if vk == b'R' as u32 || vk == VK_OEM_2.0 as u32 {
            return AcceleratorDecision::ForwardToParent {
                transfer_focus: true,
            };
        }
        if vk == b'1' as u32 {
            return AcceleratorDecision::ForwardToParent {
                transfer_focus: false,
            };
        }
    }

    AcceleratorDecision::AllowWebView
}

/// 在 JSON 对象字面量字符串中按顶层键名定位值的起始位置（不依赖 `serde_json`）。
fn json_value_after_key<'a>(obj: &'a str, key: &str) -> Option<&'a str> {
    let bytes = obj.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'"' => {
                let (decoded, next) = parse_json_string(obj, i)?;
                i = next;
                if depth == 1 && decoded == key {
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b':') {
                        i += 1;
                        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                            i += 1;
                        }
                        return Some(&obj[i..]);
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    None
}

fn parse_json_string(input: &str, start: usize) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Some((out, i + 1));
        }
        if b == b'\\' {
            i += 1;
            let esc = *bytes.get(i)?;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{0008}'),
                b'f' => out.push('\u{000C}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let hex = input.get(i + 1..i + 5)?;
                    let code = u16::from_str_radix(hex, 16).ok()?;
                    i += 4;
                    if (0xD800..=0xDBFF).contains(&code) {
                        if bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 2) == Some(&b'u') {
                            let low_hex = input.get(i + 3..i + 7)?;
                            let low = u16::from_str_radix(low_hex, 16).ok()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            let combined = 0x10000
                                + (((code - 0xD800) as u32) << 10)
                                + ((low - 0xDC00) as u32);
                            out.push(char::from_u32(combined)?);
                            i += 6;
                        } else {
                            return None;
                        }
                    } else if (0xDC00..=0xDFFF).contains(&code) {
                        return None;
                    } else {
                        out.push(char::from_u32(code as u32)?);
                    }
                }
                _ => return None,
            }
            i += 1;
        } else {
            let rest = &input[i..];
            let ch = rest.chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

fn json_get_str(obj: &str, key: &str) -> Option<String> {
    let rest = json_value_after_key(obj, key)?;
    parse_json_string(rest, 0).map(|(s, _)| s)
}

fn json_get_u64(obj: &str, key: &str) -> Option<u64> {
    let rest = json_value_after_key(obj, key)?;
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    rest[..digits_len].parse::<u64>().ok()
}

fn json_get_bool(obj: &str, key: &str) -> Option<bool> {
    let rest = json_value_after_key(obj, key)?;
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn parse_compose_editor_message(message: &str) -> Option<ComposeEditorEvent> {
    if let Some(json_str) = message.strip_prefix("editor-change:") {
        let doc_version = json_get_u64(json_str, "docVersion")?;
        let html = json_get_str(json_str, "html")?;
        let text_len = json_get_u64(json_str, "textLen").unwrap_or(0) as usize;
        return Some(ComposeEditorEvent::Changed {
            doc_version,
            html,
            text_len,
        });
    }
    if let Some(json_str) = message.strip_prefix("editor-state:") {
        let b = |k: &str| json_get_bool(json_str, k).unwrap_or(false);
        let heading = json_get_u64(json_str, "heading").unwrap_or(0).min(3) as u8;
        let selected_text = json_get_str(json_str, "selectedText").unwrap_or_default();
        return Some(ComposeEditorEvent::FormatState {
            state: ComposeEditorFormatState {
                bold: b("bold"),
                italic: b("italic"),
                underline: b("underline"),
                strike: b("strike"),
                ul: b("ul"),
                ol: b("ol"),
                blockquote: b("blockquote"),
                code_block: b("codeBlock"),
                heading,
                has_selection: b("hasSelection"),
            },
            selected_text,
        });
    }
    if let Some(action) = message.strip_prefix("editor-action:") {
        if action == "ready" {
            return Some(ComposeEditorEvent::Ready);
        }
        if action == "failed" {
            return Some(ComposeEditorEvent::Failed);
        }
        if action == "send" {
            return Some(ComposeEditorEvent::RequestSend);
        }
        if action == "save-draft" {
            return Some(ComposeEditorEvent::RequestSaveDraft);
        }
        if action == "paste-native" {
            return Some(ComposeEditorEvent::RequestNativePaste { plain_only: false });
        }
        if action == "paste-plain" {
            return Some(ComposeEditorEvent::RequestNativePaste { plain_only: true });
        }
        if let Some(selected_text) = action.strip_prefix("open-link:") {
            return Some(ComposeEditorEvent::RequestOpenLink {
                selected_text: selected_text.to_string(),
            });
        }
    }
    None
}

fn record_compose_editor_event(state: &Rc<RefCell<State>>, source: &str, message: &str) -> bool {
    let Some(event) = parse_compose_editor_message(message) else {
        return false;
    };
    let mut inner = state.borrow_mut();
    if inner.closed
        || !inner.loaded
        || inner.mode != DocumentMode::ComposeEditor
        || !allow_main_navigation(source, inner.version)
    {
        return false;
    }
    if matches!(event, ComposeEditorEvent::Failed) {
        inner.failed = true;
    }
    let version = inner.version;
    inner.editor_events.push((version, event));
    inner.notify_ui();
    true
}

fn record_thread_action(state: &Rc<RefCell<State>>, source: &str, message: &str) -> bool {
    let Some(action) = parse_thread_action(message) else {
        return false;
    };
    let mut inner = state.borrow_mut();
    if inner.closed
        || !inner.loaded
        || inner.mode != DocumentMode::ThreadContainer
        || !allow_main_navigation(source, inner.version)
    {
        return false;
    }
    let version = inner.version;
    match action {
        WebViewAction::ScrollAnchor { msg_id, offset_px } => {
            inner.last_scroll_anchor = Some((version, msg_id, offset_px));
        }
        other => {
            inner.actions.push((version, other));
            inner.notify_ui();
        }
    }
    true
}

unsafe fn configure(
    env: &ICoreWebView2Environment,
    controller: &ICoreWebView2Controller,
    state: Weak<RefCell<State>>,
) -> windows::core::Result<()> {
    let view = controller.CoreWebView2()?;
    if let Ok(settings) = unsafe { view.Settings() } {
        unsafe {
            let _ = settings.SetAreDevToolsEnabled(false);
            let _ = settings.SetIsStatusBarEnabled(false);
            let _ = settings.SetIsZoomControlEnabled(false);
            let _ = settings.SetAreDefaultContextMenusEnabled(false);
        }
    }
    let mut token = 0;
    let accel_state = state.clone();
    let accel = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            return Ok(());
        };
        let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
        let mut vk = 0u32;
        let mut key_lparam = 0i32;
        let mut status = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
        unsafe {
            args.KeyEventKind(&mut kind)?;
            args.VirtualKey(&mut vk)?;
            args.KeyEventLParam(&mut key_lparam)?;
            args.PhysicalKeyStatus(&mut status)?;
        }
        if !matches!(
            kind,
            COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN | COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
        ) {
            return Ok(());
        }
        let mods = current_key_modifiers(status.IsMenuKeyDown.as_bool());
        let (mode, editable_focused, js_menu_open, target_hwnd) = accel_state
            .upgrade()
            .map(|s| {
                let inner = s.borrow();
                let root = unsafe { GetAncestor(inner.clip_window, GA_ROOT) };
                let hwnd = if !root.is_invalid() {
                    root
                } else {
                    inner.parent_window
                };
                (inner.mode, inner.editable_focused, inner.js_menu_open, hwnd)
            })
            .unwrap_or((DocumentMode::SingleBody, false, false, HWND::default()));

        match classify_accelerator_key(vk, mods, mode, editable_focused, js_menu_open) {
            AcceleratorDecision::AllowWebView => {}
            AcceleratorDecision::ConsumeOnly => unsafe {
                args.SetHandled(true)?;
            },
            AcceleratorDecision::ForwardToParent { transfer_focus } => unsafe {
                args.SetHandled(true)?;
                if !target_hwnd.is_invalid() && IsWindow(Some(target_hwnd)).as_bool() {
                    if transfer_focus {
                        let _ = SetFocus(Some(target_hwnd));
                    }
                    let msg = if kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN {
                        WM_SYSKEYDOWN
                    } else {
                        WM_KEYDOWN
                    };
                    let _ = PostMessageW(
                        Some(target_hwnd),
                        msg,
                        WPARAM(vk as usize),
                        LPARAM(key_lparam as isize),
                    );
                }
            },
        }
        Ok(())
    }));
    let _ = controller.add_AcceleratorKeyPressed(&accel, &mut token);
    let nav_state = state.clone();
    let nav = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut uri = windows::core::PWSTR::null();
            unsafe {
                args.Uri(&mut uri)?;
            }
            let url = webview2_com::take_pwstr(uri);
            let allowed = nav_state
                .upgrade()
                .is_some_and(|state| should_allow_main_navigation(&state.borrow(), &url));
            if allowed {
                let mut id = 0;
                unsafe {
                    args.NavigationId(&mut id)?;
                }
                if let Some(state) = nav_state.upgrade() {
                    state.borrow_mut().navigation_id = Some(id);
                }
            }
            unsafe {
                args.SetCancel(!allowed)?;
            }
        }
        Ok(())
    }));
    view.add_NavigationStarting(&nav, &mut token)?;
    if let Ok(view2) = view.cast::<ICoreWebView2_2>() {
        let dom_state = state.clone();
        let dom_loaded = DOMContentLoadedEventHandler::create(Box::new(move |view, args| {
            if let (Some(state), Some(args)) = (dom_state.upgrade(), args) {
                let mut id = 0;
                unsafe {
                    args.NavigationId(&mut id)?;
                }
                let matched = apply_dom_content_loaded(&mut state.borrow_mut(), id);
                if matched {
                    maybe_install_bridge_script(&state, view.as_ref());
                }
            }
            Ok(())
        }));
        let _ = view2.add_DOMContentLoaded(&dom_loaded, &mut token);
    }
    let complete_state = state.clone();
    let complete = NavigationCompletedEventHandler::create(Box::new(move |view, args| {
        if let (Some(state), Some(args)) = (complete_state.upgrade(), args) {
            let mut id = 0;
            let mut success = windows::core::BOOL::default();
            unsafe {
                args.NavigationId(&mut id)?;
                args.IsSuccess(&mut success)?;
            }
            if !success.as_bool() {
                let mut err_status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                let _ = unsafe { args.WebErrorStatus(&mut err_status) };
                crate::app_log::log(
                    "WARN",
                    "webview",
                    &format!(
                        "WebView2 导航完成失败: nav_id={id}, status={}",
                        err_status.0
                    ),
                );
            }
            let matched =
                apply_navigation_completed(&mut state.borrow_mut(), id, success.as_bool());
            if matched {
                maybe_install_bridge_script(&state, view.as_ref());
                let should_suspend = {
                    let mut inner = state.borrow_mut();
                    let flag = inner.suspend_after_load
                        && !inner.visible
                        && !inner.popup_open
                        && !inner.closed;
                    inner.suspend_after_load = false;
                    flag
                };
                if should_suspend {
                    try_suspend_state(&state);
                }
            }
        }
        Ok(())
    }));
    view.add_NavigationCompleted(&complete, &mut token)?;
    let message_state = state.clone();
    let web_message = WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
        if let (Some(state), Some(args)) = (message_state.upgrade(), args) {
            let mut message = windows::core::PWSTR::null();
            if unsafe { args.TryGetWebMessageAsString(&mut message) }.is_ok() {
                let message = webview2_com::take_pwstr(message);
                let mut source = windows::core::PWSTR::null();
                unsafe { args.Source(&mut source)? };
                let source = webview2_com::take_pwstr(source);
                if let Some(text) = message.strip_prefix("copy-selection:") {
                    record_copy_selection(&state, &source, text.to_string());
                } else if let Some(url) = open_link_message(&message) {
                    record_script_link(&state, &source, url);
                } else if message.starts_with("scroll-ratio:") {
                    record_single_body_scroll_ratio(&state, &source, &message);
                } else if let Some(focused) = parse_bool_flag(&message, "editable-focus:") {
                    record_editable_focus(&state, &source, focused);
                } else if let Some(open) = parse_bool_flag(&message, "menu-open:") {
                    record_js_menu_open(&state, &source, open);
                } else if message.starts_with("find-result:") {
                    record_find_result(&state, &source, &message);
                } else if message.starts_with("editor-") {
                    record_compose_editor_event(&state, &source, &message);
                } else {
                    record_thread_action(&state, &source, &message);
                }
            }
        }
        Ok(())
    }));
    view.add_WebMessageReceived(&web_message, &mut token)?;
    let failure_state = state.clone();
    let failure = ProcessFailedEventHandler::create(Box::new(move |_, args| {
        let mut browser_exited = false;
        let mut failed_kind: Option<i32> = None;
        if let Some(args) = args {
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            if unsafe { args.ProcessFailedKind(&mut kind) }.is_ok() {
                failed_kind = Some(kind.0);
                if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                    browser_exited = true;
                    let waiters = ENVIRONMENT.with(|shared| {
                        let mut shared = shared.borrow_mut();
                        shared.environment = None;
                        shared.creating = false;
                        std::mem::take(&mut shared.waiters)
                    });
                    for (_, weak) in waiters {
                        if let Some(state) = weak.upgrade() {
                            let mut inner = state.borrow_mut();
                            inner.failed = true;
                            inner.notify_ui();
                        }
                    }
                }
            }
        }
        let (mode_for_log, version_for_log) = failure_state
            .upgrade()
            .map(|s| {
                let st = s.borrow();
                (st.mode, st.version)
            })
            .unwrap_or((DocumentMode::SingleBody, 0));
        crate::app_log::log(
            "WARN",
            "webview",
            &format!(
                "WebView2 进程异常退出/无响应: kind={failed_kind:?}, browser_exited={browser_exited}, mode={mode_for_log:?}, version={version_for_log}"
            ),
        );
        if let Some(state) = failure_state.upgrade() {
            let (clip_window, controller_to_close) = {
                let mut state = state.borrow_mut();
                state.loaded = false;
                state.failed = true;
                state.window_shown = false;
                let ctrl = if browser_exited {
                    state.controller.take()
                } else {
                    None
                };
                state.notify_ui();
                (state.clip_window, ctrl)
            };
            unsafe {
                let _ = ShowWindow(clip_window, SW_HIDE);
            }
            if let Some(ctrl) = controller_to_close {
                unsafe {
                    let _ = ctrl.Close();
                }
            }
        }
        Ok(())
    }));
    view.add_ProcessFailed(&failure, &mut token)?;
    let frame_state = state.clone();
    let frame = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut uri = windows::core::PWSTR::null();
            unsafe {
                args.Uri(&mut uri)?;
            }
            let url = webview2_com::take_pwstr(uri);
            let mut initiated = windows::core::BOOL::default();
            unsafe {
                args.IsUserInitiated(&mut initiated)?;
            }
            if initiated.as_bool() && allowed_external_url(&url) {
                if let Some(state) = frame_state.upgrade() {
                    record_external_link(&mut state.borrow_mut(), &url);
                }
            }
            unsafe {
                args.SetCancel(!allow_frame_navigation(&url))?;
            }
        }
        Ok(())
    }));
    view.add_FrameNavigationStarting(&frame, &mut token)?;
    let new_window_state = state.clone();
    let new_window = NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut initiated = windows::core::BOOL::default();
            let mut uri = windows::core::PWSTR::null();
            unsafe {
                args.IsUserInitiated(&mut initiated)?;
                args.Uri(&mut uri)?;
            }
            let url = webview2_com::take_pwstr(uri);
            if initiated.as_bool() && allowed_external_url(&url) {
                if let Some(state) = new_window_state.upgrade() {
                    record_external_link(&mut state.borrow_mut(), &url);
                }
            }
            unsafe {
                args.SetHandled(true)?;
            }
        }
        Ok(())
    }));
    view.add_NewWindowRequested(&new_window, &mut token)?;
    match view.cast::<ICoreWebView2_18>() {
        Ok(view18) => {
            let external_state = state.clone();
            let external =
                LaunchingExternalUriSchemeEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        unsafe {
                            args.SetCancel(true)?;
                        }
                        let mut initiated = windows::core::BOOL::default();
                        let mut uri = windows::core::PWSTR::null();
                        unsafe {
                            args.IsUserInitiated(&mut initiated)?;
                            args.Uri(&mut uri)?;
                        }
                        let url = webview2_com::take_pwstr(uri);
                        if initiated.as_bool() && allowed_external_url(&url) {
                            if let Some(state) = external_state.upgrade() {
                                record_external_link(&mut state.borrow_mut(), &url);
                            }
                        }
                    }
                    Ok(())
                }));
            if let Err(err) = view18.add_LaunchingExternalUriScheme(&external, &mut token) {
                crate::app_log::log(
                    "WARN",
                    "webview",
                    &format!("注册 LaunchingExternalUriScheme 事件失败: {err}"),
                );
            }
        }
        Err(err) => {
            crate::app_log::log(
                "WARN",
                "webview",
                &format!("获取 ICoreWebView2_18 接口失败，外部协议拦截未启用: {err}"),
            );
        }
    }
    let env = env.clone();
    let resource = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
        if retired_resource_handler(&state) {
            if let Some(args) = args {
                if let Some(stream) = unsafe { SHCreateMemStream(Some(&[])) } {
                    let response = unsafe {
                        env.CreateWebResourceResponse(
                            &stream,
                            403,
                            w!("Forbidden"),
                            w!("Cache-Control: no-store"),
                        )?
                    };
                    unsafe {
                        args.SetResponse(&response)?;
                    }
                }
            }
            return Ok(());
        }
        if let (Some(state), Some(args)) = (state.upgrade(), args) {
            let mut uri = windows::core::PWSTR::null();
            let request = unsafe { args.Request() }.ok();
            if let Some(request) = &request {
                unsafe {
                    let _ = request.Uri(&mut uri);
                }
            }
            let url = webview2_com::take_pwstr(uri);
            let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
            unsafe {
                let _ = args.ResourceContext(&mut context);
            }
            let mut referer = windows::core::PWSTR::null();
            let referer = if request.as_ref().is_some_and(|request| unsafe {
                request
                    .Headers()
                    .and_then(|headers| headers.GetHeader(w!("Referer"), &mut referer))
                    .is_ok()
            }) {
                webview2_com::take_pwstr(referer)
            } else {
                String::new()
            };
            let (
                mode,
                current,
                internal,
                inline_img,
                allow_external,
                allow_remote_images,
                doc_bytes,
            ) = {
                let state = state.borrow();
                let mode = state.mode;
                let current = allow_main_navigation(&url, state.version);
                let internal = url::Url::parse(&url).ok().is_some_and(|parsed| {
                    parsed.scheme() == "https" && parsed.host_str() == Some("kitemail.invalid")
                });
                let inline_img = if mode == DocumentMode::ComposeEditor {
                    parse_compose_inline_route(&url).and_then(|(gen, id)| {
                        (gen == state.compose_session_gen)
                            .then(|| state.compose_inline_images.get(&id).cloned())
                            .flatten()
                    })
                } else {
                    None
                };
                let allow_external = !internal
                    && allow_remote_request(
                        &url,
                        context,
                        state.allow_remote_images,
                        &referer,
                        state.version,
                    );
                let allow_remote_images = current && state.allow_remote_images;
                let doc_bytes = if current && !allow_external {
                    Some(state.document.clone())
                } else {
                    None
                };
                (
                    mode,
                    current,
                    internal,
                    inline_img,
                    allow_external,
                    allow_remote_images,
                    doc_bytes,
                )
            };
            if let Some((mime, bytes)) = inline_img {
                if let Some(stream) = unsafe { SHCreateMemStream(Some(&bytes)) } {
                    let headers: Vec<u16> = format!(
                        "Content-Type: {mime}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n"
                    )
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
                    let response = unsafe {
                        env.CreateWebResourceResponse(
                            &stream,
                            200,
                            w!("OK"),
                            windows::core::PCWSTR(headers.as_ptr()),
                        )?
                    };
                    unsafe {
                        args.SetResponse(&response)?;
                    }
                }
                return Ok(());
            }
            if allow_external
                && request
                    .as_ref()
                    .is_some_and(|request| clear_private_image_headers(request).is_ok())
            {
                return Ok(());
            }
            let stream = unsafe { SHCreateMemStream(Some(doc_bytes.as_deref().unwrap_or(&[]))) };
            if let Some(stream) = stream {
                let headers: Vec<u16> = document_headers_for_mode(mode, allow_remote_images)
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
                let response = unsafe {
                    env.CreateWebResourceResponse(
                        &stream,
                        if current {
                            200
                        } else if internal {
                            404
                        } else {
                            403
                        },
                        if current {
                            w!("OK")
                        } else if internal {
                            w!("Not Found")
                        } else {
                            w!("Forbidden")
                        },
                        windows::core::PCWSTR(headers.as_ptr()),
                    )?
                };
                unsafe {
                    args.SetResponse(&response)?;
                }
            }
        }
        Ok(())
    }));
    view.AddWebResourceRequestedFilter(w!("https://*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
    view.AddWebResourceRequestedFilter(w!("http://*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
    view.add_WebResourceRequested(&resource, &mut token)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "Windows WebView2 loopback smoke; launches an isolated subprocess"]
    fn isolated_remote_image_smoke() {
        use std::io::{Read, Write};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use std::time::{Duration, Instant};
        if std::env::var_os("KITEMAIL_WEBVIEW_SMOKE_CHILD").is_none() {
            use std::hash::{BuildHasher, Hasher};
            let mut random = std::collections::hash_map::RandomState::new().build_hasher();
            random.write_u32(std::process::id());
            let dir = std::env::temp_dir().join(format!(
                "kitemail-webview-smoke-{}-{:016x}",
                std::process::id(),
                random.finish()
            ));
            std::fs::create_dir(&dir).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "webview_host::tests::isolated_remote_image_smoke",
                    "--nocapture",
                ])
                .env("KITEMAIL_WEBVIEW_SMOKE_CHILD", "1")
                .env("KITEMAIL_DATA_DIR", &dir)
                .status()
                .unwrap();
            assert!(status.success());
            let _ = std::fs::remove_dir_all(dir);
            return;
        }
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WS_OVERLAPPEDWINDOW,
        };
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                0,
                0,
                200,
                200,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let old_count = Arc::new(AtomicUsize::new(0));
        let new_count = Arc::new(AtomicUsize::new(0));
        let second_count = Arc::new(AtomicUsize::new(0));
        let private_headers = Arc::new(AtomicUsize::new(0));
        let old_cl = old_count.clone();
        let new_cl = new_count.clone();
        let second_cl = second_count.clone();
        let private_cl = private_headers.clone();
        std::thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(25);
            while Instant::now() < end {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let headers = request.to_ascii_lowercase();
                    if headers.contains("\r\nreferer:")
                        || headers.contains("\r\ncookie:")
                        || headers.contains("\r\nauthorization:")
                    {
                        private_cl.fetch_add(1, Ordering::SeqCst);
                    }
                    if request.starts_with("GET /old") {
                        old_cl.fetch_add(1, Ordering::SeqCst);
                    }
                    if request.starts_with("GET /new") {
                        new_cl.fetch_add(1, Ordering::SeqCst);
                    }
                    if request.starts_with("GET /second") {
                        second_cl.fetch_add(1, Ordering::SeqCst);
                    }
                    let resp = if request.starts_with("GET /new") {
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nSet-Cookie: kitemail_track=1; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });
        let old = WebViewHost::create(hwnd, None).unwrap();
        old.load_with_remote(format!("<img src='http://{addr}/old'>").into_bytes(), false)
            .unwrap();
        let pump = |duration: Duration| {
            let end = Instant::now() + duration;
            while Instant::now() < end {
                let mut msg = MSG::default();
                unsafe {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        pump(Duration::from_secs(3));
        assert_eq!(old_count.load(Ordering::SeqCst), 0);
        assert!(old.retire_for_remote_reload(true));
        let new = WebViewHost::create(hwnd, None).unwrap();
        new.load_with_remote(format!("<img src='http://{addr}/new'>").into_bytes(), true)
            .unwrap();
        pump(Duration::from_secs(5));
        assert_eq!(old_count.load(Ordering::SeqCst), 0);
        assert!(new_count.load(Ordering::SeqCst) > 0);
        assert!(new.retire_for_remote_reload(true));
        let second = WebViewHost::create(hwnd, None).unwrap();
        second
            .load_with_remote(
                format!("<img src='http://{addr}/second'>").into_bytes(),
                true,
            )
            .unwrap();
        pump(Duration::from_secs(5));
        assert!(second_count.load(Ordering::SeqCst) > 0);
        assert_eq!(private_headers.load(Ordering::SeqCst), 0);
        drop(second);
        drop(new);
        drop(old);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    #[ignore = "Windows WebView2 compose editor smoke; launches an isolated subprocess"]
    fn compose_editor_webview_smoke() {
        use std::time::{Duration, Instant};

        const ONE_BY_ONE_PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];

        if std::env::var_os("KITEMAIL_COMPOSE_SMOKE_CHILD").is_none() {
            use std::hash::{BuildHasher, Hasher};
            let mut random = std::collections::hash_map::RandomState::new().build_hasher();
            random.write_u32(std::process::id());
            let dir = std::env::temp_dir().join(format!(
                "kitemail-compose-smoke-{}-{:016x}",
                std::process::id(),
                random.finish()
            ));
            std::fs::create_dir(&dir).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "webview_host::tests::compose_editor_webview_smoke",
                    "--nocapture",
                ])
                .env("KITEMAIL_COMPOSE_SMOKE_CHILD", "1")
                .env("KITEMAIL_DATA_DIR", &dir)
                .status()
                .unwrap();
            assert!(status.success());
            let _ = std::fs::remove_dir_all(dir);
            return;
        }

        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WS_OVERLAPPEDWINDOW,
        };
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                0,
                0,
                640,
                480,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };

        let host = WebViewHost::create(hwnd, None).unwrap();
        host.set_bounds(RECT {
            left: 0,
            top: 0,
            right: 640,
            bottom: 480,
        });
        host.set_visible(true);

        let appearance = ComposeEditorAppearance {
            dark: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            locale_en: false,
            background: gpui_kit::hsla(0.0, 0.0, 1.0, 1.0),
            foreground: gpui_kit::hsla(0.0, 0.0, 0.1, 1.0),
            muted: gpui_kit::hsla(0.0, 0.0, 0.45, 1.0),
            border: gpui_kit::hsla(0.0, 0.0, 0.82, 1.0),
            accent: gpui_kit::hsla(0.6, 0.8, 0.5, 1.0),
        };

        let pump_once = || {
            let mut msg = MSG::default();
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        };

        let mut events: Vec<ComposeEditorEvent> = Vec::new();
        let pump_until = |events: &mut Vec<ComposeEditorEvent>,
                          timeout: Duration,
                          pred: &dyn Fn(&[ComposeEditorEvent]) -> bool|
         -> bool {
            let end = Instant::now() + timeout;
            while Instant::now() < end {
                pump_once();
                let batch = host.take_editor_events();
                if !batch.is_empty() {
                    events.extend(batch);
                }
                if pred(events) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        };

        let eval_js_json = |script: &str| -> String {
            let view = {
                let controller = host
                    .0
                    .borrow()
                    .controller
                    .clone()
                    .expect("controller must exist");
                unsafe { controller.CoreWebView2().expect("CoreWebView2 must exist") }
            };
            let result_slot: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
            let slot_cb = Rc::clone(&result_slot);
            let handler =
                webview2_com::ExecuteScriptCompletedHandler::create(Box::new(move |hr, json| {
                    hr.expect("ExecuteScript failed");
                    *slot_cb.borrow_mut() = Some(json);
                    Ok(())
                }));
            let wide: Vec<u16> = script.encode_utf16().chain(Some(0)).collect();
            unsafe {
                view.ExecuteScript(windows::core::PCWSTR(wide.as_ptr()), &handler)
                    .expect("ExecuteScript call failed");
            }
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end {
                pump_once();
                if let Some(val) = result_slot.borrow_mut().take() {
                    return val;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("ExecuteScript timed out for: {script}");
        };

        let latest_changed_html = |events: &[ComposeEditorEvent], version: u64| -> Option<String> {
            events.iter().rev().find_map(|ev| match ev {
                ComposeEditorEvent::Changed {
                    doc_version, html, ..
                } if *doc_version == version => Some(html.clone()),
                _ => None,
            })
        };

        // 1. CSP 下初始化与 XSS 防护
        host.load_compose_editor(
            appearance,
            "正文占位符",
            "<p>Hello</p><script>window.__xss=1</script><img src=x onerror=\"window.__xss=2\"><a href=\"javascript:alert(1)\">bad</a>".to_string(),
            1,
            1,
            false,
            false,
        )
        .unwrap();
        assert!(
            pump_until(&mut events, Duration::from_secs(15), &|evs| {
                evs.iter()
                    .any(|e| matches!(e, ComposeEditorEvent::Ready | ComposeEditorEvent::Failed))
            }),
            "timed out waiting for ComposeEditorEvent::Ready"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ComposeEditorEvent::Failed)),
            "editor emitted Failed: {events:?}"
        );
        let diag = eval_js_json(
            "JSON.stringify({ purify: typeof window.DOMPurify, sanitize: typeof (window.DOMPurify && window.DOMPurify.sanitize), squire: typeof window.Squire, km: Boolean(window.__kmEditor), xss: window.__xss })"
        );
        assert_eq!(
            eval_js_json(
                "typeof window.DOMPurify === 'function' && typeof window.DOMPurify.sanitize === 'function' && typeof window.Squire === 'function' && Boolean(window.__kmEditor) && window.__xss === undefined"
            ),
            "true",
            "init diag: {diag}"
        );
        // 1b. 粘贴图片/文件事件必须上抛 RequestNativePaste，且模拟输入/清空不触发 MutationObserver 死循环
        events.clear();
        assert_eq!(
            eval_js_json("document.getElementById('km-editor').isContentEditable"),
            "true",
            "compose editor root must be contentEditable"
        );
        assert_eq!(
            eval_js_json(
                "(() => { const r = document.getElementById('km-editor'); const dt = new DataTransfer(); dt.items.add(new File([new Uint8Array([1,2,3])], 'shot.png', { type: 'image/png' })); const ev = new ClipboardEvent('paste', { clipboardData: dt, bubbles: true, cancelable: true }); r.dispatchEvent(ev); return ev.defaultPrevented; })()"
            ),
            "true",
            "paste with image file must be intercepted for native paste"
        );
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                evs.iter().any(|e| {
                    matches!(
                        e,
                        ComposeEditorEvent::RequestNativePaste { plain_only: false }
                    )
                })
            }),
            "timed out waiting for RequestNativePaste: {events:?}"
        );
        events.clear();
        assert_eq!(
            eval_js_json(
                "(() => { const r = document.getElementById('km-editor'); r.focus(); const d = document.createElement('div'); d.textContent = 'TypedOK'; r.appendChild(d); return document.activeElement === r; })()"
            ),
            "true",
            "compose editor root must accept focus and DOM input without hanging"
        );
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 1).is_some_and(|h| h.contains("TypedOK"))
            }),
            "timed out waiting for Changed(TypedOK): {events:?}"
        );
        // 清空回空态再输入，验证 km-empty 切换也不会触发死循环
        events.clear();
        assert_eq!(
            eval_js_json(
                "(() => { const r = document.getElementById('km-editor'); r.innerHTML = '<div><br></div>'; return true; })()"
            ),
            "true"
        );
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 1).is_some()
            }),
            "timed out waiting for Changed after clearing: {events:?}"
        );
        assert_eq!(
            eval_js_json("document.getElementById('km-editor').classList.contains('km-empty')"),
            "true"
        );
        events.clear();
        assert_eq!(
            eval_js_json(
                "(() => { const r = document.getElementById('km-editor'); const d = document.createElement('div'); d.textContent = 'Again'; r.appendChild(d); return true; })()"
            ),
            "true"
        );
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 1).is_some_and(|h| h.contains("Again"))
            }),
            "timed out waiting for Changed(Again): {events:?}"
        );
        assert_eq!(
            eval_js_json("document.getElementById('km-editor').classList.contains('km-empty')"),
            "false"
        );
        let sanitized_inner = eval_js_json("document.getElementById('km-editor').innerHTML");
        assert_eq!(
            eval_js_json(
                "(() => { const r = document.getElementById('km-editor'); const h = (r.innerHTML || '').toLowerCase(); return !r.querySelector('script') && !h.includes('onerror') && !h.includes('javascript:'); })()"
            ),
            "true",
            "XSS residue in innerHTML: {sanitized_inner}"
        );

        // 2. 虚拟内联图片加载与协议回写
        host.sync_compose_inline_images(
            1,
            &[(7, "image/png".to_string(), ONE_BY_ONE_PNG.to_vec())],
        );
        events.clear();
        host.exec_editor_command(
            "insertInlineImage",
            r#"{"id":7,"sessionGen":1,"alt":"像素图"}"#,
        );
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 1).is_some()
            }),
            "timed out waiting for inline image Changed event"
        );
        let inline_loaded = {
            let end = Instant::now() + Duration::from_secs(5);
            let mut ok = false;
            while Instant::now() < end {
                if eval_js_json(
                    "(() => { const img = document.querySelector('#km-editor img[data-km-inline-id=\"7\"]'); return Boolean(img && img.complete && img.naturalWidth === 1 && img.naturalHeight === 1); })()",
                ) == "true"
                {
                    ok = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            ok
        };
        assert!(inline_loaded, "virtual inline PNG failed to decode in DOM");
        let img_html = latest_changed_html(&events, 1).unwrap();
        assert!(
            img_html.contains("kitemail-inline://7") && !img_html.contains("kitemail.invalid"),
            "unexpected inline image exported html: {img_html}"
        );

        // 3. 富文本格式命令无报错实测（heading 块级转换、setTextColor、bold）
        let select_text_js = |needle: &str| {
            format!(
                "(() => {{ const root = document.getElementById('km-editor'); root.focus(); const w = document.createTreeWalker(root, NodeFilter.SHOW_TEXT); let n; while ((n = w.nextNode())) {{ const i = n.data.indexOf({lit}); if (i >= 0) {{ const r = document.createRange(); r.setStart(n, i); r.setEnd(n, i + {len}); const s = window.getSelection(); s.removeAllRanges(); s.addRange(r); document.dispatchEvent(new Event('selectionchange')); return true; }} }} return false; }})()",
                lit = encode_js_string_literal(needle),
                len = needle.encode_utf16().count(),
            )
        };
        let wait_doc_ready = |events: &mut Vec<ComposeEditorEvent>, needle: &str| {
            let end = Instant::now() + Duration::from_secs(5);
            let check = format!(
                "document.getElementById('km-editor').textContent.includes({})",
                encode_js_string_literal(needle)
            );
            while Instant::now() < end {
                pump_once();
                let batch = host.take_editor_events();
                if !batch.is_empty() {
                    events.extend(batch);
                }
                if eval_js_json(&check) == "true" {
                    return;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            panic!("timed out waiting for DOM text: {needle}");
        };

        events.clear();
        host.set_editor_html("<div>标题测试</div>", 1, 2, false);
        wait_doc_ready(&mut events, "标题测试");
        assert_eq!(eval_js_json(&select_text_js("标题测试")), "true");

        events.clear();
        host.exec_editor_command("heading", "1");
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                evs.iter().any(|e| {
                    matches!(
                        e,
                        ComposeEditorEvent::FormatState { state, .. } if state.heading == 1
                    )
                })
            }),
            "heading=1 FormatState missing: {events:?}"
        );
        let h1_html = eval_js_json("document.getElementById('km-editor').innerHTML");
        assert_eq!(
            eval_js_json(
                "(() => { const h1 = document.querySelector('#km-editor > h1'); return Boolean(h1 && !document.querySelector('#km-editor div > h1')); })()"
            ),
            "true",
            "expected #km-editor > h1, got: {h1_html}"
        );

        events.clear();
        host.exec_editor_command("heading", "1");
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                evs.iter().any(|e| {
                    matches!(
                        e,
                        ComposeEditorEvent::FormatState { state, .. } if state.heading == 0
                    )
                })
            }),
            "heading toggle back to 0 missing: {events:?}"
        );
        let toggled_back_html = eval_js_json("document.getElementById('km-editor').innerHTML");
        assert_eq!(
            eval_js_json(
                "(() => !document.querySelector('#km-editor h1') && Boolean(document.querySelector('#km-editor > div')))()"
            ),
            "true",
            "expected h1 toggled back to div, got: {toggled_back_html}"
        );

        assert_eq!(eval_js_json(&select_text_js("标题测试")), "true");
        events.clear();
        host.exec_editor_command("color", "\"#dc2626\"");
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 2).is_some()
            }),
            "color command did not emit Changed"
        );
        let colored_html = latest_changed_html(&events, 2)
            .unwrap()
            .to_ascii_lowercase();
        assert!(
            colored_html.contains("color")
                && (colored_html.contains("#dc2626") || colored_html.contains("220, 38, 38")),
            "expected red color in exported html: {colored_html}"
        );

        assert_eq!(eval_js_json(&select_text_js("标题测试")), "true");
        events.clear();
        host.exec_editor_command("color", "null");
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 2).is_some()
            }),
            "clear color command did not emit Changed"
        );
        let cleared_color_html = latest_changed_html(&events, 2)
            .unwrap()
            .to_ascii_lowercase();
        assert!(
            !cleared_color_html.contains("#dc2626") && !cleared_color_html.contains("220, 38, 38"),
            "expected red color to be cleared: {cleared_color_html}"
        );

        assert_eq!(eval_js_json(&select_text_js("标题测试")), "true");
        events.clear();
        host.exec_editor_command("bold", "null");
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 2).is_some()
                    && evs.iter().any(|e| {
                        matches!(e, ComposeEditorEvent::FormatState { state, .. } if state.bold)
                    })
            }),
            "bold command failed: {events:?}"
        );
        let bold_html = latest_changed_html(&events, 2)
            .unwrap()
            .to_ascii_lowercase();
        assert!(
            bold_html.contains("<b") || bold_html.contains("<strong"),
            "expected bold tag in exported html: {bold_html}"
        );

        // 4. 选区书签 + 失焦后链接插入（4 场景全测）
        // 4A: 选中文本 + 改文案
        events.clear();
        host.set_editor_html("<div>Visit GitHub today</div>", 1, 3, false);
        wait_doc_ready(&mut events, "Visit GitHub today");
        assert_eq!(eval_js_json(&select_text_js("GitHub")), "true");
        eval_js_json(
            "(() => { const r = document.getElementById('km-editor'); r.dispatchEvent(new FocusEvent('blur')); window.getSelection().removeAllRanges(); return true; })()",
        );
        events.clear();
        host.exec_editor_command(
            "link",
            r#"{"url":"https://github.com","text":"GitHub 官网"}"#,
        );
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 3).is_some_and(|h| h.contains("<a "))
            }),
            "scenario 4A timed out; dom={}, events={events:?}",
            eval_js_json("document.getElementById('km-editor').innerHTML")
        );
        let link_a = latest_changed_html(&events, 3).unwrap();
        let link_a_norm = link_a.replace("&nbsp;", " ");
        assert!(
            link_a_norm.contains(r#"Visit <a href="https://github.com">GitHub 官网</a> today"#),
            "scenario 4A mismatch: {link_a}"
        );

        // 4B: 选中文本 + 文案未改
        events.clear();
        host.set_editor_html("<div>Read Docs now</div>", 1, 4, false);
        wait_doc_ready(&mut events, "Read Docs now");
        assert_eq!(eval_js_json(&select_text_js("Docs")), "true");
        eval_js_json(
            "(() => { const r = document.getElementById('km-editor'); r.dispatchEvent(new FocusEvent('blur')); window.getSelection().removeAllRanges(); return true; })()",
        );
        events.clear();
        host.exec_editor_command("link", r#"{"url":"https://docs.example","text":"Docs"}"#);
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 4).is_some_and(|h| h.contains("<a "))
            }),
            "scenario 4B timed out; dom={}, events={events:?}",
            eval_js_json("document.getElementById('km-editor').innerHTML")
        );
        let link_b = latest_changed_html(&events, 4).unwrap();
        let link_b_norm = link_b.replace("&nbsp;", " ");
        assert!(
            link_b_norm.contains(r#"Read <a href="https://docs.example">Docs</a> now"#),
            "scenario 4B mismatch: {link_b}"
        );

        // 4C: 折叠光标句中插入
        events.clear();
        host.set_editor_html("<div>Hello world</div>", 1, 5, false);
        wait_doc_ready(&mut events, "Hello world");
        assert_eq!(
            eval_js_json(
                "(() => { const root = document.getElementById('km-editor'); root.focus(); const w = document.createTreeWalker(root, NodeFilter.SHOW_TEXT); const n = w.nextNode(); const r = document.createRange(); r.setStart(n, 6); r.collapse(true); const s = window.getSelection(); s.removeAllRanges(); s.addRange(r); document.dispatchEvent(new Event('selectionchange')); root.dispatchEvent(new FocusEvent('blur')); s.removeAllRanges(); return true; })()"
            ),
            "true"
        );
        events.clear();
        host.exec_editor_command("link", r#"{"url":"https://example.com","text":"链接"}"#);
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 5).is_some_and(|h| h.contains("<a "))
            }),
            "scenario 4C timed out; dom={}, events={events:?}",
            eval_js_json("document.getElementById('km-editor').innerHTML")
        );
        let link_c = latest_changed_html(&events, 5).unwrap();
        let link_c_norm = link_c.replace("&nbsp;", " ");
        assert!(
            link_c_norm.contains(r#"Hello <a href="https://example.com">链接</a>world"#),
            "scenario 4C mismatch: {link_c}"
        );

        // 4D: 无先验选区兜底在签名之前
        events.clear();
        host.set_editor_html(
            r#"<div>Body</div><div data-km-sig="1">-- Sig</div>"#,
            1,
            6,
            false,
        );
        wait_doc_ready(&mut events, "-- Sig");
        eval_js_json("(() => { window.getSelection().removeAllRanges(); document.activeElement && document.activeElement.blur(); return true; })()");
        events.clear();
        host.exec_editor_command("link", r#"{"url":"https://sig.example","text":"顶部链接"}"#);
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 6).is_some_and(|h| h.contains("<a "))
            }),
            "scenario 4D timed out; dom={}, events={events:?}",
            eval_js_json("document.getElementById('km-editor').innerHTML")
        );
        let link_d = latest_changed_html(&events, 6).unwrap();
        let link_pos = link_d
            .find(r#"<a href="https://sig.example">顶部链接</a>"#)
            .unwrap_or_else(|| panic!("scenario 4D missing link: {link_d}"));
        let sig_pos = link_d
            .find(r#"data-km-sig="1""#)
            .unwrap_or_else(|| panic!("scenario 4D missing sig: {link_d}"));
        assert!(
            link_pos < sig_pos,
            "scenario 4D inserted link after signature: {link_d}"
        );

        // 5. 深色网页/IDE 粘贴配色与追踪 URL 清洗（真实 ClipboardEvent("paste") 路径）
        events.clear();
        host.set_editor_html("<div><br></div>", 1, 7, true);
        let ready_v7 = {
            let end = Instant::now() + Duration::from_secs(5);
            let mut ok = false;
            while Instant::now() < end {
                pump_once();
                let batch = host.take_editor_events();
                if !batch.is_empty() {
                    events.extend(batch);
                }
                if eval_js_json("document.getElementById('km-editor').textContent.trim() === ''")
                    == "true"
                {
                    ok = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            ok
        };
        assert!(ready_v7, "timed out waiting for empty doc v7");
        events.clear();
        let paste_html = concat!(
            r#"<div style="background-color:#1e1e1e;color:#d4d4d4">VSCode</div>"#,
            r#"<p style="background:#0d1117 none repeat;color:#c9d1d9">GitHubDark</p>"#,
            r#"<span style="background-color:rgb(30, 30, 30);color:rgb(31, 35, 40)">NeutralRGB</span>"#,
            r#"<span style="background:url(https://track.invalid/px.png) #18181b;color:var(--fg-default)">TrackAndVar</span>"#,
            r##"<table><tr><td bgcolor="#282c34"><font color="#ffffff">LegacyDark</font></td></tr></table>"##,
            r#"<span style="color:#dc2626">SemanticRed</span>"#,
            r#"<span style="color:#2563eb">SemanticBlue</span>"#,
            r#"<span style="background-color:#fef08a">YellowMark</span>"#,
        );
        host.exec_editor_command("pasteHtml", &encode_js_string_literal(paste_html));
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                latest_changed_html(evs, 7).is_some_and(|h| h.contains("YellowMark"))
            }),
            "timed out waiting for pasted YellowMark; failed={}, events={events:?}",
            host.0.borrow().failed
        );
        let pasted = latest_changed_html(&events, 7).unwrap();
        let pasted_lower = pasted.to_ascii_lowercase();
        for visible in [
            "VSCode",
            "GitHubDark",
            "NeutralRGB",
            "TrackAndVar",
            "LegacyDark",
            "SemanticRed",
            "SemanticBlue",
            "YellowMark",
        ] {
            assert!(
                pasted.contains(visible),
                "missing pasted text {visible}: {pasted}"
            );
        }
        for forbidden in [
            "#1e1e1e",
            "rgb(30, 30, 30)",
            "#0d1117",
            "rgb(13, 17, 23)",
            "#18181b",
            "rgb(24, 24, 27)",
            "#282c34",
            "bgcolor",
            "track.invalid",
            "var(--",
            "#c9d1d9",
            "rgb(201, 209, 217)",
            "#d4d4d4",
            "rgb(212, 212, 212)",
            "#1f2328",
            "rgb(31, 35, 40)",
            "color=\"#ffffff\"",
            "#ffffff",
            "rgb(255, 255, 255)",
        ] {
            assert!(
                !pasted_lower.contains(forbidden),
                "forbidden dark/neutral token {forbidden} leaked: {pasted}"
            );
        }
        assert!(
            pasted_lower.contains("#dc2626") || pasted_lower.contains("rgb(220, 38, 38)"),
            "semantic red was stripped: {pasted}"
        );
        assert!(
            pasted_lower.contains("#2563eb") || pasted_lower.contains("rgb(37, 99, 235)"),
            "semantic blue was stripped: {pasted}"
        );
        assert!(
            pasted_lower.contains("#fef08a") || pasted_lower.contains("rgb(254, 240, 138)"),
            "yellow mark highlight was stripped: {pasted}"
        );

        // 6. Ctrl+Enter 冲刷顺序（FIFO：Changed 严格早于 RequestSend）
        events.clear();
        eval_js_json(
            "(() => { const r = document.getElementById('km-editor'); const d = document.createElement('div'); d.textContent = 'FinalWord'; r.appendChild(d); r.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', ctrlKey: true, bubbles: true, cancelable: true })); return true; })()",
        );
        assert!(
            pump_until(&mut events, Duration::from_secs(5), &|evs| {
                evs.iter()
                    .any(|e| matches!(e, ComposeEditorEvent::RequestSend))
            }),
            "timed out waiting for RequestSend: {events:?}"
        );
        let send_idx = events
            .iter()
            .position(|e| matches!(e, ComposeEditorEvent::RequestSend))
            .unwrap();
        let change_idx = events
            .iter()
            .position(|e| {
                matches!(e, ComposeEditorEvent::Changed { html, .. } if html.contains("FinalWord"))
            })
            .unwrap_or_else(|| panic!("missing Changed(FinalWord) before RequestSend: {events:?}"));
        assert!(
            change_idx < send_idx,
            "Changed({change_idx}) must precede RequestSend({send_idx}): {events:?}"
        );

        // 7. 外观热更新不丢失正文
        host.update_editor_appearance(ComposeEditorAppearance {
            dark: true,
            zoom_percent: 115,
            ..appearance
        });
        let appeared = {
            let end = Instant::now() + Duration::from_secs(5);
            let mut ok = false;
            while Instant::now() < end {
                if eval_js_json(
                    "document.documentElement.style.colorScheme === 'dark' && document.documentElement.style.zoom === '115%' && document.getElementById('km-editor').textContent.includes('FinalWord')",
                ) == "true"
                {
                    ok = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            ok
        };
        assert!(appeared, "appearance hot-update failed or dropped content");

        drop(host);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn remote_permission_changes_retire_existing_document_host() {
        assert!(!needs_new_host(false, false, true));
        assert!(!needs_new_host(true, false, false));
        assert!(needs_new_host(true, false, true));
        assert!(needs_new_host(true, true, false));
        assert!(needs_new_host(true, true, true));
        let old = Rc::new(RefCell::new(State::default()));
        let callback = Rc::downgrade(&old);
        assert!(!retired_resource_handler(&callback));
        old.borrow_mut().closed = true;
        assert!(retired_resource_handler(&callback));
        drop(old);
        assert!(retired_resource_handler(&callback));
    }

    #[test]
    fn a_scheduled_html_document_shows_loading_before_the_host_exists() {
        assert_eq!(BodyView::for_document(true, true, None), BodyView::Loading);
        assert_eq!(BodyView::for_document(true, false, None), BodyView::Native);
        assert_eq!(BodyView::for_document(false, true, None), BodyView::Native);
    }

    #[test]
    fn snapshot_stream_is_read_from_the_start_and_stops_at_the_end() {
        let png = b"\x89PNG\r\n\x1a\nnot-really-a-png";
        let stream = unsafe { SHCreateMemStream(Some(png)) }.unwrap();
        // 第二次读同样从头开始，对应「拍完再读」的用法。
        assert_eq!(read_stream(&stream).as_deref(), Some(&png[..]));
        assert_eq!(read_stream(&stream).as_deref(), Some(&png[..]));
        let empty = unsafe { SHCreateMemStream(None) }.unwrap();
        assert!(read_stream(&empty).is_none());
    }

    #[test]
    fn bmp_from_top_down_bgra_produces_decodable_bmp() {
        let bgra = [0x10u8, 0x20, 0x30, 0x00, 0x40, 0x50, 0x60, 0x00];
        let bmp = bmp_from_top_down_bgra(2, 1, &bgra).unwrap();
        assert_eq!(bmp.len(), 54 + bgra.len());
        assert_eq!(&bmp[..2], b"BM");
        assert!(bmp_from_top_down_bgra(0, 1, &[]).is_none());
        assert!(bmp_from_top_down_bgra(2, 1, &bgra[..4]).is_none());
    }

    #[test]
    fn finish_capture_respects_capture_seq_popup_open_and_version() {
        let state = Rc::new(RefCell::new(State {
            version: 3,
            popup_open: true,
            capturing: true,
            capture_seq: 2,
            ..State::default()
        }));
        let host = WebViewHost(state.clone());
        let img = std::sync::Arc::new(gpui_kit::RenderImage::new(Vec::new()));

        // 拍摄尚未完成前不可让位，也没有快照。
        assert!(!host.popup_settled());
        assert!(host.popup_snapshot().is_none());

        // 过期序号（seq=1）不能打断当前拍摄（seq=2）。
        finish_capture(&state, 3, 1, Some(img.clone()));
        assert!(!host.popup_settled());
        assert!(host.popup_snapshot().is_none());

        // 过期版本（version=2）结束拍摄但不能写入快照。
        finish_capture(&state, 2, 2, Some(img.clone()));
        assert!(host.popup_settled());
        assert!(host.popup_snapshot().is_none());

        // 匹配当前版本和序号时保存快照并允许让位。
        state.borrow_mut().capturing = true;
        finish_capture(&state, 3, 2, Some(img));
        assert!(host.popup_settled());
        assert!(host.popup_snapshot().is_some());

        // 浮层已关闭时不保留新落地的快照。
        state.borrow_mut().popup_open = false;
        state.borrow_mut().snapshot = None;
        state.borrow_mut().capturing = true;
        let img2 = std::sync::Arc::new(gpui_kit::RenderImage::new(Vec::new()));
        finish_capture(&state, 3, 2, Some(img2));
        assert!(!host.popup_settled());
        assert!(host.popup_snapshot().is_none());
    }

    #[test]
    fn thread_actions_validate_verbs_ids_and_scroll_anchors() {
        assert_eq!(
            parse_thread_action("card-fold:42:1"),
            Some(WebViewAction::CardFold {
                msg_id: 42,
                collapsed: true
            })
        );
        assert_eq!(
            parse_thread_action("card-fold:42:0"),
            Some(WebViewAction::CardFold {
                msg_id: 42,
                collapsed: false
            })
        );
        assert_eq!(
            parse_thread_action("card-reply:7"),
            Some(WebViewAction::CardReply(7))
        );
        assert_eq!(
            parse_thread_action("card-reply-all:7"),
            Some(WebViewAction::CardReplyAll(7))
        );
        assert_eq!(
            parse_thread_action("card-forward:7"),
            Some(WebViewAction::CardForward(7))
        );
        assert_eq!(
            parse_thread_action("card-mark-unread:7"),
            Some(WebViewAction::CardMarkUnread(7))
        );
        assert_eq!(
            parse_thread_action("card-toggle-flag:7"),
            Some(WebViewAction::CardToggleFlag(7))
        );
        assert_eq!(
            parse_thread_action("card-archive:7"),
            Some(WebViewAction::CardArchive(7))
        );
        assert_eq!(
            parse_thread_action("card-delete:7"),
            Some(WebViewAction::CardDelete(7))
        );
        assert_eq!(
            parse_thread_action("card-export-eml:7"),
            Some(WebViewAction::CardExportEml(7))
        );
        assert_eq!(
            parse_thread_action("card-copy-body:7"),
            Some(WebViewAction::CardCopyBody(7))
        );
        assert_eq!(
            parse_thread_action("card-toggle-raw:7"),
            Some(WebViewAction::CardToggleRaw(7))
        );
        assert_eq!(
            parse_thread_action("card-unsub:7"),
            Some(WebViewAction::CardUnsubscribe(7))
        );
        assert_eq!(
            parse_thread_action("card-allow-remote:7"),
            Some(WebViewAction::CardAllowRemote(7))
        );
        assert_eq!(parse_thread_action("card-trust-sender:7"), None);
        assert_eq!(
            parse_thread_action("card-load-body:7"),
            Some(WebViewAction::CardLoadBody(7))
        );
        assert_eq!(
            parse_thread_action("card-pgp-retry:7"),
            Some(WebViewAction::CardPgpRetry(7))
        );
        assert_eq!(
            parse_thread_action("card-save-att:99"),
            Some(WebViewAction::CardSaveAttachment(99))
        );
        assert_eq!(
            parse_thread_action("card-save-all-atts:7"),
            Some(WebViewAction::CardSaveAllAttachments(7))
        );
        assert_eq!(
            parse_thread_action("card-ics:7:ACCEPTED"),
            Some(WebViewAction::CardIcsReply {
                msg_id: 7,
                status: "ACCEPTED"
            })
        );
        assert_eq!(
            parse_thread_action("card-ics:7:TENTATIVE"),
            Some(WebViewAction::CardIcsReply {
                msg_id: 7,
                status: "TENTATIVE"
            })
        );
        assert_eq!(
            parse_thread_action("card-translate:7"),
            Some(WebViewAction::CardTranslate(7))
        );
        assert_eq!(
            parse_thread_action("card-translate-toggle:7"),
            Some(WebViewAction::CardTranslateToggle(7))
        );
        assert_eq!(
            parse_thread_action("card-translate-dismiss:7"),
            Some(WebViewAction::CardTranslateDismiss(7))
        );
        assert_eq!(
            parse_thread_action("card-ics:7:DECLINED"),
            Some(WebViewAction::CardIcsReply {
                msg_id: 7,
                status: "DECLINED"
            })
        );
        assert_eq!(
            parse_thread_action("card-mdn:7:send"),
            Some(WebViewAction::CardMdn {
                msg_id: 7,
                send: true
            })
        );
        assert_eq!(
            parse_thread_action("card-mdn:7:ignore"),
            Some(WebViewAction::CardMdn {
                msg_id: 7,
                send: false
            })
        );
        assert_eq!(
            parse_thread_action("scroll-anchor:7:120"),
            Some(WebViewAction::ScrollAnchor {
                msg_id: 7,
                offset_px: 120
            })
        );

        for invalid in [
            "",
            "card-unknown:1",
            "card-reply:-1",
            "card-reply:abc",
            "card-reply:1:extra",
            "card-fold:1:2",
            "card-fold:1",
            "card-ics:1:MAYBE",
            "card-mdn:1:maybe",
            "scroll-anchor:1:-5",
            "scroll-anchor:1:NaN",
        ] {
            assert_eq!(
                parse_thread_action(invalid),
                None,
                "should reject {invalid}"
            );
        }

        let (tx, mut rx) = futures_mpsc::channel::<()>(8);
        let state = Rc::new(RefCell::new(State {
            version: 2,
            loaded: true,
            mode: DocumentMode::ThreadContainer,
            notifier: Some(tx),
            ..State::default()
        }));

        let host = WebViewHost(state.clone());

        // Scroll anchor updates silently without waking UI or entering action queue.
        assert!(record_thread_action(
            &state,
            &document_url(2),
            "scroll-anchor:9:48"
        ));
        assert!(rx.try_recv().is_err());
        assert_eq!(host.last_scroll_anchor(), Some((9, 48)));
        assert!(host.take_actions().is_empty());

        // Action message queues and wakes UI; wrong version or SingleBody mode rejects.
        assert!(record_thread_action(
            &state,
            &document_url(2),
            "card-reply:9"
        ));
        assert_eq!(rx.try_recv().ok(), Some(()));
        assert!(!record_thread_action(
            &state,
            &document_url(1),
            "card-reply:9"
        ));

        state.borrow_mut().mode = DocumentMode::SingleBody;
        assert!(!record_thread_action(
            &state,
            &document_url(2),
            "card-reply:9"
        ));

        state.borrow_mut().mode = DocumentMode::ThreadContainer;
        assert_eq!(host.take_actions(), vec![WebViewAction::CardReply(9)]);
    }

    #[test]
    fn copy_selection_action_accepts_current_document_in_both_modes() {
        let (tx, mut rx) = futures_mpsc::channel::<()>(8);
        let state = Rc::new(RefCell::new(State {
            version: 3,
            loaded: true,
            mode: DocumentMode::SingleBody,
            notifier: Some(tx),
            ..State::default()
        }));
        let host = WebViewHost(state.clone());

        assert!(record_copy_selection(
            &state,
            &document_url(3),
            "中文\n第二行".to_string()
        ));
        assert_eq!(rx.try_recv().ok(), Some(()));
        assert!(record_copy_selection(
            &state,
            &document_url(3),
            "y".to_string()
        ));
        assert_eq!(
            host.take_actions(),
            vec![
                WebViewAction::CopySelection("中文\n第二行".to_string()),
                WebViewAction::CopySelection("y".to_string()),
            ]
        );
        assert!(!record_copy_selection(
            &state,
            &document_url(2),
            "stale".to_string()
        ));
        assert!(!record_copy_selection(
            &state,
            &document_url(3),
            String::new()
        ));

        state.borrow_mut().mode = DocumentMode::ThreadContainer;
        assert!(record_copy_selection(
            &state,
            &document_url(3),
            "thread".to_string()
        ));
        assert_eq!(
            host.take_actions(),
            vec![WebViewAction::CopySelection("thread".to_string())]
        );
    }

    #[test]
    fn native_images_follow_the_message_permission() {
        use gpui_kit::{ImageSource, SharedUri};

        let remote = SharedUri::from("https://example.com/image.png");
        let inline = SharedUri::from("data:image/png;base64,iVBORw0KGgo=");
        assert!(matches!(
            mail_image_source(&remote, false),
            ImageSource::Custom(_)
        ));
        assert!(matches!(
            mail_image_source(&remote, true),
            ImageSource::Resource(_)
        ));
        assert!(matches!(
            mail_image_source(&inline, false),
            ImageSource::Image(_)
        ));
        for path in [
            "file:///C:/image.png",
            "/image.png",
            "data:text/plain,hello",
        ] {
            assert!(matches!(
                mail_image_source(&SharedUri::from(path), true),
                ImageSource::Custom(_)
            ));
        }
    }

    #[test]
    fn prepared_links_are_checked_and_cleaned_for_dispatch() {
        let tracked = "https://example.com/path?id=42&utm_source=mail";
        assert_eq!(
            prepared_mail_link(tracked, true).as_deref(),
            Some("https://example.com/path?id=42")
        );
        assert_eq!(prepared_mail_link(tracked, false).as_deref(), Some(tracked));
        assert_eq!(
            prepared_mail_link("MAILTO:user@example.com", false).as_deref(),
            Some("mailto:user@example.com")
        );
        assert!(prepared_mail_link("file:///C:/test", true).is_none());
    }

    #[test]
    fn navigation_is_limited_to_the_document_and_inert_frames() {
        assert!(allow_main_navigation(&document_url(2), 2));
        assert!(!allow_main_navigation(&document_url(1), 2));
        assert!(!allow_main_navigation(
            "https://kitemail.invalid/reader?other",
            2
        ));
        assert!(!allow_main_navigation("https://example.com/", 2));
        assert!(allow_frame_navigation("about:srcdoc"));
        assert!(allow_frame_navigation("about:blank"));
        assert!(!allow_frame_navigation(DOCUMENT_URL));
        assert!(!allow_frame_navigation("file:///C:/test"));
        assert!(!allow_frame_navigation("https://example.com/"));
        assert!(allowed_external_url("https://example.com/path"));
        assert!(allowed_external_url("mailto:user@example.com"));
        assert!(!allowed_external_url("file:///C:/test"));
        assert!(!allowed_external_url("https://user:pass@example.com"));
        assert!(!allowed_external_url("javascript:alert(1)"));
        assert!(document_headers(false).contains("Referrer-Policy: no-referrer"));
        assert!(document_headers(true).contains("Referrer-Policy: no-referrer"));
        assert!(document_headers(false).contains("img-src data:;"));
        assert!(document_headers(true).contains("img-src data: http: https:;"));
        assert!(document_headers(true).contains("default-src 'none'"));
        let image = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE;
        assert!(allow_remote_request(
            "https://example.com/a.png",
            image,
            true,
            &document_url(4),
            4
        ));
        assert!(!allow_remote_request(
            "https://example.com/a.png",
            image,
            false,
            &document_url(4),
            4
        ));
        assert!(!allow_remote_request(
            "https://example.com/a.png",
            image,
            true,
            &document_url(3),
            4
        ));
        assert!(allow_remote_request(
            "https://example.com/a.png",
            image,
            true,
            "",
            4
        ));
        assert!(!allow_remote_request(
            "https://example.com/a.png",
            image,
            false,
            "",
            4
        ));
        assert!(!allow_remote_request(
            "https://example.com/a.png",
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            true,
            &document_url(4),
            4
        ));
    }

    #[test]
    fn clipping_keeps_the_document_size_and_offsets_the_view() {
        let content = RECT {
            left: 10,
            top: 20,
            right: 210,
            bottom: 320,
        };
        let viewport = RECT {
            left: 30,
            top: 50,
            right: 180,
            bottom: 200,
        };
        let (clip, bounds) = clipped_rects(content, viewport).unwrap();
        assert_eq!(
            (clip.left, clip.top, clip.right, clip.bottom),
            (30, 50, 180, 200)
        );
        assert_eq!(
            (bounds.left, bounds.top, bounds.right, bounds.bottom),
            (-20, -30, 180, 270)
        );
        assert!(clipped_rects(
            content,
            RECT {
                left: 300,
                top: 0,
                right: 400,
                bottom: 100
            }
        )
        .is_none());
    }

    #[test]
    fn document_preserves_markup_inside_an_escaped_sandboxed_frame() {
        let (background, foreground) = crate::theme::reader_body_colors(false);
        let light = DocumentAppearance {
            dark: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            background,
            foreground,
        };
        let document = String::from_utf8(build_document(
            "<style>p{color:red}</style><p title=\"x\">A & B</p>",
            "<subject>",
            "sender & co",
            light,
        ))
        .unwrap();
        assert!(document.contains("<iframe sandbox=\"allow-same-origin\" srcdoc=\""));
        assert!(document.contains("&lt;style&gt;p{color:red}&lt;/style&gt;"));
        assert!(document.contains("title=&quot;x&quot;"));
        assert!(document.contains("&lt;subject&gt;"));
        assert!(document.contains("sender &amp; co"));
        assert!(document.contains(
            ":root{color-scheme:light;--km-ui-xs:11.00px;--km-ui-small:12.00px;--km-ui-menu:13.00px;--km-font-sans:\"Segoe UI\", \"Microsoft YaHei UI\", system-ui, sans-serif;}"
        ));
        assert!(document.contains(
            "font:14px \"Segoe UI\", \"Microsoft YaHei UI\", system-ui, sans-serif;background:#ffffff;color:#202124"
        ));
        assert!(document.contains(":where(body){background-color:#ffffff;color:#202124;font-family:&quot;Segoe UI&quot;, &quot;Microsoft YaHei UI&quot;, system-ui, sans-serif}"));
        assert!(supports_document(
            "<p><a href='https://example.com'>link</a></p>"
        ));
        assert!(supports_document(
            "<a target='_blank' href='https://example.com'>link</a>"
        ));
        assert!(supports_document("<blockquote>quote</blockquote>"));
        assert!(supports_document("<div class='gmail_quote'>quote</div>"));
        assert!(supports_document("<a href='mailto:a@example.com'>mail</a>"));
        assert!(!supports_document(""));
        assert!(!supports_document("   \n\t "));
        let (background, foreground) = crate::theme::reader_body_colors(true);
        let dark = String::from_utf8(build_body_document(
            "<!doctype html><html><head><style>p{color:#000}</style></head><body><p>x</p></body></html>",
            DocumentAppearance {
                dark: true,
                zoom_percent: 150,
                ui_text_scale_percent: 150,
                background,
                foreground,
            },
        )).unwrap();
        assert!(dark.contains("--km-ui-xs:16.50px;--km-ui-small:18.00px;--km-ui-menu:19.50px;"));
        assert!(dark.contains("color-scheme:dark;zoom:150%"));
        assert!(dark.contains(":where(body){background-color:#202124;color:#e8eaed;font-family:&quot;Segoe UI&quot;, &quot;Microsoft YaHei UI&quot;, system-ui, sans-serif}"));
        assert!(dark.contains("&lt;!doctype html&gt;&lt;style&gt;"));
        assert!(dark.contains("&lt;html&gt;&lt;head&gt;&lt;style&gt;p{color:"));
        let clamped = String::from_utf8(build_body_document(
            "<p>x</p>",
            DocumentAppearance {
                zoom_percent: 999,
                ..light
            },
        ))
        .unwrap();
        assert!(clamped.contains("zoom:250%"));
    }

    #[test]
    fn make_document_does_not_insert_style_inside_header_element() {
        let (background, foreground) = crate::theme::reader_body_colors(false);
        let light = DocumentAppearance {
            dark: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            background,
            foreground,
        };
        let document = String::from_utf8(build_body_document(
            "<header><h1>Title</h1></header><p>Body</p>",
            light,
        ))
        .unwrap();
        assert!(document.contains("srcdoc=\"&lt;style&gt;:root{color-scheme:light;zoom:100%}"));
        assert!(document
            .contains("&lt;/style&gt;&lt;header&gt;&lt;h1&gt;Title&lt;/h1&gt;&lt;/header&gt;"));
    }

    #[test]
    fn script_links_validate_source_state_scheme_and_dedup() {
        assert_eq!(
            open_link_message("open-link:mailto:team@makenotion.com"),
            Some("mailto:team@makenotion.com")
        );
        assert_eq!(
            open_link_message("open-link:MAILTO:user@example.com?subject=hi"),
            Some("MAILTO:user@example.com?subject=hi")
        );
        assert_eq!(
            open_link_message("open-link:https://example.com/a?b=1"),
            Some("https://example.com/a?b=1")
        );
        for invalid in [
            "thread-wheel:10",
            "open-link:",
            "open-link:mailto:",
            "open-link:mailto:?subject=only",
            "open-link:https://",
            "open-link:https://user:pw@example.com/",
            "open-link:file:///C:/test",
            "open-link:javascript:alert(1)",
        ] {
            assert_eq!(open_link_message(invalid), None);
        }

        let (tx, mut rx) = futures_mpsc::channel::<()>(8);
        let state = Rc::new(RefCell::new(State::default()));
        {
            let mut inner = state.borrow_mut();
            inner.version = 5;
            inner.loaded = true;
            inner.notifier = Some(tx);
        }

        // Valid mailto from current document version queues link and wakes UI.
        assert!(record_script_link(
            &state,
            &document_url(5),
            "mailto:team@makenotion.com"
        ));
        assert_eq!(rx.try_recv().ok(), Some(()));

        // Adjacent duplicate in the same version is deduplicated.
        assert!(record_script_link(
            &state,
            &document_url(5),
            "mailto:team@makenotion.com"
        ));
        assert!(rx.try_recv().is_err());

        // Uppercase MAILTO is accepted.
        assert!(record_script_link(
            &state,
            &document_url(5),
            "MAILTO:other@example.com"
        ));
        assert_eq!(rx.try_recv().ok(), Some(()));

        // Web links take the same script path so the mail frame never navigates itself.
        assert!(record_script_link(
            &state,
            &document_url(5),
            "https://example.com/"
        ));
        assert_eq!(rx.try_recv().ok(), Some(()));

        // Stale/wrong source, unsupported schemes, unloaded or closed states are rejected.
        assert!(!record_script_link(
            &state,
            &document_url(4),
            "mailto:x@example.com"
        ));
        assert!(!record_script_link(
            &state,
            "https://example.com/",
            "mailto:x@example.com"
        ));
        assert!(!record_script_link(
            &state,
            &document_url(5),
            "file:///C:/test"
        ));
        assert!(!record_script_link(
            &state,
            &document_url(5),
            "javascript:alert(1)"
        ));
        assert!(!record_script_link(&state, &document_url(5), "mailto:"));

        state.borrow_mut().loaded = false;
        assert!(!record_script_link(
            &state,
            &document_url(5),
            "mailto:unloaded@example.com"
        ));
        state.borrow_mut().loaded = true;
        state.borrow_mut().closed = true;
        assert!(!record_script_link(
            &state,
            &document_url(5),
            "mailto:closed@example.com"
        ));

        let links = WebViewHost(state).take_links();
        assert_eq!(
            links,
            vec![
                "mailto:team@makenotion.com".to_string(),
                "MAILTO:other@example.com".to_string(),
                "https://example.com/".to_string()
            ]
        );
    }

    #[test]
    fn build_body_document_omits_header() {
        let (background, foreground) = crate::theme::reader_body_colors(false);
        let light = DocumentAppearance {
            dark: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            background,
            foreground,
        };
        let document = String::from_utf8(build_body_document("<p>正文内容</p>", light)).unwrap();
        assert!(!document.contains("<header>"));
        assert!(document.contains("<iframe"));
    }

    #[test]
    fn dom_content_loaded_marks_ready_and_wakes_notifier_before_navigation_completed() {
        let (tx, mut rx) = futures_mpsc::channel::<()>(4);
        let mut state = State {
            version: 3,
            navigation_id: Some(42),
            notifier: Some(tx),
            ..Default::default()
        };

        // Stale navigation ID is ignored.
        assert!(!apply_dom_content_loaded(&mut state, 7));
        assert!(!state.loaded);
        assert!(rx.try_recv().is_err());

        // Matching DOMContentLoaded wakes UI immediately while remote images may still load.
        assert!(apply_dom_content_loaded(&mut state, 42));
        assert!(state.loaded);
        assert!(!state.failed);
        assert_eq!(rx.try_recv().ok(), Some(()));

        // Explicit main-document navigation failure resets loaded back to false.
        assert!(!apply_navigation_completed(&mut state, 42, false));
        assert!(!state.loaded);
        assert!(state.failed);
        assert_eq!(rx.try_recv().ok(), Some(()));
    }

    #[test]
    fn navigation_completed_frees_document_and_blocks_reloads() {
        let (tx, mut rx) = futures_mpsc::channel::<()>(4);
        let mut state = State {
            version: 2,
            navigation_id: Some(11),
            document: b"<html><body>big email</body></html>".to_vec(),
            notifier: Some(tx),
            ..State::default()
        };

        // Initial un-loaded state allows main navigation.
        assert!(should_allow_main_navigation(&state, &document_url(2)));

        // Completing navigation clears buffered HTML bytes and blocks subsequent reloads.
        assert!(apply_navigation_completed(&mut state, 11, true));
        assert!(state.loaded);
        assert!(state.document.is_empty());
        assert_eq!(rx.try_recv().ok(), Some(()));
        assert!(!should_allow_main_navigation(&state, &document_url(2)));
    }

    #[test]
    fn try_suspend_state_and_closed_host_preserve_status() {
        let rc = Rc::new(RefCell::new(State {
            version: 3,
            navigation_id: Some(7),
            suspend_after_load: true,
            ..State::default()
        }));
        try_suspend_state(&rc);
        assert!(!rc.borrow().closed);
        assert!(!rc.borrow().suspending);

        let host = std::mem::ManuallyDrop::new(WebViewHost(Rc::clone(&rc)));
        assert_eq!(host.load_status(), (3, BodyView::Loading));

        rc.borrow_mut().closed = true;
        assert!(!apply_navigation_completed(&mut rc.borrow_mut(), 7, true));
        assert_eq!(host.load_status(), (3, BodyView::Native));

        let res = host.load_document_with_suspend(
            b"<p>x</p>".to_vec(),
            false,
            DocumentMode::SingleBody,
            true,
        );
        assert!(res.is_ok());
        assert!(rc.borrow().document.is_empty());
        assert_eq!(host.load_status(), (3, BodyView::Native));
    }

    #[test]
    fn make_document_ignores_commented_head_and_injects_style_at_top() {
        let (background, foreground) = crate::theme::reader_body_colors(false);
        let light = DocumentAppearance {
            dark: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            background,
            foreground,
        };
        let doc = String::from_utf8(build_body_document(
            "<!-- <head> --><p>Body <!-- <head> --></p>",
            light,
        ))
        .unwrap();
        let style_pos = doc.find("&lt;style&gt;:root{color-scheme:light").unwrap();
        let body_pos = doc.find("&lt;p&gt;Body").unwrap();
        assert!(style_pos < body_pos);
    }

    #[test]
    fn failed_host_is_retired_and_cannot_be_reused_across_loads() {
        let rc = Rc::new(RefCell::new(State {
            version: 2,
            loaded: true,
            ..State::default()
        }));
        let host = std::mem::ManuallyDrop::new(WebViewHost(Rc::clone(&rc)));
        assert!(!host.retire_if_unhealthy());
        assert!(!host.retire_for_remote_reload(false));

        rc.borrow_mut().failed = true;
        rc.borrow_mut().loaded = false;
        assert_eq!(host.load_status(), (2, BodyView::Native));

        // 即使已有旧状态，进入失败态的宿主也不得在 load_document 中被直接复用。
        let res = host.load_document(b"<p>next</p>".to_vec(), false, DocumentMode::SingleBody);
        assert!(res.is_ok());
        assert_eq!(host.load_status(), (2, BodyView::Native));
        assert!(rc.borrow().failed);

        // 无论远程图片权限是否变化，失败宿主都应被淘汰以便重新创建健康实例。
        assert!(host.retire_for_remote_reload(false));
        assert!(rc.borrow().closed);
        assert!(host.retire_if_unhealthy());
    }

    #[test]
    fn build_body_document_cleans_anchor_href_when_enabled() {
        let light = DocumentAppearance {
            dark: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            background: gpui_kit::hsla(0.0, 0.0, 1.0, 1.0),
            foreground: gpui_kit::hsla(0.0, 0.0, 0.1, 1.0),
        };
        let html = r##"<p><a href="https://example.com/item?id=42&amp;utm_source=mail&amp;fbclid=xyz">查看</a> <a href="#sec1">目录</a></p>"##;
        let cleaned_doc =
            String::from_utf8(build_body_document_with_clean_links(html, light, true)).unwrap();
        assert!(
            cleaned_doc.contains("https://example.com/item?id=42"),
            "{cleaned_doc}"
        );
        assert!(!cleaned_doc.contains("utm_source"), "{cleaned_doc}");
        assert!(!cleaned_doc.contains("fbclid"), "{cleaned_doc}");
        assert!(cleaned_doc.contains("#sec1"), "{cleaned_doc}");

        let raw_doc =
            String::from_utf8(build_body_document_with_clean_links(html, light, false)).unwrap();
        assert!(raw_doc.contains("utm_source"), "{raw_doc}");
    }

    #[test]
    fn accelerator_classifier_forwards_app_shortcuts_blocks_chromium_and_preserves_copy_and_input()
    {
        let none = KeyModifiers::default();
        let ctrl = KeyModifiers {
            ctrl: true,
            ..Default::default()
        };
        let ctrl_shift = KeyModifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        let ctrl_alt = KeyModifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        let alt = KeyModifiers {
            alt: true,
            ..Default::default()
        };
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };

        // Ctrl+C / Ctrl+A / Ctrl+V / Ctrl+X 不得被劫持。
        for vk in [b'C' as u32, b'A' as u32, b'V' as u32, b'X' as u32] {
            assert_eq!(
                classify_accelerator_key(vk, ctrl, DocumentMode::SingleBody, false, false),
                AcceleratorDecision::AllowWebView
            );
            assert_eq!(
                classify_accelerator_key(vk, ctrl, DocumentMode::SingleBody, true, false),
                AcceleratorDecision::AllowWebView
            );
        }

        // Esc：JS 菜单打开时先交给 JS 关菜单，否则转发父窗口。
        assert_eq!(
            classify_accelerator_key(
                VK_ESCAPE.0 as u32,
                none,
                DocumentMode::SingleBody,
                false,
                true
            ),
            AcceleratorDecision::AllowWebView
        );
        assert_eq!(
            classify_accelerator_key(
                VK_ESCAPE.0 as u32,
                none,
                DocumentMode::SingleBody,
                false,
                false
            ),
            AcceleratorDecision::ForwardToParent {
                transfer_focus: false
            }
        );

        // 应用级 Ctrl 组合键与缩放键转发回父窗口。
        for (vk, mods, expected_focus) in [
            (b'F' as u32, ctrl, true),
            (b'K' as u32, ctrl, true),
            (b'K' as u32, ctrl_shift, true),
            (b'N' as u32, ctrl, true),
            (b'R' as u32, ctrl, true),
            (b'R' as u32, ctrl_shift, true),
            (b'W' as u32, ctrl, false),
            (b'U' as u32, ctrl, false),
            (VK_OEM_PLUS.0 as u32, ctrl, false),
            (VK_OEM_MINUS.0 as u32, ctrl, false),
            (b'0' as u32, ctrl, false),
            (VK_F5.0 as u32, none, false),
            (b'1' as u32, ctrl_alt, false),
        ] {
            assert_eq!(
                classify_accelerator_key(vk, mods, DocumentMode::SingleBody, false, false),
                AcceleratorDecision::ForwardToParent {
                    transfer_focus: expected_focus
                }
            );
        }

        // Chromium 默认浏览器加速键被屏蔽且不转发。
        for (vk, mods) in [
            (b'P' as u32, ctrl),
            (b'S' as u32, ctrl),
            (b'O' as u32, ctrl),
            (b'G' as u32, ctrl),
            (b'I' as u32, ctrl_shift),
            (VK_F12.0 as u32, none),
            (VK_LEFT.0 as u32, alt),
            (VK_RIGHT.0 as u32, alt),
            (VK_OEM_PLUS.0 as u32, ctrl_shift),
        ] {
            assert_eq!(
                classify_accelerator_key(vk, mods, DocumentMode::SingleBody, false, false),
                AcceleratorDecision::ConsumeOnly
            );
        }

        // 非可编辑态下转发单键导航；可编辑态放行给 WebView2 输入。
        for vk in [
            b'J' as u32,
            b'K' as u32,
            b'A' as u32,
            b'D' as u32,
            b'S' as u32,
            b'M' as u32,
            b'W' as u32,
            b'B' as u32,
        ] {
            assert_eq!(
                classify_accelerator_key(vk, none, DocumentMode::SingleBody, false, false),
                AcceleratorDecision::ForwardToParent {
                    transfer_focus: false
                }
            );
            assert_eq!(
                classify_accelerator_key(vk, none, DocumentMode::SingleBody, true, false),
                AcceleratorDecision::AllowWebView
            );
        }
        for vk in [b'R' as u32, b'F' as u32] {
            assert_eq!(
                classify_accelerator_key(vk, none, DocumentMode::SingleBody, false, false),
                AcceleratorDecision::ForwardToParent {
                    transfer_focus: true
                }
            );
            assert_eq!(
                classify_accelerator_key(vk, none, DocumentMode::SingleBody, true, false),
                AcceleratorDecision::AllowWebView
            );
        }
        assert_eq!(
            classify_accelerator_key(b'R' as u32, shift, DocumentMode::SingleBody, false, false),
            AcceleratorDecision::ForwardToParent {
                transfer_focus: true
            }
        );
        assert_eq!(
            classify_accelerator_key(b'Z' as u32, ctrl, DocumentMode::SingleBody, false, false),
            AcceleratorDecision::ForwardToParent {
                transfer_focus: false
            }
        );
        assert_eq!(
            classify_accelerator_key(b'Z' as u32, ctrl, DocumentMode::SingleBody, true, false),
            AcceleratorDecision::AllowWebView
        );

        // ComposeEditor 模式：编辑快捷键及 Ctrl+Enter/S/K 全部放行给 JS；单键绝不劫持。
        for vk in [
            b'B' as u32,
            b'I' as u32,
            b'U' as u32,
            b'Z' as u32,
            b'Y' as u32,
            b'K' as u32,
            b'S' as u32,
            VK_RETURN.0 as u32,
        ] {
            assert_eq!(
                classify_accelerator_key(vk, ctrl, DocumentMode::ComposeEditor, false, false),
                AcceleratorDecision::AllowWebView
            );
        }
        for vk in [b'Z' as u32, b'X' as u32] {
            assert_eq!(
                classify_accelerator_key(vk, ctrl_shift, DocumentMode::ComposeEditor, false, false),
                AcceleratorDecision::AllowWebView
            );
        }
        assert_eq!(
            classify_accelerator_key(
                b'K' as u32,
                ctrl_shift,
                DocumentMode::ComposeEditor,
                false,
                false
            ),
            AcceleratorDecision::ForwardToParent {
                transfer_focus: true
            }
        );
        assert_eq!(
            classify_accelerator_key(
                VK_ESCAPE.0 as u32,
                none,
                DocumentMode::ComposeEditor,
                false,
                false
            ),
            AcceleratorDecision::ForwardToParent {
                transfer_focus: false
            }
        );
        assert_eq!(
            classify_accelerator_key(
                VK_ESCAPE.0 as u32,
                none,
                DocumentMode::ComposeEditor,
                false,
                true
            ),
            AcceleratorDecision::AllowWebView
        );
        for vk in [
            b'R' as u32,
            b'W' as u32,
            b'N' as u32,
            b'F' as u32,
            VK_OEM_PLUS.0 as u32,
            VK_OEM_MINUS.0 as u32,
            b'0' as u32,
        ] {
            assert_eq!(
                classify_accelerator_key(vk, ctrl, DocumentMode::ComposeEditor, false, false),
                AcceleratorDecision::ConsumeOnly
            );
        }
        for vk in [b'I' as u32, b'J' as u32, b'C' as u32, b'R' as u32] {
            assert_eq!(
                classify_accelerator_key(vk, ctrl_shift, DocumentMode::ComposeEditor, false, false),
                AcceleratorDecision::ConsumeOnly
            );
        }
        for vk in [
            b'R' as u32,
            b'F' as u32,
            b'J' as u32,
            b'K' as u32,
            b'1' as u32,
        ] {
            assert_eq!(
                classify_accelerator_key(vk, none, DocumentMode::ComposeEditor, false, false),
                AcceleratorDecision::AllowWebView
            );
        }
    }

    #[test]
    fn compose_inline_route_and_headers_allow_virtual_images_only_in_editor_mode() {
        assert_eq!(
            parse_compose_inline_route("https://kitemail.invalid/compose-inline/7/42"),
            Some((7, 42))
        );
        assert_eq!(
            parse_compose_inline_route("https://kitemail.invalid/compose-inline/7/42/extra"),
            None
        );
        assert_eq!(
            parse_compose_inline_route("https://kitemail.invalid/compose-inline/bad/1"),
            None
        );
        assert_eq!(
            parse_compose_inline_route("https://example.com/compose-inline/1/2"),
            None
        );
        let editor_csp = document_headers_for_mode(DocumentMode::ComposeEditor, false);
        assert!(editor_csp.contains("img-src https://kitemail.invalid data:"));
        assert!(editor_csp.contains("default-src 'none'"));
        let reader_csp = document_headers_for_mode(DocumentMode::SingleBody, false);
        assert!(reader_csp.contains("img-src data:"));
        assert!(!reader_csp.contains("https://kitemail.invalid"));
        assert!(
            parse_compose_editor_message("editor-action:send")
                == Some(ComposeEditorEvent::RequestSend)
        );
        assert!(
            parse_compose_editor_message("editor-action:save-draft")
                == Some(ComposeEditorEvent::RequestSaveDraft)
        );
        assert!(
            parse_compose_editor_message("editor-action:open-link:官网")
                == Some(ComposeEditorEvent::RequestOpenLink {
                    selected_text: "官网".to_string()
                })
        );
        let change_msg =
            r#"editor-change:{"docVersion":9,"html":"<div>你好 \"世界\"</div>","textLen":4}"#;
        assert_eq!(
            parse_compose_editor_message(change_msg),
            Some(ComposeEditorEvent::Changed {
                doc_version: 9,
                html: "<div>你好 \"世界\"</div>".to_string(),
                text_len: 4,
            })
        );
        let state_msg = r#"editor-state:{"bold":true,"italic":false,"underline":true,"strike":false,"ul":false,"ol":true,"blockquote":false,"codeBlock":false,"heading":2,"hasSelection":true,"selectedText":"😀ok"}"#;
        assert_eq!(
            parse_compose_editor_message(state_msg),
            Some(ComposeEditorEvent::FormatState {
                state: ComposeEditorFormatState {
                    bold: true,
                    italic: false,
                    underline: true,
                    strike: false,
                    ul: false,
                    ol: true,
                    blockquote: false,
                    code_block: false,
                    heading: 2,
                    has_selection: true,
                },
                selected_text: "😀ok".to_string(),
            })
        );
        // 畸形 UTF-16 代理对必须安全返回 None，绝不 panic。
        assert_eq!(
            parse_compose_editor_message(
                r#"editor-change:{"docVersion":1,"html":"\uD800\u0041","textLen":1}"#
            ),
            None
        );
        assert_eq!(
            parse_compose_editor_message(
                r#"editor-change:{"docVersion":1,"html":"\uDC00","textLen":1}"#
            ),
            None
        );
    }

    #[test]
    fn single_body_scroll_ratio_persists_across_same_email_reload_and_resets_on_switch() {
        let html_a = r#"<style>p{color:#333}</style><p style="color:#111">第一封邮件 <a href="https://example.com/a">link</a></p>"#;
        let html_b = r#"<style>p{color:#333}</style><p style="color:#111">第二封邮件 <a href="https://example.com/b">link</a></p>"#;
        let (light_bg, light_fg) = crate::theme::reader_body_colors(false);
        let (dark_bg, dark_fg) = crate::theme::reader_body_colors(true);
        let doc_a_light = build_body_document(
            html_a,
            DocumentAppearance {
                dark: false,
                zoom_percent: 100,
                ui_text_scale_percent: 100,
                background: light_bg,
                foreground: light_fg,
            },
        );
        let doc_a_dark_zoom = build_body_document(
            html_a,
            DocumentAppearance {
                dark: true,
                zoom_percent: 150,
                ui_text_scale_percent: 100,
                background: dark_bg,
                foreground: dark_fg,
            },
        );
        let doc_b = build_body_document(
            html_b,
            DocumentAppearance {
                dark: false,
                zoom_percent: 100,
                ui_text_scale_percent: 100,
                background: light_bg,
                foreground: light_fg,
            },
        );

        let fp_a_light = single_body_content_fingerprint(&doc_a_light).unwrap();
        let fp_a_dark_zoom = single_body_content_fingerprint(&doc_a_dark_zoom).unwrap();
        let fp_b = single_body_content_fingerprint(&doc_b).unwrap();
        assert_eq!(fp_a_light, fp_a_dark_zoom);
        assert_ne!(fp_a_light, fp_b);
        assert!(single_body_content_fingerprint(b"<!doctype html>").is_none());

        let parent_hwnd = HWND(0x1234_usize as *mut _);
        let state = Rc::new(RefCell::new(State {
            parent_window: parent_hwnd,
            version: 1,
            loaded: true,
            mode: DocumentMode::SingleBody,
            single_body_fingerprint: Some(fp_a_light),
            ..State::default()
        }));

        // 验证非法比例、错误模式与旧版本消息被拒绝。
        assert!(!record_single_body_scroll_ratio(
            &state,
            &document_url(1),
            "scroll-ratio:1.5"
        ));
        assert!(!record_single_body_scroll_ratio(
            &state,
            &document_url(1),
            "scroll-ratio:-0.1"
        ));
        assert!(!record_single_body_scroll_ratio(
            &state,
            &document_url(1),
            "scroll-ratio:NaN"
        ));
        assert!(!record_single_body_scroll_ratio(
            &state,
            &document_url(99),
            "scroll-ratio:0.5"
        ));
        assert!(record_single_body_scroll_ratio(
            &state,
            &document_url(1),
            "scroll-ratio:0.425000"
        ));
        assert_eq!(
            lookup_single_body_scroll_ratio(parent_hwnd.0 as isize, fp_a_light),
            Some(0.425)
        );

        // 模拟「显示远程图片」重建 WebViewHost 后同封邮件重载：应命中缓存并生成注入脚本。
        let host2 = std::mem::ManuallyDrop::new(WebViewHost(Rc::new(RefCell::new(State {
            parent_window: parent_hwnd,
            ..State::default()
        }))));
        host2
            .load_document(doc_a_dark_zoom, true, DocumentMode::SingleBody)
            .unwrap();
        assert_eq!(host2.0.borrow().pending_restore_scroll_ratio, Some(0.425));
        let script = build_bridge_script(
            DocumentMode::SingleBody,
            host2.0.borrow_mut().pending_restore_scroll_ratio.take(),
            None,
        );
        assert!(script.starts_with("window.__kmPendingScrollRatio=0.425000;\n"));
        assert!(script.contains("km-link-preview"));

        // 切换到另一封邮件后不恢复旧邮件滚动比例，并清除旧缓存。
        host2
            .load_document(doc_b, false, DocumentMode::SingleBody)
            .unwrap();
        assert_eq!(host2.0.borrow().pending_restore_scroll_ratio, None);
        assert_eq!(
            lookup_single_body_scroll_ratio(parent_hwnd.0 as isize, fp_a_light),
            None
        );

        // 焦点与菜单状态仅接受当前版本。
        assert!(record_editable_focus(&state, &document_url(1), true));
        assert!(state.borrow().editable_focused);
        assert!(!record_editable_focus(&state, &document_url(2), false));
        assert!(state.borrow().editable_focused);

        assert!(record_js_menu_open(&state, &document_url(1), true));
        assert!(state.borrow().js_menu_open);
        assert!(!record_js_menu_open(&state, &document_url(2), false));
        assert!(state.borrow().js_menu_open);
    }

    #[test]
    fn find_script_builders_and_result_recorder_handle_escaping_and_stale_seq() {
        let script = build_find_script("he\"llo\\world\nline2", 2, 7);
        assert_eq!(
            script,
            "window.__kitemailFind&&window.__kitemailFind(\"he\\\"llo\\\\world\\nline2\",2,7);"
        );
        assert_eq!(
            build_find_step_script(-1, 8),
            "window.__kitemailFindStep&&window.__kitemailFindStep(-1,8);"
        );
        assert_eq!(
            build_clear_find_script(9),
            "window.__kitemailClearFind&&window.__kitemailClearFind(9);"
        );

        let bridge = build_bridge_script(
            DocumentMode::ThreadContainer,
            None,
            Some(("  invoice\"2026  ", 1, 5)),
        );
        assert!(bridge
            .starts_with("window.__kmPendingFind={query:\"invoice\\\"2026\",active:1,seq:5};\n"));
        assert!(bridge.contains("__kitemailFind"));
        assert!(bridge.contains("highlightInRoot"));

        let empty_bridge = build_bridge_script(DocumentMode::SingleBody, None, Some(("   ", 0, 1)));
        assert!(!empty_bridge.contains("window.__kmPendingFind={"));
        assert!(empty_bridge.contains("__kitemailFind"));

        assert_eq!(parse_find_result("find-result:3:12:4"), Some((3, 12, 4)));
        assert_eq!(parse_find_result("find-result:3:0:5"), Some((3, 0, 0)));
        assert_eq!(parse_find_result("find-result:3:5:9"), Some((3, 5, 0)));
        assert_eq!(parse_find_result("find-result:bad:5:0"), None);
        assert_eq!(parse_find_result("find-result:3:5"), None);

        let state = Rc::new(RefCell::new(State {
            version: 4,
            loaded: true,
            find_query: "invoice".to_string(),
            find_seq: 10,
            ..State::default()
        }));
        let host = std::mem::ManuallyDrop::new(WebViewHost(Rc::clone(&state)));

        // 旧版本号 / 旧序列号 / 非法消息全部拒绝。
        assert!(!record_find_result(
            &state,
            &document_url(3),
            "find-result:10:6:1"
        ));
        assert!(!record_find_result(
            &state,
            &document_url(4),
            "find-result:9:6:1"
        ));
        assert!(record_find_result(
            &state,
            &document_url(4),
            "find-result:10:6:2"
        ));
        assert_eq!(state.borrow().find_total_matches, 6);
        assert_eq!(state.borrow().find_active_match, 2);
        assert_eq!(
            host.take_actions(),
            vec![WebViewAction::FindResult {
                total: 6,
                active: 2
            }]
        );

        // step_find 会推进本地激活下标并递增 seq，使旧 seq 回传自动失效。
        host.step_find(-1);
        assert_eq!(state.borrow().find_active_match, 1);
        assert_eq!(state.borrow().find_seq, 11);
        assert!(!record_find_result(
            &state,
            &document_url(4),
            "find-result:10:6:5"
        ));

        // clear_find 清空状态并拒绝后续回传。
        host.clear_find();
        assert!(state.borrow().find_query.is_empty());
        assert_eq!(state.borrow().find_total_matches, 0);
        assert_eq!(state.borrow().find_active_match, 0);
        assert_eq!(state.borrow().find_seq, 12);
        assert!(!record_find_result(
            &state,
            &document_url(4),
            "find-result:12:6:0"
        ));
    }

    #[test]
    fn cancel_pending_focus_clears_queued_editor_focus() {
        let state = Rc::new(RefCell::new(State {
            version: 1,
            loaded: false,
            visible: false,
            window_shown: false,
            focus_pending: false,
            ..State::default()
        }));
        let host = std::mem::ManuallyDrop::new(WebViewHost(Rc::clone(&state)));

        host.focus_editor();
        assert!(state.borrow().focus_pending);

        host.cancel_pending_focus();
        assert!(!state.borrow().focus_pending);

        // 即使之后变为已加载且可见，也不应再保留待执行的异步聚焦请求。
        host.apply_pending_focus_if_ready();
        assert!(!state.borrow().focus_pending);
    }
}
