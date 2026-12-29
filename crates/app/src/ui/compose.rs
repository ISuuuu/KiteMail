//! 写信 / 回复面板（方案文档第三节页面 3）：
//! - 顶部操作按钮（取消 / 存草稿 / 附件 / 发送）合并进 app.rs 的 48px 顶栏（B-8），
//!   本面板不再画第二层标题。
//! - 信头表单区（细底边框分隔、紧凑对齐）：发件人账号胶囊行 + 收件人行右侧
//!   「抄送 / 密送」小按钮，默认折叠，展开后显示 Cc / Bcc 输入行；主题输入行。
//! - 附件芯片条：圆角胶囊标签（📎 文件名 (大小 KB) ×，点击移除）。
//! - 正文编辑区：`TextareaState` 多行编辑器，`flex-1` 撑满剩余高度。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState, Textarea};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::text::TextView;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Selectable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, img, px, Anchor, Context, Entity, Focusable, FontWeight, Global, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ObjectFit, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledImage,
};

use crate::app::{
    format_inline_image_size, ComposeAddressField, ComposeInlineImage, ComposeMarkup,
    ComposeSendConfirmKind, HylkiApp, PopupOcclusionSource, RecipientPill,
};
use crate::i18n::{current_locale, tr, UiLocale};
use crate::theme;
use kitemail_mail_core::imap_client::sanitize_html_for_display;
use kitemail_mail_core::markup::ComposeFormat;

/// 按当前语言返回收件人字段标签。
fn address_field_label(field: ComposeAddressField) -> &'static str {
    let zh = field.label();
    match field {
        ComposeAddressField::To => tr(zh, "To"),
        ComposeAddressField::Cc => tr(zh, "Cc"),
        ComposeAddressField::Bcc => tr(zh, "Bcc"),
    }
}

/// 按当前语言返回写信正文格式标签。
fn compose_format_label(format: ComposeFormat) -> &'static str {
    match format {
        ComposeFormat::Rich => tr("富文本", "Rich Text"),
        ComposeFormat::Markdown => "Markdown",
        ComposeFormat::Html => tr("HTML 源码", "HTML Source"),
        ComposeFormat::Plain => tr("纯文本", "Plain Text"),
    }
}

/// 按当前语言返回格式化工具条按钮提示。
fn markup_hint(kind: ComposeMarkup) -> &'static str {
    let zh = kind.hint();
    match kind {
        ComposeMarkup::Heading => tr(zh, "Heading (## Heading)"),
        ComposeMarkup::Bold => tr(zh, "Bold (**text**)"),
        ComposeMarkup::Italic => tr(zh, "Italic (*text*)"),
        ComposeMarkup::Strike => tr(zh, "Strikethrough (~~text~~)"),
        ComposeMarkup::InlineCode => tr(zh, "Inline code (`code`)"),
        ComposeMarkup::BulletList => tr(zh, "Bulleted list (- item)"),
        ComposeMarkup::NumberedList => tr(zh, "Numbered list (1. item)"),
        ComposeMarkup::Quote => tr(zh, "Quote (> quote)"),
        ComposeMarkup::CodeBlock => tr(zh, "Code block (```)"),
        ComposeMarkup::HorizontalRule => tr(zh, "Horizontal rule (---)"),
        ComposeMarkup::Table => tr(zh, "Insert 2×2 table"),
        ComposeMarkup::Link => tr(zh, "Insert link ([text](https://))"),
        ComposeMarkup::InlineImage => tr(zh, "Insert inline image (PNG/JPEG/WebP/GIF)"),
    }
}

/// 信头行标签宽度。
const LABEL_WIDTH: f32 = 56.0;

/// CSV 邮件合并的单行预览/填充提示（与草稿自动保存时间解耦，按写信会话代际生效）。
#[derive(Clone, Debug)]
pub(crate) struct ComposeMailMergeNotice {
    pub(crate) session_generation: u64,
    pub(crate) message: SharedString,
}

impl Global for ComposeMailMergeNotice {}

/// 单行信头：左侧标签 + 无边框输入框（可选细底边框分隔，可选轻量提重）。
fn header_row(
    label: &'static str,
    input: &Entity<InputState>,
    p: &theme::HylkiPalette,
    show_border: bool,
    emphasize: bool,
) -> gpui_kit::Div {
    let border = p.border.opacity(0.55);
    let label_fg = if emphasize { p.text } else { p.text_muted };
    h_flex()
        .items_center()
        .gap_2()
        .min_h(px(34.0))
        .py_0p5()
        .when(show_border, |row| row.border_b_1().border_color(border))
        .child(
            div()
                .w(px(LABEL_WIDTH))
                .flex_shrink_0()
                .text_sm()
                .text_color(label_fg)
                .when(emphasize, |d| d.font_weight(FontWeight::MEDIUM))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .when(emphasize, |d| d.py_0p5())
                .child(
                    Input::new(input)
                        .appearance(false)
                        .bordered(false)
                        .when(emphasize, |inp| inp.font_weight(FontWeight::MEDIUM)),
                ),
        )
}

/// 收件人胶囊（对齐 Linux `src/ui/recipient_row.rs` 的 `.recipient-pill`）：
/// 点击主体把地址放回输入框继续编辑，`⇄` 移到下一个收件人字段，`×` 删除；
/// 非法地址渲染红色 `.invalid` 边框。
fn recipient_pill_view(
    field: ComposeAddressField,
    idx: usize,
    pill: &RecipientPill,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let (bg, fg, border, hover_bg) = if pill.valid {
        (p.accent_soft(), p.text, p.border, p.accent.opacity(0.24))
    } else {
        (
            p.danger.opacity(0.12),
            p.danger,
            p.danger,
            p.danger.opacity(0.24),
        )
    };
    let pill_id = field.index() * 1000 + idx;
    let label = pill.label.clone();
    h_flex()
        .id(("recipient-pill", pill_id))
        .items_center()
        .gap_1()
        .pl_2()
        .pr_1()
        .py_0p5()
        .rounded(px(9999.0))
        .border_1()
        .border_color(border)
        .bg(bg)
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                this.edit_recipient_pill(field, idx, window, cx);
            }),
        )
        .child(
            div()
                .text_xs()
                .text_color(fg)
                .max_w(px(220.0))
                .truncate()
                .child(SharedString::from(label)),
        )
        .child(
            div()
                .id(("recipient-pill-move", pill_id))
                .px_1()
                .rounded(px(4.0))
                .text_xs()
                .text_color(fg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.move_recipient_pill(field, idx, cx);
                        cx.stop_propagation();
                    }),
                )
                .child(SharedString::from("⇄")),
        )
        .child(
            div()
                .id(("recipient-pill-remove", pill_id))
                .px_1()
                .rounded(px(4.0))
                .text_xs()
                .text_color(fg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.remove_recipient_pill(field, idx, cx);
                        cx.stop_propagation();
                    }),
                )
                .child(SharedString::from("×")),
        )
        .into_any_element()
}

/// 收件人信头行：左侧标签 + 胶囊流 + 输入框（输入框承载「正在输入的这一段」）。
fn recipient_row(
    field: ComposeAddressField,
    app: &HylkiApp,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::Div {
    let pills: Vec<gpui_kit::AnyElement> = app
        .compose_pills(field)
        .iter()
        .enumerate()
        .map(|(idx, pill)| recipient_pill_view(field, idx, pill, p, cx))
        .collect();
    let input = app.compose_field_input(field);
    let border = p.border.opacity(0.55);
    let muted_fg = p.text_muted;
    h_flex()
        .items_center()
        .gap_2()
        .min_h(px(34.0))
        .py_0p5()
        .border_b_1()
        .border_color(border)
        .child(
            div()
                .w(px(LABEL_WIDTH))
                .flex_shrink_0()
                .text_sm()
                .text_color(muted_fg)
                .child(address_field_label(field)),
        )
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .flex_wrap()
                .items_center()
                .gap_1()
                .children(pills)
                .child(
                    div()
                        .flex_1()
                        .min_w(px(120.0))
                        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                            let mods = &event.keystroke.modifiers;
                            if mods.control || mods.alt || mods.platform || mods.shift {
                                return;
                            }
                            let handled = match event.keystroke.key.as_str() {
                                "down" => this.move_compose_autocomplete_selection(field, 1, cx),
                                "up" => this.move_compose_autocomplete_selection(field, -1, cx),
                                "tab" => {
                                    if let Some(contact) =
                                        this.selected_compose_autocomplete_contact(field, cx)
                                    {
                                        this.apply_contact_suggestion(field, &contact, window, cx);
                                        true
                                    } else {
                                        false
                                    }
                                }
                                "escape" => this.dismiss_compose_autocomplete(field, cx),
                                "backspace" => this.remove_last_recipient_pill_if_empty(field, cx),
                                _ => false,
                            };
                            if handled {
                                window.prevent_default();
                                cx.stop_propagation();
                            }
                        }))
                        .child(Input::new(&input).appearance(false).bordered(false)),
                ),
        )
}

const ATTACHMENT_WARN_THRESHOLD_BYTES: u64 = 20 * 1024 * 1024;

struct CachedAttachmentMeta {
    checked_at: std::time::Instant,
    bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttachmentMetaState {
    Loading,
    Available(u64),
    Unavailable,
}

fn attachment_meta_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, CachedAttachmentMeta>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, CachedAttachmentMeta>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn attachment_meta_inflight() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static INFLIGHT: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    INFLIGHT.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// 渲染路径仅读内存缓存；未命中或过期时在后台线程异步 `std::fs::metadata` 并触发重绘，
/// 区分「加载中」与「确实不可用」，避免新挂载附件首帧闪烁红字。
fn cached_attachment_meta(path: &str, cx: &mut Context<HylkiApp>) -> AttachmentMetaState {
    const TTL: std::time::Duration = std::time::Duration::from_secs(5);
    let now = std::time::Instant::now();
    let mut cached: Option<AttachmentMetaState> = None;
    let mut fresh = false;
    if let Ok(cache) = attachment_meta_cache().lock() {
        if let Some(entry) = cache.get(path) {
            cached = Some(match entry.bytes {
                Some(len) => AttachmentMetaState::Available(len),
                None => AttachmentMetaState::Unavailable,
            });
            fresh = now.duration_since(entry.checked_at) < TTL;
        }
    }
    if fresh {
        return cached.unwrap_or(AttachmentMetaState::Loading);
    }

    let should_spawn = attachment_meta_inflight()
        .lock()
        .map(|mut set| set.insert(path.to_string()))
        .unwrap_or(false);
    if should_spawn {
        let path_owned = path.to_string();
        cx.spawn(async move |this, cx| {
            let path_bg = path_owned.clone();
            let bytes = cx
                .background_executor()
                .spawn(async move {
                    std::fs::metadata(&path_bg)
                        .ok()
                        .filter(|m| m.is_file())
                        .map(|m| m.len())
                })
                .await;
            if let Ok(mut set) = attachment_meta_inflight().lock() {
                set.remove(&path_owned);
            }
            if let Ok(mut cache) = attachment_meta_cache().lock() {
                if cache.len() > 256 {
                    cache.clear();
                }
                cache.insert(
                    path_owned,
                    CachedAttachmentMeta {
                        checked_at: std::time::Instant::now(),
                        bytes,
                    },
                );
            }
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }
    cached.unwrap_or(AttachmentMetaState::Loading)
}

type InlineImageCacheMap = std::collections::HashMap<(u32, usize), std::sync::Arc<gpui_kit::Image>>;

fn inline_image_cache() -> &'static std::sync::Mutex<InlineImageCacheMap> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<InlineImageCacheMap>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn image_format_for_inline_mime(mime: &str) -> Option<gpui_kit::ImageFormat> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some(gpui_kit::ImageFormat::Png),
        "image/jpeg" | "image/jpg" => Some(gpui_kit::ImageFormat::Jpeg),
        "image/gif" => Some(gpui_kit::ImageFormat::Gif),
        "image/webp" => Some(gpui_kit::ImageFormat::Webp),
        _ => None,
    }
}

/// 缓存内联图片的 `Arc<gpui_kit::Image>` 缩略图引用（按 `(id, bytes_len)` 键复用，零每帧大块内存拷贝）。
fn cached_inline_image_handle(
    inline_img: &ComposeInlineImage,
) -> Option<std::sync::Arc<gpui_kit::Image>> {
    let key = (inline_img.id, inline_img.bytes.len());
    if let Ok(cache) = inline_image_cache().lock() {
        if let Some(hit) = cache.get(&key) {
            return Some(hit.clone());
        }
    }
    let format = image_format_for_inline_mime(&inline_img.mime)?;
    let handle = std::sync::Arc::new(gpui_kit::Image::from_bytes(
        format,
        inline_img.bytes.clone(),
    ));
    if let Ok(mut cache) = inline_image_cache().lock() {
        if cache.len() > 64 {
            cache.clear();
        }
        cache.insert(key, handle.clone());
    }
    Some(handle)
}

struct CloudPromptSizeCache {
    paths: Vec<String>,
    total: Option<u64>,
    inflight: bool,
}

fn cloud_prompt_size_cache() -> &'static std::sync::Mutex<Option<CloudPromptSizeCache>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<CloudPromptSizeCache>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

pub(crate) fn seed_cloud_prompt_size_cache(paths: &[String], total: u64) {
    if let Ok(mut guard) = cloud_prompt_size_cache().lock() {
        *guard = Some(CloudPromptSizeCache {
            paths: paths.to_vec(),
            total: Some(total),
            inflight: false,
        });
    }
}

/// 仅读内存缓存；待上传路径列表变更时转交后台线程计算总字节数，绝不在 `render()` 同步调用 `std::fs::metadata`。
fn cached_cloud_prompt_total_bytes(paths: &[String], cx: &mut Context<HylkiApp>) -> Option<u64> {
    let mut should_spawn = false;
    let cached_total = if let Ok(mut guard) = cloud_prompt_size_cache().lock() {
        match guard.as_mut() {
            Some(entry) if entry.paths.as_slice() == paths => {
                if entry.total.is_none() && !entry.inflight {
                    entry.inflight = true;
                    should_spawn = true;
                }
                entry.total
            }
            _ => {
                *guard = Some(CloudPromptSizeCache {
                    paths: paths.to_vec(),
                    total: None,
                    inflight: true,
                });
                should_spawn = true;
                None
            }
        }
    } else {
        None
    };

    if should_spawn {
        let paths_owned = paths.to_vec();
        cx.spawn(async move |this, cx| {
            let paths_bg = paths_owned.clone();
            let total: u64 = cx
                .background_executor()
                .spawn(async move {
                    paths_bg
                        .iter()
                        .map(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
                        .sum()
                })
                .await;
            if let Ok(mut guard) = cloud_prompt_size_cache().lock() {
                if let Some(entry) = guard.as_mut() {
                    if entry.paths == paths_owned {
                        entry.total = Some(total);
                        entry.inflight = false;
                    }
                }
            }
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    cached_total
}

/// 附件芯片（圆角胶囊：状态图标 + 文件名 + 大小/不可用告警 + 可选转内联图 + 移除 ×）。
fn attachment_chip(
    idx: usize,
    path: &str,
    meta: AttachmentMetaState,
    compose_format: ComposeFormat,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let path_obj = std::path::Path::new(path);
    let name = path_obj
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_string();
    let is_unavailable = meta == AttachmentMetaState::Unavailable;
    let can_convert_inline = matches!(meta, AttachmentMetaState::Available(_))
        && compose_format != ComposeFormat::Plain
        && crate::compose_clipboard::is_supported_inline_image_path(path_obj);
    let (bg, border, icon_fg, text_fg, meta_fg) = if is_unavailable {
        (
            p.danger.opacity(0.10),
            p.danger,
            p.danger,
            p.danger,
            p.danger,
        )
    } else {
        (p.surface, p.border, p.text_muted, p.text, p.text_muted)
    };
    let size_suffix = match meta {
        AttachmentMetaState::Loading => None,
        AttachmentMetaState::Available(len) => Some(format!(
            "({})",
            kitemail_mail_core::cloud_nextcloud::human_size(len)
        )),
        AttachmentMetaState::Unavailable => {
            Some(format!("({})", tr("文件不可用", "File unavailable")))
        }
    };
    let leading_icon = if is_unavailable {
        IconName::TriangleAlert
    } else {
        IconName::Paperclip
    };

    h_flex()
        .id(("att-chip", idx))
        .items_center()
        .gap_1()
        .min_h(px(28.0))
        .pl_2p5()
        .pr_1()
        .py_0p5()
        .rounded(px(9999.0))
        .border_1()
        .border_color(border)
        .bg(bg)
        .child(
            Icon::new(leading_icon)
                .with_size(px(12.0))
                .text_color(icon_fg),
        )
        .child(
            div()
                .text_xs()
                .text_color(text_fg)
                .max_w(px(200.0))
                .truncate()
                .child(SharedString::from(name)),
        )
        .when_some(size_suffix, |row, suffix| {
            row.child(
                div()
                    .text_xs()
                    .text_color(meta_fg)
                    .child(SharedString::from(suffix)),
            )
        })
        .when(can_convert_inline, |row| {
            row.child(
                Button::new(("att-to-inline", idx))
                    .ghost()
                    .compact()
                    .icon(IconName::Image)
                    .tooltip(tr("改为正文内联图片", "Insert as inline image"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.convert_attachment_to_inline_image(idx, window, cx);
                    })),
            )
        })
        .child(
            Button::new(("remove-att", idx))
                .ghost()
                .compact()
                .icon(IconName::X)
                .tooltip(tr("移除附件", "Remove attachment"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.remove_compose_attachment(idx, cx);
                })),
        )
        .into_any_element()
}

/// 渲染某个收件人字段（To / Cc / Bcc）的联系人自动补全下拉列表（最多 5 条）。
fn render_autocomplete_dropdown(
    app: &HylkiApp,
    field: ComposeAddressField,
    input_value: &str,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> Option<gpui_kit::AnyElement> {
    if app.compose_autocomplete_field != Some(field) {
        return None;
    }
    // 已收进胶囊的地址不再出现在建议里（输入框现在只承载「正在输入的这一段」）。
    let suggestions = app.compose_autocomplete_suggestions(field, input_value);
    if suggestions.is_empty() {
        return None;
    }
    let selected_idx = app
        .compose_autocomplete_selected
        .filter(|&idx| idx < suggestions.len());
    let (border, surface_raised, accent, accent_soft, text_fg, muted_fg) = (
        p.border,
        p.surface_raised,
        p.accent,
        p.accent_soft(),
        p.text,
        p.text_muted,
    );
    let rows: Vec<gpui_kit::AnyElement> = suggestions
        .into_iter()
        .enumerate()
        .map(|(idx, contact)| {
            let is_selected = selected_idx == Some(idx);
            let contact_owned = contact.clone();
            let display_name = if contact.name.trim().is_empty() {
                contact.email.clone()
            } else {
                contact.name.clone()
            };
            let email = contact.email.clone();
            h_flex()
                .id(("compose-ac", idx))
                .px_2p5()
                .py_1p5()
                .gap_2()
                .items_center()
                .justify_between()
                .rounded(px(6.0))
                .cursor_pointer()
                .when(is_selected, |row| row.bg(accent_soft))
                .when(!is_selected, |row| row.hover(move |s| s.bg(accent_soft)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.apply_contact_suggestion(field, &contact_owned, window, cx);
                        cx.stop_propagation();
                    }),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_selected { accent } else { text_fg })
                        .truncate()
                        .child(SharedString::from(display_name)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .truncate()
                        .child(SharedString::from(email)),
                )
                .into_any_element()
        })
        .collect();

    Some(
        v_flex()
            .ml(px(LABEL_WIDTH + 8.0))
            .my_1()
            .p_1()
            .gap_0p5()
            .rounded(px(8.0))
            .border_1()
            .border_color(border)
            .bg(surface_raised)
            .shadow_md()
            .children(rows)
            .into_any_element(),
    )
}

/// 渲染收件人快捷通讯录多选弹层（置于信头卡片下方，关闭态零占位）。
fn render_contact_picker(
    app: &HylkiApp,
    field: ComposeAddressField,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let selected_emails: std::collections::HashSet<String> = app
        .compose_pills(field)
        .iter()
        .map(|pill| pill.address.trim().to_ascii_lowercase())
        .collect();
    let selected_count = app.compose_pills(field).len();
    let count_text = if current_locale() == UiLocale::EnUs {
        format!("{selected_count} selected")
    } else {
        format!("已选 {selected_count}")
    };
    let (border, surface_raised, accent, accent_fg, accent_soft, text_fg, muted_fg) = (
        p.border,
        p.surface_raised,
        p.accent,
        p.accent_fg,
        p.accent_soft(),
        p.text,
        p.text_muted,
    );

    let list_body = if app.known_contacts.is_empty() {
        div()
            .px_2p5()
            .py_3()
            .text_xs()
            .text_color(muted_fg)
            .child(tr("暂无联系人", "No contacts yet"))
            .into_any_element()
    } else {
        let rows: Vec<gpui_kit::AnyElement> = app
            .known_contacts
            .iter()
            .enumerate()
            .map(|(idx, contact)| {
                let checked = selected_emails.contains(&contact.email.trim().to_ascii_lowercase());
                let contact_owned = contact.clone();
                let has_name = !contact.name.trim().is_empty();
                let display_name = if has_name {
                    contact.name.clone()
                } else {
                    contact.email.clone()
                };
                let email = contact.email.clone();
                h_flex()
                    .id(("compose-picker-row", idx))
                    .w_full()
                    .min_w_0()
                    .px_2p5()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .when(checked, |row| row.bg(accent_soft))
                    .hover(move |s| s.bg(accent_soft))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_compose_contact_picker_email(field, &contact_owned, cx);
                    }))
                    .child(
                        h_flex()
                            .w(px(16.0))
                            .h(px(16.0))
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(if checked { accent } else { border })
                            .when(checked, |box_el| {
                                box_el.bg(accent).child(
                                    Icon::new(IconName::Check)
                                        .with_size(px(11.0))
                                        .text_color(accent_fg),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if checked { accent } else { text_fg })
                            .truncate()
                            .child(SharedString::from(display_name)),
                    )
                    .when(has_name, |row| {
                        row.child(
                            div()
                                .min_w_0()
                                .max_w(px(280.0))
                                .text_xs()
                                .text_color(muted_fg)
                                .truncate()
                                .child(SharedString::from(email)),
                        )
                    })
                    .into_any_element()
            })
            .collect();
        v_flex().gap_0p5().children(rows).into_any_element()
    };

    v_flex()
        .id("compose-contact-picker")
        .flex_shrink_0()
        .w_full()
        .rounded(px(8.0))
        .border_1()
        .border_color(border)
        .bg(surface_raised)
        .shadow_md()
        .overflow_hidden()
        .child(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .justify_between()
                .gap_2()
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(border.opacity(0.6))
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(text_fg)
                                .child(tr("选择收件人", "Select Recipients")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .child(SharedString::from(count_text)),
                        ),
                )
                .child(
                    Button::new("compose-contact-picker-close")
                        .ghost()
                        .compact()
                        .icon(IconName::X)
                        .tooltip(tr("关闭", "Close"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.compose_session.compose_contact_picker_field = None;
                            cx.notify();
                        })),
                ),
        )
        .child(
            v_flex()
                .id("compose-contact-picker-list")
                .max_h(px(220.0))
                .overflow_y_scroll()
                .p_1()
                .child(list_body),
        )
        .into_any_element()
}

/// WP-10-2 发件身份控件（对齐 Linux `adw::ComboRow` + `custom_from_row`）：
/// 默认渲染「账号默认身份 + 别名」下拉，选中后写进 `compose_from_addr`；
/// 点菜单里的「自定义发件人…」切换为手输框，手输框旁的按钮退回下拉。
fn compose_from_control(
    app: &HylkiApp,
    entity: Entity<HylkiApp>,
    p: &theme::HylkiPalette,
    _cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    if app.compose_from_custom {
        let ent_back = entity.clone();
        return h_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .items_center()
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&app.compose_from)
                        .appearance(false)
                        .bordered(false),
                ),
            )
            .child(
                Button::new("compose-from-back")
                    .ghost()
                    .compact()
                    .text_xs()
                    .label(tr("用账号身份", "Use Account Identity"))
                    .on_click(move |_, _, cx| {
                        ent_back.update(cx, |this, cx| this.end_custom_compose_from(cx));
                    }),
            )
            .into_any_element();
    }

    let choices = app.compose_from_choices();
    let current_from = app.compose_from_addr.clone();
    let accent = p.accent;
    let ent_menu = entity.clone();
    let ent_popup = entity;
    Button::new("compose-from-identity")
        .ghost()
        .compact()
        .label(app.compose_from_display())
        .icon(IconName::ChevronDown)
        .dropdown_menu(move |mut menu, _, _| {
            for choice in choices.iter() {
                let selected = choice.from_addr == current_from;
                let from_addr = choice.from_addr.clone();
                let reply_to = choice.reply_to.clone();
                let ent_item = ent_menu.clone();
                menu = menu.item(
                    PopupMenuItem::new(choice.label.clone())
                        .when(selected, |item| {
                            item.icon(Icon::new(IconName::Check).text_color(accent))
                        })
                        .on_click(move |_, window, cx| {
                            ent_item.update(cx, |this, cx| {
                                this.select_compose_from(
                                    from_addr.clone(),
                                    reply_to.clone(),
                                    window,
                                    cx,
                                )
                            });
                        }),
                );
            }
            let ent_custom = ent_menu.clone();
            menu.item(
                PopupMenuItem::new(tr("自定义发件人…", "Custom Sender…"))
                    .icon(Icon::new(IconName::Pencil))
                    .on_click(move |_, window, cx| {
                        ent_custom
                            .update(cx, |this, cx| this.begin_custom_compose_from(window, cx));
                    }),
            )
        })
        .on_open_change(move |open, _, cx| {
            ent_popup.update(cx, |app, cx| {
                app.set_popup_occlusion(PopupOcclusionSource::ComposeFromMenu, *open);
                cx.notify();
            });
        })
        .into_any_element()
}

/// WP-10-3：工具条按钮对应的图标。
fn markup_icon(kind: ComposeMarkup) -> IconName {
    match kind {
        ComposeMarkup::Heading => IconName::Heading,
        ComposeMarkup::Bold => IconName::Bold,
        ComposeMarkup::Italic => IconName::Italic,
        ComposeMarkup::Strike => IconName::Strikethrough,
        ComposeMarkup::InlineCode => IconName::Code,
        ComposeMarkup::BulletList => IconName::List,
        ComposeMarkup::NumberedList => IconName::ListOrdered,
        ComposeMarkup::Quote => IconName::TextQuote,
        ComposeMarkup::CodeBlock => IconName::SquareCode,
        ComposeMarkup::HorizontalRule => IconName::SeparatorHorizontal,
        ComposeMarkup::Table => IconName::Table,
        ComposeMarkup::Link => IconName::Link,
        ComposeMarkup::InlineImage => IconName::Image,
    }
}

/// 格式在菜单里的图标（富文本 / Markdown 用书写类图标，HTML 用代码类）。
fn format_icon(format: ComposeFormat) -> IconName {
    match format {
        ComposeFormat::Rich => IconName::Type,
        ComposeFormat::Markdown => IconName::FileText,
        ComposeFormat::Html => IconName::CodeXml,
        ComposeFormat::Plain => IconName::Pilcrow,
    }
}

/// 正文上方的格式化工具条，右端是格式切换入口。
fn compose_format_bar(
    app: &HylkiApp,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let current = app.compose_format;
    let accent = p.accent;
    let current_label = compose_format_label(current);
    let format_label = if current_locale() == UiLocale::EnUs {
        format!("Format: {current_label}")
    } else {
        format!("正文格式：{current_label}")
    };

    let ent_menu = cx.entity();
    let ent_fmt_popup = ent_menu.clone();
    let menu_button = Button::new("compose-format-menu")
        .ghost()
        .compact()
        .icon(format_icon(current))
        .label(current_label)
        .accessibility_label(format_label.clone())
        .tooltip(format_label)
        .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
            for format in ComposeFormat::ALL {
                let selected = format == current;
                let ent_item = ent_menu.clone();
                menu = menu.item(
                    PopupMenuItem::new(compose_format_label(format))
                        .when(selected, |item| {
                            item.icon(Icon::new(IconName::Check).text_color(accent))
                        })
                        .on_click(move |_, window, cx| {
                            ent_item
                                .update(cx, |this, cx| this.set_compose_format(format, window, cx));
                        }),
                );
            }
            menu
        })
        .on_open_change(move |open, _, cx| {
            ent_fmt_popup.update(cx, |app, cx| {
                app.set_popup_occlusion(PopupOcclusionSource::ComposeFormatMenu, *open);
                cx.notify();
            });
        });

    let toolbar: Vec<gpui_kit::AnyElement> = if current.has_format_toolbar() && !app.compose_preview
    {
        const GROUPS: [&[ComposeMarkup]; 3] = [
            // 文字样式
            &[
                ComposeMarkup::Heading,
                ComposeMarkup::Bold,
                ComposeMarkup::Italic,
                ComposeMarkup::Strike,
                ComposeMarkup::InlineCode,
            ],
            // 段落结构
            &[
                ComposeMarkup::BulletList,
                ComposeMarkup::NumberedList,
                ComposeMarkup::Quote,
                ComposeMarkup::CodeBlock,
            ],
            // 内容插入
            &[
                ComposeMarkup::HorizontalRule,
                ComposeMarkup::Table,
                ComposeMarkup::Link,
                ComposeMarkup::InlineImage,
            ],
        ];
        let mut items = Vec::with_capacity(ComposeMarkup::ALL.len() + 2);
        for (group_idx, group) in GROUPS.iter().enumerate() {
            if group_idx > 0 {
                items.push(
                    div()
                        .w(px(1.0))
                        .h(px(14.0))
                        .mx_1()
                        .bg(p.border)
                        .into_any_element(),
                );
            }
            for kind in *group {
                let kind = *kind;
                items.push(
                    Button::new(("compose-markup", kind as usize))
                        .ghost()
                        .compact()
                        .icon(markup_icon(kind))
                        .tooltip(markup_hint(kind))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.insert_compose_markup(kind, window, cx);
                        }))
                        .into_any_element(),
                );
            }
        }
        items
    } else {
        Vec::new()
    };

    h_flex()
        .items_center()
        .justify_between()
        .flex_shrink_0()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .bg(p.canvas.opacity(0.45))
        .border_b_1()
        .border_color(p.border.opacity(0.6))
        .child(
            h_flex()
                .items_center()
                .min_w_0()
                .flex_wrap()
                .gap_0p5()
                .children(toolbar),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap_1()
                .when(
                    app.compose_quoted_html.is_some() && current != ComposeFormat::Plain,
                    |el| {
                        el.child(div().text_xs().text_color(p.text_muted).px_1p5().child(tr(
                            "已保留原邮件 HTML 格式",
                            "Original HTML formatting preserved",
                        )))
                    },
                )
                .when(current != ComposeFormat::Plain, |el| {
                    el.child(
                        Button::new("compose-preview")
                            .ghost()
                            .compact()
                            .icon(IconName::Eye)
                            .selected(app.compose_preview)
                            .label(if app.compose_preview {
                                tr("继续编辑", "Edit")
                            } else {
                                tr("预览", "Preview")
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_compose_preview(window, cx);
                            })),
                    )
                })
                // 写信端按目标语言翻译（已应用时变为一键还原；未应用时弹出目标语言下拉菜单）。
                .when(crate::ui::translate::composer_entry_enabled(app), |el| {
                    let is_loading = app.compose_translation.as_ref().is_some_and(|t| {
                        matches!(t.run, crate::ui::translate::ComposeRunState::Loading)
                    });
                    let is_applied = app.compose_translation.as_ref().is_some_and(|t| t.applied);
                    if is_applied {
                        el.child(
                            Button::new("compose-translate-undo-btn")
                                .ghost()
                                .compact()
                                .icon(IconName::Globe)
                                .label(tr("还原原文", "Restore Original"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.undo_compose_translation(window, cx);
                                })),
                        )
                    } else {
                        let ent_tr = cx.entity();
                        let ent_tr_popup = cx.entity();
                        let quote_lang = app
                            .compose_quoted_html
                            .as_ref()
                            .and_then(|q| kitemail_mail_core::translate::detect(&q.html))
                            .or_else(|| {
                                let body = app.compose_body.read(cx).value();
                                kitemail_mail_core::mime::split_quoted_plain(&body)
                                    .quoted
                                    .and_then(|(quoted, _)| {
                                        (!quoted.trim().is_empty())
                                            .then(|| kitemail_mail_core::translate::detect(&quoted))
                                            .flatten()
                                    })
                            });
                        let last_target = app.compose_session.last_compose_translate_target.clone();
                        el.child(
                            Button::new("compose-translate-menu")
                                .ghost()
                                .compact()
                                .icon(IconName::Globe)
                                .disabled(is_loading)
                                .label(tr("翻译正文", "Translate"))
                                .dropdown_menu_with_anchor(
                                    Anchor::TopRight,
                                    move |mut menu, _, _| {
                                        let mut has_recommended = false;
                                        if let Some(ref lang) = quote_lang {
                                            has_recommended = true;
                                            let code = lang.clone();
                                            let target_label =
                                                kitemail_mail_core::translate::target_label(&code);
                                            let label = if current_locale() == UiLocale::EnUs {
                                                format!("{target_label} (quoted language)")
                                            } else {
                                                format!("{target_label}（引用邮件语种）")
                                            };
                                            let e = ent_tr.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(label)
                                                    .icon(Icon::new(IconName::Reply))
                                                    .on_click(move |_, _, cx| {
                                                        let c = code.clone();
                                                        e.update(cx, |this, cx| {
                                                            this.request_compose_translation(
                                                                Some(c),
                                                                cx,
                                                            );
                                                        });
                                                    }),
                                            );
                                        }
                                        if let Some(ref last) = last_target {
                                            let same_as_quote =
                                                quote_lang.as_deref().is_some_and(|q| {
                                                    kitemail_mail_core::translate::base(q)
                                                        == kitemail_mail_core::translate::base(last)
                                                });
                                            if !same_as_quote {
                                                has_recommended = true;
                                                let code = last.clone();
                                                let target_label =
                                                    kitemail_mail_core::translate::target_label(
                                                        &code,
                                                    );
                                                let label = if current_locale() == UiLocale::EnUs {
                                                    format!("{target_label} (last used)")
                                                } else {
                                                    format!("{target_label}（上次使用）")
                                                };
                                                let e = ent_tr.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new(label)
                                                        .icon(Icon::new(IconName::Globe))
                                                        .on_click(move |_, _, cx| {
                                                            let c = code.clone();
                                                            e.update(cx, |this, cx| {
                                                                this.request_compose_translation(
                                                                    Some(c),
                                                                    cx,
                                                                );
                                                            });
                                                        }),
                                                );
                                            }
                                        }
                                        if has_recommended {
                                            menu = menu.separator();
                                        }
                                        for (code, name) in kitemail_mail_core::translate::LANGUAGES
                                        {
                                            let code_owned = (*code).to_string();
                                            let e = ent_tr.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(format!("{name} ({code})"))
                                                    .on_click(move |_, _, cx| {
                                                        let c = code_owned.clone();
                                                        e.update(cx, |this, cx| {
                                                            this.request_compose_translation(
                                                                Some(c),
                                                                cx,
                                                            );
                                                        });
                                                    }),
                                            );
                                        }
                                        menu
                                    },
                                )
                                .on_open_change(move |open, _, cx| {
                                    ent_tr_popup.update(cx, |app, cx| {
                                        app.set_popup_occlusion(
                                            PopupOcclusionSource::ComposeTranslateMenu,
                                            *open,
                                        );
                                        cx.notify();
                                    });
                                }),
                        )
                    }
                })
                .child(menu_button),
        )
        .into_any_element()
}

struct CachedComposePreview {
    format: ComposeFormat,
    raw_body: String,
    quoted_html: Option<String>,
    inline_images_key: Vec<(u32, usize)>,
    sanitized_html: String,
}

fn compose_preview_cache() -> &'static std::sync::Mutex<Option<CachedComposePreview>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<CachedComposePreview>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn compose_editor(app: &HylkiApp, cx: &mut Context<HylkiApp>) -> gpui_kit::AnyElement {
    if app.compose_preview {
        #[cfg(windows)]
        if app.compose_format != ComposeFormat::Plain {
            if let Some((_, ref host)) = app.compose_preview_webview {
                let host = host.clone();
                let (version, view_state) = host.load_status();
                if view_state == crate::webview_host::BodyView::Html {
                    let visible = !app.compose_confirm_discard
                        && !app.reader_popup_open
                        && app.compose_autocomplete_field.is_none()
                        && app.compose_attachment_reminder.is_none()
                        && app.compose_cloud_prompt.is_none()
                        && app.compose_session.inline_image_preview_id.is_none()
                        && app.compose_session.compose_contact_picker_field.is_none()
                        && (app.compose_detached || !app.reader_webview_yields_to_popup());
                    let reserved_bottom = app.compose_webview_bottom_clearance_px();
                    return gpui_kit::canvas(
                        move |bounds, window, cx| {
                            let scale = window.scale_factor();
                            let rect = windows::Win32::Foundation::RECT {
                                left: (bounds.origin.x.as_f32() * scale).round() as i32,
                                top: (bounds.origin.y.as_f32() * scale).round() as i32,
                                right: ((bounds.origin.x + bounds.size.width).as_f32() * scale)
                                    .round() as i32,
                                bottom: ((bounds.origin.y + bounds.size.height).as_f32() * scale)
                                    .round() as i32,
                            };
                            let mask = window.content_mask().bounds;
                            let mut clip = windows::Win32::Foundation::RECT {
                                left: (mask.origin.x.as_f32() * scale).round() as i32,
                                top: (mask.origin.y.as_f32() * scale).round() as i32,
                                right: ((mask.origin.x + mask.size.width).as_f32() * scale).round()
                                    as i32,
                                bottom: ((mask.origin.y + mask.size.height).as_f32() * scale)
                                    .round() as i32,
                            };
                            if reserved_bottom > 0.0 {
                                let max_bottom =
                                    ((window.viewport_size().height.as_f32() - reserved_bottom)
                                        * scale)
                                        .round() as i32;
                                clip.bottom = clip.bottom.min(max_bottom);
                            }
                            cx.defer(move |_| {
                                if host.load_status()
                                    == (version, crate::webview_host::BodyView::Html)
                                {
                                    host.set_clipped_bounds(rect, clip);
                                    host.set_visible(visible);
                                }
                            });
                        },
                        |_, _, _, _| {},
                    )
                    .size_full()
                    .into_any_element();
                }
            }
        }
        let format = app.compose_format;
        let raw_body = if format == ComposeFormat::Plain {
            String::new()
        } else {
            app.compose_body.read(cx).value().to_string()
        };
        let current_quoted_html = app.compose_quoted_html.as_ref().map(|q| q.html.clone());
        let inline_images_key: Vec<(u32, usize)> = app
            .compose_session
            .inline_images
            .iter()
            .map(|img| (img.id, img.bytes.len()))
            .collect();
        let cached = compose_preview_cache().lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .filter(|c| {
                    c.format == format
                        && c.raw_body == raw_body
                        && c.quoted_html == current_quoted_html
                        && c.inline_images_key == inline_images_key
                })
                .map(|c| c.sanitized_html.clone())
        });
        let html = if let Some(hit) = cached {
            hit
        } else {
            let rendered = app.compose_body_html(cx).unwrap_or_default();
            let (clean, _) = sanitize_html_for_display(&rendered, true);
            if let Ok(mut guard) = compose_preview_cache().lock() {
                *guard = Some(CachedComposePreview {
                    format,
                    raw_body,
                    quoted_html: current_quoted_html,
                    inline_images_key,
                    sanitized_html: clean.clone(),
                });
            }
            clean
        };
        return div()
            .id("compose-preview-body")
            .size_full()
            .overflow_y_scroll()
            .p_2()
            .child(TextView::html("compose-preview-text", html).selectable(true))
            .into_any_element();
    }

    let ent = cx.entity();
    div()
        .size_full()
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            let mods = &event.keystroke.modifiers;
            if !mods.control || mods.alt || mods.platform {
                return;
            }
            let key = event.keystroke.key.as_str();
            let handled = if mods.shift && key.eq_ignore_ascii_case("p") {
                if this.compose_format != ComposeFormat::Plain {
                    this.toggle_compose_preview(window, cx);
                    true
                } else {
                    false
                }
            } else if this.compose_format != ComposeFormat::Plain
                && this.compose_format.has_format_toolbar()
            {
                if !mods.shift && key.eq_ignore_ascii_case("b") {
                    this.insert_compose_markup(ComposeMarkup::Bold, window, cx);
                    true
                } else if !mods.shift && key.eq_ignore_ascii_case("i") {
                    this.insert_compose_markup(ComposeMarkup::Italic, window, cx);
                    true
                } else if mods.shift && key.eq_ignore_ascii_case("x") {
                    this.insert_compose_markup(ComposeMarkup::Strike, window, cx);
                    true
                } else if mods.shift && key.eq_ignore_ascii_case("u") {
                    this.insert_compose_markup(ComposeMarkup::Link, window, cx);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if handled {
                window.prevent_default();
                cx.stop_propagation();
            }
        }))
        .child(
            Textarea::new(&app.compose_body)
                .h_full()
                .appearance(false)
                .bordered(false)
                .aria_label(tr("邮件正文", "Message body"))
                .on_paste(move |clipboard, window, cx| {
                    ent.update(cx, |this, cx| {
                        this.handle_compose_body_paste(clipboard, window, cx)
                    })
                })
                .when(
                    matches!(
                        app.compose_format,
                        ComposeFormat::Markdown | ComposeFormat::Html
                    ),
                    |editor| editor.font_family("Consolas"),
                ),
        )
        .into_any_element()
}

fn find_html_tag_end_quote_aware(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_img_open_tag(tag_inner: &str) -> bool {
    let trimmed = tag_inner.trim_start();
    if trimmed.len() < 3 || !trimmed[..3].eq_ignore_ascii_case("img") {
        return false;
    }
    match trimmed.as_bytes().get(3) {
        None => true,
        Some(b) => b.is_ascii_whitespace() || *b == b'/',
    }
}

fn html_attr_value_is_inline_placeholder(tag_inner: &str) -> bool {
    let bytes = tag_inner.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    // 跳过标签名 `img`
    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
        i += 1;
    }
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name_end = i;
        if name_end == name_start {
            i += 1;
            continue;
        }
        let name = &tag_inner[name_start..name_end];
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
        let (val_start, val_end, next_i) = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            let vs = i + 1;
            let mut j = vs;
            while j < len && bytes[j] != q {
                j += 1;
            }
            if j >= len {
                return false;
            }
            (vs, j, j + 1)
        } else {
            let vs = i;
            let mut j = vs;
            while j < len && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                j += 1;
            }
            let ve = if j > vs && bytes[j - 1] == b'/' {
                j - 1
            } else {
                j
            };
            (vs, ve, j)
        };
        if name.eq_ignore_ascii_case("src") {
            let val = tag_inner[val_start..val_end].trim();
            return val.len() > "kitemail-inline://".len()
                && val[.."kitemail-inline://".len()].eq_ignore_ascii_case("kitemail-inline://");
        }
        i = next_i;
    }
    false
}

fn strip_all_inline_image_placeholders(body: &str) -> String {
    const MD_PREFIX: &str = "](kitemail-inline://";
    let mut after_md = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(mid_pos) = rest.find(MD_PREFIX) {
        let after_prefix = &rest[mid_pos + MD_PREFIX.len()..];
        let digits_len = after_prefix
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let closes_paren = after_prefix.as_bytes().get(digits_len) == Some(&b')');
        if digits_len > 0 && closes_paren {
            let before = &rest[..mid_pos];
            if let Some(open_pos) = before.rfind("![") {
                let alt = &before[open_pos + 2..];
                if !alt.contains('\n') && !alt.contains(']') {
                    after_md.push_str(&before[..open_pos]);
                    rest = &after_prefix[digits_len + 1..];
                    continue;
                }
            }
        }
        let end = mid_pos + MD_PREFIX.len();
        after_md.push_str(&rest[..end]);
        rest = &rest[end..];
    }
    after_md.push_str(rest);

    let bytes = after_md.as_bytes();
    let mut out = String::with_capacity(after_md.len());
    let mut cursor = 0usize;
    while cursor < after_md.len() {
        let Some(rel_lt) = after_md[cursor..].find('<') else {
            out.push_str(&after_md[cursor..]);
            break;
        };
        let tag_start = cursor + rel_lt;
        out.push_str(&after_md[cursor..tag_start]);
        let Some(tag_end) = find_html_tag_end_quote_aware(bytes, tag_start + 1) else {
            out.push_str(&after_md[tag_start..]);
            break;
        };
        let inner = &after_md[tag_start + 1..tag_end];
        if is_img_open_tag(inner) && html_attr_value_is_inline_placeholder(inner) {
            cursor = tag_end + 1;
            continue;
        }
        out.push_str(&after_md[tag_start..=tag_end]);
        cursor = tag_end + 1;
    }
    out
}

/// 统计当前可见字符数（供底栏状态位展示，排除 `kitemail-inline://{id}` 与 `<img src="kitemail-inline://...">` 占位符及空白干扰）。
fn compose_visible_char_count(body: &str) -> usize {
    strip_all_inline_image_placeholders(body)
        .chars()
        .filter(|c| !c.is_whitespace())
        .count()
}

/// 内联图片胶囊（22×22 真实缩略图 + 文件名 + 可读大小 + 点击预览 + 转为附件 + 移除 ×）。
fn inline_image_pill(
    inline_img: &ComposeInlineImage,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let id = inline_img.id;
    let filename = inline_img.filename.clone();
    let size_label = format_inline_image_size(inline_img.bytes.len());
    let bg = p.accent_soft();
    let fg = p.text;
    let muted_fg = p.text_muted;
    let border = p.border;
    let thumb_el = if let Some(handle) = cached_inline_image_handle(inline_img) {
        div()
            .w(px(22.0))
            .h(px(22.0))
            .flex_shrink_0()
            .rounded(px(9999.0))
            .overflow_hidden()
            .border_1()
            .border_color(border.opacity(0.6))
            .child(img(handle).size_full().object_fit(ObjectFit::Cover))
            .into_any_element()
    } else {
        h_flex()
            .w(px(22.0))
            .h(px(22.0))
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded(px(9999.0))
            .bg(p.surface)
            .border_1()
            .border_color(border.opacity(0.6))
            .child(
                Icon::new(IconName::Image)
                    .with_size(px(12.0))
                    .text_color(muted_fg),
            )
            .into_any_element()
    };
    let preview_tip = tr("点击预览图片", "Click to preview image");

    h_flex()
        .id(("inline-img-pill", id as usize))
        .items_center()
        .gap_1()
        .min_h(px(28.0))
        .pl_1()
        .pr_1()
        .py_0p5()
        .rounded(px(9999.0))
        .border_1()
        .border_color(border)
        .bg(bg)
        .child(
            h_flex()
                .id(("inline-img-preview", id as usize))
                .items_center()
                .gap_1p5()
                .pr_0p5()
                .rounded(px(9999.0))
                .cursor_pointer()
                .tooltip(move |window, cx| Tooltip::new(preview_tip).build(window, cx))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.set_compose_inline_image_preview(Some(id), cx);
                    }),
                )
                .child(thumb_el)
                .child(
                    div()
                        .text_xs()
                        .text_color(fg)
                        .max_w(px(180.0))
                        .truncate()
                        .child(SharedString::from(filename)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .child(SharedString::from(format!("({size_label})"))),
                ),
        )
        .child(
            Button::new(("inline-img-to-att", id as usize))
                .ghost()
                .compact()
                .icon(IconName::Paperclip)
                .tooltip(tr("转为普通附件", "Send as Attachment Instead"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.convert_inline_image_to_attachment(id, window, cx);
                })),
        )
        .child(
            Button::new(("inline-img-remove", id as usize))
                .ghost()
                .compact()
                .icon(IconName::X)
                .tooltip(tr("移除图片", "Remove image"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.remove_compose_inline_image(id, window, cx);
                })),
        )
        .into_any_element()
}

/// 发件人行旁展示的 OpenPGP 策略状态徽标：返回 `(文案, 是否强调加密)`。
#[cfg_attr(not(test), allow(dead_code))]
fn compose_openpgp_badge(
    prefs: &kitemail_mail_core::config::AppPreferences,
    sender_email: &str,
) -> Option<(&'static str, bool)> {
    compose_openpgp_badge_with_override(
        prefs,
        sender_email,
        kitemail_mail_core::pgp::OutboundPgpOverride::default(),
    )
}

/// 结合逐封覆盖后在发件人行旁展示的 OpenPGP 状态徽标：返回 `(文案, 是否强调加密)`。
fn compose_openpgp_badge_with_override(
    prefs: &kitemail_mail_core::config::AppPreferences,
    sender_email: &str,
    override_opts: kitemail_mail_core::pgp::OutboundPgpOverride,
) -> Option<(&'static str, bool)> {
    use kitemail_mail_core::pgp::{resolve_outbound_intent, PgpOutboundPolicy};

    let (sign_on, encrypt_on, policy) = resolve_outbound_intent(prefs, sender_email, override_opts);
    if policy == PgpOutboundPolicy::Never {
        return None;
    }
    let overridden = override_opts.sign.is_some() || override_opts.encrypt.is_some();

    match (policy, sign_on, encrypt_on) {
        (PgpOutboundPolicy::Require, true, _) => Some((
            tr(
                "🔐 OpenPGP: 签名+必须加密",
                "🔐 OpenPGP: Sign + Encrypt Required",
            ),
            true,
        )),
        (PgpOutboundPolicy::Require, false, _) => Some((
            tr("🔐 OpenPGP: 必须加密", "🔐 OpenPGP: Encrypt Required"),
            true,
        )),
        (PgpOutboundPolicy::Auto, true, true) => Some((
            if overridden {
                tr("🔐 OpenPGP: 签名+加密", "🔐 OpenPGP: Sign + Encrypt")
            } else {
                tr(
                    "🔐 OpenPGP: 自动签名+加密",
                    "🔐 OpenPGP: Auto Sign + Encrypt",
                )
            },
            true,
        )),
        (PgpOutboundPolicy::Auto, false, true) => Some((
            if overridden {
                tr("🔐 OpenPGP: 仅加密", "🔐 OpenPGP: Encrypt Only")
            } else {
                tr("🔐 OpenPGP: 自动加密", "🔐 OpenPGP: Auto Encrypt")
            },
            true,
        )),
        (PgpOutboundPolicy::Auto, true, false) => Some((
            if overridden {
                tr("✒ OpenPGP: 仅签名", "✒ OpenPGP: Sign Only")
            } else {
                tr("✒ OpenPGP: 默认签名", "✒ OpenPGP: Default Sign")
            },
            false,
        )),
        _ => None,
    }
}

/// 渲染内联图片轻灯箱预览浮层。
fn render_inline_image_lightbox(
    preview_img: &ComposeInlineImage,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let preview_id = preview_img.id;
    let filename = preview_img.filename.clone();
    let size_label = format_inline_image_size(preview_img.bytes.len());
    let image_content = if let Some(handle) = cached_inline_image_handle(preview_img) {
        img(handle)
            .object_fit(ObjectFit::Contain)
            .max_w(px(680.0))
            .max_h(px(480.0))
            .into_any_element()
    } else {
        v_flex()
            .items_center()
            .justify_center()
            .gap_2()
            .px_6()
            .py_8()
            .child(
                Icon::new(IconName::Image)
                    .with_size(px(32.0))
                    .text_color(p.text_muted),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(tr("无法解码预览该图片", "Unable to decode image preview")),
            )
            .into_any_element()
    };

    div()
        .id("compose-inline-lightbox-backdrop")
        .absolute()
        .inset_0()
        .bg(p.canvas.opacity(0.82))
        .flex()
        .items_center()
        .justify_center()
        .p_4()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.set_compose_inline_image_preview(None, cx);
            }),
        )
        .child(
            v_flex()
                .id("compose-inline-lightbox-card")
                .rounded(px(12.0))
                .border_1()
                .border_color(p.border)
                .bg(p.surface_raised)
                .shadow_lg()
                .p_4()
                .gap_3()
                .max_w(px(720.0))
                .max_h(gpui_kit::relative(0.88))
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(SharedString::from(filename)),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(p.text_muted)
                                        .child(SharedString::from(size_label)),
                                ),
                        )
                        .child(
                            Button::new("compose-inline-lightbox-close-icon")
                                .ghost()
                                .compact()
                                .icon(IconName::X)
                                .tooltip(tr("关闭 (Esc)", "Close (Esc)"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_compose_inline_image_preview(None, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(8.0))
                        .bg(p.canvas)
                        .p_2()
                        .overflow_hidden()
                        .child(image_content),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("compose-inline-lightbox-to-att")
                                .outline()
                                .compact()
                                .icon(IconName::Paperclip)
                                .label(tr("转为普通附件", "Send as Attachment"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.set_compose_inline_image_preview(None, cx);
                                    this.convert_inline_image_to_attachment(preview_id, window, cx);
                                })),
                        )
                        .child(
                            Button::new("compose-inline-lightbox-close")
                                .primary()
                                .compact()
                                .label(tr("关闭", "Close"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_compose_inline_image_preview(None, cx);
                                })),
                        ),
                ),
        )
        .into_any_element()
}

pub(crate) fn render(app: &HylkiApp, cx: &mut Context<HylkiApp>) -> gpui_kit::AnyElement {
    // 避坑清单第 4 条：render 开头先把语义色 Copy 成局部变量。
    let p = theme::current(cx);
    let muted_fg = p.text_muted;
    let to_value = app.compose_to.read(cx).value().to_string();
    let cc_value = app.compose_cc.read(cx).value().to_string();
    let bcc_value = app.compose_bcc.read(cx).value().to_string();
    let mail_merge_notice = cx
        .try_global::<ComposeMailMergeNotice>()
        .filter(|notice| notice.session_generation == app.compose_session_generation())
        .map(|notice| notice.message.clone());
    let to_suggestions =
        render_autocomplete_dropdown(app, ComposeAddressField::To, &to_value, &p, cx);
    let cc_suggestions =
        render_autocomplete_dropdown(app, ComposeAddressField::Cc, &cc_value, &p, cx);
    let bcc_suggestions =
        render_autocomplete_dropdown(app, ComposeAddressField::Bcc, &bcc_value, &p, cx);

    // 发件账号胶囊（B-8：From 行入信头表单第一行，多账号时行内切换 compose_account_id）。
    let account_pills: Vec<gpui_kit::AnyElement> = app
        .accounts
        .iter()
        .filter(|acc| acc.enabled)
        .map(|acc| {
            let acc_id = acc.id;
            let active = acc_id == app.compose_account_id;
            Button::new(("compose-from", acc_id))
                .ghost()
                .compact()
                .selected(active)
                .label(acc.display_label())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.switch_compose_account(acc_id, window, cx);
                }))
                .into_any_element()
        })
        .collect();

    let body_char_count = compose_visible_char_count(app.compose_body.read(cx).value().as_ref());
    let mut attachments_all_loaded = true;
    let mut attachments_total_bytes: u64 = 0;
    let attachment_chips: Vec<gpui_kit::AnyElement> = app
        .compose_attachments
        .iter()
        .enumerate()
        .map(|(idx, path)| {
            let meta = cached_attachment_meta(path, cx);
            match meta {
                AttachmentMetaState::Loading => attachments_all_loaded = false,
                AttachmentMetaState::Available(len) => {
                    attachments_total_bytes = attachments_total_bytes.saturating_add(len);
                }
                AttachmentMetaState::Unavailable => {}
            }
            attachment_chip(idx, path, meta, app.compose_format, &p, cx)
        })
        .collect();
    let attachment_count = app.compose_attachments.len();
    let attachments_over_limit =
        attachments_all_loaded && attachments_total_bytes > ATTACHMENT_WARN_THRESHOLD_BYTES;
    let attachment_summary_text = if attachments_all_loaded {
        let total_label = kitemail_mail_core::cloud_nextcloud::human_size(attachments_total_bytes);
        if current_locale() == UiLocale::EnUs {
            format!("{attachment_count} attachment(s) · {total_label}")
        } else {
            format!("共 {attachment_count} 个附件 · {total_label}")
        }
    } else if current_locale() == UiLocale::EnUs {
        format!("{attachment_count} attachment(s)")
    } else {
        format!("共 {attachment_count} 个附件")
    };

    let inline_image_pills: Vec<gpui_kit::AnyElement> = app
        .compose_session
        .inline_images
        .iter()
        .map(|img| inline_image_pill(img, &p, cx))
        .collect();

    // 任务一：当前所选发件账号已停用（或不存在）时的提示条；发送入口同时阻断，
    // 要求用户明确选择可用账号后才能发送。
    let sender_unavailable = app.compose_sender_unavailable();
    let has_enabled_account = app.accounts.iter().any(|acc| acc.enabled);

    let accent = p.accent;
    let accent_soft = p.accent_soft();
    let canvas_bg = p.canvas;

    let inline_lightbox = app.compose_session.inline_image_preview_id.and_then(|id| {
        app.compose_session
            .inline_images
            .iter()
            .find(|img| img.id == id)
            .map(|img| render_inline_image_lightbox(img, &p, cx))
    });
    let contact_picker = app
        .compose_session
        .compose_contact_picker_field
        .map(|field| render_contact_picker(app, field, &p, cx));

    v_flex()
        .relative()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .bg(canvas_bg)
        .border_2()
        .border_color(canvas_bg)
        .rounded(px(8.0))
        .p_4()
        .gap_3()
        .drag_over::<gpui_kit::ExternalPaths>(move |style, _, _, _| {
            style.border_color(accent).bg(accent_soft)
        })
        .on_drop(cx.listener(|this, paths: &gpui_kit::ExternalPaths, _, cx| {
            this.attach_dropped_files(paths.0.iter().cloned().collect(), cx);
        }))
        // 发件账号停用提示条。
        .when(sender_unavailable, |el| {
            el.child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(p.danger.opacity(0.5))
                    .bg(p.danger.opacity(0.10))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.danger)
                            .child(SharedString::from(if has_enabled_account {
                                tr(
                                    "当前所选发件账号已停用，请点击上方发件人选择可用账号后再发送",
                                    "The selected sender account is disabled. Choose an enabled account above before sending.",
                                )
                            } else {
                                tr(
                                    "所有邮箱账号均已停用，请先在偏好设置中启用一个账号后再发送",
                                    "All mail accounts are disabled. Enable an account in Preferences before sending.",
                                )
                            })),
                    ),
            )
        })
        // 未保存退出确认条。
        .when(app.compose_confirm_discard, |el| {
            el.child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.accent_soft())
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child(tr(
                                "有未保存的邮件内容，确定要离开吗？",
                                "You have unsaved changes. Leave composer?",
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("compose-discard-save")
                                    .primary()
                                    .compact()
                                    .label(tr("保存为草稿", "Save Draft"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_draft_and_close_compose(cx);
                                    })),
                            )
                            .child(
                                Button::new("compose-discard-drop")
                                    .outline()
                                    .compact()
                                    .label(tr("放弃", "Discard"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.discard_compose(cx);
                                    })),
                            )
                            .child(
                                Button::new("compose-discard-keep")
                                    .ghost()
                                    .compact()
                                    .label(tr("继续编辑", "Keep Editing"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.compose_confirm_discard = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
        })
        // 发送前二次确认横幅（遗漏附件关键词 / 空主题，保留可选定时发送时间）。
        .when_some(app.compose_attachment_reminder.as_ref(), |el, reminder| {
            let is_scheduled = reminder.schedule_at.is_some();
            let send_label = if is_scheduled {
                tr("仍要定时发送", "Schedule Anyway")
            } else {
                tr("仍要发送", "Send Anyway")
            };
            let (prompt_text, action_btn) = match &reminder.kind {
                ComposeSendConfirmKind::MissingAttachment { keyword } => (
                    if current_locale() == UiLocale::EnUs {
                        if is_scheduled {
                            format!("Your message mentions \"{keyword}\" without any attachments. Schedule anyway?")
                        } else {
                            format!("Your message mentions \"{keyword}\" without any attachments. Send anyway?")
                        }
                    } else {
                        format!(
                            "正文中提到了「{keyword}」，但尚未添加任何附件，是否{}？",
                            if is_scheduled {
                                "仍要定时发送"
                            } else {
                                "仍要发送"
                            }
                        )
                    },
                    Button::new("compose-rem-attach")
                        .primary()
                        .compact()
                        .icon(IconName::Paperclip)
                        .label(tr("添加附件", "Add Attachment"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.compose_attachment_reminder = None;
                            this.pick_attachments(cx);
                        })),
                ),
                ComposeSendConfirmKind::EmptySubject => (
                    if is_scheduled {
                        tr(
                            "邮件主题为空，确定仍要定时发送吗？",
                            "The subject is empty. Schedule this message anyway?",
                        )
                        .to_string()
                    } else {
                        tr(
                            "邮件主题为空，确定仍要发送吗？",
                            "The subject is empty. Send this message anyway?",
                        )
                        .to_string()
                    },
                    Button::new("compose-rem-subject")
                        .primary()
                        .compact()
                        .icon(IconName::Pencil)
                        .label(tr("填写主题", "Add Subject"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.compose_attachment_reminder = None;
                            this.compose_subject.focus_handle(cx).focus(window, cx);
                            cx.notify();
                        })),
                ),
            };
            el.child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.accent_soft())
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child(SharedString::from(prompt_text)),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(action_btn)
                            .child(
                                Button::new("compose-rem-send")
                                    .outline()
                                    .compact()
                                    .label(send_label)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.send_compose_forced(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("compose-rem-dismiss")
                                    .ghost()
                                    .compact()
                                    .label(tr("取消", "Cancel"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.compose_attachment_reminder = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
        })
        // 审计第 18 项：新增附件超过自动上传阈值时的云盘确认横幅（确认后才上传）。
        .when_some(app.compose_cloud_prompt.as_ref(), |el, paths| {
            let account = app
                .prefs
                .cloud_accounts
                .iter()
                .find(|a| {
                    a.enabled
                        && kitemail_mail_core::cloud_storage::is_cloud_account_configured(a)
                });
            let account_name = account
                .map(|a| a.name.clone())
                .unwrap_or_else(|| tr("云盘", "Cloud Storage").to_string());
            let count = paths.len();
            let size_text = cached_cloud_prompt_total_bytes(paths, cx)
                .map(|total| {
                    let human = kitemail_mail_core::cloud_nextcloud::human_size(total);
                    if current_locale() == UiLocale::EnUs {
                        format!("{human} total")
                    } else {
                        format!("共 {human}")
                    }
                })
                .unwrap_or_else(|| tr("正在计算大小", "calculating size").to_string());
            let cloud_msg = if current_locale() == UiLocale::EnUs {
                format!(
                    "{count} new attachment(s) ({size_text}) exceed the auto-upload threshold. Upload to \"{account_name}\" and insert read-only links instead?"
                )
            } else {
                format!(
                    "新增 {count} 个附件（{size_text}）超过自动上传阈值：将上传到云盘「{account_name}」并替换为只读分享链接插入正文，原附件不再随邮件发送。"
                )
            };
            el.child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.accent_soft())
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child(SharedString::from(cloud_msg)),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("compose-cloud-confirm")
                                    .primary()
                                    .compact()
                                    .label(tr("上传并替换为链接", "Upload & Replace with Links"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_cloud_upload(cx);
                                    })),
                            )
                            .child(
                                Button::new("compose-cloud-dismiss")
                                    .ghost()
                                    .compact()
                                    .label(tr("保留附件", "Keep Attachments"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dismiss_cloud_upload(cx);
                                    })),
                            ),
                    ),
            )
        })
        // 审计第 18 项：云盘上传进行中的状态横幅（失败会保留原附件并提示）。
        .when(app.compose_cloud_busy > 0 && app.compose_cloud_prompt.is_none(), |el| {
            el.child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_muted)
                            .child(tr(
                                "正在上传附件到云盘，完成后将自动插入分享链接…",
                                "Uploading attachments to cloud storage; share links will be inserted automatically…",
                            )),
                    ),
            )
        })
        // 写信端翻译预览 / 应用 / 撤销横幅（先预览译文再应用，支持主题同步与按封自选目标语种）。
        .when_some(app.compose_translation.clone(), |el, state| {
            let label = crate::ui::translate::annotation_for_target(app, &state.target);
            let retry_target = state.target.clone();
            let banner = match &state.run {
                crate::ui::translate::ComposeRunState::Loading => h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_muted)
                            .child(SharedString::from(if current_locale() == UiLocale::EnUs {
                                format!(
                                    "Translating message… ({label}, signature and quote kept untouched)"
                                )
                            } else {
                                format!("正在翻译正文…（{label}，签名与引用保持原样）")
                            })),
                    ),
                crate::ui::translate::ComposeRunState::Failed(err) => h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(p.danger.opacity(0.45))
                    .bg(p.danger.opacity(0.10))
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.danger)
                            .child(SharedString::from(if current_locale() == UiLocale::EnUs {
                                format!("Translation failed: {err}")
                            } else {
                                format!("正文翻译失败：{err}")
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Button::new("compose-translate-retry")
                                    .outline()
                                    .compact()
                                    .label(tr("重试", "Retry"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.request_compose_translation(
                                            Some(retry_target.clone()),
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("compose-translate-dismiss")
                                    .ghost()
                                    .compact()
                                    .label(tr("关闭", "Close"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dismiss_compose_translation(cx);
                                    })),
                            ),
                    ),
                crate::ui::translate::ComposeRunState::Done {
                    body: translated,
                    subject: translated_subject,
                } => {
                    if state.applied {
                        h_flex()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(p.accent.opacity(0.45))
                            .bg(p.accent_soft())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.accent)
                                    .child(SharedString::from(
                                        if current_locale() == UiLocale::EnUs {
                                            format!(
                                                "Translation applied ({label}); signature and quote unchanged"
                                            )
                                        } else {
                                            format!("已应用译文（{label}），签名与引用保持原样")
                                        },
                                    )),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(
                                        Button::new("compose-translate-undo")
                                            .outline()
                                            .compact()
                                            .label(tr("撤销（恢复原文）", "Undo (Restore Original)"))
                                            .on_click(cx.listener(
                                                |this, _, window, cx| {
                                                    this.undo_compose_translation(
                                                        window, cx,
                                                    );
                                                },
                                            )),
                                    )
                                    .child(
                                        Button::new("compose-translate-dismiss-applied")
                                            .ghost()
                                            .compact()
                                            .label(tr("关闭", "Close"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.dismiss_compose_translation(cx);
                                            })),
                                    ),
                            )
                    } else {
                        v_flex()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(p.accent.opacity(0.45))
                            .bg(p.accent_soft())
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.accent)
                                            .child(SharedString::from(
                                                if current_locale() == UiLocale::EnUs {
                                                    format!(
                                                        "Translation preview ({label}) — signature and quote will not be translated"
                                                    )
                                                } else {
                                                    format!(
                                                        "译文预览（{label}）——确认无误后应用，签名与引用不会翻译"
                                                    )
                                                },
                                            )),
                                    ),
                            )
                            .when_some(translated_subject.clone(), |el, subj| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(SharedString::from(
                                            if current_locale() == UiLocale::EnUs {
                                                format!("Subject: {subj}")
                                            } else {
                                                format!("主题：{subj}")
                                            },
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .max_h(px(180.0))
                                    .overflow_y_scrollbar()
                                    .text_sm()
                                    .text_color(p.text)
                                    .child(TextView::html(
                                        SharedString::from("compose-translate-preview"),
                                        kitemail_mail_core::imap_client::plain_text_to_html(
                                            translated,
                                        ),
                                    )),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .justify_end()
                                    .child(
                                        Button::new("compose-translate-apply")
                                            .primary()
                                            .compact()
                                            .label(tr("应用译文", "Apply"))
                                            .on_click(cx.listener(
                                                |this, _, window, cx| {
                                                    this.apply_compose_translation(
                                                        window, cx,
                                                    );
                                                },
                                            )),
                                    )
                                    .child(
                                        Button::new("compose-translate-discard")
                                            .outline()
                                            .compact()
                                            .label(tr("放弃", "Discard"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.dismiss_compose_translation(cx);
                                            })),
                                    ),
                            )
                    }
                }
            };
            el.child(banner)
        })
        // 信头表单区：默认自然高度贴合内容（严禁包裹 overflow_y_scrollbar 避免 46% 空白），
        // 仅在展开 Cc/Bcc、收件人胶囊 > 6 个或自动补全展开时启用原生可滚动容器（上限 46%）。
        .child({
            let needs_header_scroll = app.compose_show_cc_bcc
                || app.compose_to_pills.len() > 6
                || app.compose_autocomplete_field.is_some();
            let header_card = v_flex()
                .w_full()
                .px_3p5()
                .py_0p5()
                .when(!needs_header_scroll, |card| {
                    card.flex_shrink_0()
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(p.border)
                        .bg(p.surface)
                })
                .when(!app.demo_mode && app.accounts.is_empty(), |form| {
                    form.child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .min_h(px(34.0))
                            .border_b_1()
                            .border_color(p.border.opacity(0.55))
                            .py_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.danger)
                                    .child(tr(
                                        "尚未配置可用邮箱账号，可继续编辑并保存草稿",
                                        "No mail account configured yet. You can still edit and save a draft.",
                                    )),
                            )
                            .child(
                                Button::new("compose-open-accounts")
                                    .outline()
                                    .compact()
                                    .label(tr("设置邮箱账号", "Set Up Account"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_settings_on_tab(
                                            crate::ui::preferences::PrefTab::MailAccounts,
                                            cx,
                                        );
                                    })),
                            ),
                    )
                })
                .when(!app.accounts.is_empty(), |form| {
                    // 发件人行（B-8：From 入信头表单第一行，标签与其它行左对齐）。
                    let from_display = app.compose_from_display();
                    let from_email = RecipientPill::parse(&from_display)
                        .map(|pill| pill.address)
                        .unwrap_or(from_display);
                    let pgp_override = app.compose_pgp_override();
                    let openpgp_badge = compose_openpgp_badge_with_override(
                        &app.prefs,
                        &from_email,
                        pgp_override,
                    );
                    let (pgp_sign_on, pgp_encrypt_on, pgp_policy) =
                        app.compose_effective_pgp_state();
                    let pgp_active = pgp_policy
                        != kitemail_mail_core::pgp::PgpOutboundPolicy::Never
                        && (pgp_sign_on || pgp_encrypt_on || openpgp_badge.is_some());
                    let show_pgp_row = pgp_active || app.compose_session.compose_pgp_expanded;
                    let sign_disabled =
                        pgp_policy == kitemail_mail_core::pgp::PgpOutboundPolicy::Never;
                    let encrypt_disabled =
                        pgp_policy != kitemail_mail_core::pgp::PgpOutboundPolicy::Auto;
                    let sign_tooltip = match (pgp_policy, pgp_sign_on) {
                        (kitemail_mail_core::pgp::PgpOutboundPolicy::Never, _) => tr(
                            "全局策略为「从不」，签名已强制禁用（可在设置中修改全局策略）",
                            "Global policy is Never; signing is disabled (change in Preferences)",
                        ),
                        (kitemail_mail_core::pgp::PgpOutboundPolicy::Require, true) => tr(
                            "全局策略为「必须加密」；本封已开启签名（点击可单封关闭）",
                            "Global policy is Require Encrypt; signing enabled for this message (click to disable)",
                        ),
                        (kitemail_mail_core::pgp::PgpOutboundPolicy::Require, false) => tr(
                            "全局策略为「必须加密」；本封未开启签名（点击可单封开启）",
                            "Global policy is Require Encrypt; signing disabled for this message (click to enable)",
                        ),
                        (kitemail_mail_core::pgp::PgpOutboundPolicy::Auto, true) => tr(
                            "全局策略为「自动」；本封将执行 OpenPGP 签名（点击可单封关闭）",
                            "Global policy is Auto; OpenPGP signing enabled (click to disable)",
                        ),
                        (kitemail_mail_core::pgp::PgpOutboundPolicy::Auto, false) => tr(
                            "全局策略为「自动」；本封不进行 OpenPGP 签名（点击可单封开启）",
                            "Global policy is Auto; OpenPGP signing disabled (click to enable)",
                        ),
                    };
                    let encrypt_tooltip = match (pgp_policy, pgp_encrypt_on) {
                        (kitemail_mail_core::pgp::PgpOutboundPolicy::Never, _) => tr(
                            "全局策略为「从不」，加密已强制禁用（可在设置中修改全局策略）",
                            "Global policy is Never; encryption is disabled (change in Preferences)",
                        ),
                        (kitemail_mail_core::pgp::PgpOutboundPolicy::Require, _) => tr(
                            "全局策略为「必须加密」，加密已强制开启且不可单封关闭",
                            "Global policy is Require Encrypt; encryption cannot be disabled per message",
                        ),
                        (kitemail_mail_core::pgp::PgpOutboundPolicy::Auto, true) => tr(
                            "全局策略为「自动」；本封将尝试 OpenPGP 加密（收件人缺公钥时按自动策略回退；点击可单封关闭）",
                            "Global policy is Auto; OpenPGP encryption enabled (falls back if key missing; click to disable)",
                        ),
                        (kitemail_mail_core::pgp::PgpOutboundPolicy::Auto, false) => tr(
                            "全局策略为「自动」；本封不进行 OpenPGP 加密（点击可单封开启）",
                            "Global policy is Auto; OpenPGP encryption disabled (click to enable)",
                        ),
                    };
                    form.child(
                        v_flex()
                            .w_full()
                            .gap_1()
                            .min_h(px(34.0))
                            .border_b_1()
                            .border_color(p.border.opacity(0.55))
                            .py_0p5()
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_2()
                                    .min_h(px(32.0))
                                    .child(
                                        div()
                                            .w(px(LABEL_WIDTH))
                                            .flex_shrink_0()
                                            .text_sm()
                                            .text_color(muted_fg)
                                            .child(tr("发件人", "From")),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w(px(120.0))
                                            .flex_wrap()
                                            .gap_1()
                                            .children(account_pills),
                                    )
                                    // WP-10-2：发件身份下拉（账号默认身份 + 别名 + 自定义）。
                                    .child(compose_from_control(app, cx.entity(), &p, cx))
                                    .child(
                                        Button::new("compose-pgp-expand")
                                            .ghost()
                                            .compact()
                                            .icon(IconName::Lock)
                                            .selected(show_pgp_row)
                                            .when(
                                                pgp_active
                                                    || app.compose_session.compose_pgp_expanded,
                                                |b| b.text_color(p.accent),
                                            )
                                            .tooltip(tr(
                                                "OpenPGP 签名与加密选项",
                                                "OpenPGP signing & encryption options",
                                            ))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_compose_pgp_expanded(cx);
                                            })),
                                    ),
                            )
                            .when(show_pgp_row, |col| {
                                col.child(
                                    h_flex()
                                        .w_full()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_1p5()
                                        .pl(px(LABEL_WIDTH + 8.0))
                                        .pb_1()
                                        .child(
                                            Button::new("compose-pgp-toggle-sign")
                                                .outline()
                                                .compact()
                                                .text_xs()
                                                .selected(pgp_sign_on)
                                                .disabled(sign_disabled)
                                                .when(pgp_sign_on && !sign_disabled, |b| {
                                                    b.text_color(p.accent)
                                                })
                                                .tooltip(sign_tooltip)
                                                .label(if sign_disabled {
                                                    tr("✒ 签名(已禁用)", "✒ Sign (Disabled)")
                                                } else if pgp_sign_on {
                                                    tr("✒ 签名 ✓", "✒ Sign ✓")
                                                } else {
                                                    tr("✒ 签名", "✒ Sign")
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_compose_pgp_sign(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("compose-pgp-toggle-encrypt")
                                                .outline()
                                                .compact()
                                                .text_xs()
                                                .selected(pgp_encrypt_on)
                                                .disabled(encrypt_disabled)
                                                .when(pgp_encrypt_on, |b| b.text_color(p.accent))
                                                .tooltip(encrypt_tooltip)
                                                .label(if sign_disabled {
                                                    tr("🔐 加密(已禁用)", "🔐 Encrypt (Disabled)")
                                                } else if pgp_encrypt_on {
                                                    tr("🔐 加密 ✓", "🔐 Encrypt ✓")
                                                } else {
                                                    tr("🔐 加密", "🔐 Encrypt")
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_compose_pgp_encrypt(cx);
                                                })),
                                        )
                                        .when_some(openpgp_badge, |row, (label, is_encrypt)| {
                                            row.child(
                                                Button::new("compose-openpgp-badge")
                                                    .outline()
                                                    .compact()
                                                    .text_xs()
                                                    .tooltip(tr(
                                                        "点击打开 OpenPGP 设置",
                                                        "Open OpenPGP settings",
                                                    ))
                                                    .when(is_encrypt, |b| b.text_color(p.accent))
                                                    .label(label)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.open_settings_on_tab(
                                                            crate::ui::preferences::PrefTab::OpenPgp,
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        }),
                                )
                            }),
                    )
                    .when_some(
                        app.compose_field_errors.from_addr.clone(),
                        |form, err| {
                            form.child(
                                div()
                                    .pl(px(LABEL_WIDTH + 8.0))
                                    .py_1()
                                    .text_xs()
                                    .text_color(p.danger)
                                    .child(err),
                            )
                        },
                    )
                })
                .child(
                    recipient_row(ComposeAddressField::To, app, &p, cx)
                        .child(
                            Button::new("compose-contact-picker-toggle")
                                .ghost()
                                .compact()
                                .icon(IconName::Users)
                                .selected(
                                    app.compose_session.compose_contact_picker_field
                                        == Some(ComposeAddressField::To),
                                )
                                .when(
                                    app.compose_session.compose_contact_picker_field
                                        == Some(ComposeAddressField::To),
                                    |b| b.text_color(p.accent),
                                )
                                .tooltip(tr("从通讯录选择收件人", "Pick from contacts"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_compose_contact_picker(ComposeAddressField::To, cx);
                                })),
                        )
                        .child(
                            Button::new("toggle-cc-bcc")
                                .ghost()
                                .compact()
                                .text_xs()
                                .tooltip(tr(
                                    "展开或收起抄送、密送与 Reply-To",
                                    "Toggle Cc, Bcc, and Reply-To",
                                ))
                                .label(if app.compose_show_cc_bcc {
                                    tr("收起抄送/密送", "Hide Cc/Bcc")
                                } else {
                                    tr("抄送 / 密送", "Cc / Bcc")
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_compose_cc_bcc(cx);
                                })),
                        ),
                )
                .when_some(app.compose_field_errors.to.clone(), |form, err| {
                    form.child(
                        div()
                            .pl(px(LABEL_WIDTH + 8.0))
                            .py_1()
                            .text_xs()
                            .text_color(p.danger)
                            .child(err),
                    )
                })
                .children(to_suggestions)
                .when(app.compose_show_cc_bcc, |el| {
                    el.child(recipient_row(ComposeAddressField::Cc, app, &p, cx))
                        .when_some(app.compose_field_errors.cc.clone(), |el, err| {
                            el.child(
                                div()
                                    .pl(px(LABEL_WIDTH + 8.0))
                                    .py_1()
                                    .text_xs()
                                    .text_color(p.danger)
                                    .child(err),
                            )
                        })
                        .children(cc_suggestions)
                        .child(recipient_row(ComposeAddressField::Bcc, app, &p, cx))
                        .when_some(app.compose_field_errors.bcc.clone(), |el, err| {
                            el.child(
                                div()
                                    .pl(px(LABEL_WIDTH + 8.0))
                                    .py_1()
                                    .text_xs()
                                    .text_color(p.danger)
                                    .child(err),
                            )
                        })
                        .children(bcc_suggestions)
                        // WP-10-2：Reply-To 行（对应原版 `reply_to_row`，默认折叠）。
                        .child(header_row("Reply-To", &app.compose_reply_to, &p, true, false))
                        .when_some(app.compose_field_errors.reply_to.clone(), |el, err| {
                            el.child(
                                div()
                                    .pl(px(LABEL_WIDTH + 8.0))
                                    .py_1()
                                    .text_xs()
                                    .text_color(p.danger)
                                    .child(err),
                            )
                        })
                })
                .child(header_row(
                    tr("主题", "Subject"),
                    &app.compose_subject,
                    &p,
                    false,
                    true,
                ));

            if needs_header_scroll {
                v_flex()
                    .id("compose-header-scroll")
                    .flex_shrink_0()
                    .w_full()
                    .max_h(gpui_kit::relative(0.46))
                    .overflow_y_scroll()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .child(header_card)
                    .into_any_element()
            } else {
                header_card.into_any_element()
            }
        })
        // 收件人快捷通讯录多选弹层（置于信头卡片外下方，关闭态零占位）。
        .children(contact_picker)
        // WP-10-5 定时发送：自定义时间输入行（预设时间直接从顶栏时钟下拉里选）。
        .when(app.compose_schedule_open, |el| {
            el.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .child(
                        div()
                            .w(px(LABEL_WIDTH))
                            .flex_shrink_0()
                            .text_sm()
                            .text_color(p.text_muted)
                            .child(tr("定时发送", "Schedule")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&app.compose_schedule_input)),
                    )
                    .child(
                        Button::new("compose-schedule-confirm")
                            .primary()
                            .compact()
                            .label(tr("确定", "OK"))
                            .tooltip(tr(
                                "按这个时间排入发件箱（YYYY-MM-DD HH:MM）",
                                "Queue in Outbox for this time (YYYY-MM-DD HH:MM)",
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_custom_compose_schedule_with_window(window, cx);
                            })),
                    )
                    .child(
                        Button::new("compose-schedule-cancel")
                            .ghost()
                            .compact()
                            .label(tr("取消", "Cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_custom_compose_schedule(cx);
                            })),
                    ),
            )
        })
        .when_some(app.compose_schedule_error.clone(), |el, message| {
            el.child(
                div()
                    .pl(px(LABEL_WIDTH + 8.0))
                    .pb_1()
                    .text_xs()
                    .text_color(p.danger)
                    .child(message),
            )
        })
        // WP-10-5 存为模板：名称输入行（保存后出现在顶栏书签下拉里）。
        .when(app.compose_template_save_open, |el| {
            el.child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .py_1()
                            .child(
                                div()
                                    .w(px(LABEL_WIDTH))
                                    .flex_shrink_0()
                                    .text_sm()
                                    .text_color(p.text_muted)
                                    .child(tr("模板名称", "Template Name")),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&app.compose_template_name)),
                            )
                            .child(
                                Button::new("compose-template-save-confirm")
                                    .primary()
                                    .compact()
                                    .label(tr("保存", "Save"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_save_compose_template(cx);
                                    })),
                            )
                            .child(
                                Button::new("compose-template-save-cancel")
                                    .ghost()
                                    .compact()
                                    .label(tr("取消", "Cancel"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_save_compose_template(cx);
                                    })),
                            ),
                    )
                    .when_some(app.compose_template_error.clone(), |col, err| {
                        col.child(
                            div()
                                .pl(px(LABEL_WIDTH + 8.0))
                                .text_xs()
                                .text_color(p.danger)
                                .child(err),
                        )
                    }),
            )
        })
        // 附件芯片条与总大小汇总（超 20 MB 时温和提醒）。
        .when(!app.compose_attachments.is_empty(), |el| {
            let summary_fg = if attachments_over_limit {
                p.warning
            } else {
                muted_fg
            };
            let warn_tip = tr(
                "附件总大小超过 20 MB，可能超过部分邮箱的单封发送限制",
                "Total attachment size exceeds 20 MB and may exceed some mail providers' limits",
            );
            el.child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .children(attachment_chips)
                    .child(
                        div()
                            .id("compose-att-summary")
                            .text_xs()
                            .text_color(summary_fg)
                            .when(attachments_over_limit, |d| {
                                d.font_weight(FontWeight::MEDIUM)
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(warn_tip).build(window, cx)
                                    })
                            })
                            .child(SharedString::from(attachment_summary_text)),
                    ),
            )
        })
        // 正文编辑区填满工具条下方的空间，并保留最小可编辑高度。
        .child(
            v_flex()
                .flex_1()
                .min_h(px(120.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .overflow_hidden()
                .child(compose_format_bar(app, &p, cx))
                .child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .p_2()
                        .child(compose_editor(app, cx)),
                )
                .when(!inline_image_pills.is_empty(), |card| {
                    card.child(
                        h_flex()
                            .flex_shrink_0()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .px_2p5()
                            .py_1p5()
                            .border_t_1()
                            .border_color(p.border.opacity(0.6))
                            .children(inline_image_pills),
                    )
                })
                // 紧凑底栏：左侧草稿自动保存时间与 CSV 邮件合并提示，右侧字数与快捷提示。
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .min_h(px(28.0))
                        .px_3()
                        .py_1()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .border_t_1()
                        .border_color(p.border.opacity(0.6))
                        .bg(p.canvas.opacity(0.35))
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2p5()
                                .min_w_0()
                                .flex_wrap()
                                .when_some(app.compose_autosaved_at.clone(), |row, saved_at| {
                                    row.child(
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Icon::new(IconName::Check)
                                                    .with_size(px(12.0))
                                                    .text_color(muted_fg),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted_fg)
                                                    .child(SharedString::from(
                                                        if current_locale() == UiLocale::EnUs {
                                                            format!("Draft auto-saved {saved_at}")
                                                        } else {
                                                            format!("草稿已自动保存 {saved_at}")
                                                        },
                                                    )),
                                            ),
                                    )
                                })
                                .when_some(mail_merge_notice, |row, notice| {
                                    row.child(
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Icon::new(IconName::Info)
                                                    .with_size(px(12.0))
                                                    .text_color(muted_fg),
                                            )
                                            .child(div().text_xs().text_color(muted_fg).child(notice)),
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .child(SharedString::from(
                                            if current_locale() == UiLocale::EnUs {
                                                format!("{body_char_count} chars")
                                            } else {
                                                format!("{body_char_count} 字")
                                            },
                                        )),
                                )
                                .child(div().text_xs().text_color(muted_fg).child(tr(
                                    "Ctrl+Enter 发送 · 支持粘贴截图与文件",
                                    "Ctrl+Enter to send · Paste images or files",
                                ))),
                        ),
                ),
        )
        .children(inline_lightbox)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{
        compose_openpgp_badge, compose_openpgp_badge_with_override, compose_visible_char_count,
    };
    use kitemail_mail_core::config::{AppPreferences, PgpKeyEntry};
    use kitemail_mail_core::pgp::OutboundPgpOverride;

    fn prefs_with(policy: &str, sign: bool, encrypt: bool) -> AppPreferences {
        let mut prefs = AppPreferences {
            openpgp_outbound_policy: policy.to_string(),
            ..Default::default()
        };
        if sign || encrypt {
            prefs.pgp_keys.push(PgpKeyEntry {
                id: 1,
                name: "Alice".to_string(),
                email: "alice@example.com".to_string(),
                fingerprint: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
                has_secret: true,
                trusted: false,
                sign_by_default: sign,
                encrypt_by_default: encrypt,
                created_at: "2026-01-01".to_string(),
            });
        }
        prefs
    }

    #[test]
    fn compose_openpgp_badge_reflects_policy_and_sender_rules() {
        assert_eq!(
            compose_openpgp_badge(&prefs_with("never", true, true), "alice@example.com"),
            None
        );
        assert_eq!(
            compose_openpgp_badge(&prefs_with("require", false, false), "alice@example.com"),
            Some(("🔐 OpenPGP: 必须加密", true))
        );
        assert_eq!(
            compose_openpgp_badge(&prefs_with("require", true, false), "Alice@Example.com"),
            Some(("🔐 OpenPGP: 签名+必须加密", true))
        );
        assert_eq!(
            compose_openpgp_badge(&prefs_with("auto", true, true), "alice@example.com"),
            Some(("🔐 OpenPGP: 自动签名+加密", true))
        );
        assert_eq!(
            compose_openpgp_badge(&prefs_with("auto", false, true), "alice@example.com"),
            Some(("🔐 OpenPGP: 自动加密", true))
        );
        assert_eq!(
            compose_openpgp_badge(&prefs_with("auto", true, false), "alice@example.com"),
            Some(("✒ OpenPGP: 默认签名", false))
        );
        assert_eq!(
            compose_openpgp_badge(&prefs_with("auto", true, true), "other@example.com"),
            None
        );
        assert_eq!(
            compose_openpgp_badge_with_override(
                &prefs_with("auto", false, false),
                "alice@example.com",
                OutboundPgpOverride {
                    sign: Some(true),
                    encrypt: Some(true),
                },
            ),
            Some(("🔐 OpenPGP: 签名+加密", true))
        );
        assert_eq!(
            compose_openpgp_badge_with_override(
                &prefs_with("auto", true, true),
                "alice@example.com",
                OutboundPgpOverride {
                    sign: Some(false),
                    encrypt: Some(false),
                },
            ),
            None
        );
        assert_eq!(
            compose_openpgp_badge_with_override(
                &prefs_with("never", true, true),
                "alice@example.com",
                OutboundPgpOverride {
                    sign: Some(true),
                    encrypt: Some(true),
                },
            ),
            None
        );
    }

    #[test]
    fn compose_visible_char_count_ignores_placeholders_and_whitespace() {
        assert_eq!(compose_visible_char_count(""), 0);
        assert_eq!(compose_visible_char_count("   \n\t\r\n  "), 0);
        assert_eq!(compose_visible_char_count("你好 world"), 7);
        assert_eq!(
            compose_visible_char_count("![截图-1](kitemail-inline://1)"),
            0
        );
        assert_eq!(
            compose_visible_char_count("你好 ![截图-1](kitemail-inline://1) 世界！"),
            5
        );
        assert_eq!(
            compose_visible_char_count(r#"<img src="kitemail-inline://1" alt="图">"#),
            0
        );
        assert_eq!(
            compose_visible_char_count(
                r#"前文 <img alt="a>b" src='KITEMAIL-INLINE://42' /> 后文![图](kitemail-inline://7)"#
            ),
            4
        );
    }
}
