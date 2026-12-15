//! 偏好设置 — 侧边栏页。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled,
};
use kitemail_mail_core::config::AppPreferences;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, is_hit, prefs_switch_row, segmented_control, setting_group, setting_row,
    take_search_scroll_anchor, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const DEFAULT_VIEW_OPTIONS: &[(&str, Option<IconName>, &str)] = &[
    ("统一收件箱", None, "unified"),
    ("恢复上次位置", None, "last"),
];

#[allow(clippy::too_many_arguments)]
fn unified_nav_switch_row(
    app_entity: &Entity<HylkiApp>,
    row_id: &'static str,
    switch_id: &'static str,
    icon: IconName,
    label: &'static str,
    value: bool,
    highlighted: bool,
    set: impl Fn(&mut AppPreferences, bool) + 'static,
    p: &HylkiPalette,
) -> AnyElement {
    let app = app_entity.clone();
    let highlight_bg = p.accent.opacity(0.18);
    let hover_bg = p.surface.opacity(0.65);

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
            el.anchor_scroll(take_search_scroll_anchor())
                .bg(highlight_bg)
        })
        .when(!highlighted, |el| el.hover(move |s| s.bg(hover_bg)))
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_2p5()
                .child(
                    Icon::new(icon)
                        .small()
                        .flex_shrink_0()
                        .text_color(p.text_muted),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text)
                        .child(label),
                ),
        )
        .child(div().flex_shrink_0().child(bool_switch(
            switch_id,
            value,
            false,
            move |val, _, cx| {
                app.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |p| set(p, val));
                });
            },
        )))
        .into_any_element()
}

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
    let a_restore = app_entity.clone();

    let defaults = AppPreferences::default();
    let is_default_unified = prefs.unified_show_inbox == defaults.unified_show_inbox
        && prefs.unified_show_unread == defaults.unified_show_unread
        && prefs.unified_show_starred == defaults.unified_show_starred
        && prefs.unified_show_sent == defaults.unified_show_sent
        && prefs.unified_show_drafts == defaults.unified_show_drafts
        && prefs.unified_show_archive == defaults.unified_show_archive
        && prefs.unified_show_junk == defaults.unified_show_junk
        && prefs.unified_show_trash == defaults.unified_show_trash
        && prefs.unified_show_snoozed == defaults.unified_show_snoozed;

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
                    segmented_control(
                        "seg-default-view",
                        DEFAULT_VIEW_OPTIONS,
                        if prefs.default_view == "last" {
                            "last"
                        } else {
                            "unified"
                        },
                        false,
                        p,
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
                    "窄图标栏下用未读圆点代替数字计数",
                    Some("折叠为窄图标栏后以简洁小圆点指示未读状态，避免数字徽标拥挤"),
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
                unified_nav_switch_row(
                    &app_entity,
                    "pref-unified-inbox",
                    "sw-u-inbox",
                    IconName::Inbox,
                    "统一收件箱",
                    prefs.unified_show_inbox,
                    is_hit(win, "pref-unified-inbox"),
                    |p, v| p.unified_show_inbox = v,
                    p,
                ),
                unified_nav_switch_row(
                    &app_entity,
                    "pref-unified-unread",
                    "sw-u-unread",
                    IconName::Mail,
                    "未读",
                    prefs.unified_show_unread,
                    is_hit(win, "pref-unified-unread"),
                    |p, v| p.unified_show_unread = v,
                    p,
                ),
                unified_nav_switch_row(
                    &app_entity,
                    "pref-unified-starred",
                    "sw-u-starred",
                    IconName::Star,
                    "已加星标",
                    prefs.unified_show_starred,
                    is_hit(win, "pref-unified-starred"),
                    |p, v| p.unified_show_starred = v,
                    p,
                ),
                unified_nav_switch_row(
                    &app_entity,
                    "pref-unified-sent",
                    "sw-u-sent",
                    IconName::Send,
                    "已发送",
                    prefs.unified_show_sent,
                    is_hit(win, "pref-unified-sent"),
                    |p, v| p.unified_show_sent = v,
                    p,
                ),
                unified_nav_switch_row(
                    &app_entity,
                    "pref-unified-drafts",
                    "sw-u-drafts",
                    IconName::Pencil,
                    "草稿箱",
                    prefs.unified_show_drafts,
                    is_hit(win, "pref-unified-drafts"),
                    |p, v| p.unified_show_drafts = v,
                    p,
                ),
                unified_nav_switch_row(
                    &app_entity,
                    "pref-unified-archive",
                    "sw-u-archive",
                    IconName::Archive,
                    "已归档",
                    prefs.unified_show_archive,
                    is_hit(win, "pref-unified-archive"),
                    |p, v| p.unified_show_archive = v,
                    p,
                ),
                unified_nav_switch_row(
                    &app_entity,
                    "pref-unified-junk",
                    "sw-u-junk",
                    IconName::Ban,
                    "垃圾邮件",
                    prefs.unified_show_junk,
                    is_hit(win, "pref-unified-junk"),
                    |p, v| p.unified_show_junk = v,
                    p,
                ),
                unified_nav_switch_row(
                    &app_entity,
                    "pref-unified-trash",
                    "sw-u-trash",
                    IconName::Trash,
                    "废纸篓",
                    prefs.unified_show_trash,
                    is_hit(win, "pref-unified-trash"),
                    |p, v| p.unified_show_trash = v,
                    p,
                ),
                unified_nav_switch_row(
                    &app_entity,
                    "pref-unified-snoozed",
                    "sw-u-snoozed",
                    IconName::AlarmClock,
                    "稍后处理",
                    prefs.unified_show_snoozed,
                    is_hit(win, "pref-unified-snoozed"),
                    |p, v| p.unified_show_snoozed = v,
                    p,
                ),
                h_flex()
                    .px_4()
                    .py_2p5()
                    .justify_end()
                    .child(
                        Button::new("btn-unified-restore")
                            .outline()
                            .compact()
                            .disabled(is_default_unified)
                            .label("恢复默认显示")
                            .on_click(move |_, _, cx| {
                                a_restore.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, |p| {
                                        let d = AppPreferences::default();
                                        p.unified_show_inbox = d.unified_show_inbox;
                                        p.unified_show_unread = d.unified_show_unread;
                                        p.unified_show_starred = d.unified_show_starred;
                                        p.unified_show_sent = d.unified_show_sent;
                                        p.unified_show_drafts = d.unified_show_drafts;
                                        p.unified_show_archive = d.unified_show_archive;
                                        p.unified_show_junk = d.unified_show_junk;
                                        p.unified_show_trash = d.unified_show_trash;
                                        p.unified_show_snoozed = d.unified_show_snoozed;
                                    });
                                });
                            }),
                    )
                    .into_any_element(),
            ],
            p,
        ))
        .child(setting_group(
            "扩展分区",
            Some("控制筛选文件夹、智能文件夹与标签等分区入口的显示"),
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
