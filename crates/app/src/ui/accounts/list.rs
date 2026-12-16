use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, ElementId, Entity, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Render, SharedString, StatefulInteractiveElement,
    Styled, Window,
};
use kitemail_mail_core::config::{self, AuthBackend};

use crate::app::HylkiApp;
use crate::theme::{self, HylkiPalette};
use crate::ui::avatar;

use super::providers::brand_for_account;
use super::{
    render_feedback_banner, AccountsPanel, EditAccountCallback, NewAccountCallback,
    ACCOUNTS_CARD_MAX_WIDTH,
};

/// 列表行拖拽排序载荷。
#[derive(Clone)]
struct AccountRowDrag {
    index: usize,
    label: SharedString,
}

impl Render for AccountRowDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        div()
            .px_3()
            .py_1p5()
            .rounded(px(8.0))
            .bg(p.surface_raised)
            .border_1()
            .border_color(p.accent)
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.text)
            .child(self.label.clone())
    }
}

/// 账号列表中显示的协议/认证类型胶囊文案及是否为强调样式（OAuth2）。
pub(super) fn account_protocol_badge(auth_backend: AuthBackend) -> (&'static str, bool) {
    match auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => ("OAuth2", true),
        AuthBackend::Password => ("IMAP", false),
        AuthBackend::Pop3Smtp => ("POP3", false),
    }
}

/// 第一层：邮箱账号列表页（单张 `boxed-list` 卡片 + 拖拽排序 + 启用开关 + 添加按钮）。
pub(crate) fn render_list_page(
    highlighted: bool,
    app_entity: Entity<HylkiApp>,
    on_new: NewAccountCallback,
    on_edit: EditAccountCallback,
    p: &HylkiPalette,
    cx: &mut Context<AccountsPanel>,
) -> AnyElement {
    let (accounts_list, demo_mode, cfg_feedback) = {
        let app = app_entity.read(cx);
        (
            app.accounts.clone(),
            app.demo_mode,
            app.cfg_feedback.clone(),
        )
    };
    let data_dir = config::data_dir();
    let accent = p.accent;
    let border = p.border;
    let text = p.text;
    let muted_fg = p.text_muted;
    let surface_raised = p.surface_raised;
    let surface = p.surface;

    let mut card = v_flex()
        .w_full()
        .bg(if highlighted {
            accent.opacity(0.10)
        } else {
            surface_raised
        })
        .border_1()
        .border_color(if highlighted { accent } else { border })
        .rounded(px(12.0))
        .overflow_hidden();

    if accounts_list.is_empty() {
        card =
            card.child(
                v_flex()
                    .w_full()
                    .py_10()
                    .px_4()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::CircleUser)
                            .with_size(px(32.0))
                            .text_color(muted_fg),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(text)
                            .child("尚未添加任何邮箱账号"),
                    )
                    .child(div().text_xs().text_color(muted_fg).child(
                        "支持 Microsoft 365 / Outlook OAuth2 及主流 IMAP / POP3 / SMTP 服务商",
                    ))
                    .when(!demo_mode, |el| {
                        let on_new_empty = on_new.clone();
                        el.child(
                            div().pt_1().child(
                                Button::new("acct-empty-add")
                                    .primary()
                                    .compact()
                                    .icon(IconName::Plus)
                                    .label("添加账号…")
                                    .on_click(move |_, window, cx| {
                                        on_new_empty(window, cx);
                                    }),
                            ),
                        )
                    }),
            );
    } else {
        let total = accounts_list.len();
        for (idx, acc) in accounts_list.iter().enumerate() {
            let acc_id = acc.id;
            let display_label = acc.display_label();
            let secondary = if display_label == acc.email {
                acc.display_name.trim().to_string()
            } else {
                acc.email.clone()
            };
            let brand = brand_for_account(acc);
            let (protocol_label, is_oauth_pill) = account_protocol_badge(acc.auth_backend);
            let enabled = acc.enabled;
            let app_for_toggle = app_entity.clone();
            let app_for_drop = app_entity.clone();
            let circle = avatar::account_circle_visual(
                &display_label,
                &acc.email,
                acc.color.as_deref(),
                acc.emoji.as_deref(),
                acc.avatar.as_deref(),
                if acc.use_brand_avatar { brand } else { None },
                &data_dir,
                30.0,
                2.0,
                1.0,
            );
            let drag_payload = AccountRowDrag {
                index: idx,
                label: SharedString::from(display_label.clone()),
            };

            let on_edit_row = on_edit.clone();
            let mut row = h_flex()
                .id(("acct-row", acc_id))
                .w_full()
                .min_h(px(62.0))
                .px_3p5()
                .py_2p5()
                .gap_3()
                .items_center()
                .cursor_pointer()
                .hover(move |s| s.bg(surface.opacity(0.65)))
                .on_click(move |_, window, cx| {
                    // 任务二：列表行跳转编辑同样接入未保存确认（保存 / 放弃 / 继续编辑）。
                    on_edit_row(acc_id, window, cx);
                });

            if !demo_mode && total > 1 {
                row = row
                    .on_drag(drag_payload, |drag, _, _, cx| cx.new(|_| drag.clone()))
                    .drag_over::<AccountRowDrag>(move |style, dragged, _, _| {
                        if dragged.index > idx {
                            style.border_t_2().border_color(accent)
                        } else if dragged.index < idx {
                            style.border_b_2().border_color(accent)
                        } else {
                            style
                        }
                    })
                    .on_drop::<AccountRowDrag>(cx.listener(
                        move |_, dragged: &AccountRowDrag, _, cx| {
                            if dragged.index != idx {
                                app_for_drop.update(cx, |app, cx| {
                                    app.reorder_accounts(dragged.index, idx, cx);
                                });
                            }
                        },
                    ));
            }

            row = row
                .when(total > 1, |el| {
                    el.child(
                        Icon::new(IconName::GripVertical)
                            .small()
                            .text_color(muted_fg.opacity(if demo_mode { 0.3 } else { 0.75 })),
                    )
                })
                .child(div().when(!enabled, |el| el.opacity(0.55)).child(circle))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .when(!enabled, |el| el.opacity(0.6))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(text)
                                .truncate()
                                .child(SharedString::from(display_label)),
                        )
                        .when(!secondary.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .truncate()
                                    .child(SharedString::from(secondary)),
                            )
                        }),
                )
                .child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded(px(6.0))
                        .bg(if is_oauth_pill {
                            p.accent_soft()
                        } else {
                            surface
                        })
                        .border_1()
                        .border_color(if is_oauth_pill {
                            accent.opacity(0.35)
                        } else {
                            border
                        })
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_oauth_pill { accent } else { muted_fg })
                        .when(!enabled, |el| el.opacity(0.65))
                        .flex_shrink_0()
                        .child(protocol_label),
                )
                .child(
                    div()
                        .id(("acct-toggle-wrap", acc_id))
                        .flex_shrink_0()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .when(demo_mode, |el| {
                            el.opacity(0.45).child(
                                Switch::new(("acct-enable-disabled", acc_id)).checked(enabled),
                            )
                        })
                        .when(!demo_mode, |el| {
                            el.child(
                                Switch::new(("acct-enable", acc_id))
                                    .checked(enabled)
                                    .on_click(move |next: &bool, _, cx| {
                                        let next_val = *next;
                                        app_for_toggle.update(cx, |app, cx| {
                                            app.set_account_enabled(acc_id, next_val, cx);
                                        });
                                    }),
                            )
                        }),
                )
                .child(
                    Icon::new(IconName::ChevronRight)
                        .xsmall()
                        .text_color(muted_fg),
                );

            card = card.child(row);
            if idx + 1 < total {
                card = card.child(div().w_full().h(px(1.0)).bg(border));
            }
        }
    }

    let app_for_feedback_close = app_entity.clone();
    v_flex()
        .id("accounts-list-scroll")
        .flex_1()
        .min_h_0()
        .px_6()
        .py_5()
        .items_center()
        .overflow_y_scrollbar()
        .child(
            v_flex()
                .w_full()
                .max_w(px(ACCOUNTS_CARD_MAX_WIDTH))
                .mx_auto()
                .gap_4()
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(muted_fg)
                                .child("管理已连接的邮箱账号，拖拽调整侧栏显示顺序"),
                        )
                        .when(!demo_mode, |el| {
                            let on_new_hdr = on_new.clone();
                            el.child(
                                Button::new("acct-header-add")
                                    .primary()
                                    .compact()
                                    .icon(IconName::Plus)
                                    .label("添加账号…")
                                    .on_click(move |_, window, cx| {
                                        on_new_hdr(window, cx);
                                    }),
                            )
                        }),
                )
                .when(demo_mode, |el| {
                    el.child(
                        v_flex()
                            .w_full()
                            .p_3()
                            .gap_1()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(accent.opacity(0.45))
                            .bg(p.accent_soft())
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(text)
                                    .child("当前处于演示模式"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("演示模式下使用内置模拟数据，账号配置只读。"),
                            ),
                    )
                })
                .when_some(cfg_feedback.as_ref(), |el, (ok, msg)| {
                    let app_close = app_for_feedback_close.clone();
                    el.child(render_feedback_banner(
                        *ok,
                        msg.clone(),
                        Some((
                            ElementId::from("acct-list-feedback-close"),
                            Rc::new(move |_, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.cfg_feedback = None;
                                    cx.notify();
                                });
                            }),
                        )),
                        p,
                    ))
                })
                .child(card),
        )
        .into_any_element()
}
