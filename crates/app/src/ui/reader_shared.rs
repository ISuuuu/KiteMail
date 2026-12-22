//! 主阅读器（`ui/reader.rs`）与独立阅读窗（`ui/message_window.rs`）共用的组件与管线：
//! - `CachedReaderBody` 与正文净化/引用拆分管线；
//! - Unicode 大小写不敏感查找匹配、高亮刷新与查找栏组件；
//! - 工具栏「移动到 / 标签」子菜单构建；
//! - 信任徽标、仿冒警告横幅、已读回执卡片、远程图片提示、附件条与引用折叠块；
//! - `WebViewController` 及 WebView2 快照/边界同步渲染槽位。

use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::text::{RangeHighlight, TextView, TextViewState};
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    black, div, hsla, px, AnyElement, App, AppContext, Context, ElementId, Entity, Hsla,
    IntoElement, ParentElement, Render, SharedString, Styled, WeakEntity, Window,
};
use kitemail_mail_core::cache::TagItem;
use kitemail_mail_core::config;
use kitemail_mail_core::imap_client::{plain_text_to_html, sanitize_html_for_display_with_options};
use kitemail_mail_core::invite::{self, Invite};
use kitemail_mail_core::mime::{split_quoted_html, split_quoted_plain};
use kitemail_mail_core::verify::{SenderTrust, SpoofWarning};
use kitemail_mail_core::AttachmentMeta;

use crate::app::{HylkiApp, ReceiptCardState};
use crate::theme::HylkiPalette;
use crate::ui::reader_toolbar;
use crate::webview_host::BodyView;

/// 工具栏子菜单开合回调类型别名（避免在调用点重复书写复杂的 `Rc<dyn Fn(...)>` 签名）。
pub(crate) type ToolbarMenuOpenHandler = reader_toolbar::ToolbarMenuOpen;

/// 缓存已清洗/拆分后的阅读器正文，避免拖拽/重绘时每帧重复跑 html5ever 解析。
#[derive(Clone)]
pub(crate) struct CachedReaderBody {
    pub(crate) body_view_is_native: bool,
    pub(crate) show_raw_source: bool,
    pub(crate) prefer_plain: bool,
    pub(crate) block_remote_images: bool,
    pub(crate) clean_links: bool,
    pub(crate) raw_html: Option<String>,
    pub(crate) body_text: String,
    pub(crate) main_html: String,
    pub(crate) quoted_part: Option<(String, usize)>,
    pub(crate) blocked_images: usize,
}

/// 正文净化与引用拆分管线的输入参数。
pub(crate) struct ReaderBodyInput<'a> {
    pub(crate) body_view_is_native: bool,
    pub(crate) show_raw_source: bool,
    pub(crate) prefer_plain: bool,
    pub(crate) block_remote_images: bool,
    pub(crate) clean_links: bool,
    /// 为 `false` 时（例如 WebView2 正在渲染且未开启远程图片横幅）可直接跳过净化计算。
    pub(crate) need_body_or_blocked_count: bool,
    /// 是否需要同时为原生纯文本/HTML 卡片准备 `main_html` 与引用拆分结果。
    pub(crate) need_native_parts: bool,
    pub(crate) rfc_message_id: &'a str,
    pub(crate) sender: &'a str,
    pub(crate) recipients: &'a str,
    pub(crate) cc: &'a str,
    pub(crate) formatted_date: &'a str,
    pub(crate) subject: &'a str,
    pub(crate) body_text: &'a str,
    pub(crate) body_html: Option<&'a str>,
}

/// 命中缓存或重新计算正文净化/引用拆分管线。
pub(crate) fn resolve_reader_body(
    cached: Option<&CachedReaderBody>,
    input: &ReaderBodyInput<'_>,
) -> (
    String,
    Option<(String, usize)>,
    usize,
    Option<CachedReaderBody>,
) {
    if !input.need_body_or_blocked_count {
        return (String::new(), None, 0, None);
    }

    if let Some(hit) = cached.filter(|c| {
        c.body_view_is_native == input.body_view_is_native
            && c.show_raw_source == input.show_raw_source
            && (input.show_raw_source
                || (c.prefer_plain == input.prefer_plain
                    && c.block_remote_images == input.block_remote_images
                    && c.clean_links == input.clean_links))
            && c.raw_html.as_deref() == input.body_html
            && c.body_text == input.body_text
    }) {
        return (
            hit.main_html.clone(),
            hit.quoted_part.clone(),
            hit.blocked_images,
            None,
        );
    }

    let computed = if input.show_raw_source {
        let raw = format_raw_source(
            input.rfc_message_id,
            input.sender,
            input.recipients,
            input.cc,
            input.formatted_date,
            input.subject,
            input.body_text,
            input.body_html,
        );
        (plain_text_to_html(&raw), None, 0)
    } else if !input.prefer_plain {
        if let Some(raw_html) = input.body_html.filter(|s| !s.trim().is_empty()) {
            let (sanitized, blocked) = sanitize_html_for_display_with_options(
                raw_html,
                input.block_remote_images,
                input.clean_links,
            );
            if input.body_view_is_native {
                let split = split_quoted_html(&sanitized);
                (split.main, split.quoted, blocked)
            } else {
                (String::new(), None, blocked)
            }
        } else if input.need_native_parts {
            let split = split_quoted_plain(input.body_text);
            (
                plain_text_to_html(&split.main),
                split
                    .quoted
                    .map(|(q, lines)| (plain_text_to_html(&q), lines)),
                0,
            )
        } else {
            (String::new(), None, 0)
        }
    } else if input.need_native_parts {
        let split = split_quoted_plain(input.body_text);
        (
            plain_text_to_html(&split.main),
            split
                .quoted
                .map(|(q, lines)| (plain_text_to_html(&q), lines)),
            0,
        )
    } else {
        (String::new(), None, 0)
    };

    let entry = CachedReaderBody {
        body_view_is_native: input.body_view_is_native,
        show_raw_source: input.show_raw_source,
        prefer_plain: input.prefer_plain,
        block_remote_images: input.block_remote_images,
        clean_links: input.clean_links,
        raw_html: input.body_html.map(str::to_string),
        body_text: input.body_text.to_string(),
        main_html: computed.0.clone(),
        quoted_part: computed.1.clone(),
        blocked_images: computed.2,
    };
    (computed.0, computed.1, computed.2, Some(entry))
}

/// 在 UTF-8 字符串中进行 Unicode 大小写不敏感匹配，并返回原文 `haystack` 中的精确字节范围。
///
/// 通过建立 `hay_lower` 到原文字节起止位置的映射，确保即使经过 `to_lowercase()` 后
/// 字符 UTF-8 字节长度发生伸缩（如 `K` ↔ `k`、`İ` ↔ `i\u{307}` 或多字节拉丁/西里尔字母），
/// 返回的 `Range<usize>` 仍严格落在 `haystack` 的合法 UTF-8 字符边界上。
pub(crate) fn find_case_insensitive_ranges(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    let needle_lower = needle.to_lowercase();
    if needle_lower.is_empty() || haystack.is_empty() {
        return Vec::new();
    }

    let mut hay_lower = String::with_capacity(haystack.len());
    // `start_map[l_idx]` = 原文字符起始字节（仅在每个原文字符折叠结果的起始字节处填充）
    let mut start_map: Vec<Option<usize>> = Vec::with_capacity(haystack.len() + 1);
    // `end_map[l_idx]` = 原文字符结束字节（仅在每个原文字符折叠结果的结束字节处填充）
    let mut end_map: Vec<Option<usize>> = vec![None];

    for (orig_start, ch) in haystack.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        let l_start = hay_lower.len();
        for lc in ch.to_lowercase() {
            hay_lower.push(lc);
        }
        let l_end = hay_lower.len();
        if start_map.len() < l_end {
            start_map.resize(l_end, None);
        }
        start_map[l_start] = Some(orig_start);
        if end_map.len() <= l_end {
            end_map.resize(l_end + 1, None);
        }
        end_map[l_end] = Some(orig_end);
    }

    let mut out = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = hay_lower[search_from..].find(&needle_lower) {
        let l_start = search_from + rel;
        let l_end = l_start + needle_lower.len();
        if let (Some(orig_start), Some(orig_end)) = (
            start_map.get(l_start).copied().flatten(),
            end_map.get(l_end).copied().flatten(),
        ) {
            if haystack.is_char_boundary(orig_start) && haystack.is_char_boundary(orig_end) {
                out.push(orig_start..orig_end);
            }
        }
        search_from = l_end;
    }
    out
}

/// 根据当前查询词为一组 `TextViewState` 刷新匹配高亮并滚动到激活项，返回 `(total, active)`。
pub(crate) fn apply_find_highlights(
    raw_query: &str,
    active_match: usize,
    states: &[Entity<TextViewState>],
    cx: &mut App,
) -> (usize, usize) {
    let query = raw_query.trim();
    if query.is_empty() {
        for state in states {
            state.update(cx, |s, cx| s.clear_range_highlights(cx));
        }
        return (0, 0);
    }

    let mut all_matches: Vec<(&Entity<TextViewState>, Vec<Range<usize>>)> =
        Vec::with_capacity(states.len());
    let mut total = 0usize;
    for state in states {
        let rendered = state.read(cx).rendered_text();
        let ranges = find_case_insensitive_ranges(rendered.as_str(), query);
        total += ranges.len();
        all_matches.push((state, ranges));
    }

    let active = if total == 0 || active_match >= total {
        0
    } else {
        active_match
    };

    let normal_bg = hsla(48.0 / 360.0, 0.96, 0.62, 0.45);
    let active_bg = hsla(28.0 / 360.0, 0.96, 0.56, 0.78);
    let mut cursor = 0usize;

    for (state, ranges) in all_matches {
        let mut highlights = Vec::with_capacity(ranges.len());
        let mut reveal: Option<Range<usize>> = None;
        for r in ranges {
            let is_active = total > 0 && cursor == active;
            if is_active {
                reveal = Some(r.clone());
            }
            highlights.push(RangeHighlight::new(
                r,
                if is_active { active_bg } else { normal_bg },
            ));
            cursor += 1;
        }
        state.update(cx, |s, cx| {
            let _ = s.set_range_highlights(highlights, cx);
            if let Some(r) = reveal {
                let _ = s.reveal_range(r, cx);
            }
        });
    }

    (total, active)
}

/// 渲染阅读器页内查找栏（主阅读器与独立阅读窗共用）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_find_bar<V: 'static>(
    id_prefix: &'static str,
    input: &Entity<InputState>,
    query: &str,
    active_match: usize,
    total_matches: usize,
    p: &HylkiPalette,
    with_tooltips: bool,
    on_prev: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    on_next: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    on_close: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui_kit::Div {
    let match_text = if query.trim().is_empty() {
        String::new()
    } else if total_matches == 0 {
        "无匹配".to_string()
    } else {
        format!("{} / {}", active_match + 1, total_matches)
    };

    let prev_btn = Button::new(SharedString::from(format!("{id_prefix}-find-prev")))
        .ghost()
        .compact()
        .icon(IconName::ChevronUp)
        .disabled(total_matches == 0)
        .when(with_tooltips, |b| b.tooltip("上一个匹配 (Shift+Enter)"))
        .on_click(cx.listener(move |this, _, window, cx| on_prev(this, window, cx)));

    let next_btn = Button::new(SharedString::from(format!("{id_prefix}-find-next")))
        .ghost()
        .compact()
        .icon(IconName::ChevronDown)
        .disabled(total_matches == 0)
        .when(with_tooltips, |b| b.tooltip("下一个匹配 (Enter)"))
        .on_click(cx.listener(move |this, _, window, cx| on_next(this, window, cx)));

    let close_btn = Button::new(SharedString::from(format!("{id_prefix}-find-close")))
        .ghost()
        .compact()
        .icon(IconName::X)
        .when(with_tooltips, |b| b.tooltip("关闭查找 (Esc)"))
        .on_click(cx.listener(move |this, _, window, cx| on_close(this, window, cx)));

    h_flex()
        .px_4()
        .py_1p5()
        .gap_2()
        .items_center()
        .bg(p.surface_raised)
        .border_b_1()
        .border_color(p.border)
        .child(
            div()
                .w(px(260.0))
                .child(Input::new(input).small().cleanable(true)),
        )
        .when(!match_text.is_empty(), |bar| {
            bar.child(
                div()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(SharedString::from(match_text)),
            )
        })
        .child(prev_btn)
        .child(next_btn)
        .child(close_btn)
}

pub(crate) type ToolbarMenuItemCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub(crate) type ToolbarMenuActionCallback = Rc<dyn Fn(&mut Window, &mut App)>;

/// 格式化标签菜单条目文案（带 1..9 快捷键前缀时显示 `{n}. {name}`）。
pub(crate) fn format_tag_menu_label(tag: &TagItem) -> String {
    match tag.shortcut {
        Some(sc) => format!("{sc}. {}", tag.name),
        None => tag.name.clone(),
    }
}

/// 填充「标签」子菜单条目（中栏右键、主阅读器工具栏与独立阅读窗共用）：
/// - 展示 `available_tags`（含快捷键前缀与当前邮件勾选态）；
/// - 无自定义标签时给出禁用提示，并提供跳转「设置 → 标签」入口；
/// - 若提供了 `on_clear` 且有标签（或邮件带有历史标签），追加「清除所有标签」。
pub(crate) fn append_tags_menu_items(
    mut menu: PopupMenu,
    available_tags: &[TagItem],
    msg_tags: &[String],
    on_toggle_tag: ToolbarMenuItemCallback,
    on_clear: Option<ToolbarMenuActionCallback>,
    on_manage: Option<ToolbarMenuActionCallback>,
) -> PopupMenu {
    if available_tags.is_empty() {
        menu = menu.item(PopupMenuItem::new("尚未创建标签").disabled(true));
        if !msg_tags.is_empty() {
            if let Some(on_clear) = on_clear {
                menu = menu
                    .separator()
                    .item(
                        PopupMenuItem::new("清除所有标签").on_click(move |_, window, cx| {
                            on_clear(window, cx);
                        }),
                    );
            }
        }
        if let Some(on_manage) = on_manage {
            menu = menu
                .separator()
                .item(PopupMenuItem::new("前往「设置 → 标签」添加…").on_click(
                    move |_, window, cx| {
                        on_manage(window, cx);
                    },
                ));
        }
        return menu;
    }

    for tag in available_tags {
        let has_tag = msg_tags.iter().any(|t| t.eq_ignore_ascii_case(&tag.name));
        let tag_name = tag.name.clone();
        let on_toggle = on_toggle_tag.clone();
        menu = menu.item(
            PopupMenuItem::new(format_tag_menu_label(tag))
                .when(has_tag, |item| item.icon(Icon::new(IconName::Check)))
                .on_click(move |_, window, cx| {
                    on_toggle(tag_name.clone(), window, cx);
                }),
        );
    }

    let mut need_sep = true;
    if let Some(on_clear) = on_clear {
        need_sep = false;
        menu = menu.separator().item(
            PopupMenuItem::new("清除所有标签")
                .disabled(msg_tags.is_empty())
                .on_click(move |_, window, cx| {
                    on_clear(window, cx);
                }),
        );
    }
    if let Some(on_manage) = on_manage {
        if need_sep {
            menu = menu.separator();
        }
        menu = menu.item(
            PopupMenuItem::new("管理标签…").on_click(move |_, window, cx| {
                on_manage(window, cx);
            }),
        );
    }
    menu
}

/// 稍后提醒/稍后处理菜单项回调 `(until_ts, label, window, cx)`。
pub(crate) type SnoozeMenuCallback = Rc<dyn Fn(i64, &'static str, &mut Window, &mut App)>;

/// 为「稍后提醒 / 稍后处理」弹出菜单追加预设时间项与取消项（列表右键与工具栏共用）。
pub(crate) fn append_snooze_menu_items(
    mut menu: PopupMenu,
    snoozed_until_ts: i64,
    on_snooze: SnoozeMenuCallback,
) -> PopupMenu {
    let now_ts = chrono::Local::now().timestamp();
    let options: [(&'static str, i64); 5] = [
        ("今天晚些时候", now_ts + 3 * 3600),
        ("明天", now_ts + 24 * 3600),
        ("本周末", now_ts + 3 * 24 * 3600),
        ("下周一", now_ts + 7 * 24 * 3600),
        ("自定义...", now_ts + 2 * 24 * 3600),
    ];
    for (label, until_ts) in options {
        let cb = on_snooze.clone();
        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
            cb(until_ts, label, window, cx);
        }));
    }
    if snoozed_until_ts > 0 {
        let cb = on_snooze;
        menu = menu
            .separator()
            .item(
                PopupMenuItem::new("取消稍后提醒").on_click(move |_, window, cx| {
                    cb(0, "", window, cx);
                }),
            );
    }
    menu
}

/// 构建工具栏「移动到 / 标签 / 稍后处理」动态子菜单（主阅读器与独立阅读窗共用）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_toolbar_menu(
    folders: Vec<(String, String)>,
    current_folder: String,
    available_tags: Vec<TagItem>,
    msg_tags: Vec<String>,
    on_move: ToolbarMenuItemCallback,
    on_toggle_tag: ToolbarMenuItemCallback,
    on_clear_tags: ToolbarMenuActionCallback,
    on_manage_tags: ToolbarMenuActionCallback,
) -> reader_toolbar::ToolbarMenuBuilder {
    Rc::new(move |item, mut menu, window, cx| match item {
        config::ToolbarItem::MoveTo => {
            if folders.is_empty() {
                return menu.item(PopupMenuItem::new("暂无可用文件夹").disabled(true));
            }
            for (folder_name, folder_path) in &folders {
                let is_current = *folder_path == current_folder;
                let target_path = folder_path.clone();
                let on_move = on_move.clone();
                menu = menu.item(
                    PopupMenuItem::new(folder_name.clone())
                        .disabled(is_current)
                        .when(is_current, |item| item.icon(Icon::new(IconName::Check)))
                        .on_click(move |_, window, cx| {
                            on_move(target_path.clone(), window, cx);
                        }),
                );
            }
            menu
        }
        config::ToolbarItem::Tags => append_tags_menu_items(
            menu,
            &available_tags,
            &msg_tags,
            on_toggle_tag.clone(),
            Some(on_clear_tags.clone()),
            Some(on_manage_tags.clone()),
        ),
        config::ToolbarItem::Snooze => {
            let win_handle = window.window_handle();
            let Some(app_entity) = cx
                .try_global::<crate::app::HylkiAppHandle>()
                .and_then(|h| h.0.upgrade())
            else {
                return menu.item(PopupMenuItem::new("当前无选中邮件").disabled(true));
            };
            let Some((account_id, message_id, snoozed_until_ts)) =
                app_entity.read(cx).snooze_target_for_window(win_handle)
            else {
                return menu.item(PopupMenuItem::new("当前无选中邮件").disabled(true));
            };
            let e_sn = app_entity;
            append_snooze_menu_items(
                menu,
                snoozed_until_ts,
                Rc::new(move |until_ts, label, _, cx| {
                    e_sn.update(cx, |app, cx| {
                        app.snooze_message(account_id, message_id, until_ts, label, cx);
                    });
                }),
            )
        }
        _ => menu,
    })
}

/// 48px 操作栏上的紧凑图标按钮。
pub(crate) fn action_button(id: &'static str, icon: IconName, tooltip: &'static str) -> Button {
    Button::new(id)
        .ghost()
        .compact()
        .icon(icon)
        .tooltip(tooltip)
}

/// 收件人预览文本（去空白项后以逗号重排）。
pub(crate) fn recipient_list(raw: &str) -> String {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// 提取折叠卡片用的单行正文摘要。
pub(crate) fn first_snippet_line(body_text: &str) -> String {
    body_text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}

/// 组装「查看邮件原文」展示内容（信头 + 原始纯文本 + 可选 HTML 源码）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn format_raw_source(
    rfc_message_id: &str,
    sender: &str,
    recipients: &str,
    cc: &str,
    date_display: &str,
    subject: &str,
    body_text: &str,
    body_html: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Message-ID: {}\nFrom: {}\nTo: {}\nCc: {}\nDate: {}\nSubject: {}\n",
        if rfc_message_id.trim().is_empty() {
            "(无)"
        } else {
            rfc_message_id
        },
        sender,
        if recipients.trim().is_empty() {
            "(无)"
        } else {
            recipients
        },
        if cc.trim().is_empty() { "(无)" } else { cc },
        date_display,
        subject,
    ));
    out.push_str("\n--- 纯文本正文 ---\n");
    out.push_str(body_text);
    if let Some(html) = body_html.filter(|s| !s.trim().is_empty()) {
        out.push_str("\n\n--- 原始 HTML 源码 ---\n");
        out.push_str(html);
    }
    out
}

pub(crate) fn body_loading(
    background: Hsla,
    foreground: Hsla,
    show_message: bool,
) -> gpui_kit::Div {
    let base = v_flex()
        .w_full()
        .items_center()
        .justify_center()
        .bg(background);
    if show_message {
        base.text_sm()
            .text_color(foreground)
            .child("正在加载邮件正文…")
    } else {
        base
    }
}

/// 由 `SpoofWarning` 映射到信任徽标的文案与语义色。
pub(crate) fn trust_badge_info(
    spoof: &SpoofWarning,
    p: &HylkiPalette,
) -> Option<(&'static str, Hsla)> {
    spoof.badge.map(|label| {
        let color = match spoof.trust {
            SenderTrust::Pass => p.success,
            SenderTrust::Suspicious => p.warning,
            _ => p.danger,
        };
        (label, color)
    })
}

/// 渲染发件人认证信任徽标胶囊。
pub(crate) fn render_trust_badge(label: &'static str, color: Hsla, bg: Hsla) -> gpui_kit::Div {
    div()
        .flex_shrink_0()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(color.opacity(0.45))
        .text_color(color)
        .text_xs()
        .child(SharedString::from(label))
}

/// 渲染 OpenPGP 收件解密 / 验签状态横幅（供原生阅读卡片与独立阅读窗共用）。
pub(crate) fn render_pgp_status_banner<V: 'static>(
    retry_id: impl Into<ElementId>,
    status: &kitemail_mail_core::pgp::PgpInboundStatus,
    p: &HylkiPalette,
    on_retry: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui_kit::Div {
    let is_danger =
        !status.ok || status.signature == kitemail_mail_core::pgp::PgpSignatureState::Invalid;
    let border = if is_danger {
        p.danger.opacity(0.45)
    } else {
        p.accent.opacity(0.45)
    };
    let bg = if is_danger {
        p.danger.opacity(0.10)
    } else {
        p.accent_soft()
    };
    let text_color = if is_danger { p.danger } else { p.text };

    h_flex()
        .px_3()
        .py_1p5()
        .gap_2()
        .items_center()
        .justify_between()
        .rounded(px(8.0))
        .border_1()
        .border_color(border)
        .bg(bg)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(text_color)
                .child(SharedString::from(format!("🔐 {}", status.summary))),
        )
        .when(!status.ok, |row| {
            let retry_label = if matches!(
                status.error_kind,
                Some(
                    kitemail_mail_core::pgp::PgpErrorKind::PassphraseRequired
                        | kitemail_mail_core::pgp::PgpErrorKind::BadPassphrase
                )
            ) {
                "输入口令解锁"
            } else {
                "重新解密 / 验签"
            };
            row.child(
                Button::new(retry_id)
                    .ghost()
                    .compact()
                    .label(retry_label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        on_retry(this, window, cx);
                    })),
            )
        })
}

/// 渲染发件人仿冒警告横幅。
pub(crate) fn render_spoof_banner(
    warning: String,
    p: &HylkiPalette,
    with_icon: bool,
) -> gpui_kit::Div {
    h_flex()
        .px_3()
        .py_1p5()
        .gap_2()
        .items_center()
        .rounded(px(8.0))
        .border_1()
        .border_color(p.danger.opacity(0.45))
        .bg(p.danger.opacity(0.10))
        .when(with_icon, |el| {
            el.child(
                Icon::new(IconName::TriangleAlert)
                    .with_size(px(14.0))
                    .text_color(p.danger),
            )
        })
        .child(
            div()
                .text_xs()
                .text_color(p.danger)
                .child(SharedString::from(warning)),
        )
}

/// 渲染 RFC 8098 已读回执请求/重试卡片。
pub(crate) fn render_receipt_card<V: 'static>(
    send_id: impl Into<ElementId>,
    ignore_id: impl Into<ElementId>,
    receipt_card: ReceiptCardState,
    p: &HylkiPalette,
    on_send: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    on_ignore: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui_kit::Div {
    let send_label = if receipt_card.retry {
        "重试发送"
    } else {
        "发送回执"
    };
    let title = if receipt_card.retry {
        "已读回执尚未送达（可重试）"
    } else {
        "发件人请求已读回执（RFC 8098）"
    };
    h_flex()
        .px_3()
        .py_1p5()
        .gap_2()
        .items_center()
        .justify_between()
        .rounded(px(8.0))
        .bg(p.canvas)
        .border_1()
        .border_color(p.border)
        .child(
            div()
                .text_xs()
                .text_color(p.text)
                .child(SharedString::from(title)),
        )
        .child(
            h_flex()
                .gap_1p5()
                .child(
                    Button::new(send_id)
                        .outline()
                        .compact()
                        .label(send_label)
                        .on_click(
                            cx.listener(move |this, _, window, cx| on_send(this, window, cx)),
                        ),
                )
                .child(
                    Button::new(ignore_id)
                        .ghost()
                        .compact()
                        .label("不发送")
                        .on_click(
                            cx.listener(move |this, _, window, cx| on_ignore(this, window, cx)),
                        ),
                ),
        )
}

/// 判定附件是否为日历邀请（扩展名 `.ics` 或 MIME 为 `text/calendar`，均忽略大小写）。
pub(crate) fn is_ics_attachment(att: &AttachmentMeta) -> bool {
    att.filename.to_ascii_lowercase().ends_with(".ics")
        || att.mime_type.eq_ignore_ascii_case("text/calendar")
}

/// 解析日历邀请：优先使用已由核心层提取的结构化 `invite`，仅当为空且正文包含
/// `BEGIN:VCALENDAR` 时回退解析正文文本。
pub(crate) fn resolve_detected_invite<'a>(
    invite: Option<&'a Invite>,
    body_text: &str,
) -> Option<Cow<'a, Invite>> {
    if let Some(inv) = invite {
        return Some(Cow::Borrowed(inv));
    }
    if body_text.contains("BEGIN:VCALENDAR") {
        return invite::parse(body_text).map(Cow::Owned);
    }
    None
}

/// 判定日历邀请是否具备可在线回复的有效组织者邮箱（与 `reply_to_calendar_invite` 一致）。
pub(crate) fn invite_can_reply(invite: Option<&Invite>) -> bool {
    invite.is_some_and(|inv| {
        inv.organizer.as_ref().is_some_and(|o| {
            let email = o.email.trim();
            !email.is_empty() && email.contains('@')
        })
    })
}

/// 当日历邀请 RSVP 按钮禁用时展示给用户的说明文案。
pub(crate) fn invite_disabled_reason(invite: Option<&Invite>) -> &'static str {
    if invite.is_none() {
        "暂无法在线回复此附件，请保存 .ics 后在日历应用中处理"
    } else {
        "此日程邀请缺少组织者邮箱，无法直接发送回复"
    }
}

/// 渲染日历会议邀请（`.ics`）横幅与「接受 / 暂定 / 拒绝」操作按钮（主阅读器与独立阅读窗共用）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_invite_banner<V: 'static>(
    accept_id: impl Into<ElementId>,
    tentative_id: impl Into<ElementId>,
    decline_id: impl Into<ElementId>,
    detected_invite: Option<Invite>,
    p: &HylkiPalette,
    on_reply: impl Fn(&mut V, Invite, &'static str, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui_kit::Div {
    let title = detected_invite
        .as_ref()
        .map(|i| i.summary.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "日历会议邀请 (.ics)".to_string());
    let loc = detected_invite
        .as_ref()
        .map(|i| i.location.clone())
        .unwrap_or_default();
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
    let can_reply = invite_can_reply(detected_invite.as_ref());
    let reply_disabled_reason = invite_disabled_reason(detected_invite.as_ref());
    let on_reply = Rc::new(on_reply);
    let inv_for_accept = detected_invite.clone();
    let inv_for_tentative = detected_invite.clone();
    let inv_for_decline = detected_invite;
    let on_accept = Rc::clone(&on_reply);
    let on_tentative = Rc::clone(&on_reply);
    let on_decline = on_reply;

    v_flex()
        .px_3()
        .py_2()
        .gap_1p5()
        .rounded(px(8.0))
        .bg(p.canvas)
        .border_1()
        .border_color(p.border)
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(SharedString::from(title)),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(
                            Button::new(accept_id)
                                .outline()
                                .compact()
                                .disabled(!can_reply)
                                .when(!can_reply, |b| b.tooltip(reply_disabled_reason))
                                .label("接受")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(ref inv) = inv_for_accept {
                                        on_accept(this, inv.clone(), "ACCEPTED", cx);
                                    }
                                })),
                        )
                        .child(
                            Button::new(tentative_id)
                                .outline()
                                .compact()
                                .disabled(!can_reply)
                                .when(!can_reply, |b| b.tooltip(reply_disabled_reason))
                                .label("暂定")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(ref inv) = inv_for_tentative {
                                        on_tentative(this, inv.clone(), "TENTATIVE", cx);
                                    }
                                })),
                        )
                        .child(
                            Button::new(decline_id)
                                .outline()
                                .compact()
                                .disabled(!can_reply)
                                .when(!can_reply, |b| b.tooltip(reply_disabled_reason))
                                .label("拒绝")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(ref inv) = inv_for_decline {
                                        on_decline(this, inv.clone(), "DECLINED", cx);
                                    }
                                })),
                        ),
                ),
        )
        .when(!loc.is_empty() || !org.is_empty(), |el| {
            let meta = [
                (!org.is_empty()).then(|| format!("组织者：{org}")),
                (!loc.is_empty()).then(|| format!("地点：{loc}")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
            el.child(
                div()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(SharedString::from(meta)),
            )
        })
        .when(!can_reply, |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(SharedString::from(reply_disabled_reason)),
            )
        })
}

/// 渲染被拦截远程图片的提示条。
pub(crate) fn render_remote_images_banner<V: 'static>(
    btn_id: impl Into<ElementId>,
    blocked_images: usize,
    p: &HylkiPalette,
    on_allow: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui_kit::Div {
    h_flex()
        .px_3()
        .py_1p5()
        .gap_2()
        .items_center()
        .justify_between()
        .rounded(px(8.0))
        .bg(p.accent_soft())
        .child(
            div()
                .text_xs()
                .text_color(p.text)
                .child(SharedString::from(format!(
                    "已拦截 {blocked_images} 张远程图片以保护隐私"
                ))),
        )
        .child(
            h_flex().gap_2().child(
                Button::new(btn_id)
                    .outline()
                    .compact()
                    .label("显示本次图片")
                    .on_click(cx.listener(move |this, _, window, cx| on_allow(this, window, cx))),
            ),
        )
}

/// 渲染单张附件芯片（文件名 + 大小/未下载状态 + 下载保存按钮）。
pub(crate) fn render_attachment_chip(
    btn_id: impl Into<ElementId>,
    att: &AttachmentMeta,
    max_name_width: f32,
    p: &HylkiPalette,
    on_save: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let filename = att.filename.clone();
    let size_text = config::format_bytes(att.size_bytes as u64);
    let size_label = if att.downloaded {
        size_text
    } else {
        format!("约 {size_text} · 未下载")
    };
    let save_tooltip = if att.downloaded {
        "保存附件"
    } else {
        "下载并保存附件"
    };
    h_flex()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .rounded(px(8.0))
        .border_1()
        .border_color(p.border)
        .bg(p.canvas)
        .child(
            Icon::new(IconName::Paperclip)
                .with_size(px(14.0))
                .text_color(p.text_muted),
        )
        .child(
            div()
                .text_xs()
                .max_w(px(max_name_width))
                .truncate()
                .child(SharedString::from(filename)),
        )
        .child(
            div()
                .text_xs()
                .text_color(p.text_muted)
                .child(SharedString::from(size_label)),
        )
        .child(
            Button::new(btn_id)
                .ghost()
                .compact()
                .icon(IconName::Download)
                .tooltip(save_tooltip)
                .on_click(move |_, window, cx| on_save(window, cx)),
        )
        .into_any_element()
}

/// 渲染历史引用折叠按钮与展开后的引用正文块。
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_quote_section<V: 'static>(
    btn_id: impl Into<ElementId>,
    view_id: SharedString,
    q_html: String,
    lines: usize,
    quote_expanded: bool,
    allow_remote: bool,
    body_bg: Option<Hsla>,
    body_muted: Hsla,
    accent_border: Hsla,
    font_size_px: f32,
    app_for_link: WeakEntity<HylkiApp>,
    on_toggle: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    with_tooltip: bool,
    cx: &mut Context<V>,
) -> gpui_kit::Div {
    v_flex()
        .gap_2()
        .child(
            Button::new(btn_id)
                .outline()
                .compact()
                .label(SharedString::from(if quote_expanded {
                    format!("▾ 隐藏引用内容 ({lines} 行)")
                } else {
                    format!("⋯ 显示引用内容 ({lines} 行)")
                }))
                .on_click(cx.listener(move |this, _, window, cx| on_toggle(this, window, cx))),
        )
        .when(quote_expanded, |c| {
            let tv = TextView::html(view_id, q_html)
                .selectable(true)
                .image_source(move |uri| crate::webview_host::mail_image_source(uri, allow_remote))
                .on_link_click(move |url, event, _, cx| {
                    HylkiApp::open_clicked_mail_link(&app_for_link, url, event, cx);
                })
                .when(with_tooltip, |tv| {
                    tv.link_tooltip(|url, _, cx| {
                        let url = url.clone();
                        cx.new(move |_| LinkPreviewTooltip { url: url.clone() })
                            .into()
                    })
                });
            c.child(
                div()
                    .pl_3()
                    .when_some(body_bg, |el, bg| el.bg(bg))
                    .border_l_2()
                    .border_color(accent_border)
                    .text_color(body_muted)
                    .text_size(px(font_size_px))
                    .child(tv),
            )
        })
}

/// `.link-preview` 链接悬停预览牌视图（对齐 `src/styles.css:1747-1754`）。
pub(crate) struct LinkPreviewTooltip {
    pub(crate) url: SharedString,
}

impl Render for LinkPreviewTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .bg(black().opacity(0.84))
            .text_color(hsla(0.0, 0.0, 1.0, 1.0))
            .px_2p5()
            .py_1()
            .rounded(px(6.0))
            .text_xs()
            .max_w(px(480.0))
            .truncate()
            .child(self.url.clone())
    }
}

#[cfg(windows)]
pub(crate) fn render_webview_snapshot(
    snapshot: crate::webview_host::PopupSnapshot,
    scale_factor: f32,
    height_px: Option<f32>,
) -> AnyElement {
    use gpui_kit::StyledImage as _;

    let img_el = if let Some((ox, oy, w, h)) = snapshot.clipped_rect_px {
        gpui_kit::img(snapshot.image)
            .absolute()
            .left(px(ox as f32 / scale_factor))
            .top(px(oy as f32 / scale_factor))
            .w(px(w as f32 / scale_factor))
            .h(px(h as f32 / scale_factor))
            .object_fit(gpui_kit::ObjectFit::Fill)
    } else {
        gpui_kit::img(snapshot.image)
            .absolute()
            .inset_0()
            .size_full()
            .object_fit(gpui_kit::ObjectFit::Fill)
    };
    div()
        .relative()
        .overflow_hidden()
        .w_full()
        .when_some(height_px, |el, h| el.h(px(h)))
        .when(height_px.is_none(), |el| el.flex_1().min_h_0())
        .child(img_el)
        .into_any_element()
}

#[cfg(windows)]
pub(crate) fn compute_webview_rects(
    bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
    window: &Window,
    reserved_bottom: f32,
) -> (
    windows::Win32::Foundation::RECT,
    windows::Win32::Foundation::RECT,
) {
    let scale = window.scale_factor();
    let rect = windows::Win32::Foundation::RECT {
        left: (bounds.origin.x.as_f32() * scale).round() as i32,
        top: (bounds.origin.y.as_f32() * scale).round() as i32,
        right: ((bounds.origin.x + bounds.size.width).as_f32() * scale).round() as i32,
        bottom: ((bounds.origin.y + bounds.size.height).as_f32() * scale).round() as i32,
    };
    let mask = window.content_mask().bounds;
    let mut clip = windows::Win32::Foundation::RECT {
        left: (mask.origin.x.as_f32() * scale).round() as i32,
        top: (mask.origin.y.as_f32() * scale).round() as i32,
        right: ((mask.origin.x + mask.size.width).as_f32() * scale).round() as i32,
        bottom: ((mask.origin.y + mask.size.height).as_f32() * scale).round() as i32,
    };
    if reserved_bottom > 0.0 {
        let max_bottom =
            ((window.viewport_size().height.as_f32() - reserved_bottom) * scale).round() as i32;
        clip.bottom = clip.bottom.min(max_bottom);
    }
    (rect, clip)
}

/// 统一渲染 WebView2 正文容器槽位（浮层让位期间以快照顶替，正常态同步矩形边界与可见性）。
#[cfg(windows)]
pub(crate) fn render_webview_slot(
    host: Rc<crate::webview_host::WebViewHost>,
    visible: bool,
    scale_factor: f32,
    reserved_bottom: Option<f32>,
    show_snapshot: bool,
) -> AnyElement {
    if show_snapshot {
        if let Some(snapshot) = host.popup_snapshot() {
            return render_webview_snapshot(snapshot, scale_factor, None);
        }
    }
    let (version, _) = host.load_status();
    gpui_kit::canvas(
        move |bounds, window, cx| {
            let (rect, clip) =
                compute_webview_rects(bounds, window, reserved_bottom.unwrap_or(0.0));
            cx.defer(move |_| {
                if host.load_status() == (version, BodyView::Html) {
                    if reserved_bottom.is_some() {
                        host.set_clipped_bounds(rect, clip);
                    } else {
                        host.set_bounds(rect);
                    }
                    host.set_visible(visible);
                }
            });
        },
        |_, _, _, _| {},
    )
    .flex_1()
    .min_h_0()
    .w_full()
    .into_any_element()
}

/// WebView2 宿主生命周期与浮层让位控制器（供独立阅读窗及主阅读器复用）。
#[derive(Default)]
pub(crate) struct WebViewController {
    pub(crate) host: Option<Rc<crate::webview_host::WebViewHost>>,
    pub(crate) appearance: Option<(crate::webview_host::DocumentAppearance, bool)>,
    pub(crate) popup_open: bool,
}

impl WebViewController {
    pub(crate) fn set_popup_open(&mut self, open: bool, base_visible: bool) {
        if open == self.popup_open {
            return;
        }
        self.popup_open = open;
        #[cfg(windows)]
        if let Some(host) = self.host.clone() {
            let restore_visible = !open && base_visible && host.load_status().1 == BodyView::Html;
            host.set_popup_open(open, restore_visible);
        }
    }

    pub(crate) fn hide_if_inactive<V: 'static>(
        &self,
        body_view: BodyView,
        window: &Window,
        cx: &mut Context<V>,
    ) {
        if let Some(host) = self
            .host
            .clone()
            .filter(|_| body_view != BodyView::Html || self.popup_open)
        {
            cx.defer_in(window, move |_, _, _| host.set_visible(false));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_case_insensitive_ranges_handles_ascii_and_unicode() {
        assert_eq!(
            find_case_insensitive_ranges("Hello World, hello hylki!", "hello"),
            vec![0..5, 13..18]
        );
        assert!(find_case_insensitive_ranges("abc", "").is_empty());

        // 带变音符号的拉丁字母与西里尔字母
        let text = "Café Über Привет мир CAFÉ";
        let cafe = find_case_insensitive_ranges(text, "café");
        assert_eq!(cafe.len(), 2);
        assert_eq!(&text[cafe[0].clone()], "Café");
        assert_eq!(&text[cafe[1].clone()], "CAFÉ");

        let privet = find_case_insensitive_ranges(text, "привет");
        assert_eq!(privet.len(), 1);
        assert_eq!(&text[privet[0].clone()], "Привет");

        let uber = find_case_insensitive_ranges(text, "üBER");
        assert_eq!(uber.len(), 1);
        assert_eq!(&text[uber[0].clone()], "Über");
    }

    #[test]
    fn find_case_insensitive_ranges_handles_utf8_byte_length_changes() {
        // Kelvin 符号 'K' (U+212A, 3 bytes) -> 'k' (1 byte)
        let kelvin = "10 K and k";
        let ranges = find_case_insensitive_ranges(kelvin, "k");
        assert_eq!(ranges.len(), 2);
        assert_eq!(&kelvin[ranges[0].clone()], "K");
        assert_eq!(&kelvin[ranges[1].clone()], "k");

        // 土耳其语大写的带点 I 'İ' (U+0130, 2 bytes) -> "i\u{307}" (3 bytes)
        let turkish = "İstanbul city";
        let full = find_case_insensitive_ranges(turkish, "İstanbul");
        assert_eq!(full.len(), 1);
        assert_eq!(&turkish[full[0].clone()], "İstanbul");

        // 部分折叠片断不应产生非法字节切片
        let partial = find_case_insensitive_ranges(turkish, "i");
        assert_eq!(partial.len(), 1);
        assert_eq!(&turkish[partial[0].clone()], "i");
    }

    #[test]
    fn first_snippet_line_skips_blank_lines() {
        assert_eq!(first_snippet_line("\n  \n  你好世界  \n第二行"), "你好世界");
        assert_eq!(first_snippet_line("   \n\t "), "");
    }

    #[test]
    fn format_raw_source_includes_headers_and_optional_html() {
        let raw = format_raw_source(
            "<id@example.com>",
            "Alice <a@example.com>",
            "b@example.com",
            "c@example.com",
            "10:00",
            "主题",
            "纯文本正文",
            Some("<p>HTML正文</p>"),
        );
        assert!(raw.contains("Message-ID: <id@example.com>"));
        assert!(raw.contains("From: Alice <a@example.com>"));
        assert!(raw.contains("To: b@example.com"));
        assert!(raw.contains("Cc: c@example.com"));
        assert!(raw.contains("Subject: 主题"));
        assert!(raw.contains("纯文本正文"));
        assert!(raw.contains("<p>HTML正文</p>"));
    }

    #[test]
    fn resolve_detected_invite_prefers_structured_and_checks_organizer() {
        let parsed = invite::parse(
            "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nSUMMARY:Body Event\nORGANIZER:mailto:org@example.com\nEND:VEVENT\nEND:VCALENDAR",
        )
        .unwrap();
        let structured = Invite {
            summary: "Attachment Event".to_string(),
            organizer: Some(invite::InvitePerson {
                name: "Alice".to_string(),
                email: "alice@example.com".to_string(),
                status: String::new(),
                rsvp: false,
                resource: false,
            }),
            ..parsed.clone()
        };

        let body_with_ics =
            "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nSUMMARY:Body Event\nORGANIZER:mailto:org@example.com\nEND:VEVENT\nEND:VCALENDAR";
        let resolved = resolve_detected_invite(Some(&structured), body_with_ics).unwrap();
        assert_eq!(resolved.summary, "Attachment Event");
        assert!(invite_can_reply(Some(resolved.as_ref())));

        let fallback = resolve_detected_invite(None, body_with_ics).unwrap();
        assert_eq!(fallback.summary, "Body Event");

        assert!(resolve_detected_invite(None, "no calendar here").is_none());
        assert!(!invite_can_reply(None));
        assert_eq!(
            invite_disabled_reason(None),
            "暂无法在线回复此附件，请保存 .ics 后在日历应用中处理"
        );

        let no_org = Invite {
            organizer: None,
            ..structured
        };
        assert!(!invite_can_reply(Some(&no_org)));
        assert_eq!(
            invite_disabled_reason(Some(&no_org)),
            "此日程邀请缺少组织者邮箱，无法直接发送回复"
        );
    }

    #[test]
    fn is_ics_attachment_matches_extension_and_text_calendar_mime() {
        let by_ext = AttachmentMeta {
            id: 1,
            filename: "invite.ICS".to_string(),
            mime_type: "application/octet-stream".to_string(),
            size_bytes: 100,
            downloaded: false,
        };
        let by_mime = AttachmentMeta {
            id: 2,
            filename: "calendar_part".to_string(),
            mime_type: "Text/Calendar".to_string(),
            size_bytes: 100,
            downloaded: false,
        };
        let plain = AttachmentMeta {
            id: 3,
            filename: "notes.txt".to_string(),
            mime_type: "text/plain".to_string(),
            size_bytes: 100,
            downloaded: true,
        };
        assert!(is_ics_attachment(&by_ext));
        assert!(is_ics_attachment(&by_mime));
        assert!(!is_ics_attachment(&plain));
    }

    #[test]
    fn resolve_reader_body_uses_cache_on_matching_inputs() {
        let input = ReaderBodyInput {
            body_view_is_native: true,
            show_raw_source: false,
            prefer_plain: true,
            block_remote_images: true,
            clean_links: true,
            need_body_or_blocked_count: true,
            need_native_parts: true,
            rfc_message_id: "<1@test>",
            sender: "a@b.com",
            recipients: "c@d.com",
            cc: "",
            formatted_date: "10:00",
            subject: "Subj",
            body_text: "Hello\n\nOn Mon, Jan 1, Alice wrote:\n> quoted line\n> second line",
            body_html: None,
        };
        let (main1, quoted1, blocked1, new_entry) = resolve_reader_body(None, &input);
        assert_eq!(blocked1, 0);
        assert!(main1.contains("Hello"));
        assert!(quoted1.is_some());
        let cached = new_entry.expect("first miss should produce cache entry");

        let (main2, quoted2, blocked2, second_entry) = resolve_reader_body(Some(&cached), &input);
        assert!(second_entry.is_none(), "second call should hit cache");
        assert_eq!(main1, main2);
        assert_eq!(quoted1, quoted2);
        assert_eq!(blocked2, 0);
    }
}
