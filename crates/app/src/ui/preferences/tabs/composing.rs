//! 偏好设置 — 写信页（按需初始化回复头与附件提醒关键词输入状态）。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex, Disableable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, App, AppContext, Context, Entity, Focusable, FontWeight,
    InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Window,
};
use kitemail_mail_core::config::{AppPreferences, DEFAULT_ATTACHMENT_KEYWORDS};
use kitemail_mail_core::format_reply_header;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, combo_button_dynamic, is_hit, lookup_label, segmented_control,
    setting_group, setting_row, status_badge, take_search_scroll_anchor, BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const UNDO_SEND_OPTIONS: &[(&str, u32)] = &[
    ("关闭（立即发送）", 0),
    ("3 秒", 3),
    ("5 秒（推荐）", 5),
    ("10 秒", 10),
    ("20 秒", 20),
    ("30 秒", 30),
];

const SIGNATURE_POSITION_OPTIONS: &[(&str, Option<gpui_kit::assets::IconName>, bool)] = &[
    ("在引用内容上方", None, true),
    ("在引用内容下方", None, false),
];

const REPLY_HEADER_PLACEHOLDERS: &[(&str, &str)] = &[
    ("{name}", "插入发件人姓名 {name}"),
    ("{address}", "插入发件人邮箱 {address}"),
    ("{date}", "插入原邮件日期 {date}"),
    ("{time}", "插入原邮件时间 {time}"),
    ("{subject}", "插入原邮件主题 {subject}"),
];

pub(crate) struct ComposingTabState {
    pub(crate) reply_header_input: Entity<InputState>,
    pub(crate) attachment_keywords_input: Entity<InputState>,
}

impl ComposingTabState {
    pub(crate) fn new(
        prefs: &AppPreferences,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        let reply_header_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("留空用默认中文格式，支持 {name} {address} {date} {time} {subject}")
                .default_value(prefs.reply_header_template.clone())
        });
        let attachment_keywords_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("留空即关闭附件遗漏提醒；多个关键词用逗号分隔")
                .default_value(prefs.attachment_reminder_keywords.clone())
        });
        cx.subscribe(
            &reply_header_input,
            |this, _, event: &InputEvent, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let app = this.app.clone();
                    this.apply_reply_header_input(&app, cx);
                }
                InputEvent::Change => {
                    cx.notify();
                }
                _ => {}
            },
        )
        .detach();
        cx.subscribe(
            &attachment_keywords_input,
            |this, _, event: &InputEvent, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let app = this.app.clone();
                    this.apply_attachment_keywords_input(&app, cx);
                }
                InputEvent::Change => {
                    cx.notify();
                }
                _ => {}
            },
        )
        .detach();
        Self {
            reply_header_input,
            attachment_keywords_input,
        }
    }

    pub(crate) fn dirty_flags(&self, prefs: &AppPreferences, cx: &App) -> (bool, bool) {
        composing_dirty_flags(
            &self.reply_header_input.read(cx).value(),
            &prefs.reply_header_template,
            &self.attachment_keywords_input.read(cx).value(),
            &prefs.attachment_reminder_keywords,
        )
    }

    pub(crate) fn is_dirty(&self, prefs: &AppPreferences, cx: &App) -> bool {
        let (reply_dirty, kw_dirty) = self.dirty_flags(prefs, cx);
        reply_dirty || kw_dirty
    }
}

pub(crate) fn composing_dirty_flags(
    reply_val: &str,
    reply_saved: &str,
    kw_val: &str,
    kw_saved: &str,
) -> (bool, bool) {
    (
        reply_val.trim() != reply_saved.trim(),
        kw_val.trim() != kw_saved.trim(),
    )
}

#[cfg(test)]
pub(crate) fn has_unsaved_composing_inputs(
    reply_val: &str,
    reply_saved: &str,
    kw_val: &str,
    kw_saved: &str,
) -> bool {
    let (reply_dirty, kw_dirty) = composing_dirty_flags(reply_val, reply_saved, kw_val, kw_saved);
    reply_dirty || kw_dirty
}

impl SettingsWindow {
    pub(crate) fn ensure_composing_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut ComposingTabState {
        if self.tabs.composing.is_none() {
            let prefs = self.app.read(cx).prefs.clone();
            self.tabs.composing = Some(ComposingTabState::new(&prefs, window, cx));
        }
        self.tabs
            .composing
            .as_mut()
            .expect("composing state initialized")
    }

    pub(crate) fn sync_compose_inputs_from_prefs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.composing.as_ref() else {
            return;
        };
        let prefs = self.app.read(cx).prefs.clone();
        let reply_input = tab.reply_header_input.clone();
        let kw_input = tab.attachment_keywords_input.clone();
        reply_input.update(cx, |s, cx| {
            s.set_value(prefs.reply_header_template, window, cx)
        });
        kw_input.update(cx, |s, cx| {
            s.set_value(prefs.attachment_reminder_keywords, window, cx);
        });
    }

    pub(crate) fn apply_reply_header_input(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.composing.as_mut() else {
            return;
        };
        let value = tab.reply_header_input.read(cx).value().trim().to_string();
        app_entity.update(cx, |app, cx| {
            app.mutate_preferences(cx, |p| p.reply_header_template = value);
        });
        self.push_feedback_toast("pref-composing", true, "已应用自定义回复引用头模板", cx);
        cx.notify();
    }

    pub(crate) fn reset_reply_header_input(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_composing_state(window, cx);
        tab.reply_header_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        app_entity.update(cx, |app, cx| {
            app.mutate_preferences(cx, |p| p.reply_header_template.clear());
        });
        self.push_feedback_toast("pref-composing", true, "已恢复默认中文回复引用头", cx);
        cx.notify();
    }

    pub(crate) fn apply_attachment_keywords_input(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.composing.as_mut() else {
            return;
        };
        let value = tab
            .attachment_keywords_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        app_entity.update(cx, |app, cx| {
            app.mutate_preferences(cx, |p| p.attachment_reminder_keywords = value);
        });
        self.push_feedback_toast("pref-composing", true, "已更新附件遗漏检测关键词", cx);
        cx.notify();
    }

    pub(crate) fn reset_attachment_keywords_input(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_composing_state(window, cx);
        tab.attachment_keywords_input.update(cx, |s, cx| {
            s.set_value(DEFAULT_ATTACHMENT_KEYWORDS, window, cx)
        });
        app_entity.update(cx, |app, cx| {
            app.mutate_preferences(cx, |p| {
                p.attachment_reminder_keywords = DEFAULT_ATTACHMENT_KEYWORDS.to_string();
            });
        });
        self.push_feedback_toast("pref-composing", true, "已恢复默认附件检测关键词", cx);
        cx.notify();
    }

    pub(crate) fn composing_is_dirty(&self, cx: &App) -> bool {
        let Some(tab) = self.tabs.composing.as_ref() else {
            return false;
        };
        let prefs = &self.app.read(cx).prefs;
        tab.is_dirty(prefs, cx)
    }

    pub(crate) fn apply_pending_composing_inputs(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.composing.as_ref() else {
            return;
        };
        let (reply_dirty, kw_dirty, reply_val, kw_val) = {
            let prefs = &self.app.read(cx).prefs;
            let (reply_dirty, kw_dirty) = tab.dirty_flags(prefs, cx);
            let reply_val = tab.reply_header_input.read(cx).value().trim().to_string();
            let kw_val = tab
                .attachment_keywords_input
                .read(cx)
                .value()
                .trim()
                .to_string();
            (reply_dirty, kw_dirty, reply_val, kw_val)
        };
        if !reply_dirty && !kw_dirty {
            return;
        }
        let app_entity = self.app.clone();
        if reply_dirty && kw_dirty {
            app_entity.update(cx, |app, cx| {
                app.mutate_preferences(cx, |p| {
                    p.reply_header_template = reply_val;
                    p.attachment_reminder_keywords = kw_val;
                });
            });
            self.push_feedback_toast("pref-composing", true, "已保存写信自定义设置", cx);
            cx.notify();
        } else if reply_dirty {
            self.apply_reply_header_input(&app_entity, cx);
        } else {
            self.apply_attachment_keywords_input(&app_entity, cx);
        }
    }
}

pub(crate) fn render_composing(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_composing_state(window, cx);
    let Some(tab) = win.tabs.composing.as_ref() else {
        return div().into_any_element();
    };

    let app_ref = app_entity.read(cx);
    let prefs = app_ref.prefs.clone();
    let reply_input_val = tab.reply_header_input.read(cx).value().to_string();
    let kw_input_val = tab.attachment_keywords_input.read(cx).value().to_string();

    let (reply_dirty, kw_dirty) = composing_dirty_flags(
        &reply_input_val,
        &prefs.reply_header_template,
        &kw_input_val,
        &prefs.attachment_reminder_keywords,
    );
    let reply_is_default =
        reply_input_val.trim().is_empty() && prefs.reply_header_template.trim().is_empty();
    let reply_is_custom = !prefs.reply_header_template.trim().is_empty();

    let kw_is_default = kw_input_val.trim() == DEFAULT_ATTACHMENT_KEYWORDS
        && prefs.attachment_reminder_keywords.trim() == DEFAULT_ATTACHMENT_KEYWORDS;
    let kw_enabled = !prefs.attachment_reminder_keywords.trim().is_empty();

    let reply_preview = format_reply_header(
        &reply_input_val,
        "林晓明 <xiaoming.lin@example.com>",
        "2026-11-22 14:35",
        "项目进度周报",
    );

    let mut from_options: Vec<(SharedString, String)> = vec![(
        SharedString::from("自动（使用当前查看账号）"),
        String::new(),
    )];
    for acc in app_ref.accounts.iter().filter(|a| a.enabled) {
        let primary = acc.display_label();
        let label = if primary == acc.email {
            if acc.display_name.trim().is_empty() {
                acc.email.clone()
            } else {
                format!("{} <{}>", acc.display_name.trim(), acc.email)
            }
        } else {
            format!("{primary} <{}>", acc.email)
        };
        from_options.push((SharedString::from(label), acc.email.clone()));
    }
    let current_from_label = from_options
        .iter()
        .find(|(_, v)| v.eq_ignore_ascii_case(&prefs.compose_default_from))
        .map(|(l, _)| l.clone())
        .unwrap_or_else(|| SharedString::from("自动（使用当前查看账号）"));

    let a_from = app_entity.clone();
    let a_inline = app_entity.clone();
    let a_reply_inline = app_entity.clone();
    let a_above = app_entity.clone();
    let a_dash = app_entity.clone();
    let a_undo = app_entity.clone();
    let a_hdr_save = app_entity.clone();
    let a_hdr_reset = app_entity.clone();
    let a_kw_save = app_entity.clone();
    let a_kw_reset = app_entity.clone();

    let mut placeholder_chips = h_flex().flex_wrap().items_center().gap_1p5().child(
        div()
            .text_xs()
            .text_color(p.text_muted)
            .child("插入占位符："),
    );
    for (idx, (token, hint)) in REPLY_HEADER_PLACEHOLDERS.iter().enumerate() {
        let reply_input = tab.reply_header_input.clone();
        let win_chip = cx.entity();
        let token_str = *token;
        placeholder_chips = placeholder_chips.child(
            Button::new(("reply-placeholder", idx))
                .outline()
                .compact()
                .xsmall()
                .label(token_str)
                .tooltip(SharedString::from(*hint))
                .on_click(move |_, window, cx| {
                    reply_input.update(cx, |s, cx| {
                        let fh = s.focus_handle(cx);
                        if fh.is_focused(window) {
                            s.insert(token_str, window, cx);
                        } else {
                            let mut next = s.value().to_string();
                            next.push_str(token_str);
                            s.set_value(next, window, cx);
                            fh.focus(window, cx);
                        }
                    });
                    win_chip.update(cx, |_, cx| cx.notify());
                }),
        );
    }

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        .child(setting_group(
            "发件身份与签名",
            Some("各账号具体签名内容请在「邮箱账号」中编辑"),
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-compose-default-from",
                    "新邮件默认发件账号",
                    None,
                    div()
                        .max_w(px(260.0))
                        .min_w_0()
                        .overflow_hidden()
                        .child(combo_button_dynamic(
                            "cb-compose-from",
                            current_from_label,
                            from_options,
                            prefs.compose_default_from.clone(),
                            false,
                            move |email, _, cx| {
                                a_from.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, |p| p.compose_default_from = email);
                                });
                            },
                        ))
                        .into_any_element(),
                    false,
                    is_hit(win, "pref-compose-default-from"),
                    p,
                ),
                setting_row(
                    "pref-signature-above-quote",
                    "回复与转发时的签名位置",
                    Some("默认在引用内容上方，使新写正文与签名紧靠在一起"),
                    segmented_control(
                        "seg-sig-position",
                        SIGNATURE_POSITION_OPTIONS,
                        prefs.signature_above_quote,
                        false,
                        p,
                        move |above, _, cx| {
                            a_above.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.signature_above_quote = above);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-signature-above-quote"),
                    p,
                ),
                setting_row(
                    "pref-signature-dashes",
                    "签名前插入 \"-- \" 分隔符",
                    None,
                    bool_switch("sw-sig-dash", prefs.signature_dashes, false, move |val, _, cx| {
                        a_dash.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |p| p.signature_dashes = val);
                        });
                    }),
                    false,
                    is_hit(win, "pref-signature-dashes"),
                    p,
                ),
            ],
            p,
        ))
        .child(setting_group(
            "写信窗口行为",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-compose-inline",
                    "在主窗口中新建邮件",
                    Some("关闭时点击写信将在独立窗口中打开新邮件"),
                    bool_switch(
                        "sw-compose-inline",
                        prefs.compose_inline,
                        false,
                        move |val, _, cx| {
                            a_inline.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.compose_inline = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-compose-inline"),
                    p,
                ),
                setting_row(
                    "pref-reply-inline",
                    "在主窗口中回复与转发",
                    Some("关闭时回复与转发将在独立窗口中打开；开启时在主窗口分屏对照原邮件"),
                    bool_switch(
                        "sw-reply-inline",
                        prefs.reply_inline,
                        false,
                        move |val, _, cx| {
                            a_reply_inline.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.reply_inline = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-reply-inline"),
                    p,
                ),
            ],
            p,
        ))
        .child(setting_group(
            "发送与引用头格式",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-undo-send-secs",
                    "撤销发送缓冲时间",
                    Some("点击发送后在指定秒数内可通过底部提示条「撤销发送」中止发出"),
                    combo_button(
                        "cb-undo-send",
                        lookup_label(UNDO_SEND_OPTIONS, &prefs.undo_send_secs, "5 秒（推荐）"),
                        UNDO_SEND_OPTIONS,
                        prefs.undo_send_secs,
                        false,
                        move |secs: u32, _, cx| {
                            a_undo.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.undo_send_secs = secs);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-undo-send-secs"),
                    p,
                ),
                v_flex()
                    .id("pref-reply-header-template")
                    .px_4()
                    .py_3()
                    .gap_2p5()
                    .when(is_hit(win, "pref-reply-header-template"), |el| {
                        el.anchor_scroll(take_search_scroll_anchor())
                            .bg(p.accent.opacity(0.18))
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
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
                                            .child("自定义回复引用头模板"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child("支持 {name}、{address}、{date}、{time}、{subject}；留空即用默认中文格式"),
                                    ),
                            )
                            .child(status_badge(
                                if reply_is_custom {
                                    "自定义模板"
                                } else {
                                    "默认格式"
                                },
                                if reply_is_custom {
                                    BadgeTone::Accent
                                } else {
                                    BadgeTone::Muted
                                },
                                p,
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().min_w_0().child(Input::new(&tab.reply_header_input)))
                            .child(
                                Button::new("apply-reply-hdr")
                                    .primary()
                                    .compact()
                                    .disabled(!reply_dirty)
                                    .label("应用")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.apply_reply_header_input(&a_hdr_save, cx);
                                    })),
                            )
                            .child(
                                Button::new("reset-reply-hdr")
                                    .outline()
                                    .compact()
                                    .disabled(reply_is_default)
                                    .label("恢复默认")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.reset_reply_header_input(&a_hdr_reset, window, cx);
                                    })),
                            ),
                    )
                    .child(placeholder_chips)
                    .when(reply_dirty, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(p.accent)
                                .child("有未应用的修改（按回车或点击「应用」生效）"),
                        )
                    })
                    .child(
                        v_flex()
                            .w_full()
                            .p_2p5()
                            .gap_1()
                            .rounded(px(8.0))
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.border)
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_muted)
                                            .child("实时预览"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child(if reply_input_val.trim().is_empty() {
                                                "当前效果：默认中文格式"
                                            } else {
                                                "当前效果：自定义模板"
                                            }),
                                    ),
                            )
                            .child(
                                v_flex().gap_0p5().children(reply_preview.lines().map(|line| {
                                    div()
                                        .text_xs()
                                        .text_color(p.text)
                                        .child(SharedString::from(line.to_string()))
                                })),
                            ),
                    )
                    .into_any_element(),
            ],
            p,
        ))
        .child(setting_group(
            "附件遗漏检测",
            None,
            CARD_MAX_WIDTH,
            vec![
                v_flex()
                    .id("pref-attachment-keywords")
                    .px_4()
                    .py_3()
                    .gap_2p5()
                    .when(is_hit(win, "pref-attachment-keywords"), |el| {
                        el.anchor_scroll(take_search_scroll_anchor())
                            .bg(p.accent.opacity(0.18))
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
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
                                            .child("遗漏附件检测关键词"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child("多个关键词用逗号分隔；若发件主题或输入正文中出现关键词但附件列表为空，将在发送前提醒"),
                                    ),
                            )
                            .child(status_badge(
                                if kw_enabled { "启用中" } else { "已关闭" },
                                if kw_enabled {
                                    BadgeTone::Success
                                } else {
                                    BadgeTone::Muted
                                },
                                p,
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().min_w_0().child(Input::new(&tab.attachment_keywords_input)))
                            .child(
                                Button::new("apply-att-kw")
                                    .primary()
                                    .compact()
                                    .disabled(!kw_dirty)
                                    .label("应用")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.apply_attachment_keywords_input(&a_kw_save, cx);
                                    })),
                            )
                            .child(
                                Button::new("reset-att-kw")
                                    .outline()
                                    .compact()
                                    .disabled(kw_is_default)
                                    .label("恢复默认")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.reset_attachment_keywords_input(&a_kw_reset, window, cx);
                                    })),
                            ),
                    )
                    .when(kw_dirty, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(p.accent)
                                .child("有未应用的修改（按回车或点击「应用」生效）"),
                        )
                    })
                    .when(kw_input_val.trim().is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(p.text_muted)
                                .child("留空即关闭附件遗漏提醒"),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_muted)
                            .child(format!("默认列表：{DEFAULT_ATTACHMENT_KEYWORDS}")),
                    )
                    .into_any_element(),
            ],
            p,
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composing_unsaved_detection_trims_and_tracks_both_inputs() {
        assert!(!has_unsaved_composing_inputs(
            "  {name}  ",
            "{name}",
            " 附件 , 文件 ",
            "附件 , 文件",
        ));
        assert!(has_unsaved_composing_inputs(
            "{name} 写道:",
            "",
            "附件",
            "附件",
        ));
        assert!(has_unsaved_composing_inputs("", "", "附件,pdf", "附件",));
    }
}
