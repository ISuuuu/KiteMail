//! 偏好设置 — 过滤器规则页（按需初始化规则表单状态）。

use std::sync::atomic::{AtomicU32, Ordering};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{h_flex, v_flex, Disableable, Selectable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, IntoElement, ParentElement,
    SharedString, Styled, Window,
};
use kitemail_mail_core::config::{FilterField, FilterMatch, FilterRule};
use kitemail_mail_core::MailRequest;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    combo_button, combo_button_dynamic, empty_row, feedback_banner, setting_group, setting_row,
    CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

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
    pub(crate) feedback: Option<(bool, SharedString)>,
}

impl FiltersTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        Self {
            editing_rule_id: None,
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
            feedback: None,
        }
    }

    fn clear_form(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        self.editing_rule_id = None;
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

    pub(crate) fn set_filter_feedback(
        &mut self,
        ok: bool,
        message: SharedString,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.filters.as_mut() {
            tab.feedback = Some((ok, message));
            cx.notify();
        }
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
    let (prefs, accounts, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.accounts.clone(), app.demo_mode)
    };

    let mut rows: Vec<AnyElement> = Vec::new();
    if prefs.filter_rules.is_empty() {
        rows.push(empty_row("尚未创建自动化过滤规则。", p));
    } else {
        for (idx, rule) in prefs.filter_rules.iter().enumerate() {
            let app_tog = app_entity.clone();
            let app_del = app_entity.clone();
            let id = rule.id;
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
            let sub = format!(
                "{scope_label} · {field_str} {match_str} “{}” → {}",
                rule.value,
                if actions.is_empty() {
                    "无动作".to_string()
                } else {
                    actions.join("、")
                }
            );
            let edit_rule = rule.clone();
            rows.push(
                h_flex()
                    .w_full()
                    .min_h(px(54.0))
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
                                    .child(SharedString::from(if rule.name.trim().is_empty() {
                                        format!("规则 #{}", rule.id)
                                    } else {
                                        rule.name.clone()
                                    })),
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
                                                if let Some(r) = prefs
                                                    .filter_rules
                                                    .iter_mut()
                                                    .find(|x| x.id == id)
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
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let tab = this.ensure_filters_state(window, cx);
                                        tab.editing_rule_id = Some(edit_rule.id);
                                        tab.account_email = edit_rule.account_email.clone();
                                        tab.field = edit_rule.field;
                                        tab.matcher = edit_rule.matcher;
                                        tab.archive = edit_rule.archive;
                                        tab.star = edit_rule.star;
                                        tab.mark_read = edit_rule.mark_read;
                                        tab.feedback = None;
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
                                        tag_in.update(cx, |s, cx| {
                                            s.set_value(r.apply_tag, window, cx)
                                        });
                                        fwd_in.update(cx, |s, cx| {
                                            s.set_value(r.forward_to, window, cx)
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(("flt-del", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode)
                                    .icon(IconName::Trash)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        app_del.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |prefs| {
                                                prefs.filter_rules.retain(|x| x.id != id);
                                            });
                                        });
                                        if let Some(tab) = this.tabs.filters.as_mut() {
                                            if tab.editing_rule_id == Some(id) {
                                                tab.clear_form(window, cx);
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
                    .child(combo_button_dynamic(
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
                    )),
            )
            .child(
                h_flex()
                    .w_full()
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
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.value_input).cleanable(true)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.folder_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.tag_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.forward_input).cleanable(true)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Button::new("flt-opt-archive")
                                    .outline()
                                    .compact()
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
                                    .selected(tab.mark_read)
                                    .label("标为已读")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let tab = this.ensure_filters_state(window, cx);
                                        tab.mark_read = !tab.mark_read;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .when(tab.editing_rule_id.is_some(), |el| {
                                el.child(
                                    Button::new("flt-cancel-edit")
                                        .ghost()
                                        .compact()
                                        .label("取消编辑")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let tab = this.ensure_filters_state(window, cx);
                                            tab.clear_form(window, cx);
                                            tab.feedback = None;
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Button::new("flt-add-btn")
                                    .primary()
                                    .compact()
                                    .disabled(demo_mode)
                                    .icon(if tab.editing_rule_id.is_some() {
                                        IconName::Check
                                    } else {
                                        IconName::Plus
                                    })
                                    .label(if tab.editing_rule_id.is_some() {
                                        "保存修改"
                                    } else {
                                        "添加规则"
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let tab = this.ensure_filters_state(window, cx);
                                        let value =
                                            tab.value_input.read(cx).value().trim().to_string();
                                        let name =
                                            tab.name_input.read(cx).value().trim().to_string();
                                        let move_to_folder =
                                            tab.folder_input.read(cx).value().trim().to_string();
                                        let apply_tag =
                                            tab.tag_input.read(cx).value().trim().to_string();
                                        let forward_to =
                                            tab.forward_input.read(cx).value().trim().to_string();
                                        if let Err(msg) = validate_filter_rule_form(
                                            &value,
                                            &move_to_folder,
                                            tab.archive,
                                            tab.star,
                                            tab.mark_read,
                                            &apply_tag,
                                            &forward_to,
                                        ) {
                                            tab.feedback = Some((false, SharedString::from(msg)));
                                            cx.notify();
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
                                            tab.feedback = Some((
                                                false,
                                                SharedString::from(format!(
                                                    "保存过滤器规则失败：{err}"
                                                )),
                                            ));
                                            cx.notify();
                                            return;
                                        }
                                        tab.clear_form(window, cx);
                                        tab.feedback = Some((
                                            true,
                                            SharedString::from(if editing_id.is_some() {
                                                "已保存过滤器规则"
                                            } else {
                                                "已添加过滤器规则"
                                            }),
                                        ));
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .into_any_element(),
    );

    let run_group = setting_group(
        "立即运行",
        Some("对现有邮件执行打标签 / 标为已读 / 标星 / 移动或归档（自动转发仅针对确认后的新收邮件），完成后回报扫描、命中与失败数"),
        CARD_MAX_WIDTH,
        vec![setting_row(
            "pref-filters-manage",
            "在现有邮件上运行过滤器",
            Some("仅处理已开启的规则；正文条件需要正文已缓存，缺正文的邮件留待下次"),
            Button::new("flt-run-now")
                .outline()
                .compact()
                .disabled(demo_mode || prefs.filter_rules.is_empty())
                .icon(IconName::Play)
                .label("立即在现有邮件上运行")
                .on_click(cx.listener(move |this, _, window, cx| {
                    let mut sent = false;
                    app_run.update(cx, |app, _cx| {
                        if let Some(ref w) = app.worker {
                            w.send(MailRequest::RunFilterRules {
                                folder_ids: Vec::new(),
                            });
                            sent = true;
                        }
                    });
                    this.ensure_filters_state(window, cx).feedback = Some(if sent {
                        (true, SharedString::from("已在后台开始运行过滤规则…"))
                    } else {
                        (false, SharedString::from("邮件后台尚未就绪，请稍后再试"))
                    });
                    cx.notify();
                }))
                .into_any_element(),
            demo_mode,
            win.highlighted_row_id == Some("pref-filters-manage"),
            p,
        )],
        p,
    );

    let app_confirm = app_entity.clone();
    let forward_group = setting_group(
        "自动转发",
        Some("控制带转发目标的启用规则是否真实发信；关闭后仅记录「本应转发」的邮件，可随时重新开启或撤销"),
        CARD_MAX_WIDTH,
        vec![setting_row(
            "pref-filters-forward-confirm",
            "允许按规则自动转发",
            Some("开启后新到达的匹配邮件会通过发件箱投递到转发目标；同一封邮件同一目标只转发一次"),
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
            win.highlighted_row_id == Some("pref-filters-forward-confirm"),
            p,
        )],
        p,
    );
    let groups = vec![run_group, forward_group];

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_banner(tab.feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .children(groups)
        .child(setting_group(
            "自动化规则列表",
            None,
            CARD_MAX_WIDTH,
            rows,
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
