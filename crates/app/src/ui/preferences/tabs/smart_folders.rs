//! 偏好设置 — 智能文件夹页（按需初始化表单状态）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, IntoElement, ParentElement,
    SharedString, Styled, Window,
};
use kitemail_mail_core::config::SmartFolderConfig;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    combo_button, combo_button_dynamic, empty_row, feedback_banner, setting_group, CARD_MAX_WIDTH,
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
            feedback: None,
        }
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
            let id = sf.id;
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
                        Button::new(("sf-del", idx))
                            .ghost()
                            .compact()
                            .disabled(demo_mode)
                            .icon(IconName::Trash)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                app_del.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, |prefs| {
                                        prefs.smart_folders.retain(|x| x.id != id);
                                    });
                                });
                            })),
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
                    .child(
                        Button::new("sf-add-btn")
                            .primary()
                            .compact()
                            .disabled(demo_mode)
                            .icon(IconName::Plus)
                            .label("创建智能文件夹")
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
                                let save_err = app_add.update(cx, |app, cx| {
                                    app.try_mutate_preferences(cx, |prefs| {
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
                                    })
                                    .err()
                                });
                                let tab = this.ensure_smart_folders_state(window, cx);
                                if let Some(err) = save_err {
                                    tab.feedback = Some((
                                        false,
                                        SharedString::from(format!("创建智能文件夹失败：{err}")),
                                    ));
                                    cx.notify();
                                    return;
                                }
                                let name_in = tab.name_input.clone();
                                let query_in = tab.query_input.clone();
                                tab.feedback = Some((true, "已创建智能文件夹".into()));
                                name_in.update(cx, |s, cx| s.set_value("", window, cx));
                                query_in.update(cx, |s, cx| s.set_value("", window, cx));
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element(),
    );

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_banner(tab.feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .child(setting_group(
            "智能文件夹（动态虚拟视图）",
            Some("支持搜索语法如 from:alice is:unread has:attachment"),
            CARD_MAX_WIDTH,
            rows,
            p,
        ))
        .into_any_element()
}
