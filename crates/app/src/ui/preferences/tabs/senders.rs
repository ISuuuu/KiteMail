//! 偏好设置 — 发件人黑名单页（按需初始化输入框与过滤状态）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, SharedString, Styled, Window,
};
use kitemail_mail_core::MailRequest;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{is_hit, setting_group, setting_row, CARDS_WIDE_MAX_WIDTH};
use crate::ui::preferences::{PrefTab, SettingsWindow};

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

    /// WP-05：把输入框中的邮箱或域名加入黑名单（非法输入给出行内反馈）。
    pub(crate) fn add_blocked_sender(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = self
            .ensure_senders_state(window, cx)
            .blocked_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if raw.is_empty() {
            self.ensure_senders_state(window, cx).feedback = Some((
                false,
                SharedString::from("请输入邮箱地址或域名（如 example.com）"),
            ));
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
            self.ensure_senders_state(window, cx)
                .blocked_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            // 存量扫描交给 worker（界面线程不直接开库），命中邮件由 worker 移入废纸篓。
            app_entity.update(cx, |app, _cx| {
                if let Some(ref w) = app.worker {
                    w.send(MailRequest::SweepBlockedSenders);
                }
            });
            self.ensure_senders_state(window, cx).feedback = Some((
                true,
                SharedString::from(format!("已屏蔽：{entry}，正在清理收件箱中的存量邮件")),
            ));
        } else {
            self.ensure_senders_state(window, cx).feedback = Some((
                false,
                SharedString::from("请输入合法的邮箱地址或域名（如 example.com）"),
            ));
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

    let prefs = &app_entity.read(cx).prefs;
    let filter = tab.filter.trim().to_ascii_lowercase();
    let total_blocked = prefs.blocked_senders.len();
    let mut sorted_blocked = prefs.blocked_senders.clone();
    sorted_blocked.sort();
    if !filter.is_empty() {
        sorted_blocked.retain(|s| s.to_ascii_lowercase().contains(&filter));
    }
    let block_images = prefs.block_remote_images;

    let app_for_block_add = app_entity.clone();
    let mut blocked_rows: Vec<AnyElement> = Vec::new();
    blocked_rows.push(
        h_flex()
            .id("senders-blocked-add-bar")
            .px_4()
            .py_3()
            .gap_2()
            .items_center()
            .when(is_hit(win, "pref-blocked-senders"), |el| {
                el.bg(p.accent.opacity(0.18))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&tab.blocked_input)),
            )
            .child(
                Button::new("blocked-add-btn")
                    .primary()
                    .compact()
                    .label("添加到黑名单")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.add_blocked_sender(&app_for_block_add, window, cx);
                    })),
            )
            .into_any_element(),
    );

    if sorted_blocked.is_empty() {
        let empty_msg = if total_blocked == 0 {
            "黑名单暂无发件人或域名；添加后将拦截来自该发件人或域名的邮件。"
        } else {
            "没有匹配当前搜索词的已屏蔽发件人。"
        };
        blocked_rows.push(
            h_flex()
                .px_4()
                .py_6()
                .justify_center()
                .items_center()
                .gap_2()
                .child(Icon::new(IconName::Ban).small().text_color(p.text_muted))
                .child(div().text_xs().text_color(p.text_muted).child(empty_msg))
                .into_any_element(),
        );
    } else {
        for (idx, entry) in sorted_blocked.into_iter().enumerate() {
            let entry_for_remove = entry.clone();
            let app_for_remove = app_entity.clone();
            let remove_btn = Button::new(("blocked-remove", idx))
                .ghost()
                .compact()
                .icon(IconName::Trash)
                .label("移除")
                .on_click(move |_, _, cx| {
                    app_for_remove.update(cx, |app, cx| {
                        app.mutate_preferences(cx, |prefs| {
                            prefs.unblock_sender(&entry_for_remove);
                        });
                    });
                })
                .into_any_element();
            blocked_rows.push(setting_row(
                ("blocked-row", idx),
                entry,
                None,
                remove_btn,
                false,
                false,
                p,
            ));
        }
    }

    let mut stack = v_flex().w_full().max_w(px(CARDS_WIDE_MAX_WIDTH)).gap_3();

    stack = stack.child(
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
                    .child(Input::new(&tab.search_input)),
            )
            .when(!tab.filter.is_empty(), |el| {
                el.child(
                    Button::new("senders-filter-clear")
                        .ghost()
                        .compact()
                        .label("清除筛选")
                        .on_click(cx.listener(|this, _, window, cx| {
                            let tab = this.ensure_senders_state(window, cx);
                            tab.filter.clear();
                            tab.search_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            cx.notify();
                        })),
                )
            }),
    );

    if !block_images {
        let app_for_jump = cx.entity().clone();
        stack = stack.child(
            h_flex()
                .px_4()
                .py_2p5()
                .rounded(px(10.0))
                .bg(p.accent.opacity(0.10))
                .border_1()
                .border_color(p.accent.opacity(0.35))
                .justify_between()
                .items_center()
                .gap_3()
                .child(div().text_xs().text_color(p.text).child(
                    "提示：当前已关闭「默认屏蔽远程图像」，所有发件人的外链图片均会直接加载。",
                ))
                .child(
                    Button::new("senders-goto-privacy")
                        .outline()
                        .compact()
                        .label("前往隐私设置")
                        .on_click(move |_, window, cx| {
                            app_for_jump.update(cx, |win, cx| {
                                win.select_tab(PrefTab::Privacy, window, cx);
                            });
                        }),
                ),
        );
    }

    if let Some((ok, ref msg)) = tab.feedback {
        stack = stack.child(
            div()
                .px_3()
                .py_2()
                .rounded(px(8.0))
                .bg(if ok {
                    p.accent.opacity(0.12)
                } else {
                    p.danger.opacity(0.12)
                })
                .text_xs()
                .text_color(if ok { p.accent } else { p.danger })
                .child(msg.clone()),
        );
    }

    stack
        .child(setting_group(
            format!("已屏蔽发件人黑名单（{}）", total_blocked),
            Some("支持填写完整邮箱（user@example.com）或域名（example.com）"),
            CARDS_WIDE_MAX_WIDTH,
            blocked_rows,
            p,
        ))
        .into_any_element()
}
