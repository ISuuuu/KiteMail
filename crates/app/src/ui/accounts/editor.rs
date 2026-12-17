use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::text::TextView;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Selectable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, white, AnyElement, Context, ElementId, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled,
};
use kitemail_mail_core::config::{self, AuthBackend, NamedSignature};
use kitemail_mail_core::MailRequest;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::avatar::{self, ACCOUNT_ACCENT_COLORS};
use crate::ui::preferences::widgets::{combo_button, combo_button_dynamic, setting_group};

use super::form::{adjust_default_sig_after_remove, signature_preview_html, AvatarDisplayMode};
use super::providers::{
    brand_for_account, brand_for_account_fields, render_brand_mark_for_protocol, ProviderKind,
    ACCOUNT_PROVIDERS,
};
use super::{
    form_entry_row, form_entry_row_top, render_feedback_banner, render_security_segmented,
    render_security_segmented_with_labels, AccountsPanel, FeedbackCloseCallback,
    ACCOUNTS_CARD_MAX_WIDTH, ACCOUNT_SYNC_INTERVAL_OPTIONS, AUTO_EMPTY_DAYS_OPTIONS,
    DOWNLOAD_WINDOW_OPTIONS, POP3_DELETE_AFTER_OPTIONS, PUSH_OVERRIDE_OPTIONS, QUICK_EMOJIS,
};

/// 第二层：账号添加 / 编辑页（顶栏由外层设置窗口提供返回 / 移除 / 保存）。
pub(crate) fn render_editor_page(
    panel: &AccountsPanel,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<AccountsPanel>,
) -> AnyElement {
    let form = &panel.form;
    let provider = form.current_provider();
    let is_microsoft = provider.kind == ProviderKind::Microsoft;
    let is_pop3 = provider.kind == ProviderKind::Pop3;
    let is_jmap = provider.kind == ProviderKind::Jmap;
    let editing_id = form.editing_account_id;

    let (existing_accounts, demo_mode, cfg_feedback, folders_by_account) = {
        let app = app_entity.read(cx);
        (
            app.accounts.clone(),
            app.demo_mode,
            app.cfg_feedback.clone(),
            app.folders_by_account.clone(),
        )
    };
    let existing_account = editing_id.and_then(|id| existing_accounts.iter().find(|a| a.id == id));
    let existing_brand = existing_account.and_then(brand_for_account);
    let top_brand = provider.brand.or(existing_brand);
    let oauth_locked =
        editing_id.is_some() && form.original_auth_backend == AuthBackend::MicrosoftGraphOAuth2;

    let data_dir = config::data_dir();
    let (accent, danger, text, muted_fg, border, surface) = (
        p.accent,
        p.danger,
        p.text,
        p.text_muted,
        p.border,
        p.surface,
    );
    let is_verifying = cfg_feedback.as_ref().is_some_and(|(ok, msg)| {
        *ok && (msg.as_ref() == "正在验证 IMAP / SMTP 连接..."
            || msg.as_ref() == "正在验证 POP3 / SMTP 连接..."
            || msg.as_ref() == "正在验证 JMAP 连接...")
    });
    let is_saving = cfg_feedback
        .as_ref()
        .is_some_and(|(ok, msg)| *ok && msg.as_ref() == "正在保存凭据并启动同步...");
    let is_busy_feedback = is_verifying || is_saving;

    let sync_status_text = match editing_id.and_then(|id| folders_by_account.get(&id)) {
        Some(folders) if !folders.is_empty() => {
            let total: usize = folders.iter().map(|f| f.total_count).sum();
            let unread: u32 = folders.iter().map(|f| f.unread_count).sum();
            format!("已同步：{total} 封邮件 / {unread} 未读")
        }
        _ if editing_id.is_some() => "尚未完成首次同步".to_string(),
        _ => String::new(),
    };

    // ---- 分组 1：邮箱账号 ----
    let mut account_rows: Vec<AnyElement> = Vec::new();
    let win_entity = cx.entity();
    let provider_combo = Button::new("acct-provider-combo")
        .outline()
        .compact()
        .disabled(oauth_locked || demo_mode)
        .label(provider.label)
        .icon(IconName::ChevronDown)
        .dropdown_menu(move |mut menu, _, cx| {
            let cur = win_entity.read(cx).form.provider_idx;
            for (idx, item) in ACCOUNT_PROVIDERS.iter().enumerate() {
                let win_for_item = win_entity.clone();
                menu = menu.item(PopupMenuItem::new(item.label).checked(idx == cur).on_click(
                    move |_, window, cx| {
                        win_for_item.update(cx, |win, cx| {
                            win.form.select_provider(idx, window, cx);
                            cx.notify();
                        });
                    },
                ));
            }
            menu
        })
        .into_any_element();

    account_rows.push(
        h_flex()
            .w_full()
            .min_h(px(52.0))
            .px_4()
            .py_2p5()
            .gap_3()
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
                            .text_color(text)
                            .child("服务商"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child(SharedString::from(provider.hint)),
                    ),
            )
            .child(div().flex_shrink_0().child(provider_combo))
            .into_any_element(),
    );

    if is_microsoft {
        if let Some(acc) = existing_account {
            account_rows.push(form_entry_row(
                "账号邮箱",
                div()
                    .text_sm()
                    .text_color(text)
                    .child(SharedString::from(acc.email.clone()))
                    .into_any_element(),
                muted_fg,
            ));
            account_rows.push(form_entry_row(
                "昵称",
                Input::new(&form.label).into_any_element(),
                muted_fg,
            ));
            account_rows.push(form_entry_row(
                "寄件人名称",
                Input::new(&form.display_name).into_any_element(),
                muted_fg,
            ));
        }

        let app_for_oauth = app_entity.clone();
        let oauth_client_entity = form.oauth_client_id.clone();
        let oauth_email_entity = form.email.clone();
        account_rows.push(
            h_flex()
                .w_full()
                .min_h(px(54.0))
                .px_4()
                .py_2p5()
                .gap_3()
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
                                .text_color(text)
                                .child("Microsoft OAuth2 授权"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .child("无需输入密码，通过系统浏览器完成 Microsoft 账号登录"),
                        ),
                )
                .child(
                    Button::new("acct-ms-oauth-btn")
                        .primary()
                        .compact()
                        .disabled(demo_mode)
                        .label(if editing_id.is_some() {
                            "重新授权 Microsoft 账号"
                        } else {
                            "使用 Microsoft 账号登录"
                        })
                        .on_click(cx.listener(move |_, _, _, cx| {
                            let client_id = oauth_client_entity.read(cx).value().trim().to_string();
                            let login_hint = oauth_email_entity.read(cx).value().trim().to_string();
                            app_for_oauth.update(cx, |app, cx| {
                                app.start_outlook_oauth(client_id, login_hint, editing_id, cx);
                            });
                        })),
                )
                .into_any_element(),
        );

        let expanded = form.ms_advanced_expanded;
        account_rows.push(
            v_flex()
                .w_full()
                .child(
                    h_flex()
                        .id("acct-ms-adv-toggle")
                        .w_full()
                        .min_h(px(46.0))
                        .px_4()
                        .py_2()
                        .items_center()
                        .justify_between()
                        .cursor_pointer()
                        .hover(move |s| s.bg(surface.opacity(0.55)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.form.ms_advanced_expanded = !this.form.ms_advanced_expanded;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(muted_fg)
                                .child("高级：自定义 Entra Client ID"),
                        )
                        .child(
                            Icon::new(if expanded {
                                IconName::ChevronUp
                            } else {
                                IconName::ChevronDown
                            })
                            .xsmall()
                            .text_color(muted_fg),
                        ),
                )
                .when(expanded, |el| {
                    el.child(div().px_4().pb_3().child(Input::new(&form.oauth_client_id)))
                })
                .into_any_element(),
        );
    } else {
        account_rows.push(form_entry_row(
            "昵称",
            Input::new(&form.label).into_any_element(),
            muted_fg,
        ));
        account_rows.push(form_entry_row(
            "寄件人名称",
            Input::new(&form.display_name).into_any_element(),
            muted_fg,
        ));
        account_rows.push(form_entry_row(
            "邮箱地址",
            Input::new(&form.email).into_any_element(),
            muted_fg,
        ));

        if is_jmap {
            let win_for_jmap_auth = cx.entity();
            account_rows.push(form_entry_row_top(
                "JMAP 服务器地址",
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(Input::new(&form.jmap_url))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("支持 Fastmail (https://api.fastmail.com)、Stalwart 等，自动请求 /.well-known/jmap"),
                    )
                    .into_any_element(),
                muted_fg,
            ));
            account_rows.push(form_entry_row(
                "认证方式",
                render_security_segmented_with_labels(
                    "acct-jmap-auth",
                    form.jmap_use_bearer,
                    demo_mode,
                    "API Token (Bearer)",
                    "账号密码 (Basic)",
                    p,
                    move |use_bearer, _, cx| {
                        win_for_jmap_auth.update(cx, |win, cx| {
                            win.form.jmap_use_bearer = use_bearer;
                            win.form.validation_error = None;
                            cx.notify();
                        });
                    },
                ),
                muted_fg,
            ));
            if !form.jmap_use_bearer {
                account_rows.push(form_entry_row(
                    "JMAP 用户名",
                    Input::new(&form.jmap_user).into_any_element(),
                    muted_fg,
                ));
            }
            let secret_label = if form.jmap_use_bearer {
                "API Token"
            } else {
                "密码 / 应用密码"
            };
            if editing_id.is_some() {
                account_rows.push(form_entry_row_top(
                    secret_label,
                    v_flex()
                        .w_full()
                        .gap_1()
                        .child(Input::new(&form.jmap_pass).mask_toggle())
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .child("留空保留原令牌/密码"),
                        )
                        .into_any_element(),
                    muted_fg,
                ));
            } else {
                account_rows.push(form_entry_row(
                    secret_label,
                    Input::new(&form.jmap_pass).mask_toggle().into_any_element(),
                    muted_fg,
                ));
            }
        } else if is_pop3 {
            let win_for_pop3_sec = cx.entity();
            account_rows.push(form_entry_row_top(
                "POP3 服务器",
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(div().w_full().child(Input::new(&form.pop3_host)))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_3()
                            .items_center()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .flex_shrink_0()
                                            .child("端口"),
                                    )
                                    .child(
                                        div()
                                            .w(px(84.0))
                                            .flex_shrink_0()
                                            .child(Input::new(&form.pop3_port)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .flex_shrink_0()
                                            .child("加密"),
                                    )
                                    .child(render_security_segmented_with_labels(
                                        "acct-pop3-sec",
                                        form.pop3_tls,
                                        demo_mode,
                                        "TLS (995)",
                                        "STARTTLS (110)",
                                        p,
                                        move |tls, window, cx| {
                                            win_for_pop3_sec.update(cx, |win, cx| {
                                                win.form.set_pop3_security(tls, window, cx);
                                                cx.notify();
                                            });
                                        },
                                    )),
                            ),
                    )
                    .into_any_element(),
                muted_fg,
            ));
            account_rows.push(form_entry_row(
                "POP3 用户名",
                Input::new(&form.pop3_user).into_any_element(),
                muted_fg,
            ));
            if editing_id.is_some() {
                account_rows.push(form_entry_row_top(
                    "密码 / 授权码",
                    v_flex()
                        .w_full()
                        .gap_1()
                        .child(Input::new(&form.pop3_pass).mask_toggle())
                        .child(div().text_xs().text_color(muted_fg).child("留空保留原密码"))
                        .into_any_element(),
                    muted_fg,
                ));
            } else {
                account_rows.push(form_entry_row(
                    "密码 / 授权码",
                    Input::new(&form.pop3_pass).mask_toggle().into_any_element(),
                    muted_fg,
                ));
            }

            account_rows.push(
                h_flex()
                    .id("acct-pop3-leave-row")
                    .w_full()
                    .min_h(px(52.0))
                    .px_4()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .when(!demo_mode, |el| {
                        el.hover(move |s| s.bg(surface.opacity(0.65)))
                    })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if demo_mode { muted_fg } else { text })
                                    .child("在服务器保留邮件副本"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("开启后保留服务端邮件；关闭后同步完成即从服务器删除"),
                            ),
                    )
                    .child(
                        Switch::new("acct-pop3-leave")
                            .checked(form.pop3_leave_on_server)
                            .disabled(demo_mode)
                            .on_click(cx.listener(|this, next: &bool, _, cx| {
                                this.form.pop3_leave_on_server = *next;
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );

            if form.pop3_leave_on_server {
                let delete_after_label = POP3_DELETE_AFTER_OPTIONS
                    .iter()
                    .find(|(_, v)| *v == form.pop3_delete_after_days)
                    .map(|(l, _)| *l)
                    .unwrap_or("不自动删除");
                let win_for_pop3_del = cx.entity();
                account_rows.push(
                    h_flex()
                        .w_full()
                        .min_h(px(54.0))
                        .px_4()
                        .py_2()
                        .gap_3()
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
                                        .text_color(text)
                                        .child("自动从服务器删除"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .child("首次同步超过设定天数后自动清理服务端邮件副本"),
                                ),
                        )
                        .child(combo_button(
                            "acct-pop3-delete-after",
                            delete_after_label,
                            POP3_DELETE_AFTER_OPTIONS,
                            form.pop3_delete_after_days,
                            demo_mode,
                            move |val, _, cx| {
                                win_for_pop3_del.update(cx, |win, cx| {
                                    win.form.pop3_delete_after_days = val;
                                    cx.notify();
                                });
                            },
                        ))
                        .into_any_element(),
                );
            }
        } else {
            let win_for_imap_sec = cx.entity();
            account_rows.push(form_entry_row_top(
                "IMAP 服务器",
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(div().w_full().child(Input::new(&form.imap_host)))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_3()
                            .items_center()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .flex_shrink_0()
                                            .child("端口"),
                                    )
                                    .child(
                                        div()
                                            .w(px(84.0))
                                            .flex_shrink_0()
                                            .child(Input::new(&form.imap_port)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .flex_shrink_0()
                                            .child("加密"),
                                    )
                                    .child(render_security_segmented(
                                        "acct-imap-sec",
                                        form.imap_tls,
                                        demo_mode,
                                        p,
                                        move |tls, window, cx| {
                                            win_for_imap_sec.update(cx, |win, cx| {
                                                win.form.set_imap_security(tls, window, cx);
                                                cx.notify();
                                            });
                                        },
                                    )),
                            ),
                    )
                    .into_any_element(),
                muted_fg,
            ));
            account_rows.push(form_entry_row(
                "IMAP 用户名",
                Input::new(&form.imap_user).into_any_element(),
                muted_fg,
            ));
            if editing_id.is_some() {
                account_rows.push(form_entry_row_top(
                    "密码 / 授权码",
                    v_flex()
                        .w_full()
                        .gap_1()
                        .child(Input::new(&form.imap_pass).mask_toggle())
                        .child(div().text_xs().text_color(muted_fg).child("留空保留原密码"))
                        .into_any_element(),
                    muted_fg,
                ));
            } else {
                account_rows.push(form_entry_row(
                    "密码 / 授权码",
                    Input::new(&form.imap_pass).mask_toggle().into_any_element(),
                    muted_fg,
                ));
            }
        }

        if !is_jmap {
            let win_for_smtp_sec = cx.entity();
            account_rows.push(form_entry_row_top(
                "SMTP 服务器",
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(div().w_full().child(Input::new(&form.smtp_host)))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_3()
                            .items_center()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .flex_shrink_0()
                                            .child("端口"),
                                    )
                                    .child(
                                        div()
                                            .w(px(84.0))
                                            .flex_shrink_0()
                                            .child(Input::new(&form.smtp_port)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .flex_shrink_0()
                                            .child("加密"),
                                    )
                                    .child(render_security_segmented(
                                        "acct-smtp-sec",
                                        form.smtp_tls,
                                        demo_mode,
                                        p,
                                        move |tls, window, cx| {
                                            win_for_smtp_sec.update(cx, |win, cx| {
                                                win.form.set_smtp_security(tls, window, cx);
                                                cx.notify();
                                            });
                                        },
                                    )),
                            ),
                    )
                    .into_any_element(),
                muted_fg,
            ));

            account_rows.push(
                h_flex()
                    .id("acct-smtp-separate-row")
                    .w_full()
                    .min_h(px(48.0))
                    .px_4()
                    .py_2()
                    .items_center()
                    .justify_between()
                    .when(!demo_mode, |el| {
                        el.hover(move |s| s.bg(surface.opacity(0.65)))
                    })
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if demo_mode { muted_fg } else { text })
                            .child("SMTP 使用独立用户名与授权码"),
                    )
                    .child(
                        Switch::new("acct-smtp-separate")
                            .checked(form.smtp_separate)
                            .disabled(demo_mode)
                            .on_click(cx.listener(|this, next: &bool, _, cx| {
                                this.form.smtp_separate = *next;
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );

            if form.smtp_separate {
                account_rows.push(form_entry_row(
                    "SMTP 用户名",
                    Input::new(&form.smtp_user).into_any_element(),
                    muted_fg,
                ));
                if editing_id.is_some() {
                    account_rows.push(form_entry_row_top(
                        "SMTP 授权码",
                        v_flex()
                            .w_full()
                            .gap_1()
                            .child(Input::new(&form.smtp_pass).mask_toggle())
                            .child(div().text_xs().text_color(muted_fg).child("留空保留原密码"))
                            .into_any_element(),
                        muted_fg,
                    ));
                } else {
                    account_rows.push(form_entry_row(
                        "SMTP 授权码",
                        Input::new(&form.smtp_pass).mask_toggle().into_any_element(),
                        muted_fg,
                    ));
                }
            }
        }

        let app_for_verify = app_entity.clone();
        account_rows.push(
            h_flex()
                .w_full()
                .min_h(px(50.0))
                .px_4()
                .py_2()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(muted_fg).child(if is_jmap {
                    "保存前可测试 .well-known/jmap 会话发现与凭据"
                } else if is_pop3 {
                    "保存前可测试 POP3 / SMTP 服务器连通性与凭据"
                } else {
                    "保存前可测试 IMAP / SMTP 服务器连通性与凭据"
                }))
                .child(
                    Button::new("acct-verify-btn")
                        .outline()
                        .compact()
                        .disabled(demo_mode || is_verifying)
                        .label(if is_verifying {
                            "测试中…"
                        } else {
                            "测试连接"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let is_busy =
                                app_for_verify.read(cx).cfg_feedback.as_ref().is_some_and(
                                    |(ok, msg)| {
                                        *ok && (msg.as_ref() == "正在验证 IMAP / SMTP 连接..."
                                            || msg.as_ref() == "正在验证 POP3 / SMTP 连接..."
                                            || msg.as_ref() == "正在验证 JMAP 连接...")
                                    },
                                );
                            if app_for_verify.read(cx).demo_mode || is_busy {
                                return;
                            }
                            let existing = app_for_verify.read(cx).accounts.clone();
                            let (cfg, imap_pwd, smtp_pwd) = this.form.collect(&existing, cx);
                            app_for_verify.update(cx, |app, cx| {
                                app.verify_account_config(cfg, imap_pwd, smtp_pwd, cx);
                            });
                        })),
                )
                .into_any_element(),
        );
    }

    account_rows.push(
        h_flex()
            .id("acct-in-unified-row")
            .w_full()
            .min_h(px(52.0))
            .px_4()
            .py_2()
            .gap_3()
            .items_center()
            .justify_between()
            .when(!demo_mode, |el| {
                el.hover(move |s| s.bg(surface.opacity(0.65)))
            })
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if demo_mode { muted_fg } else { text })
                            .child("在「所有收件箱」中显示"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("关闭后仅在左侧对应账号文件夹中查看，不混入统一视图"),
                    ),
            )
            .child(
                Switch::new("acct-in-unified")
                    .checked(form.in_unified)
                    .disabled(demo_mode)
                    .on_click(cx.listener(|this, next: &bool, _, cx| {
                        this.form.in_unified = *next;
                        cx.notify();
                    })),
            )
            .into_any_element(),
    );

    // ---- 分组 2：外观（72px 实时预览 + 10 色板 + 首字母/Emoji/图片） ----
    let preview_email = form.email.read(cx).value().trim().to_string();
    let preview_label = {
        let lbl = form.label.read(cx).value().trim().to_string();
        if !lbl.is_empty() {
            lbl
        } else {
            let dn = form.display_name.read(cx).value().trim().to_string();
            if !dn.is_empty() {
                dn
            } else {
                preview_email.clone()
            }
        }
    };
    let preview_auth_backend = if oauth_locked || provider.kind == ProviderKind::Microsoft {
        AuthBackend::MicrosoftGraphOAuth2
    } else if is_jmap {
        AuthBackend::Jmap
    } else if is_pop3 {
        AuthBackend::Pop3Smtp
    } else {
        AuthBackend::Password
    };
    let (preview_inbound_host, preview_inbound_port) = if is_jmap {
        (form.jmap_url.read(cx).value().trim().to_string(), 443)
    } else if is_pop3 {
        (
            form.pop3_host.read(cx).value().trim().to_string(),
            form.pop3_port
                .read(cx)
                .value()
                .trim()
                .parse::<u16>()
                .unwrap_or(995),
        )
    } else {
        (
            form.imap_host.read(cx).value().trim().to_string(),
            form.imap_port
                .read(cx)
                .value()
                .trim()
                .parse::<u16>()
                .unwrap_or(993),
        )
    };
    let preview_brand = provider
        .brand
        .or_else(|| {
            brand_for_account_fields(
                preview_auth_backend,
                &preview_inbound_host,
                preview_inbound_port,
                &preview_email,
            )
        })
        .or(existing_brand);
    let preview_disc = avatar::account_circle_visual(
        &preview_label,
        &preview_email,
        form.color.as_deref(),
        if form.avatar_mode == AvatarDisplayMode::InitialsOrEmoji {
            form.emoji.as_deref()
        } else {
            None
        },
        if form.avatar_mode == AvatarDisplayMode::Picture {
            form.avatar.as_deref()
        } else {
            None
        },
        if form.avatar_mode == AvatarDisplayMode::BrandDefault {
            preview_brand
        } else {
            None
        },
        &data_dir,
        72.0,
        3.0,
        2.0,
    );

    let effective_hex = avatar::account_accent_hex(&preview_email, form.color.as_deref());
    let swatches = ACCOUNT_ACCENT_COLORS
        .iter()
        .enumerate()
        .map(|(idx, (hex, name))| {
            let selected = effective_hex.eq_ignore_ascii_case(hex);
            let swatch_color = avatar::parse_hex_color(hex).unwrap_or(accent);
            let hex_owned = (*hex).to_string();
            let color_name = *name;
            div()
                .id(("acct-swatch", idx))
                .size(px(26.0))
                .rounded_full()
                .p(px(2.0))
                .border(px(if selected { 2.0 } else { 1.0 }))
                .border_color(if selected { swatch_color } else { border })
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .tooltip(move |window, cx| Tooltip::new(color_name).build(window, cx))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.form.color = Some(hex_owned.clone());
                    cx.notify();
                }))
                .child(
                    div()
                        .size_full()
                        .rounded_full()
                        .bg(swatch_color)
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(selected, |el| {
                            el.child(Icon::new(IconName::Check).xsmall().text_color(white()))
                        }),
                )
                .into_any_element()
        });

    let mut appearance_rows: Vec<AnyElement> = vec![
        div()
            .w_full()
            .py_4()
            .flex()
            .items_center()
            .justify_center()
            .child(preview_disc)
            .into_any_element(),
        h_flex()
            .w_full()
            .min_h(px(56.0))
            .px_4()
            .py_2p5()
            .gap_3()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex_shrink_0()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text)
                    .child("强调色"),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .flex_wrap()
                    .children(swatches)
                    .child(
                        Button::new("acct-color-reset")
                            .ghost()
                            .compact()
                            .disabled(form.color.is_none())
                            .label("默认")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form.color = None;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element(),
        h_flex()
            .w_full()
            .min_h(px(52.0))
            .px_4()
            .py_2()
            .gap_3()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text)
                    .child("头像显示"),
            )
            .child(
                h_flex()
                    .gap_1()
                    .p_0p5()
                    .rounded(px(8.0))
                    .bg(surface)
                    .border_1()
                    .border_color(border)
                    .child(
                        Button::new("acct-mode-brand")
                            .ghost()
                            .compact()
                            .selected(form.avatar_mode == AvatarDisplayMode::BrandDefault)
                            .label("默认")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form.avatar_mode = AvatarDisplayMode::BrandDefault;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("acct-mode-text")
                            .ghost()
                            .compact()
                            .selected(form.avatar_mode == AvatarDisplayMode::InitialsOrEmoji)
                            .label("首字母或 Emoji")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form.avatar_mode = AvatarDisplayMode::InitialsOrEmoji;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("acct-mode-picture")
                            .ghost()
                            .compact()
                            .selected(form.avatar_mode == AvatarDisplayMode::Picture)
                            .label("图片")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form.avatar_mode = AvatarDisplayMode::Picture;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element(),
    ];

    match form.avatar_mode {
        AvatarDisplayMode::BrandDefault => {
            let brand_hint = if preview_brand.is_some() {
                "默认使用服务商品牌图标；如需文字或自定义图片，可切换上方选项"
            } else {
                "当前邮箱未匹配到品牌图标，将自动使用首字母头像"
            };
            appearance_rows.push(
                div()
                    .w_full()
                    .px_4()
                    .py_2p5()
                    .text_xs()
                    .text_color(muted_fg)
                    .child(brand_hint)
                    .into_any_element(),
            );
        }
        AvatarDisplayMode::InitialsOrEmoji => {
            let win_for_emoji = cx.entity();
            appearance_rows.push(
                h_flex()
                    .w_full()
                    .min_h(px(54.0))
                    .px_4()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        v_flex()
                            .w(px(140.0))
                            .flex_shrink_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(text)
                                    .child("Emoji（可选）"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("留空自动使用首字母"),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&form.emoji_input)),
                            )
                            .child(
                                Button::new("acct-emoji-picker")
                                    .outline()
                                    .compact()
                                    .label("预设")
                                    .icon(IconName::ChevronDown)
                                    .dropdown_menu(move |mut menu, _, _| {
                                        for emoji_choice in QUICK_EMOJIS {
                                            let win_ref = win_for_emoji.clone();
                                            let glyph = *emoji_choice;
                                            menu = menu.item(PopupMenuItem::new(glyph).on_click(
                                                move |_, window, cx| {
                                                    win_ref.update(cx, |win, cx| {
                                                        win.form.emoji = Some(glyph.to_string());
                                                        win.form.emoji_input.update(cx, |s, cx| {
                                                            s.set_value(glyph, window, cx)
                                                        });
                                                        cx.notify();
                                                    });
                                                },
                                            ));
                                        }
                                        let win_clear = win_for_emoji.clone();
                                        menu.separator().item(
                                            PopupMenuItem::new("清除 Emoji").on_click(
                                                move |_, window, cx| {
                                                    win_clear.update(cx, |win, cx| {
                                                        win.form.emoji = None;
                                                        win.form.emoji_input.update(cx, |s, cx| {
                                                            s.set_value("", window, cx)
                                                        });
                                                        cx.notify();
                                                    });
                                                },
                                            ),
                                        )
                                    }),
                            ),
                    )
                    .into_any_element(),
            );
        }
        AvatarDisplayMode::Picture => {
            let has_avatar = form.avatar.is_some();
            let file_label = form
                .avatar
                .as_deref()
                .unwrap_or("尚未选择图片（支持 PNG / JPG / WebP / GIF）");
            appearance_rows.push(
                h_flex()
                    .w_full()
                    .min_h(px(56.0))
                    .px_4()
                    .py_2()
                    .gap_3()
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
                                    .text_color(text)
                                    .child("自定义头像图片"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .truncate()
                                    .child(SharedString::from(file_label.to_string())),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_shrink_0()
                            .child(
                                Button::new("acct-pick-avatar")
                                    .outline()
                                    .compact()
                                    .icon(IconName::Image)
                                    .label("选择图片…")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.file_dialog_open {
                                            return;
                                        }
                                        this.file_dialog_open = true;
                                        let generation = this.form.session_generation;
                                        cx.spawn(async move |this, cx| {
                                            let data_dir = config::data_dir();
                                            let outcome = cx
                                                .background_executor()
                                                .spawn(async move {
                                                    let src = rfd::FileDialog::new()
                                                        .set_title("选择账号头像图片")
                                                        .add_filter(
                                                            "图片文件",
                                                            &["png", "jpg", "jpeg", "webp", "gif"],
                                                        )
                                                        .pick_file()?;
                                                    Some(config::import_avatar_file_in(
                                                        &data_dir,
                                                        &src,
                                                    ))
                                                })
                                                .await;
                                            let _ = this.update(cx, |this, cx| {
                                                this.file_dialog_open = false;
                                                let Some(res) = outcome else {
                                                    return;
                                                };
                                                if !this.editor_open
                                                    || this.form.session_generation
                                                        != generation
                                                {
                                                    return;
                                                }
                                                match res {
                                                    Ok(filename) => {
                                                        crate::ui::avatar::invalidate_local_avatar_cache(
                                                            &config::data_dir(),
                                                            &filename,
                                                        );
                                                        this.form.avatar =
                                                            Some(filename);
                                                        this.form.avatar_mode =
                                                            AvatarDisplayMode::Picture;
                                                        this.form.validation_error =
                                                            None;
                                                    }
                                                    Err(err) => {
                                                        this.form.validation_error =
                                                            Some(SharedString::from(err));
                                                    }
                                                }
                                                cx.notify();
                                            });
                                        })
                                        .detach();
                                    })),
                            )
                            .when(has_avatar, |el| {
                                el.child(
                                    Button::new("acct-clear-avatar")
                                        .ghost()
                                        .compact()
                                        .label("移除图片")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.form.avatar = None;
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                    .into_any_element(),
            );
        }
    }

    // ---- WP-06 分组 0：存储配额（Storage，POP3/JMAP 无 IMAP 配额，隐藏） ----
    let storage_group: Option<AnyElement> = if editing_id.is_some() && !is_pop3 && !is_jmap {
        let live_account = editing_id.and_then(|id| existing_accounts.iter().find(|a| a.id == id));
        let quota_used = live_account
            .and_then(|a| a.quota_used_bytes)
            .or(form.quota_used_bytes);
        let quota_total = live_account
            .and_then(|a| a.quota_total_bytes)
            .or(form.quota_total_bytes);
        let (quota_subtitle, quota_ratio, quota_badge) = match (quota_used, quota_total) {
            (Some(used), Some(total)) if total > 0 => {
                let pct = ((used as f64 / total as f64) * 100.0).clamp(0.0, 100.0);
                (
                    format!(
                        "{} / {} ({:.0}%)",
                        config::format_bytes(used),
                        config::format_bytes(total),
                        pct
                    ),
                    Some((used as f32 / total as f32).clamp(0.0, 1.0)),
                    "无配额上限",
                )
            }
            (Some(used), _) => (
                format!(
                    "已用 {}（服务端未返回配额上限或不支持 IMAP QUOTA 扩展）",
                    config::format_bytes(used)
                ),
                None,
                "无配额上限",
            ),
            _ => (
                "服务端未返回配额或不支持 IMAP QUOTA 扩展（同步收件箱后自动更新）".to_string(),
                None,
                "未上报配额",
            ),
        };
        let quota_bar: AnyElement = if let Some(ratio) = quota_ratio {
            div()
                .w(px(160.0))
                .h(px(8.0))
                .rounded(px(4.0))
                .bg(border)
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(px(160.0 * ratio))
                        .rounded(px(4.0))
                        .bg(if ratio > 0.9 { danger } else { accent }),
                )
                .into_any_element()
        } else {
            div()
                .text_xs()
                .text_color(muted_fg)
                .child(quota_badge)
                .into_any_element()
        };
        Some(setting_group(
            "存储空间",
            None,
            ACCOUNTS_CARD_MAX_WIDTH,
            vec![h_flex()
                .w_full()
                .min_h(px(54.0))
                .px_4()
                .py_2()
                .gap_3()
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
                                .text_color(text)
                                .child("邮箱配额"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .child(SharedString::from(quota_subtitle)),
                        ),
                )
                .child(quota_bar)
                .into_any_element()],
            p,
        ))
    } else {
        None
    };

    // ---- WP-06 分组 3：发信别名（Send-as Aliases） ----
    let mut alias_rows: Vec<AnyElement> = Vec::new();
    for (idx, alias) in form.aliases.iter().enumerate() {
        let title = if alias.name.trim().is_empty() {
            alias.email.clone()
        } else {
            format!("{} <{}>", alias.name.trim(), alias.email.trim())
        };
        let subtitle = if alias.reply_to.trim().is_empty() {
            if alias.is_default {
                "默认发信身份".to_string()
            } else {
                "使用主账号 SMTP 发送".to_string()
            }
        } else {
            format!("Reply-To: {}", alias.reply_to.trim())
        };
        let is_def = alias.is_default;
        alias_rows.push(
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
                                .text_color(text)
                                .truncate()
                                .child(SharedString::from(title)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .truncate()
                                .child(SharedString::from(subtitle)),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .flex_shrink_0()
                        .child(if is_def {
                            div()
                                .px_2()
                                .py_0p5()
                                .rounded(px(6.0))
                                .bg(p.accent_soft())
                                .border_1()
                                .border_color(accent.opacity(0.35))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(accent)
                                .child("默认")
                                .into_any_element()
                        } else {
                            Button::new(("acct-alias-default", idx))
                                .outline()
                                .compact()
                                .disabled(demo_mode)
                                .label("设为默认")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    for (i, item) in this.form.aliases.iter_mut().enumerate() {
                                        item.is_default = i == idx;
                                    }
                                    cx.notify();
                                }))
                                .into_any_element()
                        })
                        .child(
                            Button::new(("acct-alias-del", idx))
                                .ghost()
                                .compact()
                                .disabled(demo_mode)
                                .icon(IconName::Trash)
                                .tooltip("移除此别名")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if idx < this.form.aliases.len() {
                                        let removed = this.form.aliases.remove(idx);
                                        if removed.is_default && !this.form.aliases.is_empty() {
                                            this.form.aliases[0].is_default = true;
                                        }
                                        cx.notify();
                                    }
                                })),
                        ),
                )
                .into_any_element(),
        );
    }
    alias_rows.push(
        v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_2p5()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(muted_fg)
                                    .child("显示名称（可选）"),
                            )
                            .child(Input::new(&form.alias_name_input).cleanable(true)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(muted_fg)
                                    .child("别名邮箱地址"),
                            )
                            .child(Input::new(&form.alias_email_input).cleanable(true)),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted_fg)
                            .child("Reply-To 回复地址（可选）"),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&form.alias_reply_to_input).cleanable(true)),
                            )
                            .child(
                                Button::new("acct-alias-add")
                                    .outline()
                                    .compact()
                                    .disabled(demo_mode)
                                    .icon(IconName::Plus)
                                    .label("添加别名")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.form.try_add_alias(window, cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .into_any_element(),
    );
    let aliases_group = setting_group(
        "发信别名",
        Some("为一个账号配置多个发件身份（名称 + 邮箱 + Reply-To），写信时可在发件人中切换"),
        ACCOUNTS_CARD_MAX_WIDTH,
        alias_rows,
        p,
    );

    // ---- 分组 4：多命名 HTML/文本签名 ----
    let sig_count = form.signatures.len();
    let active_sig_idx = form.active_sig_idx.min(sig_count.saturating_sub(1));
    let active_sig_is_html = form
        .signatures
        .get(active_sig_idx)
        .map(|s| s.is_html)
        .unwrap_or(false);
    let mut sig_tabs = h_flex().w_full().flex_wrap().gap_1p5().items_center();
    for (idx, sig) in form.signatures.iter().enumerate() {
        let selected = idx == active_sig_idx;
        let lbl = if sig.name.trim().is_empty() {
            format!("签名 {}", idx + 1)
        } else {
            sig.name.clone()
        };
        sig_tabs = sig_tabs.child(
            Button::new(("acct-sig-tab", idx))
                .compact()
                .outline()
                .selected(selected)
                .label(SharedString::from(lbl))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.form.select_signature(idx, window, cx);
                    cx.notify();
                })),
        );
    }
    sig_tabs = sig_tabs
        .child(
            Button::new("acct-sig-add")
                .ghost()
                .compact()
                .disabled(demo_mode)
                .icon(IconName::Plus)
                .label("新建签名")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.form.sync_active_signature_from_inputs(cx);
                    let next_idx = this.form.signatures.len();
                    this.form.signatures.push(NamedSignature {
                        name: format!("签名 {}", next_idx + 1),
                        body: String::new(),
                        is_html: false,
                    });
                    this.form.select_signature(next_idx, window, cx);
                    cx.notify();
                })),
        )
        .when(sig_count > 1 && !form.confirm_delete_sig, |el| {
            el.child(
                Button::new("acct-sig-del")
                    .ghost()
                    .compact()
                    .disabled(demo_mode)
                    .icon(IconName::Trash)
                    .tooltip("删除当前签名")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.form.confirm_delete_sig = true;
                        cx.notify();
                    })),
            )
        });

    let active_sig_label = {
        let live_name = form.sig_name_input.read(cx).value().trim().to_string();
        if !live_name.is_empty() {
            live_name
        } else {
            format!("签名 {}", active_sig_idx + 1)
        }
    };

    let mut sig_choice_options: Vec<(SharedString, String)> =
        vec![(SharedString::from("不使用签名"), String::new())];
    for (idx, sig) in form.signatures.iter().enumerate() {
        let lbl = if idx == active_sig_idx {
            let live_name = form.sig_name_input.read(cx).value().trim().to_string();
            if live_name.is_empty() {
                format!("签名 {}", idx + 1)
            } else {
                live_name
            }
        } else if sig.name.trim().is_empty() {
            format!("签名 {}", idx + 1)
        } else {
            sig.name.clone()
        };
        sig_choice_options.push((SharedString::from(lbl), idx.to_string()));
    }
    let current_new_sig_val = form
        .default_new_signature
        .map(|i| i.to_string())
        .unwrap_or_default();
    let current_reply_sig_val = form
        .default_reply_signature
        .map(|i| i.to_string())
        .unwrap_or_default();
    let new_sig_label = sig_choice_options
        .iter()
        .find(|(_, v)| *v == current_new_sig_val)
        .map(|(l, _)| l.clone())
        .unwrap_or_else(|| SharedString::from("不使用签名"));
    let reply_sig_label = sig_choice_options
        .iter()
        .find(|(_, v)| *v == current_reply_sig_val)
        .map(|(l, _)| l.clone())
        .unwrap_or_else(|| SharedString::from("不使用签名"));
    let signature_preview = form.sig_preview && active_sig_is_html;
    let signature_body: AnyElement = if signature_preview {
        let html = signature_preview_html(form.signature.read(cx).value().as_ref(), true);
        div()
            .id("acct-sig-preview")
            .w_full()
            .h(px(150.0))
            .overflow_y_scrollbar()
            .child(
                TextView::html("acct-sig-preview-text", html)
                    .selectable(true)
                    .image_source(|uri| crate::webview_host::mail_image_source(uri, false)),
            )
            .into_any_element()
    } else {
        Textarea::new(&form.signature).into_any_element()
    };
    let win_for_sig_new = cx.entity();
    let win_for_sig_reply = cx.entity();

    let signature_group = setting_group(
        "签名",
        Some("支持多个命名 HTML/纯文本签名，并分别指定新邮件与回复/转发默认签名"),
        ACCOUNTS_CARD_MAX_WIDTH,
        vec![
            v_flex()
                .w_full()
                .p_3()
                .gap_2p5()
                .child(sig_tabs)
                .when(sig_count > 1 && form.confirm_delete_sig, |el| {
                    el.child(
                        h_flex()
                            .w_full()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(px(8.0))
                            .bg(danger.opacity(0.08))
                            .border_1()
                            .border_color(danger.opacity(0.45))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(danger)
                                    .truncate()
                                    .child(SharedString::from(format!(
                                        "确定删除签名「{active_sig_label}」？"
                                    ))),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new("acct-sig-del-cancel")
                                            .outline()
                                            .compact()
                                            .label("取消")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.form.confirm_delete_sig = false;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("acct-sig-del-confirm")
                                            .danger()
                                            .compact()
                                            .icon(IconName::Trash)
                                            .label("确认删除")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.form.confirm_delete_sig = false;
                                                if this.form.signatures.len() <= 1 {
                                                    return;
                                                }
                                                let rm_idx = this.form.active_sig_idx;
                                                this.form.signatures.remove(rm_idx);
                                                let next_idx =
                                                    rm_idx.min(this.form.signatures.len() - 1);
                                                this.form.active_sig_idx = next_idx;
                                                this.form.sig_preview = false;
                                                let sig = this.form.signatures[next_idx].clone();
                                                this.form.sig_name_input.update(cx, |s, cx| {
                                                    s.set_value(sig.name, window, cx)
                                                });
                                                this.form.signature.update(cx, |s, cx| {
                                                    s.set_value(sig.body, window, cx)
                                                });
                                                adjust_default_sig_after_remove(
                                                    &mut this.form.default_new_signature,
                                                    rm_idx,
                                                );
                                                adjust_default_sig_after_remove(
                                                    &mut this.form.default_reply_signature,
                                                    rm_idx,
                                                );
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                })
                .child(
                    div()
                        .w_full()
                        .child(Input::new(&form.sig_name_input).cleanable(true)),
                )
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .child(
                            h_flex()
                                .gap_1()
                                .p_0p5()
                                .rounded(px(8.0))
                                .bg(surface)
                                .border_1()
                                .border_color(border)
                                .child(
                                    Button::new("acct-sig-mode-plain")
                                        .ghost()
                                        .compact()
                                        .disabled(demo_mode)
                                        .selected(!active_sig_is_html)
                                        .label("纯文本")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(sig) =
                                                this.form.signatures.get_mut(active_sig_idx)
                                            {
                                                sig.is_html = false;
                                            }
                                            this.form.sig_preview = false;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("acct-sig-mode-html")
                                        .ghost()
                                        .compact()
                                        .disabled(demo_mode)
                                        .selected(active_sig_is_html)
                                        .label("HTML")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(sig) =
                                                this.form.signatures.get_mut(active_sig_idx)
                                            {
                                                sig.is_html = true;
                                            }
                                            this.form.sig_preview = false;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    Button::new("acct-sig-import")
                                        .ghost()
                                        .compact()
                                        .disabled(demo_mode)
                                        .label("导入 HTML…")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.import_signature_file(window, cx);
                                        })),
                                )
                                .when(active_sig_is_html, |el| {
                                    el.child(
                                        Button::new("acct-sig-preview-btn")
                                            .ghost()
                                            .compact()
                                            .label(if form.sig_preview {
                                                "编辑源码"
                                            } else {
                                                "预览"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.form.sig_preview = !this.form.sig_preview;
                                                cx.notify();
                                            })),
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(border)
                        .bg(surface)
                        .p_1p5()
                        .child(signature_body),
                )
                .into_any_element(),
            h_flex()
                .w_full()
                .min_h(px(50.0))
                .px_4()
                .py_2()
                .gap_3()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(text)
                        .child("新邮件默认签名"),
                )
                .child(combo_button_dynamic(
                    "acct-sig-default-new",
                    new_sig_label,
                    sig_choice_options.clone(),
                    current_new_sig_val,
                    demo_mode,
                    move |val, _, cx| {
                        win_for_sig_new.update(cx, |win, cx| {
                            win.form.default_new_signature = val.parse::<usize>().ok();
                            cx.notify();
                        });
                    },
                ))
                .into_any_element(),
            h_flex()
                .w_full()
                .min_h(px(50.0))
                .px_4()
                .py_2()
                .gap_3()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(text)
                        .child("回复/转发默认签名"),
                )
                .child(combo_button_dynamic(
                    "acct-sig-default-reply",
                    reply_sig_label,
                    sig_choice_options,
                    current_reply_sig_val,
                    demo_mode,
                    move |val, _, cx| {
                        win_for_sig_reply.update(cx, |win, cx| {
                            win.form.default_reply_signature = val.parse::<usize>().ok();
                            cx.notify();
                        });
                    },
                ))
                .into_any_element(),
        ],
        p,
    );

    // ---- WP-06 分组 5：特殊文件夹映射（Special Folders） ----
    let account_folders = editing_id
        .and_then(|id| folders_by_account.get(&id))
        .cloned()
        .unwrap_or_default();
    let mut folder_choices: Vec<(SharedString, String)> =
        vec![(SharedString::from("自动检测"), String::new())];
    for f in &account_folders {
        folder_choices.push((
            SharedString::from(format!("{} ({})", f.name, f.path)),
            f.path.clone(),
        ));
    }
    let special_specs: [(
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
        String,
    ); 5] = [
        (
            "sent",
            "acct-sf-sent",
            "已发送 (Sent)",
            None,
            form.special_folders.sent.clone(),
        ),
        (
            "drafts",
            "acct-sf-drafts",
            "草稿箱 (Drafts)",
            Some("仅影响侧边栏角色标识，草稿当前保存于本地数据库"),
            form.special_folders.drafts.clone(),
        ),
        (
            "trash",
            "acct-sf-trash",
            "废纸篓 (Trash)",
            None,
            form.special_folders.trash.clone(),
        ),
        (
            "junk",
            "acct-sf-junk",
            "垃圾邮件 (Junk)",
            None,
            form.special_folders.junk.clone(),
        ),
        (
            "archive",
            "acct-sf-archive",
            "归档 (Archive)",
            None,
            form.special_folders.archive.clone(),
        ),
    ];
    let mut special_rows: Vec<AnyElement> = Vec::new();
    for (role_key, btn_id, role_label, role_subtitle, current_path) in special_specs {
        let mut opts = folder_choices.clone();
        if !current_path.is_empty() && !opts.iter().any(|(_, p)| p == &current_path) {
            opts.push((
                SharedString::from(current_path.clone()),
                current_path.clone(),
            ));
        }
        let current_label = opts
            .iter()
            .find(|(_, p)| p == &current_path)
            .map(|(l, _)| l.clone())
            .unwrap_or_else(|| SharedString::from("自动检测"));
        let win_for_sf = cx.entity();
        special_rows.push(
            h_flex()
                .w_full()
                .min_h(px(if role_subtitle.is_some() { 54.0 } else { 50.0 }))
                .px_4()
                .py_2()
                .gap_3()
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
                                .text_color(text)
                                .child(role_label),
                        )
                        .when_some(role_subtitle, |col, subtitle| {
                            col.child(div().text_xs().text_color(muted_fg).child(subtitle))
                        }),
                )
                .child(combo_button_dynamic(
                    btn_id,
                    current_label,
                    opts,
                    current_path,
                    demo_mode,
                    move |val, _, cx| {
                        win_for_sf.update(cx, |win, cx| {
                            match role_key {
                                "sent" => win.form.special_folders.sent = val,
                                "drafts" => win.form.special_folders.drafts = val,
                                "trash" => win.form.special_folders.trash = val,
                                "junk" => win.form.special_folders.junk = val,
                                "archive" => win.form.special_folders.archive = val,
                                _ => {}
                            }
                            cx.notify();
                        });
                    },
                ))
                .into_any_element(),
        );
    }
    let win_for_sss = cx.entity();
    special_rows.push(
        h_flex()
            .w_full()
            .min_h(px(54.0))
            .px_4()
            .py_2()
            .gap_3()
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
                            .text_color(text)
                            .child("服务器自动保存已发送邮件"),
                    )
                    .child(
                        div().text_xs().text_color(muted_fg).child(
                            "Gmail / Outlook 等服务商默认开启，避免重复 APPEND 到已发送文件夹",
                        ),
                    ),
            )
            .child(
                Switch::new("acct-server-saves-sent")
                    .checked(form.special_folders.server_saves_sent)
                    .disabled(demo_mode)
                    .on_click(move |checked, _, cx| {
                        win_for_sss.update(cx, |win, cx| {
                            win.form.special_folders.server_saves_sent = *checked;
                            win.form.server_saves_sent_user_touched = true;
                            cx.notify();
                        });
                    }),
            )
            .into_any_element(),
    );
    let special_folders_group = setting_group(
        "特殊文件夹",
        Some("绑定各标准角色对应的远端 IMAP 文件夹"),
        ACCOUNTS_CARD_MAX_WIDTH,
        special_rows,
        p,
    );

    // ---- 分组 6：同步与自动清理策略 ----
    let push_label = PUSH_OVERRIDE_OPTIONS
        .iter()
        .find(|(_, v)| *v == form.push_override)
        .map(|(l, _)| *l)
        .unwrap_or("跟随全局设置");
    let sync_interval_label = ACCOUNT_SYNC_INTERVAL_OPTIONS
        .iter()
        .find(|(_, v)| *v == form.sync_interval_minutes)
        .map(|(l, _)| *l)
        .unwrap_or("跟随全局设置");
    let download_window_label = DOWNLOAD_WINDOW_OPTIONS
        .iter()
        .find(|(_, v)| *v == form.download_window_days)
        .map(|(l, _)| *l)
        .unwrap_or("全部历史");
    let auto_trash_label = AUTO_EMPTY_DAYS_OPTIONS
        .iter()
        .find(|(_, v)| *v == form.auto_empty_trash_days)
        .map(|(l, _)| *l)
        .unwrap_or("从不自动清空");
    let auto_junk_label = AUTO_EMPTY_DAYS_OPTIONS
        .iter()
        .find(|(_, v)| *v == form.auto_empty_junk_days)
        .map(|(l, _)| *l)
        .unwrap_or("从不自动清空");

    let win_for_push = cx.entity();
    let win_for_sync_int = cx.entity();
    let win_for_dl_win = cx.entity();
    let win_for_trash_days = cx.entity();
    let win_for_junk_days = cx.entity();

    let mut sync_rows: Vec<AnyElement> = Vec::new();
    if !is_pop3 {
        sync_rows.push(
            h_flex()
                .w_full()
                .min_h(px(54.0))
                .px_4()
                .py_2()
                .gap_3()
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
                                .text_color(text)
                                .child(if is_jmap {
                                    "实时推送（JMAP 轮询）"
                                } else {
                                    "实时推送（IMAP IDLE）"
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .child("为此账号单独开启或关闭实时新邮件推送"),
                        ),
                )
                .child(combo_button(
                    "acct-push-override",
                    push_label,
                    PUSH_OVERRIDE_OPTIONS,
                    form.push_override,
                    demo_mode,
                    move |val, _, cx| {
                        win_for_push.update(cx, |win, cx| {
                            win.form.push_override = val;
                            cx.notify();
                        });
                    },
                ))
                .into_any_element(),
        );
    }
    sync_rows.push(
        h_flex()
            .w_full()
            .min_h(px(54.0))
            .px_4()
            .py_2()
            .gap_3()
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
                            .text_color(text)
                            .child("轮询周期覆盖"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("覆盖全局定时拉取间隔"),
                    ),
            )
            .child(combo_button(
                "acct-sync-interval",
                sync_interval_label,
                ACCOUNT_SYNC_INTERVAL_OPTIONS,
                form.sync_interval_minutes,
                demo_mode,
                move |val, _, cx| {
                    win_for_sync_int.update(cx, |win, cx| {
                        win.form.sync_interval_minutes = val;
                        cx.notify();
                    });
                },
            ))
            .into_any_element(),
    );
    if !is_pop3 {
        sync_rows.push(
            h_flex()
                .w_full()
                .min_h(px(54.0))
                .px_4()
                .py_2()
                .gap_3()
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
                                .text_color(text)
                                .child("下载邮件时间范围"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .child("控制本地缓存同步的历史时间跨度"),
                        ),
                )
                .child(combo_button(
                    "acct-download-window",
                    download_window_label,
                    DOWNLOAD_WINDOW_OPTIONS,
                    form.download_window_days,
                    demo_mode,
                    move |val, _, cx| {
                        win_for_dl_win.update(cx, |win, cx| {
                            win.form.download_window_days = val;
                            cx.notify();
                        });
                    },
                ))
                .into_any_element(),
        );
    }
    sync_rows.extend([
        h_flex()
            .w_full()
            .min_h(px(52.0))
            .px_4()
            .py_2()
            .gap_3()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text)
                    .child("自动清空废纸篓"),
            )
            .child(combo_button(
                "acct-auto-empty-trash",
                auto_trash_label,
                AUTO_EMPTY_DAYS_OPTIONS,
                form.auto_empty_trash_days,
                demo_mode,
                move |val, _, cx| {
                    win_for_trash_days.update(cx, |win, cx| {
                        win.form.auto_empty_trash_days = val;
                        cx.notify();
                    });
                },
            ))
            .into_any_element(),
        h_flex()
            .w_full()
            .min_h(px(52.0))
            .px_4()
            .py_2()
            .gap_3()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text)
                    .child("自动清空垃圾邮件"),
            )
            .child(combo_button(
                "acct-auto-empty-junk",
                auto_junk_label,
                AUTO_EMPTY_DAYS_OPTIONS,
                form.auto_empty_junk_days,
                demo_mode,
                move |val, _, cx| {
                    win_for_junk_days.update(cx, |win, cx| {
                        win.form.auto_empty_junk_days = val;
                        cx.notify();
                    });
                },
            ))
            .into_any_element(),
    ]);

    // 审计第 5 项：自动清空是永久删除，而历史配置里的非零天数过去从未生效过，
    // 因此第一次真正启用前必须由用户看清处理范围并明确确认（偏好开关）。
    if form.auto_empty_trash_days > 0 || form.auto_empty_junk_days > 0 {
        let confirmed = app_entity.read(cx).prefs.auto_empty_confirmed;
        sync_rows.push(
            h_flex()
                .w_full()
                .min_h(px(54.0))
                .px_4()
                .py_2()
                .gap_3()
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
                                .text_color(if confirmed { text } else { danger })
                                .child("全局自动清空确认（立即生效）"),
                        )
                        .child(div().text_xs().text_color(muted_fg).child(
                            "此开关为全局偏好（切换后立即落盘，取消账号编辑不会撤回）：开启后，所有已设置自动清空天数的账号在同步时都会永久删除移入「废纸篓」「垃圾邮件」超过设定天数的邮件，其他文件夹一概不动；服务端删除后无法恢复，确认前不会执行。",
                        )),
                )
                .child(
                    Switch::new("acct-auto-empty-confirm")
                        .checked(confirmed)
                        .disabled(demo_mode)
                        .on_click(cx.listener(|this, next: &bool, _, cx| {
                            let confirmed = *next;
                            this.app.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |prefs| {
                                    prefs.auto_empty_confirmed = confirmed;
                                });
                                cx.notify();
                            });
                            cx.notify();
                        })),
                )
                .into_any_element(),
        );
    }

    // ---- WP-06 分组 7：隐藏文件夹（Hidden Folders） ----
    let mut hidden_rows: Vec<AnyElement> = Vec::new();
    let mut all_folder_paths: Vec<(String, String)> = account_folders
        .iter()
        .map(|f| (f.name.clone(), f.path.clone()))
        .collect();
    for hp in &form.hidden_folders {
        if !all_folder_paths.iter().any(|(_, p)| p == hp) {
            all_folder_paths.push((hp.clone(), hp.clone()));
        }
    }
    if all_folder_paths.is_empty() {
        hidden_rows.push(
            div()
                .w_full()
                .px_4()
                .py_3()
                .text_xs()
                .text_color(muted_fg)
                .child(
                    "完成首次同步后可在此勾选需要从侧边栏隐藏的远端文件夹（如 [Gmail]/Important）",
                )
                .into_any_element(),
        );
    } else {
        let total_folders = all_folder_paths.len();
        let visible_limit = if total_folders > 6 && !form.hidden_folders_expanded {
            6
        } else {
            total_folders
        };
        for (idx, (fname, fpath)) in all_folder_paths.into_iter().take(visible_limit).enumerate() {
            let is_hidden = form.hidden_folders.iter().any(|p| p == &fpath);
            let win_for_hf = cx.entity();
            let path_for_toggle = fpath.clone();
            hidden_rows.push(
                h_flex()
                    .w_full()
                    .min_h(px(46.0))
                    .px_4()
                    .py_1p5()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(text)
                                    .truncate()
                                    .child(SharedString::from(fname)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .truncate()
                                    .child(SharedString::from(fpath)),
                            ),
                    )
                    .child(
                        Switch::new(("acct-hidden-folder", idx))
                            .checked(is_hidden)
                            .disabled(demo_mode)
                            .on_click(move |checked, _, cx| {
                                win_for_hf.update(cx, |win, cx| {
                                    // 审计第 7 项：与侧栏右键隐藏 / 恢复共用同一份语义，
                                    // 结果落在 `AccountConfig.hidden_folders`（唯一的生效来源），
                                    // 保存账号后完整侧栏与图标窄轨立即同步。
                                    config::set_path_hidden(
                                        &mut win.form.hidden_folders,
                                        &path_for_toggle,
                                        *checked,
                                    );
                                    cx.notify();
                                });
                            }),
                    )
                    .into_any_element(),
            );
        }
        if total_folders > 6 {
            let expanded = form.hidden_folders_expanded;
            hidden_rows.push(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_2()
                    .justify_center()
                    .child(
                        Button::new("acct-hidden-folders-toggle")
                            .ghost()
                            .compact()
                            .icon(if expanded {
                                IconName::ChevronUp
                            } else {
                                IconName::ChevronDown
                            })
                            .label(if expanded {
                                "收起文件夹列表".to_string()
                            } else {
                                format!("展开全部 {total_folders} 个文件夹")
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form.hidden_folders_expanded =
                                    !this.form.hidden_folders_expanded;
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
    }
    let hidden_folders_group = setting_group(
        "隐藏文件夹",
        Some("开启后该远端文件夹将不在主窗口侧边栏显示"),
        ACCOUNTS_CARD_MAX_WIDTH,
        hidden_rows,
        p,
    );

    if let Some(acc_id) = editing_id {
        let app_for_sync = app_entity.clone();
        sync_rows.push(
            h_flex()
                .w_full()
                .min_h(px(52.0))
                .px_4()
                .py_2()
                .gap_3()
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
                                .text_color(text)
                                .child("同步状态"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .child(SharedString::from(sync_status_text)),
                        ),
                )
                .child(
                    Button::new("acct-sync-now")
                        .outline()
                        .compact()
                        .disabled(demo_mode)
                        .icon(IconName::RefreshCw)
                        .label("立即同步")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            app_for_sync.update(cx, |app, cx| {
                                if let Some(ref w) = app.worker {
                                    app.syncing_accounts.insert(acc_id);
                                    app.account_sync_errors.remove(&acc_id);
                                    w.send(MailRequest::SyncAccount {
                                        account_id: acc_id,
                                        user_initiated: true,
                                    });
                                    cx.notify();
                                }
                            });
                        })),
                )
                .into_any_element(),
        );
    }

    let app_for_delete = app_entity.clone();
    let app_for_top_fb_close = app_entity.clone();
    let app_for_bottom_fb_close = app_entity.clone();
    let app_for_bottom_save = app_entity.clone();
    let win_for_top_err_close = cx.entity();
    let win_for_bottom_err_close = cx.entity();
    let is_new_mode = editing_id.is_none();
    let new_adv_expanded = form.new_advanced_expanded;
    let sync_group = setting_group("同步", None, ACCOUNTS_CARD_MAX_WIDTH, sync_rows, p);

    v_flex()
        .id("accounts-editor-scroll")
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
                .gap_5()
                .child(
                    v_flex()
                        .w_full()
                        .pt_1()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(render_brand_mark_for_protocol(
                            top_brand,
                            if is_jmap {
                                "JMAP"
                            } else if is_pop3 {
                                "POP3"
                            } else {
                                "IMAP"
                            },
                            56.0,
                        ))
                        .when_some(existing_account.map(|a| a.display_label()), |el, lbl| {
                            el.child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(text)
                                    .child(SharedString::from(lbl)),
                            )
                        }),
                )
                .when(panel.confirm_remove_in_editor, |el| {
                    if let Some(acc_id) = editing_id {
                        let app_del = app_for_delete.clone();
                        el.child(
                            h_flex()
                                .w_full()
                                .p_3p5()
                                .gap_3()
                                .items_center()
                                .justify_between()
                                .rounded(px(12.0))
                                .bg(danger.opacity(0.10))
                                .border_1()
                                .border_color(danger.opacity(0.5))
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(danger)
                                                .child("确定移除此邮箱账号？"),
                                        )
                                        .child(div().text_xs().text_color(muted_fg).child(
                                            "将删除本地邮件缓存、配置与凭据管理器中的密钥。",
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .flex_shrink_0()
                                        .child(
                                            Button::new("acct-remove-cancel")
                                                .outline()
                                                .compact()
                                                .label("取消")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.confirm_remove_in_editor = false;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("acct-remove-confirm")
                                                .danger()
                                                .compact()
                                                .icon(IconName::Trash)
                                                .label("确认移除")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.confirm_remove_in_editor = false;
                                                    app_del.update(cx, |app, cx| {
                                                        app.delete_account(acc_id, cx);
                                                    });
                                                })),
                                        ),
                                ),
                        )
                    } else {
                        el
                    }
                })
                .when_some(form.validation_error.as_ref(), |el, err| {
                    let win_close = win_for_top_err_close.clone();
                    el.child(render_feedback_banner(
                        false,
                        err.clone(),
                        Some((
                            ElementId::from("acct-editor-top-err-close"),
                            Rc::new(move |_, cx| {
                                win_close.update(cx, |win, cx| {
                                    win.form.validation_error = None;
                                    cx.notify();
                                });
                            }),
                        )),
                        p,
                    ))
                })
                .when_some(
                    cfg_feedback
                        .as_ref()
                        .filter(|_| form.validation_error.is_none()),
                    |el, (ok, msg)| {
                        let app_close = app_for_top_fb_close.clone();
                        let close = (!is_busy_feedback).then(|| {
                            let cb: FeedbackCloseCallback = Rc::new(move |_, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.cfg_feedback = None;
                                    cx.notify();
                                });
                            });
                            (ElementId::from("acct-editor-top-feedback-close"), cb)
                        });
                        el.child(render_feedback_banner(*ok, msg.clone(), close, p))
                    },
                )
                .when_some(storage_group, |el, sg| el.child(sg))
                .child(setting_group(
                    "邮箱账号",
                    None,
                    ACCOUNTS_CARD_MAX_WIDTH,
                    account_rows,
                    p,
                ))
                .child(setting_group(
                    "外观",
                    None,
                    ACCOUNTS_CARD_MAX_WIDTH,
                    appearance_rows,
                    p,
                ))
                .when(is_new_mode, |el| {
                    el.child(
                        h_flex()
                            .id("acct-new-advanced-toggle")
                            .w_full()
                            .px_4()
                            .py_3()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .rounded(px(12.0))
                            .bg(p.surface_raised)
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .hover(move |s| s.bg(surface.opacity(0.65)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form.new_advanced_expanded =
                                    !this.form.new_advanced_expanded;
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(text)
                                            .child("更多高级设置（可选）"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .child(if is_pop3 {
                                                "发信别名、邮件签名与同步策略"
                                            } else {
                                                "发信别名、邮件签名、特殊文件夹映射、同步策略与隐藏文件夹"
                                            }),
                                    ),
                            )
                            .child(
                                Icon::new(if new_adv_expanded {
                                    IconName::ChevronUp
                                } else {
                                    IconName::ChevronDown
                                })
                                .small()
                                .text_color(muted_fg),
                            ),
                    )
                })
                .when(!is_new_mode || new_adv_expanded, |el| {
                    el.child(aliases_group)
                        .child(signature_group)
                        .when(!is_pop3, |el| el.child(special_folders_group))
                        .child(sync_group)
                        .when(!is_pop3, |el| el.child(hidden_folders_group))
                })
                .when_some(form.validation_error.as_ref(), |el, err| {
                    let win_close = win_for_bottom_err_close.clone();
                    el.child(render_feedback_banner(
                        false,
                        err.clone(),
                        Some((
                            ElementId::from("acct-editor-bottom-err-close"),
                            Rc::new(move |_, cx| {
                                win_close.update(cx, |win, cx| {
                                    win.form.validation_error = None;
                                    cx.notify();
                                });
                            }),
                        )),
                        p,
                    ))
                })
                .when_some(
                    cfg_feedback
                        .as_ref()
                        .filter(|_| form.validation_error.is_none()),
                    |el, (ok, msg)| {
                        let app_close = app_for_bottom_fb_close.clone();
                        let close = (!is_busy_feedback).then(|| {
                            let cb: FeedbackCloseCallback = Rc::new(move |_, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.cfg_feedback = None;
                                    cx.notify();
                                });
                            });
                            (ElementId::from("acct-editor-bottom-feedback-close"), cb)
                        });
                        el.child(render_feedback_banner(*ok, msg.clone(), close, p))
                    },
                )
                .child(
                    h_flex()
                        .w_full()
                        .px_1()
                        .pb_4()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(muted_fg)
                                .child("密码与 OAuth 令牌安全保存在 Windows 凭据管理器中，本地配置仅保存非敏感设置。"),
                        )
                        .when(!demo_mode, |el| {
                            el.child(
                                Button::new("acct-editor-bottom-save")
                                    .primary()
                                    .disabled(is_saving)
                                    .icon(IconName::Check)
                                    .label(if is_saving { "保存中…" } else { "保存更改" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let busy = app_for_bottom_save
                                            .read(cx)
                                            .cfg_feedback
                                            .as_ref()
                                            .is_some_and(|(ok, msg)| {
                                                *ok && msg.as_ref() == "正在保存凭据并启动同步..."
                                            });
                                        if app_for_bottom_save.read(cx).demo_mode || busy {
                                            return;
                                        }
                                        if let Err(msg) = this.form.validate_before_save(cx) {
                                            this.form.validation_error =
                                                Some(SharedString::from(msg));
                                            cx.notify();
                                            return;
                                        }
                                        this.form.validation_error = None;
                                        let existing =
                                            app_for_bottom_save.read(cx).accounts.clone();
                                        let (cfg, imap_pwd, smtp_pwd) =
                                            this.form.collect(&existing, cx);
                                        app_for_bottom_save.update(cx, |app, cx| {
                                            app.save_account_config(
                                                cfg,
                                                imap_pwd,
                                                smtp_pwd,
                                                cx,
                                            );
                                        });
                                        cx.notify();
                                    })),
                            )
                        }),
                ),
        )
        .into_any_element()
}
