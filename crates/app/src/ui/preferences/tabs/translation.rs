//! 偏好设置 — 翻译服务页（支持 OpenAI 兼容 / DeepSeek、DeepL、Google、Microsoft、LibreTranslate）。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, AnyElement, AppContext, Context, Entity, IntoElement, ParentElement, SharedString, Styled,
    Window,
};
use kitemail_mail_core::config::AppPreferences;
use kitemail_mail_core::translate::{
    self, find_openai_preset, normalize_openai_base, EngineKind, TranslateConfig,
    DEFAULT_TRANSLATION_PROMPT, LANGUAGES, OPENAI_PRESETS,
};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    combo_button, combo_button_dynamic, feedback_banner, pref_switch, setting_group, setting_row,
    CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const TRANSLATION_ENGINES: &[(&str, &str)] = &[
    ("关闭", "off"),
    ("OpenAI 兼容（DeepSeek / 本地 LLM 等）", "openai_compat"),
    ("DeepL", "deepl"),
    ("Google Cloud Translation", "google"),
    ("Microsoft Translator", "microsoft"),
    ("LibreTranslate（自建/开源）", "libretranslate"),
];

pub(crate) struct TranslationTabState {
    pub(crate) url_input: Entity<InputState>,
    pub(crate) key_input: Entity<InputState>,
    pub(crate) region_input: Entity<InputState>,
    pub(crate) model_input: Entity<InputState>,
    pub(crate) prompt_input: Entity<TextareaState>,
    pub(crate) fetched_models: Vec<String>,
    pub(crate) fetching_models: bool,
    pub(crate) feedback: Option<(bool, SharedString)>,
    pub(crate) testing: bool,
}

impl TranslationTabState {
    pub(crate) fn new(
        prefs: &AppPreferences,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        let initial_url = initial_url_value(prefs);
        let initial_model = initial_model_value(prefs);
        Self {
            url_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("服务地址（如：https://api.deepseek.com 或 http://127.0.0.1:5000）")
                    .default_value(initial_url)
            }),
            key_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("API Key（本地回环或无鉴权部署可留空）")
            }),
            region_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("资源区域（全球资源留空，如 eastasia / westeurope）")
                    .default_value(prefs.translation_region.clone())
            }),
            model_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("模型名称（如 deepseek-chat / gpt-4o-mini / qwen2.5:7b）")
                    .default_value(initial_model)
            }),
            prompt_input: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(3, 6)
                    .placeholder(format!(
                        "留空则使用默认提示词（支持 {{{{target}}}} 代表目标语言）：\n{DEFAULT_TRANSLATION_PROMPT}"
                    ))
                    .default_value(prefs.translation_prompt.clone())
            }),
            fetched_models: Vec::new(),
            fetching_models: false,
            feedback: None,
            testing: false,
        }
    }
}

fn initial_url_value(prefs: &AppPreferences) -> String {
    if !prefs.translation_api_url.trim().is_empty() {
        return prefs.translation_api_url.clone();
    }
    if EngineKind::from_config(&prefs.translation_engine) == Some(EngineKind::OpenAiCompat) {
        return find_openai_preset(&prefs.translation_openai_preset)
            .map(|p| p.base_url.to_string())
            .unwrap_or_default();
    }
    String::new()
}

fn initial_model_value(prefs: &AppPreferences) -> String {
    if !prefs.translation_model.trim().is_empty() {
        return prefs.translation_model.clone();
    }
    if EngineKind::from_config(&prefs.translation_engine) == Some(EngineKind::OpenAiCompat) {
        return find_openai_preset(&prefs.translation_openai_preset)
            .map(|p| p.default_model.to_string())
            .unwrap_or_default();
    }
    String::new()
}

/// 校验并规范化翻译服务端点 URL（仅允许合法的 `http://` 或 `https://` 地址）。
pub(crate) fn validate_translation_endpoint_url(raw: &str) -> Result<String, String> {
    let normalized = translate::normalize_endpoint(raw);
    validate_normalized_http_url(&normalized)
}

fn validate_openai_endpoint_url(raw: &str) -> Result<String, String> {
    let normalized = normalize_openai_base(raw);
    validate_normalized_http_url(&normalized)
}

fn validate_normalized_http_url(normalized: &str) -> Result<String, String> {
    if normalized.is_empty() {
        return Err("请先填写翻译服务地址（如 https://api.deepseek.com）".to_string());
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
    Ok(normalized.to_string())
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
        let prefs = self.app.read(cx).prefs.clone();
        let url = initial_url_value(&prefs);
        let region = prefs.translation_region.clone();
        let model = initial_model_value(&prefs);
        let prompt = prefs.translation_prompt.clone();

        let url_input = tab.url_input.clone();
        let key_input = tab.key_input.clone();
        let region_input = tab.region_input.clone();
        let model_input = tab.model_input.clone();
        let prompt_input = tab.prompt_input.clone();

        url_input.update(cx, |s, cx| s.set_value(url, window, cx));
        key_input.update(cx, |s, cx| s.set_value(String::new(), window, cx));
        region_input.update(cx, |s, cx| s.set_value(region, window, cx));
        model_input.update(cx, |s, cx| s.set_value(model, window, cx));
        prompt_input.update(cx, |s, cx| s.set_value(prompt, window, cx));

        if let Some(tab) = self.tabs.translation.as_mut() {
            tab.fetched_models.clear();
            tab.fetching_models = false;
            tab.feedback = None;
        }
    }

    fn current_translate_config(&self, cx: &Context<Self>) -> TranslateConfig {
        let prefs = &self.app.read(cx).prefs;
        let mut cfg = TranslateConfig::from_prefs(prefs);
        if let Some(tab) = self.tabs.translation.as_ref() {
            cfg.api_url = tab.url_input.read(cx).value().trim().to_string();
            cfg.region = tab.region_input.read(cx).value().trim().to_string();
            cfg.model = tab.model_input.read(cx).value().trim().to_string();
            cfg.prompt = tab.prompt_input.read(cx).value().trim().to_string();
        }
        cfg
    }

    pub(crate) fn select_openai_preset(
        &mut self,
        preset_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(preset) = find_openai_preset(preset_id) else {
            return;
        };
        let preset_id_owned = preset.id.to_string();
        let next_url = preset.base_url.to_string();
        let next_model = preset.default_model.to_string();
        let apply_defaults = preset.id != "custom";

        self.app.update(cx, |app, cx| {
            let preset_id_for_prefs = preset_id_owned.clone();
            let url_for_prefs = next_url.clone();
            let model_for_prefs = next_model.clone();
            app.mutate_preferences(cx, move |prefs| {
                prefs.translation_openai_preset = preset_id_for_prefs;
                if apply_defaults {
                    prefs.translation_api_url = url_for_prefs;
                    prefs.translation_model = model_for_prefs;
                }
            });
            cx.notify();
        });

        if let Some(tab) = self.tabs.translation.as_mut() {
            tab.fetched_models.clear();
            tab.feedback = None;
            if apply_defaults {
                let url_input = tab.url_input.clone();
                let model_input = tab.model_input.clone();
                url_input.update(cx, |s, cx| s.set_value(next_url, window, cx));
                model_input.update(cx, |s, cx| s.set_value(next_model, window, cx));
            }
        }
        cx.notify();
    }

    pub(crate) fn fetch_openai_models_action(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.translation.as_ref() else {
            return;
        };
        if tab.testing || tab.fetching_models {
            return;
        }
        let raw_url = tab.url_input.read(cx).value().trim().to_string();
        let key_input = tab.key_input.read(cx).value().trim().to_string();
        let endpoint = match validate_openai_endpoint_url(&raw_url) {
            Ok(u) => u,
            Err(err) => {
                if let Some(tab) = self.tabs.translation.as_mut() {
                    tab.feedback = Some((false, SharedString::from(err)));
                }
                cx.notify();
                return;
            }
        };

        if let Some(tab) = self.tabs.translation.as_mut() {
            tab.fetching_models = true;
            tab.feedback = None;
        }
        cx.notify();

        let window_handle = window.window_handle();
        let app_entity = self.app.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let key = if key_input.is_empty() {
                        kitemail_mail_core::secrets::load_translation_api_key(
                            EngineKind::OpenAiCompat.config_key(),
                            &endpoint,
                        )
                        .map_err(|e| format!("读取翻译 API Key 失败：{e}"))?
                    } else {
                        Some(key_input)
                    };
                    translate::fetch_openai_models(&endpoint, key.as_deref())
                        .map_err(|f| f.message())
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let mut auto_fill_model: Option<String> = None;
                if let Some(tab) = this.tabs.translation.as_mut() {
                    tab.fetching_models = false;
                    match result {
                        Ok(models) => {
                            let count = models.len();
                            if tab.model_input.read(cx).value().trim().is_empty() {
                                auto_fill_model = models.first().cloned();
                            }
                            tab.fetched_models = models;
                            tab.feedback = Some(if count == 0 {
                                (
                                    false,
                                    SharedString::from("接口连接正常，但未返回任何可用模型"),
                                )
                            } else {
                                (
                                    true,
                                    SharedString::from(format!(
                                        "已获取 {count} 个可用模型，可在下方下拉列表选择"
                                    )),
                                )
                            });
                        }
                        Err(err) => {
                            tab.feedback =
                                Some((false, SharedString::from(format!("获取模型失败：{err}"))));
                        }
                    }
                }
                if let Some(model) = auto_fill_model {
                    let model_for_prefs = model.clone();
                    app_entity.update(cx, |app, cx| {
                        app.mutate_preferences(cx, move |prefs| {
                            prefs.translation_model = model_for_prefs;
                        });
                    });
                    if let Some(tab) = this.tabs.translation.as_ref() {
                        let model_input = tab.model_input.clone();
                        let _ = window_handle.update(cx, |_, window, cx| {
                            model_input.update(cx, |s, cx| s.set_value(model, window, cx));
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn save_translation_config(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.translation.as_ref() else {
            return;
        };
        if tab.testing || tab.fetching_models {
            return;
        }
        let cfg = self.current_translate_config(cx);
        let Some(engine) = EngineKind::from_config(&cfg.engine) else {
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.feedback = Some((false, SharedString::from("请先选择翻译服务")));
            }
            cx.notify();
            return;
        };

        let normalized_url = match engine {
            EngineKind::OpenAiCompat => match validate_openai_endpoint_url(&cfg.api_url) {
                Ok(u) => u,
                Err(err) => {
                    if let Some(tab) = self.tabs.translation.as_mut() {
                        tab.feedback = Some((false, SharedString::from(err)));
                    }
                    cx.notify();
                    return;
                }
            },
            EngineKind::LibreTranslate => match validate_translation_endpoint_url(&cfg.api_url) {
                Ok(u) => u,
                Err(err) => {
                    if let Some(tab) = self.tabs.translation.as_mut() {
                        tab.feedback = Some((false, SharedString::from(err)));
                    }
                    cx.notify();
                    return;
                }
            },
            EngineKind::DeepL | EngineKind::Google | EngineKind::Microsoft => String::new(),
        };

        let model_trimmed = cfg.model.trim().to_string();
        if engine == EngineKind::OpenAiCompat && model_trimmed.is_empty() {
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.feedback = Some((false, SharedString::from("请填写或获取模型名称")));
            }
            cx.notify();
            return;
        }

        let key = tab.key_input.read(cx).value().trim().to_string();
        let region = cfg.region.trim().to_string();
        let prompt = cfg.prompt.trim().to_string();
        let credential_endpoint = engine.credential_endpoint(&normalized_url);

        if let Err(err) = translate::ensure_secure_api_key_transport(
            if engine.uses_custom_endpoint() {
                &normalized_url
            } else {
                &credential_endpoint
            },
            (!key.is_empty()).then_some(key.as_str()),
        ) {
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.feedback = Some((false, SharedString::from(err)));
            }
            cx.notify();
            return;
        }

        let app = self.app.clone();
        let url_for_prefs = normalized_url.clone();
        let region_for_prefs = region.clone();
        let model_for_prefs = model_trimmed.clone();
        let prompt_for_prefs = prompt.clone();
        app.update(cx, |app, cx| {
            app.mutate_preferences(cx, move |prefs| {
                if engine.uses_custom_endpoint() {
                    prefs.translation_api_url = url_for_prefs;
                }
                if engine == EngineKind::Microsoft {
                    prefs.translation_region = region_for_prefs;
                }
                if engine == EngineKind::OpenAiCompat {
                    prefs.translation_model = model_for_prefs;
                    prefs.translation_prompt = prompt_for_prefs;
                }
            });
            cx.notify();
        });

        let Some(tab) = self.tabs.translation.as_mut() else {
            return;
        };
        if key.is_empty() {
            tab.feedback = Some((
                true,
                SharedString::from("已保存翻译配置（原有 API Key 保持不变）"),
            ));
            cx.notify();
            return;
        }
        tab.testing = true;
        tab.feedback = None;
        cx.notify();
        let engine_key = engine.config_key().to_string();
        cx.spawn(async move |this, cx| {
            let key_result = cx
                .background_executor()
                .spawn(async move {
                    kitemail_mail_core::secrets::save_translation_api_key(
                        &engine_key,
                        &credential_endpoint,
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
                                Some((true, SharedString::from("已保存翻译配置与 API Key")));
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
        if tab.testing || tab.fetching_models {
            return;
        }
        let cfg = self.current_translate_config(cx);
        let Some(engine) = EngineKind::from_config(&cfg.engine) else {
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.feedback = Some((false, SharedString::from("请先选择翻译服务")));
            }
            cx.notify();
            return;
        };

        let saved_url = self.app.read(cx).prefs.translation_api_url.clone();
        let candidate_url = if cfg.api_url.trim().is_empty() {
            saved_url
        } else {
            cfg.api_url.clone()
        };

        let credential_endpoint = match engine {
            EngineKind::OpenAiCompat => match validate_openai_endpoint_url(&candidate_url) {
                Ok(u) => engine.credential_endpoint(&u),
                Err(err) => {
                    if let Some(tab) = self.tabs.translation.as_mut() {
                        tab.feedback = Some((false, SharedString::from(err)));
                    }
                    cx.notify();
                    return;
                }
            },
            EngineKind::LibreTranslate => match validate_translation_endpoint_url(&candidate_url) {
                Ok(u) => engine.credential_endpoint(&u),
                Err(err) => {
                    if let Some(tab) = self.tabs.translation.as_mut() {
                        tab.feedback = Some((false, SharedString::from(err)));
                    }
                    cx.notify();
                    return;
                }
            },
            EngineKind::DeepL | EngineKind::Google | EngineKind::Microsoft => {
                engine.credential_endpoint("")
            }
        };

        if let Some(tab) = self.tabs.translation.as_mut() {
            tab.testing = true;
            tab.feedback = None;
        }
        cx.notify();

        let engine_key = engine.config_key().to_string();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    kitemail_mail_core::secrets::save_translation_api_key(
                        &engine_key,
                        &credential_endpoint,
                        "",
                    )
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
                        Ok(()) => (true, SharedString::from("已清除当前服务对应的 API Key")),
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
        if tab.testing || tab.fetching_models {
            return;
        }
        let cfg = self.current_translate_config(cx);
        let key_input = tab.key_input.read(cx).value().trim().to_string();

        match translate::decide_config(
            &cfg,
            translate::Surface::Reader,
            true,
            None,
            false,
            None,
            true,
        ) {
            translate::Decision::Blocked(reason) => {
                if let Some(tab) = self.tabs.translation.as_mut() {
                    tab.testing = false;
                    tab.feedback = Some((false, SharedString::from(reason.message())));
                }
                cx.notify();
            }
            translate::Decision::Plan(plan) => {
                if let Some(tab) = self.tabs.translation.as_mut() {
                    tab.testing = true;
                    tab.feedback = None;
                }
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            let override_key = (!key_input.is_empty()).then_some(key_input);
                            translate::test_connection(&plan, override_key.as_deref())
                        })
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if let Some(tab) = this.tabs.translation.as_mut() {
                            tab.testing = false;
                            tab.feedback = Some(match result {
                                Ok((src, dst)) => (
                                    true,
                                    SharedString::from(format!("测试成功：「{src}」→「{dst}」")),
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
    let selected_engine = EngineKind::from_config(&prefs.translation_engine);

    let canonical_engine_val = selected_engine.map(EngineKind::config_key).unwrap_or("off");
    let (engine_lbl, engine_cur) = TRANSLATION_ENGINES
        .iter()
        .find(|(_, v)| *v == canonical_engine_val)
        .copied()
        .unwrap_or(("关闭", "off"));

    let target_options: Vec<(SharedString, String)> =
        std::iter::once((SharedString::from("跟随应用界面语言"), "system".to_string()))
            .chain(LANGUAGES.iter().map(|(code, name)| {
                (
                    SharedString::from(format!("{name} ({code})")),
                    (*code).to_string(),
                )
            }))
            .collect();
    let target_cur = if prefs.translation_target_language.trim().is_empty()
        || prefs
            .translation_target_language
            .eq_ignore_ascii_case("system")
    {
        "system".to_string()
    } else {
        translate::resolve_target(&prefs.translation_target_language)
    };
    let target_lbl = target_options
        .iter()
        .find(|(_, v)| *v == target_cur)
        .map(|(l, _)| l.clone())
        .unwrap_or_else(|| SharedString::from("跟随应用界面语言"));

    let win_entity = cx.entity();
    let app_eng = app_entity.clone();
    let app_tgt = app_entity.clone();
    let busy = tab.testing || tab.fetching_models;

    let mut engine_rows = vec![setting_row(
        "pref-translation-engine",
        "翻译服务",
        Some("支持 OpenAI 兼容（DeepSeek 等）/ DeepL / Google / Microsoft / LibreTranslate"),
        combo_button(
            "cb-trans-engine",
            engine_lbl,
            TRANSLATION_ENGINES,
            engine_cur,
            demo_mode,
            move |val, window, cx| {
                let mut preset_url = None;
                let mut preset_model = None;
                app_eng.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |prefs| {
                        prefs.translation_engine = val.to_string();
                        if val == "openai_compat" && prefs.translation_api_url.trim().is_empty() {
                            if let Some(preset) =
                                find_openai_preset(&prefs.translation_openai_preset)
                            {
                                if preset.id != "custom" {
                                    prefs.translation_api_url = preset.base_url.to_string();
                                    preset_url = Some(preset.base_url.to_string());
                                    if prefs.translation_model.trim().is_empty() {
                                        prefs.translation_model = preset.default_model.to_string();
                                        preset_model = Some(preset.default_model.to_string());
                                    }
                                }
                            }
                        }
                    });
                    cx.notify();
                });
                win_entity.update(cx, |win, cx| {
                    if let Some(tab) = win.tabs.translation.as_mut() {
                        tab.feedback = None;
                        tab.fetched_models.clear();
                        if let Some(u) = preset_url {
                            let url_input = tab.url_input.clone();
                            url_input.update(cx, |s, cx| s.set_value(u, window, cx));
                        }
                        if let Some(m) = preset_model {
                            let model_input = tab.model_input.clone();
                            model_input.update(cx, |s, cx| s.set_value(m, window, cx));
                        }
                    }
                    cx.notify();
                });
            },
        ),
        demo_mode,
        hl == Some("pref-translation-engine"),
        p,
    )];

    if let Some(engine) = selected_engine {
        if engine == EngineKind::OpenAiCompat {
            let preset_options: Vec<(SharedString, String)> = OPENAI_PRESETS
                .iter()
                .map(|p| (SharedString::from(p.label), p.id.to_string()))
                .collect();
            let active_preset = find_openai_preset(&prefs.translation_openai_preset)
                .unwrap_or_else(|| &OPENAI_PRESETS[OPENAI_PRESETS.len() - 1]);
            let win_for_preset = cx.entity();
            engine_rows.push(setting_row(
                "pref-translation-openai-preset",
                "常用接口预设",
                Some("选择常见服务商自动填充接口地址与默认模型，或选「自定义」"),
                combo_button_dynamic(
                    "cb-trans-openai-preset",
                    SharedString::from(active_preset.label),
                    preset_options,
                    active_preset.id.to_string(),
                    demo_mode || busy,
                    move |val, window, cx| {
                        win_for_preset.update(cx, |win, cx| {
                            win.select_openai_preset(&val, window, cx);
                        });
                    },
                ),
                demo_mode,
                false,
                p,
            ));
        }

        let mut form = v_flex().w_full().px_4().py_3().gap_2p5();

        // 地址 / 密钥 / Region 按引擎动态显示
        match engine {
            EngineKind::OpenAiCompat => {
                form = form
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
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .child(Input::new(&tab.model_input).cleanable(true)),
                            )
                            .child(
                                Button::new("trans-fetch-models-btn")
                                    .outline()
                                    .compact()
                                    .disabled(demo_mode || busy)
                                    .label(if tab.fetching_models {
                                        "获取中…"
                                    } else {
                                        "获取模型"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.fetch_openai_models_action(window, cx);
                                    })),
                            )
                            .when(!tab.fetched_models.is_empty(), |row| {
                                let model_opts: Vec<(SharedString, String)> = tab
                                    .fetched_models
                                    .iter()
                                    .map(|m| (SharedString::from(m.clone()), m.clone()))
                                    .collect();
                                let current_model =
                                    tab.model_input.read(cx).value().trim().to_string();
                                let win_for_model = cx.entity();
                                let app_for_model = app_entity.clone();
                                row.child(combo_button_dynamic(
                                    "cb-trans-fetched-models",
                                    SharedString::from(format!(
                                        "选择模型 ({})",
                                        tab.fetched_models.len()
                                    )),
                                    model_opts,
                                    current_model,
                                    demo_mode || busy,
                                    move |chosen, window, cx| {
                                        let m_prefs = chosen.clone();
                                        app_for_model.update(cx, |app, cx| {
                                            app.mutate_preferences(cx, move |prefs| {
                                                prefs.translation_model = m_prefs;
                                            });
                                        });
                                        win_for_model.update(cx, |win, cx| {
                                            if let Some(t) = win.tabs.translation.as_ref() {
                                                let input = t.model_input.clone();
                                                input.update(cx, |s, cx| {
                                                    s.set_value(chosen, window, cx)
                                                });
                                            }
                                            cx.notify();
                                        });
                                    },
                                ))
                            }),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child("翻译提示词（System Prompt，支持 {{target}}）"),
                                    )
                                    .child(
                                        Button::new("trans-reset-prompt-btn")
                                            .ghost()
                                            .compact()
                                            .disabled(demo_mode || busy)
                                            .label("恢复默认")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                let app = this.app.clone();
                                                app.update(cx, |app, cx| {
                                                    app.mutate_preferences(cx, |prefs| {
                                                        prefs.translation_prompt.clear();
                                                    });
                                                });
                                                if let Some(tab) = this.tabs.translation.as_ref() {
                                                    let input = tab.prompt_input.clone();
                                                    input.update(cx, |s, cx| {
                                                        s.set_value(String::new(), window, cx)
                                                    });
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(Textarea::new(&tab.prompt_input)),
                    );
            }
            EngineKind::LibreTranslate => {
                form = form.child(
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
                );
            }
            EngineKind::Microsoft => {
                form = form.child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&tab.key_input).cleanable(true)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&tab.region_input).cleanable(true)),
                        ),
                );
            }
            EngineKind::DeepL | EngineKind::Google => {
                form = form.child(Input::new(&tab.key_input).cleanable(true));
            }
        }

        let hint = match engine {
            EngineKind::OpenAiCompat => {
                "API Key 存入 Windows 凭据管理器，留空保存则保留已有密钥；非本机地址禁止明文 http:// 传输密钥。HTML 邮件翻译时底层会自动保留邮件原有排版标签。"
            }
            EngineKind::DeepL => {
                "使用 DeepL v2 API；免费版密钥（以 :fx 结尾）会自动路由到 api-free.deepl.com。"
            }
            EngineKind::Google => "使用 Google Cloud Translation v2 Basic API。",
            EngineKind::Microsoft => {
                "使用 Microsoft Translator v3 API；若为全球资源，区域（Region）可留空。"
            }
            EngineKind::LibreTranslate => {
                "填写自建或公共 LibreTranslate 地址（如 http://127.0.0.1:5000）；无鉴权服务可将 API Key 留空。"
            }
        };

        form = form
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_1p5()
                    .child(
                        Button::new("trans-clear-key-btn")
                            .ghost()
                            .compact()
                            .disabled(demo_mode || busy)
                            .label("清除密钥")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_translation_api_key(cx);
                            })),
                    )
                    .child(
                        Button::new("trans-test-btn")
                            .outline()
                            .compact()
                            .disabled(demo_mode || busy)
                            .label(if tab.testing {
                                "正在测试…"
                            } else {
                                "测试连接"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.test_translation_service(cx);
                            })),
                    )
                    .child(
                        Button::new("trans-save-btn")
                            .outline()
                            .compact()
                            .disabled(demo_mode || busy)
                            .label("保存配置")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_translation_config(cx);
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(SharedString::from(hint)),
            );

        engine_rows.push(form.into_any_element());
    }

    let engine_group = setting_group(
        "翻译引擎",
        Some("仅在您点击翻译时发送邮件文本到所选引擎；OpenPGP 加密邮件不会外发"),
        CARD_MAX_WIDTH,
        engine_rows,
        p,
    );

    let behavior_group = setting_group(
        "目标语言与入口",
        None,
        CARD_MAX_WIDTH,
        vec![
            setting_row(
                "pref-translation-target",
                "阅读默认目标语言",
                Some("写信端可在翻译菜单中按封自选目标语言"),
                combo_button_dynamic(
                    "cb-trans-target",
                    target_lbl,
                    target_options,
                    target_cur,
                    demo_mode,
                    move |val, _, cx| {
                        app_tgt.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |prefs| {
                                prefs.translation_target_language = val;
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
                "阅读器自动检测外语并提示翻译",
                Some("本地离线检测正文语种，与目标语言不同时在卡片顶部提示翻译；也可随时从卡片 ⋯ 菜单手动翻译"),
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
                "写信器提供正文翻译入口",
                Some("在写信工具栏中提供多语言翻译与一键还原入口"),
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
