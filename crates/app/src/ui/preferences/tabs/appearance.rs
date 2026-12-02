//! 偏好设置 — 外观页。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::DropdownMenu;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, img, px, AnyElement, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, Styled,
};
use kitemail_mail_core::config::{ToolbarItem, ToolbarSide, UI_TEXT_SCALE_STEPS};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, is_hit, lookup_label, setting_group, setting_row, theme_gallery,
    CARDS_WIDE_MAX_WIDTH, CARD_MAX_WIDTH,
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

fn idx_at(layout: &kitemail_mail_core::config::ReaderToolbarLayout, item: ToolbarItem) -> usize {
    match layout.side(item) {
        Some(ToolbarSide::Left) => layout.left.iter().position(|i| *i == item).unwrap_or(0),
        Some(ToolbarSide::Right) => layout.right.iter().position(|i| *i == item).unwrap_or(0),
        None => 0,
    }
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
            &prefs.theme_id,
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
            Some("当前应用的图标预览。窗口、任务栏与托盘使用同一图标；多图标选择将在图标资源就绪后开放"),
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
                                el.border_2().border_color(p.accent)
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
                                    .child("默认图标（唯一内置）"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .child(
                                        "当前仅内置一套应用图标，窗口、任务栏与托盘均使用该图标；多图标选择将在图标资源就绪后开放。",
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
            Some("每个按钮可选择左组（固定显示）/ 右组（窄时折叠进 ⋯）/ 不显示，并可用箭头在组内排序（完整渲染接线随后续工具栏工作落地）"),
            CARD_MAX_WIDTH,
            {
                let layout = prefs.reader_toolbar();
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
                for (idx, item) in ToolbarItem::ALL.iter().copied().enumerate() {
                    let a_zone = app_entity.clone();
                    let a_up = app_entity.clone();
                    let a_down = app_entity.clone();
                    let side = layout.side(item);
                    let in_zone_len = match side {
                        Some(ToolbarSide::Left) => layout.left.len(),
                        Some(ToolbarSide::Right) => layout.right.len(),
                        None => 0,
                    };
                    let controls = h_flex()
                        .gap_1()
                        .child(
                            Button::new(("tb-up", idx))
                                .ghost()
                                .compact()
                                .disabled(side.is_none() || idx_at(&layout, item) == 0)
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
                            Button::new(("tb-down", idx))
                                .ghost()
                                .compact()
                                .disabled(
                                    side.is_none()
                                        || idx_at(&layout, item) + 1 >= in_zone_len,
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
                        .child(combo_button(
                            ("tb-zone", idx),
                            lookup_label(
                                TOOLBAR_ZONE_OPTIONS,
                                &layout.side(item),
                                "不显示",
                            ),
                            TOOLBAR_ZONE_OPTIONS,
                            layout.side(item),
                            false,
                            move |zone: Option<ToolbarSide>, _, cx| {
                                a_zone.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, |p| {
                                        let mut t = p.reader_toolbar();
                                        t.place(item, zone, usize::MAX);
                                        write_toolbar_keys(p, &t);
                                    });
                                });
                            },
                        ));
                    rows.push(setting_row(
                        SharedString::from(format!("pref-toolbar-{}", item.key())),
                        item.label(),
                        None,
                        controls.into_any_element(),
                        false,
                        false,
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
                                            let t = kitemail_mail_core::config::ReaderToolbarLayout::default();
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
