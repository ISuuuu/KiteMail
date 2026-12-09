//! 偏好设置 — 写信页（按需初始化回复头与附件提醒关键词输入状态）。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, Styled, Window,
};
use kitemail_mail_core::config::{AppPreferences, DEFAULT_ATTACHMENT_KEYWORDS};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, combo_button_dynamic, is_hit, lookup_label, setting_group,
    setting_row, CARD_MAX_WIDTH,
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

const SIGNATURE_POSITION_OPTIONS: &[(&str, bool)] =
    &[("在引用内容上方", true), ("在引用内容下方", false)];

pub(crate) struct ComposingTabState {
    pub(crate) reply_header_input: Entity<InputState>,
    pub(crate) attachment_keywords_input: Entity<InputState>,
    pub(crate) feedback: Option<SharedString>,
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
                .placeholder(DEFAULT_ATTACHMENT_KEYWORDS)
                .default_value(prefs.attachment_reminder_keywords.clone())
        });
        cx.subscribe(&reply_header_input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                let app = this.app.clone();
                this.apply_reply_header_input(&app, cx);
            }
        })
        .detach();
        cx.subscribe(
            &attachment_keywords_input,
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let app = this.app.clone();
                    this.apply_attachment_keywords_input(&app, cx);
                }
            },
        )
        .detach();
        Self {
            reply_header_input,
            attachment_keywords_input,
            feedback: None,
        }
    }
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
        tab.feedback = Some(SharedString::from("已应用自定义回复引用头模板"));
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
        tab.feedback = Some(SharedString::from("已恢复默认中文回复引用头"));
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
        tab.feedback = Some(SharedString::from("已更新附件遗漏检测关键词"));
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
        tab.feedback = Some(SharedString::from("已恢复默认附件检测关键词"));
        cx.notify();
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
    let reply_dirty =
        tab.reply_header_input.read(cx).value().trim() != prefs.reply_header_template.trim();
    let kw_dirty = tab.attachment_keywords_input.read(cx).value().trim()
        != prefs.attachment_reminder_keywords.trim();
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

    let mut stack = v_flex().w_full().max_w(px(CARD_MAX_WIDTH)).gap_5();
    if let Some(ref feedback) = tab.feedback {
        stack = stack.child(
            div()
                .px_3()
                .py_2()
                .rounded(px(8.0))
                .bg(p.accent.opacity(0.12))
                .text_xs()
                .text_color(p.accent)
                .child(feedback.clone()),
        );
    }

    stack
        .child(setting_group(
            "发件身份与签名",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-compose-default-from",
                    "新邮件默认发件账号",
                    None,
                    combo_button_dynamic(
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
                    ),
                    false,
                    is_hit(win, "pref-compose-default-from"),
                    p,
                ),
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
                setting_row(
                    "pref-signature-above-quote",
                    "回复与转发时的签名位置",
                    Some("默认在引用内容上方，使新写正文与签名紧靠在一起"),
                    combo_button(
                        "cb-sig-position",
                        lookup_label(
                            SIGNATURE_POSITION_OPTIONS,
                            &prefs.signature_above_quote,
                            "在引用内容上方",
                        ),
                        SIGNATURE_POSITION_OPTIONS,
                        prefs.signature_above_quote,
                        false,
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
                    .gap_2()
                    .when(is_hit(win, "pref-reply-header-template"), |el| {
                        el.bg(p.accent.opacity(0.18))
                    })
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
                                    .label("应用")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.apply_reply_header_input(&a_hdr_save, cx);
                                    })),
                            )
                            .child(
                                Button::new("reset-reply-hdr")
                                    .outline()
                                    .compact()
                                    .label("恢复默认")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.reset_reply_header_input(&a_hdr_reset, window, cx);
                                    })),
                            ),
                    )
                    .when(reply_dirty, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(p.accent)
                                .child("有未应用的修改（按回车或点击「应用」生效）"),
                        )
                    })
                    .into_any_element(),
            ],
            p,
        ))
        .child(setting_group(
            "附件遗漏检测",
            Some("多个关键词用逗号分隔；若发件主题或输入正文中出现关键词但附件列表为空，将在发送前提醒"),
            CARD_MAX_WIDTH,
            vec![
                v_flex()
                    .id("pref-attachment-keywords")
                    .px_4()
                    .py_3()
                    .gap_2()
                    .when(is_hit(win, "pref-attachment-keywords"), |el| {
                        el.bg(p.accent.opacity(0.18))
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().min_w_0().child(Input::new(&tab.attachment_keywords_input)))
                            .child(
                                Button::new("apply-att-kw")
                                    .primary()
                                    .compact()
                                    .label("应用")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.apply_attachment_keywords_input(&a_kw_save, cx);
                                    })),
                            )
                            .child(
                                Button::new("reset-att-kw")
                                    .outline()
                                    .compact()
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
