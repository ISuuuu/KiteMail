//! 偏好设置 — 通讯录源页（按需初始化 CardDAV 表单与同步状态）。

use std::collections::BTreeMap;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{h_flex, v_flex, Disableable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::config::{self, ContactSourceEntry};
use kitemail_mail_core::secrets;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, empty_state_row, inline_confirm_bar, labeled_field,
    request_reveal_scroll, setting_group, setting_row, status_badge, take_reveal_scroll_anchor,
    BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const CONTACT_PROVIDERS: &[(&str, &str)] = &[
    ("通用 CardDAV", "CardDAV"),
    ("iCloud 通讯录", "iCloud"),
    ("Nextcloud 通讯录", "Nextcloud"),
    ("Fastmail 通讯录", "Fastmail"),
];

fn recommended_url_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "iCloud" => Some("https://contacts.icloud.com"),
        "Fastmail" => Some("https://carddav.fastmail.com"),
        _ => None,
    }
}

fn next_url_on_provider_change(current_url: &str, new_provider: &str) -> Option<&'static str> {
    let trimmed = current_url.trim().trim_end_matches('/');
    let is_empty_or_preset = trimmed.is_empty()
        || CONTACT_PROVIDERS
            .iter()
            .filter_map(|(_, provider)| recommended_url_for_provider(provider))
            .any(|preset| trimmed.eq_ignore_ascii_case(preset));
    if !is_empty_or_preset {
        return None;
    }
    let next = recommended_url_for_provider(new_provider).unwrap_or("");
    if trimmed.eq_ignore_ascii_case(next) {
        None
    } else {
        Some(next)
    }
}

fn url_hint_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "Nextcloud" => Some(
            "路径格式：https://域名/remote.php/dav/ 或 .../addressbooks/users/用户名/contacts/",
        ),
        _ => None,
    }
}

fn validate_new_contact_source(
    name: &str,
    url: &str,
    user: &str,
    password: &str,
) -> Result<(String, String, String, String), String> {
    let name = name.trim().to_string();
    let url = url.trim();
    let user = user.trim().to_string();
    let password = password.trim().to_string();
    if name.is_empty() || url.is_empty() || user.is_empty() || password.is_empty() {
        return Err("请填写通讯录名称、CardDAV 地址、用户名与密码".to_string());
    }
    let (normalized_url, _) = kitemail_mail_core::carddav::validate_server_url(url)?;
    Ok((name, normalized_url, user, password))
}

fn validate_edit_contact_source(
    name: &str,
    url: &str,
    user: &str,
    password: &str,
) -> Result<(String, String, String, Option<String>), String> {
    let name = name.trim().to_string();
    let url = url.trim();
    let user = user.trim().to_string();
    let password = password.trim().to_string();
    if name.is_empty() || url.is_empty() || user.is_empty() {
        return Err("请填写通讯录名称、CardDAV 地址与用户名".to_string());
    }
    let (normalized_url, _) = kitemail_mail_core::carddav::validate_server_url(url)?;
    let secret = (!password.is_empty()).then_some(password);
    Ok((name, normalized_url, user, secret))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContactsBusyOp {
    TestForm,
    TestSource(u32),
    SyncSource(u32),
    SaveEdit(u32),
    DeleteSource(u32),
}

pub(crate) struct ContactsSourcesTabState {
    pub(crate) provider: String,
    pub(crate) name_input: Entity<InputState>,
    pub(crate) url_input: Entity<InputState>,
    pub(crate) user_input: Entity<InputState>,
    pub(crate) password_input: Entity<InputState>,
    pub(crate) editing_id: Option<u32>,
    pub(crate) edit_name_input: Entity<InputState>,
    pub(crate) edit_url_input: Entity<InputState>,
    pub(crate) edit_user_input: Entity<InputState>,
    pub(crate) edit_password_input: Entity<InputState>,
    pub(crate) pending_delete_id: Option<u32>,
    pub(crate) status: BTreeMap<u32, (bool, SharedString)>,
    pub(crate) busy: bool,
    pub(crate) busy_op: Option<ContactsBusyOp>,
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
            editing_id: None,
            edit_name_input: cx.new(|cx| InputState::new(window, cx).placeholder("通讯录名称")),
            edit_url_input: cx.new(|cx| InputState::new(window, cx).placeholder("CardDAV 地址")),
            edit_user_input: cx.new(|cx| InputState::new(window, cx).placeholder("用户名 / 邮箱")),
            edit_password_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("新密码（留空则保留原密码）")
            }),
            pending_delete_id: None,
            status: BTreeMap::new(),
            busy: false,
            busy_op: None,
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

    /// 添加前测试未保存 CardDAV 表单：只验证地址与鉴权并枚举地址簿，不落库也不写入凭据管理器。
    pub(crate) fn test_carddav_form_connection(
        &mut self,
        server_url: String,
        username: String,
        password: String,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.contacts_sources.as_mut() else {
            return;
        };
        if tab.busy {
            return;
        }
        tab.busy = true;
        tab.busy_op = Some(ContactsBusyOp::TestForm);
        self.push_feedback_toast("pref-contacts-sources", true, "正在测试 CardDAV 连接…", cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let (normalized_url, _) =
                        kitemail_mail_core::carddav::validate_server_url(&server_url)?;
                    kitemail_mail_core::carddav::verify_credentials(
                        &normalized_url,
                        &username,
                        &password,
                    )?;
                    let books = kitemail_mail_core::carddav::discover_addressbooks(
                        &normalized_url,
                        &username,
                        &password,
                    )?;
                    Ok::<String, String>(match books.len() {
                        0 => "凭据有效，但未发现可用的地址簿".to_string(),
                        n => format!("连接成功：发现 {n} 个地址簿"),
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let mut feedback = None;
                if let Some(tab) = this.tabs.contacts_sources.as_mut() {
                    tab.busy = false;
                    tab.busy_op = None;
                    feedback = Some(match result {
                        Ok(msg) => (true, msg),
                        Err(err) => (false, format!("连接失败：{err}")),
                    });
                }
                if let Some((ok, msg)) = feedback {
                    this.push_feedback_toast("pref-contacts-sources", ok, msg, cx);
                }
                cx.notify();
            });
        })
        .detach();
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
        let source_id = source.id;
        let source_name = source.name.clone();
        tab.busy = true;
        tab.busy_op = Some(ContactsBusyOp::TestSource(source_id));
        tab.status
            .insert(source_id, (true, SharedString::from("正在测试连接…")));
        let start_msg = format!("正在测试通讯录「{}」…", source.name);
        self.push_feedback_toast("pref-contacts-sources", true, start_msg, cx);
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
                let mut feedback = None;
                if let Some(tab) = this.tabs.contacts_sources.as_mut() {
                    tab.busy = false;
                    tab.busy_op = None;
                    match result {
                        Ok(msg) => {
                            tab.status
                                .insert(source_id, (true, SharedString::from(msg.clone())));
                            feedback = Some((true, format!("通讯录「{source_name}」{msg}")));
                        }
                        Err(err) => {
                            tab.status
                                .insert(source_id, (false, SharedString::from(err.clone())));
                            feedback =
                                Some((false, format!("通讯录「{source_name}」连接失败：{err}")));
                        }
                    }
                }
                if let Some((ok, msg)) = feedback {
                    this.push_feedback_toast("pref-contacts-sources", ok, msg, cx);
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
        let source_id = source.id;
        let source_name = source.name.clone();
        tab.busy = true;
        tab.busy_op = Some(ContactsBusyOp::SyncSource(source_id));
        tab.status
            .insert(source_id, (true, SharedString::from("正在同步…")));
        let start_msg = format!("正在同步通讯录「{}」…", source.name);
        self.push_feedback_toast("pref-contacts-sources", true, start_msg, cx);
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
                let mut feedback = None;
                if let Some(tab) = this.tabs.contacts_sources.as_mut() {
                    tab.busy = false;
                    tab.busy_op = None;
                    match result {
                        Ok(msg) => {
                            tab.status
                                .insert(source_id, (true, SharedString::from(msg.clone())));
                            feedback = Some((true, format!("通讯录「{source_name}」{msg}")));
                        }
                        Err(err) => {
                            tab.status
                                .insert(source_id, (false, SharedString::from(err.clone())));
                            feedback =
                                Some((false, format!("通讯录「{source_name}」同步失败：{err}")));
                        }
                    }
                }
                if let Some((ok, msg)) = feedback {
                    this.push_feedback_toast("pref-contacts-sources", ok, msg, cx);
                }
                if ok {
                    this.app.update(cx, |app, _| {
                        app.send_known_contacts_request(
                            String::new(),
                            app.prefs.contacts_auto_collect_senders,
                        );
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn start_edit_contact_source(
        &mut self,
        source: &ContactSourceEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_contacts_sources_state(window, cx);
        if tab.busy {
            return;
        }
        tab.editing_id = Some(source.id);
        tab.pending_delete_id = None;
        let name_in = tab.edit_name_input.clone();
        let url_in = tab.edit_url_input.clone();
        let user_in = tab.edit_user_input.clone();
        let pwd_in = tab.edit_password_input.clone();
        name_in.update(cx, |s, cx| s.set_value(source.name.clone(), window, cx));
        url_in.update(cx, |s, cx| {
            s.set_value(source.server_url.clone(), window, cx)
        });
        user_in.update(cx, |s, cx| s.set_value(source.username.clone(), window, cx));
        pwd_in.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    pub(crate) fn cancel_edit_contact_source(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_contacts_sources_state(window, cx);
        if tab.busy {
            return;
        }
        tab.editing_id = None;
        let pwd_in = tab.edit_password_input.clone();
        pwd_in.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    pub(crate) fn save_edit_contact_source(
        &mut self,
        old_source: ContactSourceEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_contacts_sources_state(window, cx);
        if tab.busy {
            return;
        }
        let raw_name = tab.edit_name_input.read(cx).value().to_string();
        let raw_url = tab.edit_url_input.read(cx).value().to_string();
        let raw_user = tab.edit_user_input.read(cx).value().to_string();
        let raw_pwd = tab.edit_password_input.read(cx).value().to_string();
        let (new_name, new_url, new_user, new_secret) =
            match validate_edit_contact_source(&raw_name, &raw_url, &raw_user, &raw_pwd) {
                Ok(v) => v,
                Err(msg) => {
                    self.push_feedback_toast("pref-contacts-sources", false, msg, cx);
                    return;
                }
            };

        let source_id = old_source.id;
        let old_url = old_source.server_url.clone();
        let old_user = old_source.username.clone();
        let endpoint_changed = new_url
            != kitemail_mail_core::carddav::normalize_server_url(&old_url)
            || new_user != old_user.trim();
        let had_new_secret = new_secret.is_some();

        tab.busy = true;
        tab.busy_op = Some(ContactsBusyOp::SaveEdit(source_id));
        self.push_feedback_toast(
            "pref-contacts-sources",
            true,
            format!("正在保存通讯录「{new_name}」…"),
            cx,
        );
        cx.notify();

        let url_for_bg = new_url.clone();
        let user_for_bg = new_user.clone();
        cx.spawn(async move |this, cx| {
            let secret_res = cx
                .background_executor()
                .spawn(async move {
                    if let Some(pwd) = new_secret {
                        secrets::save_carddav_secret_bound(
                            source_id,
                            &url_for_bg,
                            &user_for_bg,
                            &pwd,
                        )?;
                    } else if endpoint_changed {
                        let existing =
                            secrets::load_carddav_secret_bound(source_id, &old_url, &old_user)?
                                .ok_or_else(|| "修改服务器地址或用户名时请填写密码".to_string())?;
                        secrets::save_carddav_secret_bound(
                            source_id,
                            &url_for_bg,
                            &user_for_bg,
                            &existing,
                        )?;
                    }
                    Ok::<(), String>(())
                })
                .await;

            let clear_handle = this
                .update(cx, |this, cx| {
                    if let Err(err) = secret_res {
                        if let Some(tab) = this.tabs.contacts_sources.as_mut() {
                            tab.busy = false;
                            tab.busy_op = None;
                        }
                        this.push_feedback_toast(
                            "pref-contacts-sources",
                            false,
                            format!("保存通讯录源凭据失败：{err}"),
                            cx,
                        );
                        cx.notify();
                        return None;
                    }

                    let mut found = false;
                    let save_err = this.app.update(cx, |app, cx| {
                        let res = app.try_mutate_preferences(cx, |prefs| {
                            if let Some(s) =
                                prefs.contact_sources.iter_mut().find(|x| x.id == source_id)
                            {
                                s.name = new_name.clone();
                                s.server_url = new_url.clone();
                                s.username = new_user.clone();
                                found = true;
                            }
                        });
                        if res.is_ok() && found {
                            app.send_known_contacts_request(
                                String::new(),
                                app.prefs.contacts_auto_collect_senders,
                            );
                        }
                        res.err()
                    });

                    let handle = this.window_handle;
                    let mut feedback = None;
                    let pwd_in = if let Some(tab) = this.tabs.contacts_sources.as_mut() {
                        tab.busy = false;
                        tab.busy_op = None;
                        if let Some(err) = save_err {
                            feedback = Some((false, format!("保存通讯录源失败：{err}")));
                            None
                        } else {
                            if !found {
                                tab.editing_id = None;
                                feedback =
                                    Some((false, "该通讯录源已被删除，无法保存修改".to_string()));
                            } else {
                                tab.editing_id = None;
                                if endpoint_changed || had_new_secret {
                                    tab.status.remove(&source_id);
                                }
                                feedback = Some((true, format!("已更新通讯录源「{new_name}」")));
                            }
                            Some(tab.edit_password_input.clone())
                        }
                    } else {
                        None
                    };
                    if let Some((ok, msg)) = feedback {
                        this.push_feedback_toast("pref-contacts-sources", ok, msg, cx);
                    }
                    cx.notify();
                    pwd_in.map(|input| (handle, input))
                })
                .ok()
                .flatten();

            if let Some((handle, pwd_in)) = clear_handle {
                let _ = handle.update(cx, |_, window, cx| {
                    pwd_in.update(cx, |s, cx| s.set_value("", window, cx));
                });
            }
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
                        app.send_known_contacts_request(String::new(), val);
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
        rows.push(empty_state_row(
            IconName::BookOpen,
            "尚未添加外部 CardDAV 通讯录源",
            Some("可在下方添加 iCloud、Nextcloud、Fastmail 或通用 CardDAV 源"),
            p,
        ));
    } else {
        for (idx, src) in prefs.contact_sources.iter().enumerate() {
            let app_tog = app_entity.clone();
            let app_del = app_entity.clone();
            let src_for_test = src.clone();
            let src_for_sync = src.clone();
            let src_for_edit = src.clone();
            let src_for_edit_save = src.clone();
            let id = src.id;
            let is_editing = tab.editing_id == Some(id);
            if is_editing {
                let edit_url_hint = url_hint_for_provider(&src.provider);
                rows.push(
                    v_flex()
                        .w_full()
                        .px_4()
                        .py_3p5()
                        .gap_3()
                        .bg(p.accent.opacity(0.06))
                        .child(h_flex().w_full().items_center().justify_between().child(
                            status_badge(
                                format!("正在编辑 · {}", src.provider),
                                BadgeTone::Accent,
                                p,
                            ),
                        ))
                        .child(
                            h_flex()
                                .w_full()
                                .gap_3()
                                .items_start()
                                .child(labeled_field(
                                    "通讯录名称",
                                    None,
                                    Input::new(&tab.edit_name_input)
                                        .cleanable(true)
                                        .into_any_element(),
                                    p,
                                ))
                                .child(labeled_field(
                                    "CardDAV 地址",
                                    edit_url_hint,
                                    Input::new(&tab.edit_url_input)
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
                                    "用户名 / 邮箱",
                                    None,
                                    Input::new(&tab.edit_user_input)
                                        .cleanable(true)
                                        .into_any_element(),
                                    p,
                                ))
                                .child(labeled_field(
                                    "密码 / 应用密码",
                                    Some("留空则保留原密码"),
                                    Input::new(&tab.edit_password_input)
                                        .mask_toggle()
                                        .cleanable(true)
                                        .into_any_element(),
                                    p,
                                )),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .justify_end()
                                .gap_2()
                                .items_center()
                                .child(
                                    Button::new(("cs-edit-cancel", idx))
                                        .outline()
                                        .compact()
                                        .disabled(tab.busy)
                                        .label("取消")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel_edit_contact_source(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("cs-edit-save", idx))
                                        .primary()
                                        .compact()
                                        .disabled(demo_mode || tab.busy)
                                        .icon(IconName::Check)
                                        .label("保存")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.save_edit_contact_source(
                                                src_for_edit_save.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                        .into_any_element(),
                );
                continue;
            }
            let sub = format!("{} · {} ({})", src.provider, src.server_url, src.username);
            let status = tab.status.get(&id).cloned();
            let is_testing_row = tab.busy && tab.busy_op == Some(ContactsBusyOp::TestSource(id));
            let is_syncing_row = tab.busy && tab.busy_op == Some(ContactsBusyOp::SyncSource(id));
            let is_pending_delete = tab.pending_delete_id == Some(id);
            let reveal_id = format!("cs-del-confirm-{id}");
            let src_name_del = src.name.clone();
            let win_del_cancel = cx.entity();
            let win_del_confirm = cx.entity();

            rows.push(
                v_flex()
                    .w_full()
                    .px_4()
                    .py_2p5()
                    .gap_2()
                    .when(is_pending_delete, |el| el.bg(p.danger.opacity(0.03)))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .when(!src.enabled, |el| el.opacity(0.6))
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if src.enabled {
                                                        p.text
                                                    } else {
                                                        p.text_muted
                                                    })
                                                    .child(SharedString::from(src.name.clone())),
                                            )
                                            .child(status_badge(
                                                if src.enabled { "已启用" } else { "已停用" },
                                                if src.enabled {
                                                    BadgeTone::Success
                                                } else {
                                                    BadgeTone::Muted
                                                },
                                                p,
                                            ))
                                            .when(is_testing_row, |row| {
                                                row.child(status_badge(
                                                    "测试中…",
                                                    BadgeTone::Warning,
                                                    p,
                                                ))
                                            })
                                            .when(is_syncing_row, |row| {
                                                row.child(status_badge(
                                                    "同步中…",
                                                    BadgeTone::Warning,
                                                    p,
                                                ))
                                            })
                                            .when_some(
                                                if is_testing_row || is_syncing_row {
                                                    None
                                                } else {
                                                    status.as_ref()
                                                },
                                                |row, (ok, _)| {
                                                    row.child(status_badge(
                                                        if *ok { "已连接" } else { "异常" },
                                                        if *ok {
                                                            BadgeTone::Accent
                                                        } else {
                                                            BadgeTone::Danger
                                                        },
                                                        p,
                                                    ))
                                                },
                                            ),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child(SharedString::from(sub)),
                                    )
                                    .when_some(status, |row, (ok, msg)| {
                                        row.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_xs()
                                                .text_color(if ok { p.accent } else { p.danger })
                                                .child(msg),
                                        )
                                    }),
                            )
                            .child(
                                v_flex()
                                    .flex_shrink_0()
                                    .items_end()
                                    .gap_1p5()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                Button::new(("cs-test", idx))
                                                    .outline()
                                                    .compact()
                                                    .xsmall()
                                                    .disabled(demo_mode || tab.busy)
                                                    .label(if is_testing_row {
                                                        "测试中…"
                                                    } else {
                                                        "测试连接"
                                                    })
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
                                                    .outline()
                                                    .compact()
                                                    .xsmall()
                                                    .disabled(demo_mode || tab.busy)
                                                    .label(if is_syncing_row {
                                                        "同步中…"
                                                    } else {
                                                        "立即同步"
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.run_carddav_sync(
                                                            src_for_sync.clone(),
                                                            None,
                                                            cx,
                                                        );
                                                    })),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                Switch::new(("cs-sw", idx))
                                                    .checked(src.enabled)
                                                    .disabled(demo_mode)
                                                    .on_click(cx.listener(
                                                        move |_, checked, _, cx| {
                                                            let checked = *checked;
                                                            app_tog.update(cx, |app, cx| {
                                                                app.mutate_preferences(
                                                                    cx,
                                                                    |prefs| {
                                                                        if let Some(s) = prefs
                                                                            .contact_sources
                                                                            .iter_mut()
                                                                            .find(|x| x.id == id)
                                                                        {
                                                                            s.enabled = checked;
                                                                        }
                                                                    },
                                                                );
                                                                app.send_known_contacts_request(
                                                                    String::new(),
                                                                    app.prefs
                                                                        .contacts_auto_collect_senders,
                                                                );
                                                            });
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("cs-edit", idx))
                                                    .ghost()
                                                    .compact()
                                                    .xsmall()
                                                    .disabled(demo_mode || tab.busy)
                                                    .icon(IconName::Pencil)
                                                    .tooltip("编辑")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.start_edit_contact_source(
                                                                &src_for_edit,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("cs-del", idx))
                                                    .ghost()
                                                    .compact()
                                                    .xsmall()
                                                    .disabled(demo_mode || tab.busy)
                                                    .icon(IconName::Trash)
                                                    .tooltip("删除")
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        let tab = this
                                                            .ensure_contacts_sources_state(
                                                                window, cx,
                                                            );
                                                        if tab.busy {
                                                            return;
                                                        }
                                                        let next = if tab.pending_delete_id == Some(id) {
                                                            None
                                                        } else {
                                                            Some(id)
                                                        };
                                                        tab.pending_delete_id = next;
                                                        if next.is_some() {
                                                            request_reveal_scroll(format!(
                                                                "cs-del-confirm-{id}"
                                                            ));
                                                        }
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            ),
                    )
                    .when(is_pending_delete, |el| {
                        let src_name_for_msg = src_name_del.clone();
                        el.child(
                            div()
                                .id(("cs-del-confirm-anchor", id))
                                .w_full()
                                .anchor_scroll(take_reveal_scroll_anchor(&reveal_id))
                                .child(inline_confirm_bar(
                            "cs-del-confirm",
                            format!(
                                "确定删除通讯录源「{}」？将同时清除已保存凭据与本地同步缓存。",
                                src_name_for_msg
                            ),
                            "确认删除",
                            move |_, cx| {
                                win_del_cancel.update(cx, |w, cx| {
                                    if let Some(tab) = w.tabs.contacts_sources.as_mut() {
                                        tab.pending_delete_id = None;
                                    }
                                    cx.notify();
                                });
                            },
                            move |window, cx| {
                                win_del_confirm.update(cx, |this, cx| {
                                    let tab = this.ensure_contacts_sources_state(window, cx);
                                    if tab.busy {
                                        return;
                                    }
                                    tab.pending_delete_id = None;
                                    let save_err = app_del.update(cx, |app, cx| {
                                        app.try_mutate_preferences(cx, |prefs| {
                                            prefs.contact_sources.retain(|x| x.id != id);
                                        })
                                        .err()
                                    });
                                    let tab = this.ensure_contacts_sources_state(window, cx);
                                    if let Some(err) = save_err {
                                        let msg = format!("删除通讯录源失败：{err}");
                                        this.push_feedback_toast(
                                            "pref-contacts-sources",
                                            false,
                                            msg,
                                            cx,
                                        );
                                        cx.notify();
                                        return;
                                    }
                                    if tab.editing_id == Some(id) {
                                        tab.editing_id = None;
                                    }
                                    tab.status.remove(&id);
                                    tab.busy = true;
                                    tab.busy_op = Some(ContactsBusyOp::DeleteSource(id));
                                    this.push_feedback_toast(
                                        "pref-contacts-sources",
                                        true,
                                        "正在删除通讯录源与本地缓存…",
                                        cx,
                                    );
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
                                            let mut feedback = None;
                                            if let Some(tab) =
                                                this.tabs.contacts_sources.as_mut()
                                            {
                                                tab.busy = false;
                                                tab.busy_op = None;
                                                feedback = Some(match cleanup {
                                                    (Ok(()), Ok(_)) => (
                                                        true,
                                                        "已删除 CardDAV 通讯录源及本地缓存".to_string(),
                                                    ),
                                                    (Err(e), _) => (
                                                        false,
                                                        format!("已移除配置，但清理凭据失败：{e}"),
                                                    ),
                                                    (_, Err(e)) => (
                                                        false,
                                                        format!("已移除配置，但清理本地缓存失败：{e}"),
                                                    ),
                                                });
                                            }
                                            if let Some((ok, msg)) = feedback {
                                                this.push_feedback_toast(
                                                    "pref-contacts-sources",
                                                    ok,
                                                    msg,
                                                    cx,
                                                );
                                            }
                                            app_after.update(cx, |app, _| {
                                                app.send_known_contacts_request(
                                                    String::new(),
                                                    app.prefs.contacts_auto_collect_senders,
                                                );
                                            });
                                            cx.notify();
                                        });
                                    })
                                    .detach();
                                });
                            },
                            p,
                        )))
                    })
                    .into_any_element(),
            );
        }
    }

    let (provider_lbl, provider_cur) = CONTACT_PROVIDERS
        .iter()
        .find(|(_, v)| *v == tab.provider)
        .copied()
        .unwrap_or(("通用 CardDAV", "CardDAV"));
    let url_hint = url_hint_for_provider(&tab.provider);
    let is_testing_form = tab.busy && tab.busy_op == Some(ContactsBusyOp::TestForm);
    let win_cs = cx.entity();
    let app_add = app_entity.clone();
    let add_form = v_flex()
        .w_full()
        .px_4()
        .py_3p5()
        .gap_3()
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .items_start()
                .child(labeled_field(
                    "服务提供商",
                    None,
                    combo_button(
                        "cb-cs-provider",
                        provider_lbl,
                        CONTACT_PROVIDERS,
                        provider_cur,
                        demo_mode,
                        move |val, window, cx| {
                            let prefill = win_cs.update(cx, |w, cx| {
                                if let Some(tab) = w.tabs.contacts_sources.as_mut() {
                                    tab.provider = val.to_string();
                                    let current_url = tab.url_input.read(cx).value().to_string();
                                    let next_url = next_url_on_provider_change(&current_url, val);
                                    cx.notify();
                                    next_url.map(|u| (tab.url_input.clone(), u))
                                } else {
                                    None
                                }
                            });
                            if let Some((url_in, url)) = prefill {
                                url_in.update(cx, |s, cx| s.set_value(url, window, cx));
                            }
                        },
                    ),
                    p,
                ))
                .child(labeled_field(
                    "通讯录名称",
                    None,
                    Input::new(&tab.name_input)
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
                    "CardDAV 地址",
                    url_hint,
                    Input::new(&tab.url_input)
                        .cleanable(true)
                        .into_any_element(),
                    p,
                ))
                .child(labeled_field(
                    "用户名 / 邮箱",
                    None,
                    Input::new(&tab.user_input)
                        .cleanable(true)
                        .into_any_element(),
                    p,
                )),
        )
        .child(
            h_flex().w_full().gap_3().items_start().child(labeled_field(
                "密码 / 应用密码",
                Some("仅加密保存于系统凭据管理器"),
                Input::new(&tab.password_input)
                    .mask_toggle()
                    .cleanable(true)
                    .into_any_element(),
                p,
            )),
        )
        .child(
            h_flex()
                .w_full()
                .justify_end()
                .gap_2()
                .items_center()
                .child(
                    Button::new("cs-form-test-btn")
                        .outline()
                        .compact()
                        .disabled(demo_mode || tab.busy)
                        .label(if is_testing_form {
                            "测试中…"
                        } else {
                            "测试连接"
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let tab = this.ensure_contacts_sources_state(window, cx);
                            if tab.busy {
                                return;
                            }
                            let raw_url = tab.url_input.read(cx).value().trim().to_string();
                            let user = tab.user_input.read(cx).value().trim().to_string();
                            let password = tab.password_input.read(cx).value().trim().to_string();
                            if raw_url.is_empty() || user.is_empty() || password.is_empty() {
                                this.push_feedback_toast(
                                    "pref-contacts-sources",
                                    false,
                                    "请先填写 CardDAV 地址、用户名与密码",
                                    cx,
                                );
                                return;
                            }
                            let normalized_url =
                                match kitemail_mail_core::carddav::validate_server_url(&raw_url) {
                                    Ok((u, _)) => u,
                                    Err(err) => {
                                        this.push_feedback_toast(
                                            "pref-contacts-sources",
                                            false,
                                            err,
                                            cx,
                                        );
                                        return;
                                    }
                                };
                            this.test_carddav_form_connection(normalized_url, user, password, cx);
                        })),
                )
                .child(
                    Button::new("cs-add-btn")
                        .primary()
                        .compact()
                        .disabled(demo_mode || tab.busy)
                        .icon(IconName::Plus)
                        .label("添加源")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let tab = this.ensure_contacts_sources_state(window, cx);
                            let raw_name = tab.name_input.read(cx).value().to_string();
                            let raw_url = tab.url_input.read(cx).value().to_string();
                            let raw_user = tab.user_input.read(cx).value().to_string();
                            let raw_password = tab.password_input.read(cx).value().to_string();
                            let (name, url, user, password) = match validate_new_contact_source(
                                &raw_name,
                                &raw_url,
                                &raw_user,
                                &raw_password,
                            ) {
                                Ok(v) => v,
                                Err(msg) => {
                                    this.push_feedback_toast(
                                        "pref-contacts-sources",
                                        false,
                                        msg,
                                        cx,
                                    );
                                    return;
                                }
                            };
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
                                let msg = format!("添加 CardDAV 通讯录源失败：{err}");
                                this.push_feedback_toast("pref-contacts-sources", false, msg, cx);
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
                                this.run_carddav_connection_test(source, Some(password), cx);
                            } else {
                                this.push_feedback_toast(
                                    "pref-contacts-sources",
                                    true,
                                    "已保存 CardDAV 通讯录源",
                                    cx,
                                );
                                cx.notify();
                            }
                        })),
                ),
        )
        .into_any_element();

    v_flex()
        .w_full()
        .gap_5()
        .child(collect_group)
        .child(setting_group(
            "远程通讯录源（CardDAV）",
            None,
            CARD_MAX_WIDTH,
            rows,
            p,
        ))
        .child(setting_group(
            "添加通讯录源",
            Some("支持 iCloud、Nextcloud、Fastmail 及通用 CardDAV 服务"),
            CARD_MAX_WIDTH,
            vec![add_form],
            p,
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommended_url_covers_hosted_providers() {
        assert_eq!(
            recommended_url_for_provider("iCloud"),
            Some("https://contacts.icloud.com")
        );
        assert_eq!(
            recommended_url_for_provider("Fastmail"),
            Some("https://carddav.fastmail.com")
        );
        assert_eq!(recommended_url_for_provider("Nextcloud"), None);
        assert_eq!(recommended_url_for_provider("CardDAV"), None);
    }

    #[test]
    fn provider_switch_replaces_empty_or_preset_urls_only() {
        assert_eq!(
            next_url_on_provider_change("", "iCloud"),
            Some("https://contacts.icloud.com")
        );
        assert_eq!(
            next_url_on_provider_change("https://contacts.icloud.com/", "Fastmail"),
            Some("https://carddav.fastmail.com")
        );
        assert_eq!(
            next_url_on_provider_change("https://carddav.fastmail.com", "Nextcloud"),
            Some("")
        );
        assert_eq!(
            next_url_on_provider_change("https://cloud.example.com/remote.php/dav", "iCloud"),
            None
        );
        assert_eq!(
            next_url_on_provider_change("https://contacts.icloud.com", "iCloud"),
            None
        );
        assert!(url_hint_for_provider("Nextcloud").is_some());
        assert!(url_hint_for_provider("iCloud").is_none());
    }

    #[test]
    fn new_contact_source_requires_all_four_fields_and_valid_url() {
        assert!(validate_new_contact_source("", "https://contacts.icloud.com", "u", "p").is_err());
        assert!(validate_new_contact_source("iCloud", "", "u", "p").is_err());
        assert!(
            validate_new_contact_source("iCloud", "https://contacts.icloud.com", "", "p").is_err()
        );
        assert!(
            validate_new_contact_source("iCloud", "https://contacts.icloud.com", "u", "").is_err()
        );
        assert!(
            validate_new_contact_source("iCloud", "http://contacts.icloud.com", "u", "p").is_err()
        );
        let ok = validate_new_contact_source(
            " iCloud ",
            " https://contacts.icloud.com/ ",
            " alice ",
            " app-pw ",
        )
        .unwrap();
        assert_eq!(
            ok,
            (
                "iCloud".to_string(),
                "https://contacts.icloud.com".to_string(),
                "alice".to_string(),
                "app-pw".to_string()
            )
        );
    }

    #[test]
    fn edit_contact_source_allows_optional_password() {
        let keep_pw =
            validate_edit_contact_source("Work", "https://dav.example.com/dav/", "alice", "")
                .unwrap();
        assert_eq!(keep_pw.3, None);
        assert_eq!(keep_pw.1, "https://dav.example.com/dav");

        let new_pw = validate_edit_contact_source(
            "Work",
            "https://dav.example.com/dav",
            "alice",
            "new-secret",
        )
        .unwrap();
        assert_eq!(new_pw.3.as_deref(), Some("new-secret"));

        assert!(validate_edit_contact_source("Work", "https://dav.example.com", "", "").is_err());
    }
}
