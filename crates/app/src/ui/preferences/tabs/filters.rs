//! 偏好设置 — 过滤器规则页（按需初始化规则表单状态）。

use std::sync::atomic::{AtomicU32, Ordering};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{h_flex, v_flex, Disableable, Selectable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::config::{FilterField, FilterMatch, FilterRule};
use kitemail_mail_core::MailRequest;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    combo_button, combo_button_dynamic, empty_state_row, inline_confirm_bar, is_hit, labeled_field,
    request_reveal_scroll, setting_group, setting_row, status_badge, take_reveal_scroll_anchor,
    BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;
use crate::ui::toast::ToastKind;

const FILTER_FIELD_OPTIONS: &[(&str, FilterField)] = &[
    ("发件人", FilterField::From),
    ("收件人", FilterField::To),
    ("主题", FilterField::Subject),
    ("正文", FilterField::Body),
];

const FILTER_MATCH_OPTIONS: &[(&str, FilterMatch)] = &[
    ("包含", FilterMatch::Contains),
    ("完全等于", FilterMatch::Equals),
    ("开头为", FilterMatch::StartsWith),
    ("结尾为", FilterMatch::EndsWith),
];

pub(crate) struct FiltersTabState {
    pub(crate) editing_rule_id: Option<u32>,
    pub(crate) confirm_delete_id: Option<u32>,
    pub(crate) name_input: Entity<InputState>,
    pub(crate) value_input: Entity<InputState>,
    pub(crate) folder_input: Entity<InputState>,
    pub(crate) tag_input: Entity<InputState>,
    pub(crate) forward_input: Entity<InputState>,
    pub(crate) field: FilterField,
    pub(crate) matcher: FilterMatch,
    pub(crate) star: bool,
    pub(crate) mark_read: bool,
    pub(crate) archive: bool,
    pub(crate) account_email: String,
}

impl FiltersTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        Self {
            editing_rule_id: None,
            confirm_delete_id: None,
            name_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("规则名称（如：账单归档）")),
            value_input: cx.new(|cx| InputState::new(window, cx).placeholder("匹配关键词或邮箱")),
            folder_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("目标文件夹（如：Archive）")),
            tag_input: cx.new(|cx| InputState::new(window, cx).placeholder("附加标签（可选）")),
            forward_input: cx.new(|cx| InputState::new(window, cx).placeholder("转发邮箱（可选）")),
            field: FilterField::From,
            matcher: FilterMatch::Contains,
            star: false,
            mark_read: false,
            archive: false,
            account_email: String::new(),
        }
    }

    fn clear_form(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        self.editing_rule_id = None;
        self.confirm_delete_id = None;
        self.field = FilterField::From;
        self.matcher = FilterMatch::Contains;
        self.account_email.clear();
        self.archive = false;
        self.star = false;
        self.mark_read = false;
        let name_in = self.name_input.clone();
        let val_in = self.value_input.clone();
        let folder_in = self.folder_input.clone();
        let tag_in = self.tag_input.clone();
        let fwd_in = self.forward_input.clone();
        name_in.update(cx, |s, cx| s.set_value("", window, cx));
        val_in.update(cx, |s, cx| s.set_value("", window, cx));
        folder_in.update(cx, |s, cx| s.set_value("", window, cx));
        tag_in.update(cx, |s, cx| s.set_value("", window, cx));
        fwd_in.update(cx, |s, cx| s.set_value("", window, cx));
    }
}

fn validate_filter_rule_form(
    value: &str,
    move_to_folder: &str,
    archive: bool,
    star: bool,
    mark_read: bool,
    apply_tag: &str,
    forward_to: &str,
) -> Result<(), &'static str> {
    if value.trim().is_empty() {
        return Err("请填写过滤匹配关键词");
    }
    let has_action = !move_to_folder.trim().is_empty()
        || archive
        || star
        || mark_read
        || !apply_tag.trim().is_empty()
        || !forward_to.trim().is_empty();
    if !has_action {
        return Err("请至少选择一个过滤动作（移动、归档、标星、已读、标签或转发）");
    }
    if apply_tag.contains(',') || apply_tag.contains('"') {
        return Err("标签名不能包含逗号（,）或双引号（\"）");
    }
    Ok(())
}

static LAST_ISSUED_FILTER_RULE_ID: AtomicU32 = AtomicU32::new(0);

fn next_monotonic_filter_rule_id(existing: &[FilterRule], now_secs: u32) -> u32 {
    let max_existing = existing.iter().map(|r| r.id).max().unwrap_or(0);
    let mut issued = 0;
    let _ = LAST_ISSUED_FILTER_RULE_ID.try_update(Ordering::SeqCst, Ordering::SeqCst, |prev| {
        let next = prev.max(max_existing).saturating_add(1).max(now_secs);
        issued = next;
        Some(next)
    });
    issued
}

impl SettingsWindow {
    pub(crate) fn ensure_filters_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut FiltersTabState {
        self.tabs
            .filters
            .get_or_insert_with(|| FiltersTabState::new(window, cx))
    }
}

pub(crate) fn render_filters(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_filters_state(window, cx);
    let Some(tab) = win.tabs.filters.as_ref() else {
        return div().into_any_element();
    };
    let (prefs, accounts, mut available_tags, demo_mode) = {
        let app = app_entity.read(cx);
        (
            app.prefs.clone(),
            app.accounts.clone(),
            app.available_tags.clone(),
            app.demo_mode,
        )
    };
    if available_tags.is_empty() {
        if let Some(tags_tab) = win.tabs.tags.as_ref() {
            available_tags = tags_tab.cached_tags.clone();
        }
    }

    let mut list_rows: Vec<AnyElement> = Vec::new();
    if prefs.filter_rules.is_empty() {
        list_rows.push(empty_state_row(
            IconName::ListFilter,
            "尚未创建自动化过滤规则",
            Some("可在下方表单新建规则，自动分类、标记或归档邮件"),
            p,
        ));
    } else {
        let hover_bg = p.surface.opacity(0.65);
        for (idx, rule) in prefs.filter_rules.iter().enumerate() {
            let app_tog = app_entity.clone();
            let app_del = app_entity.clone();
            let id = rule.id;
            let is_row_editing = tab.editing_rule_id == Some(id);
            let confirming_delete = tab.confirm_delete_id == Some(id);
            let reveal_id = format!("flt-del-confirm-{id}");
            let field_str = FILTER_FIELD_OPTIONS
                .iter()
                .find(|(_, f)| *f == rule.field)
                .map(|(l, _)| *l)
                .unwrap_or("发件人");
            let match_str = FILTER_MATCH_OPTIONS
                .iter()
                .find(|(_, m)| *m == rule.matcher)
                .map(|(l, _)| *l)
                .unwrap_or("包含");
            let mut actions = Vec::new();
            if !rule.move_to_folder.is_empty() {
                actions.push(format!("移动到 {}", rule.move_to_folder));
            }
            if rule.archive {
                actions.push("归档".to_string());
            }
            if rule.star {
                actions.push("标星".to_string());
            }
            if rule.mark_read {
                actions.push("标为已读".to_string());
            }
            if !rule.apply_tag.is_empty() {
                actions.push(format!("打标签 {}", rule.apply_tag));
            }
            if !rule.forward_to.is_empty() {
                actions.push(format!("转发 {}", rule.forward_to));
            }
            let scope_label = if rule.account_email.trim().is_empty() {
                "全部账号"
            } else {
                rule.account_email.trim()
            };
            let display_name = if rule.name.trim().is_empty() {
                format!("规则 #{}", idx + 1)
            } else {
                rule.name.clone()
            };
            let cond_text = format!("{scope_label} · {field_str} {match_str} “{}”", rule.value);
            let action_text = if actions.is_empty() {
                "无动作".to_string()
            } else {
                actions.join("、")
            };
            let edit_rule = rule.clone();
            let confirm_name = display_name.clone();
            let title_color = if rule.enabled { p.text } else { p.text_muted };
            let detail_color = if rule.enabled {
                p.text_muted
            } else {
                p.text_muted.opacity(0.75)
            };

            let row_main = h_flex()
                .id(("flt-row", idx))
                .w_full()
                .min_h(px(58.0))
                .px_4()
                .py_2p5()
                .gap_3()
                .items_center()
                .justify_between()
                .when(is_row_editing, |el| el.bg(p.accent.opacity(0.10)))
                .when(!is_row_editing && !demo_mode, |el| {
                    el.hover(move |s| s.bg(hover_bg))
                })
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .when(!rule.enabled, |el| el.opacity(0.78))
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(title_color)
                                        .truncate()
                                        .child(SharedString::from(display_name)),
                                )
                                .when(!rule.enabled, |el| {
                                    el.child(status_badge("已停用", BadgeTone::Muted, p))
                                })
                                .when(is_row_editing, |el| {
                                    el.child(status_badge("编辑中", BadgeTone::Accent, p))
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(detail_color)
                                .truncate()
                                .child(SharedString::from(format!("条件：{cond_text}"))),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(detail_color)
                                .truncate()
                                .child(SharedString::from(format!("动作：{action_text}"))),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .flex_shrink_0()
                        .items_center()
                        .child(
                            Switch::new(("flt-sw", idx))
                                .checked(rule.enabled)
                                .disabled(demo_mode)
                                .on_click(cx.listener(move |_, checked, _, cx| {
                                    let checked = *checked;
                                    app_tog.update(cx, |app, cx| {
                                        app.mutate_preferences(cx, |prefs| {
                                            if let Some(r) =
                                                prefs.filter_rules.iter_mut().find(|x| x.id == id)
                                            {
                                                r.enabled = checked;
                                            }
                                        });
                                    });
                                })),
                        )
                        .child(
                            Button::new(("flt-edit", idx))
                                .ghost()
                                .compact()
                                .disabled(demo_mode)
                                .icon(IconName::Pencil)
                                .tooltip("编辑规则")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let tab = this.ensure_filters_state(window, cx);
                                    tab.editing_rule_id = Some(edit_rule.id);
                                    tab.confirm_delete_id = None;
                                    request_reveal_scroll("pref-filters-form");
                                    tab.account_email = edit_rule.account_email.clone();
                                    tab.field = edit_rule.field;
                                    tab.matcher = edit_rule.matcher;
                                    tab.archive = edit_rule.archive;
                                    tab.star = edit_rule.star;
                                    tab.mark_read = edit_rule.mark_read;
                                    let name_in = tab.name_input.clone();
                                    let val_in = tab.value_input.clone();
                                    let folder_in = tab.folder_input.clone();
                                    let tag_in = tab.tag_input.clone();
                                    let fwd_in = tab.forward_input.clone();
                                    let r = edit_rule.clone();
                                    name_in.update(cx, |s, cx| s.set_value(r.name, window, cx));
                                    val_in.update(cx, |s, cx| s.set_value(r.value, window, cx));
                                    folder_in.update(cx, |s, cx| {
                                        s.set_value(r.move_to_folder, window, cx)
                                    });
                                    tag_in.update(cx, |s, cx| s.set_value(r.apply_tag, window, cx));
                                    fwd_in
                                        .update(cx, |s, cx| s.set_value(r.forward_to, window, cx));
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(("flt-del", idx))
                                .ghost()
                                .compact()
                                .disabled(demo_mode)
                                .icon(IconName::Trash)
                                .tooltip("删除规则")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let tab = this.ensure_filters_state(window, cx);
                                    tab.confirm_delete_id = Some(id);
                                    request_reveal_scroll(format!("flt-del-confirm-{id}"));
                                    cx.notify();
                                })),
                        ),
                );

            list_rows.push(
                v_flex()
                    .w_full()
                    .child(row_main)
                    .when(confirming_delete, |el| {
                        let win_cancel = cx.entity();
                        let win_confirm = cx.entity();
                        let app_del_confirm = app_del.clone();
                        el.child(
                            div()
                                .id(("flt-del-confirm-anchor", id))
                                .px_4()
                                .pb_2p5()
                                .anchor_scroll(take_reveal_scroll_anchor(&reveal_id))
                                .child(inline_confirm_bar(
                                    "flt-del-confirm",
                                    format!("确认删除规则「{confirm_name}」？"),
                                    "确认删除",
                                    move |window, cx| {
                                        win_cancel.update(cx, |this, cx| {
                                            let tab = this.ensure_filters_state(window, cx);
                                            tab.confirm_delete_id = None;
                                            cx.notify();
                                        });
                                    },
                                    move |window, cx| {
                                        win_confirm.update(cx, |this, cx| {
                                            app_del_confirm.update(cx, |app, cx| {
                                                app.mutate_preferences(cx, |prefs| {
                                                    prefs.filter_rules.retain(|x| x.id != id);
                                                });
                                            });
                                            if let Some(tab) = this.tabs.filters.as_mut() {
                                                tab.confirm_delete_id = None;
                                                if tab.editing_rule_id == Some(id) {
                                                    tab.clear_form(window, cx);
                                                }
                                            }
                                            this.push_feedback_toast(
                                                "pref-filters",
                                                true,
                                                "已删除过滤器规则",
                                                cx,
                                            );
                                            cx.notify();
                                        });
                                    },
                                    p,
                                )),
                        )
                    })
                    .into_any_element(),
            );
        }
    }

    let field_lbl = FILTER_FIELD_OPTIONS
        .iter()
        .find(|(_, f)| *f == tab.field)
        .map(|(l, _)| *l)
        .unwrap_or("发件人");
    let match_lbl = FILTER_MATCH_OPTIONS
        .iter()
        .find(|(_, m)| *m == tab.matcher)
        .map(|(l, _)| *l)
        .unwrap_or("包含");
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

    let win_f = cx.entity();
    let win_m = cx.entity();
    let win_a = cx.entity();
    let app_add = app_entity.clone();
    let app_run = app_entity.clone();

    let tag_input_for_pick = tab.tag_input.clone();
    let tag_names: Vec<String> = available_tags.iter().map(|t| t.name.clone()).collect();
    let has_tag_choices = !tag_names.is_empty();
    let tag_picker_control = h_flex()
        .w_full()
        .min_w_0()
        .gap_1p5()
        .items_center()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(&tab.tag_input).cleanable(true)),
        )
        .child(
            Button::new("cb-flt-tag-pick")
                .outline()
                .compact()
                .disabled(demo_mode || !has_tag_choices)
                .icon(IconName::ChevronDown)
                .tooltip(if has_tag_choices {
                    "从已有标签快捷选择"
                } else {
                    "暂无已有标签，可直接输入标签名"
                })
                .dropdown_menu(move |mut menu, _, _| {
                    for tag_name in &tag_names {
                        let val = tag_name.clone();
                        let input = tag_input_for_pick.clone();
                        menu = menu.item(PopupMenuItem::new(tag_name.clone()).on_click(
                            move |_, window, cx| {
                                input.update(cx, |s, cx| s.set_value(val.clone(), window, cx));
                            },
                        ));
                    }
                    menu
                }),
        )
        .into_any_element();

    let is_editing = tab.editing_rule_id.is_some();
    let form_row = v_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_3()
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .items_start()
                .child(labeled_field(
                    "规则名称",
                    None,
                    Input::new(&tab.name_input)
                        .cleanable(true)
                        .into_any_element(),
                    p,
                ))
                .child(labeled_field(
                    "适用账号",
                    None,
                    combo_button_dynamic(
                        "cb-flt-account",
                        acc_lbl,
                        acc_opts,
                        tab.account_email.clone(),
                        demo_mode,
                        move |val, _, cx| {
                            win_a.update(cx, |w, cx| {
                                if let Some(tab) = w.tabs.filters.as_mut() {
                                    tab.account_email = val;
                                }
                                cx.notify();
                            });
                        },
                    ),
                    p,
                )),
        )
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .items_start()
                .child(labeled_field(
                    "匹配条件",
                    None,
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .items_center()
                        .child(combo_button(
                            "cb-flt-field",
                            field_lbl,
                            FILTER_FIELD_OPTIONS,
                            tab.field,
                            demo_mode,
                            move |val, _, cx| {
                                win_f.update(cx, |w, cx| {
                                    if let Some(tab) = w.tabs.filters.as_mut() {
                                        tab.field = val;
                                    }
                                    cx.notify();
                                });
                            },
                        ))
                        .child(combo_button(
                            "cb-flt-match",
                            match_lbl,
                            FILTER_MATCH_OPTIONS,
                            tab.matcher,
                            demo_mode,
                            move |val, _, cx| {
                                win_m.update(cx, |w, cx| {
                                    if let Some(tab) = w.tabs.filters.as_mut() {
                                        tab.matcher = val;
                                    }
                                    cx.notify();
                                });
                            },
                        ))
                        .into_any_element(),
                    p,
                ))
                .child(labeled_field(
                    "匹配关键词",
                    None,
                    Input::new(&tab.value_input)
                        .cleanable(true)
                        .into_any_element(),
                    p,
                )),
        )
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .items_start()
                .child(labeled_field(
                    "移动到文件夹（可选）",
                    None,
                    Input::new(&tab.folder_input)
                        .cleanable(true)
                        .into_any_element(),
                    p,
                ))
                .child(labeled_field(
                    "附加标签（可选）",
                    None,
                    tag_picker_control,
                    p,
                )),
        )
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .items_start()
                .child(labeled_field(
                    "自动转发至（可选）",
                    None,
                    Input::new(&tab.forward_input)
                        .cleanable(true)
                        .into_any_element(),
                    p,
                ))
                .child(labeled_field(
                    "快捷动作",
                    None,
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .flex_wrap()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Button::new("flt-opt-archive")
                                .outline()
                                .compact()
                                .disabled(demo_mode)
                                .selected(tab.archive)
                                .label("归档")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let tab = this.ensure_filters_state(window, cx);
                                    tab.archive = !tab.archive;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("flt-opt-star")
                                .outline()
                                .compact()
                                .disabled(demo_mode)
                                .selected(tab.star)
                                .label("标星")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let tab = this.ensure_filters_state(window, cx);
                                    tab.star = !tab.star;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("flt-opt-read")
                                .outline()
                                .compact()
                                .disabled(demo_mode)
                                .selected(tab.mark_read)
                                .label("标为已读")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let tab = this.ensure_filters_state(window, cx);
                                    tab.mark_read = !tab.mark_read;
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                    p,
                )),
        )
        .child(
            h_flex()
                .w_full()
                .flex_wrap()
                .justify_end()
                .items_center()
                .gap_2()
                .when(is_editing, |el| {
                    el.child(
                        Button::new("flt-cancel-edit")
                            .outline()
                            .compact()
                            .disabled(demo_mode)
                            .label("取消")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let tab = this.ensure_filters_state(window, cx);
                                tab.clear_form(window, cx);
                                cx.notify();
                            })),
                    )
                })
                .child(
                    Button::new("flt-add-btn")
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
                            "添加规则"
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let tab = this.ensure_filters_state(window, cx);
                            let value = tab.value_input.read(cx).value().trim().to_string();
                            let name = tab.name_input.read(cx).value().trim().to_string();
                            let move_to_folder =
                                tab.folder_input.read(cx).value().trim().to_string();
                            let apply_tag = tab.tag_input.read(cx).value().trim().to_string();
                            let forward_to = tab.forward_input.read(cx).value().trim().to_string();
                            if let Err(msg) = validate_filter_rule_form(
                                &value,
                                &move_to_folder,
                                tab.archive,
                                tab.star,
                                tab.mark_read,
                                &apply_tag,
                                &forward_to,
                            ) {
                                this.push_feedback_toast("pref-filters", false, msg, cx);
                                return;
                            }
                            let editing_id = tab.editing_rule_id;
                            let rule = FilterRule {
                                id: editing_id.unwrap_or(0),
                                name,
                                account_email: tab.account_email.clone(),
                                enabled: true,
                                match_all: true,
                                field: tab.field,
                                matcher: tab.matcher,
                                value,
                                move_to_folder,
                                archive: tab.archive,
                                star: tab.star,
                                mark_read: tab.mark_read,
                                apply_tag,
                                forward_to,
                            };
                            let now_secs = chrono::Utc::now().timestamp().max(1) as u32;
                            let save_err = app_add.update(cx, |app, cx| {
                                app.try_mutate_preferences(cx, |prefs| {
                                    if let Some(target_id) = editing_id {
                                        if let Some(existing) = prefs
                                            .filter_rules
                                            .iter_mut()
                                            .find(|r| r.id == target_id)
                                        {
                                            let mut updated = rule;
                                            updated.id = target_id;
                                            updated.enabled = existing.enabled;
                                            *existing = updated;
                                            return;
                                        }
                                    }
                                    let next_id = next_monotonic_filter_rule_id(
                                        &prefs.filter_rules,
                                        now_secs,
                                    );
                                    let mut r = rule;
                                    r.id = next_id;
                                    prefs.filter_rules.push(r);
                                })
                                .err()
                            });
                            let tab = this.ensure_filters_state(window, cx);
                            if let Some(err) = save_err {
                                this.push_feedback_toast(
                                    "pref-filters",
                                    false,
                                    format!("保存过滤器规则失败：{err}"),
                                    cx,
                                );
                                return;
                            }
                            tab.clear_form(window, cx);
                            this.push_feedback_toast(
                                "pref-filters",
                                true,
                                if editing_id.is_some() {
                                    "已保存过滤器规则"
                                } else {
                                    "已添加过滤器规则"
                                },
                                cx,
                            );
                            cx.notify();
                        })),
                ),
        )
        .into_any_element();

    let run_row = setting_row(
        "pref-filters-manage",
        "在现有邮件上运行过滤器",
        Some("仅处理已开启的规则，完成后回报扫描与命中结果"),
        Button::new("flt-run-now")
            .outline()
            .compact()
            .disabled(demo_mode || prefs.filter_rules.is_empty())
            .icon(IconName::Play)
            .label("立即运行")
            .on_click(cx.listener(move |this, _, _window, cx| {
                let mut sent = false;
                app_run.update(cx, |app, _cx| {
                    if let Some(ref w) = app.worker {
                        w.send(MailRequest::RunFilterRules {
                            folder_ids: Vec::new(),
                        });
                        sent = true;
                    }
                });
                this.push_toast(
                    "filter-run-report",
                    if sent {
                        ToastKind::Info
                    } else {
                        ToastKind::Error
                    },
                    if sent {
                        "已在后台开始运行过滤规则…"
                    } else {
                        "邮件后台尚未就绪，请稍后再试"
                    },
                    cx,
                );
                cx.notify();
            }))
            .into_any_element(),
        demo_mode,
        is_hit(win, "pref-filters-manage"),
        p,
    );

    let app_confirm = app_entity.clone();
    let forward_row = setting_row(
        "pref-filters-forward-confirm",
        "允许按规则自动转发",
        Some("开启后新收邮件命中转发规则时将自动投递（同一邮件同一目标仅一次）"),
        Switch::new("flt-forward-confirm")
            .checked(prefs.filter_forward_delivery_confirmed)
            .disabled(demo_mode)
            .on_click(cx.listener(move |_this, checked, _, cx| {
                let checked = *checked;
                app_confirm.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |prefs| {
                        prefs.filter_forward_delivery_confirmed = checked;
                    });
                    cx.notify();
                });
                cx.notify();
            }))
            .into_any_element(),
        demo_mode,
        is_hit(win, "pref-filters-forward-confirm"),
        p,
    );

    v_flex()
        .w_full()
        .gap_5()
        .child(setting_group(
            "自动化规则列表",
            None,
            CARD_MAX_WIDTH,
            list_rows,
            p,
        ))
        .child(
            div()
                .id("pref-filters-form-anchor")
                .w_full()
                .anchor_scroll(take_reveal_scroll_anchor("pref-filters-form"))
                .child(setting_group(
                    if is_editing {
                        "编辑规则"
                    } else {
                        "新建规则"
                    },
                    None,
                    CARD_MAX_WIDTH,
                    vec![form_row],
                    p,
                )),
        )
        .child(setting_group(
            "立即运行与自动转发",
            None,
            CARD_MAX_WIDTH,
            vec![run_row, forward_row],
            p,
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_filter_rule_form_requires_action_and_rejects_bad_tag_chars() {
        assert!(validate_filter_rule_form("", "", true, false, false, "", "").is_err());
        assert!(validate_filter_rule_form("billing", "", false, false, false, "", "").is_err());
        assert!(validate_filter_rule_form("billing", "", false, false, false, "a,b", "").is_err());
        assert!(validate_filter_rule_form("billing", "", false, false, false, "a\"b", "").is_err());
        assert!(validate_filter_rule_form("billing", "", false, true, false, "账单", "").is_ok());
    }

    #[test]
    fn next_monotonic_filter_rule_id_never_reuses_deleted_tail_id() {
        let r1 = FilterRule {
            id: 10,
            ..Default::default()
        };
        let id_a = next_monotonic_filter_rule_id(&[r1], 100);
        assert!(id_a >= 100);
        let id_b = next_monotonic_filter_rule_id(&[], 100);
        assert!(id_b > id_a);
    }
}
