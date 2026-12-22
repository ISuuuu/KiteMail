//! 偏好设置 — 外观页。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, img, px, AnyElement, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled,
};
use kitemail_mail_core::config::{
    clamp_ui_text_scale, normalize_app_icon, ReaderToolbarLayout, ToolbarItem, ToolbarSide,
    UI_TEXT_SCALE_STEPS,
};

use crate::app::HylkiApp;
use crate::i18n::{current_locale, tr, UiLocale};
use crate::theme::{self, HylkiPalette};
use crate::ui::preferences::widgets::{
    bool_switch, is_hit, lookup_label, segmented_control, setting_group, setting_row, status_badge,
    stepper_control, take_search_scroll_anchor, theme_gallery, BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;
use crate::ui::reader_toolbar::{item_spec as toolbar_item_spec, ToolbarContext};

/// 明暗外观分段选项（浅色 / 深色 / 跟随系统）。
fn dark_mode_options() -> [(&'static str, Option<IconName>, Option<bool>); 3] {
    [
        (tr("浅色", "Light"), Some(IconName::Sun), Some(false)),
        (tr("深色", "Dark"), Some(IconName::Moon), Some(true)),
        (tr("跟随系统", "System"), Some(IconName::Settings), None),
    ]
}

/// 按当前语言返回阅读器工具栏配置项的本地化标签。
fn toolbar_item_label(item: ToolbarItem) -> &'static str {
    match item {
        ToolbarItem::Reply => tr("回复", "Reply"),
        ToolbarItem::ReplyAll => tr("全部回复", "Reply All"),
        ToolbarItem::Forward => tr("转发", "Forward"),
        ToolbarItem::Star => tr("星标", "Star"),
        ToolbarItem::Archive => tr("归档", "Archive"),
        ToolbarItem::Snooze => tr("稍后处理", "Snooze"),
        ToolbarItem::Delete => tr("删除", "Delete"),
        ToolbarItem::Spam => tr("垃圾邮件", "Spam"),
        ToolbarItem::ReadUnread => tr("已读 / 未读", "Read / Unread"),
        ToolbarItem::Tags => tr("标签", "Tags"),
        ToolbarItem::MoveTo => tr("移动到", "Move To"),
        ToolbarItem::Find => tr("查找", "Find"),
        ToolbarItem::Print => tr("打印", "Print"),
    }
}

/// 按「始终折叠右侧工具栏辅助按钮」开关返回区域下拉选项。
fn toolbar_zone_options(fold_right: bool) -> [(&'static str, Option<ToolbarSide>); 3] {
    let right_label = if fold_right {
        tr(
            "右组（当前已始终折叠进 ⋯）",
            "Right group (always folded into ⋯)",
        )
    } else {
        tr(
            "右组（窄时折叠进 ⋯）",
            "Right group (folds into ⋯ when narrow)",
        )
    };
    [
        (
            tr("左组（固定显示）", "Left group (pinned)"),
            Some(ToolbarSide::Left),
        ),
        (right_label, Some(ToolbarSide::Right)),
        (tr("不显示", "Hidden"), None),
    ]
}

/// 生成工具栏分段头标题，在左组满员或开启始终折叠时给出清晰单次提示。
fn toolbar_section_title(
    side: Option<ToolbarSide>,
    zone_len: usize,
    left_count: usize,
    left_full: bool,
    fold_right: bool,
) -> String {
    let en = current_locale() == UiLocale::EnUs;
    match side {
        Some(ToolbarSide::Left) => {
            if left_full {
                if en {
                    format!(
                        "Left group (pinned · {}/{}, max 7 items — remove one to add)",
                        left_count,
                        ReaderToolbarLayout::LEFT_MAX
                    )
                } else {
                    format!(
                        "左组（固定显示 · {}/{}，已达上限 7 项，移入需先腾出空位）",
                        left_count,
                        ReaderToolbarLayout::LEFT_MAX
                    )
                }
            } else if en {
                format!(
                    "Left group (pinned · {}/{})",
                    left_count,
                    ReaderToolbarLayout::LEFT_MAX
                )
            } else {
                format!(
                    "左组（固定显示 · {}/{}）",
                    left_count,
                    ReaderToolbarLayout::LEFT_MAX
                )
            }
        }
        Some(ToolbarSide::Right) => {
            if fold_right {
                if en {
                    format!("Right group (always folded into ⋯ · {zone_len} items)")
                } else {
                    format!("右组（当前已始终折叠进 ⋯ · {zone_len} 项）")
                }
            } else if en {
                format!("Right group (folds into ⋯ when narrow · {zone_len} items)")
            } else {
                format!("右组（窄时折叠进 ⋯ · {zone_len} 项）")
            }
        }
        None => {
            if en {
                format!("Hidden pool ({zone_len} items)")
            } else {
                format!("未显示池（{zone_len} 项）")
            }
        }
    }
}

/// 计算当前界面字体缩放百分比及前后相邻步进档位。
fn ui_text_scale_step_neighbors(current_percent: u32) -> (u32, Option<u32>, Option<u32>) {
    let current = clamp_ui_text_scale(current_percent);
    let idx = UI_TEXT_SCALE_STEPS
        .iter()
        .position(|&step| step == current)
        .unwrap_or(1);
    let prev = idx.checked_sub(1).map(|i| UI_TEXT_SCALE_STEPS[i]);
    let next = UI_TEXT_SCALE_STEPS.get(idx + 1).copied();
    (current, prev, next)
}

/// WP-05：把编辑后的工具栏左右两组写回偏好（key 顺序表）。
fn write_toolbar_keys(
    prefs: &mut kitemail_mail_core::config::AppPreferences,
    layout: &kitemail_mail_core::config::ReaderToolbarLayout,
) {
    prefs.reader_toolbar_left = layout.left.iter().map(|i| i.key().to_string()).collect();
    prefs.reader_toolbar_right = layout.right.iter().map(|i| i.key().to_string()).collect();
}

/// 工具栏编辑器单行展示模型（按左组 → 右组 → 未显示池分段展开，反映真实顺序）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ToolbarEditorRow {
    pub(crate) item: ToolbarItem,
    pub(crate) side: Option<ToolbarSide>,
    pub(crate) index_in_zone: usize,
    pub(crate) zone_len: usize,
}

/// 按「左组（真实顺序）→ 右组（真实顺序）→ 未显示池」构造工具栏编辑器行序列，
/// 使 `↑`/`↓` 调整组内顺序后列表顺序立刻同步可见。
pub(crate) fn toolbar_editor_rows(layout: &ReaderToolbarLayout) -> Vec<ToolbarEditorRow> {
    let mut rows = Vec::with_capacity(ToolbarItem::ALL.len());
    for (idx, item) in layout.left.iter().copied().enumerate() {
        rows.push(ToolbarEditorRow {
            item,
            side: Some(ToolbarSide::Left),
            index_in_zone: idx,
            zone_len: layout.left.len(),
        });
    }
    for (idx, item) in layout.right.iter().copied().enumerate() {
        rows.push(ToolbarEditorRow {
            item,
            side: Some(ToolbarSide::Right),
            index_in_zone: idx,
            zone_len: layout.right.len(),
        });
    }
    let hidden = layout.hidden();
    for (idx, item) in hidden.iter().copied().enumerate() {
        rows.push(ToolbarEditorRow {
            item,
            side: None,
            index_in_zone: idx,
            zone_len: hidden.len(),
        });
    }
    rows
}

fn toolbar_section_header(title: impl Into<SharedString>, p: &HylkiPalette) -> AnyElement {
    div()
        .w_full()
        .px_4()
        .py_1p5()
        .bg(p.surface)
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_muted)
        .child(title.into())
        .into_any_element()
}

/// 工具栏预览图标芯片：复用阅读器真实图标定义，非交互静态展示。
fn toolbar_preview_chip(item: ToolbarItem, muted: bool, p: &HylkiPalette) -> Option<AnyElement> {
    let preview_ctx = ToolbarContext {
        has_message: true,
        has_tags: true,
        has_folders: true,
        ..Default::default()
    };
    let spec = toolbar_item_spec(item, &preview_ctx)?;
    let fg = if muted { p.text_muted } else { p.text };
    Some(
        div()
            .flex()
            .size(px(24.0))
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .bg(p.surface)
            .child(Icon::new(spec.icon).xsmall().text_color(fg))
            .into_any_element(),
    )
}

/// 顶部横向模拟阅读器工具栏微型实时预览条（左组图标 | 弹性空白 | 右组图标 / ⋯）。
fn toolbar_preview_strip(
    layout: &ReaderToolbarLayout,
    fold_right: bool,
    p: &HylkiPalette,
) -> AnyElement {
    let summary = if fold_right {
        if current_locale() == UiLocale::EnUs {
            format!(
                "Left {} · Right folded into ⋯ ({})",
                layout.left.len(),
                layout.right.len()
            )
        } else {
            format!(
                "左组 {} 项 · 右组已折叠进 ⋯ ({} 项)",
                layout.left.len(),
                layout.right.len()
            )
        }
    } else if current_locale() == UiLocale::EnUs {
        format!(
            "Left {} · Right {} (folds into ⋯ when narrow)",
            layout.left.len(),
            layout.right.len()
        )
    } else {
        format!(
            "左组 {} 项 · 右组 {} 项（窄时折叠进 ⋯）",
            layout.left.len(),
            layout.right.len()
        )
    };

    let left_group = if layout.left.is_empty() {
        div()
            .px_1p5()
            .text_xs()
            .text_color(p.text_muted)
            .child(tr("左组为空", "Left group is empty"))
            .into_any_element()
    } else {
        h_flex()
            .items_center()
            .gap_1()
            .children(
                layout
                    .left
                    .iter()
                    .filter_map(|&item| toolbar_preview_chip(item, false, p)),
            )
            .into_any_element()
    };

    let right_group = if fold_right {
        if layout.right.is_empty() {
            div()
                .px_1p5()
                .text_xs()
                .text_color(p.text_muted)
                .child(tr("右组为空", "Right group is empty"))
                .into_any_element()
        } else {
            h_flex()
                .h(px(24.0))
                .px_2()
                .gap_1()
                .items_center()
                .rounded(px(5.0))
                .bg(p.accent_soft())
                .border_1()
                .border_color(p.accent.opacity(0.28))
                .child(Icon::new(IconName::Ellipsis).xsmall().text_color(p.accent))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.accent)
                        .child(format!("{}", layout.right.len())),
                )
                .into_any_element()
        }
    } else if layout.right.is_empty() {
        div()
            .px_1p5()
            .text_xs()
            .text_color(p.text_muted)
            .child(tr("右组为空", "Right group is empty"))
            .into_any_element()
    } else {
        h_flex()
            .items_center()
            .gap_1()
            .children(
                layout
                    .right
                    .iter()
                    .filter_map(|&item| toolbar_preview_chip(item, true, p)),
            )
            .into_any_element()
    };

    v_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_2()
        .bg(p.surface)
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_muted)
                        .child(tr("实时预览", "Live Preview")),
                )
                .child(div().text_xs().text_color(p.text_muted).child(summary)),
        )
        .child(
            h_flex()
                .w_full()
                .min_h(px(36.0))
                .px_2p5()
                .py_1p5()
                .gap_2()
                .items_center()
                .rounded(px(8.0))
                .bg(p.surface_raised)
                .border_1()
                .border_color(p.border)
                .child(left_group)
                .child(div().flex_1().min_w(px(12.0)))
                .child(right_group),
        )
        .into_any_element()
}

/// 可选应用图标变体元数据：`(id, 标题, 说明)`。
fn app_icon_variants() -> [(&'static str, &'static str, &'static str); 4] {
    [
        (
            "default",
            tr("经典默认", "Classic Default"),
            tr("默认蓝白信封图标", "Default blue and white envelope icon"),
        ),
        (
            "midnight",
            tr("深海夜色", "Midnight"),
            tr("深邃暗蓝风格", "Deep dark blue style"),
        ),
        (
            "emerald",
            tr("翡翠青", "Emerald"),
            tr("清新青绿风格", "Fresh teal-green style"),
        ),
        (
            "amber",
            tr("暖琥珀", "Amber"),
            tr("温润暖橙风格", "Warm orange style"),
        ),
    ]
}

/// 按变体 ID 渲染与窗口、任务栏、托盘同源的 40×40 应用图标图形并缓存 `Image`。
fn app_icon_preview_graphic(variant_id: &str, p: &HylkiPalette) -> AnyElement {
    let normalized = normalize_app_icon(variant_id);
    let png = crate::app_icon_png(normalized);
    if png.is_empty() {
        let bg = match normalized {
            "midnight" => gpui_kit::Hsla::from(gpui_kit::rgb(0x1b3668)),
            "emerald" => gpui_kit::Hsla::from(gpui_kit::rgb(0x1b9a72)),
            "amber" => gpui_kit::Hsla::from(gpui_kit::rgb(0xd97b1e)),
            _ => p.accent,
        };
        div()
            .flex()
            .size(px(40.0))
            .rounded(px(8.0))
            .bg(bg)
            .items_center()
            .justify_center()
            .child(
                Icon::new(IconName::MailOpen)
                    .small()
                    .text_color(p.accent_fg),
            )
            .into_any_element()
    } else {
        static APP_ICON_IMAGES: std::sync::OnceLock<
            std::sync::Mutex<
                std::collections::HashMap<&'static str, std::sync::Arc<gpui_kit::Image>>,
            >,
        > = std::sync::OnceLock::new();
        let cache =
            APP_ICON_IMAGES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        let image = {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .entry(normalized)
                .or_insert_with(|| {
                    std::sync::Arc::new(gpui_kit::Image::from_bytes(
                        gpui_kit::ImageFormat::Png,
                        png.to_vec(),
                    ))
                })
                .clone()
        };
        img(gpui_kit::ImageSource::Image(image))
            .size(px(40.0))
            .rounded(px(8.0))
            .into_any_element()
    }
}

/// 应用图标变体卡片网格：点击立即生效并同步刷新窗口、任务栏与托盘图标。
fn app_icon_selector(
    active_icon: &str,
    highlighted: bool,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
) -> AnyElement {
    let normalized_active = normalize_app_icon(active_icon);
    let mut rows = v_flex()
        .id("pref-app-icon")
        .w_full()
        .p_3()
        .gap_2p5()
        .when(highlighted, |el| {
            el.anchor_scroll(take_search_scroll_anchor())
                .bg(p.accent.opacity(0.18))
        });

    let variants = app_icon_variants();
    for chunk in variants.chunks(2) {
        let mut row = h_flex().w_full().gap_2p5();
        for &(variant_id, title, subtitle) in chunk {
            let selected = normalized_active == variant_id;
            let app_for_click = app_entity.clone();
            let card_bg = if selected {
                p.accent.opacity(0.10)
            } else {
                p.surface
            };
            let border_color = if selected {
                p.accent
            } else {
                p.border.opacity(0.6)
            };
            let hover_bg = p.surface.opacity(0.75);

            row = row.child(
                h_flex()
                    .id(SharedString::from(format!("app-icon-card-{variant_id}")))
                    .flex_1()
                    .min_w_0()
                    .p_3()
                    .gap_3()
                    .items_center()
                    .rounded(px(10.0))
                    .bg(card_bg)
                    .border_2()
                    .border_color(border_color)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(move |_, _, cx| {
                        app_for_click.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |prefs| {
                                prefs.app_icon = variant_id.to_string();
                            });
                        });
                    })
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .p_1()
                            .rounded(px(10.0))
                            .bg(p.surface_raised)
                            .border_1()
                            .border_color(p.border)
                            .child(app_icon_preview_graphic(variant_id, p)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(if selected {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(if selected { p.accent } else { p.text })
                                            .truncate()
                                            .child(title),
                                    )
                                    .when(selected, |el| {
                                        el.child(status_badge(
                                            tr("当前", "Active"),
                                            BadgeTone::Accent,
                                            p,
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .truncate()
                                    .child(subtitle),
                            ),
                    ),
            );
        }
        rows = rows.child(row);
    }

    rows.into_any_element()
}

pub(crate) fn render_appearance(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let prefs = app_entity.read(cx).prefs.clone();
    let app_dark = app_entity.clone();
    let app_scale_dec = app_entity.clone();
    let app_scale_inc = app_entity.clone();
    let app_scale_reset = app_entity.clone();
    let app_open_acc = app_entity.clone();
    let app_fold = app_entity.clone();

    let dark_mode_opts = dark_mode_options();
    let dark_mode_control = segmented_control(
        "dm-seg",
        &dark_mode_opts,
        prefs.dark_mode,
        false,
        p,
        move |mode, _, cx| {
            app_dark.update(cx, |app, cx| {
                app.mutate_preferences(cx, |p| p.dark_mode = mode);
            });
        },
    );

    let (current_scale, prev_scale, next_scale) =
        ui_text_scale_step_neighbors(prefs.ui_text_scale_percent);
    let scale_stepper = stepper_control(
        "ui-text-scale",
        format!("{current_scale}%"),
        prev_scale.is_some(),
        next_scale.is_some(),
        current_scale != 100,
        false,
        p,
        move |_, cx| {
            if let Some(prev) = prev_scale {
                app_scale_dec.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |p| p.ui_text_scale_percent = prev);
                });
            }
        },
        move |_, cx| {
            if let Some(next) = next_scale {
                app_scale_inc.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |p| p.ui_text_scale_percent = next);
                });
            }
        },
        move |_, cx| {
            app_scale_reset.update(cx, |app, cx| {
                app.mutate_preferences(cx, |p| p.ui_text_scale_percent = 100);
            });
        },
    );
    let scale_factor = current_scale as f32 / 100.0;
    let sample_body_px = (14.0 * scale_factor).round() as u32;
    let scale_preview_strip = h_flex()
        .w_full()
        .px_4()
        .py_2()
        .gap_3()
        .items_center()
        .justify_between()
        .bg(p.surface)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .items_baseline()
                .child(
                    div()
                        .text_xs()
                        .text_color(p.text_muted)
                        .child(tr("字号示例", "Size Sample")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(14.0 * scale_factor))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text)
                        .child(tr(
                            "收件箱有 3 封新邮件 · KiteMail 界面排版预览",
                            "3 new messages in Inbox · KiteMail UI typography preview",
                        )),
                ),
        )
        .child(status_badge(
            if current_locale() == UiLocale::EnUs {
                format!("Body {sample_body_px}px ({current_scale}%)")
            } else {
                format!("正文 {sample_body_px}px ({current_scale}%)")
            },
            if current_scale == 100 {
                BadgeTone::Muted
            } else {
                BadgeTone::Accent
            },
            p,
        ))
        .into_any_element();

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        .items_center()
        .child(setting_group(
            tr("明暗外观", "Color Scheme"),
            None,
            CARD_MAX_WIDTH,
            vec![setting_row(
                "pref-dark-mode",
                tr("外观模式", "Appearance Mode"),
                Some(tr(
                    "控制主窗口与设置窗口使用浅色、深色或跟随 Windows 系统设置",
                    "Use light, dark, or follow Windows system appearance for main and settings windows",
                )),
                dark_mode_control,
                false,
                is_hit(win, "pref-dark-mode"),
                p,
            )],
            p,
        ))
        .child(theme_gallery(
            theme::static_theme_id(&prefs.theme_id),
            is_hit(win, "pref-theme-gallery"),
            app_entity.clone(),
            p,
            cx,
        ))
        .child(setting_group(
            tr("应用图标", "App Icon"),
            Some(tr(
                "选择应用窗口、任务栏与系统托盘图标样式，点击卡片立即生效",
                "Choose the window, taskbar, and tray icon style; changes take effect immediately",
            )),
            CARD_MAX_WIDTH,
            vec![app_icon_selector(
                &prefs.app_icon,
                is_hit(win, "pref-app-icon"),
                app_entity.clone(),
                p,
            )],
            p,
        ))
        .child(setting_group(
            tr("界面缩放与启动默认页", "UI Scaling & Startup Tab"),
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-ui-text-scale",
                    tr("界面字体缩放", "UI Text Scale"),
                    Some(tr(
                        "调整全应用控件字号比例（不影响操作系统 DPI）",
                        "Adjust control text scaling across the app without changing OS DPI",
                    )),
                    scale_stepper,
                    false,
                    is_hit(win, "pref-ui-text-scale"),
                    p,
                ),
                scale_preview_strip,
                setting_row(
                    "pref-settings-open-accounts",
                    tr(
                        "打开偏好设置时优先显示「邮箱账号」",
                        "Open Preferences on Mail Accounts",
                    ),
                    None,
                    bool_switch(
                        "sw-open-acc",
                        prefs.settings_open_accounts,
                        false,
                        move |val, _, cx| {
                            app_open_acc.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.settings_open_accounts = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-settings-open-accounts"),
                    p,
                ),
            ],
            p,
        ))
        .child(setting_group(
            tr("阅读器工具栏", "Reader Toolbar"),
            Some(tr(
                "每个按钮可选择左组（固定显示，最多 7 项）/ 右组 / 不显示，并在组内用 ↑/↓ 调整顺序",
                "Assign each button to Left (pinned, up to 7), Right, or Hidden, and reorder with ↑/↓",
            )),
            CARD_MAX_WIDTH,
            {
                let layout = prefs.reader_toolbar();
                let fold_right = prefs.reader_toolbar_fold_right;
                let zone_options = toolbar_zone_options(fold_right);
                let left_count = layout.left.len();
                let left_full = left_count >= ReaderToolbarLayout::LEFT_MAX;
                let editor_rows = toolbar_editor_rows(&layout);
                let mut rows: Vec<AnyElement> = Vec::new();
                rows.push(toolbar_preview_strip(&layout, fold_right, p));
                rows.push(setting_row(
                    "pref-reader-fold-right",
                    tr("始终折叠右侧工具栏辅助按钮", "Always fold right toolbar buttons"),
                    Some(tr(
                        "将已读切换、原文预览、导出 EML、一键退订等收敛至更多菜单",
                        "Keep secondary actions inside the overflow menu",
                    )),
                    bool_switch("sw-rd-fold", fold_right, false, move |val, _, cx| {
                        app_fold.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |p| p.reader_toolbar_fold_right = val);
                        });
                    }),
                    false,
                    is_hit(win, "pref-reader-fold-right"),
                    p,
                ));
                let mut last_section: Option<Option<ToolbarSide>> = None;
                let mut has_emitted_section = false;
                for row in editor_rows {
                    if !has_emitted_section || last_section != Some(row.side) {
                        has_emitted_section = true;
                        last_section = Some(row.side);
                        let header = toolbar_section_title(
                            row.side,
                            row.zone_len,
                            left_count,
                            left_full,
                            fold_right,
                        );
                        rows.push(toolbar_section_header(header, p));
                    }
                    let item = row.item;
                    let side = row.side;
                    let item_key = item.key();
                    let a_zone = app_entity.clone();
                    let a_up = app_entity.clone();
                    let a_down = app_entity.clone();
                    let zone_label = if side.is_none() {
                        tr("加入分组", "Add to group")
                    } else {
                        lookup_label(&zone_options, &side, tr("不显示", "Hidden"))
                    };
                    let zone_btn = Button::new(SharedString::from(format!("tb-zone-{item_key}")))
                        .outline()
                        .compact()
                        .label(zone_label)
                        .icon(IconName::ChevronDown)
                        .dropdown_menu(move |mut menu, _, _| {
                            for &(label, zone) in &zone_options {
                                let disabled = zone == Some(ToolbarSide::Left)
                                    && left_full
                                    && side != Some(ToolbarSide::Left);
                                let item_label = if disabled {
                                    tr("左组（已达上限 7 项）", "Left group (max 7 items)")
                                } else {
                                    label
                                };
                                let a_c = a_zone.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(item_label)
                                        .checked(zone == side)
                                        .disabled(disabled)
                                        .on_click(move |_, _, cx| {
                                            a_c.update(cx, |app, cx| {
                                                app.mutate_preferences(cx, |p| {
                                                    let mut t = p.reader_toolbar();
                                                    t.place(item, zone, usize::MAX);
                                                    write_toolbar_keys(p, &t);
                                                });
                                            });
                                        }),
                                );
                            }
                            menu
                        })
                        .into_any_element();
                    let controls = if side.is_some() {
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!("tb-up-{item_key}")))
                                    .ghost()
                                    .compact()
                                    .disabled(row.index_in_zone == 0)
                                    .icon(IconName::ArrowUp)
                                    .tooltip(tr("上移", "Move Up"))
                                    .on_click(move |_, _, cx| {
                                        a_up.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |p| {
                                                let mut t = p.reader_toolbar();
                                                t.move_within(item, -1);
                                                write_toolbar_keys(p, &t);
                                            });
                                        });
                                    }),
                            )
                            .child(
                                Button::new(SharedString::from(format!("tb-down-{item_key}")))
                                    .ghost()
                                    .compact()
                                    .disabled(row.index_in_zone + 1 >= row.zone_len)
                                    .icon(IconName::ArrowDown)
                                    .tooltip(tr("下移", "Move Down"))
                                    .on_click(move |_, _, cx| {
                                        a_down.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |p| {
                                                let mut t = p.reader_toolbar();
                                                t.move_within(item, 1);
                                                write_toolbar_keys(p, &t);
                                            });
                                        });
                                    }),
                            )
                            .child(zone_btn)
                            .into_any_element()
                    } else {
                        zone_btn
                    };
                    let row_id = format!("pref-toolbar-{item_key}");
                    let highlighted = is_hit(win, &row_id);
                    rows.push(setting_row(
                        SharedString::from(row_id),
                        toolbar_item_label(item),
                        None,
                        controls,
                        false,
                        highlighted,
                        p,
                    ));
                }
                let a_restore = app_entity.clone();
                rows.push(
                    h_flex()
                        .px_4()
                        .py_2p5()
                        .justify_end()
                        .child(
                            Button::new("btn-toolbar-restore")
                                .outline()
                                .compact()
                                .label(tr("恢复默认布局", "Restore Default Layout"))
                                .on_click(move |_, _, cx| {
                                    a_restore.update(cx, |app, cx| {
                                        app.mutate_preferences(cx, |p| {
                                            let t = ReaderToolbarLayout::default();
                                            write_toolbar_keys(p, &t);
                                        });
                                    });
                                }),
                        )
                        .into_any_element(),
                );
                rows
            },
            p,
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolbar_editor_rows_segments_left_right_hidden_in_real_order() {
        let mut layout = ReaderToolbarLayout::default();
        layout.move_within(ToolbarItem::Archive, -1);
        layout.place(ToolbarItem::Print, None, 0);

        let rows = toolbar_editor_rows(&layout);
        assert_eq!(rows.len(), ToolbarItem::ALL.len());

        let left_items: Vec<_> = rows
            .iter()
            .filter(|r| r.side == Some(ToolbarSide::Left))
            .map(|r| r.item)
            .collect();
        let right_items: Vec<_> = rows
            .iter()
            .filter(|r| r.side == Some(ToolbarSide::Right))
            .map(|r| r.item)
            .collect();
        let hidden_items: Vec<_> = rows
            .iter()
            .filter(|r| r.side.is_none())
            .map(|r| r.item)
            .collect();

        assert_eq!(left_items, layout.left);
        assert_eq!(right_items, layout.right);
        assert_eq!(hidden_items, vec![ToolbarItem::Print]);

        // 分段顺序：先全部左组，再全部右组，最后未显示池。
        let first_right = rows
            .iter()
            .position(|r| r.side == Some(ToolbarSide::Right))
            .unwrap();
        let first_hidden = rows.iter().position(|r| r.side.is_none()).unwrap();
        assert_eq!(first_right, layout.left.len());
        assert_eq!(first_hidden, layout.left.len() + layout.right.len());
    }

    #[test]
    fn ui_text_scale_neighbors_clamp_and_step_across_bounds() {
        assert_eq!(ui_text_scale_step_neighbors(90), (90, None, Some(100)));
        assert_eq!(
            ui_text_scale_step_neighbors(100),
            (100, Some(90), Some(110))
        );
        assert_eq!(ui_text_scale_step_neighbors(150), (150, Some(135), None));
        assert_eq!(
            ui_text_scale_step_neighbors(102),
            (100, Some(90), Some(110))
        );
    }

    #[test]
    fn toolbar_right_titles_reflect_fold_right_flag() {
        assert_eq!(
            toolbar_section_title(Some(ToolbarSide::Right), 6, 7, true, false),
            "右组（窄时折叠进 ⋯ · 6 项）"
        );
        assert_eq!(
            toolbar_section_title(Some(ToolbarSide::Right), 6, 7, true, true),
            "右组（当前已始终折叠进 ⋯ · 6 项）"
        );
        let folded_opts = toolbar_zone_options(true);
        assert_eq!(folded_opts[1].0, "右组（当前已始终折叠进 ⋯）");
    }
}
