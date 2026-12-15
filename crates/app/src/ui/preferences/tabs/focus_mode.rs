//! 偏好设置 — 专注模式页。

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, Context, Entity, IntoElement, ParentElement, SharedString, Styled,
};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, is_hit, lookup_label, prefs_switch_row, segmented_control,
    setting_group, setting_row, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

/// 专注模式消息列表布局（对齐 Linux `ListLayout`）。
const FOCUS_LAYOUT_OPTIONS: &[(&str, &str)] = &[
    ("经典双行", "cards"),
    ("宽表列视图", "single_line"),
    ("自动（宽窗宽表）", "automatic"),
];

/// 专注模式正文摘要行数（关闭 / 1-3 行）。
const FOCUS_PREVIEW_OPTIONS: &[(&str, Option<IconName>, u32)] = &[
    ("关闭", None, 0),
    ("1 行", None, 1),
    ("2 行", None, 2),
    ("3 行", None, 3),
];

pub(crate) fn render_focus_mode(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let prefs = app_entity.read(cx).prefs.clone();
    let focus_mode_on = app_entity.read(cx).focus_mode;
    let a_focus = app_entity.clone();
    let a_layout = app_entity.clone();
    let a_preview = app_entity.clone();

    // WP-05：通用开关行（value 读当前偏好，set 写回；命中高亮按 id 匹配）。
    let sw = |id: &'static str,
              label: &'static str,
              desc: Option<&'static str>,
              val: bool,
              disabled: bool,
              set: fn(&mut kitemail_mail_core::config::AppPreferences, bool)|
     -> AnyElement {
        prefs_switch_row(
            &app_entity,
            id,
            label,
            desc,
            val,
            disabled,
            is_hit(win, id),
            set,
            p,
        )
    };
    let sidebar_hidden = prefs.focus_hide_sidebar;
    let rail_disabled = sidebar_hidden || !prefs.focus_rail_sidebar;
    let accounts_disabled = sidebar_hidden || prefs.focus_hide_accounts;
    let list_hidden = prefs.focus_hide_list;
    let focus_layout_key = match prefs.focus_layout.as_str() {
        "single_line" => "single_line",
        "automatic" => "automatic",
        _ => "cards",
    };
    let headings_disabled = list_hidden || focus_layout_key == "cards";
    let preview_disabled = list_hidden || focus_layout_key == "single_line";
    let tags_below_disabled = list_hidden || prefs.focus_hide_subject;
    let hidden_sidebar_group_desc =
        sidebar_hidden.then_some("已开启隐藏整个侧边栏，此组选项当前不生效");

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        .when(!focus_mode_on, |el| {
            el.child(
                h_flex()
                    .w_full()
                    .px_3p5()
                    .py_2p5()
                    .gap_2p5()
                    .items_center()
                    .rounded(px(10.0))
                    .bg(p.accent_soft())
                    .border_1()
                    .border_color(p.accent.opacity(0.28))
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
                            .child("当前未开启专注模式，下方配置将在开启后自动生效"),
                    ),
            )
        })
        // 分组 1：专注模式。
        .child(setting_group(
            "专注模式",
            Some("开启后由本页决定侧边栏、列表与阅读器的布局，替代其他设置页的同类项；Ctrl+Shift+F 或主菜单可随时切换"),
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    SharedString::from("pref-focus-enabled-row"),
                    "启用专注模式",
                    Some("沉浸阅读：按下方各分组开关裁剪界面（当前会话生效，随主窗口即时切换）"),
                    bool_switch(
                        "sw-focus-enabled",
                        focus_mode_on,
                        false,
                        move |val, _, cx| {
                            a_focus.update(cx, |app, cx| app.set_focus_mode(val, cx));
                        },
                    ),
                    false,
                    is_hit(win, "pref-focus-enabled"),
                    p,
                ),
                sw(
                    "pref-focus-start",
                    "启动时自动进入专注模式",
                    None,
                    prefs.focus_start_enabled,
                    false,
                    |p, v| p.focus_start_enabled = v,
                ),
            ],
            p,
        ))
        // 分组 2：侧边栏。
        .child(setting_group(
            "侧边栏",
            None,
            CARD_MAX_WIDTH,
            vec![
                sw(
                    "pref-focus-hide-sidebar",
                    "隐藏整个侧边栏",
                    Some("整栏隐藏左侧导航，而非折叠为窄图标栏"),
                    prefs.focus_hide_sidebar,
                    false,
                    |p, v| p.focus_hide_sidebar = v,
                ),
                sw(
                    "pref-focus-rail-sidebar",
                    "折叠侧边栏为窄图标栏",
                    None,
                    prefs.focus_rail_sidebar,
                    sidebar_hidden,
                    |p, v| p.focus_rail_sidebar = v,
                ),
                sw(
                    "pref-focus-unread-counts",
                    "统一视图行显示未读计数",
                    None,
                    prefs.focus_unread_counts,
                    sidebar_hidden,
                    |p, v| p.focus_unread_counts = v,
                ),
                sw(
                    "pref-focus-rail-dots",
                    "窄图标栏以未读圆点代替计数",
                    None,
                    prefs.focus_rail_dots,
                    rail_disabled,
                    |p, v| p.focus_rail_dots = v,
                ),
                sw(
                    "pref-focus-hover-expand",
                    "悬停窄图标栏时滑出完整侧边栏",
                    None,
                    prefs.focus_hover_expand,
                    rail_disabled,
                    |p, v| p.focus_hover_expand = v,
                ),
                sw(
                    "pref-focus-hide-accounts",
                    "隐藏账号分区",
                    Some("仅保留统一视图分区"),
                    prefs.focus_hide_accounts,
                    sidebar_hidden,
                    |p, v| p.focus_hide_accounts = v,
                ),
                sw(
                    "pref-focus-fold-accounts",
                    "折叠账号为头像",
                    Some("展开的账号收起为其头像"),
                    prefs.focus_fold_accounts,
                    accounts_disabled,
                    |p, v| p.focus_fold_accounts = v,
                ),
                sw(
                    "pref-focus-click-folds",
                    "单击账号即折叠",
                    None,
                    prefs.focus_click_folds,
                    accounts_disabled,
                    |p, v| p.focus_click_folds = v,
                ),
                sw(
                    "pref-focus-fold-unified",
                    "折叠统一视图行",
                    None,
                    prefs.focus_fold_unified,
                    sidebar_hidden,
                    |p, v| p.focus_fold_unified = v,
                ),
            ],
            p,
        ))
        // 分组 3：统一视图。
        .child(setting_group(
            "统一视图",
            hidden_sidebar_group_desc,
            CARD_MAX_WIDTH,
            vec![
                sw(
                    "pref-focus-show-inboxes",
                    "统一收件箱",
                    None,
                    prefs.focus_show_inboxes,
                    sidebar_hidden,
                    |p, v| p.focus_show_inboxes = v,
                ),
                sw(
                    "pref-focus-unified-starred",
                    "已加星标",
                    None,
                    prefs.focus_unified_starred,
                    sidebar_hidden,
                    |p, v| p.focus_unified_starred = v,
                ),
                sw(
                    "pref-focus-unified-sent",
                    "已发送",
                    None,
                    prefs.focus_unified_sent,
                    sidebar_hidden,
                    |p, v| p.focus_unified_sent = v,
                ),
                sw(
                    "pref-focus-unified-drafts",
                    "草稿箱",
                    None,
                    prefs.focus_unified_drafts,
                    sidebar_hidden,
                    |p, v| p.focus_unified_drafts = v,
                ),
                sw(
                    "pref-focus-unified-archive",
                    "已归档",
                    None,
                    prefs.focus_unified_archive,
                    sidebar_hidden,
                    |p, v| p.focus_unified_archive = v,
                ),
                sw(
                    "pref-focus-unified-junk",
                    "垃圾邮件",
                    None,
                    prefs.focus_unified_junk,
                    sidebar_hidden,
                    |p, v| p.focus_unified_junk = v,
                ),
                sw(
                    "pref-focus-unified-trash",
                    "废纸篓",
                    None,
                    prefs.focus_unified_trash,
                    sidebar_hidden,
                    |p, v| p.focus_unified_trash = v,
                ),
                sw(
                    "pref-focus-unified-snoozed",
                    "稍后处理",
                    None,
                    prefs.focus_unified_snoozed,
                    sidebar_hidden,
                    |p, v| p.focus_unified_snoozed = v,
                ),
            ],
            p,
        ))
        // 分组 4：分区。
        .child(setting_group(
            "分区",
            hidden_sidebar_group_desc,
            CARD_MAX_WIDTH,
            vec![
                sw(
                    "pref-focus-show-favorites",
                    "收藏",
                    None,
                    prefs.focus_show_favorites,
                    sidebar_hidden,
                    |p, v| p.focus_show_favorites = v,
                ),
                sw(
                    "pref-focus-show-filters",
                    "筛选文件夹",
                    None,
                    prefs.focus_show_filters,
                    sidebar_hidden,
                    |p, v| p.focus_show_filters = v,
                ),
                sw(
                    "pref-focus-show-tags",
                    "标签",
                    None,
                    prefs.focus_show_tags,
                    sidebar_hidden,
                    |p, v| p.focus_show_tags = v,
                ),
                sw(
                    "pref-focus-show-contacts",
                    "联系人",
                    None,
                    prefs.focus_show_contacts,
                    sidebar_hidden,
                    |p, v| p.focus_show_contacts = v,
                ),
                sw(
                    "pref-focus-show-attachments",
                    "附件",
                    None,
                    prefs.focus_show_attachments,
                    sidebar_hidden,
                    |p, v| p.focus_show_attachments = v,
                ),
            ],
            p,
        ))
        // 分组 5：消息列表。
        .child(setting_group(
            "消息列表",
            None,
            CARD_MAX_WIDTH,
            vec![
                sw(
                    "pref-focus-hide-list",
                    "隐藏中间邮件列表",
                    Some("聚焦阅读当前邮件，隐藏列表窗格"),
                    prefs.focus_hide_list,
                    false,
                    |p, v| p.focus_hide_list = v,
                ),
                setting_row(
                    "pref-focus-layout",
                    "列表布局",
                    Some("经典双行或宽表列视图；自动模式在宽窗下切换为宽表列视图"),
                    combo_button(
                        "cb-focus-layout",
                        lookup_label(FOCUS_LAYOUT_OPTIONS, &focus_layout_key, "经典双行"),
                        FOCUS_LAYOUT_OPTIONS,
                        focus_layout_key,
                        list_hidden,
                        move |val: &str, _, cx| {
                            a_layout.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.focus_layout = val.to_string());
                            });
                        },
                    ),
                    list_hidden,
                    is_hit(win, "pref-focus-layout"),
                    p,
                ),
                sw(
                    "pref-focus-column-headings",
                    "显示列标题",
                    Some("仅在宽表列视图下显示可点击排序的列头"),
                    prefs.focus_column_headings,
                    headings_disabled,
                    |p, v| p.focus_column_headings = v,
                ),
                setting_row(
                    "pref-focus-preview-lines",
                    "正文摘要行数",
                    Some("经典双行卡片下显示的正文预览行数"),
                    segmented_control(
                        "seg-focus-preview-lines",
                        FOCUS_PREVIEW_OPTIONS,
                        prefs.focus_preview_lines.min(3),
                        preview_disabled,
                        p,
                        move |val: u32, _, cx| {
                            a_preview.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.focus_preview_lines = val);
                            });
                        },
                    ),
                    preview_disabled,
                    is_hit(win, "pref-focus-preview-lines"),
                    p,
                ),
                sw(
                    "pref-focus-list-header",
                    "折叠列表头部",
                    Some("除侧边栏开关外的全部收进 ⋯"),
                    prefs.focus_list_header,
                    list_hidden,
                    |p, v| p.focus_list_header = v,
                ),
                sw(
                    "pref-focus-hide-avatars",
                    "隐藏发件人头像",
                    None,
                    prefs.focus_hide_avatars,
                    list_hidden,
                    |p, v| p.focus_hide_avatars = v,
                ),
                sw(
                    "pref-focus-hide-subject",
                    "隐藏主题",
                    Some("标签胶囊随之隐藏"),
                    prefs.focus_hide_subject,
                    list_hidden,
                    |p, v| p.focus_hide_subject = v,
                ),
                sw(
                    "pref-focus-tags-below",
                    "标签置于文本下方",
                    None,
                    prefs.focus_tags_below,
                    tags_below_disabled,
                    |p, v| p.focus_tags_below = v,
                ),
                sw(
                    "pref-focus-hide-stars",
                    "隐藏星标",
                    None,
                    prefs.focus_hide_stars,
                    list_hidden,
                    |p, v| p.focus_hide_stars = v,
                ),
                sw(
                    "pref-focus-hide-attachment-icons",
                    "隐藏附件图标",
                    None,
                    prefs.focus_hide_attachment_icons,
                    list_hidden,
                    |p, v| p.focus_hide_attachment_icons = v,
                ),
            ],
            p,
        ))
        // 分组 6：阅读。
        .child(setting_group(
            "阅读",
            None,
            CARD_MAX_WIDTH,
            vec![
                sw(
                    "pref-focus-fold-toolbar",
                    "折叠阅读器工具栏",
                    Some("每个按钮收进其 ⋯ 菜单"),
                    prefs.focus_fold_toolbar,
                    false,
                    |p, v| p.focus_fold_toolbar = v,
                ),
                sw(
                    "pref-focus-reader-view",
                    "简化阅读视图",
                    Some("打开邮件即进入简化阅读视图"),
                    prefs.focus_reader_view,
                    false,
                    |p, v| p.focus_reader_view = v,
                ),
            ],
            p,
        ))
        .into_any_element()
}
