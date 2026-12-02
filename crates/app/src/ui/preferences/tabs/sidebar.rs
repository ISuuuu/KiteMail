//! 偏好设置 — 侧边栏页。

use gpui_kit::component::v_flex;
use gpui_kit::{px, AnyElement, Context, Entity, IntoElement, ParentElement, Styled};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, is_hit, lookup_label, prefs_switch_row, setting_group, setting_row,
    CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const DEFAULT_VIEW_OPTIONS: &[(&str, &str)] =
    &[("统一收件箱", "unified"), ("恢复上次位置", "last")];

pub(crate) fn render_sidebar(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let prefs = app_entity.read(cx).prefs.clone();
    let a1 = app_entity.clone();
    let a2 = app_entity.clone();
    let a3 = app_entity.clone();
    let a4 = app_entity.clone();
    let a5 = app_entity.clone();
    let a6 = app_entity.clone();
    let u1 = app_entity.clone();
    let u2 = app_entity.clone();
    let u3 = app_entity.clone();
    let u4 = app_entity.clone();
    let u5 = app_entity.clone();

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        .child(setting_group(
            "侧边栏区段与折叠",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-default-view",
                    "启动时默认打开视图",
                    Some("选择每次冷启动定位的视图或恢复上一次阅读的文件夹"),
                    combo_button(
                        "cb-default-view",
                        lookup_label(
                            DEFAULT_VIEW_OPTIONS,
                            &prefs.default_view.as_str(),
                            "统一收件箱",
                        ),
                        DEFAULT_VIEW_OPTIONS,
                        if prefs.default_view == "last" {
                            "last"
                        } else {
                            "unified"
                        },
                        false,
                        move |val: &str, _, cx| {
                            a6.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.default_view = val.to_string());
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-default-view"),
                    p,
                ),
                setting_row(
                    "pref-show-accounts",
                    "显示账号与文件夹列表",
                    Some("可用 Ctrl+Shift+A 快速显隐账号树"),
                    bool_switch(
                        "sw-show-acc",
                        prefs.show_accounts,
                        false,
                        move |val, _, cx| {
                            a1.update(cx, |app, cx| {
                                app.set_show_accounts(val, cx);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-show-accounts"),
                    p,
                ),
                setting_row(
                    "pref-sidebar-contacts",
                    "显示「联系人」入口",
                    None,
                    bool_switch(
                        "sw-sb-contacts",
                        prefs.sidebar_show_contacts,
                        false,
                        move |val, _, cx| {
                            a2.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.sidebar_show_contacts = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-sidebar-contacts"),
                    p,
                ),
                setting_row(
                    "pref-sidebar-attachments",
                    "显示「附件总览」入口",
                    None,
                    bool_switch(
                        "sw-sb-att",
                        prefs.sidebar_show_attachments,
                        false,
                        move |val, _, cx| {
                            a3.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.sidebar_show_attachments = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-sidebar-attachments"),
                    p,
                ),
                setting_row(
                    "pref-remember-sidebar",
                    "记住侧边栏折叠状态",
                    Some("重启时恢复上次完整侧边栏或窄图标栏状态"),
                    bool_switch(
                        "sw-sb-remember",
                        prefs.remember_sidebar_collapsed,
                        false,
                        move |val, _, cx| {
                            a4.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.remember_sidebar_collapsed = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-remember-sidebar"),
                    p,
                ),
                setting_row(
                    "pref-rail-dots",
                    "窄栏模式下用未读圆点代替数字计数",
                    None,
                    bool_switch(
                        "sw-rail-dots",
                        prefs.rail_unread_dots,
                        false,
                        move |val, _, cx| {
                            a5.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.rail_unread_dots = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-rail-dots"),
                    p,
                ),
            ],
            p,
        ))
        .child(setting_group(
            "统一视图导航项",
            Some("控制侧边栏顶部跨账号统一视图入口的显示与隐藏"),
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-unified-inbox",
                    "显示「统一收件箱」",
                    None,
                    bool_switch(
                        "sw-u-inbox",
                        prefs.unified_show_inbox,
                        false,
                        move |val, _, cx| {
                            u1.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.unified_show_inbox = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-unified-inbox"),
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-unified-unread",
                    "显示「未读」",
                    None,
                    prefs.unified_show_unread,
                    false,
                    is_hit(win, "pref-unified-unread"),
                    |p, v| p.unified_show_unread = v,
                    p,
                ),
                setting_row(
                    "pref-unified-starred",
                    "显示「已加星标」",
                    None,
                    bool_switch(
                        "sw-u-starred",
                        prefs.unified_show_starred,
                        false,
                        move |val, _, cx| {
                            u2.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.unified_show_starred = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-unified-starred"),
                    p,
                ),
                setting_row(
                    "pref-unified-sent",
                    "显示「已发送」",
                    None,
                    bool_switch(
                        "sw-u-sent",
                        prefs.unified_show_sent,
                        false,
                        move |val, _, cx| {
                            u3.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.unified_show_sent = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-unified-sent"),
                    p,
                ),
                setting_row(
                    "pref-unified-drafts",
                    "显示「草稿箱」",
                    None,
                    bool_switch(
                        "sw-u-drafts",
                        prefs.unified_show_drafts,
                        false,
                        move |val, _, cx| {
                            u4.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.unified_show_drafts = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-unified-drafts"),
                    p,
                ),
                setting_row(
                    "pref-unified-archive",
                    "显示「已归档」",
                    None,
                    bool_switch(
                        "sw-u-archive",
                        prefs.unified_show_archive,
                        false,
                        move |val, _, cx| {
                            u5.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.unified_show_archive = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-unified-archive"),
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-unified-junk",
                    "显示「垃圾邮件」",
                    None,
                    prefs.unified_show_junk,
                    false,
                    is_hit(win, "pref-unified-junk"),
                    |p, v| p.unified_show_junk = v,
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-unified-trash",
                    "显示「废纸篓」",
                    None,
                    prefs.unified_show_trash,
                    false,
                    is_hit(win, "pref-unified-trash"),
                    |p, v| p.unified_show_trash = v,
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-unified-snoozed",
                    "显示「稍后处理」",
                    None,
                    prefs.unified_show_snoozed,
                    false,
                    is_hit(win, "pref-unified-snoozed"),
                    |p, v| p.unified_show_snoozed = v,
                    p,
                ),
            ],
            p,
        ))
        // WP-05：分区分组（对齐 Linux sidebar.rs 页 "Sections" 组）。
        .child(setting_group(
            "分区分组",
            Some("控制筛选文件夹 / 智能文件夹 / 标签等分区入口的显示（分区的实际渲染随侧边栏分区工作落地）"),
            CARD_MAX_WIDTH,
            vec![
                prefs_switch_row(
                    &app_entity,
                    "pref-sidebar-filtered",
                    "显示「筛选文件夹」分区",
                    None,
                    prefs.sidebar_show_filtered,
                    false,
                    is_hit(win, "pref-sidebar-filtered"),
                    |p, v| p.sidebar_show_filtered = v,
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-sidebar-smart",
                    "显示「智能文件夹」分区",
                    None,
                    prefs.sidebar_show_smart,
                    false,
                    is_hit(win, "pref-sidebar-smart"),
                    |p, v| p.sidebar_show_smart = v,
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-sidebar-tags",
                    "显示「标签」分区",
                    None,
                    prefs.sidebar_show_tags,
                    false,
                    is_hit(win, "pref-sidebar-tags"),
                    |p, v| p.sidebar_show_tags = v,
                    p,
                ),
            ],
            p,
        ))
        .into_any_element()
}
