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

pub(crate) struct CloudStorageTabState {
    pub(crate) provider: String,
    pub(crate) name_input: Entity<InputState>,
    pub(crate) url_input: Entity<InputState>,
    pub(crate) user_input: Entity<InputState>,
    pub(crate) bucket_input: Entity<InputState>,
    pub(crate) password_input: Entity<InputState>,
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

    /// 新建云账号时先把密码写入系统凭据管理器（与并发测试锁解耦，绝不丢弃密码），
    /// 写入成功后再触发连接测试。
    pub(crate) fn save_cloud_account_secret_and_test(
        &mut self,
        account: CloudStorageAccount,
        password: String,
        cx: &mut Context<Self>,
    ) {
        if account.provider != "Nextcloud" {
            return;
        }
        let account_id = account.id;
        let account_name = account.name.clone();
        let save_url = account.server_url.clone();
        let save_user = account.username.clone();
        if let Some(tab) = self.tabs.cloud_storage.as_mut() {
            tab.status.insert(
                account_id,
                (true, SharedString::from("正在保存凭据并测试连接…")),
            );
        }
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
                    this.run_cloud_connection_test(account, cx);
                }
                Err(err) => {
                    if let Some(tab) = this.tabs.cloud_storage.as_mut() {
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
            let sub = format!("{} · {} ({})", acc.provider, acc.server_url, acc.username);
            let status = tab.status.get(&id).cloned();
            let is_nextcloud = acc.provider == "Nextcloud";
            let acc_for_test = acc.clone();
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
                                    .disabled(demo_mode)
                                    .icon(IconName::Trash)
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        app_del.update(cx, |app, cx| {
                                            if app
                                                .try_mutate_preferences(cx, |prefs| {
                                                    prefs.cloud_accounts.retain(|x| x.id != id);
                                                })
                                                .is_ok()
                                            {
                                                let _ = secrets::delete_cloud_secret(id);
                                            }
                                        });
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
                                if tab.provider != "Nextcloud" {
                                    tab.feedback = Some((
                                        false,
                                        "该提供商暂未开放，当前仅支持 Nextcloud".into(),
                                    ));
                                    cx.notify();
                                    return;
                                }
                                let name = tab.name_input.read(cx).value().trim().to_string();
                                let url = tab.url_input.read(cx).value().trim().to_string();
                                if name.is_empty() || url.is_empty() {
                                    tab.feedback =
                                        Some((false, "请填写账号名称与服务器地址".into()));
                                    cx.notify();
                                    return;
                                }
                                let user = tab.user_input.read(cx).value().trim().to_string();
                                let bucket = tab.bucket_input.read(cx).value().trim().to_string();
                                let password =
                                    tab.password_input.read(cx).value().trim().to_string();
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
                                    if !password.is_empty() {
                                        this.save_cloud_account_secret_and_test(
                                            account, password, cx,
                                        );
                                    } else {
                                        this.run_cloud_connection_test(account, cx);
                                    }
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
