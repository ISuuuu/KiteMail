//! 偏好设置 — 云存储页（按需初始化云盘表单与连接测试状态）。

use std::collections::BTreeMap;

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
use kitemail_mail_core::config::CloudStorageAccount;
use kitemail_mail_core::secrets;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    combo_button, empty_row, feedback_banner, setting_group, setting_row, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const CLOUD_PROVIDERS: &[(&str, &str)] = &[
    ("Nextcloud", "Nextcloud"),
    ("WebDAV（暂未开放）", "WebDAV"),
    ("Amazon S3 / 兼容对象存储（暂未开放）", "S3"),
    ("Dropbox（暂未开放）", "Dropbox"),
];

const CLOUD_THRESHOLD_OPTIONS: &[(&str, u32)] = &[
    ("关闭自动上传", 0),
    ("超过 10 MB", 10),
    ("超过 25 MB（推荐）", 25),
    ("超过 50 MB", 50),
    ("超过 100 MB", 100),
];

pub(crate) fn validate_add_cloud_account(
    provider: &str,
    name: &str,
    url: &str,
    user: &str,
    bucket: &str,
    password: &str,
) -> Result<(String, String, String, String, String), &'static str> {
    if provider != "Nextcloud" {
        return Err("该提供商暂未开放，当前仅支持 Nextcloud");
    }
    let name = name.trim().to_string();
    let url = url.trim().to_string();
    let user = user.trim().to_string();
    let bucket = bucket.trim().to_string();
    let password = password.trim().to_string();
    if name.is_empty() || url.is_empty() {
        return Err("请填写账号名称与服务器地址");
    }
    if user.is_empty() {
        return Err("请填写用户名 / Access Key");
    }
    if password.is_empty() {
        return Err("请填写密码（应用密码）");
    }
    Ok((name, url, user, bucket, password))
}

pub(crate) fn validate_edit_cloud_account(
    name: &str,
    url: &str,
    user: &str,
    bucket: &str,
    password: &str,
) -> Result<(String, String, String, String, Option<String>), &'static str> {
    let name = name.trim().to_string();
    let url = url.trim().to_string();
    let user = user.trim().to_string();
    let bucket = bucket.trim().to_string();
    let password = password.trim().to_string();
    if name.is_empty() || url.is_empty() {
        return Err("请填写账号名称与服务器地址");
    }
    if user.is_empty() {
        return Err("请填写用户名 / Access Key");
    }
    let secret = (!password.is_empty()).then_some(password);
    Ok((name, url, user, bucket, secret))
}

pub(crate) struct CloudStorageTabState {
    pub(crate) provider: String,
    pub(crate) name_input: Entity<InputState>,
    pub(crate) url_input: Entity<InputState>,
    pub(crate) user_input: Entity<InputState>,
    pub(crate) bucket_input: Entity<InputState>,
    pub(crate) password_input: Entity<InputState>,
    pub(crate) editing_id: Option<u32>,
    pub(crate) edit_name_input: Entity<InputState>,
    pub(crate) edit_url_input: Entity<InputState>,
    pub(crate) edit_user_input: Entity<InputState>,
    pub(crate) edit_bucket_input: Entity<InputState>,
    pub(crate) edit_password_input: Entity<InputState>,
    pub(crate) status: BTreeMap<u32, (bool, SharedString)>,
    pub(crate) testing: bool,
    pub(crate) feedback: Option<(bool, SharedString)>,
}

impl CloudStorageTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        Self {
            provider: "Nextcloud".to_string(),
            name_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("账号名称（如：公司 Nextcloud）")
            }),
            url_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("服务器或 Endpoint URL（如：https://cloud.example.com）")
            }),
            user_input: cx.new(|cx| InputState::new(window, cx).placeholder("用户名 / Access Key")),
            bucket_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("目录路径或 Bucket（可选）")),
            password_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("密码 / 应用密码（仅存入系统凭据管理器）")
            }),
            editing_id: None,
            edit_name_input: cx.new(|cx| InputState::new(window, cx).placeholder("账号名称")),
            edit_url_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("服务器或 Endpoint URL")),
            edit_user_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("用户名 / Access Key")),
            edit_bucket_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("目录路径或 Bucket（可选）")),
            edit_password_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("留空则保留原密码")
            }),
            status: BTreeMap::new(),
            testing: false,
            feedback: None,
        }
    }
}

impl SettingsWindow {
    pub(crate) fn ensure_cloud_storage_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut CloudStorageTabState {
        self.tabs
            .cloud_storage
            .get_or_insert_with(|| CloudStorageTabState::new(window, cx))
    }

    /// 清空云账号添加表单（含密码输入框）。
    pub(crate) fn clear_cloud_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.cloud_storage.as_ref() else {
            return;
        };
        let name_in = tab.name_input.clone();
        let url_in = tab.url_input.clone();
        let user_in = tab.user_input.clone();
        let bucket_in = tab.bucket_input.clone();
        let pwd_in = tab.password_input.clone();
        name_in.update(cx, |s, cx| s.set_value("", window, cx));
        url_in.update(cx, |s, cx| s.set_value("", window, cx));
        user_in.update(cx, |s, cx| s.set_value("", window, cx));
        bucket_in.update(cx, |s, cx| s.set_value("", window, cx));
        pwd_in.update(cx, |s, cx| s.set_value("", window, cx));
    }

    /// 测试未保存表单：只探测连接，不写凭据管理器、不改配置。
    pub(crate) fn test_cloud_form_connection(
        &mut self,
        account: CloudStorageAccount,
        password: String,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.cloud_storage.as_mut() else {
            return;
        };
        if tab.testing || account.provider != "Nextcloud" {
            return;
        }
        tab.testing = true;
        tab.feedback = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    kitemail_mail_core::cloud_nextcloud::verify_nextcloud(
                        &account.server_url,
                        &account.username,
                        &password,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                    tab.testing = false;
                    match result {
                        Ok(display) => {
                            tab.feedback =
                                Some((true, SharedString::from(format!("连接成功：{display}"))));
                        }
                        Err(err) => {
                            tab.feedback =
                                Some((false, SharedString::from(format!("连接失败：{err}"))));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 新建云账号时先把密码写入系统凭据管理器（进入异步前先加并发锁），
    /// 写入成功后再触发连接测试。
    pub(crate) fn save_cloud_account_secret_and_test(
        &mut self,
        account: CloudStorageAccount,
        password: String,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.cloud_storage.as_mut() else {
            return;
        };
        if tab.testing || account.provider != "Nextcloud" {
            return;
        }
        let account_id = account.id;
        let account_name = account.name.clone();
        let save_url = account.server_url.clone();
        let save_user = account.username.clone();
        tab.testing = true;
        tab.status.insert(
            account_id,
            (true, SharedString::from("正在保存凭据并测试连接…")),
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let save_res = cx
                .background_executor()
                .spawn(async move {
                    secrets::save_cloud_secret_bound(account_id, &save_url, &save_user, &password)
                })
                .await;
            let _ = this.update(cx, |this, cx| match save_res {
                Ok(()) => {
                    if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                        tab.testing = false;
                    }
                    this.run_cloud_connection_test(account, cx);
                }
                Err(err) => {
                    if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                        tab.testing = false;
                        tab.status
                            .insert(account_id, (false, SharedString::from(err.clone())));
                        tab.feedback = Some((
                            false,
                            SharedString::from(format!(
                                "云盘「{account_name}」保存凭据失败：{err}"
                            )),
                        ));
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 异步测试云账号连接：探测 Nextcloud OCS `cloud/user` 端点并回显中文结果。
    pub(crate) fn run_cloud_connection_test(
        &mut self,
        account: CloudStorageAccount,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.cloud_storage.as_mut() else {
            return;
        };
        if tab.testing || account.provider != "Nextcloud" {
            return;
        }
        tab.testing = true;
        tab.status
            .insert(account.id, (true, SharedString::from("正在测试连接…")));
        tab.feedback = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let secret = secrets::load_cloud_secret_bound(
                        account.id,
                        &account.server_url,
                        &account.username,
                    )?
                    .ok_or_else(|| "该云账号尚未配置密码（应用密码）".to_string())?;
                    kitemail_mail_core::cloud_nextcloud::verify_nextcloud(
                        &account.server_url,
                        &account.username,
                        &secret,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                    tab.testing = false;
                    match result {
                        Ok(display) => {
                            tab.status.insert(
                                account.id,
                                (true, SharedString::from(format!("已连接 · {display}"))),
                            );
                            tab.feedback = Some((
                                true,
                                SharedString::from(format!(
                                    "云盘「{}」连接成功：{display}",
                                    account.name
                                )),
                            ));
                        }
                        Err(err) => {
                            tab.status
                                .insert(account.id, (false, SharedString::from(err.clone())));
                            tab.feedback = Some((
                                false,
                                SharedString::from(format!(
                                    "云盘「{}」连接失败：{err}",
                                    account.name
                                )),
                            ));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn start_edit_cloud_account(
        &mut self,
        account: &CloudStorageAccount,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_cloud_storage_state(window, cx);
        if tab.testing {
            return;
        }
        tab.editing_id = Some(account.id);
        let name_in = tab.edit_name_input.clone();
        let url_in = tab.edit_url_input.clone();
        let user_in = tab.edit_user_input.clone();
        let bucket_in = tab.edit_bucket_input.clone();
        let pwd_in = tab.edit_password_input.clone();
        name_in.update(cx, |s, cx| s.set_value(account.name.clone(), window, cx));
        url_in.update(cx, |s, cx| {
            s.set_value(account.server_url.clone(), window, cx)
        });
        user_in.update(cx, |s, cx| {
            s.set_value(account.username.clone(), window, cx)
        });
        bucket_in.update(cx, |s, cx| {
            s.set_value(account.bucket_or_path.clone(), window, cx)
        });
        pwd_in.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    pub(crate) fn cancel_edit_cloud_account(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_cloud_storage_state(window, cx);
        if tab.testing {
            return;
        }
        tab.editing_id = None;
        let pwd_in = tab.edit_password_input.clone();
        pwd_in.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    pub(crate) fn save_edit_cloud_account(
        &mut self,
        old_account: CloudStorageAccount,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_cloud_storage_state(window, cx);
        if tab.testing {
            return;
        }
        let raw_name = tab.edit_name_input.read(cx).value().to_string();
        let raw_url = tab.edit_url_input.read(cx).value().to_string();
        let raw_user = tab.edit_user_input.read(cx).value().to_string();
        let raw_bucket = tab.edit_bucket_input.read(cx).value().to_string();
        let raw_pwd = tab.edit_password_input.read(cx).value().to_string();
        let (new_name, new_url, new_user, new_bucket, new_secret) =
            match validate_edit_cloud_account(&raw_name, &raw_url, &raw_user, &raw_bucket, &raw_pwd)
            {
                Ok(v) => v,
                Err(msg) => {
                    tab.feedback = Some((false, SharedString::from(msg)));
                    cx.notify();
                    return;
                }
            };

        let account_id = old_account.id;
        let old_url = old_account.server_url.clone();
        let old_user = old_account.username.clone();
        let endpoint_changed = new_url != old_url.trim() || new_user != old_user.trim();
        let had_new_secret = new_secret.is_some();

        tab.testing = true;
        tab.feedback = Some((
            true,
            SharedString::from(format!("正在保存云盘「{new_name}」…")),
        ));
        cx.notify();

        let url_for_bg = new_url.clone();
        let user_for_bg = new_user.clone();
        cx.spawn(async move |this, cx| {
            let secret_res = cx
                .background_executor()
                .spawn(async move {
                    if let Some(pwd) = new_secret {
                        secrets::save_cloud_secret_bound(
                            account_id,
                            &url_for_bg,
                            &user_for_bg,
                            &pwd,
                        )?;
                    } else if endpoint_changed {
                        let existing =
                            secrets::load_cloud_secret_bound(account_id, &old_url, &old_user)?
                                .ok_or_else(|| "修改服务器地址或用户名时请填写密码".to_string())?;
                        secrets::save_cloud_secret_bound(
                            account_id,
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
                        if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                            tab.testing = false;
                            tab.feedback = Some((
                                false,
                                SharedString::from(format!("保存云盘凭据失败：{err}")),
                            ));
                        }
                        cx.notify();
                        return None;
                    }

                    let mut found = false;
                    let save_err = this.app.update(cx, |app, cx| {
                        app.try_mutate_preferences(cx, |prefs| {
                            if let Some(a) =
                                prefs.cloud_accounts.iter_mut().find(|x| x.id == account_id)
                            {
                                a.name = new_name.clone();
                                a.server_url = new_url.clone();
                                a.username = new_user.clone();
                                a.bucket_or_path = new_bucket.clone();
                                found = true;
                            }
                        })
                        .err()
                    });

                    let handle = this.window_handle;
                    let pwd_in = if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                        tab.testing = false;
                        if let Some(err) = save_err {
                            tab.feedback = Some((
                                false,
                                SharedString::from(format!("保存云盘账号失败：{err}")),
                            ));
                            cx.notify();
                            return None;
                        }
                        if !found {
                            tab.editing_id = None;
                            tab.feedback =
                                Some((false, "该云存储账号已被删除，无法保存修改".into()));
                        } else {
                            tab.editing_id = None;
                            if endpoint_changed || had_new_secret {
                                tab.status.remove(&account_id);
                            }
                            tab.feedback = Some((
                                true,
                                SharedString::from(format!("已更新云存储账号「{new_name}」")),
                            ));
                        }
                        Some(tab.edit_password_input.clone())
                    } else {
                        None
                    };
                    cx.notify();
                    pwd_in.map(|input| (handle, input))
                })
                .ok()
                .flatten();

            if let Some((handle, input)) = clear_handle {
                let _ = handle.update(cx, |_, window, cx| {
                    input.update(cx, |s, cx| s.set_value("", window, cx));
                });
            }
        })
        .detach();
    }
}

pub(crate) fn render_cloud_storage(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_cloud_storage_state(window, cx);
    let Some(tab) = win.tabs.cloud_storage.as_ref() else {
        return div().into_any_element();
    };
    let (prefs, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.demo_mode)
    };
    let hl = win.highlighted_row_id;

    let threshold_label = CLOUD_THRESHOLD_OPTIONS
        .iter()
        .find(|(_, v)| *v == prefs.cloud_auto_upload_threshold_mb)
        .map(|(l, _)| *l)
        .unwrap_or("超过 25 MB（推荐）");
    let app_th = app_entity.clone();
    let policy_group = setting_group(
        "超大附件自动转存",
        Some(
            "写信附件体积超过阈值时提示上传到 Nextcloud 云盘并插入只读分享链接（确认前保留原附件）",
        ),
        CARD_MAX_WIDTH,
        vec![setting_row(
            "pref-cloud-threshold",
            "自动上传阈值",
            Some("当前仅 Nextcloud 已开放，其他提供商暂未开放"),
            combo_button(
                "cb-cloud-threshold",
                threshold_label,
                CLOUD_THRESHOLD_OPTIONS,
                prefs.cloud_auto_upload_threshold_mb,
                demo_mode,
                move |val, _, cx| {
                    app_th.update(cx, |app, cx| {
                        app.mutate_preferences(cx, |prefs| {
                            prefs.cloud_auto_upload_threshold_mb = val;
                        });
                    });
                },
            ),
            demo_mode,
            hl == Some("pref-cloud-threshold"),
            p,
        )],
        p,
    );

    let mut rows: Vec<AnyElement> = Vec::new();
    if prefs.cloud_accounts.is_empty() {
        rows.push(empty_row("尚未添加云存储账号。", p));
    } else {
        for (idx, acc) in prefs.cloud_accounts.iter().enumerate() {
            let app_tog = app_entity.clone();
            let app_del = app_entity.clone();
            let id = acc.id;
            let is_editing = tab.editing_id == Some(id);
            if is_editing {
                let acc_for_save = acc.clone();
                rows.push(
                    v_flex()
                        .w_full()
                        .px_4()
                        .py_3()
                        .gap_2()
                        .bg(p.accent.opacity(0.06))
                        .child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.accent)
                                        .child(SharedString::from(format!(
                                            "编辑：{}",
                                            acc.provider
                                        ))),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .child(Input::new(&tab.edit_name_input).cleanable(true)),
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
                                        .child(Input::new(&tab.edit_url_input).cleanable(true)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .child(Input::new(&tab.edit_user_input).cleanable(true)),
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
                                        .child(Input::new(&tab.edit_bucket_input).cleanable(true)),
                                )
                                .child(div().flex_1().child(Input::new(&tab.edit_password_input))),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .justify_end()
                                .gap_2()
                                .items_center()
                                .child(
                                    Button::new(("cloud-edit-cancel", idx))
                                        .outline()
                                        .compact()
                                        .disabled(tab.testing)
                                        .label("取消")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel_edit_cloud_account(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("cloud-edit-save", idx))
                                        .primary()
                                        .compact()
                                        .disabled(demo_mode || tab.testing)
                                        .icon(IconName::Check)
                                        .label("保存")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.save_edit_cloud_account(
                                                acc_for_save.clone(),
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
            let sub = format!("{} · {} ({})", acc.provider, acc.server_url, acc.username);
            let status = tab.status.get(&id).cloned();
            let is_nextcloud = acc.provider == "Nextcloud";
            let acc_for_test = acc.clone();
            let acc_for_edit = acc.clone();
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
                                    .child(SharedString::from(acc.name.clone())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .truncate()
                                    .child(SharedString::from(sub)),
                            )
                            .when_some(status, |row, (ok, msg)| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .text_color(if ok { p.accent } else { p.danger })
                                        .truncate()
                                        .child(msg),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_shrink_0()
                            .items_center()
                            .when(is_nextcloud, |bar| {
                                bar.child(
                                    Button::new(("cloud-test", idx))
                                        .ghost()
                                        .compact()
                                        .disabled(demo_mode || tab.testing)
                                        .label("测试连接")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.run_cloud_connection_test(
                                                acc_for_test.clone(),
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .child(
                                Button::new(("cloud-edit", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode || tab.testing)
                                    .icon(IconName::Pencil)
                                    .tooltip("编辑")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.start_edit_cloud_account(&acc_for_edit, window, cx);
                                    })),
                            )
                            .child(
                                Switch::new(("cloud-sw", idx))
                                    .checked(acc.enabled)
                                    .disabled(demo_mode)
                                    .on_click(cx.listener(move |_, checked, _, cx| {
                                        let checked = *checked;
                                        app_tog.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |prefs| {
                                                if let Some(a) = prefs
                                                    .cloud_accounts
                                                    .iter_mut()
                                                    .find(|x| x.id == id)
                                                {
                                                    a.enabled = checked;
                                                }
                                            });
                                        });
                                    })),
                            )
                            .child(
                                Button::new(("cloud-del", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode || tab.testing)
                                    .icon(IconName::Trash)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let deleted = app_del.update(cx, |app, cx| {
                                            if app
                                                .try_mutate_preferences(cx, |prefs| {
                                                    prefs.cloud_accounts.retain(|x| x.id != id);
                                                })
                                                .is_ok()
                                            {
                                                let _ = secrets::delete_cloud_secret(id);
                                                true
                                            } else {
                                                false
                                            }
                                        });
                                        if deleted {
                                            if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                                                if tab.editing_id == Some(id) {
                                                    tab.editing_id = None;
                                                }
                                                tab.status.remove(&id);
                                            }
                                            cx.notify();
                                        }
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
        }
    }

    let (provider_lbl, provider_cur) = CLOUD_PROVIDERS
        .iter()
        .find(|(_, v)| *v == tab.provider)
        .copied()
        .unwrap_or(("Nextcloud", "Nextcloud"));
    let provider_is_nextcloud = tab.provider == "Nextcloud";
    let win_cp = cx.entity();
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
                        "cb-cloud-provider",
                        provider_lbl,
                        CLOUD_PROVIDERS,
                        provider_cur,
                        demo_mode,
                        move |val, _, cx| {
                            win_cp.update(cx, |w, cx| {
                                if let Some(tab) = w.tabs.cloud_storage.as_mut() {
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
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.url_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.user_input).cleanable(true)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&tab.password_input))),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.bucket_input).cleanable(true)),
                    )
                    .when(provider_is_nextcloud, |row| {
                        row.child(
                            Button::new("cloud-form-test-btn")
                                .ghost()
                                .compact()
                                .disabled(demo_mode || tab.testing)
                                .label("测试连接")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let tab = this.ensure_cloud_storage_state(window, cx);
                                    let server_url =
                                        tab.url_input.read(cx).value().trim().to_string();
                                    let username =
                                        tab.user_input.read(cx).value().trim().to_string();
                                    let bucket_or_path =
                                        tab.bucket_input.read(cx).value().trim().to_string();
                                    let password =
                                        tab.password_input.read(cx).value().trim().to_string();
                                    if server_url.is_empty() || username.is_empty() {
                                        tab.feedback =
                                            Some((false, "请先填写服务器地址与用户名".into()));
                                        cx.notify();
                                        return;
                                    }
                                    if password.is_empty() {
                                        tab.feedback =
                                            Some((false, "请先填写密码（应用密码）".into()));
                                        cx.notify();
                                        return;
                                    }
                                    let provider = tab.provider.clone();
                                    this.test_cloud_form_connection(
                                        CloudStorageAccount {
                                            id: 0,
                                            provider,
                                            name: "（未保存表单）".to_string(),
                                            server_url,
                                            username,
                                            bucket_or_path,
                                            enabled: false,
                                        },
                                        password,
                                        cx,
                                    );
                                })),
                        )
                    })
                    .child(
                        Button::new("cloud-add-btn")
                            .primary()
                            .compact()
                            .disabled(demo_mode || !provider_is_nextcloud || tab.testing)
                            .icon(IconName::Plus)
                            .label("添加云盘")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let tab = this.ensure_cloud_storage_state(window, cx);
                                if tab.testing {
                                    return;
                                }
                                let raw_name = tab.name_input.read(cx).value().to_string();
                                let raw_url = tab.url_input.read(cx).value().to_string();
                                let raw_user = tab.user_input.read(cx).value().to_string();
                                let raw_bucket = tab.bucket_input.read(cx).value().to_string();
                                let raw_pwd = tab.password_input.read(cx).value().to_string();
                                let (name, url, user, bucket, password) =
                                    match validate_add_cloud_account(
                                        &tab.provider,
                                        &raw_name,
                                        &raw_url,
                                        &raw_user,
                                        &raw_bucket,
                                        &raw_pwd,
                                    ) {
                                        Ok(v) => v,
                                        Err(msg) => {
                                            tab.feedback = Some((false, SharedString::from(msg)));
                                            cx.notify();
                                            return;
                                        }
                                    };
                                let provider = tab.provider.clone();
                                let mut new_account = None;
                                let save_err = app_add.update(cx, |app, cx| {
                                    app.try_mutate_preferences(cx, |prefs| {
                                        let next_id = prefs
                                            .cloud_accounts
                                            .iter()
                                            .map(|a| a.id)
                                            .max()
                                            .unwrap_or(0)
                                            + 1;
                                        let account = CloudStorageAccount {
                                            id: next_id,
                                            provider,
                                            name,
                                            server_url: url,
                                            username: user,
                                            bucket_or_path: bucket,
                                            enabled: true,
                                        };
                                        prefs.cloud_accounts.push(account.clone());
                                        new_account = Some(account);
                                    })
                                    .err()
                                });
                                if let Some(err) = save_err {
                                    this.ensure_cloud_storage_state(window, cx).feedback = Some((
                                        false,
                                        SharedString::from(format!("添加云存储账号失败：{err}")),
                                    ));
                                    cx.notify();
                                    return;
                                }
                                this.clear_cloud_form(window, cx);
                                this.ensure_cloud_storage_state(window, cx).feedback =
                                    Some((true, "已添加云存储账号配置".into()));
                                if let Some(account) = new_account {
                                    this.save_cloud_account_secret_and_test(account, password, cx);
                                }
                                cx.notify();
                            })),
                    ),
            )
            .when(!provider_is_nextcloud, |form| {
                form.child(
                    div()
                        .text_xs()
                        .text_color(p.text_muted)
                        .child("该提供商暂未开放，当前仅支持 Nextcloud；请选择 Nextcloud 再添加。"),
                )
            })
            .into_any_element(),
    );

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_banner(tab.feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .child(policy_group)
        .child(setting_group("云存储账号", None, CARD_MAX_WIDTH, rows, p))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{validate_add_cloud_account, validate_edit_cloud_account};

    #[test]
    fn add_cloud_account_requires_user_and_password() {
        assert!(validate_add_cloud_account(
            "Nextcloud",
            "公司网盘",
            "https://cloud.example.com",
            "alice",
            "/Mail",
            ""
        )
        .is_err());
        assert!(validate_add_cloud_account(
            "Nextcloud",
            "公司网盘",
            "https://cloud.example.com",
            "   ",
            "/Mail",
            "secret"
        )
        .is_err());
        assert!(validate_add_cloud_account(
            "S3",
            "S3",
            "https://s3.example.com",
            "alice",
            "bucket",
            "secret"
        )
        .is_err());
        let ok = validate_add_cloud_account(
            "Nextcloud",
            " 公司网盘 ",
            " https://cloud.example.com ",
            " alice ",
            " /Mail ",
            " app-pwd ",
        )
        .expect("valid nextcloud account");
        assert_eq!(
            ok,
            (
                "公司网盘".to_string(),
                "https://cloud.example.com".to_string(),
                "alice".to_string(),
                "/Mail".to_string(),
                "app-pwd".to_string(),
            )
        );
    }

    #[test]
    fn edit_cloud_account_blank_password_preserves_existing_secret() {
        let kept = validate_edit_cloud_account(
            " 公司网盘 ",
            " https://cloud.example.com ",
            " alice ",
            " /Mail ",
            "   ",
        )
        .expect("blank password should be allowed on edit");
        assert_eq!(kept.4, None);

        let replaced = validate_edit_cloud_account(
            "公司网盘",
            "https://cloud.example.com",
            "alice",
            "",
            "new-secret",
        )
        .expect("non-empty password should override");
        assert_eq!(replaced.4.as_deref(), Some("new-secret"));

        assert!(validate_edit_cloud_account(
            "公司网盘",
            "https://cloud.example.com",
            "",
            "",
            "new-secret"
        )
        .is_err());
    }
}
