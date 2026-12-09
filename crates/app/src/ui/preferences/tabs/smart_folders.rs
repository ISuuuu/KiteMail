//! 偏好设置 — 智能文件夹页（按需初始化表单状态）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, ScrollAnchor, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::config::SmartFolderConfig;

use crate::app::{smart_folder_icon, HylkiApp};
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    arm_search_scroll_anchor, combo_button, combo_button_dynamic, empty_row, feedback_banner,
    is_hit, search_scroll_anchor_consumed, setting_group, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const SMART_ICON_OPTIONS: &[(&str, &str)] = &[
    ("智能搜索", "folder-search"),
    ("星标重要", "star"),
    ("收件箱", "inbox"),
    ("标签", "tag"),
    ("筛选", "filter"),
];

pub(crate) struct SmartFoldersTabState {
    pub(crate) name_input: Entity<InputState>,
    pub(crate) query_input: Entity<InputState>,
    pub(crate) icon: String,
    pub(crate) account_email: String,
    pub(crate) editing_id: Option<u32>,
    pub(crate) feedback: Option<(bool, SharedString)>,
}

impl SmartFoldersTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        Self {
            name_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("智能文件夹名称（如：未读账单）")
            }),
            query_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("搜索表达式（如：from:billing is:unread）")
            }),
            icon: "folder-search".to_string(),
            account_email: String::new(),
            editing_id: None,
            feedback: None,
        }
    }

    fn reset_editor(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        self.editing_id = None;
        self.icon = "folder-search".to_string();
        self.account_email.clear();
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
    let (prefs, accounts, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.accounts.clone(), app.demo_mode)
    };

    let mut rows: Vec<AnyElement> = Vec::new();
    if prefs.smart_folders.is_empty() {
        rows.push(empty_row("尚未创建智能文件夹。", p));
    } else {
        for (idx, sf) in prefs.smart_folders.iter().enumerate() {
            let app_del = app_entity.clone();
            let sf_clone = sf.clone();
            let id = sf.id;
            let preview_icon = smart_folder_icon(&sf.icon);
            let scope = if sf.account_email.is_empty() {
                "全部账号".to_string()
            } else {
                sf.account_email.clone()
            };
            let sub = format!("{scope} · 查询: {}", sf.query);
            rows.push(
                h_flex()
                    .w_full()
                    .min_h(px(52.0))
                    .px_4()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        Icon::new(preview_icon)
                            .with_size(px(16.0))
                            .text_color(p.text_muted),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text)
                                    .truncate()
                                    .child(SharedString::from(sf.name.clone())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .truncate()
                                    .child(SharedString::from(sub)),
                            ),
                    )
                    .child(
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
                                        tab.icon = sf_clone.icon.clone();
                                        tab.account_email = sf_clone.account_email.clone();
                                        tab.feedback = None;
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
                                            if tab.editing_id == Some(id) {
                                                tab.reset_editor(window, cx);
                                            }
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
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

    let is_editing = tab.editing_id.is_some();
    let win_icon = cx.entity();
    let win_acc = cx.entity();
    let app_add = app_entity.clone();
    rows.push(
        v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.name_input).cleanable(true)),
                    )
                    .child(combo_button(
                        "cb-sf-icon",
                        icon_lbl,
                        SMART_ICON_OPTIONS,
                        icon_cur,
                        demo_mode,
                        move |val, _, cx| {
                            win_icon.update(cx, |w, cx| {
                                if let Some(tab) = w.tabs.smart_folders.as_mut() {
                                    tab.icon = val.to_string();
                                }
                                cx.notify();
                            });
                        },
                    ))
                    .child(combo_button_dynamic(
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
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.query_input).cleanable(true)),
                    )
                    .when(is_editing, |el| {
                        el.child(
                            Button::new("sf-cancel-edit-btn")
                                .ghost()
                                .compact()
                                .disabled(demo_mode)
                                .label("取消")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let tab = this.ensure_smart_folders_state(window, cx);
                                    tab.feedback = None;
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
                                let query = tab.query_input.read(cx).value().trim().to_string();
                                if name.is_empty() || query.is_empty() {
                                    tab.feedback = Some((false, "请填写名称与搜索表达式".into()));
                                    cx.notify();
                                    return;
                                }
                                let icon = tab.icon.clone();
                                let account_email = tab.account_email.clone();
                                let editing_id = tab.editing_id;
                                let save_err = app_add.update(cx, |app, cx| {
                                    app.try_mutate_preferences(cx, |prefs| {
                                        if let Some(edit_id) = editing_id {
                                            if let Some(existing) = prefs
                                                .smart_folders
                                                .iter_mut()
                                                .find(|s| s.id == edit_id)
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
                                    tab.feedback = Some((
                                        false,
                                        SharedString::from(format!("{prefix}：{err}")),
                                    ));
                                    cx.notify();
                                    return;
                                }
                                tab.feedback = Some((
                                    true,
                                    if editing_id.is_some() {
                                        "已更新智能文件夹".into()
                                    } else {
                                        "已创建智能文件夹".into()
                                    },
                                ));
                                tab.reset_editor(window, cx);
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element(),
    );

    let feedback_el = feedback_banner(tab.feedback.as_ref(), p);
    let highlighted = is_hit(win, "pref-smart-folders");
    let scroll_anchor = if highlighted && !search_scroll_anchor_consumed() {
        let anchor = ScrollAnchor::for_handle(win.content_scroll.clone());
        arm_search_scroll_anchor(None);
        anchor.scroll_to(window, cx);
        Some(anchor)
    } else {
        None
    };

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_el, |el, b| el.child(b))
        .child(
            v_flex()
                .id("pref-smart-folders")
                .w_full()
                .max_w(px(CARD_MAX_WIDTH))
                .when(highlighted, |el| {
                    el.rounded(px(12.0))
                        .bg(p.accent.opacity(0.14))
                        .p_2()
                        .when_some(scroll_anchor, |el, anchor| el.anchor_scroll(Some(anchor)))
                })
                .child(setting_group(
                    "智能文件夹（动态虚拟视图）",
                    Some("支持搜索语法如 from:alice is:unread has:attachment"),
                    CARD_MAX_WIDTH,
                    rows,
                    p,
                )),
        )
        .into_any_element()
}
