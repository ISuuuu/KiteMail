//! 偏好设置 — 通讯录源页（按需初始化 CardDAV 表单与同步状态）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, IntoElement, ParentElement,
    SharedString, Styled, Window,
};
use kitemail_mail_core::config::{self, ContactSourceEntry};
use kitemail_mail_core::{secrets, MailRequest};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, empty_row, feedback_banner, setting_group, setting_row,
    CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const CONTACT_PROVIDERS: &[(&str, &str)] = &[
    ("通用 CardDAV", "CardDAV"),
    ("iCloud 通讯录", "iCloud"),
    ("Nextcloud 通讯录", "Nextcloud"),
    ("Fastmail 通讯录", "Fastmail"),
];

pub(crate) struct ContactsSourcesTabState {
    pub(crate) provider: String,
    pub(crate) name_input: Entity<InputState>,
    pub(crate) url_input: Entity<InputState>,
    pub(crate) user_input: Entity<InputState>,
    pub(crate) password_input: Entity<InputState>,
    pub(crate) busy: bool,
    pub(crate) feedback: Option<(bool, SharedString)>,
}

impl ContactsSourcesTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        Self {
            provider: "CardDAV".to_string(),
            name_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("通讯录名称（如：工作通讯录）")),
            url_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("CardDAV 地址（如：https://contacts.icloud.com）")
            }),
            user_input: cx.new(|cx| InputState::new(window, cx).placeholder("用户名 / 邮箱")),
            password_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("密码 / 应用密码（仅存入系统凭据管理器）")
            }),
            busy: false,
            feedback: None,
        }
    }
}

impl SettingsWindow {
    pub(crate) fn ensure_contacts_sources_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut ContactsSourcesTabState {
        self.tabs
            .contacts_sources
            .get_or_insert_with(|| ContactsSourcesTabState::new(window, cx))
    }

    pub(crate) fn run_carddav_connection_test(
        &mut self,
        source: ContactSourceEntry,
        password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.contacts_sources.as_mut() else {
            return;
        };
        if tab.busy {
            return;
        }
        let source_name = source.name.clone();
        tab.busy = true;
        tab.feedback = Some((
            true,
            SharedString::from(format!("正在测试通讯录「{}」…", source.name)),
        ));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match password {
                        Some(pwd) => secrets::save_carddav_secret_bound(
                            source.id,
                            &source.server_url,
                            &source.username,
                            &pwd,
                        )?,
                        None => {
                            if secrets::load_carddav_secret_bound(
                                source.id,
                                &source.server_url,
                                &source.username,
                            )?
                            .is_none()
                            {
                                return Err("该通讯录源尚未配置密码（应用密码）".to_string());
                            }
                        }
                    }
                    let books = kitemail_mail_core::carddav::test_connection(&source)?;
                    Ok::<String, String>(match books {
                        0 => "凭据有效，但未发现可用的地址簿".to_string(),
                        n => format!("连接成功：发现 {n} 个地址簿"),
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(tab) = this.tabs.contacts_sources.as_mut() {
                    tab.busy = false;
                    tab.feedback = Some(match result {
                        Ok(msg) => (
                            true,
                            SharedString::from(format!("通讯录「{source_name}」{msg}")),
                        ),
                        Err(err) => (
                            false,
                            SharedString::from(format!("通讯录「{source_name}」连接失败：{err}")),
                        ),
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn run_carddav_sync(
        &mut self,
        source: ContactSourceEntry,
        fill_password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.contacts_sources.as_mut() else {
            return;
        };
        if tab.busy {
            return;
        }
        let source_name = source.name.clone();
        tab.busy = true;
        tab.feedback = Some((
            true,
            SharedString::from(format!("正在同步通讯录「{}」…", source.name)),
        ));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if let Some(pwd) = fill_password {
                        secrets::save_carddav_secret_bound(
                            source.id,
                            &source.server_url,
                            &source.username,
                            &pwd,
                        )?;
                    }
                    let data_dir = config::data_dir();
                    kitemail_mail_core::carddav::sync_source_in_data_dir(&source, &data_dir)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let ok = result.is_ok();
                if let Some(tab) = this.tabs.contacts_sources.as_mut() {
                    tab.busy = false;
                    tab.feedback = Some(match result {
                        Ok(msg) => (
                            true,
                            SharedString::from(format!("通讯录「{source_name}」{msg}")),
                        ),
                        Err(err) => (
                            false,
                            SharedString::from(format!("通讯录「{source_name}」同步失败：{err}")),
                        ),
                    });
                }
                if ok {
                    this.app.update(cx, |app, _| {
                        if let Some(ref w) = app.worker {
                            w.send(MailRequest::ListKnownContacts {
                                query: String::new(),
                                offset: 0,
                                limit: 500,
                                auto_collect: app.prefs.contacts_auto_collect_senders,
                            });
                        }
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub(crate) fn render_contacts_sources(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_contacts_sources_state(window, cx);
    let Some(tab) = win.tabs.contacts_sources.as_ref() else {
        return div().into_any_element();
    };
    let (prefs, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.demo_mode)
    };
    let hl = win.highlighted_row_id;

    let app_entity_for_switch = app_entity.clone();
    let collect_group = setting_group(
        "自动收集",
        None,
        CARD_MAX_WIDTH,
        vec![setting_row(
            "pref-contacts-auto-collect",
            "自动收集发件人与收件人",
            Some("开启时从邮件往来自动聚合联系人进入写信补全；关闭时补全只用手工、导入与 CardDAV 已同步联系人"),
            bool_switch(
                "sw-contacts-auto-collect",
                prefs.contacts_auto_collect_senders,
                demo_mode,
                move |val, _, cx| {
                    app_entity_for_switch.update(cx, |app, cx| {
                        app.mutate_preferences(cx, |prefs| {
                            prefs.contacts_auto_collect_senders = val;
                        });
                        if let Some(ref w) = app.worker {
                            w.send(MailRequest::ListKnownContacts {
                                query: String::new(),
                                offset: 0,
                                limit: 500,
                                auto_collect: val,
                            });
                        }
                    });
                },
            ),
            demo_mode,
            hl == Some("pref-contacts-auto-collect"),
            p,
        )],
        p,
    );

    let mut rows: Vec<AnyElement> = Vec::new();
    if prefs.contact_sources.is_empty() {
        rows.push(empty_row("尚未添加外部 CardDAV 通讯录源。", p));
    } else {
        for (idx, src) in prefs.contact_sources.iter().enumerate() {
            let app_tog = app_entity.clone();
            let app_del = app_entity.clone();
            let src_for_test = src.clone();
            let src_for_sync = src.clone();
            let id = src.id;
            let sub = format!("{} · {} ({})", src.provider, src.server_url, src.username);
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
                                    .child(SharedString::from(src.name.clone())),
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
                                Button::new(("cs-test", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode || tab.busy)
                                    .label("测试连接")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_carddav_connection_test(
                                            src_for_test.clone(),
                                            None,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new(("cs-sync", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode || tab.busy)
                                    .label("立即同步")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_carddav_sync(src_for_sync.clone(), None, cx);
                                    })),
                            )
                            .child(
                                Switch::new(("cs-sw", idx))
                                    .checked(src.enabled)
                                    .disabled(demo_mode)
                                    .on_click(cx.listener(move |_, checked, _, cx| {
                                        let checked = *checked;
                                        app_tog.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |prefs| {
                                                if let Some(s) = prefs
                                                    .contact_sources
                                                    .iter_mut()
                                                    .find(|x| x.id == id)
                                                {
                                                    s.enabled = checked;
                                                }
                                            });
                                        });
                                    })),
                            )
                            .child(
                                Button::new(("cs-del", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode || tab.busy)
                                    .icon(IconName::Trash)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let tab = this.ensure_contacts_sources_state(window, cx);
                                        if tab.busy {
                                            return;
                                        }
                                        let save_err = app_del.update(cx, |app, cx| {
                                            app.try_mutate_preferences(cx, |prefs| {
                                                prefs.contact_sources.retain(|x| x.id != id);
                                            })
                                            .err()
                                        });
                                        let tab = this.ensure_contacts_sources_state(window, cx);
                                        if let Some(err) = save_err {
                                            tab.feedback = Some((
                                                false,
                                                SharedString::from(format!(
                                                    "删除通讯录源失败：{err}"
                                                )),
                                            ));
                                            cx.notify();
                                            return;
                                        }
                                        tab.busy = true;
                                        tab.feedback = Some((
                                            true,
                                            SharedString::from("正在删除通讯录源与本地缓存…"),
                                        ));
                                        cx.notify();
                                        let app_after = app_del.clone();
                                        cx.spawn(async move |this, cx| {
                                            let cleanup = cx
                                                .background_executor()
                                                .spawn(async move {
                                                    let secret_res =
                                                        secrets::delete_carddav_secret(id);
                                                    let cache_res = kitemail_mail_core::carddav::delete_source_local_cache(
                                                        id,
                                                        &config::data_dir(),
                                                    );
                                                    (secret_res, cache_res)
                                                })
                                                .await;
                                            let _ = this.update(cx, |this, cx| {
                                                if let Some(tab) =
                                                    this.tabs.contacts_sources.as_mut()
                                                {
                                                    tab.busy = false;
                                                    tab.feedback = Some(match cleanup {
                                                        (Ok(()), Ok(_)) => (
                                                            true,
                                                            SharedString::from(
                                                                "已删除 CardDAV 通讯录源及本地缓存",
                                                            ),
                                                        ),
                                                        (Err(e), _) => (
                                                            false,
                                                            SharedString::from(format!(
                                                                "已移除配置，但清理凭据失败：{e}"
                                                            )),
                                                        ),
                                                        (_, Err(e)) => (
                                                            false,
                                                            SharedString::from(format!(
                                                                "已移除配置，但清理本地缓存失败：{e}"
                                                            )),
                                                        ),
                                                    });
                                                }
                                                app_after.update(cx, |app, _| {
                                                    if let Some(ref w) = app.worker {
                                                        w.send(MailRequest::ListKnownContacts {
                                                            query: String::new(),
                                                            offset: 0,
                                                            limit: 500,
                                                            auto_collect: app
                                                                .prefs
                                                                .contacts_auto_collect_senders,
                                                        });
                                                    }
                                                });
                                                cx.notify();
                                            });
                                        })
                                        .detach();
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
        }
    }

    let (provider_lbl, provider_cur) = CONTACT_PROVIDERS
        .iter()
        .find(|(_, v)| *v == tab.provider)
        .copied()
        .unwrap_or(("通用 CardDAV", "CardDAV"));
    let win_cs = cx.entity();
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
                    .child(combo_button(
                        "cb-cs-provider",
                        provider_lbl,
                        CONTACT_PROVIDERS,
                        provider_cur,
                        demo_mode,
                        move |val, _, cx| {
                            win_cs.update(cx, |w, cx| {
                                if let Some(tab) = w.tabs.contacts_sources.as_mut() {
                                    tab.provider = val.to_string();
                                }
                                cx.notify();
                            });
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.name_input).cleanable(true)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.url_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.user_input).cleanable(true)),
                    )
                    .child(div().flex_1().child(Input::new(&tab.password_input))),
            )
            .child(
                h_flex().w_full().gap_2().items_center().child(
                    Button::new("cs-add-btn")
                        .primary()
                        .compact()
                        .disabled(demo_mode || tab.busy)
                        .icon(IconName::Plus)
                        .label("添加源")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let tab = this.ensure_contacts_sources_state(window, cx);
                            let name = tab.name_input.read(cx).value().trim().to_string();
                            let url = tab.url_input.read(cx).value().trim().to_string();
                            if name.is_empty() || url.is_empty() {
                                tab.feedback =
                                    Some((false, "请填写通讯录名称与 CardDAV 地址".into()));
                                cx.notify();
                                return;
                            }
                            let user = tab.user_input.read(cx).value().trim().to_string();
                            let password = tab.password_input.read(cx).value().trim().to_string();
                            let provider = tab.provider.clone();
                            let mut new_source = None;
                            let save_err = app_add.update(cx, |app, cx| {
                                app.try_mutate_preferences(cx, |prefs| {
                                    let next_id = prefs
                                        .contact_sources
                                        .iter()
                                        .map(|s| s.id)
                                        .max()
                                        .unwrap_or(0)
                                        + 1;
                                    let source = ContactSourceEntry {
                                        id: next_id,
                                        provider,
                                        name,
                                        server_url: url,
                                        username: user,
                                        enabled: true,
                                    };
                                    new_source = Some(source.clone());
                                    prefs.contact_sources.push(source);
                                })
                                .err()
                            });
                            let tab = this.ensure_contacts_sources_state(window, cx);
                            if let Some(err) = save_err {
                                tab.feedback = Some((
                                    false,
                                    SharedString::from(format!("添加 CardDAV 通讯录源失败：{err}")),
                                ));
                                cx.notify();
                                return;
                            }
                            let name_in = tab.name_input.clone();
                            let url_in = tab.url_input.clone();
                            let user_in = tab.user_input.clone();
                            let pwd_in = tab.password_input.clone();
                            name_in.update(cx, |s, cx| s.set_value("", window, cx));
                            url_in.update(cx, |s, cx| s.set_value("", window, cx));
                            user_in.update(cx, |s, cx| s.set_value("", window, cx));
                            pwd_in.update(cx, |s, cx| s.set_value("", window, cx));
                            if let Some(source) = new_source {
                                let secret = (!password.is_empty()).then_some(password);
                                this.run_carddav_connection_test(source, secret, cx);
                            } else {
                                this.ensure_contacts_sources_state(window, cx).feedback =
                                    Some((true, "已保存 CardDAV 通讯录源".into()));
                                cx.notify();
                            }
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
        .child(collect_group)
        .child(setting_group(
            "远程通讯录源（CardDAV）",
            None,
            CARD_MAX_WIDTH,
            rows,
            p,
        ))
        .into_any_element()
}
