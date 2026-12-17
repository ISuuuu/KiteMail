//! 偏好设置 — 智能文件夹页（可视化条件构造器 + 常用模板 + 高级表达式模式）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, ScrollAnchor, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::config::SmartFolderConfig;
use kitemail_mail_core::search_query::SearchQuery;

use crate::app::{smart_folder_icon, HylkiApp};
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    arm_search_scroll_anchor, combo_button, combo_button_dynamic, empty_row, is_hit,
    request_reveal_scroll, search_scroll_anchor_consumed, setting_group, take_reveal_scroll_anchor,
    CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const SMART_ICON_OPTIONS: &[(&str, &str)] = &[
    ("智能搜索", "folder-search"),
    ("星标重要", "star"),
    ("收件箱", "inbox"),
    ("标签", "tag"),
    ("筛选", "filter"),
];

const READ_FILTER_OPTIONS: &[(&str, &str)] = &[
    ("已读：全部", "any"),
    ("仅未读", "unread"),
    ("仅已读", "read"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ReadFilter {
    #[default]
    Any,
    Unread,
    Read,
}

impl ReadFilter {
    fn as_key(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Unread => "unread",
            Self::Read => "read",
        }
    }

    fn from_key(key: &str) -> Self {
        match key {
            "unread" => Self::Unread,
            "read" => Self::Read,
            _ => Self::Any,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Any => "已读：全部",
            Self::Unread => "仅未读",
            Self::Read => "仅已读",
        }
    }
}

/// 可视化条件表单的纯数据结构，与标准搜索表达式双向互转。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SmartQueryBuilder {
    pub(crate) from: String,
    pub(crate) subject: String,
    pub(crate) keyword: String,
    pub(crate) tag: String,
    pub(crate) read_filter: ReadFilter,
    pub(crate) starred: bool,
    pub(crate) has_attachment: bool,
}

struct SmartPreset {
    id: &'static str,
    label: &'static str,
    name: &'static str,
    icon: &'static str,
    read_filter: ReadFilter,
    starred: bool,
    has_attachment: bool,
}

const SMART_PRESETS: &[SmartPreset] = &[
    SmartPreset {
        id: "sf-preset-unread",
        label: "未读邮件",
        name: "未读邮件",
        icon: "inbox",
        read_filter: ReadFilter::Unread,
        starred: false,
        has_attachment: false,
    },
    SmartPreset {
        id: "sf-preset-starred",
        label: "星标重要",
        name: "星标重要",
        icon: "star",
        read_filter: ReadFilter::Any,
        starred: true,
        has_attachment: false,
    },
    SmartPreset {
        id: "sf-preset-attachment",
        label: "含附件",
        name: "含附件",
        icon: "folder-search",
        read_filter: ReadFilter::Any,
        starred: false,
        has_attachment: true,
    },
    SmartPreset {
        id: "sf-preset-unread-att",
        label: "未读含附件",
        name: "未读含附件",
        icon: "filter",
        read_filter: ReadFilter::Unread,
        starred: false,
        has_attachment: true,
    },
];

fn format_operator(key: &str, raw_val: &str) -> Option<String> {
    let cleaned = raw_val.trim().replace('"', "");
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.chars().any(char::is_whitespace) {
        Some(format!("{key}:\"{cleaned}\""))
    } else {
        Some(format!("{key}:{cleaned}"))
    }
}

/// 将可视化表单条件拼装为底层 `SearchQuery` 可直接解析的表达式字符串。
pub(crate) fn build_smart_query(builder: &SmartQueryBuilder) -> String {
    let mut parts = Vec::new();
    if let Some(op) = format_operator("from", &builder.from) {
        parts.push(op);
    }
    if let Some(op) = format_operator("subject", &builder.subject) {
        parts.push(op);
    }
    if let Some(op) = format_operator("tag", &builder.tag) {
        parts.push(op);
    }
    match builder.read_filter {
        ReadFilter::Any => {}
        ReadFilter::Unread => parts.push("is:unread".to_string()),
        ReadFilter::Read => parts.push("is:read".to_string()),
    }
    if builder.starred {
        parts.push("is:starred".to_string());
    }
    if builder.has_attachment {
        parts.push("has:attachment".to_string());
    }
    let kw = builder.keyword.trim();
    if !kw.is_empty() {
        parts.push(kw.to_string());
    }
    parts.join(" ")
}

/// 反解析表达式为可视化表单；若表达式包含 `to:`、`in:` 或多个同名字段等高级语法，
/// 返回的第二个字段为 `true`，提醒 UI 自动切到高级表达式模式以保留完整条件。
pub(crate) fn decompose_smart_query(raw: &str) -> (SmartQueryBuilder, bool) {
    let q = SearchQuery::parse(raw);
    let advanced_only = !q.to.is_empty()
        || !q.folder.is_empty()
        || q.from.len() > 1
        || q.subject.len() > 1
        || q.tags.len() > 1;
    let keyword = q
        .terms
        .iter()
        .map(|t| {
            if t.chars().any(char::is_whitespace) {
                format!("\"{t}\"")
            } else {
                t.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let read_filter = match q.unread {
        Some(true) => ReadFilter::Unread,
        Some(false) => ReadFilter::Read,
        None => ReadFilter::Any,
    };
    let builder = SmartQueryBuilder {
        from: q.from.first().cloned().unwrap_or_default(),
        subject: q.subject.first().cloned().unwrap_or_default(),
        keyword,
        tag: q.tags.first().cloned().unwrap_or_default(),
        read_filter,
        starred: q.starred,
        has_attachment: q.attachment,
    };
    (builder, advanced_only)
}

/// 将保存的表达式渲染成普通用户易读的中文条件摘要。
pub(crate) fn describe_smart_query(raw: &str) -> String {
    let (b, advanced_only) = decompose_smart_query(raw);
    if advanced_only {
        return format!("表达式: {}", raw.trim());
    }
    let mut parts = Vec::new();
    if !b.from.is_empty() {
        parts.push(format!("发件人含 {}", b.from));
    }
    if !b.subject.is_empty() {
        parts.push(format!("主题含 {}", b.subject));
    }
    if !b.tag.is_empty() {
        parts.push(format!("标签: {}", b.tag));
    }
    match b.read_filter {
        ReadFilter::Any => {}
        ReadFilter::Unread => parts.push("仅未读".to_string()),
        ReadFilter::Read => parts.push("仅已读".to_string()),
    }
    if b.starred {
        parts.push("仅星标".to_string());
    }
    if b.has_attachment {
        parts.push("含附件".to_string());
    }
    if !b.keyword.is_empty() {
        parts.push(format!("关键词: {}", b.keyword));
    }
    if parts.is_empty() {
        format!("表达式: {}", raw.trim())
    } else {
        parts.join(" · ")
    }
}

pub(crate) struct SmartFoldersTabState {
    pub(crate) name_input: Entity<InputState>,
    pub(crate) from_input: Entity<InputState>,
    pub(crate) subject_input: Entity<InputState>,
    pub(crate) keyword_input: Entity<InputState>,
    pub(crate) query_input: Entity<InputState>,
    pub(crate) icon: String,
    pub(crate) account_email: String,
    pub(crate) tag: String,
    pub(crate) read_filter: ReadFilter,
    pub(crate) starred: bool,
    pub(crate) has_attachment: bool,
    pub(crate) advanced_mode: bool,
    pub(crate) editing_id: Option<u32>,
    pub(crate) confirm_delete_id: Option<u32>,
}

impl SmartFoldersTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        Self {
            name_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("智能文件夹名称（如：未读账单）")
            }),
            from_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("发件人包含（如：billing@、张三）")
            }),
            subject_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("主题包含（如：发票、周报）")),
            keyword_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("正文或任意关键词（选填）")),
            query_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("搜索表达式（如：from:billing is:unread）")
            }),
            icon: "folder-search".to_string(),
            account_email: String::new(),
            tag: String::new(),
            read_filter: ReadFilter::Any,
            starred: false,
            has_attachment: false,
            advanced_mode: false,
            editing_id: None,
            confirm_delete_id: None,
        }
    }

    fn current_builder(&self, cx: &Context<SettingsWindow>) -> SmartQueryBuilder {
        SmartQueryBuilder {
            from: self.from_input.read(cx).value().trim().to_string(),
            subject: self.subject_input.read(cx).value().trim().to_string(),
            keyword: self.keyword_input.read(cx).value().trim().to_string(),
            tag: self.tag.clone(),
            read_filter: self.read_filter,
            starred: self.starred,
            has_attachment: self.has_attachment,
        }
    }

    fn apply_builder(
        &mut self,
        builder: SmartQueryBuilder,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) {
        self.tag = builder.tag;
        self.read_filter = builder.read_filter;
        self.starred = builder.starred;
        self.has_attachment = builder.has_attachment;
        let from_in = self.from_input.clone();
        let subject_in = self.subject_input.clone();
        let keyword_in = self.keyword_input.clone();
        from_in.update(cx, |s, cx| s.set_value(builder.from, window, cx));
        subject_in.update(cx, |s, cx| s.set_value(builder.subject, window, cx));
        keyword_in.update(cx, |s, cx| s.set_value(builder.keyword, window, cx));
    }

    fn reset_editor(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        self.editing_id = None;
        self.confirm_delete_id = None;
        self.icon = "folder-search".to_string();
        self.account_email.clear();
        self.advanced_mode = false;
        self.apply_builder(SmartQueryBuilder::default(), window, cx);
        let name_in = self.name_input.clone();
        let query_in = self.query_input.clone();
        name_in.update(cx, |s, cx| s.set_value("", window, cx));
        query_in.update(cx, |s, cx| s.set_value("", window, cx));
    }
}

impl SettingsWindow {
    pub(crate) fn ensure_smart_folders_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut SmartFoldersTabState {
        self.tabs
            .smart_folders
            .get_or_insert_with(|| SmartFoldersTabState::new(window, cx))
    }
}

fn field_block(label: &'static str, control: AnyElement, p: &HylkiPalette) -> AnyElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_muted)
                .child(label),
        )
        .child(control)
        .into_any_element()
}

pub(crate) fn render_smart_folders(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_smart_folders_state(window, cx);
    let Some(tab) = win.tabs.smart_folders.as_ref() else {
        return div().into_any_element();
    };
    let (prefs, accounts, available_tags, demo_mode) = {
        let app = app_entity.read(cx);
        (
            app.prefs.clone(),
            app.accounts.clone(),
            app.available_tags.clone(),
            app.demo_mode,
        )
    };

    let editing_id = tab.editing_id;
    let confirm_delete_id = tab.confirm_delete_id;
    let mut list_rows: Vec<AnyElement> = Vec::new();
    if prefs.smart_folders.is_empty() {
        list_rows.push(empty_row(
            "尚未创建智能文件夹，可在下方选择常用模板或按条件快速创建。",
            p,
        ));
    } else {
        for (idx, sf) in prefs.smart_folders.iter().enumerate() {
            let app_del = app_entity.clone();
            let sf_clone = sf.clone();
            let id = sf.id;
            let row_is_editing = editing_id == Some(id);
            let confirming_delete = confirm_delete_id == Some(id);
            let preview_icon = smart_folder_icon(&sf.icon);
            let scope = if sf.account_email.is_empty() {
                "全部账号".to_string()
            } else {
                sf.account_email.clone()
            };
            let summary = describe_smart_query(&sf.query);
            let hover_bg = p.surface.opacity(0.65);
            list_rows.push(
                h_flex()
                    .id(("sf-list-row", idx))
                    .w_full()
                    .min_h(px(58.0))
                    .px_4()
                    .py_2p5()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .when(row_is_editing, |el| el.bg(p.accent.opacity(0.08)))
                    .when(!row_is_editing && !demo_mode, |el| {
                        el.hover(move |s| s.bg(hover_bg))
                    })
                    .child(
                        div()
                            .size(px(32.0))
                            .flex_shrink_0()
                            .rounded(px(8.0))
                            .bg(p.accent_soft())
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(preview_icon)
                                    .with_size(px(16.0))
                                    .text_color(p.accent),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text)
                                            .truncate()
                                            .child(SharedString::from(sf.name.clone())),
                                    )
                                    .child(
                                        div()
                                            .max_w(px(180.0))
                                            .truncate()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(4.0))
                                            .bg(p.surface)
                                            .border_1()
                                            .border_color(p.border)
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .flex_shrink_0()
                                            .child(SharedString::from(scope)),
                                    )
                                    .when(row_is_editing, |el| {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(px(4.0))
                                                .bg(p.accent_soft())
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.accent)
                                                .flex_shrink_0()
                                                .child("编辑中"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .truncate()
                                    .child(SharedString::from(summary)),
                            ),
                    )
                    .child(if confirming_delete {
                        h_flex()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                Button::new(("sf-del-cancel", idx))
                                    .outline()
                                    .compact()
                                    .disabled(demo_mode)
                                    .label("取消")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let tab = this.ensure_smart_folders_state(window, cx);
                                        tab.confirm_delete_id = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(("sf-del-confirm", idx))
                                    .danger()
                                    .compact()
                                    .disabled(demo_mode)
                                    .label("确认删除")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        app_del.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |prefs| {
                                                prefs.smart_folders.retain(|x| x.id != id);
                                            });
                                            if app.active_smart_folder_id == Some(id) {
                                                app.active_smart_folder_id = None;
                                                app.search_account_id = None;
                                                app.reset_list_pagination();
                                                app.reload_current_page(cx);
                                            }
                                        });
                                        if let Some(tab) = this.tabs.smart_folders.as_mut() {
                                            tab.confirm_delete_id = None;
                                            if tab.editing_id == Some(id) {
                                                tab.reset_editor(window, cx);
                                            }
                                        }
                                        cx.notify();
                                    })),
                            )
                    } else {
                        h_flex()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                Button::new(("sf-edit", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode)
                                    .icon(IconName::Pencil)
                                    .tooltip("编辑智能文件夹")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let tab = this.ensure_smart_folders_state(window, cx);
                                        tab.editing_id = Some(sf_clone.id);
                                        tab.confirm_delete_id = None;
                                        request_reveal_scroll("pref-smart-folders-editor");
                                        tab.icon = sf_clone.icon.clone();
                                        tab.account_email = sf_clone.account_email.clone();
                                        let (builder, advanced_only) =
                                            decompose_smart_query(&sf_clone.query);
                                        tab.advanced_mode = advanced_only;
                                        tab.apply_builder(builder, window, cx);
                                        let name_in = tab.name_input.clone();
                                        let query_in = tab.query_input.clone();
                                        let name_val = sf_clone.name.clone();
                                        let query_val = sf_clone.query.clone();
                                        name_in
                                            .update(cx, |s, cx| s.set_value(name_val, window, cx));
                                        query_in
                                            .update(cx, |s, cx| s.set_value(query_val, window, cx));
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(("sf-del", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode)
                                    .icon(IconName::Trash)
                                    .tooltip("删除智能文件夹")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let tab = this.ensure_smart_folders_state(window, cx);
                                        tab.confirm_delete_id = Some(id);
                                        cx.notify();
                                    })),
                            )
                    })
                    .into_any_element(),
            );
        }
    }

    let (icon_lbl, icon_cur) = SMART_ICON_OPTIONS
        .iter()
        .find(|(_, v)| *v == tab.icon)
        .copied()
        .unwrap_or(("智能搜索", "folder-search"));
    let mut acc_opts: Vec<(SharedString, String)> =
        vec![(SharedString::from("全部账号"), String::new())];
    for a in &accounts {
        acc_opts.push((SharedString::from(a.email.clone()), a.email.clone()));
    }
    let acc_lbl = acc_opts
        .iter()
        .find(|(_, e)| e == &tab.account_email)
        .map(|(l, _)| l.clone())
        .unwrap_or_else(|| SharedString::from("全部账号"));

    let mut tag_opts: Vec<(SharedString, String)> =
        vec![(SharedString::from("不限标签"), String::new())];
    for t in &available_tags {
        tag_opts.push((SharedString::from(t.name.clone()), t.name.clone()));
    }
    if !tab.tag.is_empty() && !tag_opts.iter().any(|(_, v)| v == &tab.tag) {
        tag_opts.push((SharedString::from(tab.tag.clone()), tab.tag.clone()));
    }
    let tag_lbl = tag_opts
        .iter()
        .find(|(_, v)| v == &tab.tag)
        .map(|(l, _)| l.clone())
        .unwrap_or_else(|| SharedString::from("不限标签"));

    let is_editing = editing_id.is_some();
    let advanced_mode = tab.advanced_mode;
    let starred = tab.starred;
    let has_attachment = tab.has_attachment;
    let read_filter = tab.read_filter;
    let preview_query = if advanced_mode {
        tab.query_input.read(cx).value().trim().to_string()
    } else {
        build_smart_query(&tab.current_builder(cx))
    };
    let has_any_draft = !tab.name_input.read(cx).value().trim().is_empty()
        || !preview_query.is_empty()
        || !tab.account_email.is_empty();

    let win_icon = cx.entity();
    let win_acc = cx.entity();
    let win_read = cx.entity();
    let win_tag = cx.entity();
    let app_add = app_entity.clone();

    let mut preset_chips = h_flex().w_full().flex_wrap().gap_2().items_center();
    for preset in SMART_PRESETS {
        let p_name = preset.name;
        let p_icon = preset.icon;
        let p_read = preset.read_filter;
        let p_starred = preset.starred;
        let p_att = preset.has_attachment;
        preset_chips = preset_chips.child(
            Button::new(preset.id)
                .outline()
                .compact()
                .disabled(demo_mode)
                .icon(smart_folder_icon(p_icon))
                .label(preset.label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let tab = this.ensure_smart_folders_state(window, cx);
                    tab.advanced_mode = false;
                    tab.icon = p_icon.to_string();
                    let builder = SmartQueryBuilder {
                        read_filter: p_read,
                        starred: p_starred,
                        has_attachment: p_att,
                        ..SmartQueryBuilder::default()
                    };
                    let generated = build_smart_query(&builder);
                    tab.apply_builder(builder, window, cx);
                    let name_in = tab.name_input.clone();
                    let query_in = tab.query_input.clone();
                    if name_in.read(cx).value().trim().is_empty() || tab.editing_id.is_none() {
                        name_in.update(cx, |s, cx| s.set_value(p_name, window, cx));
                    }
                    query_in.update(cx, |s, cx| s.set_value(generated, window, cx));
                    cx.notify();
                })),
        );
    }

    let preset_section = v_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_2()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text_muted)
                .child("常用模板（点击一键填充）"),
        )
        .child(preset_chips)
        .into_any_element();

    let basic_section = v_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_2p5()
        .child(field_block(
            "文件夹名称",
            Input::new(&tab.name_input)
                .cleanable(true)
                .into_any_element(),
            p,
        ))
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .items_end()
                .child(field_block(
                    "显示图标",
                    Button::new("cb-sf-icon")
                        .outline()
                        .compact()
                        .disabled(demo_mode)
                        .icon(smart_folder_icon(icon_cur))
                        .label(icon_lbl)
                        .dropdown_caret(true)
                        .dropdown_menu(move |mut menu, _, _| {
                            for (label, value) in SMART_ICON_OPTIONS {
                                let value = *value;
                                let win_icon = win_icon.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(*label)
                                        .icon(smart_folder_icon(value))
                                        .checked(value == icon_cur)
                                        .on_click(move |_, _, cx| {
                                            win_icon.update(cx, |w, cx| {
                                                if let Some(tab) = w.tabs.smart_folders.as_mut() {
                                                    tab.icon = value.to_string();
                                                }
                                                cx.notify();
                                            });
                                        }),
                                );
                            }
                            menu
                        })
                        .into_any_element(),
                    p,
                ))
                .child(field_block(
                    "作用账号范围",
                    combo_button_dynamic(
                        "cb-sf-acc",
                        acc_lbl,
                        acc_opts,
                        tab.account_email.clone(),
                        demo_mode,
                        move |val, _, cx| {
                            win_acc.update(cx, |w, cx| {
                                if let Some(tab) = w.tabs.smart_folders.as_mut() {
                                    tab.account_email = val;
                                }
                                cx.notify();
                            });
                        },
                    ),
                    p,
                )),
        )
        .into_any_element();

    let star_btn = if starred {
        Button::new("sf-toggle-star").primary()
    } else {
        Button::new("sf-toggle-star").outline()
    }
    .compact()
    .disabled(demo_mode)
    .icon(IconName::Star)
    .label("仅星标")
    .on_click(cx.listener(|this, _, window, cx| {
        let tab = this.ensure_smart_folders_state(window, cx);
        tab.starred = !tab.starred;
        cx.notify();
    }));

    let att_btn = if has_attachment {
        Button::new("sf-toggle-att").primary()
    } else {
        Button::new("sf-toggle-att").outline()
    }
    .compact()
    .disabled(demo_mode)
    .icon(IconName::Paperclip)
    .label("仅含附件")
    .on_click(cx.listener(|this, _, window, cx| {
        let tab = this.ensure_smart_folders_state(window, cx);
        tab.has_attachment = !tab.has_attachment;
        cx.notify();
    }));

    let mode_switch_btn = if advanced_mode {
        Button::new("sf-mode-visual")
            .ghost()
            .compact()
            .disabled(demo_mode)
            .label("返回可视化条件")
            .on_click(cx.listener(|this, _, window, cx| {
                let tab = this.ensure_smart_folders_state(window, cx);
                let raw = tab.query_input.read(cx).value().trim().to_string();
                let (builder, advanced_only) = decompose_smart_query(&raw);
                if advanced_only {
                    this.push_feedback_toast(
                        "pref-smart-folders",
                        false,
                        "当前表达式包含高级语法（如 to:/in: 或多条件），已保留高级模式以免丢失条件",
                        cx,
                    );
                } else {
                    tab.advanced_mode = false;
                    tab.apply_builder(builder, window, cx);
                }
                cx.notify();
            }))
    } else {
        Button::new("sf-mode-advanced")
            .ghost()
            .compact()
            .disabled(demo_mode)
            .label("切换高级表达式")
            .on_click(cx.listener(|this, _, window, cx| {
                let tab = this.ensure_smart_folders_state(window, cx);
                let generated = build_smart_query(&tab.current_builder(cx));
                tab.advanced_mode = true;
                let query_in = tab.query_input.clone();
                query_in.update(cx, |s, cx| s.set_value(generated, window, cx));
                cx.notify();
            }))
    };

    let condition_body: AnyElement = if advanced_mode {
        v_flex()
            .w_full()
            .gap_2()
            .child(Input::new(&tab.query_input).cleanable(true))
            .child(
                div()
                    .px_3()
                    .py_2()
                    .rounded(px(8.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .text_xs()
                    .text_color(p.text_muted)
                    .child("支持语法：from: / to: / subject: / in: / tag: / is:unread / is:read / is:starred / has:attachment"),
            )
            .into_any_element()
    } else {
        let has_preview = !preview_query.is_empty();
        let preview_summary = if has_preview {
            describe_smart_query(&preview_query)
        } else {
            "尚未设置条件：请填写上方任意一项，或点击常用模板".to_string()
        };
        v_flex()
            .w_full()
            .gap_3()
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_start()
                    .child(field_block(
                        "发件人包含",
                        Input::new(&tab.from_input)
                            .cleanable(true)
                            .into_any_element(),
                        p,
                    ))
                    .child(field_block(
                        "主题包含",
                        Input::new(&tab.subject_input)
                            .cleanable(true)
                            .into_any_element(),
                        p,
                    )),
            )
            .child(field_block(
                "正文或关键词",
                Input::new(&tab.keyword_input)
                    .cleanable(true)
                    .into_any_element(),
                p,
            ))
            .child(field_block(
                "状态、标签与属性",
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(combo_button(
                        "cb-sf-read",
                        read_filter.label(),
                        READ_FILTER_OPTIONS,
                        read_filter.as_key(),
                        demo_mode,
                        move |val, _, cx| {
                            win_read.update(cx, |w, cx| {
                                if let Some(tab) = w.tabs.smart_folders.as_mut() {
                                    tab.read_filter = ReadFilter::from_key(val);
                                }
                                cx.notify();
                            });
                        },
                    ))
                    .child(combo_button_dynamic(
                        "cb-sf-tag",
                        tag_lbl,
                        tag_opts,
                        tab.tag.clone(),
                        demo_mode,
                        move |val, _, cx| {
                            win_tag.update(cx, |w, cx| {
                                if let Some(tab) = w.tabs.smart_folders.as_mut() {
                                    tab.tag = val;
                                }
                                cx.notify();
                            });
                        },
                    ))
                    .child(star_btn)
                    .child(att_btn)
                    .into_any_element(),
                p,
            ))
            .child(
                v_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_0p5()
                    .rounded(px(8.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if has_preview { p.text } else { p.text_muted })
                            .child(SharedString::from(preview_summary)),
                    )
                    .when(has_preview, |el| {
                        el.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.text_muted)
                                .child(SharedString::from(format!("表达式：{preview_query}"))),
                        )
                    }),
            )
            .into_any_element()
    };

    let condition_section = v_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_2p5()
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_muted)
                        .child(if advanced_mode {
                            "高级筛选表达式"
                        } else {
                            "筛选条件（同时满足）"
                        }),
                )
                .child(mode_switch_btn),
        )
        .child(condition_body)
        .into_any_element();

    let action_section = h_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_2()
        .items_center()
        .justify_between()
        .child(div().when(has_any_draft && !is_editing, |el| {
            el.child(
                Button::new("sf-clear-btn")
                    .ghost()
                    .compact()
                    .disabled(demo_mode)
                    .label("清空表单")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let tab = this.ensure_smart_folders_state(window, cx);
                        tab.reset_editor(window, cx);
                        cx.notify();
                    })),
            )
        }))
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .when(is_editing, |el| {
                    el.child(
                        Button::new("sf-cancel-edit-btn")
                            .ghost()
                            .compact()
                            .disabled(demo_mode)
                            .label("取消编辑")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let tab = this.ensure_smart_folders_state(window, cx);
                                tab.reset_editor(window, cx);
                                cx.notify();
                            })),
                    )
                })
                .child(
                    Button::new("sf-add-btn")
                        .primary()
                        .compact()
                        .disabled(demo_mode)
                        .icon(if is_editing {
                            IconName::Check
                        } else {
                            IconName::Plus
                        })
                        .label(if is_editing {
                            "保存修改"
                        } else {
                            "创建智能文件夹"
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let tab = this.ensure_smart_folders_state(window, cx);
                            let name = tab.name_input.read(cx).value().trim().to_string();
                            let query = if tab.advanced_mode {
                                tab.query_input.read(cx).value().trim().to_string()
                            } else {
                                build_smart_query(&tab.current_builder(cx))
                            };
                            if name.is_empty() {
                                this.push_feedback_toast(
                                    "pref-smart-folders",
                                    false,
                                    "请填写智能文件夹名称",
                                    cx,
                                );
                                return;
                            }
                            if query.is_empty() {
                                this.push_feedback_toast(
                                    "pref-smart-folders",
                                    false,
                                    "请至少设置一项筛选条件",
                                    cx,
                                );
                                return;
                            }
                            let icon = tab.icon.clone();
                            let account_email = tab.account_email.clone();
                            let editing_id = tab.editing_id;
                            let save_err = app_add.update(cx, |app, cx| {
                                app.try_mutate_preferences(cx, |prefs| {
                                    if let Some(edit_id) = editing_id {
                                        if let Some(existing) =
                                            prefs.smart_folders.iter_mut().find(|s| s.id == edit_id)
                                        {
                                            existing.name = name;
                                            existing.icon = icon;
                                            existing.query = query;
                                            existing.account_email = account_email;
                                        }
                                    } else {
                                        let next_id = prefs
                                            .smart_folders
                                            .iter()
                                            .map(|s| s.id)
                                            .max()
                                            .unwrap_or(0)
                                            + 1;
                                        prefs.smart_folders.push(SmartFolderConfig {
                                            id: next_id,
                                            name,
                                            icon,
                                            query,
                                            account_email,
                                        });
                                    }
                                })
                                .err()
                            });
                            let tab = this.ensure_smart_folders_state(window, cx);
                            if let Some(err) = save_err {
                                let prefix = if editing_id.is_some() {
                                    "更新智能文件夹失败"
                                } else {
                                    "创建智能文件夹失败"
                                };
                                this.push_feedback_toast(
                                    "pref-smart-folders",
                                    false,
                                    format!("{prefix}：{err}"),
                                    cx,
                                );
                                return;
                            }
                            let feedback = if editing_id.is_some() {
                                "已更新智能文件夹"
                            } else {
                                "已创建智能文件夹"
                            };
                            tab.reset_editor(window, cx);
                            this.push_feedback_toast("pref-smart-folders", true, feedback, cx);
                            cx.notify();
                        })),
                ),
        )
        .into_any_element();

    let highlighted = is_hit(win, "pref-smart-folders");
    let scroll_anchor = if highlighted && !search_scroll_anchor_consumed() {
        let anchor = ScrollAnchor::for_handle(win.content_scroll.clone());
        arm_search_scroll_anchor(None);
        anchor.scroll_to(window, cx);
        Some(anchor)
    } else {
        None
    };

    let editor_title = if is_editing {
        "编辑智能文件夹"
    } else {
        "新建智能文件夹"
    };

    v_flex()
        .w_full()
        .gap_5()
        .child(
            v_flex()
                .id("pref-smart-folders")
                .w_full()
                .max_w(px(CARD_MAX_WIDTH))
                .gap_5()
                .when(highlighted, |el| {
                    el.rounded(px(12.0))
                        .bg(p.accent.opacity(0.14))
                        .when_some(scroll_anchor, |el, anchor| el.anchor_scroll(Some(anchor)))
                })
                .child(setting_group(
                    "已创建的智能文件夹",
                    Some("点击侧边栏中的智能文件夹即可按条件实时筛选邮件，不会移动原邮件"),
                    CARD_MAX_WIDTH,
                    list_rows,
                    p,
                ))
                .child(
                    div()
                        .id("pref-smart-folders-editor-anchor")
                        .w_full()
                        .anchor_scroll(take_reveal_scroll_anchor("pref-smart-folders-editor"))
                        .child(setting_group(
                            editor_title,
                            Some("点选常用模板或填写任意组合条件，也支持切换高级表达式"),
                            CARD_MAX_WIDTH,
                            vec![
                                preset_section,
                                basic_section,
                                condition_section,
                                action_section,
                            ],
                            p,
                        )),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_smart_query_combines_fields_quotes_spaces_and_handles_empty() {
        assert_eq!(build_smart_query(&SmartQueryBuilder::default()), "");

        let b = SmartQueryBuilder {
            from: "Ann Lee".to_string(),
            subject: "Q4 报表".to_string(),
            keyword: "发票".to_string(),
            tag: "重要 财务".to_string(),
            read_filter: ReadFilter::Unread,
            starred: true,
            has_attachment: true,
        };
        assert_eq!(
            build_smart_query(&b),
            r#"from:"Ann Lee" subject:"Q4 报表" tag:"重要 财务" is:unread is:starred has:attachment 发票"#
        );
    }

    #[test]
    fn decompose_smart_query_roundtrips_visual_conditions_and_detects_advanced_syntax() {
        let raw = r#"from:"Ann Lee" subject:发票 tag:财务 is:read is:starred has:attachment 合同"#;
        let (builder, advanced) = decompose_smart_query(raw);
        assert!(!advanced);
        assert_eq!(builder.from, "ann lee");
        assert_eq!(builder.subject, "发票");
        assert_eq!(builder.tag, "财务");
        assert_eq!(builder.read_filter, ReadFilter::Read);
        assert!(builder.starred);
        assert!(builder.has_attachment);
        assert_eq!(builder.keyword, "合同");

        let (_, advanced_to) = decompose_smart_query("to:finance is:unread");
        assert!(advanced_to);

        let (_, advanced_folder) = decompose_smart_query("in:archive has:attachment");
        assert!(advanced_folder);

        let (_, advanced_multi_from) = decompose_smart_query("from:alice from:bob");
        assert!(advanced_multi_from);
    }

    #[test]
    fn describe_smart_query_formats_human_readable_summary_or_falls_back_to_raw() {
        assert_eq!(
            describe_smart_query("from:billing is:unread has:attachment"),
            "发件人含 billing · 仅未读 · 含附件"
        );
        assert_eq!(
            describe_smart_query("to:finance in:archive"),
            "表达式: to:finance in:archive"
        );
    }
}
