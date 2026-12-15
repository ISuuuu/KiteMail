//! 独立偏好设置窗口可复用控件（libadwaita 分组卡片、行高亮、下拉选择、3 列双态主题画廊）。

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, rgb, AnyElement, App, ClipboardItem, Context, ElementId, Entity, FontWeight, Hsla,
    InteractiveElement, IntoElement, ParentElement, ScrollAnchor, SharedString,
    StatefulInteractiveElement, Styled, Window,
};

use crate::app::HylkiApp;
use crate::theme::{self, HylkiPalette, THEME_LIST};
use crate::ui::preferences::SettingsWindow;

thread_local! {
    /// `apply_search_hit_immediate` 置位：下一次设置页渲染需滚动到高亮行。
    static SEARCH_SCROLL_PENDING: Cell<bool> = const { Cell::new(false) };
    /// 本帧渲染中待挂到高亮行上的滚动锚点（由 `render_tab` 装载、`setting_row` 消费）。
    static SEARCH_SCROLL_ANCHOR: RefCell<Option<ScrollAnchor>> = const { RefCell::new(None) };
}

/// 搜索结果跳转后请求下一次渲染自动滚动到高亮行（对齐 Linux 版搜索定位行为）。
pub(crate) fn request_search_scroll() {
    SEARCH_SCROLL_PENDING.with(|f| f.set(true));
}

/// 渲染前领取「本帧需要滚动」标志；仅 `render_tab` 调用一次。
pub(crate) fn take_search_scroll_pending() -> bool {
    SEARCH_SCROLL_PENDING.with(|f| f.replace(false))
}

/// 把滚动锚点交给本帧渲染：`setting_row` 高亮时领取并挂到自身。
pub(crate) fn arm_search_scroll_anchor(anchor: Option<ScrollAnchor>) {
    SEARCH_SCROLL_ANCHOR.with(|c| *c.borrow_mut() = anchor);
}

/// `setting_row` 与外观卡片高亮时领取锚点挂到自身，供渲染帧记录行位置。
pub(crate) fn take_search_scroll_anchor() -> Option<ScrollAnchor> {
    SEARCH_SCROLL_ANCHOR.with(|c| c.borrow_mut().take())
}

/// 锚点是否已被高亮行消费（被消费才会真正执行滚动）。
pub(crate) fn search_scroll_anchor_consumed() -> bool {
    SEARCH_SCROLL_ANCHOR.with(|c| c.borrow().is_none())
}

/// 窄窗自动折叠为单栏导航的宽度阈值（对齐 Linux 版 640px）。
pub(crate) const NARROW_BREAKPOINT: f32 = 640.0;
/// 通用设置卡片组最大宽度（统一 640px）。
pub(crate) const CARD_MAX_WIDTH: f32 = 640.0;
/// 宽卡片页面最大宽度（与 `CARD_MAX_WIDTH` 统一为 640px）。
pub(crate) const CARDS_WIDE_MAX_WIDTH: f32 = 640.0;
/// 搜索结果定位后行背景高亮持续时间（对齐 Linux 版 1.6s）。
pub(crate) const SEARCH_HIGHLIGHT_MS: u64 = 1600;

/// Libadwaita 风格分组卡片容器：分组标题 + 可选说明位于卡片外侧，`12px` 圆角白底卡片内用 `1px` 细线分隔行。
pub(crate) fn setting_group(
    title: impl Into<SharedString>,
    description: Option<&str>,
    max_w: f32,
    rows: Vec<AnyElement>,
    p: &HylkiPalette,
) -> AnyElement {
    let total = rows.len();
    let card = if total > 0 {
        let mut card = v_flex()
            .w_full()
            .bg(p.surface_raised)
            .border_1()
            .border_color(p.border)
            .rounded(px(12.0))
            .overflow_hidden();

        for (idx, row) in rows.into_iter().enumerate() {
            card = card.child(row);
            if idx + 1 < total {
                card = card.child(div().w_full().h(px(1.0)).bg(p.border));
            }
        }
        Some(card)
    } else {
        None
    };

    v_flex()
        .w_full()
        .max_w(px(max_w))
        .gap_1p5()
        .child(
            div()
                .px_1()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(title.into()),
        )
        .when_some(description, |el, desc| {
            el.child(
                div()
                    .px_1()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(SharedString::from(desc.to_string())),
            )
        })
        .when_some(card, |el, card| el.child(card))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn setting_row_inner(
    row_id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    description: Option<&str>,
    right_control: AnyElement,
    disabled: bool,
    interactive_hover: bool,
    highlighted: bool,
    p: &HylkiPalette,
) -> AnyElement {
    let highlight_bg = p.accent.opacity(0.18);
    let hover_bg = p.surface.opacity(0.65);
    let label_color = if disabled { p.text_muted } else { p.text };
    let desc_color = if disabled {
        p.text_muted.opacity(0.65)
    } else {
        p.text_muted
    };

    h_flex()
        .id(row_id)
        .w_full()
        .min_h(px(52.0))
        .px_4()
        .py_2p5()
        .gap_3()
        .items_center()
        .justify_between()
        .when(highlighted, |el| {
            // 搜索跳转来的高亮行挂上滚动锚点：渲染帧记录行位置后由
            // `render_tab` 调 `scroll_to` 把该行滚进视口（对齐 Linux 版 reveal）。
            el.anchor_scroll(take_search_scroll_anchor())
                .bg(highlight_bg)
        })
        .when(!highlighted && !disabled && interactive_hover, |el| {
            el.hover(move |s| s.bg(hover_bg))
        })
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(label_color)
                        .child(label.into()),
                )
                .when_some(description, |el, desc| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(desc_color)
                            .child(SharedString::from(desc.to_string())),
                    )
                }),
        )
        .child(
            div()
                .flex_shrink_0()
                .when(disabled, |el| el.opacity(0.65))
                .child(right_control),
        )
        .into_any_element()
}

/// 分组卡片内的标准设置行：左侧标题 + 可选副标题，右侧控件，支持搜索命中 `1.6s` 柔和强调底色。
pub(crate) fn setting_row(
    row_id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    description: Option<&str>,
    right_control: AnyElement,
    disabled: bool,
    highlighted: bool,
    p: &HylkiPalette,
) -> AnyElement {
    setting_row_inner(
        row_id,
        label,
        description,
        right_control,
        disabled,
        !disabled,
        highlighted,
        p,
    )
}

/// 分组卡片内的只读键值信息行（如数据目录、版本信息）。
pub(crate) fn info_row(
    row_id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    highlighted: bool,
    p: &HylkiPalette,
) -> AnyElement {
    let value_widget = div()
        .max_w(px(340.0))
        .min_w_0()
        .truncate()
        .text_xs()
        .text_color(p.text_muted)
        .child(value.into())
        .into_any_element();
    setting_row_inner(
        row_id,
        label,
        None,
        value_widget,
        false,
        false,
        highlighted,
        p,
    )
}

/// 带复制按钮的只读信息行（右侧为截断文本 + 小号复制按钮，点击写入剪贴板）。
#[allow(dead_code)]
pub(crate) fn copyable_info_row(
    row_id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    highlighted: bool,
    p: &HylkiPalette,
) -> AnyElement {
    let row_id: ElementId = row_id.into();
    let copy_btn_id = ElementId::Name(format!("{row_id:?}-copy").into());
    let value: SharedString = value.into();
    let copy_text = value.to_string();

    let right_widget = h_flex()
        .items_center()
        .gap_1p5()
        .child(
            div()
                .max_w(px(310.0))
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(p.text_muted)
                .child(value),
        )
        .child(
            Button::new(copy_btn_id)
                .ghost()
                .compact()
                .xsmall()
                .icon(IconName::Copy)
                .tooltip(tooltip)
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                }),
        )
        .into_any_element();

    setting_row_inner(
        row_id,
        label,
        None,
        right_widget,
        false,
        false,
        highlighted,
        p,
    )
}

/// 标准布尔开关控件，回调时保证写盘并刷新 UI。
pub(crate) fn bool_switch(
    id: &'static str,
    checked: bool,
    disabled: bool,
    on_toggle: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    Switch::new(id)
        .checked(checked)
        .disabled(disabled)
        .on_click(move |next: &bool, window, cx| {
            on_toggle(*next, window, cx);
        })
        .into_any_element()
}

/// 静态选项下拉按钮（对齐 Linux 版 ComboRow）。
pub(crate) fn combo_button<T: Copy + PartialEq + 'static>(
    id: impl Into<ElementId>,
    current_label: impl Into<SharedString>,
    options: &'static [(&'static str, T)],
    current: T,
    disabled: bool,
    on_select: impl Fn(T, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let handler = Arc::new(on_select);
    Button::new(id)
        .outline()
        .compact()
        .max_w(px(260.0))
        .disabled(disabled)
        .label(current_label.into())
        .icon(IconName::ChevronDown)
        .dropdown_menu(move |mut menu, _, _| {
            for (label, value) in options {
                let value = *value;
                let h = Arc::clone(&handler);
                menu = menu.item(
                    PopupMenuItem::new(*label)
                        .checked(value == current)
                        .on_click(move |_, window, cx| {
                            h(value, window, cx);
                        }),
                );
            }
            menu
        })
        .into_any_element()
}

/// 动态选项下拉按钮（例如默认发件人列表）。
pub(crate) fn combo_button_dynamic(
    id: &'static str,
    current_label: impl Into<SharedString>,
    options: Vec<(SharedString, String)>,
    current: String,
    disabled: bool,
    on_select: impl Fn(String, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let handler = Arc::new(on_select);
    Button::new(id)
        .outline()
        .compact()
        .max_w(px(260.0))
        .disabled(disabled)
        .label(current_label.into())
        .icon(IconName::ChevronDown)
        .dropdown_menu(move |mut menu, _, _| {
            for (label, value) in &options {
                let checked = *value == current;
                let value_cloned = value.clone();
                let h = Arc::clone(&handler);
                menu = menu.item(PopupMenuItem::new(label.clone()).checked(checked).on_click(
                    move |_, window, cx| {
                        h(value_cloned.clone(), window, cx);
                    },
                ));
            }
            menu
        })
        .into_any_element()
}

/// 单个 `70×50` 双态窗口缩略图：严格复刻 Linux 版 `theme_picker.rs`（`11px` 顶栏 + `24px` 侧栏 + 内容卡 + 强调色按钮）。
fn theme_mini_window(pal: &HylkiPalette) -> AnyElement {
    let sidebar_w = 22.0;
    v_flex()
        .w(px(70.0))
        .h(px(50.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(pal.border)
        .bg(pal.canvas)
        .overflow_hidden()
        .child(
            h_flex()
                .h(px(11.0))
                .px(px(5.0))
                .bg(pal.sidebar)
                .border_b_1()
                .border_color(pal.border)
                .items_center()
                .justify_end()
                .gap(px(2.5))
                .child(
                    div()
                        .w(px(3.0))
                        .h(px(3.0))
                        .rounded_full()
                        .bg(pal.text_muted.opacity(0.45)),
                )
                .child(
                    div()
                        .w(px(3.0))
                        .h(px(3.0))
                        .rounded_full()
                        .bg(pal.text_muted.opacity(0.45)),
                )
                .child(
                    div()
                        .w(px(3.0))
                        .h(px(3.0))
                        .rounded_full()
                        .bg(pal.text_muted.opacity(0.65)),
                ),
        )
        .child(
            h_flex()
                .flex_1()
                .min_h_0()
                .p(px(4.0))
                .gap(px(4.0))
                .child(
                    v_flex()
                        .w(px(sidebar_w))
                        .h_full()
                        .gap(px(3.0))
                        .child(
                            div()
                                .w_full()
                                .h(px(7.0))
                                .rounded(px(3.0))
                                .bg(pal.accent_soft()),
                        )
                        .child(
                            div()
                                .w(px(14.0))
                                .h(px(3.0))
                                .rounded(px(1.5))
                                .bg(pal.text_muted.opacity(0.35)),
                        )
                        .child(
                            div()
                                .w(px(16.0))
                                .h(px(3.0))
                                .rounded(px(1.5))
                                .bg(pal.text_muted.opacity(0.25)),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .h_full()
                        .rounded(px(4.0))
                        .bg(pal.surface_raised)
                        .border_1()
                        .border_color(pal.border)
                        .p(px(4.0))
                        .justify_between()
                        .child(
                            v_flex()
                                .gap(px(2.5))
                                .child(
                                    div()
                                        .w(px(22.0))
                                        .h(px(3.0))
                                        .rounded(px(1.5))
                                        .bg(pal.text.opacity(0.70)),
                                )
                                .child(
                                    div()
                                        .w(px(16.0))
                                        .h(px(3.0))
                                        .rounded(px(1.5))
                                        .bg(pal.text_muted.opacity(0.40)),
                                ),
                        )
                        .child(
                            h_flex().justify_end().child(
                                div().w(px(12.0)).h(px(5.0)).rounded(px(2.5)).bg(pal.accent),
                            ),
                        ),
                ),
        )
        .into_any_element()
}

/// 3 列双态（浅色 + 深色预览窗）主题画廊（对齐 Linux 顺序：`经典蓝 / 子夜 / 海潮 / 玫瑰 / 大地 / 森林`）。
pub(crate) fn theme_gallery(
    active_theme_id: &str,
    highlighted: bool,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    _cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let normalized_theme_id = theme::static_theme_id(active_theme_id);
    let mut rows = v_flex().gap_2p5().w_full();
    for chunk in THEME_LIST.chunks(3) {
        let mut row = h_flex().gap_2p5().w_full();
        for (id, label) in chunk {
            let theme_id = *id;
            let selected = normalized_theme_id == theme_id;
            let light_pal = theme::palette_for(theme_id, false);
            let dark_pal = theme::palette_for(theme_id, true);
            let app_for_click = app_entity.clone();
            let card_bg = if selected {
                p.accent.opacity(0.10)
            } else {
                p.surface
            };
            let border_color = if selected {
                p.accent
            } else {
                p.border.opacity(0.5)
            };
            let hover_bg = p.surface.opacity(0.75);

            row = row.child(
                v_flex()
                    .id(SharedString::from(format!("theme-card-{theme_id}")))
                    .flex_1()
                    .min_w_0()
                    .p_2p5()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(card_bg)
                    .border_2()
                    .border_color(border_color)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(move |_, _, cx| {
                        app_for_click.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |prefs| {
                                prefs.theme_id = theme_id.to_string();
                            });
                        });
                    })
                    .child(
                        h_flex()
                            .justify_center()
                            .items_center()
                            .gap_1p5()
                            .child(theme_mini_window(&light_pal))
                            .child(theme_mini_window(&dark_pal)),
                    )
                    .child(
                        h_flex()
                            .justify_center()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if selected { p.accent } else { p.text })
                                    .child(SharedString::from(*label)),
                            )
                            .when(selected, |el| {
                                el.child(Icon::new(IconName::Check).xsmall().text_color(p.accent))
                            }),
                    ),
            );
        }
        rows = rows.child(row);
    }

    v_flex()
        .id("pref-theme-gallery")
        .w_full()
        .max_w(px(CARDS_WIDE_MAX_WIDTH))
        .gap_1p5()
        .when(highlighted, |el| {
            el.anchor_scroll(take_search_scroll_anchor())
                .rounded(px(12.0))
                .bg(p.accent.opacity(0.14))
        })
        .child(
            div()
                .px_1()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child("主题配色"),
        )
        .child(
            div()
                .px_1()
                .text_xs()
                .text_color(p.text_muted)
                .child("点击卡片即时切换主窗口与设置窗口的界面与按钮强调色"),
        )
        .child(
            div()
                .w_full()
                .p_3()
                .rounded(px(12.0))
                .bg(p.surface_raised)
                .border_1()
                .border_color(p.border)
                .child(rows),
        )
        .into_any_element()
}

pub(crate) fn lookup_label<'a, T: PartialEq>(
    options: &[(&'a str, T)],
    current: &T,
    fallback: &'a str,
) -> &'a str {
    options
        .iter()
        .find(|(_, v)| v == current)
        .map(|(l, _)| *l)
        .unwrap_or(fallback)
}

pub(crate) fn is_hit(win: &SettingsWindow, row_id: &str) -> bool {
    win.highlighted_row_id == Some(row_id)
}

/// WP-05：布尔偏好开关行的通用构造（读取当前值 + 写回偏好并落盘）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn prefs_switch_row(
    app_entity: &Entity<HylkiApp>,
    switch_id: &'static str,
    label: impl Into<SharedString>,
    description: Option<&str>,
    value: bool,
    disabled: bool,
    highlighted: bool,
    set: impl Fn(&mut kitemail_mail_core::config::AppPreferences, bool) + 'static,
    p: &HylkiPalette,
) -> AnyElement {
    let app = app_entity.clone();
    setting_row(
        SharedString::from(format!("{switch_id}-row")),
        label,
        description,
        bool_switch(switch_id, value, disabled, move |val, _, cx| {
            app.update(cx, |app, cx| {
                app.mutate_preferences(cx, |p| set(p, val));
            });
        }),
        disabled,
        highlighted,
        p,
    )
}

type DismissHandler = Arc<dyn Fn(&mut Window, &mut App) + 'static>;

fn render_feedback_banner_inner(
    fb: Option<&(bool, SharedString)>,
    dismiss: Option<(ElementId, DismissHandler)>,
    p: &HylkiPalette,
) -> Option<AnyElement> {
    let (ok, msg) = fb?;
    let fg = if *ok { p.accent } else { p.danger };
    let border = if *ok {
        p.accent.opacity(0.45)
    } else {
        p.danger.opacity(0.45)
    };
    let bg = if *ok {
        p.accent_soft()
    } else {
        p.danger.opacity(0.10)
    };
    let icon = if *ok {
        IconName::CircleCheck
    } else {
        IconName::CircleX
    };

    Some(
        h_flex()
            .w_full()
            .px_3()
            .py_2()
            .gap_2()
            .items_center()
            .justify_between()
            .rounded(px(8.0))
            .border_1()
            .border_color(border)
            .bg(bg)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(icon).small().flex_shrink_0().text_color(fg))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(fg)
                            .child(msg.clone()),
                    ),
            )
            .when_some(dismiss, |el, (dismiss_id, on_dismiss)| {
                el.child(
                    Button::new(dismiss_id)
                        .ghost()
                        .compact()
                        .xsmall()
                        .icon(IconName::Close)
                        .tooltip("关闭提示")
                        .on_click(move |_, window, cx| {
                            on_dismiss(window, cx);
                        }),
                )
            })
            .into_any_element(),
    )
}

pub(crate) fn feedback_banner(
    fb: Option<&(bool, SharedString)>,
    p: &HylkiPalette,
) -> Option<AnyElement> {
    render_feedback_banner_inner(fb, None, p)
}

#[allow(dead_code)]
pub(crate) fn feedback_banner_dismissible(
    id: impl Into<ElementId>,
    fb: Option<&(bool, SharedString)>,
    p: &HylkiPalette,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> Option<AnyElement> {
    render_feedback_banner_inner(fb, Some((id.into(), Arc::new(on_dismiss))), p)
}

pub(crate) fn empty_row(text: &str, p: &HylkiPalette) -> AnyElement {
    v_flex()
        .w_full()
        .px_4()
        .py_6()
        .items_center()
        .justify_center()
        .child(
            div()
                .text_xs()
                .text_color(p.text_muted)
                .child(SharedString::from(text.to_string())),
        )
        .into_any_element()
}

#[allow(dead_code)]
pub(crate) fn empty_state_row(
    icon: IconName,
    title: &str,
    subtitle: Option<&str>,
    p: &HylkiPalette,
) -> AnyElement {
    v_flex()
        .w_full()
        .px_4()
        .py_6()
        .gap_1p5()
        .items_center()
        .justify_center()
        .child(
            Icon::new(icon)
                .with_size(px(20.0))
                .text_color(p.text_muted.opacity(0.7)),
        )
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_muted)
                .child(SharedString::from(title.to_string())),
        )
        .when_some(subtitle, |el, sub| {
            el.child(
                div()
                    .text_xs()
                    .text_color(p.text_muted.opacity(0.8))
                    .child(SharedString::from(sub.to_string())),
            )
        })
        .into_any_element()
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BadgeTone {
    Accent,
    Muted,
    Success,
    Warning,
    Danger,
}

#[allow(dead_code)]
pub(crate) fn status_badge(
    text: impl Into<SharedString>,
    tone: BadgeTone,
    p: &HylkiPalette,
) -> AnyElement {
    let (bg, fg, border) = match tone {
        BadgeTone::Accent => (p.accent_soft(), p.accent, p.accent.opacity(0.28)),
        BadgeTone::Muted => (p.surface, p.text_muted, p.border),
        BadgeTone::Success => {
            let c = Hsla::from(rgb(0x2e_a0_43));
            (c.opacity(0.14), c, c.opacity(0.32))
        }
        BadgeTone::Warning => {
            let c = Hsla::from(rgb(0xd9_77_06));
            (c.opacity(0.14), c, c.opacity(0.32))
        }
        BadgeTone::Danger => (p.danger.opacity(0.12), p.danger, p.danger.opacity(0.32)),
    };
    div()
        .flex_shrink_0()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(text.into())
        .into_any_element()
}

#[allow(dead_code)]
pub(crate) fn segmented_control<T: Copy + PartialEq + 'static>(
    id_prefix: &'static str,
    options: &[(&'static str, Option<IconName>, T)],
    current: T,
    disabled: bool,
    p: &HylkiPalette,
    on_select: impl Fn(T, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let handler = Arc::new(on_select);
    let mut track = h_flex()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(8.0))
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .when(disabled, |el| el.opacity(0.55));

    for (idx, (label, icon, value)) in options.iter().enumerate() {
        let value = *value;
        let selected = value == current;
        let h = Arc::clone(&handler);
        let fg = if selected { p.accent } else { p.text_muted };
        let hover_bg = p.surface_raised.opacity(0.65);

        track = track.child(
            h_flex()
                .id((id_prefix, idx))
                .px_2p5()
                .py_1()
                .gap_1()
                .items_center()
                .rounded(px(6.0))
                .when(selected, |el| el.bg(p.accent_soft()))
                .when(!selected && !disabled, |el| {
                    el.hover(move |s| s.bg(hover_bg))
                })
                .when(!disabled, |el| {
                    el.cursor_pointer().on_click(move |_, window, cx| {
                        h(value, window, cx);
                    })
                })
                .when_some(*icon, |el, ic| {
                    el.child(Icon::new(ic).xsmall().text_color(fg))
                })
                .child(
                    div()
                        .text_xs()
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(fg)
                        .child(SharedString::from(*label)),
                ),
        );
    }

    track.into_any_element()
}

#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn stepper_control(
    id_prefix: &'static str,
    display: impl Into<SharedString>,
    can_dec: bool,
    can_inc: bool,
    show_reset: bool,
    disabled: bool,
    p: &HylkiPalette,
    on_dec: impl Fn(&mut Window, &mut App) + 'static,
    on_inc: impl Fn(&mut Window, &mut App) + 'static,
    on_reset: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    h_flex()
        .items_center()
        .gap_1p5()
        .child(
            Button::new((id_prefix, 0u32))
                .outline()
                .compact()
                .xsmall()
                .icon(IconName::Minus)
                .disabled(disabled || !can_dec)
                .on_click(move |_, window, cx| {
                    on_dec(window, cx);
                }),
        )
        .child(
            div()
                .min_w(px(52.0))
                .px_2()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if disabled { p.text_muted } else { p.text })
                .text_center()
                .child(display.into()),
        )
        .child(
            Button::new((id_prefix, 1u32))
                .outline()
                .compact()
                .xsmall()
                .icon(IconName::Plus)
                .disabled(disabled || !can_inc)
                .on_click(move |_, window, cx| {
                    on_inc(window, cx);
                }),
        )
        .when(show_reset, |el| {
            el.child(
                Button::new((id_prefix, 2u32))
                    .ghost()
                    .compact()
                    .xsmall()
                    .label("重置")
                    .disabled(disabled)
                    .on_click(move |_, window, cx| {
                        on_reset(window, cx);
                    }),
            )
        })
        .into_any_element()
}

#[allow(dead_code)]
pub(crate) fn labeled_field(
    label: impl Into<SharedString>,
    hint: Option<&str>,
    control: AnyElement,
    p: &HylkiPalette,
) -> AnyElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_muted)
                .child(label.into()),
        )
        .child(control)
        .when_some(hint, |el, h| {
            el.child(
                div()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(SharedString::from(h.to_string())),
            )
        })
        .into_any_element()
}

#[allow(dead_code)]
pub(crate) fn inline_confirm_bar(
    id_prefix: &'static str,
    message: impl Into<SharedString>,
    confirm_label: impl Into<SharedString>,
    on_cancel: impl Fn(&mut Window, &mut App) + 'static,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
    p: &HylkiPalette,
) -> AnyElement {
    h_flex()
        .w_full()
        .px_3p5()
        .py_2p5()
        .gap_3()
        .items_center()
        .justify_between()
        .rounded(px(8.0))
        .bg(p.danger.opacity(0.08))
        .border_1()
        .border_color(p.danger.opacity(0.35))
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .small()
                        .flex_shrink_0()
                        .text_color(p.danger),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(p.text)
                        .child(message.into()),
                ),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .child(
                    Button::new((id_prefix, 0u32))
                        .outline()
                        .compact()
                        .label("取消")
                        .on_click(move |_, window, cx| {
                            on_cancel(window, cx);
                        }),
                )
                .child(
                    Button::new((id_prefix, 1u32))
                        .danger()
                        .compact()
                        .label(confirm_label.into())
                        .on_click(move |_, window, cx| {
                            on_confirm(window, cx);
                        }),
                ),
        )
        .into_any_element()
}

pub(crate) fn pref_switch(
    id: &'static str,
    checked: bool,
    disabled: bool,
    app_entity: Entity<HylkiApp>,
    mutate: impl Fn(&mut kitemail_mail_core::config::AppPreferences, bool) + 'static,
) -> AnyElement {
    bool_switch(id, checked, disabled, move |val, _, cx| {
        app_entity.update(cx, |app, cx| {
            app.mutate_preferences(cx, |p| mutate(p, val));
        });
    })
}

/// MCP 专用开关：委托 `pref_switch` 统一入口，使能力 / 启用 / 路径变更
/// 立即同步到本地命名管道服务（审计第 21 项）。
pub(crate) fn mcp_pref_switch(
    id: &'static str,
    checked: bool,
    disabled: bool,
    app_entity: Entity<HylkiApp>,
    mutate: impl Fn(&mut kitemail_mail_core::config::AppPreferences, bool) + 'static,
) -> AnyElement {
    pref_switch(id, checked, disabled, app_entity, mutate)
}
