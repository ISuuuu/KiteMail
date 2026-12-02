//! 偏好设置 — 翻译服务页（按需初始化 URL / 密钥输入框与测试状态）。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, AnyElement, AppContext, Context, Entity, IntoElement, ParentElement, SharedString, Styled,
    Window,
};
use kitemail_mail_core::config::AppPreferences;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    combo_button, feedback_banner, pref_switch, setting_group, setting_row, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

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

pub(crate) struct TranslationTabState {
    pub(crate) url_input: Entity<InputState>,
    pub(crate) key_input: Entity<InputState>,
    pub(crate) feedback: Option<(bool, SharedString)>,
    pub(crate) testing: bool,
}

impl TranslationTabState {
    pub(crate) fn new(
        prefs: &AppPreferences,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        Self {
            url_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("服务地址（如：http://127.0.0.1:5000）")
                    .default_value(prefs.translation_api_url.clone())
            }),
            key_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("API Key（如需鉴权）")
            }),
            feedback: None,
            testing: false,
        }
    }
}

/// 校验并规范化翻译服务端点 URL（仅允许合法的 `http://` 或 `https://` 地址）。
pub(crate) fn validate_translation_endpoint_url(raw: &str) -> Result<String, String> {
    let normalized = kitemail_mail_core::translate::normalize_endpoint(raw);
    if normalized.is_empty() {
        return Err("请先填写翻译服务地址（如 http://127.0.0.1:5000）".to_string());
    }
    let lower = normalized.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .ok_or_else(|| "翻译服务地址必须以 http:// 或 https:// 开头".to_string())?;
    if rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("翻译服务地址不能包含空白或控制字符".to_string());
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("翻译服务地址格式无效，请检查主机名".to_string());
    }
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .map(|s| s.trim_start_matches('['))
            .unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err("翻译服务地址缺少主机名".to_string());
    }
    Ok(normalized)
}

impl SettingsWindow {
    pub(crate) fn ensure_translation_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut TranslationTabState {
        if self.tabs.translation.is_none() {
            let prefs = self.app.read(cx).prefs.clone();
            self.tabs.translation = Some(TranslationTabState::new(&prefs, window, cx));
        }
        self.tabs
            .translation
            .as_mut()
            .expect("translation state initialized")
    }

    pub(crate) fn sync_translation_inputs_from_prefs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.translation.as_ref() else {
            return;
        };
        let url = self.app.read(cx).prefs.translation_api_url.clone();
        let url_input = tab.url_input.clone();
        let key_input = tab.key_input.clone();
        url_input.update(cx, |s, cx| s.set_value(url, window, cx));
        key_input.update(cx, |s, cx| s.set_value(String::new(), window, cx));
        if let Some(tab) = self.tabs.translation.as_mut() {
            tab.feedback = None;
        }
    }

    pub(crate) fn save_translation_config(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.translation.as_mut() else {
            return;
        };
        if tab.testing {
            return;
        }
        let engine = self.app.read(cx).prefs.translation_engine.clone();
        if kitemail_mail_core::translate::EngineKind::from_config(&engine).is_none() {
            tab.testing = false;
            tab.feedback = Some((
                false,
                SharedString::from("请先选择已接入的翻译引擎（LibreTranslate）"),
            ));
            cx.notify();
            return;
        }
        let raw_url = tab.url_input.read(cx).value().trim().to_string();
        let normalized_url = match validate_translation_endpoint_url(&raw_url) {
            Ok(u) => u,
            Err(err) => {
                tab.feedback = Some((false, SharedString::from(err)));
                cx.notify();
                return;
            }
        };
        let key = tab.key_input.read(cx).value().trim().to_string();
        let app = self.app.clone();
        let next_url = normalized_url.clone();
        app.update(cx, |app, cx| {
            app.mutate_preferences(cx, move |prefs| {
                prefs.translation_api_url = next_url;
            });
            cx.notify();
        });
        let Some(tab) = self.tabs.translation.as_mut() else {
            return;
        };
        if key.is_empty() {
            tab.feedback = Some((
                true,
                SharedString::from("已保存翻译服务地址（原有 API Key 保持不变）"),
            ));
            cx.notify();
            return;
        }
        tab.testing = true;
        tab.feedback = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let key_result = cx
                .background_executor()
                .spawn(async move {
                    kitemail_mail_core::secrets::save_translation_api_key(
                        &engine,
                        &normalized_url,
                        &key,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let handle = this.window_handle;
                if let Some(tab) = this.tabs.translation.as_mut() {
                    tab.testing = false;
                    match key_result {
                        Ok(()) => {
                            let key_input = tab.key_input.clone();
                            let _ = handle.update(cx, |_, window, cx| {
                                key_input.update(cx, |s, cx| s.set_value("", window, cx));
                            });
                            tab.feedback =
                                Some((true, SharedString::from("已保存翻译服务地址与 API Key")));
                        }
                        Err(err) => {
                            tab.feedback =
                                Some((false, SharedString::from(format!("保存失败：{err}"))));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn clear_translation_api_key(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.translation.as_ref() else {
            return;
        };
        if tab.testing {
            return;
        }
        let input_url = tab.url_input.read(cx).value().trim().to_string();
        let (engine, saved_url) = {
            let app = self.app.read(cx);
            (
                app.prefs.translation_engine.clone(),
                app.prefs.translation_api_url.clone(),
            )
        };
        let Some(tab) = self.tabs.translation.as_mut() else {
            return;
        };
        if kitemail_mail_core::translate::EngineKind::from_config(&engine).is_none() {
            tab.feedback = Some((
                false,
                SharedString::from("请先选择已接入的翻译引擎（LibreTranslate）"),
            ));
            cx.notify();
            return;
        }
        let candidate_url = if input_url.is_empty() {
            saved_url
        } else {
            input_url
        };
        let endpoint = match validate_translation_endpoint_url(&candidate_url) {
            Ok(u) => u,
            Err(err) => {
                tab.feedback = Some((false, SharedString::from(err)));
                cx.notify();
                return;
            }
        };
        tab.testing = true;
        tab.feedback = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    kitemail_mail_core::secrets::save_translation_api_key(&engine, &endpoint, "")
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let handle = this.window_handle;
                if let Some(tab) = this.tabs.translation.as_mut() {
                    tab.testing = false;
                    let key_input = tab.key_input.clone();
                    let _ = handle.update(cx, |_, window, cx| {
                        key_input.update(cx, |s, cx| s.set_value("", window, cx));
                    });
                    tab.feedback = Some(match res {
                        Ok(()) => (true, SharedString::from("已清除当前服务地址对应的 API Key")),
                        Err(err) => (false, SharedString::from(format!("清除失败：{err}"))),
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn test_translation_service(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.translation.as_ref() else {
            return;
        };
        if tab.testing {
            return;
        }
        let url = tab.url_input.read(cx).value().trim().to_string();
        let key_input = tab.key_input.read(cx).value().trim().to_string();
        let prefs = self.app.read(cx).prefs.clone();
        let Some(tab) = self.tabs.translation.as_mut() else {
            return;
        };
        match kitemail_mail_core::translate::decide(
            &prefs.translation_engine,
            &url,
            &prefs.translation_target_language,
            true,
            true,
            true,
            kitemail_mail_core::translate::Surface::Reader,
            kitemail_mail_core::translate::TEST_SENTENCE,
        ) {
            kitemail_mail_core::translate::Decision::Blocked(reason) => {
                tab.testing = false;
                tab.feedback = Some((false, SharedString::from(reason.message())));
                cx.notify();
            }
            kitemail_mail_core::translate::Decision::Plan(plan) => {
                tab.testing = true;
                tab.feedback = None;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            let key = if key_input.is_empty() {
                                kitemail_mail_core::secrets::load_translation_api_key(
                                    plan.engine.config_key(),
                                    &plan.endpoint,
                                )
                                .map_err(|e| format!("读取翻译 API Key 失败：{e}"))?
                            } else {
                                Some(key_input)
                            };
                            kitemail_mail_core::translate::engine_for(plan.engine.config_key())
                                .ok_or_else(|| "所选翻译引擎尚未接入".to_string())?
                                .translate(
                                    &plan,
                                    kitemail_mail_core::translate::TEST_SENTENCE,
                                    key.as_deref(),
                                )
                                .map_err(|failure| failure.message())
                        })
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if let Some(tab) = this.tabs.translation.as_mut() {
                            tab.testing = false;
                            tab.feedback = Some(match result {
                                Ok(text) => (
                                    true,
                                    SharedString::from(format!("测试成功，译文示例：{text}")),
                                ),
                                Err(err) => (false, SharedString::from(format!("测试失败：{err}"))),
                            });
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }
}

pub(crate) fn render_translation(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_translation_state(window, cx);
    let Some(tab) = win.tabs.translation.as_ref() else {
        return div().into_any_element();
    };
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
                                .child(Input::new(&tab.url_input).cleanable(true)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&tab.key_input).cleanable(true)),
                        ),
                )
                .child(
                    h_flex()
                        .w_full()
                        .justify_end()
                        .gap_1p5()
                        .child(
                            Button::new("trans-clear-key-btn")
                                .ghost()
                                .compact()
                                .disabled(demo_mode || !engine_wired || tab.testing)
                                .label("清除密钥")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_translation_api_key(cx);
                                })),
                        )
                        .child(
                            Button::new("trans-test-btn")
                                .outline()
                                .compact()
                                .disabled(demo_mode || !engine_wired || tab.testing)
                                .label(if tab.testing {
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
                                .disabled(demo_mode || !engine_wired || tab.testing)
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
        .when_some(feedback_banner(tab.feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .child(engine_group)
        .child(behavior_group)
        .into_any_element()
}
