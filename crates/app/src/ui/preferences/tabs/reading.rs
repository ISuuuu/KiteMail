//! 偏好设置 — 会话与阅读页。

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable};
use gpui_kit::{div, px, AnyElement, Context, Entity, IntoElement, ParentElement, Styled};
use kitemail_mail_core::config::clamp_reader_zoom;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, is_hit, lookup_label, segmented_control, setting_group, setting_row,
    status_badge, stepper_control, BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const READER_ZOOM_STEPS: &[u32] = &[50, 60, 70, 80, 90, 100, 110, 125, 150, 175, 200, 250];

const THREAD_ORDER_OPTIONS: &[(&str, Option<IconName>, bool)] =
    &[("最新在顶", None, true), ("最早在顶", None, false)];

const FOLD_MODE_OPTIONS: &[(&str, &str)] = &[
    ("全部展开（不折叠）", "never"),
    ("仅折叠已读邮件", "read"),
    ("折叠较早邮件", "all_but_newest"),
];

const READ_MARK_OPTIONS: &[(&str, &str)] = &[
    ("打开即标记已读", "shown"),
    ("停留 2 秒后标为已读", "delay"),
    ("仅手动标记", "manual"),
];

const READER_POSITION_OPTIONS: &[(&str, Option<IconName>, &str)] = &[
    ("列表右侧", None, "right"),
    ("列表下方", None, "below"),
    ("隐藏", None, "off"),
];

const MESSAGE_THEME_OPTIONS: &[(&str, Option<IconName>, &str)] = &[
    ("跟随主题", Some(IconName::Settings), "system"),
    ("浅色信纸", Some(IconName::Sun), "light"),
    ("深色信纸", Some(IconName::Moon), "dark"),
];

const READER_DEFAULT_MODE_OPTIONS: &[(&str, &str)] = &[
    ("保持当前选择", "remember"),
    ("打开时默认简化视图", "on"),
    ("打开时默认完整 HTML", "off"),
];

/// 计算阅读器正文字号百分比及前后相邻预设档位，兼容任意自定义数值（如 `115%`）。
fn reader_zoom_step_neighbors(current_percent: u32) -> (u32, Option<u32>, Option<u32>) {
    let current = clamp_reader_zoom(current_percent);
    let prev = READER_ZOOM_STEPS
        .iter()
        .copied()
        .rfind(|&step| step < current);
    let next = READER_ZOOM_STEPS
        .iter()
        .copied()
        .find(|&step| step > current);
    (current, prev, next)
}

fn reader_hidden_hint(text: &'static str, p: &HylkiPalette) -> AnyElement {
    h_flex()
        .w_full()
        .px_4()
        .py_2p5()
        .gap_2()
        .items_center()
        .bg(p.accent_soft())
        .child(
            Icon::new(IconName::Info)
                .small()
                .flex_shrink_0()
                .text_color(p.accent),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(p.text)
                .child(text),
        )
        .into_any_element()
}

pub(crate) fn render_conversations(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let prefs = app_entity.read(cx).prefs.clone();
    let fold_mode = prefs.effective_fold_messages_mode();
    let a1 = app_entity.clone();
    let a2 = app_entity.clone();
    let a3 = app_entity.clone();

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        .child(setting_group(
            "会话线程与卡片显示",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-thread-newest-first",
                    "邮件排序",
                    Some("控制会话线程内多封往来邮件的排列顺序；选择「最早在顶」可从最早一封向下浏览"),
                    segmented_control(
                        "seg-thread-newest",
                        THREAD_ORDER_OPTIONS,
                        prefs.thread_newest_first,
                        false,
                        p,
                        move |val, _, cx| {
                            a1.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.thread_newest_first = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-thread-newest-first"),
                    p,
                ),
                setting_row(
                    "pref-fold-messages-mode",
                    "自动折叠多封会话卡片",
                    Some("切换后会立即重新应用当前打开会话的默认折叠状态"),
                    combo_button(
                        "cb-fold-mode",
                        lookup_label(FOLD_MODE_OPTIONS, &fold_mode, "折叠较早邮件"),
                        FOLD_MODE_OPTIONS,
                        fold_mode,
                        false,
                        move |mode: &str, _, cx| {
                            a2.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.set_fold_messages_mode(mode));
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-fold-messages-mode"),
                    p,
                ),
                setting_row(
                    "pref-card-attachments",
                    "在各会话卡片中展示附件",
                    Some("每张卡片单独列出其附件预览、大小与保存动作"),
                    bool_switch(
                        "sw-card-att",
                        prefs.card_attachments,
                        false,
                        move |val, _, cx| {
                            a3.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.card_attachments = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-card-attachments"),
                    p,
                ),
            ],
            p,
        ))
        .into_any_element()
}

pub(crate) fn render_reading(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let prefs = app_entity.read(cx).prefs.clone();
    let a_mark = app_entity.clone();
    let a_pos = app_entity.clone();
    let a_card = app_entity.clone();
    let a_theme = app_entity.clone();
    let a_recip = app_entity.clone();
    let a_chip = app_entity.clone();
    let a_tsw = app_entity.clone();
    let a_vsw = app_entity.clone();
    let a_def = app_entity.clone();
    let a_zoom_dec = app_entity.clone();
    let a_zoom_inc = app_entity.clone();
    let a_zoom_reset = app_entity.clone();

    let reader_pos = match prefs.reader_position.as_str() {
        "below" => "below",
        "off" => "off",
        _ => "right",
    };
    let reader_hidden = reader_pos == "off";
    let msg_theme = match prefs.message_theme.as_str() {
        "light" => "light",
        "dark" => "dark",
        _ => "system",
    };

    let (current_zoom, prev_zoom, next_zoom) =
        reader_zoom_step_neighbors(prefs.reader_zoom_percent);
    let zoom_stepper = stepper_control(
        "reader-zoom",
        format!("{current_zoom}%"),
        prev_zoom.is_some(),
        next_zoom.is_some(),
        current_zoom != 100,
        false,
        p,
        move |_, cx| {
            if let Some(prev) = prev_zoom {
                a_zoom_dec.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |p| p.reader_zoom_percent = prev);
                });
            }
        },
        move |_, cx| {
            if let Some(next) = next_zoom {
                a_zoom_inc.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |p| p.reader_zoom_percent = next);
                });
            }
        },
        move |_, cx| {
            a_zoom_reset.update(cx, |app, cx| {
                app.mutate_preferences(cx, |p| p.reader_zoom_percent = 100);
            });
        },
    );
    let zoom_factor = current_zoom as f32 / 100.0;
    let sample_body_px = (14.0 * zoom_factor).round() as u32;
    let zoom_preview_strip = h_flex()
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
                .child(div().text_xs().text_color(p.text_muted).child("字号预览"))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(14.0 * zoom_factor))
                        .text_color(p.text)
                        .child("您好，这是一封邮件正文缩放预览 · KiteMail Reader"),
                ),
        )
        .child(status_badge(
            format!("正文 {sample_body_px}px ({current_zoom}%)"),
            if current_zoom == 100 {
                BadgeTone::Muted
            } else {
                BadgeTone::Accent
            },
            p,
        ))
        .into_any_element();

    let mut layout_rows = vec![setting_row(
        "pref-reader-position",
        "阅读器窗格位置",
        Some("可用 Ctrl+Alt+1 / 2 / 3 快捷键实时切换"),
        segmented_control(
            "seg-reader-pos",
            READER_POSITION_OPTIONS,
            reader_pos,
            false,
            p,
            move |pos: &str, _, cx| {
                a_pos.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |p| p.reader_position = pos.to_string());
                });
            },
        ),
        false,
        is_hit(win, "pref-reader-position"),
        p,
    )];
    if reader_hidden {
        layout_rows.push(reader_hidden_hint(
            "当前已隐藏主窗口阅读器窗格；切换为「列表右侧」或「列表下方」（或按 Ctrl+Alt+1 / 2）后即可在主窗口预览以下布局与正文设置",
            p,
        ));
    }
    layout_rows.extend([
        setting_row(
            "pref-single-message-card",
            "单封邮件显示卡片框线",
            Some("关闭后单封邮件将边缘贴合铺满阅读区（仅单封会话生效）"),
            bool_switch(
                "sw-single-card",
                prefs.single_message_card,
                false,
                move |val, _, cx| {
                    a_card.update(cx, |app, cx| {
                        app.mutate_preferences(cx, |p| p.single_message_card = val);
                    });
                },
            ),
            false,
            is_hit(win, "pref-single-message-card"),
            p,
        ),
        setting_row(
            "pref-message-theme",
            "默认信纸主题",
            Some("控制 HTML/文本正文底色（可被单封邮件顶部切换临时覆盖）"),
            segmented_control(
                "seg-msg-theme",
                MESSAGE_THEME_OPTIONS,
                msg_theme,
                false,
                p,
                move |val: &str, _, cx| {
                    a_theme.update(cx, |app, cx| {
                        app.mutate_preferences(cx, |p| p.message_theme = val.to_string());
                    });
                },
            ),
            false,
            is_hit(win, "pref-message-theme"),
            p,
        ),
        setting_row(
            "pref-reader-zoom",
            "阅读器正文字号",
            Some("步进范围 50% ~ 250%；阅读邮件时也可用 Ctrl+= / Ctrl+- / Ctrl+0 快速调节"),
            zoom_stepper,
            false,
            is_hit(win, "pref-reader-zoom"),
            p,
        ),
        zoom_preview_strip,
        setting_row(
            "pref-always-show-recipients",
            "始终显示收件人行",
            None,
            bool_switch(
                "sw-show-recip",
                prefs.always_show_recipients,
                false,
                move |val, _, cx| {
                    a_recip.update(cx, |app, cx| {
                        app.mutate_preferences(cx, |p| p.always_show_recipients = val);
                    });
                },
            ),
            false,
            is_hit(win, "pref-always-show-recipients"),
            p,
        ),
    ]);

    let topbar_desc = reader_hidden
        .then_some("当前主窗口已隐藏阅读器窗格，以下顶栏设置将在开启阅读器或独立窗口看信时生效");

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        .child(setting_group(
            "已读行为",
            None,
            CARD_MAX_WIDTH,
            vec![setting_row(
                "pref-read-mark-mode",
                "自动标记为已读时机",
                Some("控制点击选中未读邮件后何时提交已读状态"),
                combo_button(
                    "cb-read-mark",
                    lookup_label(
                        READ_MARK_OPTIONS,
                        &prefs.read_mark_mode.as_str(),
                        "打开即标记已读",
                    ),
                    READ_MARK_OPTIONS,
                    match prefs.read_mark_mode.as_str() {
                        "delay" => "delay",
                        "manual" => "manual",
                        _ => "shown",
                    },
                    false,
                    move |mode: &str, _, cx| {
                        a_mark.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |p| p.read_mark_mode = mode.to_string());
                        });
                    },
                ),
                false,
                is_hit(win, "pref-read-mark-mode"),
                p,
            )],
            p,
        ))
        .child(setting_group(
            "布局与正文字体主题",
            None,
            CARD_MAX_WIDTH,
            layout_rows,
            p,
        ))
        .child(setting_group(
            "阅读器顶栏与默认视图",
            topbar_desc,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-reader-show-account-chip",
                    "顶栏显示账号邮箱标签",
                    Some("在阅读器顶部操作栏显示当前邮件所属的邮箱账号标签"),
                    bool_switch(
                        "sw-rd-chip",
                        prefs.reader_show_account_chip,
                        false,
                        move |val, _, cx| {
                            a_chip.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.reader_show_account_chip = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-reader-show-account-chip"),
                    p,
                ),
                setting_row(
                    "pref-reader-show-theme-switch",
                    "顶栏显示明暗背景切换按钮",
                    Some("在顶栏提供单封邮件信纸浅色 / 深色临时切换入口"),
                    bool_switch(
                        "sw-rd-tsw",
                        prefs.reader_show_theme_switch,
                        false,
                        move |val, _, cx| {
                            a_tsw.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.reader_show_theme_switch = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-reader-show-theme-switch"),
                    p,
                ),
                setting_row(
                    "pref-reader-show-view-switch",
                    "顶栏显示简化阅读视图切换按钮",
                    Some("在顶栏提供纯文本简化视图与完整 HTML 视图切换入口"),
                    bool_switch(
                        "sw-rd-vsw",
                        prefs.reader_show_view_switch,
                        false,
                        move |val, _, cx| {
                            a_vsw.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.reader_show_view_switch = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-reader-show-view-switch"),
                    p,
                ),
                setting_row(
                    "pref-reader-default-mode",
                    "打开邮件时默认视图",
                    None,
                    combo_button(
                        "cb-rd-def-mode",
                        lookup_label(
                            READER_DEFAULT_MODE_OPTIONS,
                            &prefs.reader_default_mode.as_str(),
                            "保持当前选择",
                        ),
                        READER_DEFAULT_MODE_OPTIONS,
                        match prefs.reader_default_mode.as_str() {
                            "on" => "on",
                            "off" => "off",
                            _ => "remember",
                        },
                        false,
                        move |mode: &str, _, cx| {
                            a_def.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| {
                                    p.reader_default_mode = mode.to_string();
                                });
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-reader-default-mode"),
                    p,
                ),
            ],
            p,
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_zoom_steps_support_bounds_and_custom_values() {
        assert_eq!(reader_zoom_step_neighbors(50), (50, None, Some(60)));
        assert_eq!(reader_zoom_step_neighbors(100), (100, Some(90), Some(110)));
        assert_eq!(reader_zoom_step_neighbors(115), (115, Some(110), Some(125)));
        assert_eq!(reader_zoom_step_neighbors(250), (250, Some(200), None));
        assert_eq!(reader_zoom_step_neighbors(20), (50, None, Some(60)));
        assert_eq!(reader_zoom_step_neighbors(400), (250, Some(200), None));
    }
}
