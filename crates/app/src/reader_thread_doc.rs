//! 单 WebView2 会话线程容器文档构建器（对齐 Linux 版 `src/ui/message_view/document.rs`）：
//!
//! 将多封聚合会话的全部卡片（头、徽章、横幅、正文、附件芯片）拼装成同一份 HTML 文档，
//! 每封邮件正文放进独立的 `<iframe sandbox="allow-same-origin">` 内：
//! - **零脚本邮件隔离**：外层与子 iframe 均禁用邮件内 JS；外层仅在加载完成后由宿主
//!   `ExecuteScript` 注入受信桥接脚本 `reader_thread.js`。
//! - **逐卡远程图双层防线**：整份文档仅在存在至少一张允许远程图的卡片时才在 HTTP CSP
//!   放开 `http: https:`；所有禁止远程图的卡片既先剥离外链 `<img>`，又在其 `srcdoc`
//!   内部注入收紧版 `<meta http-equiv="Content-Security-Policy" content="... img-src data: ...">`。
//! - **折叠卡片延迟水合**：初始处于 `km-folded` 的 iframe 放在模板中，正文写进 `data-km-srcdoc`，
//!   不写入 `srcdoc`，只有用户或工具栏展开时才由 JS 水合，避免长会话内存暴涨。

use std::fmt::Write as _;

use kitemail_mail_core::config;
use kitemail_mail_core::imap_client::{plain_text_to_html, strip_remote_images_for_webview};
use kitemail_mail_core::translate::EngineKind;
use kitemail_mail_core::verify::{SenderTrust, SpoofWarning};
use kitemail_mail_core::{MessageDetail, ThreadMessage};

use crate::app::{split_sender, ReceiptCardState};
use crate::theme::{self, css_hex_color, HylkiPalette};
use crate::ui::avatar::avatar_badge_spec;
use crate::ui::reader::{first_snippet_line, format_raw_source, recipient_list};
use crate::ui::reader_shared::{invite_can_reply, invite_disabled_reason, resolve_detected_invite};
use crate::ui::translate::{
    effective_thread_card_body, thread_card_tr_menu_attr, ReaderTranslationState,
};
use crate::webview_dark::{adapt_colors_for_dark, pin_color_scheme};

pub(crate) const WEBVIEW_SANS_FONT: &str =
    "\"Segoe UI\", \"Microsoft YaHei UI\", system-ui, sans-serif";
const WEBVIEW_MONO_FONT: &str = "\"Cascadia Mono\", Consolas, ui-monospace, monospace";

pub(crate) struct ThreadCardRenderInput<'a> {
    pub message: &'a ThreadMessage,
    pub is_current: bool,
    pub is_collapsed: bool,
    pub show_raw_source: bool,
    pub block_remote: bool,
    pub card_dark: bool,
    pub card_pending: bool,
    pub eml_exporting: bool,
    /// 发件人仿冒警告显示模型（与原生阅读卡片 / 独立阅读窗同一判定）。
    pub spoof: SpoofWarning,
    pub unsubscribe_url: Option<&'a str>,
    /// 已读回执卡片状态（与原生阅读器同一判定，见 `HylkiApp::receipt_card`）。
    pub receipt_card: ReceiptCardState,
    /// 当前卡片的翻译任务/译文状态。
    pub translation: Option<&'a ReaderTranslationState>,
    /// 是否为 OpenPGP 加密邮件（加密邮件不提供翻译入口）。
    pub encrypted: bool,
}

pub(crate) struct ThreadDocContext<'a> {
    pub detail: &'a MessageDetail,
    pub cards: &'a [ThreadCardRenderInput<'a>],
    pub palette: &'a HylkiPalette,
    pub app_dark_mode: bool,
    pub zoom_percent: u32,
    pub ui_text_scale_percent: u32,
    pub date_style: &'a str,
    pub clock_style: &'a str,
    pub show_remote_banner: bool,
    pub always_show_recipients: bool,
    pub card_attachments: bool,
    pub demo_mode: bool,
    pub initial_anchor: Option<(u32, i32)>,
    pub translation_engine: Option<EngineKind>,
}

fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn hsla_rgba_css(color: gpui_kit::Hsla, alpha_override: Option<f32>) -> String {
    let rgb = gpui_kit::Rgba::from(color);
    let r = (rgb.r * 255.0).round().clamp(0.0, 255.0) as u8;
    let g = (rgb.g * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = (rgb.b * 255.0).round().clamp(0.0, 255.0) as u8;
    let a = alpha_override.unwrap_or(rgb.a).clamp(0.0, 1.0);
    format!("rgba({r},{g},{b},{a:.2})")
}

/// 仅在文档最顶部寻找安全的 `<meta>` / `<style>` 注入偏移：
/// 只跳过可选 UTF-8 BOM、前导空白、已闭合的 `<!-- ... -->` 注释以及最多一个真实的 `<!doctype ...>`，
/// 绝不向后搜索不可信正文内部的 `<!-- <head> -->` 或 `<head>`。
pub(crate) fn top_insertion_offset(html: &str) -> usize {
    let bytes = html.as_bytes();
    let mut pos = if html.starts_with('\u{FEFF}') { 3 } else { 0 };
    let mut seen_doctype = false;
    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes[pos..].starts_with(b"<!--") {
            if let Some(end) = html[pos + 4..].find("-->") {
                pos += 4 + end + 3;
                continue;
            }
            break;
        }
        if !seen_doctype
            && html[pos..]
                .get(..9)
                .is_some_and(|s| s.eq_ignore_ascii_case("<!doctype"))
        {
            if let Some(end) = html[pos + 9..].find('>') {
                let inner = &html[pos + 9..pos + 9 + end];
                if end <= 256 && !inner.contains('<') {
                    pos += 9 + end + 1;
                    seen_doctype = true;
                    continue;
                }
            }
            break;
        }
        break;
    }
    pos
}

/// 按引号感知查找 HTML 标签结束符 `>` 的后一位字节索引。
fn find_tag_end_quote_aware(html: &str, mut i: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i + 1),
            None => {}
        }
        i += 1;
    }
    None
}

fn find_closing_raw_tag_end(html: &str, start: usize, close_prefix: &[u8]) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start;
    while i + close_prefix.len() <= bytes.len() {
        if bytes[i..i + close_prefix.len()].eq_ignore_ascii_case(close_prefix)
            && bytes
                .get(i + close_prefix.len())
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
        {
            return find_tag_end_quote_aware(html, i + close_prefix.len());
        }
        i += 1;
    }
    None
}

/// 兜底剥离 HTML 邮件中的 `<link ...>` / `</link>` 标签（如外链样式表、`dns-prefetch`、
/// `preconnect`、图标预取等），保留注释与 `<style>`/`<script>`/`<textarea>`/`<title>` 原始内容。
pub(crate) fn strip_link_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    while pos < len {
        let Some(rel) = html[pos..].find('<') else {
            out.push_str(&html[pos..]);
            break;
        };
        out.push_str(&html[pos..pos + rel]);
        let tag_start = pos + rel;

        if html[tag_start..].starts_with("<!--") {
            if let Some(end_rel) = html[tag_start + 4..].find("-->") {
                let end = tag_start + 4 + end_rel + 3;
                out.push_str(&html[tag_start..end]);
                pos = end;
            } else {
                out.push_str(&html[tag_start..]);
                break;
            }
            continue;
        }

        if bytes
            .get(tag_start + 1)
            .is_some_and(|b| *b == b'!' || *b == b'?')
        {
            if let Some(tag_end) = find_tag_end_quote_aware(html, tag_start + 1) {
                out.push_str(&html[tag_start..tag_end]);
                pos = tag_end;
            } else {
                out.push_str(&html[tag_start..]);
                break;
            }
            continue;
        }

        let Some(tag_end) = find_tag_end_quote_aware(html, tag_start + 1) else {
            out.push_str(&html[tag_start..]);
            break;
        };

        let inner = &html[tag_start + 1..tag_end - 1];
        let trimmed = inner.trim_start();
        let is_closing = trimmed.starts_with('/');
        let name_slice = if is_closing {
            trimmed[1..].trim_start()
        } else {
            trimmed
        };
        let name_end = name_slice
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(name_slice.len());
        let tag_name = &name_slice[..name_end];

        if tag_name.eq_ignore_ascii_case("link") {
            pos = tag_end;
            continue;
        }

        if !is_closing {
            let close_prefix: Option<&[u8]> = if tag_name.eq_ignore_ascii_case("style") {
                Some(b"</style")
            } else if tag_name.eq_ignore_ascii_case("script") {
                Some(b"</script")
            } else if tag_name.eq_ignore_ascii_case("textarea") {
                Some(b"</textarea")
            } else if tag_name.eq_ignore_ascii_case("title") {
                Some(b"</title")
            } else {
                None
            };
            if let Some(prefix) = close_prefix {
                if let Some(close_end) = find_closing_raw_tag_end(html, tag_end, prefix) {
                    out.push_str(&html[tag_start..close_end]);
                    pos = close_end;
                } else {
                    out.push_str(&html[tag_start..]);
                    break;
                }
                continue;
            }
        }

        out.push_str(&html[tag_start..tag_end]);
        pos = tag_end;
    }

    out
}

#[cfg(test)]
fn build_card_frame_html(
    body_text: &str,
    body_html: Option<&str>,
    block_remote: bool,
    card_dark: bool,
    zoom_percent: u32,
) -> (String, usize) {
    build_card_frame_html_with_clean_links(
        body_text,
        body_html,
        block_remote,
        card_dark,
        zoom_percent,
        crate::webview_host::clean_links_enabled(),
    )
}

fn build_card_frame_html_with_clean_links(
    body_text: &str,
    body_html: Option<&str>,
    block_remote: bool,
    card_dark: bool,
    zoom_percent: u32,
    clean_links: bool,
) -> (String, usize) {
    let (source_html, blocked_images) =
        if let Some(raw_html) = body_html.filter(|s| !s.trim().is_empty()) {
            let (base, blocked) = if block_remote {
                strip_remote_images_for_webview(raw_html)
            } else {
                (raw_html.to_string(), 0)
            };
            let stripped = strip_link_tags(&base);
            let final_html = if clean_links {
                crate::webview_host::clean_html_links(&stripped)
            } else {
                stripped
            };
            (final_html, blocked)
        } else {
            (plain_text_to_html(body_text), 0)
        };

    let html = if card_dark {
        adapt_colors_for_dark(&source_html)
    } else {
        source_html
    };
    let html = pin_color_scheme(&html, card_dark);
    let (body_bg, body_fg) = theme::reader_body_colors(card_dark);
    let bg = css_hex_color(body_bg);
    let fg = css_hex_color(body_fg);
    let scheme = if card_dark { "dark" } else { "light" };
    let img_src = if block_remote {
        "data:"
    } else {
        "data: http: https:"
    };
    let meta_csp = format!(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src {img_src}; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\">"
    );
    let style = format!(
        "<style>:root{{color-scheme:{scheme};zoom:{}%}}html{{display:flow-root!important;height:auto!important;min-height:0!important;overflow-y:hidden!important}}body{{height:auto!important;min-height:0!important}}:where(body){{margin:0;background-color:{bg};color:{fg};font:14px/1.6 {WEBVIEW_SANS_FONT}}}img{{max-width:100%;height:auto}}</style>",
        zoom_percent.clamp(50, 250)
    );
    let insertion = top_insertion_offset(&html);
    let doc = format!(
        "{}{}{}{}",
        &html[..insertion],
        meta_csp,
        style,
        &html[insertion..]
    );
    (doc, blocked_images)
}

pub(crate) fn ui_scale_css_vars(ui_text_scale_percent: u32) -> String {
    let ui_scale = config::clamp_ui_text_scale(ui_text_scale_percent) as f32 / 100.0;
    let small_px = 12.0 * ui_scale;
    let xs_px = (11.0 * ui_scale).max(10.0);
    let menu_px = (13.0 * ui_scale).max(11.0);
    format!(
        "--km-ui-xs:{xs_px:.2}px;--km-ui-small:{small_px:.2}px;--km-ui-menu:{menu_px:.2}px;--km-font-sans:{WEBVIEW_SANS_FONT};"
    )
}

fn container_css(ctx: &ThreadDocContext<'_>) -> String {
    let p = ctx.palette;
    let scheme = if ctx.app_dark_mode { "dark" } else { "light" };
    let (card_bg_hsla, _) = theme::reader_body_colors(ctx.app_dark_mode);
    let canvas = css_hex_color(p.canvas);
    let card_bg = css_hex_color(card_bg_hsla);
    let raised = css_hex_color(p.surface_raised);
    let border = css_hex_color(p.border);
    let text = css_hex_color(p.text);
    let muted = css_hex_color(p.text_muted);
    let accent = css_hex_color(p.accent);
    let accent_border = hsla_rgba_css(p.accent, Some(0.45));
    let accent_soft = hsla_rgba_css(p.accent, Some(0.12));
    let danger = css_hex_color(p.danger);
    let danger_border = hsla_rgba_css(p.danger, Some(0.45));
    let danger_bg = hsla_rgba_css(p.danger, Some(0.10));
    let ui_scale = config::clamp_ui_text_scale(ctx.ui_text_scale_percent) as f32 / 100.0;
    let base_px = 14.0 * ui_scale;
    let small_px = 12.0 * ui_scale;
    let ui_vars = ui_scale_css_vars(ctx.ui_text_scale_percent);
    let zoom_scale = ctx.zoom_percent.clamp(50, 250) as f32 / 100.0;
    let raw_font_px = (12.0 * zoom_scale).max(10.0);
    let star_hex = format!("#{:06x}", theme::STAR_GOLD);
    let scroll_thumb = if ctx.app_dark_mode {
        "rgba(255,255,255,0.20)"
    } else {
        "rgba(0,0,0,0.18)"
    };
    let menu_shadow = if ctx.app_dark_mode {
        "0 8px 24px rgba(0,0,0,0.55)"
    } else {
        "0 8px 24px rgba(0,0,0,0.14)"
    };

    format!(
        "\
:root{{color-scheme:{scheme};--km-canvas:{canvas};--km-card:{card_bg};--km-raised:{raised};\
--km-border:{border};--km-text:{text};--km-muted:{muted};--km-accent:{accent};\
--km-accent-border:{accent_border};--km-accent-soft:{accent_soft};--km-danger:{danger};\
--km-danger-border:{danger_border};--km-danger-bg:{danger_bg};--km-star:{star_hex};\
{ui_vars}}}\
*{{box-sizing:border-box;}}\
html,body{{margin:0;padding:0;background:var(--km-canvas);color:var(--km-text);\
font:{base_px:.2}px/1.5 var(--km-font-sans);}}\
body{{padding:12px 24px 24px;}}\
::-webkit-scrollbar{{width:8px;height:8px;}}\
::-webkit-scrollbar-thumb{{background:{scroll_thumb};border-radius:4px;}}\
::-webkit-scrollbar-track{{background:transparent;}}\
.km-card{{background:var(--km-card);border:1px solid var(--km-border);border-radius:12px;\
padding:20px;margin-bottom:12px;box-shadow:0 1px 2px rgba(0,0,0,0.04);}}\
.km-card:last-child{{margin-bottom:0;}}\
.km-card.km-current{{border-color:var(--km-accent-border);}}\
.km-card.km-folded{{background:var(--km-raised);padding:12px 20px;}}\
.km-hdr{{display:flex;align-items:center;gap:8px;cursor:pointer;user-select:none;min-width:0;}}\
.km-ava{{width:34px;height:34px;border-radius:50%;flex:none;display:flex;align-items:center;\
justify-content:center;color:#fff;font-weight:700;font-size:14.28px;overflow:hidden;}}\
.km-ava img{{width:100%;height:100%;border-radius:50%;object-fit:cover;}}\
.km-card.km-folded .km-ava{{width:28px;height:28px;font-size:11.76px;}}\
.km-sender-col{{min-width:0;display:flex;flex-direction:column;flex:0 1 auto;}}\
.km-card.km-folded .km-sender-col{{flex-direction:row;align-items:center;gap:8px;flex:1;}}\
.km-name{{font-size:{base_px:.2}px;font-weight:700;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;}}\
.km-card.km-folded .km-name{{font-weight:600;flex:none;max-width:220px;}}\
.km-email{{font-size:{small_px:.2}px;color:var(--km-muted);white-space:nowrap;overflow:hidden;text-overflow:ellipsis;}}\
.km-card.km-folded .km-email{{display:none;}}\
.km-snippet{{display:none;font-size:{small_px:.2}px;color:var(--km-muted);white-space:nowrap;\
overflow:hidden;text-overflow:ellipsis;flex:1;min-width:0;}}\
.km-card.km-folded .km-snippet{{display:block;}}\
.km-spacer{{flex:1;min-width:8px;}}\
.km-card.km-folded .km-spacer{{display:none;}}\
.km-badge{{flex:none;padding:2px 8px;border-radius:999px;font-size:{small_px:.2}px;\
background:var(--km-canvas);border:1px solid currentColor;line-height:1.3;}}\
.km-card.km-folded .km-badge{{display:none;}}\
.km-star-dot{{display:none;color:var(--km-star);font-size:{small_px:.2}px;flex:none;}}\
.km-star-dot.on{{display:inline-flex;}}\
.km-date{{flex:none;font-size:{small_px:.2}px;color:var(--km-muted);white-space:nowrap;}}\
.km-reply-btn,.km-more-btn{{flex:none;width:28px;height:28px;border:0;border-radius:6px;background:transparent;\
color:var(--km-muted);cursor:pointer;display:inline-flex;align-items:center;justify-content:center;\
font-size:16px;line-height:1;padding:0;}}\
.km-reply-btn:hover,.km-more-btn:hover{{background:var(--km-accent-soft);color:var(--km-text);}}\
.km-card.km-folded .km-reply-btn{{display:none;}}\
.km-card.km-folded .km-details{{display:none;}}\
.km-details{{display:flex;flex-direction:column;gap:12px;margin-top:8px;}}\
.km-rcpts-wrap{{padding-left:42px;display:flex;flex-direction:column;align-items:flex-start;gap:4px;}}\
.km-rcpts{{padding-left:42px;display:flex;flex-direction:column;gap:2px;font-size:{small_px:.2}px;color:var(--km-muted);max-width:100%;}}\
.km-rcpts-wrap .km-rcpts{{padding-left:0;width:100%;}}\
.km-rcpts[hidden]{{display:none;}}\
.km-rcpts-toggle{{padding:2px 8px;}}\
.km-rcpts div{{white-space:nowrap;overflow:hidden;text-overflow:ellipsis;}}\
.km-banner{{display:flex;align-items:center;justify-content:space-between;gap:8px;padding:6px 12px;\
border-radius:8px;font-size:{small_px:.2}px;background:var(--km-canvas);border:1px solid var(--km-border);}}\
.km-banner.km-banner-col{{flex-direction:column;align-items:stretch;gap:6px;padding:8px 12px;}}\
.km-banner-row{{display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;}}\
.km-banner.km-banner-danger{{background:var(--km-danger-bg);border-color:var(--km-danger-border);color:var(--km-danger);}}\
.km-banner.km-banner-accent{{background:var(--km-accent-soft);border-color:transparent;}}\
.km-btn-group{{display:flex;align-items:center;gap:6px;flex:none;flex-wrap:wrap;}}\
.km-btn{{appearance:none;border:1px solid var(--km-border);background:var(--km-card);color:var(--km-text);\
border-radius:6px;padding:4px 10px;font-size:{small_px:.2}px;cursor:pointer;line-height:1.35;}}\
.km-btn:hover:not(:disabled){{background:var(--km-accent-soft);border-color:var(--km-accent-border);}}\
.km-btn:disabled{{opacity:0.5;cursor:default;}}\
.km-btn.ghost{{border-color:transparent;background:transparent;color:var(--km-muted);}}\
.km-btn.ghost:hover{{background:var(--km-accent-soft);color:var(--km-text);}}\
.km-pan{{overflow-x:auto;border-radius:6px;}}\
.km-pan.km-picked{{border:1px solid var(--km-border);border-radius:8px;padding:8px;}}\
iframe.km-frame{{width:100%;border:0;display:block;min-height:24px;visibility:hidden;}}\
iframe.km-frame.km-live{{visibility:visible;}}\
.km-raw{{margin:0;padding:12px;border-radius:8px;background:var(--km-canvas);border:1px solid var(--km-border);\
font-family:{WEBVIEW_MONO_FONT};font-size:{raw_font_px:.2}px;white-space:pre-wrap;overflow-wrap:anywhere;}}\
.km-loading{{padding:20px 0;text-align:center;font-size:{base_px:.2}px;color:var(--km-muted);}}\
.km-atts{{display:flex;flex-wrap:wrap;align-items:center;gap:8px;padding-top:10px;border-top:1px solid var(--km-border);}}\
.km-att-chip{{display:inline-flex;align-items:center;gap:8px;padding:4px 8px;border-radius:8px;\
border:1px solid var(--km-border);background:var(--km-canvas);font-size:{small_px:.2}px;}}\
.km-att-name{{max-width:240px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;}}\
.km-att-size{{color:var(--km-muted);}}\
.km-menu{{position:fixed;z-index:9999;min-width:176px;padding:4px;border-radius:8px;\
background:var(--km-raised);border:1px solid var(--km-border);box-shadow:{menu_shadow};\
display:flex;flex-direction:column;gap:2px;}}\
.km-menu-item{{appearance:none;border:0;background:transparent;color:var(--km-text);text-align:left;\
padding:6px 10px;border-radius:6px;font-size:{small_px:.2}px;cursor:pointer;line-height:1.35;}}\
.km-menu-item:hover:not(:disabled){{background:var(--km-accent-soft);}}\
.km-menu-item.danger{{color:var(--km-danger);}}\
.km-menu-item:disabled{{opacity:0.5;cursor:default;}}\
.km-menu-sep{{height:1px;background:var(--km-border);margin:3px 6px;}}\
.km-link-preview{{position:fixed;left:12px;bottom:10px;z-index:9998;max-width:75vw;\
padding:4px 10px;border-radius:6px;background:var(--km-raised);border:1px solid var(--km-border);\
color:var(--km-muted);font-size:var(--km-ui-xs,11px);white-space:nowrap;overflow:hidden;text-overflow:ellipsis;\
pointer-events:none;opacity:0;transition:opacity 100ms ease;}}\
.km-link-preview.on{{opacity:1;}}\
"
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn build_thread_document(ctx: &ThreadDocContext<'_>) -> (Vec<u8>, bool) {
    let mut any_remote_allowed = false;
    let mut cards_html = String::new();

    for card in ctx.cards {
        let tm = card.message;
        let card_subject = if tm.subject.trim().is_empty() {
            ctx.detail.subject.as_str()
        } else {
            tm.subject.as_str()
        };
        let formatted_date = kitemail_mail_core::format_message_datetime(
            tm.date_ts,
            &tm.date_display,
            ctx.date_style,
            ctx.clock_style,
        );
        let (sender_name, sender_email) = split_sender(&tm.sender);
        let display_name = if sender_name.is_empty() {
            tm.sender.clone()
        } else {
            sender_name
        };
        let avatar = avatar_badge_spec(&display_name, &sender_email);
        let snippet = first_snippet_line(&tm.body_text);
        // 统一显示模型：徽标 / 横幅的取舍已在 mail-core 按开关算好。
        let trust_badge = card.spoof.badge.map(|label| {
            (
                label,
                match card.spoof.trust {
                    SenderTrust::Pass => "#219653",
                    SenderTrust::Suspicious => "#d97706",
                    SenderTrust::Fail => "var(--km-danger)",
                    SenderTrust::Unverified => "",
                },
            )
        });
        let spoof_banner = card.spoof.banner.clone();
        let detected_invite = resolve_detected_invite(tm.invite.as_ref(), &tm.body_text);
        let has_ics_attachment = tm
            .attachments
            .iter()
            .any(|a| a.filename.to_ascii_lowercase().ends_with(".ics"));

        let (body_html_block, blocked_images) = if card.show_raw_source {
            let raw = format_raw_source(
                &tm.rfc_message_id,
                &tm.sender,
                &tm.recipients,
                &tm.cc,
                &formatted_date,
                card_subject,
                &tm.body_text,
                tm.body_html.as_deref(),
            );
            (
                format!("<pre class=\"km-raw\">{}</pre>", escape_html(&raw)),
                0,
            )
        } else if card.card_pending {
            (
                "<div class=\"km-loading\">正在加载邮件正文…</div>".to_string(),
                0,
            )
        } else if !tm.body_loaded {
            (
                format!(
                    "<div><button type=\"button\" class=\"km-btn\" data-action=\"load-body\" data-msg-id=\"{}\">加载完整正文</button></div>",
                    tm.id
                ),
                0,
            )
        } else {
            let (eff_text, eff_html) = effective_thread_card_body(tm, card.translation);
            if !card.block_remote && eff_html.is_some_and(|h| !h.trim().is_empty()) {
                any_remote_allowed = true;
            }
            let (frame_doc, blocked) = build_card_frame_html_with_clean_links(
                eff_text,
                eff_html,
                card.block_remote,
                card.card_dark,
                ctx.zoom_percent,
                crate::webview_host::clean_links_enabled(),
            );
            let src_attr = if card.is_collapsed {
                "data-km-srcdoc"
            } else {
                "srcdoc"
            };
            let (picked_bg, _) = theme::reader_body_colors(card.card_dark);
            let picked_class = if card.card_dark != ctx.app_dark_mode {
                " km-picked"
            } else {
                ""
            };
            let pan_style = format!(" style=\"background:{}\"", css_hex_color(picked_bg));
            let (template_start, template_end) = if card.is_collapsed {
                ("<template class=\"km-frame-template\">", "</template>")
            } else {
                ("", "")
            };
            (
                format!(
                    "<div class=\"km-pan{picked_class}\"{pan_style}>{template_start}<iframe class=\"km-frame\" data-msg-id=\"{}\" sandbox=\"allow-same-origin\" style=\"height:160px\" {src_attr}=\"{}\"></iframe>{template_end}</div>",
                    tm.id,
                    escape_html(&frame_doc)
                ),
                blocked,
            )
        };

        let mut classes = String::from("km-card");
        if card.is_current {
            classes.push_str(" km-current");
        }
        if card.is_collapsed {
            classes.push_str(" km-folded");
        }

        let tr_menu_attr = thread_card_tr_menu_attr(
            card.translation,
            ctx.translation_engine.is_some(),
            card.encrypted,
        );
        let _ = write!(
            cards_html,
            "<section class=\"{classes}\" data-msg-id=\"{}\" data-flagged=\"{}\" data-exporting=\"{}\" data-raw=\"{}\" data-demo=\"{}\" data-unsub=\"{}\" data-tr-menu=\"{tr_menu_attr}\">",
            tm.id,
            u8::from(tm.flagged),
            u8::from(card.eml_exporting),
            u8::from(card.show_raw_source),
            u8::from(ctx.demo_mode),
            u8::from(card.unsubscribe_url.is_some()),
        );

        // Header
        let avatar_html = match avatar.image_uri.as_deref() {
            Some(uri) => format!("<img src=\"{}\" alt=\"\" />", escape_html(uri)),
            None => escape_html(&avatar.text),
        };
        let _ = write!(
            cards_html,
            "<div class=\"km-hdr\"><div class=\"km-ava\" style=\"background:{}\">{}</div><div class=\"km-sender-col\"><div class=\"km-name\">{}</div>",
            avatar.color,
            avatar_html,
            escape_html(&display_name),
        );
        if !sender_email.is_empty() {
            let _ = write!(
                cards_html,
                "<div class=\"km-email\">&lt;{}&gt;</div>",
                escape_html(&sender_email)
            );
        }
        let _ = write!(
            cards_html,
            "</div><div class=\"km-snippet\">{}</div><div class=\"km-spacer\"></div>",
            escape_html(&snippet)
        );
        if let Some((label, color)) = trust_badge {
            let _ = write!(
                cards_html,
                "<span class=\"km-badge\" style=\"color:{color}\">{}</span>",
                escape_html(label)
            );
        }
        let _ = write!(
            cards_html,
            "<span class=\"km-star-dot{}\" title=\"已加星标\">★</span><div class=\"km-date\">{}</div>\
             <button type=\"button\" class=\"km-reply-btn\" data-action=\"reply\" data-msg-id=\"{}\" title=\"回复\" aria-label=\"回复\">\
             <svg width=\"14\" height=\"14\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\"><polyline points=\"9 17 4 12 9 7\"/><path d=\"M20 18v-2a4 4 0 0 0-4-4H4\"/></svg>\
             </button>\
             <button type=\"button\" class=\"km-more-btn\" title=\"更多操作\">⋯</button></div>",
            if tm.flagged { " on" } else { "" },
            escape_html(&formatted_date),
            tm.id,
        );

        // Details container (hidden when folded)
        cards_html.push_str("<div class=\"km-details\">");

        let rcpts = recipient_list(&tm.recipients);
        let ccs = recipient_list(&tm.cc);
        if !rcpts.is_empty() || !ccs.is_empty() {
            if !ctx.always_show_recipients {
                cards_html.push_str(
                    "<div class=\"km-rcpts-wrap\">\
                     <button type=\"button\" class=\"km-btn ghost km-rcpts-toggle\" data-rcpts-toggle=\"1\" aria-expanded=\"false\">查看收件人</button>",
                );
            }
            cards_html.push_str(if ctx.always_show_recipients {
                "<div class=\"km-rcpts\">"
            } else {
                "<div class=\"km-rcpts\" hidden>"
            });
            if !rcpts.is_empty() {
                let _ = write!(cards_html, "<div>收件人：{}</div>", escape_html(&rcpts));
            }
            if !ccs.is_empty() {
                let _ = write!(cards_html, "<div>抄送：{}</div>", escape_html(&ccs));
            }
            cards_html.push_str("</div>");
            if !ctx.always_show_recipients {
                cards_html.push_str("</div>");
            }
        }

        if card.show_raw_source {
            let _ = write!(
                cards_html,
                "<div class=\"km-banner\"><span>邮件原文视图（原始信头与正文源码）</span><button type=\"button\" class=\"km-btn\" data-action=\"toggle-raw\" data-msg-id=\"{}\">返回正文</button></div>",
                tm.id
            );
        }

        if let Some(warning) = spoof_banner {
            let _ = write!(
                cards_html,
                "<div class=\"km-banner km-banner-danger\"><span>⚠ {}</span></div>",
                escape_html(&warning)
            );
        }

        // OpenPGP 收件处理状态条（审计第 17 项）：优先读取卡片自身状态，否则回退到当前锚点 detail 状态。
        let card_pgp_status = tm.pgp_status.as_ref().or_else(|| {
            (card.is_current || tm.id == ctx.detail.id)
                .then_some(ctx.detail.pgp_status.as_ref())
                .flatten()
        });
        if let Some(pgp_status) = card_pgp_status {
            let is_danger = !pgp_status.ok
                || pgp_status.signature == kitemail_mail_core::pgp::PgpSignatureState::Invalid;
            let banner_class = if is_danger {
                "km-banner km-banner-danger"
            } else {
                "km-banner km-banner-accent"
            };
            if !pgp_status.ok {
                let retry_label = if matches!(
                    pgp_status.error_kind,
                    Some(
                        kitemail_mail_core::pgp::PgpErrorKind::PassphraseRequired
                            | kitemail_mail_core::pgp::PgpErrorKind::BadPassphrase
                    )
                ) {
                    "输入口令解锁"
                } else {
                    "重新解密 / 验签"
                };
                let _ = write!(
                    cards_html,
                    "<div class=\"{banner_class}\"><span>🔐 {}</span><div class=\"km-btn-group\"><button type=\"button\" class=\"km-btn ghost\" data-action=\"pgp-retry\" data-msg-id=\"{}\">{retry_label}</button></div></div>",
                    escape_html(&pgp_status.summary),
                    tm.id
                );
            } else {
                let _ = write!(
                    cards_html,
                    "<div class=\"{banner_class}\"><span>🔐 {}</span></div>",
                    escape_html(&pgp_status.summary)
                );
            }
        } else if card.encrypted {
            if card.is_current || tm.id == ctx.detail.id {
                cards_html.push_str(
                    "<div class=\"km-banner km-banner-danger\"><span>🔐 检测到 OpenPGP 加密内容（尚未解密）</span></div>",
                );
            } else {
                cards_html.push_str(
                    "<div class=\"km-banner km-banner-danger\"><span>🔐 检测到 OpenPGP 加密内容（切换至此邮件查看解密/验签状态）</span></div>",
                );
            }
        }

        if card.receipt_card.visible() && !card.is_collapsed {
            let title = if card.receipt_card.retry {
                "已读回执尚未送达（可重试）"
            } else {
                "发件人请求已读回执（RFC 8098）"
            };
            let send_label = if card.receipt_card.retry {
                "重试发送"
            } else {
                "发送回执"
            };
            let _ = write!(
                cards_html,
                "<div class=\"km-banner\"><span>{}</span><div class=\"km-btn-group\"><button type=\"button\" class=\"km-btn\" data-action=\"mdn\" data-decision=\"send\" data-msg-id=\"{}\">{}</button><button type=\"button\" class=\"km-btn ghost\" data-action=\"mdn\" data-decision=\"ignore\" data-msg-id=\"{}\">不发送</button></div></div>",
                escape_html(title),
                tm.id,
                escape_html(send_label),
                tm.id
            );
        }

        if detected_invite.is_some() || has_ics_attachment {
            let title = detected_invite
                .as_ref()
                .map(|i| i.summary.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("日历会议邀请 (.ics)");
            let loc = detected_invite
                .as_ref()
                .map(|i| i.location.as_str())
                .unwrap_or("");
            let org = detected_invite
                .as_ref()
                .and_then(|i| i.organizer.as_ref())
                .map(|o| {
                    if o.name.is_empty() {
                        o.email.clone()
                    } else {
                        format!("{} <{}>", o.name, o.email)
                    }
                })
                .unwrap_or_default();
            let can_reply = invite_can_reply(detected_invite.as_deref());
            let disabled_reason = invite_disabled_reason(detected_invite.as_deref());
            let disabled_attr = if can_reply {
                String::new()
            } else {
                format!(" disabled title=\"{}\"", escape_html(disabled_reason))
            };
            let _ = write!(
                cards_html,
                "<div class=\"km-banner km-banner-col\"><div class=\"km-banner-row\"><strong>{}</strong><div class=\"km-btn-group\">\
                <button type=\"button\" class=\"km-btn\"{disabled_attr} data-action=\"ics\" data-status=\"ACCEPTED\" data-msg-id=\"{}\">接受</button>\
                <button type=\"button\" class=\"km-btn\"{disabled_attr} data-action=\"ics\" data-status=\"TENTATIVE\" data-msg-id=\"{}\">暂定</button>\
                <button type=\"button\" class=\"km-btn\"{disabled_attr} data-action=\"ics\" data-status=\"DECLINED\" data-msg-id=\"{}\">拒绝</button>\
                </div></div>",
                escape_html(title),
                tm.id,
                tm.id,
                tm.id
            );
            if !org.is_empty() || !loc.is_empty() {
                let mut meta = Vec::new();
                if !org.is_empty() {
                    meta.push(format!("组织者：{org}"));
                }
                if !loc.is_empty() {
                    meta.push(format!("地点：{loc}"));
                }
                let _ = write!(
                    cards_html,
                    "<div style=\"color:var(--km-muted)\">{}</div>",
                    escape_html(&meta.join(" · "))
                );
            }
            if !can_reply {
                let _ = write!(
                    cards_html,
                    "<div style=\"color:var(--km-muted)\">{}</div>",
                    escape_html(disabled_reason)
                );
            }
            cards_html.push_str("</div>");
        }

        if !card.show_raw_source && blocked_images > 0 && ctx.show_remote_banner {
            let _ = write!(
                cards_html,
                "<div class=\"km-banner km-banner-accent\"><span>已拦截 {blocked_images} 张远程图片以保护隐私</span><div class=\"km-btn-group\">\
                <button type=\"button\" class=\"km-btn\" data-action=\"allow-remote\" data-msg-id=\"{}\">显示本次图片</button>\
                </div></div>",
                tm.id
            );
        }

        cards_html.push_str(&body_html_block);

        if ctx.card_attachments && !tm.attachments.is_empty() {
            cards_html.push_str("<div class=\"km-atts\">");
            for att in &tm.attachments {
                let size_text = config::format_bytes(att.size_bytes as u64);
                let size_label = if att.downloaded {
                    size_text
                } else {
                    format!("约 {size_text} · 未下载")
                };
                let tip = if att.downloaded {
                    "保存附件"
                } else {
                    "下载并保存附件"
                };
                let _ = write!(
                    cards_html,
                    "<div class=\"km-att-chip\"><span class=\"km-att-name\" title=\"{}\">{}</span><span class=\"km-att-size\">{}</span><button type=\"button\" class=\"km-btn ghost\" title=\"{tip}\" data-action=\"save-att\" data-att-id=\"{}\">保存</button></div>",
                    escape_html(&att.filename),
                    escape_html(&att.filename),
                    escape_html(&size_label),
                    att.id
                );
            }
            if tm.attachments.len() >= 2 {
                let _ = write!(
                    cards_html,
                    "<button type=\"button\" class=\"km-btn\" data-action=\"save-all-atts\" data-msg-id=\"{}\">保存全部附件</button>",
                    tm.id
                );
            }
            cards_html.push_str("</div>");
        }

        cards_html.push_str("</div></section>");
    }

    let (anchor_id, anchor_offset) = ctx.initial_anchor.unwrap_or((ctx.detail.id, 0));
    let css = container_css(ctx);
    let doc = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><style>{css}</style></head><body data-initial-anchor-id=\"{anchor_id}\" data-initial-anchor-offset=\"{anchor_offset}\">{cards_html}</body></html>"
    );
    (doc.into_bytes(), any_remote_allowed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kitemail_mail_core::AttachmentMeta;

    fn sample_thread_msg(id: u32, html: Option<&str>, text: &str) -> ThreadMessage {
        ThreadMessage {
            id,
            rfc_message_id: format!("<m{id}@example.com>"),
            subject: "Re: Test Thread".to_string(),
            sender: "Alice <alice@example.com>".to_string(),
            recipients: "bob@example.com".to_string(),
            cc: String::new(),
            date_ts: 1_700_000_000,
            date_display: "10:00".to_string(),
            body_text: text.to_string(),
            body_html: html.map(str::to_string),
            body_loaded: true,
            unread: false,
            flagged: id == 1,
            attachments: Vec::new(),
            uid: id,
            folder_path: "INBOX".to_string(),
            receipt: None,
            receipt_answer: None,
            pgp_status: None,
            invite: None,
        }
    }

    fn sample_detail(msgs: Vec<ThreadMessage>) -> MessageDetail {
        MessageDetail {
            id: 2,
            account_id: 1,
            folder_id: 1,
            folder_path: "INBOX".to_string(),
            uid: 2,
            rfc_message_id: "<m2@example.com>".to_string(),
            sender: "Bob <bob@example.com>".to_string(),
            recipients: "alice@example.com".to_string(),
            cc: String::new(),
            subject: "Re: Test Thread".to_string(),
            date_ts: 1_700_000_100,
            date_display: "10:05".to_string(),
            body_text: "Latest".to_string(),
            body_html: Some("<p>Latest</p>".to_string()),
            flagged: false,
            attachments: Vec::new(),
            thread_messages: msgs,
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            sender_check: None,
            pgp_status: None,
            invite: None,
            receipt: None,
            receipt_answer: None,
        }
    }

    #[test]
    fn collapsed_cards_defer_srcdoc_and_expanded_cards_use_srcdoc() {
        let msgs = vec![
            sample_thread_msg(1, Some("<p>Older hidden body</p>"), "Older"),
            sample_thread_msg(2, Some("<p>Newest body</p>"), "Newest"),
        ];
        let detail = sample_detail(msgs.clone());
        let palette = crate::theme::palette_for("system", false);
        let inputs = vec![
            ThreadCardRenderInput {
                message: &msgs[0],
                is_current: false,
                is_collapsed: true,
                show_raw_source: false,
                block_remote: true,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: false,
            },
            ThreadCardRenderInput {
                message: &msgs[1],
                is_current: true,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: true,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: false,
            },
        ];
        let ctx = ThreadDocContext {
            detail: &detail,
            cards: &inputs,
            palette: &palette,
            app_dark_mode: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            date_style: "relative",
            clock_style: "24h",
            show_remote_banner: true,
            always_show_recipients: false,
            card_attachments: true,
            demo_mode: false,
            initial_anchor: None,
            translation_engine: None,
        };
        let (bytes, any_remote) = build_thread_document(&ctx);
        let html = String::from_utf8(bytes).unwrap();
        assert!(!any_remote);
        assert!(html.contains(
            "<template class=\"km-frame-template\"><iframe class=\"km-frame\" data-msg-id=\"1\""
        ));
        assert!(html.contains("</iframe></template></div>"));
        assert!(!html.contains(
            "<template class=\"km-frame-template\"><iframe class=\"km-frame\" data-msg-id=\"2\""
        ));
        assert!(html.contains("data-msg-id=\"1\" sandbox=\"allow-same-origin\" style=\"height:160px\" data-km-srcdoc=\""));
        assert!(html.contains(
            "data-msg-id=\"2\" sandbox=\"allow-same-origin\" style=\"height:160px\" srcdoc=\""
        ));
    }

    #[test]
    fn mixed_remote_image_permissions_isolate_blocked_card_with_meta_csp_and_stripping() {
        let msgs = vec![
            sample_thread_msg(
                1,
                Some("<p>Allowed <img src=\"https://trusted.example/a.png\"></p>"),
                "Allowed",
            ),
            sample_thread_msg(
                2,
                Some("<p>Blocked <img src=\"https://tracker.example/pixel.png\"></p>"),
                "Blocked",
            ),
        ];
        let detail = sample_detail(msgs.clone());
        let palette = crate::theme::palette_for("system", false);
        let inputs = vec![
            ThreadCardRenderInput {
                message: &msgs[0],
                is_current: false,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: false,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: false,
            },
            ThreadCardRenderInput {
                message: &msgs[1],
                is_current: true,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: true,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: false,
            },
        ];
        let ctx = ThreadDocContext {
            detail: &detail,
            cards: &inputs,
            palette: &palette,
            app_dark_mode: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            date_style: "relative",
            clock_style: "24h",
            show_remote_banner: true,
            always_show_recipients: false,
            card_attachments: true,
            demo_mode: false,
            initial_anchor: Some((2, 40)),
            translation_engine: None,
        };
        let (bytes, any_remote) = build_thread_document(&ctx);
        let html = String::from_utf8(bytes).unwrap();
        assert!(any_remote);
        assert!(html.contains("https://trusted.example/a.png"));
        assert!(!html.contains("https://tracker.example/pixel.png"));
        assert!(html.contains("img-src data: http: https:;"));
        assert!(html.contains("img-src data:;"));
        assert!(html.contains("已拦截 1 张远程图片以保护隐私"));
        assert!(html.contains("data-initial-anchor-id=\"2\" data-initial-anchor-offset=\"40\""));
    }

    #[test]
    fn raw_source_unloaded_body_and_xss_escaping_are_handled_safely() {
        let mut msg1 = sample_thread_msg(1, Some("<script>alert(1)</script><p>Hi</p>"), "Plain");
        msg1.sender = "<img src=x onerror=alert(1)> <evil@example.com>".to_string();
        msg1.attachments.push(AttachmentMeta {
            id: 77,
            filename: "\"><script>x</script>.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            size_bytes: 2048,
            downloaded: false,
        });
        let mut msg2 = sample_thread_msg(2, Some("<p>Unread body</p>"), "");
        msg2.body_loaded = false;
        let msgs = vec![msg1, msg2];
        let mut detail = sample_detail(msgs.clone());
        detail.subject = "<script>subj</script>".to_string();
        let palette = crate::theme::palette_for("system", false);
        let inputs = vec![
            ThreadCardRenderInput {
                message: &msgs[0],
                is_current: false,
                is_collapsed: false,
                show_raw_source: true,
                block_remote: false,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: false,
            },
            ThreadCardRenderInput {
                message: &msgs[1],
                is_current: true,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: false,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: false,
            },
        ];
        let ctx = ThreadDocContext {
            detail: &detail,
            cards: &inputs,
            palette: &palette,
            app_dark_mode: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            date_style: "relative",
            clock_style: "24h",
            show_remote_banner: true,
            always_show_recipients: false,
            card_attachments: true,
            demo_mode: false,
            initial_anchor: None,
            translation_engine: None,
        };
        let (bytes, any_remote) = build_thread_document(&ctx);
        let html = String::from_utf8(bytes).unwrap();
        assert!(!any_remote);
        assert!(!html.contains("<script>"));
        assert!(html.contains("<pre class=\"km-raw\">"));
        assert!(html.contains("data-action=\"load-body\" data-msg-id=\"2\""));
        assert!(html.contains("data-action=\"save-att\" data-att-id=\"77\""));
    }

    #[test]
    fn build_card_frame_html_preserves_styles_and_tables_when_blocking_remote_images() {
        let raw_html = concat!(
            "<html><head><style>.mail-wrap { background: #fafafa; } table { width: 100%; }</style></head>",
            "<body><table class=\"mail-wrap\"><tr><td>",
            "<img src=\"https://tracker.example/open.png\">",
            "<img src=\"data:image/png;base64,AAA\">",
            "<p>排版正文</p>",
            "</td></tr></table></body></html>"
        );
        let msg = sample_thread_msg(1, Some(raw_html), "排版正文");
        let detail = sample_detail(vec![msg.clone()]);
        let inputs = vec![ThreadCardRenderInput {
            message: &msg,
            is_current: true,
            is_collapsed: false,
            show_raw_source: false,
            block_remote: true,
            card_dark: false,
            card_pending: false,
            eml_exporting: false,
            spoof: SpoofWarning::unverified(),
            unsubscribe_url: None,
            receipt_card: ReceiptCardState::default(),
            translation: None,
            encrypted: false,
        }];
        let palette = crate::theme::palette_for("system", false);
        let ctx = ThreadDocContext {
            detail: &detail,
            cards: &inputs,
            palette: &palette,
            app_dark_mode: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            date_style: "relative",
            clock_style: "24h",
            show_remote_banner: true,
            always_show_recipients: false,
            card_attachments: true,
            demo_mode: false,
            initial_anchor: None,
            translation_engine: None,
        };
        let (bytes, any_remote) = build_thread_document(&ctx);
        let doc = String::from_utf8(bytes).unwrap();
        assert!(!any_remote);
        assert!(doc.contains("img-src data:;"));
        assert!(doc.contains("已拦截 1 张远程图片以保护隐私"));
        assert!(doc.contains(".mail-wrap { background: #fafafa; }"));
        assert!(doc.contains("&lt;table class=&quot;mail-wrap&quot;&gt;"));
        assert!(doc.contains("data:image/png;base64,AAA"));
        assert!(!doc.contains("tracker.example/open.png"));
    }
    fn render_receipt_card(card: ReceiptCardState, collapsed: bool) -> String {
        let msgs = vec![sample_thread_msg(1, Some("<p>正文</p>"), "带请求")];
        let detail = sample_detail(msgs.clone());
        let palette = crate::theme::palette_for("system", false);
        let inputs = vec![ThreadCardRenderInput {
            message: &msgs[0],
            is_current: true,
            is_collapsed: collapsed,
            show_raw_source: false,
            block_remote: true,
            card_dark: false,
            card_pending: false,
            eml_exporting: false,
            spoof: SpoofWarning::unverified(),
            unsubscribe_url: None,
            receipt_card: card,
            translation: None,
            encrypted: false,
        }];
        let ctx = ThreadDocContext {
            detail: &detail,
            cards: &inputs,
            palette: &palette,
            app_dark_mode: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            date_style: "relative",
            clock_style: "24h",
            show_remote_banner: true,
            always_show_recipients: false,
            card_attachments: true,
            demo_mode: false,
            initial_anchor: None,
            translation_engine: None,
        };
        let (bytes, _) = build_thread_document(&ctx);
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn receipt_banner_follows_the_shared_receipt_state() {
        // ask：显示「发送回执 / 不发送」，并把决定回传宿主。
        let doc = render_receipt_card(
            ReceiptCardState {
                ask: true,
                retry: false,
            },
            false,
        );
        assert!(doc.contains("data-action=\"mdn\" data-decision=\"send\""));
        assert!(doc.contains(">发送回执</button>"));
        assert!(doc.contains(">不发送</button>"));

        // retry：上次没送达，文案改成重试。
        let doc = render_receipt_card(
            ReceiptCardState {
                ask: false,
                retry: true,
            },
            false,
        );
        assert!(doc.contains("已读回执尚未送达（可重试）"));
        assert!(doc.contains(">重试发送</button>"));

        // 无请求 / 已处理（suppress）：完全没有卡片。
        let doc = render_receipt_card(ReceiptCardState::default(), false);
        assert!(!doc.contains("data-action=\"mdn\""));

        // 折叠卡片不显示徽标，与原生阅读器一致。
        let doc = render_receipt_card(
            ReceiptCardState {
                ask: true,
                retry: false,
            },
            true,
        );
        assert!(!doc.contains("data-action=\"mdn\""));
    }

    #[test]
    fn spoof_banner_follows_the_shared_display_model() {
        // 未核验：没有横幅也没有徽标。
        let doc = render_spoof_card(SpoofWarning::unverified());
        assert!(!doc.contains("发件人仿冒警告"));
        assert!(!doc.contains("km-badge\" style=\"color:"));
        let suspicious = kitemail_mail_core::verify::SenderCheck {
            trust: SenderTrust::Suspicious,
            summary: "回复地址域名不同".to_string(),
            findings: Vec::new(),
            from_domain: String::new(),
            dkim_domain: None,
            authority: None,
            lookalike_warning: None,
        };
        let doc = render_spoof_card(SpoofWarning::unverified());
        assert!(!doc.contains("发件人仿冒警告"));
        assert!(!doc.contains("km-badge\" style=\"color:"));
        let doc = render_spoof_card(kitemail_mail_core::verify::spoof_warning(&suspicious, true));
        assert!(doc.contains("发件人仿冒警告：可疑"));
        assert!(doc.contains(">可疑</span>"));
        // 开关关闭：Suspicious 不显示横幅（徽标仍提示）。
        let doc = render_spoof_card(kitemail_mail_core::verify::spoof_warning(
            &suspicious,
            false,
        ));
        assert!(!doc.contains("发件人仿冒警告"));
        assert!(doc.contains(">可疑</span>"));
        // Fail：恒显横幅，徽标为「认证失败」。
        let failing = kitemail_mail_core::verify::SenderCheck {
            trust: SenderTrust::Fail,
            summary: "可信邮件服务商的认证结论为失败".to_string(),
            findings: Vec::new(),
            from_domain: String::new(),
            dkim_domain: None,
            authority: None,
            lookalike_warning: None,
        };
        let doc = render_spoof_card(kitemail_mail_core::verify::spoof_warning(&failing, false));
        assert!(doc.contains("发件人仿冒警告：认证失败"));
        assert!(doc.contains(">认证失败</span>"));
        assert!(doc.contains("km-banner-danger"));
    }

    fn render_spoof_card(spoof: SpoofWarning) -> String {
        let msgs = vec![sample_thread_msg(1, Some("<p>正文</p>"), "带仿冒状态")];
        let detail = sample_detail(msgs.clone());
        let palette = crate::theme::palette_for("system", false);
        let inputs = vec![ThreadCardRenderInput {
            message: &msgs[0],
            is_current: true,
            is_collapsed: false,
            show_raw_source: false,
            block_remote: true,
            card_dark: false,
            card_pending: false,
            eml_exporting: false,
            spoof,
            unsubscribe_url: None,
            receipt_card: ReceiptCardState::default(),
            translation: None,
            encrypted: false,
        }];
        let ctx = ThreadDocContext {
            detail: &detail,
            cards: &inputs,
            palette: &palette,
            app_dark_mode: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            date_style: "relative",
            clock_style: "24h",
            show_remote_banner: true,
            always_show_recipients: false,
            card_attachments: true,
            demo_mode: false,
            initial_anchor: None,
            translation_engine: None,
        };
        let (bytes, _) = build_thread_document(&ctx);
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn csp_meta_and_style_always_inject_at_top_and_ignore_fake_head_in_body() {
        let malicious =
            "<!-- <head> --><p>Hello <!-- <head> --></p><img src=\"https://evil.example/x.png\">";
        let (doc, blocked) = build_card_frame_html("Hello", Some(malicious), true, false, 100);
        assert_eq!(blocked, 1);
        let csp_pos = doc
            .find("<meta http-equiv=\"Content-Security-Policy\"")
            .expect("csp meta present");
        let body_pos = doc.find("<p>Hello").expect("body present");
        assert!(csp_pos < body_pos, "CSP must appear before body content");

        // 未闭合注释不能吞掉 CSP。
        let unclosed = "<!--<head><p>hi</p>";
        let (doc_unclosed, _) = build_card_frame_html("hi", Some(unclosed), true, false, 100);
        let csp_pos = doc_unclosed
            .find("<meta http-equiv=\"Content-Security-Policy\"")
            .unwrap();
        let comment_pos = doc_unclosed.find("<!--<head>").unwrap();
        assert!(csp_pos < comment_pos);

        // 开头合法 <!doctype html> 保留在 CSP 之前，内部假 <head> 被忽略。
        let with_doctype = "<!doctype html>\n<!-- top comment -->\n<p><!-- <head> -->Body</p>";
        let (doc_dt, _) = build_card_frame_html("Body", Some(with_doctype), true, false, 100);
        let dt_pos = doc_dt.find("<!doctype html>").unwrap();
        let csp_pos = doc_dt
            .find("<meta http-equiv=\"Content-Security-Policy\"")
            .unwrap();
        let p_pos = doc_dt.find("<p><!-- <head> -->").unwrap();
        assert!(dt_pos < csp_pos && csp_pos < p_pos);
    }

    #[test]
    fn strip_link_tags_removes_link_elements_and_preserves_other_markup() {
        let raw = concat!(
            "<head>",
            "<link rel=\"stylesheet\" href=\"https://evil.example/a.css\">",
            "<LINK rel='dns-prefetch' title='a>b' href='//tracker.example' />",
            "<style>/* <link rel=\"stylesheet\"> */ p { color: #111; }</style>",
            "<!-- <link rel=\"icon\" href=\"https://evil.example/fav.ico\"> -->",
            "</head>",
            "<body><linker>keep</linker><p>ok</p></link></body>"
        );
        let cleaned = strip_link_tags(raw);
        assert!(!cleaned.contains("evil.example/a.css"));
        assert!(!cleaned.contains("tracker.example"));
        assert!(!cleaned.contains("</link>"));
        assert!(cleaned.contains("/* <link rel=\"stylesheet\"> */"));
        assert!(
            cleaned.contains("<!-- <link rel=\"icon\" href=\"https://evil.example/fav.ico\"> -->")
        );
        assert!(cleaned.contains("<linker>keep</linker>"));
        assert!(cleaned.contains("<p>ok</p>"));

        for block_remote in [true, false] {
            let (frame_doc, _) = build_card_frame_html(
                "ok",
                Some("<link rel=\"stylesheet\" href=\"https://evil.example/x.css\"><p>Hi</p>"),
                block_remote,
                false,
                100,
            );
            assert!(!frame_doc.contains("<link"));
            assert!(frame_doc.contains("<p>Hi</p>"));
        }
    }

    #[test]
    fn bridge_scripts_enforce_height_cap_and_dom_clobbering_guards() {
        let thread_js = concat!(
            include_str!("reader_bridge_common.js"),
            "\n",
            include_str!("reader_thread.js")
        );
        let scroll_js = concat!(
            include_str!("reader_bridge_common.js"),
            "\n",
            include_str!("thread_scroll.js")
        );
        assert!(thread_js.contains("MAX_FRAME_HEIGHT = 65536"));
        assert!(thread_js.contains("overflow-y"));
        for js in [&thread_js, &scroll_js] {
            assert!(js.contains("Document.prototype"));
            assert!(js.contains("Node.prototype"));
            assert!(js.contains("Element.prototype"));
            assert!(js.contains("docQuerySelector.call(doc"));
            assert!(js.contains("docCreateElement.call(doc"));
            assert!(js.contains("elClosest.call("));
            assert!(js.contains("bindFrameContextMenu(frame, doc)"));
            assert!(js.contains("contextmenu"));
            assert!(js.contains("copy-selection:"));
        }
    }

    #[test]
    fn thread_card_translation_replaces_body_in_place_and_marks_menu() {
        use crate::ui::translate::TranslateRunState;
        use kitemail_mail_core::translate::TranslatedMessage;

        let msgs = vec![
            sample_thread_msg(1, Some("<p>Hello friend</p>"), "Hello friend"),
            sample_thread_msg(2, Some("<p>See you tomorrow</p>"), "See you tomorrow"),
        ];
        let detail = sample_detail(msgs.clone());
        let palette = crate::theme::palette_for("system", false);
        let tr_state = ReaderTranslationState {
            msg_id: 2,
            generation: 3,
            run: TranslateRunState::Done(TranslatedMessage {
                html: Some("<p>明天见</p>".into()),
                plain_text: "明天见".into(),
                subject: Some("回复：测试会话".into()),
                detected_source: Some("en".into()),
                engine: EngineKind::OpenAiCompat,
                engine_display: "OpenAI 兼容 (deepseek-chat)".into(),
                target: "zh-Hans".into(),
            }),
            show_translation: true,
        };
        let inputs = vec![
            ThreadCardRenderInput {
                message: &msgs[0],
                is_current: false,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: true,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: false,
            },
            ThreadCardRenderInput {
                message: &msgs[1],
                is_current: true,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: true,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: Some(&tr_state),
                encrypted: false,
            },
        ];
        let ctx = ThreadDocContext {
            detail: &detail,
            cards: &inputs,
            palette: &palette,
            app_dark_mode: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            date_style: "relative",
            clock_style: "24h",
            show_remote_banner: true,
            always_show_recipients: false,
            card_attachments: true,
            demo_mode: false,
            initial_anchor: None,
            translation_engine: Some(EngineKind::OpenAiCompat),
        };
        let (bytes, _) = build_thread_document(&ctx);
        let html = String::from_utf8(bytes).unwrap();
        assert!(html.contains("data-tr-menu=\"translate\""));
        assert!(html.contains("data-tr-menu=\"show-original\""));
        let pan_start = html.rfind("<div class=\"km-pan\"").unwrap();
        let card2_body = &html[pan_start..];
        assert!(card2_body.contains("明天见"));
        assert!(!card2_body.contains("See you tomorrow"));
    }

    #[test]
    fn pgp_status_banner_distinguishes_accent_and_danger_across_cards() {
        use kitemail_mail_core::pgp::{PgpInboundStatus, PgpSignatureState};

        let msgs = vec![
            sample_thread_msg(1, Some("<p>Encrypted card</p>"), "Encrypted"),
            sample_thread_msg(2, Some("<p>Detail card</p>"), "Detail"),
        ];
        let mut detail = sample_detail(msgs.clone());
        let palette = crate::theme::palette_for("system", false);

        // 1. 正常状态 -> km-banner-accent；非 current 加密卡片 -> km-banner-danger
        detail.pgp_status = Some(PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Valid,
            summary: "已解密 · 签名有效".to_string(),
            ok: true,
            error_kind: None,
        });
        let inputs = vec![
            ThreadCardRenderInput {
                message: &msgs[0],
                is_current: false,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: true,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: true,
            },
            ThreadCardRenderInput {
                message: &msgs[1],
                is_current: false,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: true,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: true,
            },
        ];
        let render_with_detail = |d: &MessageDetail| -> String {
            let ctx = ThreadDocContext {
                detail: d,
                cards: &inputs,
                palette: &palette,
                app_dark_mode: false,
                zoom_percent: 100,
                ui_text_scale_percent: 100,
                date_style: "relative",
                clock_style: "24h",
                show_remote_banner: true,
                always_show_recipients: false,
                card_attachments: true,
                demo_mode: false,
                initial_anchor: None,
                translation_engine: None,
            };
            let (bytes, _) = build_thread_document(&ctx);
            String::from_utf8(bytes).unwrap()
        };
        let html = render_with_detail(&detail);
        assert!(html.contains(
            "<div class=\"km-banner km-banner-accent\"><span>🔐 已解密 · 签名有效</span></div>"
        ));
        assert!(html.contains("<div class=\"km-banner km-banner-danger\"><span>🔐 检测到 OpenPGP 加密内容（切换至此邮件查看解密/验签状态）</span></div>"));

        // 2. 即使已解密（ok == true），若 signature == Invalid 也必须用 km-banner-danger
        detail.pgp_status = Some(PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Invalid,
            summary: "已解密 · 签名无效（内容可能被篡改）".to_string(),
            ok: true,
            error_kind: None,
        });
        let html_invalid = render_with_detail(&detail);
        assert!(html_invalid.contains("<div class=\"km-banner km-banner-danger\"><span>🔐 已解密 · 签名无效（内容可能被篡改）</span></div>"));

        // 3. !ok（解密失败 / 缺少密钥）也必须用 km-banner-danger 且提供重试按钮
        detail.pgp_status = Some(PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Unknown,
            summary: "OpenPGP 内容未能处理：解密失败".to_string(),
            ok: false,
            error_kind: None,
        });
        let html_fail = render_with_detail(&detail);
        assert!(html_fail.contains("<div class=\"km-banner km-banner-danger\"><span>🔐 OpenPGP 内容未能处理：解密失败</span><div class=\"km-btn-group\"><button type=\"button\" class=\"km-btn ghost\" data-action=\"pgp-retry\" data-msg-id=\"2\">重新解密 / 验签</button></div></div>"));

        // 4. 非锚点卡片自带 tm.pgp_status（例如此前已解密为明文）时仍展示状态横幅且不渲染翻译按钮
        let mut msgs_with_tm_pgp = vec![
            sample_thread_msg(1, Some("<p>Decrypted card body</p>"), "Decrypted card body"),
            sample_thread_msg(2, Some("<p>Detail card</p>"), "Detail"),
        ];
        msgs_with_tm_pgp[0].pgp_status = Some(PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Valid,
            summary: "已解密 · 签名有效".to_string(),
            ok: true,
            error_kind: None,
        });
        let mut detail_tm = sample_detail(msgs_with_tm_pgp.clone());
        detail_tm.pgp_status = None;
        let inputs_tm = vec![
            ThreadCardRenderInput {
                message: &msgs_with_tm_pgp[0],
                is_current: false,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: true,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: true,
            },
            ThreadCardRenderInput {
                message: &msgs_with_tm_pgp[1],
                is_current: true,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: true,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: false,
            },
        ];
        let ctx_tm = ThreadDocContext {
            detail: &detail_tm,
            cards: &inputs_tm,
            palette: &palette,
            app_dark_mode: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            date_style: "relative",
            clock_style: "24h",
            show_remote_banner: true,
            always_show_recipients: false,
            card_attachments: true,
            demo_mode: false,
            initial_anchor: None,
            translation_engine: None,
        };
        let (bytes_tm, _) = build_thread_document(&ctx_tm);
        let html_tm = String::from_utf8(bytes_tm).unwrap();
        assert!(html_tm.contains(
            "<div class=\"km-banner km-banner-accent\"><span>🔐 已解密 · 签名有效</span></div>"
        ));
    }

    #[test]
    fn thread_cards_render_recipients_toggle_and_quick_reply_button() {
        let palette = crate::theme::palette_for("system", false);
        let mut msg = sample_thread_msg(42, Some("<p>Body</p>"), "Body");
        msg.recipients = "Bob <bob@example.com>".to_string();
        msg.cc = "Carol <carol@example.com>".to_string();
        let detail = sample_detail(vec![msg.clone()]);
        let input = ThreadCardRenderInput {
            message: &msg,
            is_current: true,
            is_collapsed: false,
            show_raw_source: false,
            block_remote: true,
            card_dark: false,
            card_pending: false,
            eml_exporting: false,
            spoof: SpoofWarning::unverified(),
            unsubscribe_url: None,
            receipt_card: ReceiptCardState::default(),
            translation: None,
            encrypted: false,
        };
        let mut ctx = ThreadDocContext {
            detail: &detail,
            cards: &[input],
            palette: &palette,
            app_dark_mode: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            date_style: "relative",
            clock_style: "24h",
            show_remote_banner: true,
            always_show_recipients: false,
            card_attachments: true,
            demo_mode: false,
            initial_anchor: None,
            translation_engine: None,
        };

        let (bytes_collapsed_rcpts, _) = build_thread_document(&ctx);
        let html_collapsed_rcpts = String::from_utf8(bytes_collapsed_rcpts).unwrap();
        assert!(html_collapsed_rcpts.contains("data-rcpts-toggle=\"1\""));
        assert!(html_collapsed_rcpts.contains("查看收件人"));
        assert!(html_collapsed_rcpts.contains("<div class=\"km-rcpts\" hidden>"));
        assert!(html_collapsed_rcpts.contains("data-action=\"reply\" data-msg-id=\"42\""));

        ctx.always_show_recipients = true;
        let (bytes_always_rcpts, _) = build_thread_document(&ctx);
        let html_always_rcpts = String::from_utf8(bytes_always_rcpts).unwrap();
        assert!(!html_always_rcpts.contains("data-rcpts-toggle=\"1\""));
        assert!(html_always_rcpts.contains("<div class=\"km-rcpts\"><div>收件人："));
    }

    #[test]
    fn ics_banner_enables_for_structured_invite_and_disables_for_unparsed_attachment() {
        use kitemail_mail_core::invite::{Invite, InvitePerson};

        let palette = crate::theme::palette_for("system", false);
        let structured_invite = Invite {
            method: "REQUEST".to_string(),
            uid: "evt-1@example.com".to_string(),
            sequence: 0,
            summary: "周例会".to_string(),
            location: "会议室 A".to_string(),
            start: 1_700_000_000,
            end: 1_700_003_600,
            all_day: false,
            recurrence_id: String::new(),
            repeats: String::new(),
            organizer: Some(InvitePerson {
                name: "Alice".to_string(),
                email: "alice@example.com".to_string(),
                status: String::new(),
                rsvp: false,
                resource: false,
            }),
            attendees: Vec::new(),
            cancelled: false,
            ics: String::new(),
        };

        let mut msg_ok = sample_thread_msg(1, Some("<p>See attached invite</p>"), "See attached");
        msg_ok.invite = Some(structured_invite.clone());

        let mut msg_unparsed =
            sample_thread_msg(2, Some("<p>Broken attachment</p>"), "Broken attachment");
        msg_unparsed.attachments.push(AttachmentMeta {
            id: 99,
            filename: "invite.ics".to_string(),
            mime_type: "text/calendar".to_string(),
            size_bytes: 512,
            downloaded: false,
        });

        let mut msg_no_org = sample_thread_msg(3, Some("<p>No organizer</p>"), "No organizer");
        msg_no_org.invite = Some(Invite {
            summary: "无组织者日程".to_string(),
            organizer: None,
            ..structured_invite
        });

        let msgs = vec![msg_ok, msg_unparsed, msg_no_org];
        let detail = sample_detail(msgs.clone());
        let inputs: Vec<ThreadCardRenderInput<'_>> = msgs
            .iter()
            .map(|m| ThreadCardRenderInput {
                message: m,
                is_current: m.id == 1,
                is_collapsed: false,
                show_raw_source: false,
                block_remote: true,
                card_dark: false,
                card_pending: false,
                eml_exporting: false,
                spoof: SpoofWarning::unverified(),
                unsubscribe_url: None,
                receipt_card: ReceiptCardState::default(),
                translation: None,
                encrypted: false,
            })
            .collect();
        let ctx = ThreadDocContext {
            detail: &detail,
            cards: &inputs,
            palette: &palette,
            app_dark_mode: false,
            zoom_percent: 100,
            ui_text_scale_percent: 100,
            date_style: "relative",
            clock_style: "24h",
            show_remote_banner: true,
            always_show_recipients: false,
            card_attachments: true,
            demo_mode: false,
            initial_anchor: None,
            translation_engine: None,
        };
        let (bytes, _) = build_thread_document(&ctx);
        let html = String::from_utf8(bytes).unwrap();

        // 卡片 1：纯 .ics 附件（tm.invite = Some(...)）启用 RSVP 按钮并展示元信息
        assert!(html.contains("<strong>周例会</strong>"));
        assert!(html.contains("组织者：Alice &lt;alice@example.com&gt; · 地点：会议室 A"));
        assert!(html.contains(
            "<button type=\"button\" class=\"km-btn\" data-action=\"ics\" data-status=\"ACCEPTED\" data-msg-id=\"1\">接受</button>"
        ));
        assert!(html.contains(
            "<button type=\"button\" class=\"km-btn\" data-action=\"ics\" data-status=\"TENTATIVE\" data-msg-id=\"1\">暂定</button>"
        ));
        assert!(html.contains(
            "<button type=\"button\" class=\"km-btn\" data-action=\"ics\" data-status=\"DECLINED\" data-msg-id=\"1\">拒绝</button>"
        ));

        // 卡片 2：无法解析 / 未下载 .ics 附件禁用按钮并展示提示
        assert!(html.contains(" disabled title=\"暂无法在线回复此附件，请保存 .ics 后在日历应用中处理\" data-action=\"ics\" data-status=\"ACCEPTED\" data-msg-id=\"2\""));
        assert!(html.contains(
            "<div style=\"color:var(--km-muted)\">暂无法在线回复此附件，请保存 .ics 后在日历应用中处理</div>"
        ));

        // 卡片 3：缺少组织者邮箱禁用按钮并展示对应提示
        assert!(html.contains("<strong>无组织者日程</strong>"));
        assert!(html.contains(" disabled title=\"此日程邀请缺少组织者邮箱，无法直接发送回复\" data-action=\"ics\" data-status=\"ACCEPTED\" data-msg-id=\"3\""));
        assert!(html.contains(
            "<div style=\"color:var(--km-muted)\">此日程邀请缺少组织者邮箱，无法直接发送回复</div>"
        ));
    }

    #[test]
    fn thread_doc_uses_unified_windows_fonts_and_scaled_ui_css_vars() {
        let palette = crate::theme::palette_for("system", false);
        let msg = sample_thread_msg(7, Some("<p>Font test</p>"), "Font test");
        let detail = sample_detail(vec![msg.clone()]);
        let input = ThreadCardRenderInput {
            message: &msg,
            is_current: true,
            is_collapsed: false,
            show_raw_source: false,
            block_remote: true,
            card_dark: false,
            card_pending: false,
            eml_exporting: false,
            spoof: SpoofWarning::unverified(),
            unsubscribe_url: None,
            receipt_card: ReceiptCardState::default(),
            translation: None,
            encrypted: false,
        };
        let inputs = [input];
        let render = |scale: u32| -> String {
            let ctx = ThreadDocContext {
                detail: &detail,
                cards: &inputs,
                palette: &palette,
                app_dark_mode: false,
                zoom_percent: 100,
                ui_text_scale_percent: scale,
                date_style: "relative",
                clock_style: "24h",
                show_remote_banner: true,
                always_show_recipients: false,
                card_attachments: true,
                demo_mode: false,
                initial_anchor: None,
                translation_engine: None,
            };
            String::from_utf8(build_thread_document(&ctx).0).unwrap()
        };

        let html_100 = render(100);
        assert!(html_100.contains("--km-ui-xs:11.00px;"));
        assert!(html_100.contains("--km-ui-small:12.00px;"));
        assert!(html_100.contains("--km-ui-menu:13.00px;"));
        assert!(html_100.contains(&format!("--km-font-sans:{WEBVIEW_SANS_FONT};")));
        assert!(html_100.contains("font:14.00px/1.5 var(--km-font-sans);"));
        assert!(html_100.contains(&format!("font-family:{WEBVIEW_MONO_FONT};")));
        assert!(html_100.contains("font-size:var(--km-ui-xs,11px);"));

        let html_150 = render(150);
        assert!(html_150.contains("--km-ui-xs:16.50px;"));
        assert!(html_150.contains("--km-ui-small:18.00px;"));
        assert!(html_150.contains("--km-ui-menu:19.50px;"));

        let (frame_doc, _) = build_card_frame_html("Hi", Some("<p>Hi</p>"), true, false, 100);
        assert!(frame_doc.contains(&format!("font:14px/1.6 {WEBVIEW_SANS_FONT}}}")));
    }
}
