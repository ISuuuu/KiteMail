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
    ReaderToolbarLayout, ToolbarItem, ToolbarSide, UI_TEXT_SCALE_STEPS,
};

use crate::app::HylkiApp;
use crate::theme::{self, HylkiPalette};
use crate::ui::preferences::widgets::{
    bool_switch, is_hit, lookup_label, setting_group, setting_row, take_search_scroll_anchor,
    theme_gallery, CARDS_WIDE_MAX_WIDTH, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

/// 阅读器工具栏按钮所在分区。
const TOOLBAR_ZONE_OPTIONS: &[(&str, Option<ToolbarSide>)] = &[
    ("左组（固定显示）", Some(ToolbarSide::Left)),
    ("右组（窄时折叠进 ⋯）", Some(ToolbarSide::Right)),
    ("不显示", None),
];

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

/// WP-05：应用图标静态预览图形。优先渲染与窗口、任务栏、托盘同源的
/// `APP_ICON_PNG` 位图；该资源仅在 Windows 构建打包，缺失时（其余平台）
/// 回退为内置 Mail 图标样式卡片，如实呈现默认图标外观。
fn app_icon_preview_graphic(p: &HylkiPalette) -> AnyElement {
    if crate::APP_ICON_PNG.is_empty() {
        div()
            .size(px(44.0))
            .rounded(px(6.0))
            .bg(p.accent)
            .items_center()
            .justify_center()
            .child(
                Icon::new(IconName::MailOpen)
                    .small()
                    .text_color(p.accent_fg),
            )
            .into_any_element()
    } else {
        static APP_ICON_IMAGE: std::sync::OnceLock<std::sync::Arc<gpui_kit::Image>> =
            std::sync::OnceLock::new();
        let image = APP_ICON_IMAGE
            .get_or_init(|| {
                std::sync::Arc::new(gpui_kit::Image::from_bytes(
                    gpui_kit::ImageFormat::Png,
                    crate::APP_ICON_PNG.to_vec(),
                ))
            })
            .clone();
        img(gpui_kit::ImageSource::Image(image))
            .size(px(44.0))
            .rounded(px(6.0))
            .into_any_element()
    }
}

pub(crate) fn render_appearance(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let prefs = app_entity.read(cx).prefs.clone();
    let app_dark = app_entity.clone();
    let app_scale = app_entity.clone();
    let app_open_acc = app_entity.clone();
    let app_fold = app_entity.clone();

    let dark_mode_buttons = h_flex().gap_1p5().children(
        [
            ("跟随系统", None),
            ("浅色", Some(false)),
            ("深色", Some(true)),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (label, mode))| {
            let active = prefs.dark_mode == mode;
            let app_c = app_dark.clone();
            let mut btn = Button::new(("dm-btn", i)).compact().label(label);
            if active {
                btn = btn.primary();
            } else {
                btn = btn.outline();
            }
            btn.on_click(move |_, _, cx| {
                app_c.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |p| p.dark_mode = mode);
                });
            })
        }),
    );

    let scale_label = format!("{}%", prefs.ui_text_scale_percent);
    let scale_btn = Button::new("cb-ui-text-scale")
        .outline()
        .compact()
        .label(scale_label)
        .icon(IconName::ChevronDown)
        .dropdown_menu(move |mut menu, _, _| {
            for &step in UI_TEXT_SCALE_STEPS {
                let checked = prefs.ui_text_scale_percent == step;
                let app_c = app_scale.clone();
                let label = if step == 100 {
                    "100%（默认）".to_string()
                } else {
                    format!("{step}%")
                };
                menu = menu.item(
                    gpui_kit::component::menu::PopupMenuItem::new(label)
                        .checked(checked)
                        .on_click(move |_, _, cx| {
                            app_c.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| {
                                    p.ui_text_scale_percent = step;
                                });
                            });
                        }),
                );
            }
            menu
        })
        .into_any_element();

    v_flex()
        .w_full()
        .max_w(px(CARDS_WIDE_MAX_WIDTH))
        .gap_5()
        .items_center()
        .child(setting_group(
            "明暗外观",
            None,
            CARD_MAX_WIDTH,
            vec![setting_row(
                "pref-dark-mode",
                "外观模式",
                Some("控制主窗口与设置窗口使用浅色、深色或跟随 Windows 系统设置"),
                dark_mode_buttons.into_any_element(),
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
        // WP-05：应用图标静态预览（对齐 Linux 图标画廊的能力说明）。当前资源库
        // 仅内置一套图标，卡片如实呈现其外观与能力边界，不提供任何选择交互；
        // 多图标选择待图标资源就绪后再开放。
        .child(setting_group(
            "应用图标",
            Some("仅作默认图标外观预览（暂不支持切换其他图标），窗口、任务栏与托盘共用该图标"),
            CARD_MAX_WIDTH,
            vec![
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_4()
                    .items_start()
                    .child(
                        v_flex()
                            .id("pref-app-icon")
                            .w(px(120.0))
                            .flex_shrink_0()
                            .items_center()
                            .gap_1p5()
                            .p_2()
                            .rounded(px(10.0))
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.border)
                            .when(is_hit(win, "pref-app-icon"), |el| {
                                el.anchor_scroll(take_search_scroll_anchor())
                                    .border_2()
                                    .border_color(p.accent)
                            })
                            .child(app_icon_preview_graphic(p))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .child("默认图标"),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text)
                                    .child("默认图标（仅预览 · 暂不支持切换）"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .child(
                                        "当前仅内置一套默认应用图标，暂不支持自定义切换；窗口、任务栏与托盘均使用该图标。",
                                    ),
                            ),
                    )
                    .into_any_element(),
            ],
            p,
        ))
        .child(setting_group(
            "字体缩放与窗口 chrome",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-ui-text-scale",
                    "界面字体缩放",
                    Some("调整全应用控件字号比例（不影响操作系统 DPI）"),
                    scale_btn,
                    false,
                    is_hit(win, "pref-ui-text-scale"),
                    p,
                ),
                setting_row(
                    "pref-settings-open-accounts",
                    "打开偏好设置时优先显示「邮箱账号」",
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
            "阅读器工具栏",
            Some("每个按钮可选择左组（固定显示，最多 7 项）/ 右组（窄时折叠进 ⋯）/ 不显示，并可用 ↑/↓ 在组内调整顺序"),
            CARD_MAX_WIDTH,
            {
                let layout = prefs.reader_toolbar();
                let left_count = layout.left.len();
                let left_full = left_count >= ReaderToolbarLayout::LEFT_MAX;
                let editor_rows = toolbar_editor_rows(&layout);
                let mut rows: Vec<AnyElement> = Vec::new();
                rows.push(setting_row(
                    "pref-reader-fold-right",
                    "始终折叠右侧工具栏辅助按钮",
                    Some("将已读切换、原文预览、导出 EML、一键退订等收敛至更多菜单"),
                    bool_switch(
                        "sw-rd-fold",
                        prefs.reader_toolbar_fold_right,
                        false,
                        move |val, _, cx| {
                            app_fold.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.reader_toolbar_fold_right = val);
                            });
                        },
                    ),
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
                        let header = match row.side {
                            Some(ToolbarSide::Left) => {
                                if left_full {
                                    format!(
                                        "左组（固定显示 · {}/{}，左组已达上限 7 项）",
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
                                format!("右组（窄时折叠进 ⋯ · {} 项）", row.zone_len)
                            }
                            None => format!("未显示池（{} 项）", row.zone_len),
                        };
                        rows.push(toolbar_section_header(header, p));
                    }
                    let item = row.item;
                    let side = row.side;
                    let item_key = item.key();
                    let a_zone = app_entity.clone();
                    let a_up = app_entity.clone();
                    let a_down = app_entity.clone();
                    let zone_btn = Button::new(SharedString::from(format!("tb-zone-{item_key}")))
                        .outline()
                        .compact()
                        .label(lookup_label(TOOLBAR_ZONE_OPTIONS, &side, "不显示"))
                        .icon(IconName::ChevronDown)
                        .dropdown_menu(move |mut menu, _, _| {
                            for &(label, zone) in TOOLBAR_ZONE_OPTIONS {
                                let disabled =
                                    zone == Some(ToolbarSide::Left)
                                        && left_full
                                        && side != Some(ToolbarSide::Left);
                                let item_label = if disabled {
                                    "左组（已达上限 7 项）"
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
                    let controls = h_flex()
                        .gap_1()
                        .child(
                            Button::new(SharedString::from(format!("tb-up-{item_key}")))
                                .ghost()
                                .compact()
                                .disabled(side.is_none() || row.index_in_zone == 0)
                                .icon(IconName::ArrowUp)
                                .tooltip("上移")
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
                                .disabled(
                                    side.is_none() || row.index_in_zone + 1 >= row.zone_len,
                                )
                                .icon(IconName::ArrowDown)
                                .tooltip("下移")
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
                        .child(zone_btn);
                    let row_id = format!("pref-toolbar-{item_key}");
                    let highlighted = is_hit(win, &row_id);
                    let desc = (left_full && side != Some(ToolbarSide::Left))
                        .then_some("左组已达上限 7 项，移入左组需先腾出空位");
                    rows.push(setting_row(
                        SharedString::from(row_id),
                        item.label(),
                        desc,
                        controls.into_any_element(),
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
                                .label("恢复默认布局")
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
}
