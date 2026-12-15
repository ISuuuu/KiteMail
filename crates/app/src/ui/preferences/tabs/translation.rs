//! 偏好设置 — 翻译服务页（支持多个可命名自定义 OpenAI 兼容接口、DeepL、Google、Microsoft、LibreTranslate）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, Styled, Window,
};
use kitemail_mail_core::config::{AppPreferences, CustomTranslationEndpoint};
use kitemail_mail_core::translate::{
    self, custom_credential_endpoint, custom_preset_id, find_custom_endpoint, find_openai_preset,
    format_custom_preset_id, is_loopback_endpoint, is_valid_http_endpoint, normalize_openai_base,
    EngineKind, TranslateConfig, DEFAULT_TRANSLATION_PROMPT, LANGUAGES, OPENAI_PRESETS,
};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    combo_button, combo_button_dynamic, feedback_banner, is_hit, pref_switch, setting_group,
    setting_row, CARDS_WIDE_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const TRANSLATION_ENGINES: &[(&str, &str)] = &[
    ("关闭", "off"),
    ("OpenAI 兼容", "openai_compat"),
    ("DeepL", "deepl"),
    ("Google Cloud Translation", "google"),
    ("Microsoft Translator", "microsoft"),
    ("LibreTranslate", "libretranslate"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenAiEditorMode {
    /// 编辑当前正在使用的预设或自定义接口。
    Active,
    /// 正在新建一个自定义接口（尚未保存）。
    CreatingCustom,
    /// 正在编辑指定 ID 的自定义接口。
    EditingCustom(u32),
}

pub(crate) struct TranslationTabState {
    pub(crate) editor_mode: OpenAiEditorMode,
    pub(crate) name_input: Entity<InputState>,
    pub(crate) url_input: Entity<InputState>,
    pub(crate) key_input: Entity<InputState>,
    pub(crate) region_input: Entity<InputState>,
    pub(crate) model_input: Entity<InputState>,
    pub(crate) prompt_input: Entity<TextareaState>,
    pub(crate) fetched_models: Vec<String>,
    pub(crate) fetching_models: bool,
    pub(crate) saved_key_status: Option<bool>,
    pub(crate) saved_key_lookup_tag: Option<(String, String)>,
    pub(crate) feedback: Option<(bool, SharedString)>,
    pub(crate) testing: bool,
    pub(crate) confirm_delete_custom_id: Option<u32>,
    pub(crate) confirm_clear_key: bool,
}

impl TranslationTabState {
    pub(crate) fn new(
        prefs: &AppPreferences,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        let initial_name = initial_name_value(prefs);
        let initial_url = initial_url_value(prefs);
        let initial_model = initial_model_value(prefs);
        let initial_prompt = initial_prompt_value(prefs);
        Self {
            editor_mode: OpenAiEditorMode::Active,
            name_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("接口名称（例如：公司内网网关 / DeepSeek 备用）")
                    .default_value(initial_name)
            }),
            url_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("服务地址（如：https://api.deepseek.com 或 http://127.0.0.1:5000）")
                    .default_value(initial_url)
            }),
            key_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("输入 API Key（留空保存则保留已有密钥；本地服务可留空）")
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
                    .auto_grow(3, 5)
                    .placeholder(format!(
                        "留空则使用默认提示词（支持 {{{{target}}}} 代表目标语言）：\n{DEFAULT_TRANSLATION_PROMPT}"
                    ))
                    .default_value(initial_prompt)
            }),
            fetched_models: Vec::new(),
            fetching_models: false,
            saved_key_status: None,
            saved_key_lookup_tag: None,
            feedback: None,
            testing: false,
            confirm_delete_custom_id: None,
            confirm_clear_key: false,
        }
    }

    fn active_editing_custom_id(&self, prefs: &AppPreferences) -> Option<u32> {
        match self.editor_mode {
            OpenAiEditorMode::CreatingCustom => None,
            OpenAiEditorMode::EditingCustom(id) => {
                find_custom_endpoint(&prefs.translation_custom_endpoints, id).map(|ep| ep.id)
            }
            OpenAiEditorMode::Active => custom_preset_id(&prefs.translation_openai_preset)
                .and_then(|id| find_custom_endpoint(&prefs.translation_custom_endpoints, id))
                .map(|ep| ep.id),
        }
    }

    fn is_editing_custom_form(&self, prefs: &AppPreferences) -> bool {
        if EngineKind::from_config(&prefs.translation_engine) != Some(EngineKind::OpenAiCompat) {
            return false;
        }
        matches!(
            self.editor_mode,
            OpenAiEditorMode::CreatingCustom | OpenAiEditorMode::EditingCustom(_)
        ) || self.active_editing_custom_id(prefs).is_some()
            || (self.editor_mode == OpenAiEditorMode::Active
                && prefs
                    .translation_openai_preset
                    .eq_ignore_ascii_case("custom"))
    }
}

fn initial_name_value(prefs: &AppPreferences) -> String {
    if EngineKind::from_config(&prefs.translation_engine) == Some(EngineKind::OpenAiCompat) {
        if let Some(ep) = custom_preset_id(&prefs.translation_openai_preset)
            .and_then(|id| find_custom_endpoint(&prefs.translation_custom_endpoints, id))
        {
            return ep.name.clone();
        }
    }
    String::new()
}

fn initial_url_value(prefs: &AppPreferences) -> String {
    match EngineKind::from_config(&prefs.translation_engine) {
        Some(EngineKind::OpenAiCompat) => {
            if let Some(ep) = custom_preset_id(&prefs.translation_openai_preset)
                .and_then(|id| find_custom_endpoint(&prefs.translation_custom_endpoints, id))
            {
                return ep.api_url.clone();
            }
            if !prefs.translation_api_url.trim().is_empty() {
                return prefs.translation_api_url.clone();
            }
            find_openai_preset(&prefs.translation_openai_preset)
                .map(|p| p.base_url.to_string())
                .unwrap_or_default()
        }
        Some(EngineKind::LibreTranslate) => {
            if !prefs.translation_libre_url.trim().is_empty() {
                prefs.translation_libre_url.clone()
            } else {
                prefs.translation_api_url.clone()
            }
        }
        _ => prefs.translation_api_url.clone(),
    }
}

fn initial_model_value(prefs: &AppPreferences) -> String {
    if EngineKind::from_config(&prefs.translation_engine) != Some(EngineKind::OpenAiCompat) {
        return String::new();
    }
    if let Some(ep) = custom_preset_id(&prefs.translation_openai_preset)
        .and_then(|id| find_custom_endpoint(&prefs.translation_custom_endpoints, id))
    {
        return ep.model.clone();
    }
    if !prefs.translation_model.trim().is_empty() {
        return prefs.translation_model.clone();
    }
    find_openai_preset(&prefs.translation_openai_preset)
        .map(|p| p.default_model.to_string())
        .unwrap_or_default()
}

fn initial_prompt_value(prefs: &AppPreferences) -> String {
    if EngineKind::from_config(&prefs.translation_engine) != Some(EngineKind::OpenAiCompat) {
        return String::new();
    }
    if let Some(ep) = custom_preset_id(&prefs.translation_openai_preset)
        .and_then(|id| find_custom_endpoint(&prefs.translation_custom_endpoints, id))
    {
        return ep.prompt.clone();
    }
    prefs.translation_prompt.clone()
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
        if let Some(tab) = self.tabs.translation.as_mut() {
            tab.editor_mode = OpenAiEditorMode::Active;
            tab.feedback = None;
            tab.confirm_delete_custom_id = None;
            tab.confirm_clear_key = false;
        }
        self.load_editor_inputs_from_target(window, cx);
    }

    fn load_editor_inputs_from_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.translation.as_ref() else {
            return;
        };
        let prefs = self.app.read(cx).prefs.clone();
        let (name, url, region, model, prompt) = match tab.editor_mode {
            OpenAiEditorMode::CreatingCustom => (
                String::new(),
                String::new(),
                prefs.translation_region.clone(),
                String::new(),
                String::new(),
            ),
            OpenAiEditorMode::EditingCustom(id) => {
                if let Some(ep) = find_custom_endpoint(&prefs.translation_custom_endpoints, id) {
                    (
                        ep.name.clone(),
                        ep.api_url.clone(),
                        prefs.translation_region.clone(),
                        ep.model.clone(),
                        ep.prompt.clone(),
                    )
                } else {
                    (
                        initial_name_value(&prefs),
                        initial_url_value(&prefs),
                        prefs.translation_region.clone(),
                        initial_model_value(&prefs),
                        initial_prompt_value(&prefs),
                    )
                }
            }
            OpenAiEditorMode::Active => (
                initial_name_value(&prefs),
                initial_url_value(&prefs),
                prefs.translation_region.clone(),
                initial_model_value(&prefs),
                initial_prompt_value(&prefs),
            ),
        };

        let name_input = tab.name_input.clone();
        let url_input = tab.url_input.clone();
        let key_input = tab.key_input.clone();
        let region_input = tab.region_input.clone();
        let model_input = tab.model_input.clone();
        let prompt_input = tab.prompt_input.clone();

        name_input.update(cx, |s, cx| s.set_value(name, window, cx));
        url_input.update(cx, |s, cx| s.set_value(url, window, cx));
        key_input.update(cx, |s, cx| s.set_value(String::new(), window, cx));
        region_input.update(cx, |s, cx| s.set_value(region, window, cx));
        model_input.update(cx, |s, cx| s.set_value(model, window, cx));
        prompt_input.update(cx, |s, cx| s.set_value(prompt, window, cx));

        if let Some(tab) = self.tabs.translation.as_mut() {
            if let OpenAiEditorMode::EditingCustom(id) = tab.editor_mode {
                if find_custom_endpoint(&prefs.translation_custom_endpoints, id).is_none() {
                    tab.editor_mode = OpenAiEditorMode::Active;
                }
            }
            tab.fetched_models.clear();
            tab.fetching_models = false;
            tab.saved_key_status = None;
            tab.saved_key_lookup_tag = None;
            tab.confirm_clear_key = false;
        }
        self.refresh_translation_key_status(cx);
    }

    fn resolve_editor_credential_target(&self, cx: &Context<Self>) -> Option<(EngineKind, String)> {
        let tab = self.tabs.translation.as_ref()?;
        let prefs = &self.app.read(cx).prefs;
        let engine = EngineKind::from_config(&prefs.translation_engine)?;
        match engine {
            EngineKind::DeepL | EngineKind::Google | EngineKind::Microsoft => {
                Some((engine, engine.credential_endpoint("")))
            }
            EngineKind::LibreTranslate => {
                let raw = tab.url_input.read(cx).value().trim().to_string();
                let norm = translate::normalize_endpoint(&raw);
                is_valid_http_endpoint(&norm).then(|| (engine, engine.credential_endpoint(&norm)))
            }
            EngineKind::OpenAiCompat => {
                if tab.editor_mode == OpenAiEditorMode::CreatingCustom {
                    return None;
                }
                if let Some(id) = tab.active_editing_custom_id(prefs) {
                    return Some((engine, custom_credential_endpoint(id)));
                }
                let raw = tab.url_input.read(cx).value().trim().to_string();
                let norm = normalize_openai_base(&raw);
                is_valid_http_endpoint(&norm).then(|| (engine, engine.credential_endpoint(&norm)))
            }
        }
    }

    fn refresh_translation_key_status(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.translation.as_ref() else {
            return;
        };
        let creating = tab.editor_mode == OpenAiEditorMode::CreatingCustom;
        let tag = if creating {
            Some(("creating".to_string(), String::new()))
        } else {
            self.resolve_editor_credential_target(cx)
                .map(|(engine, endpoint)| (engine.config_key().to_string(), endpoint))
        };

        let Some(tag_pair) = tag else {
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.saved_key_lookup_tag = Some(("none".to_string(), String::new()));
                tab.saved_key_status = Some(false);
            }
            return;
        };

        if tab.saved_key_lookup_tag.as_ref() == Some(&tag_pair) {
            return;
        }

        if creating {
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.saved_key_lookup_tag = Some(tag_pair);
                tab.saved_key_status = Some(false);
            }
            return;
        }

        if let Some(tab) = self.tabs.translation.as_mut() {
            tab.saved_key_lookup_tag = Some(tag_pair.clone());
            tab.saved_key_status = None;
        }

        let tag_for_bg = tag_pair.clone();
        cx.spawn(async move |this, cx| {
            let has_key = cx
                .background_executor()
                .spawn(async move {
                    kitemail_mail_core::secrets::load_translation_api_key(
                        &tag_for_bg.0,
                        &tag_for_bg.1,
                    )
                    .ok()
                    .flatten()
                    .is_some_and(|k| !k.trim().is_empty())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(tab) = this.tabs.translation.as_mut() {
                    if tab.saved_key_lookup_tag.as_ref() == Some(&tag_pair) {
                        tab.saved_key_status = Some(has_key);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn current_translate_config(&self, cx: &Context<Self>) -> TranslateConfig {
        let prefs = &self.app.read(cx).prefs;
        let mut cfg = TranslateConfig::from_prefs(prefs);
        if let Some(tab) = self.tabs.translation.as_ref() {
            cfg.api_url = tab.url_input.read(cx).value().trim().to_string();
            cfg.region = tab.region_input.read(cx).value().trim().to_string();
            cfg.model = tab.model_input.read(cx).value().trim().to_string();
            cfg.prompt = tab.prompt_input.read(cx).value().trim().to_string();
            if EngineKind::from_config(&cfg.engine) == Some(EngineKind::OpenAiCompat) {
                if tab.editor_mode == OpenAiEditorMode::CreatingCustom {
                    cfg.profile_name = tab.name_input.read(cx).value().trim().to_string();
                    cfg.credential_endpoint_override = Some("custom-endpoint:unsaved".to_string());
                } else if let Some(id) = tab.active_editing_custom_id(prefs) {
                    cfg.profile_name = tab.name_input.read(cx).value().trim().to_string();
                    cfg.credential_endpoint_override = Some(custom_credential_endpoint(id));
                } else {
                    cfg.credential_endpoint_override = None;
                }
            }
        }
        cfg
    }

    pub(crate) fn start_create_custom_endpoint(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.translation.as_mut() {
            if tab.testing || tab.fetching_models {
                return;
            }
            tab.editor_mode = OpenAiEditorMode::CreatingCustom;
            tab.feedback = None;
            tab.confirm_delete_custom_id = None;
            tab.confirm_clear_key = false;
        }
        self.load_editor_inputs_from_target(window, cx);
        cx.notify();
    }

    pub(crate) fn start_edit_custom_endpoint(
        &mut self,
        id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.translation.as_mut() {
            if tab.testing || tab.fetching_models {
                return;
            }
            tab.editor_mode = OpenAiEditorMode::EditingCustom(id);
            tab.feedback = None;
            tab.confirm_delete_custom_id = None;
            tab.confirm_clear_key = false;
        }
        self.load_editor_inputs_from_target(window, cx);
        cx.notify();
    }

    pub(crate) fn cancel_custom_endpoint_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.translation.as_mut() {
            if tab.testing || tab.fetching_models {
                return;
            }
            tab.editor_mode = OpenAiEditorMode::Active;
            tab.feedback = None;
            tab.confirm_delete_custom_id = None;
            tab.confirm_clear_key = false;
        }
        self.load_editor_inputs_from_target(window, cx);
        cx.notify();
    }

    pub(crate) fn select_openai_preset(
        &mut self,
        preset_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = custom_preset_id(preset_id) {
            let exists =
                find_custom_endpoint(&self.app.read(cx).prefs.translation_custom_endpoints, id)
                    .is_some();
            if !exists {
                return;
            }
            let next_preset = format_custom_preset_id(id);
            self.app.update(cx, |app, cx| {
                app.mutate_preferences(cx, move |prefs| {
                    prefs.translation_openai_preset = next_preset;
                });
                cx.notify();
            });
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.editor_mode = OpenAiEditorMode::Active;
                tab.feedback = None;
                tab.confirm_delete_custom_id = None;
                tab.confirm_clear_key = false;
            }
            self.load_editor_inputs_from_target(window, cx);
            cx.notify();
            return;
        }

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
            tab.editor_mode = OpenAiEditorMode::Active;
            tab.feedback = None;
            tab.confirm_delete_custom_id = None;
            tab.confirm_clear_key = false;
        }
        self.load_editor_inputs_from_target(window, cx);
        cx.notify();
    }

    pub(crate) fn delete_custom_endpoint(
        &mut self,
        id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.translation.as_ref() {
            if tab.testing || tab.fetching_models {
                return;
            }
        }
        let deleted_name = self
            .app
            .read(cx)
            .prefs
            .translation_custom_endpoints
            .iter()
            .find(|ep| ep.id == id)
            .map(|ep| ep.name.clone())
            .unwrap_or_default();
        if deleted_name.is_empty() {
            return;
        }

        self.app.update(cx, |app, cx| {
            app.mutate_preferences(cx, move |prefs| {
                prefs.translation_custom_endpoints.retain(|ep| ep.id != id);
                if custom_preset_id(&prefs.translation_openai_preset) == Some(id) {
                    if let Some(first) = prefs.translation_custom_endpoints.first() {
                        prefs.translation_openai_preset = format_custom_preset_id(first.id);
                    } else {
                        prefs.translation_openai_preset = "deepseek".to_string();
                        if let Some(preset) = find_openai_preset("deepseek") {
                            prefs.translation_api_url = preset.base_url.to_string();
                            prefs.translation_model = preset.default_model.to_string();
                        }
                    }
                }
            });
            cx.notify();
        });

        let should_reload =
            self.tabs
                .translation
                .as_ref()
                .is_some_and(|tab| match tab.editor_mode {
                    OpenAiEditorMode::Active => true,
                    OpenAiEditorMode::EditingCustom(eid) => eid == id,
                    OpenAiEditorMode::CreatingCustom => false,
                });
        if should_reload {
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.editor_mode = OpenAiEditorMode::Active;
            }
            self.load_editor_inputs_from_target(window, cx);
        }
        if let Some(tab) = self.tabs.translation.as_mut() {
            tab.confirm_delete_custom_id = None;
            tab.confirm_clear_key = false;
            tab.feedback = Some((
                true,
                SharedString::from(format!("已删除自定义接口「{deleted_name}」")),
            ));
        }
        cx.notify();

        let cred_endpoint = custom_credential_endpoint(id);
        cx.spawn(async move |_, cx| {
            let _ = cx
                .background_executor()
                .spawn(async move {
                    kitemail_mail_core::secrets::save_translation_api_key(
                        EngineKind::OpenAiCompat.config_key(),
                        &cred_endpoint,
                        "",
                    )
                })
                .await;
        })
        .detach();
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
        let prefs = self.app.read(cx).prefs.clone();
        let raw_url = tab.url_input.read(cx).value().trim().to_string();
        let key_input = tab.key_input.read(cx).value().trim().to_string();
        let creating_custom = tab.editor_mode == OpenAiEditorMode::CreatingCustom;
        let custom_cred_endpoint = tab
            .active_editing_custom_id(&prefs)
            .map(custom_credential_endpoint);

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
                    let key = if !key_input.is_empty() {
                        Some(key_input)
                    } else if creating_custom {
                        None
                    } else {
                        let cred_ep = custom_cred_endpoint.as_deref().unwrap_or(&endpoint);
                        kitemail_mail_core::secrets::load_translation_api_key(
                            EngineKind::OpenAiCompat.config_key(),
                            cred_ep,
                        )
                        .map_err(|e| format!("读取翻译 API Key 失败：{e}"))?
                    };
                    translate::fetch_openai_models(&endpoint, key.as_deref())
                        .map_err(|f| f.message())
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let mut auto_fill_model: Option<String> = None;
                let mut persist_model_for_active = false;
                if let Some(tab) = this.tabs.translation.as_mut() {
                    tab.fetching_models = false;
                    match result {
                        Ok(models) => {
                            let count = models.len();
                            if tab.model_input.read(cx).value().trim().is_empty() {
                                auto_fill_model = models.first().cloned();
                                persist_model_for_active =
                                    tab.editor_mode == OpenAiEditorMode::Active;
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
                                        "已获取 {count} 个可用模型，可在下拉列表选择"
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
                    if persist_model_for_active {
                        let model_for_prefs = model.clone();
                        app_entity.update(cx, |app, cx| {
                            app.mutate_preferences(cx, move |prefs| {
                                if let Some(id) = custom_preset_id(&prefs.translation_openai_preset)
                                {
                                    if let Some(ep) = prefs
                                        .translation_custom_endpoints
                                        .iter_mut()
                                        .find(|e| e.id == id)
                                    {
                                        ep.model = model_for_prefs;
                                        return;
                                    }
                                }
                                prefs.translation_model = model_for_prefs;
                            });
                        });
                    }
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
        let prefs = self.app.read(cx).prefs.clone();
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

        let is_custom_mode = tab.is_editing_custom_form(&prefs);
        let custom_name = tab.name_input.read(cx).value().trim().to_string();
        let existing_custom_id = tab.active_editing_custom_id(&prefs);
        if is_custom_mode {
            if custom_name.is_empty() {
                if let Some(tab) = self.tabs.translation.as_mut() {
                    tab.feedback = Some((false, SharedString::from("请填写自定义接口名称")));
                }
                cx.notify();
                return;
            }
            let duplicate = prefs.translation_custom_endpoints.iter().any(|ep| {
                Some(ep.id) != existing_custom_id && ep.name.eq_ignore_ascii_case(&custom_name)
            });
            if duplicate {
                if let Some(tab) = self.tabs.translation.as_mut() {
                    tab.feedback = Some((
                        false,
                        SharedString::from("已存在同名自定义接口，请使用其他名称"),
                    ));
                }
                cx.notify();
                return;
            }
        }

        let key = tab.key_input.read(cx).value().trim().to_string();
        let region = cfg.region.trim().to_string();
        let prompt = cfg.prompt.trim().to_string();

        let security_url = if engine.uses_custom_endpoint() {
            normalized_url.clone()
        } else {
            engine.credential_endpoint("")
        };
        if let Err(err) = translate::ensure_secure_api_key_transport(
            &security_url,
            (!key.is_empty()).then_some(key.as_str()),
        ) {
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.feedback = Some((false, SharedString::from(err)));
            }
            cx.notify();
            return;
        }

        let mut legacy_migrate_from_url: Option<String> = None;
        let credential_endpoint: String;
        let mut created_custom = false;

        if is_custom_mode {
            let target_id = if let Some(id) = existing_custom_id {
                id
            } else {
                created_custom = true;
                if key.is_empty()
                    && tab.editor_mode == OpenAiEditorMode::Active
                    && prefs
                        .translation_openai_preset
                        .eq_ignore_ascii_case("custom")
                    && is_valid_http_endpoint(&prefs.translation_api_url)
                {
                    legacy_migrate_from_url =
                        Some(normalize_openai_base(&prefs.translation_api_url));
                }
                prefs
                    .translation_custom_endpoints
                    .iter()
                    .map(|ep| ep.id)
                    .max()
                    .unwrap_or(0)
                    + 1
            };
            credential_endpoint = custom_credential_endpoint(target_id);

            let name_for_prefs = custom_name.clone();
            let url_for_prefs = normalized_url.clone();
            let model_for_prefs = model_trimmed.clone();
            let prompt_for_prefs = prompt.clone();
            let activate_created =
                created_custom || tab.editor_mode == OpenAiEditorMode::CreatingCustom;
            self.app.update(cx, |app, cx| {
                app.mutate_preferences(cx, move |prefs| {
                    if let Some(ep) = prefs
                        .translation_custom_endpoints
                        .iter_mut()
                        .find(|e| e.id == target_id)
                    {
                        ep.name = name_for_prefs;
                        ep.api_url = url_for_prefs;
                        ep.model = model_for_prefs;
                        ep.prompt = prompt_for_prefs;
                    } else {
                        prefs
                            .translation_custom_endpoints
                            .push(CustomTranslationEndpoint {
                                id: target_id,
                                name: name_for_prefs,
                                api_url: url_for_prefs,
                                model: model_for_prefs,
                                prompt: prompt_for_prefs,
                            });
                    }
                    if activate_created {
                        prefs.translation_openai_preset = format_custom_preset_id(target_id);
                    }
                });
                cx.notify();
            });
            if let Some(tab) = self.tabs.translation.as_mut() {
                if created_custom {
                    tab.editor_mode = OpenAiEditorMode::Active;
                }
            }
        } else {
            credential_endpoint = engine.credential_endpoint(&normalized_url);
            let url_for_prefs = normalized_url.clone();
            let region_for_prefs = region.clone();
            let model_for_prefs = model_trimmed.clone();
            let prompt_for_prefs = prompt.clone();
            self.app.update(cx, |app, cx| {
                app.mutate_preferences(cx, move |prefs| match engine {
                    EngineKind::OpenAiCompat => {
                        prefs.translation_api_url = url_for_prefs;
                        prefs.translation_model = model_for_prefs;
                        prefs.translation_prompt = prompt_for_prefs;
                    }
                    EngineKind::LibreTranslate => {
                        prefs.translation_libre_url = url_for_prefs;
                    }
                    EngineKind::Microsoft => {
                        prefs.translation_region = region_for_prefs;
                    }
                    EngineKind::DeepL | EngineKind::Google => {}
                });
                cx.notify();
            });
        }

        if key.is_empty() && legacy_migrate_from_url.is_none() {
            let msg = if created_custom {
                format!("已添加并启用自定义接口「{custom_name}」")
            } else if is_custom_mode {
                format!("已保存自定义接口「{custom_name}」（原有 API Key 保持不变）")
            } else {
                "已保存翻译配置（原有 API Key 保持不变）".to_string()
            };
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.saved_key_lookup_tag = None;
                tab.feedback = Some((true, SharedString::from(msg)));
            }
            self.refresh_translation_key_status(cx);
            cx.notify();
            return;
        }

        if let Some(tab) = self.tabs.translation.as_mut() {
            tab.testing = true;
            tab.feedback = None;
        }
        cx.notify();

        let engine_key = engine.config_key().to_string();
        let cred_ep_for_bg = credential_endpoint.clone();
        cx.spawn(async move |this, cx| {
            let key_result = cx
                .background_executor()
                .spawn(async move {
                    if !key.is_empty() {
                        kitemail_mail_core::secrets::save_translation_api_key(
                            &engine_key,
                            &cred_ep_for_bg,
                            &key,
                        )
                        .map(|()| true)
                    } else if let Some(old_url) = legacy_migrate_from_url {
                        if let Ok(Some(old_key)) =
                            kitemail_mail_core::secrets::load_translation_api_key(
                                &engine_key,
                                &old_url,
                            )
                        {
                            if !old_key.trim().is_empty() {
                                kitemail_mail_core::secrets::save_translation_api_key(
                                    &engine_key,
                                    &cred_ep_for_bg,
                                    &old_key,
                                )?;
                                return Ok(true);
                            }
                        }
                        Ok(false)
                    } else {
                        Ok(false)
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let handle = this.window_handle;
                if let Some(tab) = this.tabs.translation.as_mut() {
                    tab.testing = false;
                    tab.saved_key_lookup_tag = None;
                    match key_result {
                        Ok(saved_key) => {
                            let key_input = tab.key_input.clone();
                            let _ = handle.update(cx, |_, window, cx| {
                                key_input.update(cx, |s, cx| s.set_value("", window, cx));
                            });
                            let msg = if created_custom {
                                if saved_key {
                                    format!("已添加自定义接口「{custom_name}」并保存 API Key")
                                } else {
                                    format!("已添加并启用自定义接口「{custom_name}」")
                                }
                            } else if is_custom_mode {
                                format!("已保存自定义接口「{custom_name}」与 API Key")
                            } else {
                                "已保存翻译配置与 API Key".to_string()
                            };
                            tab.feedback = Some((true, SharedString::from(msg)));
                        }
                        Err(err) => {
                            tab.feedback =
                                Some((false, SharedString::from(format!("保存失败：{err}"))));
                        }
                    }
                }
                this.refresh_translation_key_status(cx);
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
        if tab.editor_mode == OpenAiEditorMode::CreatingCustom {
            let key_input = tab.key_input.clone();
            let handle = self.window_handle;
            let _ = handle.update(cx, |_, window, cx| {
                key_input.update(cx, |s, cx| s.set_value("", window, cx));
            });
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.feedback = Some((true, SharedString::from("已清空输入框中的密钥")));
            }
            cx.notify();
            return;
        }

        let prefs = self.app.read(cx).prefs.clone();
        let cfg = self.current_translate_config(cx);
        let Some(engine) = EngineKind::from_config(&cfg.engine) else {
            if let Some(tab) = self.tabs.translation.as_mut() {
                tab.feedback = Some((false, SharedString::from("请先选择翻译服务")));
            }
            cx.notify();
            return;
        };

        let credential_endpoint = if let Some(id) = tab.active_editing_custom_id(&prefs) {
            custom_credential_endpoint(id)
        } else {
            let saved_url = match engine {
                EngineKind::LibreTranslate if !prefs.translation_libre_url.trim().is_empty() => {
                    prefs.translation_libre_url.clone()
                }
                _ => prefs.translation_api_url.clone(),
            };
            let candidate_url = if cfg.api_url.trim().is_empty() {
                saved_url
            } else {
                cfg.api_url.clone()
            };
            match engine {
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
                EngineKind::LibreTranslate => {
                    match validate_translation_endpoint_url(&candidate_url) {
                        Ok(u) => engine.credential_endpoint(&u),
                        Err(err) => {
                            if let Some(tab) = self.tabs.translation.as_mut() {
                                tab.feedback = Some((false, SharedString::from(err)));
                            }
                            cx.notify();
                            return;
                        }
                    }
                }
                EngineKind::DeepL | EngineKind::Google | EngineKind::Microsoft => {
                    engine.credential_endpoint("")
                }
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
                    tab.saved_key_lookup_tag = None;
                    let key_input = tab.key_input.clone();
                    let _ = handle.update(cx, |_, window, cx| {
                        key_input.update(cx, |s, cx| s.set_value("", window, cx));
                    });
                    tab.feedback = Some(match res {
                        Ok(()) => (true, SharedString::from("已清除当前服务对应的 API Key")),
                        Err(err) => (false, SharedString::from(format!("清除失败：{err}"))),
                    });
                }
                this.refresh_translation_key_status(cx);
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
        let has_key_hint = if tab.editor_mode == OpenAiEditorMode::CreatingCustom {
            Some(!key_input.is_empty())
        } else {
            None
        };

        match translate::decide_config(
            &cfg,
            translate::Surface::Reader,
            true,
            None,
            false,
            has_key_hint,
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

fn labeled_field(
    label: impl Into<SharedString>,
    right_accessory: Option<AnyElement>,
    control: AnyElement,
    p: &HylkiPalette,
) -> AnyElement {
    v_flex()
        .w_full()
        .gap_1p5()
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_muted)
                        .child(label.into()),
                )
                .when_some(right_accessory, |row, acc| row.child(acc)),
        )
        .child(control)
        .into_any_element()
}

fn status_pill(text: impl Into<SharedString>, accent: bool, p: &HylkiPalette) -> AnyElement {
    div()
        .flex_shrink_0()
        .px_2()
        .py_0p5()
        .rounded(px(999.0))
        .bg(if accent { p.accent_soft() } else { p.surface })
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(if accent { p.accent } else { p.text_muted })
        .child(text.into())
        .into_any_element()
}

fn key_status_accessory(
    engine: EngineKind,
    creating_custom: bool,
    url_value: &str,
    saved_key_status: Option<bool>,
    p: &HylkiPalette,
) -> AnyElement {
    if creating_custom {
        return status_pill("新建接口", false, p);
    }
    match saved_key_status {
        Some(true) => status_pill("已保存密钥", true, p),
        Some(false) => {
            let key_optional = engine == EngineKind::LibreTranslate
                || (engine == EngineKind::OpenAiCompat && is_loopback_endpoint(url_value));
            if key_optional {
                status_pill("无鉴权可留空", false, p)
            } else {
                status_pill("未保存密钥", false, p)
            }
        }
        None => status_pill("检查密钥状态…", false, p),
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
    win.refresh_translation_key_status(cx);

    let Some(tab) = win.tabs.translation.as_ref() else {
        return div().into_any_element();
    };
    let (prefs, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.demo_mode)
    };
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

    // 卡片 1：翻译服务（引擎 + 当前接口）
    let mut service_rows = vec![setting_row(
        "pref-translation-engine",
        "翻译引擎",
        Some("仅在您点击翻译时发送正文；OpenPGP 加密邮件不会外发"),
        combo_button(
            "cb-trans-engine",
            engine_lbl,
            TRANSLATION_ENGINES,
            engine_cur,
            demo_mode || busy,
            move |val, window, cx| {
                app_eng.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |prefs| {
                        prefs.translation_engine = val.to_string();
                        if val == "openai_compat"
                            && prefs.translation_api_url.trim().is_empty()
                            && custom_preset_id(&prefs.translation_openai_preset).is_none()
                        {
                            if let Some(preset) =
                                find_openai_preset(&prefs.translation_openai_preset)
                            {
                                if preset.id != "custom" {
                                    prefs.translation_api_url = preset.base_url.to_string();
                                    if prefs.translation_model.trim().is_empty() {
                                        prefs.translation_model = preset.default_model.to_string();
                                    }
                                }
                            }
                        }
                    });
                    cx.notify();
                });
                win_entity.update(cx, |win, cx| {
                    win.sync_translation_inputs_from_prefs(window, cx);
                    cx.notify();
                });
            },
        ),
        demo_mode,
        is_hit(win, "pref-translation-engine"),
        p,
    )];

    if selected_engine == Some(EngineKind::OpenAiCompat) {
        let mut preset_options: Vec<(SharedString, String)> = prefs
            .translation_custom_endpoints
            .iter()
            .map(|ep| {
                (
                    SharedString::from(format!("自定义 · {}", ep.name)),
                    format_custom_preset_id(ep.id),
                )
            })
            .collect();
        preset_options.extend(
            OPENAI_PRESETS
                .iter()
                .filter(|preset| preset.id != "custom")
                .map(|preset| (SharedString::from(preset.label), preset.id.to_string())),
        );

        let active_custom = custom_preset_id(&prefs.translation_openai_preset)
            .and_then(|id| find_custom_endpoint(&prefs.translation_custom_endpoints, id));
        let (active_lbl, active_val) = if let Some(ep) = active_custom {
            (
                SharedString::from(format!("自定义 · {}", ep.name)),
                format_custom_preset_id(ep.id),
            )
        } else if prefs
            .translation_openai_preset
            .eq_ignore_ascii_case("custom")
        {
            (SharedString::from("自定义（待命名）"), "custom".to_string())
        } else {
            let preset = find_openai_preset(&prefs.translation_openai_preset)
                .filter(|preset| preset.id != "custom")
                .unwrap_or(&OPENAI_PRESETS[0]);
            (SharedString::from(preset.label), preset.id.to_string())
        };

        let win_for_preset = cx.entity();
        service_rows.push(setting_row(
            "pref-translation-openai-preset",
            "当前接口",
            Some("选择内置服务商或已添加的自定义命名接口"),
            combo_button_dynamic(
                "cb-trans-openai-preset",
                active_lbl,
                preset_options,
                active_val,
                demo_mode || busy,
                move |val, window, cx| {
                    win_for_preset.update(cx, |win, cx| {
                        win.select_openai_preset(&val, window, cx);
                    });
                },
            ),
            demo_mode,
            is_hit(win, "pref-translation-openai-preset"),
            p,
        ));
    }

    let service_group = setting_group("翻译服务", None, CARDS_WIDE_MAX_WIDTH, service_rows, p);

    // 卡片 2：自定义命名接口列表（仅 OpenAI 兼容显示）
    let custom_group = if selected_engine == Some(EngineKind::OpenAiCompat) {
        let mut custom_rows: Vec<AnyElement> = Vec::new();
        let active_custom_id = custom_preset_id(&prefs.translation_openai_preset);
        for (idx, ep) in prefs.translation_custom_endpoints.iter().enumerate() {
            let id = ep.id;
            let is_active = active_custom_id == Some(id);
            let is_editing = tab.editor_mode == OpenAiEditorMode::EditingCustom(id);
            let confirming_delete = tab.confirm_delete_custom_id == Some(id);
            let subtitle = if ep.model.trim().is_empty() {
                ep.api_url.clone()
            } else {
                format!("{} · {}", ep.model, ep.api_url)
            };

            let mut title_row = h_flex().w_full().min_w_0().items_center().gap_1p5().child(
                div()
                    .min_w_0()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text)
                    .truncate()
                    .child(SharedString::from(ep.name.clone())),
            );
            if is_active {
                title_row = title_row.child(status_pill("使用中", true, p));
            }
            if is_editing {
                title_row = title_row.child(status_pill("编辑中", false, p));
            }

            let mut row_actions = h_flex().items_center().gap_1().flex_shrink_0();
            if confirming_delete {
                row_actions = row_actions
                    .child(
                        Button::new(("trans-custom-del-cancel", idx))
                            .outline()
                            .compact()
                            .disabled(demo_mode || busy)
                            .label("取消")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(tab) = this.tabs.translation.as_mut() {
                                    tab.confirm_delete_custom_id = None;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("trans-custom-del-confirm", idx))
                            .danger()
                            .compact()
                            .disabled(demo_mode || busy)
                            .label("确认删除")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(tab) = this.tabs.translation.as_mut() {
                                    tab.confirm_delete_custom_id = None;
                                }
                                this.delete_custom_endpoint(id, window, cx);
                            })),
                    );
            } else {
                if !is_active {
                    row_actions = row_actions.child(
                        Button::new(("trans-custom-use", idx))
                            .outline()
                            .compact()
                            .disabled(demo_mode || busy)
                            .label("选用")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let preset = format_custom_preset_id(id);
                                this.select_openai_preset(&preset, window, cx);
                            })),
                    );
                }
                row_actions = row_actions
                    .child(
                        Button::new(("trans-custom-edit", idx))
                            .ghost()
                            .compact()
                            .disabled(demo_mode || busy)
                            .icon(IconName::Pencil)
                            .tooltip("编辑自定义接口")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.start_edit_custom_endpoint(id, window, cx);
                            })),
                    )
                    .child(
                        Button::new(("trans-custom-del", idx))
                            .ghost()
                            .compact()
                            .disabled(demo_mode || busy)
                            .icon(IconName::Trash)
                            .tooltip("删除自定义接口")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(tab) = this.tabs.translation.as_mut() {
                                    tab.confirm_delete_custom_id = Some(id);
                                    tab.confirm_clear_key = false;
                                }
                                cx.notify();
                            })),
                    );
            }

            let hover_bg = p.surface.opacity(0.65);
            custom_rows.push(
                h_flex()
                    .id(("trans-custom-row", idx))
                    .w_full()
                    .min_h(px(52.0))
                    .px_4()
                    .py_2p5()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .when(is_editing, |row| row.bg(p.accent.opacity(0.08)))
                    .when(!is_editing && !demo_mode, |row| {
                        row.hover(move |s| s.bg(hover_bg))
                    })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(title_row)
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .truncate()
                                    .child(SharedString::from(subtitle)),
                            ),
                    )
                    .child(row_actions)
                    .into_any_element(),
            );
        }

        let count = prefs.translation_custom_endpoints.len();
        let count_text = if count == 0 {
            "尚未添加自定义接口，支持自建代理、中转网关或本机模型入口".to_string()
        } else {
            format!("共 {count} 个自定义接口，各自独立保存密钥与提示词")
        };
        custom_rows.push(
            h_flex()
                .w_full()
                .px_4()
                .py_2p5()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(p.text_muted)
                        .child(SharedString::from(count_text)),
                )
                .child(
                    Button::new("trans-custom-add-btn")
                        .outline()
                        .compact()
                        .disabled(demo_mode || busy)
                        .icon(IconName::Plus)
                        .label("新建自定义接口")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.start_create_custom_endpoint(window, cx);
                        })),
                )
                .into_any_element(),
        );

        Some(setting_group(
            "自定义接口",
            Some("为不同的 OpenAI 兼容服务分别命名与配置，切换时互不覆盖"),
            CARDS_WIDE_MAX_WIDTH,
            custom_rows,
            p,
        ))
    } else {
        None
    };

    // 卡片 3：连接配置表单（选中具体引擎时显示）
    let config_group = selected_engine.map(|engine| {
        let is_custom_form = tab.is_editing_custom_form(&prefs);
        let active_custom_id = tab.active_editing_custom_id(&prefs);
        let creating_custom = tab.editor_mode == OpenAiEditorMode::CreatingCustom;
        let url_value = tab.url_input.read(cx).value().to_string();

        let card_title = match engine {
            EngineKind::OpenAiCompat => match tab.editor_mode {
                OpenAiEditorMode::CreatingCustom => "新建自定义接口".to_string(),
                OpenAiEditorMode::EditingCustom(id) => find_custom_endpoint(
                    &prefs.translation_custom_endpoints,
                    id,
                )
                .map(|ep| format!("编辑自定义接口 · {}", ep.name))
                .unwrap_or_else(|| "编辑自定义接口".to_string()),
                OpenAiEditorMode::Active => {
                    if let Some(id) = active_custom_id {
                        find_custom_endpoint(&prefs.translation_custom_endpoints, id)
                            .map(|ep| format!("自定义接口配置 · {}", ep.name))
                            .unwrap_or_else(|| "自定义接口配置".to_string())
                    } else if prefs.translation_openai_preset.eq_ignore_ascii_case("custom") {
                        "新建自定义接口".to_string()
                    } else {
                        let preset_label = find_openai_preset(&prefs.translation_openai_preset)
                            .filter(|p| p.id != "custom")
                            .map(|p| p.label)
                            .unwrap_or("OpenAI 兼容");
                        format!("连接配置 · {preset_label}")
                    }
                }
            },
            other => format!("连接配置 · {}", other.label()),
        };

        let card_desc = match engine {
            EngineKind::OpenAiCompat => {
                "API Key 存入 Windows 凭据管理器；非本机地址禁止明文 http:// 传输密钥，HTML 邮件将保留原排版"
            }
            EngineKind::DeepL => {
                "使用 DeepL v2 API；免费版密钥（以 :fx 结尾）会自动路由到 api-free.deepl.com"
            }
            EngineKind::Google => "使用 Google Cloud Translation v2 Basic API",
            EngineKind::Microsoft => {
                "使用 Microsoft Translator v3 API；若为全球资源，资源区域（Region）可留空"
            }
            EngineKind::LibreTranslate => {
                "填写自建或公共 LibreTranslate 地址（如 http://127.0.0.1:5000）；无鉴权服务可将 API Key 留空"
            }
        };

        let mut form = v_flex().w_full().px_4().py_3p5().gap_3();

        if is_custom_form {
            form = form.child(labeled_field(
                "接口名称",
                None,
                Input::new(&tab.name_input).cleanable(true).into_any_element(),
                p,
            ));
        }

        if engine.uses_custom_endpoint() {
            form = form.child(labeled_field(
                "服务地址 (Base URL)",
                None,
                Input::new(&tab.url_input).cleanable(true).into_any_element(),
                p,
            ));
        }

        form = form.child(labeled_field(
            "API Key",
            Some(key_status_accessory(
                engine,
                creating_custom,
                &url_value,
                tab.saved_key_status,
                p,
            )),
            Input::new(&tab.key_input)
                .cleanable(true)
                .mask_toggle()
                .into_any_element(),
            p,
        ));

        if engine == EngineKind::Microsoft {
            form = form.child(labeled_field(
                "资源区域 (Region，可选)",
                None,
                Input::new(&tab.region_input)
                    .cleanable(true)
                    .into_any_element(),
                p,
            ));
        }

        if engine == EngineKind::OpenAiCompat {
            let fetch_btn = Button::new("trans-fetch-models-btn")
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
                }))
                .into_any_element();

            let model_control = h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&tab.model_input).cleanable(true)),
                )
                .when(!tab.fetched_models.is_empty(), |row| {
                    let model_opts: Vec<(SharedString, String)> = tab
                        .fetched_models
                        .iter()
                        .map(|m| (SharedString::from(m.clone()), m.clone()))
                        .collect();
                    let current_model = tab.model_input.read(cx).value().trim().to_string();
                    let win_for_model = cx.entity();
                    let app_for_model = app_entity.clone();
                    let persist_on_pick = tab.editor_mode == OpenAiEditorMode::Active;
                    row.child(combo_button_dynamic(
                        "cb-trans-fetched-models",
                        SharedString::from(format!("选择模型 ({})", tab.fetched_models.len())),
                        model_opts,
                        current_model,
                        demo_mode || busy,
                        move |chosen, window, cx| {
                            if persist_on_pick {
                                let m_prefs = chosen.clone();
                                app_for_model.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, move |prefs| {
                                        if let Some(id) =
                                            custom_preset_id(&prefs.translation_openai_preset)
                                        {
                                            if let Some(ep) = prefs
                                                .translation_custom_endpoints
                                                .iter_mut()
                                                .find(|e| e.id == id)
                                            {
                                                ep.model = m_prefs;
                                                return;
                                            }
                                        }
                                        prefs.translation_model = m_prefs;
                                    });
                                });
                            }
                            win_for_model.update(cx, |win, cx| {
                                if let Some(t) = win.tabs.translation.as_ref() {
                                    let input = t.model_input.clone();
                                    input.update(cx, |s, cx| s.set_value(chosen, window, cx));
                                }
                                cx.notify();
                            });
                        },
                    ))
                })
                .into_any_element();

            form = form.child(labeled_field("模型名称", Some(fetch_btn), model_control, p));

            let reset_prompt_btn = Button::new("trans-reset-prompt-btn")
                .ghost()
                .compact()
                .disabled(demo_mode || busy)
                .label("恢复默认")
                .on_click(cx.listener(|this, _, window, cx| {
                    let prefs = this.app.read(cx).prefs.clone();
                    if this
                        .tabs
                        .translation
                        .as_ref()
                        .is_some_and(|tab| tab.editor_mode == OpenAiEditorMode::Active)
                    {
                        let app = this.app.clone();
                        let active_cid = custom_preset_id(&prefs.translation_openai_preset);
                        app.update(cx, |app, cx| {
                            app.mutate_preferences(cx, move |prefs| {
                                if let Some(id) = active_cid {
                                    if let Some(ep) = prefs
                                        .translation_custom_endpoints
                                        .iter_mut()
                                        .find(|e| e.id == id)
                                    {
                                        ep.prompt.clear();
                                        return;
                                    }
                                }
                                prefs.translation_prompt.clear();
                            });
                        });
                    }
                    if let Some(tab) = this.tabs.translation.as_ref() {
                        let input = tab.prompt_input.clone();
                        input.update(cx, |s, cx| s.set_value(String::new(), window, cx));
                    }
                    cx.notify();
                }))
                .into_any_element();

            form = form.child(labeled_field(
                "翻译提示词（System Prompt，支持 {{target}}）",
                Some(reset_prompt_btn),
                Textarea::new(&tab.prompt_input).into_any_element(),
                p,
            ));
        }

        let show_cancel = matches!(
            tab.editor_mode,
            OpenAiEditorMode::CreatingCustom | OpenAiEditorMode::EditingCustom(_)
        );
        let save_label = if creating_custom {
            "保存并启用"
        } else if matches!(tab.editor_mode, OpenAiEditorMode::EditingCustom(_)) {
            "保存修改"
        } else {
            "保存配置"
        };

        let left_action = h_flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .when(show_cancel, |row| {
                row.child(
                    Button::new("trans-cancel-edit-btn")
                        .ghost()
                        .compact()
                        .disabled(demo_mode || busy)
                        .label("取消编辑")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.cancel_custom_endpoint_edit(window, cx);
                        })),
                )
            })
            .when(!creating_custom, |row| {
                if tab.confirm_clear_key {
                    row.child(
                        Button::new("trans-clear-key-cancel")
                            .outline()
                            .compact()
                            .disabled(demo_mode || busy)
                            .label("取消")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(tab) = this.tabs.translation.as_mut() {
                                    tab.confirm_clear_key = false;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("trans-clear-key-confirm")
                            .danger()
                            .compact()
                            .disabled(demo_mode || busy)
                            .label("确认清除")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(tab) = this.tabs.translation.as_mut() {
                                    tab.confirm_clear_key = false;
                                }
                                this.clear_translation_api_key(cx);
                            })),
                    )
                } else {
                    row.child(
                        Button::new("trans-clear-key-btn")
                            .ghost()
                            .compact()
                            .disabled(demo_mode || busy || tab.saved_key_status == Some(false))
                            .label("清除密钥")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(tab) = this.tabs.translation.as_mut() {
                                    tab.confirm_clear_key = true;
                                    tab.confirm_delete_custom_id = None;
                                }
                                cx.notify();
                            })),
                    )
                }
            })
            .into_any_element();

        let action_row = h_flex()
            .w_full()
            .flex_wrap()
            .px_4()
            .py_2p5()
            .items_center()
            .justify_between()
            .gap_2()
            .child(left_action)
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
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
                            .primary()
                            .compact()
                            .disabled(demo_mode || busy)
                            .label(save_label)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_translation_config(cx);
                            })),
                    ),
            )
            .into_any_element();

        setting_group(
            card_title,
            Some(card_desc),
            CARDS_WIDE_MAX_WIDTH,
            vec![form.into_any_element(), action_row],
            p,
        )
    });

    // 卡片 4：目标语言与入口
    let engine_disabled = selected_engine.is_none();
    let behavior_disabled = demo_mode || engine_disabled;
    let behavior_group = setting_group(
        "目标语言与入口",
        engine_disabled.then_some("请先在上方启用翻译引擎"),
        CARDS_WIDE_MAX_WIDTH,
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
                    behavior_disabled,
                    move |val, _, cx| {
                        app_tgt.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |prefs| {
                                prefs.translation_target_language = val;
                            });
                        });
                    },
                ),
                behavior_disabled,
                is_hit(win, "pref-translation-target"),
                p,
            ),
            setting_row(
                "pref-translation-reader",
                "阅读器自动检测外语并提示翻译",
                Some("本地离线检测正文语种，与目标语言不同时在卡片顶部提示翻译；也可随时从卡片 ⋯ 菜单手动翻译"),
                pref_switch(
                    "sw-trans-reader",
                    prefs.translation_offer_reader,
                    behavior_disabled,
                    app_entity.clone(),
                    |p, v| p.translation_offer_reader = v,
                ),
                behavior_disabled,
                is_hit(win, "pref-translation-reader"),
                p,
            ),
            setting_row(
                "pref-translation-composer",
                "写信器提供正文翻译入口",
                Some("在写信工具栏中提供多语言翻译与一键还原入口"),
                pref_switch(
                    "sw-trans-composer",
                    prefs.translation_offer_composer,
                    behavior_disabled,
                    app_entity,
                    |p, v| p.translation_offer_composer = v,
                ),
                behavior_disabled,
                is_hit(win, "pref-translation-composer"),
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
        .child(service_group)
        .when_some(custom_group, |el, g| el.child(g))
        .when_some(config_group, |el, g| el.child(g))
        .child(behavior_group)
        .into_any_element()
}
