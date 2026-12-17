//! 偏好设置 — OpenPGP 密钥页（按需初始化密钥登记输入与引擎检测状态）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, ClipboardItem, Context, Entity, FontWeight, IntoElement,
    ParentElement, SharedString, Styled, Window,
};
use kitemail_mail_core::config::PgpKeyEntry;
use kitemail_mail_core::pgp::DiscoveredKey;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    empty_row, pref_switch, setting_group, setting_row, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

pub(crate) struct OpenPgpTabState {
    pub(crate) name_input: Entity<InputState>,
    pub(crate) email_input: Entity<InputState>,
    pub(crate) fp_input: Entity<InputState>,
    pub(crate) engine_status: Option<(bool, SharedString)>,
    pub(crate) busy: bool,
}

impl OpenPgpTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder("姓名（如：张三）"));
        let email_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("绑定邮箱（如：user@example.com）"));
        let fp_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("40 位十六进制指纹（留空仅作默认签名邮箱规则）")
        });
        Self {
            name_input,
            email_input,
            fp_input,
            engine_status: None,
            busy: false,
        }
    }
}

impl SettingsWindow {
    pub(crate) fn ensure_openpgp_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut OpenPgpTabState {
        self.tabs
            .openpgp
            .get_or_insert_with(|| OpenPgpTabState::new(window, cx))
    }
}

pub(crate) fn render_openpgp(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_openpgp_state(window, cx);
    let Some(tab) = win.tabs.openpgp.as_ref() else {
        return div().into_any_element();
    };
    let (prefs, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.demo_mode)
    };
    let hl = win.highlighted_row_id;

    let engine_row = tab
        .engine_status
        .clone()
        .map(|(ok, text)| {
            let icon = if ok { "✔ " } else { "✖ " };
            div()
                .px_4()
                .py_2()
                .text_xs()
                .text_color(if ok { p.text } else { p.text_muted })
                .child(SharedString::from(format!("当前引擎：{icon}{text}")))
        })
        .unwrap_or_else(|| {
            div()
                .px_4()
                .py_2()
                .text_xs()
                .text_color(p.text_muted)
                .child(SharedString::from(
                    "尚未检测本机 GnuPG 引擎（加解密与密钥环读取均通过 gpg 命令行完成）",
                ))
        });

    let policy_group = setting_group(
        "OpenPGP 引擎与发件策略",
        Some("收发加解密由本机 GnuPG（gpg）执行；支持在写信页按单封邮件切换签名/加密覆盖，带口令私钥在签名或解密时按需弹窗输入（经 --pinentry-mode loopback 瞬时传递，绝不落盘，支持配合 gpg-agent 缓存）；WKD / 密钥服务器查找仅在开关开启时发起外部请求"),
        CARD_MAX_WIDTH,
        vec![
            setting_row(
                "pref-openpgp-engine",
                "本机 GnuPG 引擎",
                Some("检测 gpg.exe（PATH 与常见安装路径），读取版本与真实密钥环"),
                Button::new("pgp-detect-btn")
                    .outline()
                    .compact()
                    .disabled(demo_mode || tab.busy)
                    .label(if tab.busy {
                        "检测中…"
                    } else {
                        "检测本机引擎"
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let tab = this.ensure_openpgp_state(window, cx);
                        if tab.busy {
                            return;
                        }
                        tab.busy = true;
                                                cx.notify();
                        cx.spawn(async move |this, cx| {
                            let status = cx
                                .background_executor()
                                .spawn(async move {
                                    match kitemail_mail_core::pgp::detect_engine() {
                                        Ok(engine) => {
                                            let text = match kitemail_mail_core::pgp::list_keys(
                                                &engine,
                                            ) {
                                                Ok(keys) => {
                                                    let secret_count = keys
                                                        .iter()
                                                        .filter(|k| k.has_secret)
                                                        .count();
                                                    format!(
                                                        "{} · 密钥 {} 把（含私钥 {} 把）",
                                                        engine.describe(),
                                                        keys.len(),
                                                        secret_count
                                                    )
                                                }
                                                Err(e) => format!(
                                                    "{}（密钥环读取失败：{e}）",
                                                    engine.describe()
                                                ),
                                            };
                                            (true, text)
                                        }
                                        Err(e) => (false, e),
                                    }
                                })
                                .await;
                            let _ = this.update(cx, |this, cx| {
                                if let Some(tab) = this.tabs.openpgp.as_mut() {
                                    tab.busy = false;
                                    tab.engine_status =
                                        Some((status.0, SharedString::from(status.1)));
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    }))
                    .into_any_element(),
                demo_mode,
                hl == Some("pref-openpgp-engine"),
                p,
            ),
            setting_row(
                "pref-openpgp-policy",
                "发件加密策略",
                Some("从不=全部明文；自动=收件人缺钥或引擎不可用时回退明文（可在写信页按单封切换签名/加密覆盖）；必须=缺钥即拦截发送并保留草稿（加密不可单封关闭）。Graph 账号采用内联 OpenPGP 发送（兼容 Exchange，加密时附件自动转为 .pgp）"),
                Button::new("pgp-policy-cycle")
                    .outline()
                    .compact()
                    .disabled(demo_mode)
                    .label(match kitemail_mail_core::pgp::parse_outbound_policy(
                        &prefs.openpgp_outbound_policy,
                    ) {
                        kitemail_mail_core::pgp::PgpOutboundPolicy::Never => "策略: 从不",
                        kitemail_mail_core::pgp::PgpOutboundPolicy::Auto => "策略: 自动",
                        kitemail_mail_core::pgp::PgpOutboundPolicy::Require => "策略: 必须",
                    })
                    .on_click({
                        let app_entity = app_entity.clone();
                        cx.listener(move |_, _, _, cx| {
                            app_entity.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |prefs| {
                                    let next = match kitemail_mail_core::pgp::parse_outbound_policy(
                                        &prefs.openpgp_outbound_policy,
                                    ) {
                                        kitemail_mail_core::pgp::PgpOutboundPolicy::Never => "auto",
                                        kitemail_mail_core::pgp::PgpOutboundPolicy::Auto => {
                                            "require"
                                        }
                                        kitemail_mail_core::pgp::PgpOutboundPolicy::Require => {
                                            "never"
                                        }
                                    };
                                    prefs.openpgp_outbound_policy = next.to_string();
                                });
                            });
                        })
                    })
                    .into_any_element(),
                demo_mode,
                hl == Some("pref-openpgp-policy"),
                p,
            ),
            setting_row(
                "pref-openpgp-inbound",
                "收到加密邮件时自动解密 / 验签",
                Some("命中 PGP/MIME 或内联 PGP 且本机引擎可用时调用 gpg 处理，结果在阅读器顶部显示状态条"),
                pref_switch(
                    "sw-openpgp-inbound",
                    prefs.openpgp_inbound_decrypt,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.openpgp_inbound_decrypt = v,
                ),
                demo_mode,
                hl == Some("pref-openpgp-inbound"),
                p,
            ),
            setting_row(
                "pref-openpgp-wkd",
                "通过 WKD 查询收件人公钥",
                Some("向收件人域名发起 Web Key Directory 查询（经本机 gpg；关闭时不发起任何外部请求）"),
                pref_switch(
                    "sw-openpgp-wkd",
                    prefs.openpgp_wkd_lookup,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.openpgp_wkd_lookup = v,
                ),
                demo_mode,
                hl == Some("pref-openpgp-wkd"),
                p,
            ),
            setting_row(
                "pref-openpgp-keyserver",
                "同时查询 keys.openpgp.org",
                Some("从公共 OpenPGP 密钥服务器拉取公钥（经本机 gpg；失败静默）"),
                pref_switch(
                    "sw-openpgp-keyserver",
                    prefs.openpgp_keyserver_lookup,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.openpgp_keyserver_lookup = v,
                ),
                demo_mode,
                hl == Some("pref-openpgp-keyserver"),
                p,
            ),
            setting_row(
                "pref-openpgp-keyring",
                "密钥环同步与公钥导入",
                Some("从本机 GnuPG 密钥环同步已生成/已导入的密钥，或导入联系人的 .asc / .gpg 公钥文件"),
                h_flex()
                    .gap_1p5()
                    .child(
                        Button::new("pgp-sync-keyring-btn")
                            .outline()
                            .compact()
                            .disabled(demo_mode || tab.busy)
                            .label("从本机密钥环同步")
                            .on_click({
                                let app_sync = app_entity.clone();
                                cx.listener(move |this, _, window, cx| {
                                    let tab = this.ensure_openpgp_state(window, cx);
                                    if tab.busy {
                                        return;
                                    }
                                    tab.busy = true;
                                                                        cx.notify();
                                    let app_for_save = app_sync.clone();
                                    cx.spawn(async move |this, cx| {
                                        let res = cx
                                            .background_executor()
                                            .spawn(async move {
                                                let engine =
                                                    kitemail_mail_core::pgp::detect_engine()?;
                                                let keys =
                                                    kitemail_mail_core::pgp::list_keys(&engine)?;
                                                let summary = format!(
                                                    "{} · 密钥 {} 把（含私钥 {} 把）",
                                                    engine.describe(),
                                                    keys.len(),
                                                    keys.iter().filter(|k| k.has_secret).count()
                                                );
                                                Ok::<_, String>((summary, keys))
                                            })
                                            .await;
                                        let _ = this.update(cx, |this, cx| {
                                            let feedback: Option<(bool, String)>;
                                            match res {
                                                Ok((summary, keys)) => {
                                                    let mut counts = (0usize, 0usize);
                                                    let save_err = app_for_save
                                                        .update(cx, |app, cx| {
                                                            app.try_mutate_preferences(
                                                                cx,
                                                                |prefs| {
                                                                    counts =
                                                                        merge_discovered_keys_into_prefs(
                                                                            &mut prefs.pgp_keys,
                                                                            &keys,
                                                                        );
                                                                },
                                                            )
                                                            .err()
                                                        });
                                                    let Some(tab) = this.tabs.openpgp.as_mut()
                                                    else {
                                                        return;
                                                    };
                                                    tab.busy = false;
                                                    tab.engine_status =
                                                        Some((true, SharedString::from(summary)));
                                                    if let Some(err) = save_err {
                                                        feedback = Some((
                                                            false,
                                                            format!("保存同步结果失败：{err}"),
                                                        ));
                                                    } else {
                                                        feedback = Some((
                                                            true,
                                                            format!(
                                                                "已同步本机密钥环：新增 {} 条，更新 {} 条",
                                                                counts.0, counts.1
                                                            ),
                                                        ));
                                                    }
                                                }
                                                Err(e) => {
                                                    if let Some(tab) = this.tabs.openpgp.as_mut() {
                                                        tab.busy = false;
                                                    }
                                                    feedback = Some((false, e));
                                                }
                                            }
                                            if let Some((ok, msg)) = feedback {
                                                this.push_feedback_toast("pref-openpgp", ok, msg, cx);
                                            }
                                            cx.notify();
                                        });
                                    })
                                    .detach();
                                })
                            }),
                    )
                    .child(
                        Button::new("pgp-import-pubkey-btn")
                            .outline()
                            .compact()
                            .disabled(demo_mode || tab.busy)
                            .label("导入公钥文件")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let tab = this.ensure_openpgp_state(window, cx);
                                if tab.busy {
                                    return;
                                }
                                tab.busy = true;
                                                                cx.notify();
                                cx.spawn(async move |this, cx| {
                                    let res = cx
                                        .background_executor()
                                        .spawn(async move {
                                            let Some(path) = rfd::FileDialog::new()
                                                .add_filter(
                                                    "OpenPGP 公钥",
                                                    &["asc", "gpg", "pgp", "pub"],
                                                )
                                                .pick_file()
                                            else {
                                                return Ok(None);
                                            };
                                            let meta = std::fs::metadata(&path)
                                                .map_err(|e| format!("读取公钥文件失败：{e}"))?;
                                            if meta.len() > 2 * 1024 * 1024 {
                                                return Err("公钥文件超过 2 MB 上限".to_string());
                                            }
                                            let bytes = std::fs::read(&path)
                                                .map_err(|e| format!("读取公钥文件失败：{e}"))?;
                                            let engine = kitemail_mail_core::pgp::detect_engine()?;
                                            let msg =
                                                kitemail_mail_core::pgp::import_public_key_bytes(
                                                    &engine, &bytes,
                                                )?;
                                            Ok::<_, String>(Some(msg))
                                        })
                                        .await;
                                    let _ = this.update(cx, |this, cx| {
                                        let mut feedback = None;
                                        if let Some(tab) = this.tabs.openpgp.as_mut() {
                                            tab.busy = false;
                                            feedback = match res {
                                                Ok(Some(msg)) => Some((true, msg)),
                                                Ok(None) => None,
                                                Err(e) => Some((false, e)),
                                            };
                                        }
                                        if let Some((ok, msg)) = feedback {
                                            this.push_feedback_toast("pref-openpgp", ok, msg, cx);
                                        }
                                        cx.notify();
                                    });
                                })
                                .detach();
                            })),
                    )
                    .into_any_element(),
                demo_mode,
                hl == Some("pref-openpgp-keyring"),
                p,
            ),
        ],
        p,
    );

    let mut key_rows: Vec<AnyElement> = Vec::new();
    if prefs.pgp_keys.is_empty() {
        key_rows.push(empty_row("尚未登记 OpenPGP 密钥。", p));
    } else {
        for (idx, k) in prefs.pgp_keys.iter().enumerate() {
            let app_sign = app_entity.clone();
            let app_encrypt = app_entity.clone();
            let app_del = app_entity.clone();
            let key_id = k.id;
            let norm_fp = kitemail_mail_core::pgp::normalize_fingerprint(&k.fingerprint);
            let has_valid_fp = kitemail_mail_core::pgp::is_full_fingerprint(&norm_fp);
            let title = if k.name.trim().is_empty() {
                k.email.clone()
            } else {
                format!("{} <{}>", k.name.trim(), k.email.trim())
            };
            let sub = if has_valid_fp {
                format!(
                    "指纹: {} · {}",
                    norm_fp,
                    if k.has_secret {
                        "含私钥"
                    } else {
                        "仅公钥"
                    }
                )
            } else {
                "未绑定 40 位指纹 · 仅默认签名规则（需完整指纹方可开启默认加密）".to_string()
            };
            key_rows.push(
                h_flex()
                    .w_full()
                    .min_h(px(56.0))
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
                                    .child(SharedString::from(title)),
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
                            .gap_1p5()
                            .flex_shrink_0()
                            .when(has_valid_fp, |row| {
                                let fp_export = norm_fp.clone();
                                row.child(
                                    Button::new(("pgp-copy-pub", idx))
                                        .outline()
                                        .compact()
                                        .disabled(demo_mode || tab.busy)
                                        .label("复制公钥")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let tab = this.ensure_openpgp_state(window, cx);
                                            if tab.busy {
                                                return;
                                            }
                                            tab.busy = true;
                                                                                        cx.notify();
                                            let fp_bg = fp_export.clone();
                                            cx.spawn(async move |this, cx| {
                                                let res = cx
                                                    .background_executor()
                                                    .spawn(async move {
                                                        let engine =
                                                            kitemail_mail_core::pgp::detect_engine(
                                                            )?;
                                                        kitemail_mail_core::pgp::export_public_key_armor(&engine, &fp_bg)
                                                    })
                                                    .await;
                                                let _ = this.update(cx, |this, cx| {
                                                    let mut feedback = None;
                                                    if let Some(tab) = this.tabs.openpgp.as_mut() {
                                                        tab.busy = false;
                                                        match res {
                                                            Ok(armor) => {
                                                                cx.write_to_clipboard(
                                                                    ClipboardItem::new_string(armor),
                                                                );
                                                                feedback = Some((
                                                                    true,
                                                                    "已复制公钥到剪贴板，可直接发给联系人导入".to_string(),
                                                                ));
                                                            }
                                                            Err(e) => {
                                                                feedback = Some((false, e));
                                                            }
                                                        }
                                                    }
                                                    if let Some((ok, msg)) = feedback {
                                                        this.push_feedback_toast(
                                                            "pref-openpgp",
                                                            ok,
                                                            msg,
                                                            cx,
                                                        );
                                                    }
                                                    cx.notify();
                                                });
                                            })
                                            .detach();
                                        })),
                                )
                            })
                            .child(
                                Button::new(("pgp-sign", idx))
                                    .outline()
                                    .compact()
                                    .disabled(demo_mode)
                                    .label(if k.sign_by_default {
                                        "默认签名: 开"
                                    } else {
                                        "默认签名: 关"
                                    })
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        app_sign.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |prefs| {
                                                if let Some(item) = prefs
                                                    .pgp_keys
                                                    .iter_mut()
                                                    .find(|x| x.id == key_id)
                                                {
                                                    item.sign_by_default = !item.sign_by_default;
                                                }
                                            });
                                        });
                                    })),
                            )
                            .child(
                                Button::new(("pgp-encrypt", idx))
                                    .outline()
                                    .compact()
                                    .disabled(demo_mode || (!has_valid_fp && !k.encrypt_by_default))
                                    .when(!has_valid_fp && !k.encrypt_by_default, |b| {
                                        b.tooltip("需填写完整 40 位十六进制指纹才能开启默认加密")
                                    })
                                    .label(if k.encrypt_by_default {
                                        "默认加密: 开"
                                    } else {
                                        "默认加密: 关"
                                    })
                                    .on_click(cx.listener(move |this, _, _window, cx| {
                                        let mut blocked = false;
                                        app_encrypt.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |prefs| {
                                                if let Some(item) = prefs
                                                    .pgp_keys
                                                    .iter_mut()
                                                    .find(|x| x.id == key_id)
                                                {
                                                    let item_valid_fp =
                                                        kitemail_mail_core::pgp::is_full_fingerprint(
                                                            &kitemail_mail_core::pgp::normalize_fingerprint(
                                                                &item.fingerprint,
                                                            ),
                                                        );
                                                    if !item_valid_fp && !item.encrypt_by_default {
                                                        blocked = true;
                                                    } else {
                                                        item.encrypt_by_default =
                                                            !item.encrypt_by_default;
                                                    }
                                                }
                                            });
                                        });
                                        if blocked {
                                            this.push_feedback_toast(
                                                "pref-openpgp",
                                                false,
                                                "开启「默认加密」需要完整的 40 位十六进制指纹",
                                                cx,
                                            );
                                        }
                                    })),
                            )
                            .child(
                                Button::new(("pgp-del", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode)
                                    .icon(IconName::Trash)
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        app_del.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |prefs| {
                                                prefs.pgp_keys.retain(|x| x.id != key_id);
                                            });
                                        });
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
        }
    }

    let app_add = app_entity.clone();
    key_rows.push(
        v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.name_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.email_input).cleanable(true)),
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
                            .child(Input::new(&tab.fp_input).cleanable(true)),
                    )
                    .child(
                        Button::new("pgp-add-btn")
                            .primary()
                            .compact()
                            .disabled(demo_mode || tab.busy)
                            .icon(IconName::Plus)
                            .label(if tab.busy {
                                "核对中…"
                            } else {
                                "登记密钥"
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let tab = this.ensure_openpgp_state(window, cx);
                                if tab.busy {
                                    return;
                                }
                                let email = tab.email_input.read(cx).value().trim().to_string();
                                if email.is_empty() || !email.contains('@') {
                                    this.push_feedback_toast(
                                        "pref-openpgp",
                                        false,
                                        "请输入有效的绑定邮箱地址",
                                        cx,
                                    );
                                    return;
                                }
                                let name = tab.name_input.read(cx).value().trim().to_string();
                                let fp = tab.fp_input.read(cx).value().trim().to_string();
                                if fp.is_empty() {
                                    let save_err = app_add.update(cx, |app, cx| {
                                        app.try_mutate_preferences(cx, |prefs| {
                                            let next_id = prefs
                                                .pgp_keys
                                                .iter()
                                                .map(|k| k.id)
                                                .max()
                                                .unwrap_or(0)
                                                + 1;
                                            prefs.pgp_keys.push(PgpKeyEntry {
                                                id: next_id,
                                                name,
                                                email,
                                                fingerprint: String::new(),
                                                has_secret: false,
                                                trusted: false,
                                                sign_by_default: false,
                                                encrypt_by_default: false,
                                                created_at: chrono::Utc::now()
                                                    .format("%Y-%m-%d")
                                                    .to_string(),
                                            });
                                        })
                                        .err()
                                    });
                                    let tab = this.ensure_openpgp_state(window, cx);
                                    if let Some(err) = save_err {
                                        this.push_feedback_toast(
                                            "pref-openpgp",
                                            false,
                                            format!("保存密钥登记失败：{err}"),
                                            cx,
                                        );
                                        return;
                                    }
                                    let name_in = tab.name_input.clone();
                                    let email_in = tab.email_input.clone();
                                    let fp_in = tab.fp_input.clone();
                                    this.push_feedback_toast(
                                        "pref-openpgp",
                                        true,
                                        "已保存邮箱默认签名规则（未填写 40 位指纹，暂不支持开启「默认加密」）",
                                        cx,
                                    );
                                    name_in.update(cx, |s, cx| s.set_value("", window, cx));
                                    email_in.update(cx, |s, cx| s.set_value("", window, cx));
                                    fp_in.update(cx, |s, cx| s.set_value("", window, cx));
                                    cx.notify();
                                    return;
                                }

                                let Some(norm_fp) = validate_full_fingerprint_input(&fp) else {
                                    this.push_feedback_toast(
                                        "pref-openpgp",
                                        false,
                                        "指纹格式无效：请输入完整的 40 位十六进制指纹（或留空仅作默认签名规则）",
                                        cx,
                                    );
                                    return;
                                };

                                tab.busy = true;
                                                                cx.notify();
                                let app_for_save = app_add.clone();
                                cx.spawn(async move |this, cx| {
                                    let email_bg = email.clone();
                                    let fp_bg = norm_fp.clone();
                                    let (has_secret, bound_note) = cx
                                        .background_executor()
                                        .spawn(async move {
                                            let mut has_secret = false;
                                            let bound_note =
                                                match kitemail_mail_core::pgp::detect_engine() {
                                                    Ok(engine) => {
                                                        let binding =
                                                            kitemail_mail_core::pgp::check_binding(
                                                                &engine, &fp_bg, &email_bg,
                                                            );
                                                        if binding.matched {
                                                            has_secret = binding.has_secret;
                                                            binding.message
                                                        } else {
                                                            format!(
                                                                "{}（已保存登记，未绑定真实密钥）",
                                                                binding.message
                                                            )
                                                        }
                                                    }
                                                    Err(e) => format!(
                                                        "未找到 GnuPG 引擎，无法核对指纹：{e}"
                                                    ),
                                                };
                                            (has_secret, bound_note)
                                        })
                                        .await;
                                    let _ = this.update(cx, |this, cx| {
                                        let save_err = app_for_save.update(cx, |app, cx| {
                                            app.try_mutate_preferences(cx, |prefs| {
                                                let next_id = prefs
                                                    .pgp_keys
                                                    .iter()
                                                    .map(|k| k.id)
                                                    .max()
                                                    .unwrap_or(0)
                                                    + 1;
                                                prefs.pgp_keys.push(PgpKeyEntry {
                                                    id: next_id,
                                                    name,
                                                    email,
                                                    fingerprint: norm_fp,
                                                    has_secret,
                                                    trusted: false,
                                                    sign_by_default: false,
                                                    encrypt_by_default: false,
                                                    created_at: chrono::Utc::now()
                                                        .format("%Y-%m-%d")
                                                        .to_string(),
                                                });
                                            })
                                            .err()
                                        });
                                        let handle = this.window_handle;
                                        let Some(tab) = this.tabs.openpgp.as_mut() else {
                                            return;
                                        };
                                        tab.busy = false;
                                        if let Some(err) = save_err {
                                            this.push_feedback_toast(
                                                "pref-openpgp",
                                                false,
                                                format!("保存密钥登记失败：{err}"),
                                                cx,
                                            );
                                            return;
                                        }
                                        let name_in = tab.name_input.clone();
                                        let email_in = tab.email_input.clone();
                                        let fp_in = tab.fp_input.clone();
                                        this.push_feedback_toast(
                                            "pref-openpgp",
                                            true,
                                            format!("已保存密钥登记。{bound_note}"),
                                            cx,
                                        );
                                        let _ = handle.update(cx, |_, window, cx| {
                                            name_in.update(cx, |s, cx| s.set_value("", window, cx));
                                            email_in
                                                .update(cx, |s, cx| s.set_value("", window, cx));
                                            fp_in.update(cx, |s, cx| s.set_value("", window, cx));
                                        });
                                        cx.notify();
                                    });
                                })
                                .detach();
                            })),
                    )
                    .child({
                        let app_gen = app_entity.clone();
                        Button::new("pgp-gen-btn")
                            .outline()
                            .compact()
                            .disabled(demo_mode || tab.busy)
                            .label("一键生成密钥")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let tab = this.ensure_openpgp_state(window, cx);
                                if tab.busy {
                                    return;
                                }
                                let email = tab.email_input.read(cx).value().trim().to_string();
                                let name = tab.name_input.read(cx).value().trim().to_string();
                                if let Err(msg) =
                                    kitemail_mail_core::pgp::validate_key_uid(&name, &email)
                                {
                                    this.push_feedback_toast("pref-openpgp", false, msg, cx);
                                    return;
                                }
                                tab.busy = true;
                                cx.notify();
                                let app_for_save = app_gen.clone();
                                cx.spawn(async move |this, cx| {
                                    let name_bg = name.clone();
                                    let email_bg = email.clone();
                                    let res = cx
                                        .background_executor()
                                        .spawn(async move {
                                            let engine = kitemail_mail_core::pgp::detect_engine()?;
                                            let key = kitemail_mail_core::pgp::generate_key(
                                                &engine, &name_bg, &email_bg,
                                            )?;
                                            Ok::<_, String>((engine.describe(), key))
                                        })
                                        .await;
                                    let _ = this.update(cx, |this, cx| {
                                        let mut feedback: Option<(bool, String)> = None;
                                        match res {
                                            Ok((engine_desc, key)) => {
                                                let fp = key.fingerprint.clone();
                                                let save_err = app_for_save.update(cx, |app, cx| {
                                                    app.try_mutate_preferences(cx, |prefs| {
                                                        upsert_generated_key_into_prefs(
                                                            &mut prefs.pgp_keys,
                                                            &name,
                                                            &email,
                                                            &fp,
                                                        );
                                                    })
                                                    .err()
                                                });
                                                let handle = this.window_handle;
                                                if let Some(tab) = this.tabs.openpgp.as_mut() {
                                                    tab.busy = false;
                                                    tab.engine_status =
                                                        Some((true, SharedString::from(engine_desc)));
                                                    if let Some(err) = save_err {
                                                        feedback = Some((
                                                            false,
                                                            format!(
                                                                "密钥已生成（{fp}），但保存配置失败：{err}"
                                                            ),
                                                        ));
                                                    } else {
                                                        let name_in = tab.name_input.clone();
                                                        let email_in = tab.email_input.clone();
                                                        let fp_in = tab.fp_input.clone();
                                                        let _ = handle.update(cx, |_, window, cx| {
                                                            name_in.update(cx, |s, cx| {
                                                                s.set_value("", window, cx)
                                                            });
                                                            email_in.update(cx, |s, cx| {
                                                                s.set_value("", window, cx)
                                                            });
                                                            fp_in.update(cx, |s, cx| {
                                                                s.set_value("", window, cx)
                                                            });
                                                        });
                                                        feedback = Some((
                                                            true,
                                                            format!(
                                                                "已生成并绑定密钥：{fp}（含私钥，无口令）"
                                                            ),
                                                        ));
                                                    }
                                                }
                                            }
                                            Err(e) => {
                                                if let Some(tab) = this.tabs.openpgp.as_mut() {
                                                    tab.busy = false;
                                                }
                                                feedback = Some((false, e));
                                            }
                                        }
                                        if let Some((ok, msg)) = feedback {
                                            this.push_feedback_toast("pref-openpgp", ok, msg, cx);
                                        }
                                        cx.notify();
                                    });
                                })
                                .detach();
                            }))
                    }),
            )
            .into_any_element(),
    );

    v_flex()
        .w_full()
        .gap_5()
        .child(setting_group(
            "引擎状态",
            Some("加解密、验签与密钥环读取均通过本机 gpg 命令行完成（无口令密钥优先支持）"),
            CARD_MAX_WIDTH,
            vec![engine_row.into_any_element()],
            p,
        ))
        .child(policy_group)
        .child(setting_group(
            "已登记密钥列表",
            Some("按邮箱绑定默认签名/加密策略（开启默认加密需提供完整 40 位十六进制指纹）；删除仅移除本地登记"),
            CARD_MAX_WIDTH,
            key_rows,
            p,
        ))
        .into_any_element()
}

fn validate_full_fingerprint_input(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != ':')
        .collect();
    if kitemail_mail_core::pgp::is_full_fingerprint(&cleaned) {
        Some(cleaned.to_ascii_uppercase())
    } else {
        None
    }
}

/// 将本机 `gpg` 密钥环发现的可用密钥按 `(小写邮箱, 40位指纹)` 合并入本地设置列表，
/// 刷新 `has_secret` 且保留用户已设置的 `sign_by_default` / `encrypt_by_default`。
fn merge_discovered_keys_into_prefs(
    prefs_keys: &mut Vec<PgpKeyEntry>,
    discovered: &[DiscoveredKey],
) -> (usize, usize) {
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut next_id = prefs_keys.iter().map(|k| k.id).max().unwrap_or(0) + 1;
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();

    for key in discovered {
        if !key.is_usable() {
            continue;
        }
        let fp = kitemail_mail_core::pgp::normalize_fingerprint(&key.fingerprint);
        if !kitemail_mail_core::pgp::is_full_fingerprint(&fp) {
            continue;
        }
        for raw_email in &key.emails {
            let email_trimmed = raw_email.trim();
            if !kitemail_mail_core::pgp::is_valid_recipient_email(email_trimmed) {
                continue;
            }
            let email_norm = email_trimmed.to_ascii_lowercase();
            if let Some(existing) = prefs_keys.iter_mut().find(|item| {
                item.email.trim().to_ascii_lowercase() == email_norm
                    && kitemail_mail_core::pgp::normalize_fingerprint(&item.fingerprint) == fp
            }) {
                if existing.has_secret != key.has_secret {
                    existing.has_secret = key.has_secret;
                    updated += 1;
                }
            } else {
                prefs_keys.push(PgpKeyEntry {
                    id: next_id,
                    name: String::new(),
                    email: email_trimmed.to_string(),
                    fingerprint: fp.clone(),
                    has_secret: key.has_secret,
                    trusted: false,
                    sign_by_default: false,
                    encrypt_by_default: false,
                    created_at: today.clone(),
                });
                next_id += 1;
                added += 1;
            }
        }
    }
    (added, updated)
}

fn upsert_generated_key_into_prefs(
    prefs_keys: &mut Vec<PgpKeyEntry>,
    name: &str,
    email: &str,
    fingerprint: &str,
) {
    let email_norm = email.trim().to_ascii_lowercase();
    let fp_norm = kitemail_mail_core::pgp::normalize_fingerprint(fingerprint);
    if let Some(existing) = prefs_keys.iter_mut().find(|item| {
        item.email.trim().to_ascii_lowercase() == email_norm
            && kitemail_mail_core::pgp::normalize_fingerprint(&item.fingerprint) == fp_norm
    }) {
        existing.has_secret = true;
        if existing.name.trim().is_empty() && !name.trim().is_empty() {
            existing.name = name.trim().to_string();
        }
        return;
    }
    let next_id = prefs_keys.iter().map(|k| k.id).max().unwrap_or(0) + 1;
    prefs_keys.push(PgpKeyEntry {
        id: next_id,
        name: name.trim().to_string(),
        email: email.trim().to_string(),
        fingerprint: fp_norm,
        has_secret: true,
        trusted: false,
        sign_by_default: false,
        encrypt_by_default: false,
        created_at: chrono::Utc::now().format("%Y-%m-%d").to_string(),
    });
}

#[cfg(test)]
mod tests {
    use super::{
        merge_discovered_keys_into_prefs, upsert_generated_key_into_prefs,
        validate_full_fingerprint_input,
    };
    use kitemail_mail_core::config::PgpKeyEntry;
    use kitemail_mail_core::pgp::DiscoveredKey;

    #[test]
    fn fingerprint_input_validation_requires_40_hex_digits() {
        assert_eq!(
            validate_full_fingerprint_input("abcd ef01 2345 6789 abcd ef01 2345 6789 abcd ef01")
                .as_deref(),
            Some("ABCDEF0123456789ABCDEF0123456789ABCDEF01")
        );
        assert!(validate_full_fingerprint_input("LOCAL-12345678").is_none());
        assert!(validate_full_fingerprint_input("1234").is_none());
        assert!(
            validate_full_fingerprint_input("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_none()
        );
    }

    #[test]
    fn merge_discovered_keys_deduplicates_and_preserves_user_flags() {
        let mut prefs_keys = vec![PgpKeyEntry {
            id: 1,
            name: "Alice".to_string(),
            email: "alice@example.com".to_string(),
            fingerprint: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
            has_secret: false,
            trusted: false,
            sign_by_default: true,
            encrypt_by_default: true,
            created_at: "2026-01-01".to_string(),
        }];
        let discovered = vec![
            DiscoveredKey {
                fingerprint: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
                subkey_fingerprints: Vec::new(),
                emails: vec!["Alice@Example.com".to_string()],
                has_secret: true,
                validity: "u".to_string(),
                can_encrypt: true,
                can_sign: true,
            },
            DiscoveredKey {
                fingerprint: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB".to_string(),
                subkey_fingerprints: Vec::new(),
                emails: vec!["bob@example.com".to_string()],
                has_secret: false,
                validity: String::new(),
                can_encrypt: true,
                can_sign: true,
            },
        ];

        let (added, updated) = merge_discovered_keys_into_prefs(&mut prefs_keys, &discovered);
        assert_eq!((added, updated), (1, 1));
        assert_eq!(prefs_keys.len(), 2);
        assert!(prefs_keys[0].has_secret);
        assert!(prefs_keys[0].sign_by_default);
        assert!(prefs_keys[0].encrypt_by_default);
        assert_eq!(prefs_keys[1].id, 2);
        assert_eq!(prefs_keys[1].email, "bob@example.com");

        upsert_generated_key_into_prefs(
            &mut prefs_keys,
            "Bob",
            "bob@example.com",
            "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
        );
        assert_eq!(prefs_keys.len(), 2);
        assert!(prefs_keys[1].has_secret);
        assert_eq!(prefs_keys[1].name, "Bob");
    }
}
