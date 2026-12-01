//! WP-06 新增的 8 个偏好设置一级分页渲染：
//! `Tags`、`Filters`、`SmartFolders`、`OpenPgp`、`CloudStorage`、`Translation`、`ContactsSources`、`Mcp`。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{h_flex, v_flex, Disableable, Selectable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled,
};
use kitemail_mail_core::cache::{CacheStore, TagItem};
use kitemail_mail_core::config::{
    self, AppPreferences, CloudStorageAccount, ContactSourceEntry, FilterField, FilterMatch,
    FilterRule, PgpKeyEntry, SmartFolderConfig,
};
use kitemail_mail_core::secrets;
use kitemail_mail_core::MailRequest;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::avatar::{self, ACCOUNT_ACCENT_COLORS};
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, combo_button_dynamic, setting_group, setting_row,
    CARDS_WIDE_MAX_WIDTH, CARD_MAX_WIDTH,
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

const CONTACT_PROVIDERS: &[(&str, &str)] = &[
    ("通用 CardDAV", "CardDAV"),
    ("iCloud 通讯录", "iCloud"),
    ("Nextcloud 通讯录", "Nextcloud"),
    ("Fastmail 通讯录", "Fastmail"),
];

const FILTER_FIELD_OPTIONS: &[(&str, FilterField)] = &[
    ("发件人", FilterField::From),
    ("收件人", FilterField::To),
    ("主题", FilterField::Subject),
    ("正文", FilterField::Body),
];

const FILTER_MATCH_OPTIONS: &[(&str, FilterMatch)] = &[
    ("包含", FilterMatch::Contains),
    ("完全等于", FilterMatch::Equals),
    ("开头为", FilterMatch::StartsWith),
    ("结尾为", FilterMatch::EndsWith),
];

const SMART_ICON_OPTIONS: &[(&str, &str)] = &[
    ("智能搜索", "folder-search"),
    ("星标重要", "star"),
    ("收件箱", "inbox"),
    ("标签", "tag"),
    ("筛选", "filter"),
];

const TRANSLATION_ENGINES: &[(&str, &str)] = &[
    ("关闭", "off"),
    ("LibreTranslate（自建/开源）", "libretranslate"),
    ("DeepL API", "deepl"),
    ("Google Translate", "google"),
    ("本地 LLM（复用本机推理服务）", "local_llm"),
];

const TRANSLATION_TARGETS: &[(&str, &str)] = &[
    ("跟随应用界面语言", "system"),
    ("简体中文 (zh-CN)", "zh-CN"),
    ("English (en)", "en"),
    ("日本語 (ja)", "ja"),
    ("한국어 (ko)", "ko"),
    ("Français (fr)", "fr"),
    ("Deutsch (de)", "de"),
    ("Español (es)", "es"),
];

fn feedback_banner(fb: Option<&(bool, SharedString)>, p: &HylkiPalette) -> Option<AnyElement> {
    let (ok, msg) = fb?;
    Some(
        div()
            .w_full()
            .max_w(px(CARDS_WIDE_MAX_WIDTH))
            .px_3()
            .py_2()
            .rounded(px(8.0))
            .border_1()
            .border_color(if *ok {
                p.accent.opacity(0.45)
            } else {
                p.danger.opacity(0.45)
            })
            .bg(if *ok {
                p.accent_soft()
            } else {
                p.danger.opacity(0.10)
            })
            .text_xs()
            .text_color(if *ok { p.accent } else { p.danger })
            .child(msg.clone())
            .into_any_element(),
    )
}

fn empty_row(text: &str, p: &HylkiPalette) -> AnyElement {
    div()
        .w_full()
        .px_4()
        .py_3()
        .text_xs()
        .text_color(p.text_muted)
        .child(SharedString::from(text.to_string()))
        .into_any_element()
}

fn pref_switch(
    id: &'static str,
    checked: bool,
    disabled: bool,
    app_entity: Entity<HylkiApp>,
    mutate: impl Fn(&mut AppPreferences, bool) + 'static,
) -> AnyElement {
    bool_switch(id, checked, disabled, move |val, _, cx| {
        app_entity.update(cx, |app, cx| {
            app.mutate_preferences(cx, |p| mutate(p, val));
        });
    })
}

/// MCP 专用开关：走 `mutate_preferences` 统一入口，使能力 / 启用 / 路径变更
/// 立即同步到本地命名管道服务（审计第 21 项）。
fn mcp_pref_switch(
    id: &'static str,
    checked: bool,
    disabled: bool,
    app_entity: Entity<HylkiApp>,
    mutate: impl Fn(&mut AppPreferences, bool) + 'static,
) -> AnyElement {
    bool_switch(id, checked, disabled, move |val, _, cx| {
        app_entity.update(cx, |app, cx| {
            app.mutate_preferences(cx, |p| mutate(p, val));
        });
    })
}

// ===========================================================================
// 1. OpenPGP 密钥
// ===========================================================================

pub(crate) fn render_openpgp(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let (prefs, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.demo_mode)
    };
    let hl = win.highlighted_row_id;

    let engine_row = win
        .pgp_engine_status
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
        Some("收发加解密由本机 GnuPG（gpg）执行；WKD / 密钥服务器查找仅在开关开启时发起外部请求"),
        CARD_MAX_WIDTH,
        vec![
            setting_row(
                "pref-openpgp-engine",
                "本机 GnuPG 引擎",
                Some("检测 gpg.exe（PATH 与常见安装路径），读取版本与真实密钥环"),
                Button::new("pgp-detect-btn")
                    .outline()
                    .compact()
                    .disabled(demo_mode || win.pgp_busy)
                    .label(if win.pgp_busy {
                        "检测中…"
                    } else {
                        "检测本机引擎"
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.pgp_busy {
                            return;
                        }
                        this.pgp_busy = true;
                        this.pgp_feedback = None;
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
                                this.pgp_busy = false;
                                this.pgp_engine_status =
                                    Some((status.0, SharedString::from(status.1)));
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
                Some("从不=全部明文；自动=收件人缺钥或引擎不可用时回退明文；必须=缺钥即拦截发送并保留草稿。Graph 账号暂不支持 OpenPGP 封装"),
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
        ],
        p,
    );

    let mut key_rows: Vec<AnyElement> = Vec::new();
    if prefs.pgp_keys.is_empty() {
        key_rows.push(empty_row("尚未登记 OpenPGP 密钥。", p));
    } else {
        for (idx, k) in prefs.pgp_keys.iter().enumerate() {
            let app_trust = app_entity.clone();
            let app_sign = app_entity.clone();
            let app_del = app_entity.clone();
            let key_id = k.id;
            let title = if k.name.trim().is_empty() {
                k.email.clone()
            } else {
                format!("{} <{}>", k.name.trim(), k.email.trim())
            };
            let sub = format!(
                "指纹: {} · {}",
                k.fingerprint,
                if k.has_secret {
                    "含私钥"
                } else {
                    "仅公钥"
                }
            );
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
                            .child(
                                Button::new(("pgp-trust", idx))
                                    .outline()
                                    .compact()
                                    .disabled(demo_mode)
                                    .label(if k.trusted { "已信任" } else { "信任" })
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        app_trust.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |prefs| {
                                                if let Some(item) = prefs
                                                    .pgp_keys
                                                    .iter_mut()
                                                    .find(|x| x.id == key_id)
                                                {
                                                    item.trusted = !item.trusted;
                                                }
                                            });
                                        });
                                    })),
                            )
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
                            .child(Input::new(&win.pgp_name_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.pgp_email_input).cleanable(true)),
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
                            .child(Input::new(&win.pgp_fp_input).cleanable(true)),
                    )
                    .child(
                        Button::new("pgp-add-btn")
                            .primary()
                            .compact()
                            .disabled(demo_mode || win.pgp_busy)
                            .icon(IconName::Plus)
                            .label(if win.pgp_busy {
                                "核对中…"
                            } else {
                                "登记密钥"
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.pgp_busy {
                                    return;
                                }
                                let email =
                                    this.pgp_email_input.read(cx).value().trim().to_string();
                                if email.is_empty() || !email.contains('@') {
                                    this.pgp_feedback =
                                        Some((false, "请输入有效的绑定邮箱地址".into()));
                                    cx.notify();
                                    return;
                                }
                                let name = this.pgp_name_input.read(cx).value().trim().to_string();
                                let fp = this.pgp_fp_input.read(cx).value().trim().to_string();
                                // 本地登记标识（用户未填指纹）直接生成；填了指纹则先在后台
                                // 与真实密钥环核对，核对通过才标记「含私钥」。
                                if fp.is_empty() {
                                    let local_fp = format!(
                                        "LOCAL-{:08X}",
                                        chrono::Utc::now().timestamp() as u32
                                    );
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
                                                fingerprint: local_fp,
                                                has_secret: false,
                                                trusted: true,
                                                sign_by_default: false,
                                                encrypt_by_default: false,
                                                created_at: chrono::Utc::now()
                                                    .format("%Y-%m-%d")
                                                    .to_string(),
                                            });
                                        })
                                        .err()
                                    });
                                    if let Some(err) = save_err {
                                        this.pgp_feedback = Some((
                                            false,
                                            SharedString::from(format!("保存密钥登记失败：{err}")),
                                        ));
                                        cx.notify();
                                        return;
                                    }
                                    this.pgp_name_input
                                        .update(cx, |s, cx| s.set_value("", window, cx));
                                    this.pgp_email_input
                                        .update(cx, |s, cx| s.set_value("", window, cx));
                                    this.pgp_fp_input
                                        .update(cx, |s, cx| s.set_value("", window, cx));
                                    this.pgp_feedback = Some((
                                        true,
                                        SharedString::from(
                                            "已保存密钥登记。本地登记标识（未填写指纹，未与密钥环绑定）",
                                        ),
                                    ));
                                    cx.notify();
                                    return;
                                }

                                this.pgp_busy = true;
                                this.pgp_feedback = None;
                                cx.notify();
                                let app_for_save = app_add.clone();
                                cx.spawn(async move |this, cx| {
                                    let email_bg = email.clone();
                                    let fp_bg = fp.clone();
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
                                        this.pgp_busy = false;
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
                                                    fingerprint: fp,
                                                    has_secret,
                                                    trusted: true,
                                                    sign_by_default: false,
                                                    encrypt_by_default: false,
                                                    created_at: chrono::Utc::now()
                                                        .format("%Y-%m-%d")
                                                        .to_string(),
                                                });
                                            })
                                            .err()
                                        });
                                        if let Some(err) = save_err {
                                            this.pgp_feedback = Some((
                                                false,
                                                SharedString::from(format!(
                                                    "保存密钥登记失败：{err}"
                                                )),
                                            ));
                                            cx.notify();
                                            return;
                                        }
                                        let handle = this.window_handle;
                                        let name_in = this.pgp_name_input.clone();
                                        let email_in = this.pgp_email_input.clone();
                                        let fp_in = this.pgp_fp_input.clone();
                                        let _ = handle.update(cx, |_, window, cx| {
                                            name_in.update(cx, |s, cx| s.set_value("", window, cx));
                                            email_in
                                                .update(cx, |s, cx| s.set_value("", window, cx));
                                            fp_in.update(cx, |s, cx| s.set_value("", window, cx));
                                        });
                                        this.pgp_feedback = Some((
                                            true,
                                            SharedString::from(format!(
                                                "已保存密钥登记。{bound_note}"
                                            )),
                                        ));
                                        cx.notify();
                                    });
                                })
                                .detach();
                            })),
                    ),
            )
            .into_any_element(),
    );

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_banner(win.pgp_feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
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
            Some("按邮箱绑定默认签名/加密策略；删除仅移除本地登记"),
            CARD_MAX_WIDTH,
            key_rows,
            p,
        ))
        .into_any_element()
}

// ===========================================================================
// 2. 云存储
// ===========================================================================

pub(crate) fn render_cloud_storage(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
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
            let status = win.cloud_status.get(&id).cloned();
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
                                        .disabled(demo_mode || win.cloud_testing)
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
                                                // 密码只存在系统凭据管理器，删除账号时同步清除。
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
        .find(|(_, v)| *v == win.cloud_provider)
        .copied()
        .unwrap_or(("Nextcloud", "Nextcloud"));
    let provider_is_nextcloud = win.cloud_provider == "Nextcloud";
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
                            let _ = win_cp.update(cx, |w, cx| {
                                w.cloud_provider = val.to_string();
                                cx.notify();
                            });
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.cloud_name_input).cleanable(true)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.cloud_url_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.cloud_user_input).cleanable(true)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&win.cloud_password_input))),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.cloud_bucket_input).cleanable(true)),
                    )
                    .when(provider_is_nextcloud, |row| {
                        row.child(
                            Button::new("cloud-form-test-btn")
                                .ghost()
                                .compact()
                                .disabled(demo_mode || win.cloud_testing)
                                .label("测试连接")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let server_url =
                                        this.cloud_url_input.read(cx).value().trim().to_string();
                                    let username =
                                        this.cloud_user_input.read(cx).value().trim().to_string();
                                    let bucket_or_path =
                                        this.cloud_bucket_input.read(cx).value().trim().to_string();
                                    let password = this
                                        .cloud_password_input
                                        .read(cx)
                                        .value()
                                        .trim()
                                        .to_string();
                                    if server_url.is_empty() || username.is_empty() {
                                        this.cloud_feedback =
                                            Some((false, "请先填写服务器地址与用户名".into()));
                                        cx.notify();
                                        return;
                                    }
                                    if password.is_empty() {
                                        this.cloud_feedback =
                                            Some((false, "请先填写密码（应用密码）".into()));
                                        cx.notify();
                                        return;
                                    }
                                    // 未保存表单只探测连接，不写入凭据管理器。
                                    this.test_cloud_form_connection(
                                        CloudStorageAccount {
                                            id: 0,
                                            provider: this.cloud_provider.clone(),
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
                            .disabled(demo_mode || !provider_is_nextcloud || win.cloud_testing)
                            .icon(IconName::Plus)
                            .label("添加云盘")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.cloud_testing {
                                    return;
                                }
                                if this.cloud_provider != "Nextcloud" {
                                    this.cloud_feedback = Some((
                                        false,
                                        "该提供商暂未开放，当前仅支持 Nextcloud".into(),
                                    ));
                                    cx.notify();
                                    return;
                                }
                                let name =
                                    this.cloud_name_input.read(cx).value().trim().to_string();
                                let url = this.cloud_url_input.read(cx).value().trim().to_string();
                                if name.is_empty() || url.is_empty() {
                                    this.cloud_feedback =
                                        Some((false, "请填写账号名称与服务器地址".into()));
                                    cx.notify();
                                    return;
                                }
                                let user =
                                    this.cloud_user_input.read(cx).value().trim().to_string();
                                let bucket =
                                    this.cloud_bucket_input.read(cx).value().trim().to_string();
                                let password = this
                                    .cloud_password_input
                                    .read(cx)
                                    .value()
                                    .trim()
                                    .to_string();
                                let provider = this.cloud_provider.clone();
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
                                    this.cloud_feedback = Some((
                                        false,
                                        SharedString::from(format!("添加云存储账号失败：{err}")),
                                    ));
                                    cx.notify();
                                    return;
                                }
                                this.clear_cloud_form(window, cx);
                                this.cloud_feedback = Some((true, "已添加云存储账号配置".into()));
                                // 凭据写入与连接测试解耦：先确保密码写入凭据管理器，再触发测试。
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
        .when_some(feedback_banner(win.cloud_feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .child(policy_group)
        .child(setting_group("云存储账号", None, CARD_MAX_WIDTH, rows, p))
        .into_any_element()
}

// ===========================================================================
// 3. 通讯录源
// ===========================================================================

pub(crate) fn render_contacts_sources(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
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
                        // 审计第 20 项：开关切换后立刻刷新补全候选缓存
                        //（worker 查询按新开关口径回发，事件侧同步过滤写信副本）。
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
                                    .disabled(demo_mode || win.cs_busy)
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
                                    .disabled(demo_mode || win.cs_busy)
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
                                    .disabled(demo_mode || win.cs_busy)
                                    .icon(IconName::Trash)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.cs_busy {
                                            return;
                                        }
                                        let save_err = app_del.update(cx, |app, cx| {
                                            app.try_mutate_preferences(cx, |prefs| {
                                                prefs.contact_sources.retain(|x| x.id != id);
                                            })
                                            .err()
                                        });
                                        if let Some(err) = save_err {
                                            this.cs_feedback = Some((
                                                false,
                                                SharedString::from(format!(
                                                    "删除通讯录源失败：{err}"
                                                )),
                                            ));
                                            cx.notify();
                                            return;
                                        }
                                        this.cs_busy = true;
                                        this.cs_feedback = Some((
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
                                                this.cs_busy = false;
                                                this.cs_feedback = Some(match cleanup {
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
                                                let _ = app_after.update(cx, |app, _| {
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
        .find(|(_, v)| *v == win.cs_provider)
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
                            let _ = win_cs.update(cx, |w, cx| {
                                w.cs_provider = val.to_string();
                                cx.notify();
                            });
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.cs_name_input).cleanable(true)),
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
                            .child(Input::new(&win.cs_url_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.cs_user_input).cleanable(true)),
                    )
                    .child(div().flex_1().child(Input::new(&win.cs_password_input))),
            )
            .child(
                h_flex().w_full().gap_2().items_center().child(
                    Button::new("cs-add-btn")
                        .primary()
                        .compact()
                        .disabled(demo_mode || win.cs_busy)
                        .icon(IconName::Plus)
                        .label("添加源")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let name = this.cs_name_input.read(cx).value().trim().to_string();
                            let url = this.cs_url_input.read(cx).value().trim().to_string();
                            if name.is_empty() || url.is_empty() {
                                this.cs_feedback =
                                    Some((false, "请填写通讯录名称与 CardDAV 地址".into()));
                                cx.notify();
                                return;
                            }
                            let user = this.cs_user_input.read(cx).value().trim().to_string();
                            let password =
                                this.cs_password_input.read(cx).value().trim().to_string();
                            let provider = this.cs_provider.clone();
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
                            if let Some(err) = save_err {
                                this.cs_feedback = Some((
                                    false,
                                    SharedString::from(format!("添加 CardDAV 通讯录源失败：{err}")),
                                ));
                                cx.notify();
                                return;
                            }
                            this.cs_name_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            this.cs_url_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            this.cs_user_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            this.cs_password_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            // 审计第 20 项：添加后立即验证凭据并发现地址簿
                            //（带密码时先写入凭据管理器），结果异步回显。
                            if let Some(source) = new_source {
                                let secret = (!password.is_empty()).then_some(password);
                                this.run_carddav_connection_test(source, secret, cx);
                            } else {
                                this.cs_feedback = Some((true, "已保存 CardDAV 通讯录源".into()));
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
        .when_some(feedback_banner(win.cs_feedback.as_ref(), p), |el, b| {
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

// ===========================================================================
// 4. 标签（SQLite `tags` 表）
// ===========================================================================

fn sync_app_tags(app_entity: &Entity<HylkiApp>, tags: Vec<TagItem>, cx: &mut gpui_kit::AsyncApp) {
    let _ = app_entity.update(cx, |app, cx| {
        app.available_tags = tags;
        if let Some(ref w) = app.worker {
            w.send(MailRequest::ListTags);
        }
        cx.notify();
    });
}

pub(crate) fn render_tags(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let demo_mode = app_entity.read(cx).demo_mode;

    let mut rows: Vec<AnyElement> = Vec::new();
    if let Some(err) = win.tags_load_error.as_ref() {
        rows.push(
            h_flex()
                .w_full()
                .px_4()
                .py_3()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(p.danger)
                        .child(SharedString::from(format!("加载标签失败：{err}"))),
                )
                .child(
                    Button::new("tags-retry-load")
                        .outline()
                        .compact()
                        .label("重试")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tags_load_error = None;
                            this.ensure_tags_loaded(cx);
                            cx.notify();
                        })),
                )
                .into_any_element(),
        );
    } else if win.tags_loading && win.cached_tags.is_empty() {
        rows.push(empty_row("正在加载自定义标签…", p));
    } else if win.cached_tags.is_empty() {
        rows.push(empty_row("尚未创建自定义标签，可在下方添加。", p));
    } else {
        for (idx, tag) in win.cached_tags.iter().enumerate() {
            let dot_color = avatar::parse_hex_color(&tag.color).unwrap_or(p.accent);
            let tag_id = tag.id;
            let tag_clone = tag.clone();
            let app_for_delete = app_entity.clone();
            let sc_text = tag
                .shortcut
                .map(|s| format!("快捷键 {s}"))
                .unwrap_or_else(|| "无快捷键".to_string());
            rows.push(
                h_flex()
                    .id(("tag-row", idx))
                    .w_full()
                    .min_h(px(50.0))
                    .px_4()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2p5()
                            .items_center()
                            .child(div().size(px(12.0)).rounded(px(999.0)).bg(dot_color))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text)
                                    .truncate()
                                    .child(SharedString::from(tag.name.clone())),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.0))
                                    .bg(p.surface)
                                    .border_1()
                                    .border_color(p.border)
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .child(SharedString::from(sc_text)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                Button::new(("tag-edit", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode || win.tags_saving)
                                    .icon(IconName::Pencil)
                                    .tooltip("编辑标签")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.editing_tag_id = Some(tag_clone.id);
                                        this.tag_color = tag_clone.color.clone();
                                        this.tag_shortcut = tag_clone.shortcut;
                                        this.tag_name_input.update(cx, |s, cx| {
                                            s.set_value(tag_clone.name.clone(), window, cx)
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(("tag-del", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode || win.tags_saving)
                                    .icon(IconName::Trash)
                                    .tooltip("删除标签")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.tags_saving {
                                            return;
                                        }
                                        this.tags_saving = true;
                                        cx.notify();
                                        let app_for_delete = app_for_delete.clone();
                                        cx.spawn(async move |this, cx| {
                                            let result = cx
                                                .background_executor()
                                                .spawn(async move {
                                                    CacheStore::open_for_data_dir(
                                                        &config::data_dir(),
                                                    )
                                                    .and_then(|mut s| {
                                                        s.delete_tag(tag_id)?;
                                                        s.list_tags()
                                                    })
                                                })
                                                .await;
                                            let ok_list = match result {
                                                Ok(list) => {
                                                    sync_app_tags(
                                                        &app_for_delete,
                                                        list.clone(),
                                                        cx,
                                                    );
                                                    Ok(list)
                                                }
                                                Err(e) => Err(e),
                                            };
                                            let _ = this.update(cx, |this, cx| {
                                                this.tags_saving = false;
                                                match ok_list {
                                                    Ok(list) => {
                                                        this.cached_tags = list;
                                                        this.tags_loaded = true;
                                                        this.tags_load_error = None;
                                                        if this.editing_tag_id == Some(tag_id) {
                                                            this.editing_tag_id = None;
                                                        }
                                                        this.tag_feedback =
                                                            Some((true, "已删除标签".into()));
                                                    }
                                                    Err(e) => {
                                                        this.tag_feedback =
                                                            Some((false, SharedString::from(e)));
                                                    }
                                                }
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

    // 调色板圆点
    let mut palette_row = h_flex().gap_1p5().flex_wrap().items_center();
    for (idx, &(_label, hex)) in ACCOUNT_ACCENT_COLORS.iter().enumerate() {
        let col = avatar::parse_hex_color(hex).unwrap_or(p.accent);
        let selected = win.tag_color.eq_ignore_ascii_case(hex);
        palette_row = palette_row.child(
            div()
                .id(("tag-palette", idx))
                .size(px(22.0))
                .rounded(px(999.0))
                .bg(col)
                .border_2()
                .border_color(if selected { p.text } else { p.surface_raised })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tag_color = hex.to_string();
                    cx.notify();
                }))
                .into_any_element(),
        );
    }

    let shortcut_options: &[(&str, Option<u8>)] = &[
        ("无快捷键", None),
        ("1", Some(1)),
        ("2", Some(2)),
        ("3", Some(3)),
        ("4", Some(4)),
        ("5", Some(5)),
        ("6", Some(6)),
        ("7", Some(7)),
        ("8", Some(8)),
        ("9", Some(9)),
    ];
    let sc_label = shortcut_options
        .iter()
        .find(|(_, v)| *v == win.tag_shortcut)
        .map(|(l, _)| *l)
        .unwrap_or("无快捷键");
    let win_sc = cx.entity();

    let is_editing = win.editing_tag_id.is_some();
    rows.push(
        v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_2p5()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.tag_name_input).cleanable(true)),
                    )
                    .child(combo_button(
                        "cb-tag-shortcut",
                        sc_label,
                        shortcut_options,
                        win.tag_shortcut,
                        demo_mode,
                        move |val, _, cx| {
                            let _ = win_sc.update(cx, |w, cx| {
                                w.tag_shortcut = val;
                                cx.notify();
                            });
                        },
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(palette_row)
                    .child(
                        h_flex()
                            .gap_1p5()
                            .when(is_editing, |el| {
                                el.child(
                                    Button::new("tag-cancel-edit")
                                        .outline()
                                        .compact()
                                        .label("取消")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.editing_tag_id = None;
                                            this.tag_name_input
                                                .update(cx, |s, cx| s.set_value("", window, cx));
                                            cx.notify();
                                        })),
                                )
                            })
                            .child({
                                let app_for_save = app_entity.clone();
                                Button::new("tag-save-btn")
                                    .primary()
                                    .compact()
                                    .disabled(demo_mode || win.tags_saving)
                                    .icon(if is_editing {
                                        IconName::Check
                                    } else {
                                        IconName::Plus
                                    })
                                    .label(if is_editing {
                                        "保存修改"
                                    } else {
                                        "添加标签"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.tags_saving {
                                            return;
                                        }
                                        let name =
                                            this.tag_name_input.read(cx).value().trim().to_string();
                                        let editing_id = this.editing_tag_id;
                                        let color = this.tag_color.clone();
                                        let shortcut = this.tag_shortcut;
                                        let app_for_save = app_for_save.clone();
                                        this.tags_saving = true;
                                        cx.notify();
                                        cx.spawn(async move |this, cx| {
                                            let result = cx
                                                .background_executor()
                                                .spawn(async move {
                                                    CacheStore::open_for_data_dir(
                                                        &config::data_dir(),
                                                    )
                                                    .and_then(|mut store| {
                                                        store.upsert_tag(
                                                            editing_id, &name, &color, shortcut,
                                                        )?;
                                                        store.list_tags()
                                                    })
                                                })
                                                .await;
                                            let ok_list = match result {
                                                Ok(list) => {
                                                    sync_app_tags(&app_for_save, list.clone(), cx);
                                                    Ok(list)
                                                }
                                                Err(e) => Err(e),
                                            };
                                            let clear_handle = this
                                                .update(cx, |this, cx| {
                                                    this.tags_saving = false;
                                                    match ok_list {
                                                        Ok(list) => {
                                                            this.cached_tags = list;
                                                            this.tags_loaded = true;
                                                            this.tags_load_error = None;
                                                            this.editing_tag_id = None;
                                                            this.tag_shortcut = None;
                                                            this.tag_feedback = Some((
                                                                true,
                                                                "已保存到 SQLite tags 表".into(),
                                                            ));
                                                            let handle = this.window_handle;
                                                            let input = this.tag_name_input.clone();
                                                            cx.notify();
                                                            Some((handle, input))
                                                        }
                                                        Err(e) => {
                                                            this.tag_feedback = Some((
                                                                false,
                                                                SharedString::from(e),
                                                            ));
                                                            cx.notify();
                                                            None
                                                        }
                                                    }
                                                })
                                                .ok()
                                                .flatten();
                                            if let Some((handle, input)) = clear_handle {
                                                let _ = handle.update(cx, |_, window, cx| {
                                                    input.update(cx, |s, cx| {
                                                        s.set_value("", window, cx)
                                                    });
                                                });
                                            }
                                        })
                                        .detach();
                                    }))
                            }),
                    ),
            )
            .into_any_element(),
    );

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_banner(win.tag_feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .child(setting_group(
            "自定义标签（SQLite tags 表）",
            Some("支持调色板颜色圆点与 1..9 数字快捷键绑定"),
            CARD_MAX_WIDTH,
            rows,
            p,
        ))
        .into_any_element()
}

// ===========================================================================
// 5. 过滤器规则
// ===========================================================================

pub(crate) fn render_filters(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let (prefs, accounts, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.accounts.clone(), app.demo_mode)
    };

    let mut rows: Vec<AnyElement> = Vec::new();
    if prefs.filter_rules.is_empty() {
        rows.push(empty_row("尚未创建自动化过滤规则。", p));
    } else {
        for (idx, rule) in prefs.filter_rules.iter().enumerate() {
            let app_tog = app_entity.clone();
            let app_del = app_entity.clone();
            let id = rule.id;
            let field_str = FILTER_FIELD_OPTIONS
                .iter()
                .find(|(_, f)| *f == rule.field)
                .map(|(l, _)| *l)
                .unwrap_or("发件人");
            let match_str = FILTER_MATCH_OPTIONS
                .iter()
                .find(|(_, m)| *m == rule.matcher)
                .map(|(l, _)| *l)
                .unwrap_or("包含");
            let mut actions = Vec::new();
            if !rule.move_to_folder.is_empty() {
                actions.push(format!("移动到 {}", rule.move_to_folder));
            }
            if rule.archive {
                actions.push("归档".to_string());
            }
            if rule.star {
                actions.push("标星".to_string());
            }
            if rule.mark_read {
                actions.push("标为已读".to_string());
            }
            if !rule.apply_tag.is_empty() {
                actions.push(format!("打标签 {}", rule.apply_tag));
            }
            if !rule.forward_to.is_empty() {
                actions.push(format!("转发 {}", rule.forward_to));
            }
            let sub = format!(
                "{field_str} {match_str} “{}” → {}",
                rule.value,
                if actions.is_empty() {
                    "无动作".to_string()
                } else {
                    actions.join("、")
                }
            );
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
                                    .child(SharedString::from(if rule.name.trim().is_empty() {
                                        format!("规则 #{}", rule.id)
                                    } else {
                                        rule.name.clone()
                                    })),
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
                                Switch::new(("flt-sw", idx))
                                    .checked(rule.enabled)
                                    .disabled(demo_mode)
                                    .on_click(cx.listener(move |_, checked, _, cx| {
                                        let checked = *checked;
                                        app_tog.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |prefs| {
                                                if let Some(r) = prefs
                                                    .filter_rules
                                                    .iter_mut()
                                                    .find(|x| x.id == id)
                                                {
                                                    r.enabled = checked;
                                                }
                                            });
                                        });
                                    })),
                            )
                            .child(
                                Button::new(("flt-del", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode)
                                    .icon(IconName::Trash)
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        app_del.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, |prefs| {
                                                prefs.filter_rules.retain(|x| x.id != id);
                                            });
                                        });
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
        }
    }

    let field_lbl = FILTER_FIELD_OPTIONS
        .iter()
        .find(|(_, f)| *f == win.filter_field)
        .map(|(l, _)| *l)
        .unwrap_or("发件人");
    let match_lbl = FILTER_MATCH_OPTIONS
        .iter()
        .find(|(_, m)| *m == win.filter_matcher)
        .map(|(l, _)| *l)
        .unwrap_or("包含");
    let mut acc_opts: Vec<(SharedString, String)> =
        vec![(SharedString::from("全部账号"), String::new())];
    for a in &accounts {
        acc_opts.push((SharedString::from(a.email.clone()), a.email.clone()));
    }
    let acc_lbl = acc_opts
        .iter()
        .find(|(_, e)| e == &win.filter_account_email)
        .map(|(l, _)| l.clone())
        .unwrap_or_else(|| SharedString::from("全部账号"));

    let win_f = cx.entity();
    let win_m = cx.entity();
    let win_a = cx.entity();
    let app_add = app_entity.clone();
    let app_run = app_entity.clone();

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
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.filter_name_input).cleanable(true)),
                    )
                    .child(combo_button_dynamic(
                        "cb-flt-account",
                        acc_lbl,
                        acc_opts,
                        win.filter_account_email.clone(),
                        demo_mode,
                        move |val, _, cx| {
                            let _ = win_a.update(cx, |w, cx| {
                                w.filter_account_email = val;
                                cx.notify();
                            });
                        },
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(combo_button(
                        "cb-flt-field",
                        field_lbl,
                        FILTER_FIELD_OPTIONS,
                        win.filter_field,
                        demo_mode,
                        move |val, _, cx| {
                            let _ = win_f.update(cx, |w, cx| {
                                w.filter_field = val;
                                cx.notify();
                            });
                        },
                    ))
                    .child(combo_button(
                        "cb-flt-match",
                        match_lbl,
                        FILTER_MATCH_OPTIONS,
                        win.filter_matcher,
                        demo_mode,
                        move |val, _, cx| {
                            let _ = win_m.update(cx, |w, cx| {
                                w.filter_matcher = val;
                                cx.notify();
                            });
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.filter_value_input).cleanable(true)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.filter_folder_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.filter_tag_input).cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.filter_forward_input).cleanable(true)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Button::new("flt-opt-archive")
                                    .outline()
                                    .compact()
                                    .selected(win.filter_archive)
                                    .label("归档")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.filter_archive = !this.filter_archive;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("flt-opt-star")
                                    .outline()
                                    .compact()
                                    .selected(win.filter_star)
                                    .label("标星")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.filter_star = !this.filter_star;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("flt-opt-read")
                                    .outline()
                                    .compact()
                                    .selected(win.filter_mark_read)
                                    .label("标为已读")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.filter_mark_read = !this.filter_mark_read;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        Button::new("flt-add-btn")
                            .primary()
                            .compact()
                            .disabled(demo_mode)
                            .icon(IconName::Plus)
                            .label("添加规则")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let value =
                                    this.filter_value_input.read(cx).value().trim().to_string();
                                if value.is_empty() {
                                    this.filter_feedback =
                                        Some((false, "请填写过滤匹配关键词".into()));
                                    cx.notify();
                                    return;
                                }
                                let name =
                                    this.filter_name_input.read(cx).value().trim().to_string();
                                let move_to_folder =
                                    this.filter_folder_input.read(cx).value().trim().to_string();
                                let apply_tag =
                                    this.filter_tag_input.read(cx).value().trim().to_string();
                                let forward_to = this
                                    .filter_forward_input
                                    .read(cx)
                                    .value()
                                    .trim()
                                    .to_string();
                                let rule = FilterRule {
                                    id: 0,
                                    name,
                                    account_email: this.filter_account_email.clone(),
                                    enabled: true,
                                    match_all: true,
                                    field: this.filter_field,
                                    matcher: this.filter_matcher,
                                    value,
                                    move_to_folder,
                                    archive: this.filter_archive,
                                    star: this.filter_star,
                                    mark_read: this.filter_mark_read,
                                    apply_tag,
                                    forward_to,
                                };
                                let save_err = app_add.update(cx, |app, cx| {
                                    app.try_mutate_preferences(cx, |prefs| {
                                        let next_id = prefs
                                            .filter_rules
                                            .iter()
                                            .map(|r| r.id)
                                            .max()
                                            .unwrap_or(0)
                                            + 1;
                                        let mut r = rule;
                                        r.id = next_id;
                                        prefs.filter_rules.push(r);
                                    })
                                    .err()
                                });
                                if let Some(err) = save_err {
                                    this.filter_feedback = Some((
                                        false,
                                        SharedString::from(format!("保存过滤器规则失败：{err}")),
                                    ));
                                    cx.notify();
                                    return;
                                }
                                this.filter_name_input
                                    .update(cx, |s, cx| s.set_value("", window, cx));
                                this.filter_value_input
                                    .update(cx, |s, cx| s.set_value("", window, cx));
                                this.filter_folder_input
                                    .update(cx, |s, cx| s.set_value("", window, cx));
                                this.filter_tag_input
                                    .update(cx, |s, cx| s.set_value("", window, cx));
                                this.filter_forward_input
                                    .update(cx, |s, cx| s.set_value("", window, cx));
                                this.filter_archive = false;
                                this.filter_star = false;
                                this.filter_mark_read = false;
                                this.filter_feedback = Some((true, "已添加过滤器规则".into()));
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element(),
    );

    let run_group = setting_group(
        "立即运行",
        Some("由后台 worker 按已启用规则处理现有邮件（打标签 / 标为已读 / 标星 / 移动或归档 / 转发），完成后回报扫描、命中与失败数"),
        CARD_MAX_WIDTH,
        vec![setting_row(
            "pref-filters-manage",
            "在现有邮件上运行过滤器",
            Some("仅处理已开启的规则；正文条件需要正文已缓存，缺正文的邮件留待下次"),
            Button::new("flt-run-now")
                .outline()
                .compact()
                .disabled(demo_mode || prefs.filter_rules.is_empty())
                .icon(IconName::Play)
                .label("立即在现有邮件上运行")
                .on_click(cx.listener(move |this, _, _, cx| {
                    // 界面线程不再直接开库扫描：交给 worker 执行并回报结果。
                    let mut sent = false;
                    app_run.update(cx, |app, _cx| {
                        if let Some(ref w) = app.worker {
                            w.send(MailRequest::RunFilterRules {
                                folder_ids: Vec::new(),
                            });
                            sent = true;
                        }
                    });
                    this.filter_feedback = Some(if sent {
                        (true, SharedString::from("已在后台开始运行过滤规则…"))
                    } else {
                        (false, SharedString::from("邮件后台尚未就绪，请稍后再试"))
                    });
                    cx.notify();
                }))
                .into_any_element(),
            demo_mode,
            win.highlighted_row_id == Some("pref-filters-manage"),
            p,
        )],
        p,
    );

    // 历史规则里可能早已填了转发目标却从未真正投递，因此在用户明确确认前
    // worker 只统计「本应转发」，不会静默开跑。
    let forward_pending_confirm = !prefs.filter_forward_delivery_confirmed
        && prefs
            .filter_rules
            .iter()
            .any(|r| r.enabled && !r.forward_to.trim().is_empty());
    let mut groups = vec![run_group];
    if forward_pending_confirm {
        let app_confirm = app_entity.clone();
        groups.push(setting_group(
            "自动转发",
            Some("至少有 1 条启用的规则配置了转发目标。确认前不会真实发信，规则只会记录「本应转发」的邮件"),
            CARD_MAX_WIDTH,
            vec![setting_row(
                "pref-filters-forward-confirm",
                "允许按规则自动转发",
                Some("开启后新到达的匹配邮件会通过发件箱投递到转发目标；同一封邮件同一目标只转发一次"),
                Button::new("flt-forward-confirm")
                    .primary()
                    .compact()
                    .disabled(demo_mode)
                    .icon(IconName::Check)
                    .label("确认启用自动转发")
                    .on_click(cx.listener(move |_this, _, _, cx| {
                        app_confirm.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |prefs| {
                                prefs.filter_forward_delivery_confirmed = true;
                            });
                            cx.notify();
                        });
                        cx.notify();
                    }))
                    .into_any_element(),
                demo_mode,
                win.highlighted_row_id == Some("pref-filters-forward-confirm"),
                p,
            )],
            p,
        ));
    }

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_banner(win.filter_feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .children(groups)
        .child(setting_group(
            "自动化规则列表",
            None,
            CARD_MAX_WIDTH,
            rows,
            p,
        ))
        .into_any_element()
}

// ===========================================================================
// 6. 智能文件夹
// ===========================================================================

pub(crate) fn render_smart_folders(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let (prefs, accounts, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.accounts.clone(), app.demo_mode)
    };

    let mut rows: Vec<AnyElement> = Vec::new();
    if prefs.smart_folders.is_empty() {
        rows.push(empty_row("尚未创建智能文件夹。", p));
    } else {
        for (idx, sf) in prefs.smart_folders.iter().enumerate() {
            let app_del = app_entity.clone();
            let id = sf.id;
            let scope = if sf.account_email.is_empty() {
                "全部账号".to_string()
            } else {
                sf.account_email.clone()
            };
            let sub = format!("{scope} · 查询: {}", sf.query);
            rows.push(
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
                                    .text_color(p.text)
                                    .truncate()
                                    .child(SharedString::from(sf.name.clone())),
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
                        Button::new(("sf-del", idx))
                            .ghost()
                            .compact()
                            .disabled(demo_mode)
                            .icon(IconName::Trash)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                app_del.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, |prefs| {
                                        prefs.smart_folders.retain(|x| x.id != id);
                                    });
                                });
                            })),
                    )
                    .into_any_element(),
            );
        }
    }

    let (icon_lbl, icon_cur) = SMART_ICON_OPTIONS
        .iter()
        .find(|(_, v)| *v == win.smart_icon)
        .copied()
        .unwrap_or(("智能搜索", "folder-search"));
    let mut acc_opts: Vec<(SharedString, String)> =
        vec![(SharedString::from("全部账号"), String::new())];
    for a in &accounts {
        acc_opts.push((SharedString::from(a.email.clone()), a.email.clone()));
    }
    let acc_lbl = acc_opts
        .iter()
        .find(|(_, e)| e == &win.smart_account_email)
        .map(|(l, _)| l.clone())
        .unwrap_or_else(|| SharedString::from("全部账号"));

    let win_icon = cx.entity();
    let win_acc = cx.entity();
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
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.smart_name_input).cleanable(true)),
                    )
                    .child(combo_button(
                        "cb-sf-icon",
                        icon_lbl,
                        SMART_ICON_OPTIONS,
                        icon_cur,
                        demo_mode,
                        move |val, _, cx| {
                            let _ = win_icon.update(cx, |w, cx| {
                                w.smart_icon = val.to_string();
                                cx.notify();
                            });
                        },
                    ))
                    .child(combo_button_dynamic(
                        "cb-sf-acc",
                        acc_lbl,
                        acc_opts,
                        win.smart_account_email.clone(),
                        demo_mode,
                        move |val, _, cx| {
                            let _ = win_acc.update(cx, |w, cx| {
                                w.smart_account_email = val;
                                cx.notify();
                            });
                        },
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&win.smart_query_input).cleanable(true)),
                    )
                    .child(
                        Button::new("sf-add-btn")
                            .primary()
                            .compact()
                            .disabled(demo_mode)
                            .icon(IconName::Plus)
                            .label("创建智能文件夹")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let name =
                                    this.smart_name_input.read(cx).value().trim().to_string();
                                let query =
                                    this.smart_query_input.read(cx).value().trim().to_string();
                                if name.is_empty() || query.is_empty() {
                                    this.smart_feedback =
                                        Some((false, "请填写名称与搜索表达式".into()));
                                    cx.notify();
                                    return;
                                }
                                let icon = this.smart_icon.clone();
                                let account_email = this.smart_account_email.clone();
                                let save_err = app_add.update(cx, |app, cx| {
                                    app.try_mutate_preferences(cx, |prefs| {
                                        let next_id = prefs
                                            .smart_folders
                                            .iter()
                                            .map(|s| s.id)
                                            .max()
                                            .unwrap_or(0)
                                            + 1;
                                        prefs.smart_folders.push(SmartFolderConfig {
                                            id: next_id,
                                            name,
                                            icon,
                                            query,
                                            account_email,
                                        });
                                    })
                                    .err()
                                });
                                if let Some(err) = save_err {
                                    this.smart_feedback = Some((
                                        false,
                                        SharedString::from(format!("创建智能文件夹失败：{err}")),
                                    ));
                                    cx.notify();
                                    return;
                                }
                                this.smart_name_input
                                    .update(cx, |s, cx| s.set_value("", window, cx));
                                this.smart_query_input
                                    .update(cx, |s, cx| s.set_value("", window, cx));
                                this.smart_feedback = Some((true, "已创建智能文件夹".into()));
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element(),
    );

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_banner(win.smart_feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .child(setting_group(
            "智能文件夹（动态虚拟视图）",
            Some("支持搜索语法如 from:alice is:unread has:attachment"),
            CARD_MAX_WIDTH,
            rows,
            p,
        ))
        .into_any_element()
}

// ===========================================================================
// 7. 翻译
// ===========================================================================

pub(crate) fn render_translation(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let (prefs, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.demo_mode)
    };
    let hl = win.highlighted_row_id;

    let (engine_lbl, engine_cur) = TRANSLATION_ENGINES
        .iter()
        .find(|(_, v)| *v == prefs.translation_engine)
        .copied()
        .unwrap_or(("关闭", "off"));
    let (target_lbl, target_cur) = TRANSLATION_TARGETS
        .iter()
        .find(|(_, v)| *v == prefs.translation_target_language)
        .copied()
        .unwrap_or(("跟随应用界面语言", "system"));

    let app_eng = app_entity.clone();
    let app_tgt = app_entity.clone();
    // 审计第 19 项：只有已接入的引擎（本阶段 LibreTranslate）才允许保存 / 测试。
    let engine_wired =
        kitemail_mail_core::translate::EngineKind::from_config(&prefs.translation_engine).is_some();

    let engine_group = setting_group(
        "翻译引擎",
        Some("仅在您点击翻译时发送邮件文本到所选引擎"),
        CARD_MAX_WIDTH,
        vec![
            setting_row(
                "pref-translation-engine",
                "翻译服务",
                Some("支持 LibreTranslate / DeepL / Google / 本地 LLM"),
                combo_button(
                    "cb-trans-engine",
                    engine_lbl,
                    TRANSLATION_ENGINES,
                    engine_cur,
                    demo_mode,
                    move |val, _, cx| {
                        app_eng.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |prefs| {
                                prefs.translation_engine = val.to_string();
                            });
                        });
                    },
                ),
                demo_mode,
                hl == Some("pref-translation-engine"),
                p,
            ),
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
                                .child(Input::new(&win.trans_url_input).cleanable(true)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&win.trans_key_input).cleanable(true)),
                        ),
                )
                // 审计第 19 项：保存（地址 + API Key 真实落盘）与测试服务
                //（发一次真实翻译请求验证），都真实成功才反馈。
                .child(
                    h_flex()
                        .w_full()
                        .justify_end()
                        .gap_1p5()
                        .child(
                            Button::new("trans-clear-key-btn")
                                .ghost()
                                .compact()
                                .disabled(demo_mode || !engine_wired || win.trans_testing)
                                .label("清除密钥")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_translation_api_key(cx);
                                })),
                        )
                        .child(
                            Button::new("trans-test-btn")
                                .outline()
                                .compact()
                                .disabled(demo_mode || !engine_wired || win.trans_testing)
                                .label(if win.trans_testing {
                                    "正在测试…"
                                } else {
                                    "测试服务"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.test_translation_service(cx);
                                })),
                        )
                        .child(
                            Button::new("trans-save-btn")
                                .outline()
                                .compact()
                                .disabled(demo_mode || !engine_wired || win.trans_testing)
                                .label("保存服务地址与密钥")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_translation_config(cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.text_muted)
                        .child(if engine_wired {
                            SharedString::from(
                                "LibreTranslate：服务地址如 http://127.0.0.1:5000；\
                                 API Key 留空将保留已保存密钥，如需移除请点「清除密钥」。",
                            )
                        } else {
                            SharedString::from(
                                "请先在上方选择已接入的翻译引擎（LibreTranslate）后再保存或测试。",
                            )
                        }),
                )
                .into_any_element(),
        ],
        p,
    );

    let behavior_group = setting_group(
        "目标语言与入口",
        None,
        CARD_MAX_WIDTH,
        vec![
            setting_row(
                "pref-translation-target",
                "翻译目标语言",
                None,
                combo_button(
                    "cb-trans-target",
                    target_lbl,
                    TRANSLATION_TARGETS,
                    target_cur,
                    demo_mode,
                    move |val, _, cx| {
                        app_tgt.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |prefs| {
                                prefs.translation_target_language = val.to_string();
                            });
                        });
                    },
                ),
                demo_mode,
                false,
                p,
            ),
            setting_row(
                "pref-translation-reader",
                "阅读器提供一键翻译",
                Some("检测到非目标语言邮件时展示翻译按钮"),
                pref_switch(
                    "sw-trans-reader",
                    prefs.translation_offer_reader,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.translation_offer_reader = v,
                ),
                demo_mode,
                false,
                p,
            ),
            setting_row(
                "pref-translation-composer",
                "写信器提供一键翻译",
                Some("在写信工具栏中提供正文翻译入口"),
                pref_switch(
                    "sw-trans-composer",
                    prefs.translation_offer_composer,
                    demo_mode,
                    app_entity,
                    |p, v| p.translation_offer_composer = v,
                ),
                demo_mode,
                false,
                p,
            ),
        ],
        p,
    );

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_banner(win.trans_feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .child(engine_group)
        .child(behavior_group)
        .into_any_element()
}

// ===========================================================================
// 8. MCP 服务
// ===========================================================================

pub(crate) fn render_mcp(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let (prefs, demo_mode, app_locked_now) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.demo_mode, app.app_locked)
    };
    let hl = win.highlighted_row_id;
    let app_save = app_entity.clone();

    // 审计第 21 项：运行状态回显（监听中 / 已停止 + 活动连接数 + 启动错误）。
    let mcp_status = app_entity.read(cx).mcp.as_ref().map(|srv| srv.status());
    let mcp_start_error = app_entity.read(cx).mcp_last_error.clone();
    let (status_text, status_ok) = match &mcp_status {
        Some(s) if s.listening => (
            format!("监听中 · 活动连接 {} · {}", s.active_connections, s.path),
            true,
        ),
        Some(s) => match &s.last_error {
            Some(err) => (format!("已停止 · {err}"), false),
            None => ("已停止".to_string(), false),
        },
        None if prefs.mcp_enabled && !demo_mode => match &mcp_start_error {
            Some(err) => (format!("已停止 · 启动失败：{err}"), false),
            None => (
                "已停止 · 启动失败，请更换 MCP 管道路径后重试".to_string(),
                false,
            ),
        },
        None => ("未启用".to_string(), false),
    };
    let mut status_line_text =
        format!("运行状态：{status_text} · 协议：JSON Lines（每行一个 JSON 请求-响应）");
    if app_locked_now {
        status_line_text.push_str(" · 应用已锁定：所有请求将被拒绝");
    }
    let status_row = div()
        .px_4()
        .py_2()
        .text_xs()
        .text_color(if status_ok { p.text } else { p.text_muted })
        .child(SharedString::from(status_line_text));

    let server_group = setting_group(
        "MCP 服务",
        Some("外部 AI 助手通过当前用户命名管道访问本地邮件；默认路径 \\\\.\\pipe\\kitemail-mcp，仅当前用户可连接；每次请求现场校验能力、账号范围与锁屏状态"),
        CARD_MAX_WIDTH,
        vec![
            setting_row(
                "pref-mcp-enabled",
                "启用本地 MCP Server",
                Some("开启后启动当前用户命名管道监听；禁用或退出时立即停止并清理连接"),
                mcp_pref_switch(
                    "sw-mcp-enabled",
                    prefs.mcp_enabled,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.mcp_enabled = v,
                ),
                demo_mode,
                hl == Some("pref-mcp-enabled"),
                p,
            ),
            status_row.into_any_element(),
            h_flex()
                .w_full()
                .px_4()
                .py_3()
                .gap_2()
                .items_center()
                .child(div().flex_1().child(Input::new(&win.mcp_socket_input).cleanable(true)))
                .child(
                    Button::new("mcp-save-socket")
                        .outline()
                        .compact()
                        .disabled(demo_mode)
                        .label("保存路径")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let path = this
                                .mcp_socket_input
                                .read(cx)
                                .value()
                                .trim()
                                .to_string();
                            let normalized =
                                kitemail_mail_core::mcp::normalize_pipe_path(&path);
                            app_save.update(cx, |app, cx| {
                                let normalized = normalized.clone();
                                app.mutate_preferences(cx, move |p| {
                                    p.mcp_socket_path = normalized;
                                });
                            });
                            this.mcp_feedback = Some((
                                true,
                                format!("已保存 MCP 命名管道路径：{normalized}").into(),
                            ));
                            cx.notify();
                        })),
                )
                .into_any_element(),
        ],
        p,
    );

    let perms_group = setting_group(
        "工具权限",
        Some("外部 AI 助手仅可调用已授权的工具；不允许直接发信或永久删信；开关变更对当前连接的下一次请求立即生效"),
        CARD_MAX_WIDTH,
        vec![
            setting_row(
                "pref-mcp-read",
                "允许读取邮件内容",
                Some("读信能力：list_inbox 列出统一收件箱 / get_message 获取邮件详情"),
                mcp_pref_switch(
                    "sw-mcp-read",
                    prefs.mcp_allow_read,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.mcp_allow_read = v,
                ),
                demo_mode,
                false,
                p,
            ),
            setting_row(
                "pref-mcp-search",
                "允许搜索邮件",
                Some("搜索能力：search_mail 跨文件夹检索全部已启用账号的本地缓存"),
                mcp_pref_switch(
                    "sw-mcp-search",
                    prefs.mcp_allow_search,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.mcp_allow_search = v,
                ),
                demo_mode,
                false,
                p,
            ),
            setting_row(
                "pref-mcp-draft",
                "允许创建草稿",
                Some("创建 / 编辑待您审核发送的草稿（暂未开放）"),
                mcp_pref_switch(
                    "sw-mcp-draft",
                    prefs.mcp_allow_draft,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.mcp_allow_draft = v,
                ),
                demo_mode,
                false,
                p,
            ),
            setting_row(
                "pref-mcp-flags",
                "允许标记已读 / 星标 / 标签",
                Some("整理收件箱状态与分类标签（暂未开放）"),
                mcp_pref_switch(
                    "sw-mcp-flags",
                    prefs.mcp_allow_modify_flags,
                    demo_mode,
                    app_entity,
                    |p, v| p.mcp_allow_modify_flags = v,
                ),
                demo_mode,
                false,
                p,
            ),
        ],
        p,
    );

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_banner(win.mcp_feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .child(server_group)
        .child(perms_group)
        .into_any_element()
}
