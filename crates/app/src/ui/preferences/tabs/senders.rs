//! 偏好设置 — 发件人黑名单页（按需初始化输入框与过滤状态）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::config::AppPreferences;
use kitemail_mail_core::MailRequest;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    empty_state_row, feedback_banner_dismissible, is_hit, setting_group, status_badge,
    take_search_scroll_anchor, BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

pub(crate) struct SendersTabState {
    pub(crate) filter: String,
    pub(crate) search_input: Entity<InputState>,
    pub(crate) blocked_input: Entity<InputState>,
    pub(crate) feedback: Option<(bool, SharedString)>,
}

impl SendersTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("搜索发件人..."));
        cx.subscribe(&search_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                if let Some(tab) = this.tabs.senders.as_mut() {
                    tab.filter = input.read(cx).value().to_string();
                    cx.notify();
                }
            }
        })
        .detach();
        let blocked_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("输入邮箱或域名，如 spam.example.com")
        });
        cx.subscribe(&blocked_input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                let app = this.app.clone();
                this.add_blocked_sender_inner(&app, None, cx);
            }
        })
        .detach();
        Self {
            filter: String::new(),
            search_input,
            blocked_input,
            feedback: None,
        }
    }
}

impl SettingsWindow {
    pub(crate) fn ensure_senders_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut SendersTabState {
        self.tabs
            .senders
            .get_or_insert_with(|| SendersTabState::new(window, cx))
    }

    /// WP-05：把输入框中的邮箱或域名加入黑名单（非法输入或重复条目给出行内反馈）。
    pub(crate) fn add_blocked_sender(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.add_blocked_sender_inner(app_entity, Some(window), cx);
    }

    fn add_blocked_sender_inner(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if app_entity.read(cx).demo_mode {
            return;
        }
        let Some(tab) = self.tabs.senders.as_ref() else {
            return;
        };
        let raw = tab.blocked_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            if let Some(tab) = self.tabs.senders.as_mut() {
                tab.feedback = Some((
                    false,
                    SharedString::from("请输入邮箱地址或域名（如 example.com）"),
                ));
            }
            cx.notify();
            return;
        }

        let mut probe = AppPreferences {
            blocked_senders: Vec::new(),
            ..Default::default()
        };
        let Some(normalized) = probe.block_sender(&raw) else {
            if let Some(tab) = self.tabs.senders.as_mut() {
                tab.feedback = Some((
                    false,
                    SharedString::from(
                        "格式非法，请输入合法的邮箱地址或域名（如 user@example.com 或 example.com）",
                    ),
                ));
            }
            cx.notify();
            return;
        };

        let already_blocked = app_entity
            .read(cx)
            .prefs
            .blocked_senders
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&normalized));
        if already_blocked {
            if let Some(tab) = self.tabs.senders.as_mut() {
                tab.feedback = Some((
                    false,
                    SharedString::from(format!("该地址/域名已在黑名单中：{normalized}")),
                ));
            }
            cx.notify();
            return;
        }

        let mut added = None;
        app_entity.update(cx, |app, cx| {
            app.mutate_preferences(cx, |prefs| {
                added = prefs.block_sender(&raw);
            });
        });
        if let Some(entry) = added {
            if let Some(tab) = self.tabs.senders.as_ref() {
                let input = tab.blocked_input.clone();
                if let Some(w) = window {
                    input.update(cx, |s, cx| s.set_value("", w, cx));
                } else {
                    let handle = self.window_handle;
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            input.update(cx, |s, cx| s.set_value("", window, cx));
                        });
                    });
                }
            }
            // 存量扫描交给 worker（界面线程不直接开库），命中邮件由 worker 移入废纸篓。
            app_entity.update(cx, |app, _cx| {
                if let Some(ref w) = app.worker {
                    w.send(MailRequest::SweepBlockedSenders);
                }
            });
            if let Some(tab) = self.tabs.senders.as_mut() {
                tab.feedback = Some((
                    true,
                    SharedString::from(format!("已屏蔽：{entry}，正在清理收件箱中的存量邮件")),
                ));
            }
        }
        cx.notify();
    }
}

pub(crate) fn render_senders(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_senders_state(window, cx);
    let Some(tab) = win.tabs.senders.as_ref() else {
        return div().into_any_element();
    };

    let demo_mode = app_entity.read(cx).demo_mode;
    let prefs = &app_entity.read(cx).prefs;
    let filter = tab.filter.trim().to_ascii_lowercase();
    let total_blocked = prefs.blocked_senders.len();
    let mut sorted_blocked = prefs.blocked_senders.clone();
    sorted_blocked.sort();
    if total_blocked > 0 && !filter.is_empty() {
        sorted_blocked.retain(|s| s.to_ascii_lowercase().contains(&filter));
    }

    let app_for_block_add = app_entity.clone();
    let mut blocked_rows: Vec<AnyElement> = Vec::new();
    blocked_rows.push(
        h_flex()
            .id("senders-blocked-add-bar")
            .px_4()
            .py_3()
            .gap_2()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&tab.blocked_input).cleanable(true)),
            )
            .child(
                Button::new("blocked-add-btn")
                    .primary()
                    .compact()
                    .disabled(demo_mode)
                    .icon(IconName::Plus)
                    .label("添加到黑名单")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.add_blocked_sender(&app_for_block_add, window, cx);
                    })),
            )
            .into_any_element(),
    );

    if sorted_blocked.is_empty() {
        if total_blocked == 0 {
            blocked_rows.push(empty_state_row(
                IconName::Ban,
                "黑名单暂无发件人或域名",
                Some("添加后将自动拦截并清理来自该发件人或域名的邮件"),
                p,
            ));
        } else {
            blocked_rows.push(empty_state_row(
                IconName::Search,
                "没有匹配当前搜索词的已屏蔽发件人",
                Some("尝试更换关键词或清空搜索框"),
                p,
            ));
        }
    } else {
        let hover_bg = p.surface.opacity(0.65);
        for (idx, entry) in sorted_blocked.into_iter().enumerate() {
            let entry_for_remove = entry.clone();
            let app_for_remove = app_entity.clone();
            let kind_label = if entry.contains('@') {
                "邮箱"
            } else {
                "域名"
            };
            blocked_rows.push(
                h_flex()
                    .id(("blocked-row", idx))
                    .w_full()
                    .min_h(px(50.0))
                    .px_4()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .when(!demo_mode, |el| el.hover(move |s| s.bg(hover_bg)))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if demo_mode { p.text_muted } else { p.text })
                                    .truncate()
                                    .child(SharedString::from(entry)),
                            )
                            .child(status_badge(kind_label, BadgeTone::Muted, p)),
                    )
                    .child(
                        Button::new(("blocked-remove", idx))
                            .ghost()
                            .compact()
                            .disabled(demo_mode)
                            .icon(IconName::Trash)
                            .label("移除")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if app_for_remove.read(cx).demo_mode {
                                    return;
                                }
                                let mut removed = false;
                                let mut remaining = 0usize;
                                app_for_remove.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, |prefs| {
                                        removed = prefs.unblock_sender(&entry_for_remove);
                                        remaining = prefs.blocked_senders.len();
                                    });
                                });
                                let tab = this.ensure_senders_state(window, cx);
                                if remaining == 0 && !tab.filter.is_empty() {
                                    tab.filter.clear();
                                    let search_in = tab.search_input.clone();
                                    search_in.update(cx, |s, cx| s.set_value("", window, cx));
                                }
                                if removed {
                                    if let Some(tab) = this.tabs.senders.as_mut() {
                                        tab.feedback = Some((
                                            true,
                                            SharedString::from(format!(
                                                "已从黑名单移除：{entry_for_remove}"
                                            )),
                                        ));
                                    }
                                }
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
    }

    let win_fb = cx.entity();
    let feedback_el = feedback_banner_dismissible(
        "senders-feedback-dismiss",
        tab.feedback.as_ref(),
        p,
        move |_, cx| {
            win_fb.update(cx, |this, cx| {
                if let Some(tab) = this.tabs.senders.as_mut() {
                    tab.feedback = None;
                    cx.notify();
                }
            });
        },
    );

    let hit_blocked = is_hit(win, "pref-blocked-senders");

    v_flex()
        .w_full()
        .gap_5()
        .when(total_blocked > 0, |el| {
            el.child(
                h_flex()
                    .id("senders-filter-bar")
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::Search).small().text_color(p.text_muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&tab.search_input).cleanable(true)),
                    ),
            )
        })
        .when_some(feedback_el, |el, b| el.child(b))
        .child(
            v_flex()
                .id("pref-blocked-senders")
                .w_full()
                .max_w(px(CARD_MAX_WIDTH))
                .when(hit_blocked, |el| {
                    el.anchor_scroll(take_search_scroll_anchor())
                        .rounded(px(12.0))
                        .bg(p.accent.opacity(0.14))
                        .p_2()
                })
                .child(setting_group(
                    format!("已屏蔽发件人黑名单（{}）", total_blocked),
                    Some("支持填写完整邮箱（user@example.com）或域名（example.com）"),
                    CARD_MAX_WIDTH,
                    blocked_rows,
                    p,
                )),
        )
        .into_any_element()
}
