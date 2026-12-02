//! 偏好设置 — 会话与阅读页。

use gpui_kit::component::v_flex;
use gpui_kit::{px, AnyElement, Context, Entity, IntoElement, ParentElement, Styled};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, is_hit, lookup_label, setting_group, setting_row, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const READER_ZOOM_OPTIONS: &[(&str, u32)] = &[
    ("50%", 50),
    ("60%", 60),
    ("70%", 70),
    ("80%", 80),
    ("90%", 90),
    ("100%（默认）", 100),
    ("110%", 110),
    ("125%", 125),
    ("150%", 150),
    ("175%", 175),
    ("200%", 200),
    ("250%", 250),
];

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

const READER_POSITION_OPTIONS: &[(&str, &str)] = &[
    ("列表右侧（推荐）", "right"),
    ("列表下方", "below"),
    ("隐藏阅读器", "off"),
];

const MESSAGE_THEME_OPTIONS: &[(&str, &str)] = &[
    ("跟随界面主题", "system"),
    ("始终浅色信纸", "light"),
    ("始终深色信纸", "dark"),
];

const READER_DEFAULT_MODE_OPTIONS: &[(&str, &str)] = &[
    ("保持当前选择", "remember"),
    ("打开时默认简化视图", "on"),
    ("打开时默认完整 HTML", "off"),
];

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
                    "按最新回复置顶排列会话卡片",
                    Some("关闭则按历史顺序从最早一封向下浏览"),
                    bool_switch(
                        "sw-thread-newest",
                        prefs.thread_newest_first,
                        false,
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
    let a_zoom = app_entity.clone();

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
            vec![
                setting_row(
                    "pref-reader-position",
                    "阅读器窗格位置",
                    Some("可用 Ctrl+Alt+1 / 2 / 3 快捷键实时切换"),
                    combo_button(
                        "cb-reader-pos",
                        lookup_label(
                            READER_POSITION_OPTIONS,
                            &prefs.reader_position.as_str(),
                            "列表右侧（推荐）",
                        ),
                        READER_POSITION_OPTIONS,
                        match prefs.reader_position.as_str() {
                            "below" => "below",
                            "off" => "off",
                            _ => "right",
                        },
                        false,
                        move |pos: &str, _, cx| {
                            a_pos.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.reader_position = pos.to_string());
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-reader-position"),
                    p,
                ),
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
                    combo_button(
                        "cb-msg-theme",
                        lookup_label(
                            MESSAGE_THEME_OPTIONS,
                            &prefs.message_theme.as_str(),
                            "跟随界面主题",
                        ),
                        MESSAGE_THEME_OPTIONS,
                        match prefs.message_theme.as_str() {
                            "light" => "light",
                            "dark" => "dark",
                            _ => "system",
                        },
                        false,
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
                    Some("同时也可在阅读邮件时使用 Ctrl+= / Ctrl+- / Ctrl+0 快速调节"),
                    combo_button(
                        "cb-reader-zoom",
                        lookup_label(
                            READER_ZOOM_OPTIONS,
                            &prefs.reader_zoom_percent,
                            "100%（默认）",
                        ),
                        READER_ZOOM_OPTIONS,
                        prefs.reader_zoom_percent,
                        false,
                        move |val: u32, _, cx| {
                            a_zoom.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.reader_zoom_percent = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-reader-zoom"),
                    p,
                ),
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
            ],
            p,
        ))
        .child(setting_group(
            "阅读器顶栏与默认视图",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-reader-show-account-chip",
                    "顶栏显示账号邮箱标签",
                    None,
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
                    None,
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
                    None,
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
