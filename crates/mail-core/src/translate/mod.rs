//! 邮件翻译核心模块：
//! - 多引擎统一接入：OpenAI 兼容（DeepSeek / 本地 LLM / 自定义接口）、DeepL、
//!   Google Cloud Translation v2、Microsoft Translator v3、LibreTranslate；
//! - HTML 原位保留排版翻译（[`in_place::InPlace`]）与纯文本分块翻译；
//! - 离线语种检测（[`detect`]）、分块上限保护（120k 字符）与进程内会话缓存；
//! - API Key 按「引擎 + 稳定凭据端点」存入 Windows 凭据管理器，不落配置、不随备份导出，
//!   非回环地址禁止通过明文 HTTP 发送 API Key。

use std::collections::HashMap;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use crate::config::{AppPreferences, CustomTranslationEndpoint};
use crate::html_sanitize::{escape_html_text, html_to_readable_text};
use crate::secrets;

pub mod detect;
pub mod engines;
mod in_place;

pub use detect::{detect, differs};
pub use engines::{
    build_llm_system_prompt, build_request_body, classify_status, classify_transport,
    ensure_secure_api_key_transport, fetch_openai_models, is_loopback_endpoint,
    is_valid_http_endpoint, libretranslate_url, normalize_endpoint, normalize_openai_base,
    openai_chat_completions_url, openai_chat_completions_urls, openai_models_urls,
    parse_openai_models_response, parse_response, strip_markdown_code_fence, TranslateFailure,
};

/// 单段送译最大字符数（控制配额损失并低于各服务单段上限）。
pub const CHUNK: usize = 4_500;
/// 单次批量 HTTP 请求字符上限（低于 Microsoft 50,000 字符限制）。
pub const BATCH: usize = 40_000;
/// 单封邮件送译总字符上限（防止超长日志/订阅邮件一次性耗尽额度）。
pub const LIMIT: usize = 120_000;

/// 连接测试固定短句（自动避开与目标语言相同的语种）。
pub const TEST_SENTENCE: &str = "Good morning, this is a translation test.";
pub const TEST_SENTENCE_ZH: &str = "你好，这是一条翻译连接测试消息。";

/// OpenAI 兼容默认提示词（`{{target}}` 在送译时替换为目标语言）。
pub const DEFAULT_TRANSLATION_PROMPT: &str =
    "你是专业邮件翻译助手。请将用户输入准确、自然、流畅地翻译为 {{target}}，\
     保留原意、语气、专有名词、邮箱地址、链接与代码片段。";

/// 常用目标语言列表 `(代码, 展示名)`。
pub const LANGUAGES: &[(&str, &str)] = &[
    ("zh-Hans", "简体中文"),
    ("zh-Hant", "繁體中文"),
    ("en", "English"),
    ("ja", "日本語"),
    ("ko", "한국어"),
    ("fr", "Français"),
    ("de", "Deutsch"),
    ("es", "Español"),
    ("ru", "Русский"),
    ("pt-BR", "Português (Brasil)"),
    ("pt-PT", "Português (Portugal)"),
    ("it", "Italiano"),
    ("nl", "Nederlands"),
    ("pl", "Polski"),
    ("tr", "Türkçe"),
    ("ar", "العربية"),
    ("vi", "Tiếng Việt"),
    ("th", "ไทย"),
    ("id", "Bahasa Indonesia"),
    ("uk", "Українська"),
];

/// OpenAI 兼容常用服务商预设。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenAiPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub requires_key: bool,
}

/// 常用 OpenAI 兼容接口预设列表，最后一项固定为 `"custom"` 自定义入口。
pub const OPENAI_PRESETS: &[OpenAiPreset] = &[
    OpenAiPreset {
        id: "deepseek",
        label: "DeepSeek",
        base_url: "https://api.deepseek.com",
        default_model: "deepseek-chat",
        requires_key: true,
    },
    OpenAiPreset {
        id: "openai",
        label: "OpenAI",
        base_url: "https://api.openai.com/v1",
        default_model: "gpt-4o-mini",
        requires_key: true,
    },
    OpenAiPreset {
        id: "siliconflow",
        label: "硅基流动 (SiliconFlow)",
        base_url: "https://api.siliconflow.cn/v1",
        default_model: "deepseek-ai/DeepSeek-V3",
        requires_key: true,
    },
    OpenAiPreset {
        id: "dashscope",
        label: "通义千问 (DashScope)",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        default_model: "qwen-plus",
        requires_key: true,
    },
    OpenAiPreset {
        id: "zhipu",
        label: "智谱 (BigModel)",
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        default_model: "glm-4-flash",
        requires_key: true,
    },
    OpenAiPreset {
        id: "openrouter",
        label: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        default_model: "deepseek/deepseek-chat",
        requires_key: true,
    },
    OpenAiPreset {
        id: "ollama",
        label: "Ollama（本机）",
        base_url: "http://127.0.0.1:11434/v1",
        default_model: "qwen2.5:7b",
        requires_key: false,
    },
    OpenAiPreset {
        id: "lmstudio",
        label: "LM Studio（本机）",
        base_url: "http://127.0.0.1:1234/v1",
        default_model: "",
        requires_key: false,
    },
    OpenAiPreset {
        id: "custom",
        label: "自定义",
        base_url: "",
        default_model: "",
        requires_key: false,
    },
];

pub fn find_openai_preset(id: &str) -> Option<&'static OpenAiPreset> {
    let norm = id.trim().to_ascii_lowercase();
    OPENAI_PRESETS.iter().find(|p| p.id == norm)
}

/// 自定义命名接口在 `translation_openai_preset` 中的存储前缀。
pub const CUSTOM_PRESET_PREFIX: &str = "custom:";

/// 解析 `"custom:<id>"` 格式的预设标识，返回自定义接口 ID。
pub fn custom_preset_id(preset: &str) -> Option<u32> {
    preset
        .trim()
        .strip_prefix(CUSTOM_PRESET_PREFIX)
        .and_then(|s| s.trim().parse::<u32>().ok())
}

/// 构造 `"custom:<id>"` 格式的预设标识。
pub fn format_custom_preset_id(id: u32) -> String {
    format!("{CUSTOM_PRESET_PREFIX}{id}")
}

/// 构造自定义命名接口在凭据管理器中使用的稳定端点指纹（按 ID 隔离，修改 URL 或名称不丢密钥）。
pub fn custom_credential_endpoint(id: u32) -> String {
    format!("custom-endpoint:{id}")
}

/// 按 ID 查找用户自定义命名接口。
pub fn find_custom_endpoint(
    endpoints: &[CustomTranslationEndpoint],
    id: u32,
) -> Option<&CustomTranslationEndpoint> {
    endpoints.iter().find(|ep| ep.id == id)
}

/// 翻译引擎种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EngineKind {
    OpenAiCompat,
    DeepL,
    Google,
    Microsoft,
    LibreTranslate,
}

impl EngineKind {
    /// 按偏好设置里的引擎字符串解析（兼容旧值 `"local_llm"` / `"deepseek"`）。
    pub fn from_config(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai_compat" | "deepseek" | "local_llm" => Some(Self::OpenAiCompat),
            "deepl" => Some(Self::DeepL),
            "google" => Some(Self::Google),
            "microsoft" => Some(Self::Microsoft),
            "libretranslate" => Some(Self::LibreTranslate),
            _ => None,
        }
    }

    pub fn config_key(self) -> &'static str {
        match self {
            Self::OpenAiCompat => "openai_compat",
            Self::DeepL => "deepl",
            Self::Google => "google",
            Self::Microsoft => "microsoft",
            Self::LibreTranslate => "libretranslate",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAiCompat => "OpenAI 兼容",
            Self::DeepL => "DeepL",
            Self::Google => "Google Cloud Translation",
            Self::Microsoft => "Microsoft Translator",
            Self::LibreTranslate => "LibreTranslate",
        }
    }

    /// 是否支持自定义服务地址。
    pub fn uses_custom_endpoint(self) -> bool {
        matches!(self, Self::OpenAiCompat | Self::LibreTranslate)
    }

    /// 在当前端点下是否强制要求 API Key。
    pub fn requires_api_key(self, endpoint: &str) -> bool {
        match self {
            Self::DeepL | Self::Google | Self::Microsoft => true,
            Self::LibreTranslate => false,
            Self::OpenAiCompat => !is_loopback_endpoint(endpoint),
        }
    }

    /// 凭据管理器中用于隔离条目的稳定端点指纹。
    pub fn credential_endpoint(self, user_endpoint: &str) -> String {
        match self {
            Self::DeepL => "https://api.deepl.com".to_string(),
            Self::Google => "https://translation.googleapis.com".to_string(),
            Self::Microsoft => "https://api.cognitive.microsofttranslator.com".to_string(),
            Self::LibreTranslate => normalize_endpoint(user_endpoint),
            Self::OpenAiCompat => normalize_openai_base(user_endpoint),
        }
    }
}

/// 翻译入口所在的界面端。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Reader,
    Composer,
}

/// 决策为「不发请求」的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockReason {
    EngineOff,
    EngineNotWired,
    SurfaceDisabled,
    NoText,
    NoEndpoint,
    MissingModel,
    MissingApiKey,
    EncryptedMessage,
}

impl BlockReason {
    pub fn message(self) -> String {
        match self {
            Self::EngineOff => "翻译引擎未启用，请先在偏好设置的「翻译」页选择服务".into(),
            Self::EngineNotWired => "所选翻译引擎尚未识别，请在偏好设置中重新选择".into(),
            Self::SurfaceDisabled => "该端的一键翻译入口已在偏好设置中关闭".into(),
            Self::NoText => "没有可翻译的正文".into(),
            Self::NoEndpoint => "请先在偏好设置的「翻译」页填写合法的 http(s) 服务地址".into(),
            Self::MissingModel => "请先在偏好设置的「翻译」页填写或获取模型名称".into(),
            Self::MissingApiKey => "请先在偏好设置的「翻译」页保存 API Key".into(),
            Self::EncryptedMessage => {
                "当前邮件受 OpenPGP 加密保护，为防止明文泄露，不会发送给第三方翻译服务".into()
            }
        }
    }
}

/// 翻译偏好快照（由 [`AppPreferences`] 构造，便于纯函数决策与单测）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranslateConfig {
    pub engine: String,
    pub api_url: String,
    pub region: String,
    pub openai_preset: String,
    pub model: String,
    pub prompt: String,
    pub profile_name: String,
    pub credential_endpoint_override: Option<String>,
    pub target_language: String,
    pub offer_reader: bool,
    pub offer_composer: bool,
}

impl TranslateConfig {
    pub fn from_prefs(prefs: &AppPreferences) -> Self {
        let engine_kind = EngineKind::from_config(&prefs.translation_engine);
        let mut api_url = prefs.translation_api_url.clone();
        let mut model = prefs.translation_model.clone();
        let mut prompt = prefs.translation_prompt.clone();
        let mut profile_name = String::new();
        let mut credential_endpoint_override = None;

        match engine_kind {
            Some(EngineKind::OpenAiCompat) => {
                if let Some(ep) = custom_preset_id(&prefs.translation_openai_preset)
                    .and_then(|id| find_custom_endpoint(&prefs.translation_custom_endpoints, id))
                {
                    api_url = ep.api_url.clone();
                    model = ep.model.clone();
                    prompt = ep.prompt.clone();
                    profile_name = ep.name.clone();
                    credential_endpoint_override = Some(custom_credential_endpoint(ep.id));
                } else if let Some(preset) = find_openai_preset(&prefs.translation_openai_preset) {
                    if preset.id != "custom" {
                        profile_name = preset.label.to_string();
                    }
                }
            }
            Some(EngineKind::LibreTranslate) if !prefs.translation_libre_url.trim().is_empty() => {
                api_url = prefs.translation_libre_url.clone();
            }
            _ => {}
        }

        Self {
            engine: prefs.translation_engine.clone(),
            api_url,
            region: prefs.translation_region.clone(),
            openai_preset: prefs.translation_openai_preset.clone(),
            model,
            prompt,
            profile_name,
            credential_endpoint_override,
            target_language: prefs.translation_target_language.clone(),
            offer_reader: prefs.translation_offer_reader,
            offer_composer: prefs.translation_offer_composer,
        }
    }

    /// 结合预设默认值的有效服务地址。
    pub fn effective_endpoint(&self, engine: EngineKind) -> String {
        match engine {
            EngineKind::OpenAiCompat => {
                let raw = normalize_openai_base(&self.api_url);
                if !raw.is_empty() {
                    raw
                } else {
                    find_openai_preset(&self.openai_preset)
                        .map(|p| normalize_openai_base(p.base_url))
                        .unwrap_or_default()
                }
            }
            EngineKind::LibreTranslate => normalize_endpoint(&self.api_url),
            EngineKind::DeepL | EngineKind::Google | EngineKind::Microsoft => {
                engine.credential_endpoint("")
            }
        }
    }

    /// 结合预设默认值的有效模型名。
    pub fn effective_model(&self, engine: EngineKind) -> String {
        if engine != EngineKind::OpenAiCompat {
            return String::new();
        }
        let m = self.model.trim();
        if !m.is_empty() {
            return m.to_string();
        }
        find_openai_preset(&self.openai_preset)
            .map(|p| p.default_model.to_string())
            .unwrap_or_default()
    }
}

/// 一旦放行就完整可执行的翻译计划。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslatePlan {
    pub engine: EngineKind,
    pub endpoint: String,
    pub credential_endpoint: String,
    pub region: String,
    pub model: String,
    pub prompt: String,
    pub profile_name: String,
    pub target: String,
}

impl TranslatePlan {
    /// 供卡片/横幅展示的引擎简名（OpenAI 兼容时优先展示接口名称与模型名）。
    pub fn display_engine(&self) -> String {
        if self.engine == EngineKind::OpenAiCompat {
            let base_name = if !self.profile_name.trim().is_empty() {
                self.profile_name.trim()
            } else {
                self.engine.label()
            };
            if !self.model.is_empty() {
                format!("{base_name} ({})", self.model)
            } else {
                base_name.to_string()
            }
        } else {
            self.engine.label().to_string()
        }
    }
}

/// [`decide_config`] 的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Blocked(BlockReason),
    Plan(TranslatePlan),
}

/// 开关、配置齐备性与加密安全策略校验（纯函数）。
///
/// - `manual == true`（例如用户主动从菜单/按钮点翻译）不受 `offer_reader` 自动提示开关限制，
///   但仍校验引擎启用、加密拦截、正文与配置齐备性；
/// - `has_api_key`: 传 `Some(true/false)` 时按已知密钥状态拦截缺密钥情形，`None` 时交由后台凭据管理器加载后校验。
#[allow(clippy::too_many_arguments)]
pub fn decide_config(
    cfg: &TranslateConfig,
    surface: Surface,
    manual: bool,
    target_override: Option<&str>,
    encrypted: bool,
    has_api_key: Option<bool>,
    text_present: bool,
) -> Decision {
    if encrypted {
        return Decision::Blocked(BlockReason::EncryptedMessage);
    }
    let Some(engine) = EngineKind::from_config(&cfg.engine) else {
        return Decision::Blocked(
            if cfg.engine.trim() == "off" || cfg.engine.trim().is_empty() {
                BlockReason::EngineOff
            } else {
                BlockReason::EngineNotWired
            },
        );
    };
    if !manual {
        let surface_on = match surface {
            Surface::Reader => cfg.offer_reader,
            Surface::Composer => cfg.offer_composer,
        };
        if !surface_on {
            return Decision::Blocked(BlockReason::SurfaceDisabled);
        }
    }
    if !text_present {
        return Decision::Blocked(BlockReason::NoText);
    }
    let endpoint = cfg.effective_endpoint(engine);
    if engine.uses_custom_endpoint() && (endpoint.is_empty() || !is_valid_http_endpoint(&endpoint))
    {
        return Decision::Blocked(BlockReason::NoEndpoint);
    }
    let model = cfg.effective_model(engine);
    if engine == EngineKind::OpenAiCompat && model.is_empty() {
        return Decision::Blocked(BlockReason::MissingModel);
    }
    if has_api_key == Some(false) && engine.requires_api_key(&endpoint) {
        return Decision::Blocked(BlockReason::MissingApiKey);
    }
    let target = target_override
        .map(resolve_target)
        .unwrap_or_else(|| resolve_target(&cfg.target_language));
    let credential_endpoint = cfg
        .credential_endpoint_override
        .clone()
        .unwrap_or_else(|| engine.credential_endpoint(&endpoint));
    Decision::Plan(TranslatePlan {
        engine,
        endpoint,
        credential_endpoint,
        region: cfg.region.trim().to_string(),
        model,
        prompt: cfg.prompt.clone(),
        profile_name: cfg.profile_name.trim().to_string(),
        target,
    })
}

/// 翻译完成的单封邮件结果（支持 HTML 原位替换 + 纯文本降级 + 译后主题）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslatedMessage {
    pub html: Option<String>,
    pub plain_text: String,
    pub subject: Option<String>,
    pub detected_source: Option<String>,
    pub engine: EngineKind,
    pub engine_display: String,
    pub target: String,
}

/// 过期结果判定（纯函数）。
pub fn translation_result_is_stale(job_generation: u64, current_generation: u64) -> bool {
    job_generation != current_generation
}

/// 取语言代码的语种基码（`pt-BR` → `pt`，`zh-Hans` → `zh`）。
pub fn base(code: &str) -> &str {
    code.split('-').next().unwrap_or(code)
}

/// 把设置值或系统语言归一化为本模块标准语言码；`"system"` / 空默认映射到 `"zh-Hans"`。
pub fn resolve_target(config_value: &str) -> String {
    let raw = config_value.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("system") {
        return "zh-Hans".to_string();
    }
    let norm = raw.replace('_', "-");
    let lower = norm.to_ascii_lowercase();
    match lower.as_str() {
        "zh" | "zh-cn" | "zh-sg" | "zh-hans" => "zh-Hans".to_string(),
        "zh-tw" | "zh-hk" | "zh-mo" | "zh-hant" => "zh-Hant".to_string(),
        "pt-br" | "pt" => "pt-BR".to_string(),
        "pt-pt" => "pt-PT".to_string(),
        "no" | "nn" => "nb".to_string(),
        "iw" => "he".to_string(),
        "in" => "id".to_string(),
        _ => norm,
    }
}

/// 界面展示的语言名。
pub fn target_label(code: &str) -> String {
    let norm = resolve_target(code);
    LANGUAGES
        .iter()
        .find(|(c, _)| *c == norm)
        .map(|(_, name)| (*name).to_string())
        .unwrap_or_else(|| match norm.as_str() {
            "ca" => "Català".into(),
            "da" => "Dansk".into(),
            "el" => "Ελληνικά".into(),
            "fi" => "Suomi".into(),
            "he" => "עברית".into(),
            "hi" => "हिन्दी".into(),
            "hu" => "Magyar".into(),
            "nb" => "Norsk bokmål".into(),
            "ro" => "Română".into(),
            "sv" => "Svenska".into(),
            _ => norm,
        })
}

/// 对应各翻译引擎的目标语言代码拼写。
pub fn service_code(engine: EngineKind, code: &str) -> String {
    let norm = resolve_target(code);
    match (engine, norm.as_str()) {
        (EngineKind::DeepL, "en") => "EN-US".into(),
        (EngineKind::DeepL, other) => other.to_uppercase(),
        (EngineKind::Google, "zh-Hans") => "zh-CN".into(),
        (EngineKind::Google, "zh-Hant") => "zh-TW".into(),
        (EngineKind::Google, "pt-BR" | "pt-PT") => "pt".into(),
        (EngineKind::Google, "nb") => "no".into(),
        (EngineKind::Google, "he") => "iw".into(),
        (EngineKind::Microsoft, "pt-BR") => "pt".into(),
        (EngineKind::Microsoft, "pt-PT") => "pt-pt".into(),
        // 修复：LibreTranslate / Argos 使用 `zh`（简体）而非 `zh-CN`。
        (EngineKind::LibreTranslate, "zh-Hans") => "zh".into(),
        (EngineKind::LibreTranslate, "zh-Hant") => "zt".into(),
        (EngineKind::LibreTranslate, "pt-BR" | "pt-PT") => "pt".into(),
        (_, other) => other.to_string(),
    }
}

/// 将各引擎返回的检测源语种码映射回本模块语言码。
pub fn from_service_code(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "zh-tw" | "zh-hant" | "zh-hk" | "zt" => "zh-Hant".into(),
        l if l.starts_with("zh") => "zh-Hans".into(),
        "pt-pt" => "pt-PT".into(),
        "pt" | "pt-br" => "pt-BR".into(),
        "no" => "nb".into(),
        "iw" => "he".into(),
        _ => base(&lower).to_string(),
    }
}

/// 进程内会话译文缓存（按消息唯一键 + 引擎/端点/模型/提示词哈希 + 目标语言区分）。
static DONE: Mutex<Option<HashMap<String, TranslatedMessage>>> = Mutex::new(None);

fn prompt_fingerprint(prompt: &str) -> String {
    let digest = Sha256::digest(prompt.trim().as_bytes());
    digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

pub fn build_cache_key(plan: &TranslatePlan, scope: &str) -> String {
    format!(
        "{scope}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
        plan.engine.config_key(),
        plan.endpoint,
        plan.region,
        plan.model,
        prompt_fingerprint(&plan.prompt),
        plan.target
    )
}

pub fn cached_message(cache_key: &str) -> Option<TranslatedMessage> {
    DONE.lock().ok()?.as_ref()?.get(cache_key).cloned()
}

fn store_cached_message(cache_key: String, msg: TranslatedMessage) {
    if let Ok(mut g) = DONE.lock() {
        let map = g.get_or_insert_with(HashMap::new);
        if map.len() > 200 {
            map.clear();
        }
        map.insert(cache_key, msg);
    }
}

fn load_api_key_for_plan(plan: &TranslatePlan) -> Result<Option<String>, String> {
    let key =
        secrets::load_translation_api_key(plan.engine.config_key(), &plan.credential_endpoint)
            .map_err(|e| format!("读取翻译 API Key 失败：{e}"))?;
    if plan.engine.requires_api_key(&plan.endpoint)
        && key.as_deref().map(str::trim).unwrap_or("").is_empty()
    {
        return Err(BlockReason::MissingApiKey.message());
    }
    Ok(key)
}

fn run_pieces(
    plan: &TranslatePlan,
    api_key: Option<&str>,
    pieces: &[String],
    is_html: bool,
) -> Result<(Vec<String>, Option<String>), String> {
    let total: usize = pieces.iter().map(String::len).sum();
    if total == 0 {
        return Err(BlockReason::NoText.message());
    }
    if total > LIMIT {
        return Err(format!(
            "正文过长（超过 {LIMIT} 字符上限），为避免耗尽额度已取消发送翻译"
        ));
    }
    let mut out = Vec::with_capacity(pieces.len());
    let mut detected = None;
    for batch in engines::batches(pieces, plan.engine) {
        let (texts, from) =
            engines::translate_batch(plan, api_key, &batch, is_html).map_err(|f| f.message())?;
        if texts.len() != batch.len() {
            return Err("翻译服务返回的片段数量与发送数量不一致".into());
        }
        if detected.is_none() {
            detected = from.map(|d| from_service_code(&d));
        }
        out.extend(texts);
    }
    Ok((out, detected))
}

fn split_plain_chunks(text: &str) -> Vec<String> {
    let paras: Vec<String> = text
        .split("\n\n")
        .map(|p| p.trim_matches('\n').to_string())
        .filter(|p| !p.trim().is_empty())
        .collect();
    let units = if paras.is_empty() && !text.trim().is_empty() {
        vec![text.trim().to_string()]
    } else {
        paras
    };
    engines::chunk_blocks(&units, "\n\n", CHUNK)
}

/// 翻译整封邮件（优先基于 `body_html` 原位保留排版翻译；无可用 HTML 文本时退回纯文本分段）。
/// 主题随正文一并翻译，并写入会话缓存。
pub fn translate_message_in_place(
    plan: &TranslatePlan,
    body_html: Option<&str>,
    body_text: &str,
    subject: &str,
    cache_scope: Option<&str>,
) -> Result<TranslatedMessage, String> {
    let cache_key = cache_scope.map(|scope| build_cache_key(plan, scope));
    if let Some(ref key) = cache_key {
        if let Some(hit) = cached_message(key) {
            return Ok(hit);
        }
    }
    let api_key = load_api_key_for_plan(plan)?;
    let subject_trimmed = subject.trim();

    let mut html_doc = body_html
        .filter(|h| !h.trim().is_empty())
        .map(in_place::InPlace::parse)
        .filter(|doc| !doc.pieces.is_empty());

    let result = if let Some(ref mut doc) = html_doc {
        let mut pieces = doc.pieces.clone();
        if !subject_trimmed.is_empty() {
            pieces.push(format!("<p>{}</p>", escape_html_text(subject_trimmed)));
        }
        let (mut translated_pieces, detected_source) =
            run_pieces(plan, api_key.as_deref(), &pieces, true)?;
        let translated_subject = if subject_trimmed.is_empty() {
            None
        } else {
            translated_pieces
                .pop()
                .map(|s| {
                    html_to_readable_text(&s)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|s| !s.is_empty())
        };
        let filled_html = doc.fill(&translated_pieces);
        let plain_text = html_to_readable_text(&filled_html);
        TranslatedMessage {
            html: Some(filled_html),
            plain_text,
            subject: translated_subject,
            detected_source,
            engine: plan.engine,
            engine_display: plan.display_engine(),
            target: plan.target.clone(),
        }
    } else {
        let mut pieces = split_plain_chunks(body_text);
        if pieces.is_empty() {
            return Err(BlockReason::NoText.message());
        }
        if !subject_trimmed.is_empty() {
            pieces.push(subject_trimmed.to_string());
        }
        let (mut translated_pieces, detected_source) =
            run_pieces(plan, api_key.as_deref(), &pieces, false)?;
        let translated_subject = if subject_trimmed.is_empty() {
            None
        } else {
            translated_pieces
                .pop()
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty())
        };
        let plain_text = translated_pieces.join("\n\n");
        TranslatedMessage {
            html: None,
            plain_text,
            subject: translated_subject,
            detected_source,
            engine: plan.engine,
            engine_display: plan.display_engine(),
            target: plan.target.clone(),
        }
    };

    if let Some(key) = cache_key {
        store_cached_message(key, result.clone());
    }
    Ok(result)
}

/// 翻译写信正文（可选同步翻译新邮件主题），不写缓存。
pub fn translate_compose_parts(
    plan: &TranslatePlan,
    body_main: &str,
    subject: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let api_key = load_api_key_for_plan(plan)?;
    let mut pieces = split_plain_chunks(body_main);
    if pieces.is_empty() {
        return Err(BlockReason::NoText.message());
    }
    let subj = subject.map(str::trim).filter(|s| !s.is_empty());
    if let Some(s) = subj {
        pieces.push(s.to_string());
    }
    let (mut translated, _) = run_pieces(plan, api_key.as_deref(), &pieces, false)?;
    let translated_subject = if subj.is_some() {
        translated
            .pop()
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    Ok((translated.join("\n\n"), translated_subject))
}

/// 简单纯文本翻译兼容入口。
pub fn run_translation(plan: &TranslatePlan, text: &str) -> Result<String, String> {
    let (body, _) = translate_compose_parts(plan, text, None)?;
    Ok(body)
}

/// 设置页「测试服务」真实连通性测试：自动选取与目标语种不同的短句送译，返回 `(原文, 译文)`。
pub fn test_connection(
    plan: &TranslatePlan,
    api_key_override: Option<&str>,
) -> Result<(String, String), String> {
    let api_key = match api_key_override.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => Some(k.to_string()),
        None => load_api_key_for_plan(plan)?,
    };
    let sample = if base(&plan.target) == "en" {
        TEST_SENTENCE_ZH
    } else {
        TEST_SENTENCE
    };
    let (mut out, _) =
        engines::translate_batch(plan, api_key.as_deref(), &[sample.to_string()], false)
            .map_err(|f| f.message())?;
    let translated = out.pop().unwrap_or_default();
    if translated.trim().is_empty() {
        return Err("翻译服务返回了空译文".into());
    }
    Ok((sample.to_string(), translated))
}

/// 拆出标准 `-- ` 签名分隔行之后的签名块；写信译文应用时保持签名原样。
pub fn split_signature(body: &str) -> (String, Option<String>) {
    let lines: Vec<&str> = body.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        if line.trim_end() == "--" {
            let main = lines[..idx].join("\n").trim_end_matches('\n').to_string();
            let signature = lines[idx..].join("\n");
            return (main, Some(signature));
        }
    }
    (body.to_string(), None)
}

/// 把签名块接回译文末尾（无签名时原样返回）。
pub fn reattach_signature(translated: &str, signature: Option<&str>) -> String {
    let mut out = translated.trim_end().to_string();
    if let Some(sig) = signature.map(str::trim_start) {
        if !sig.is_empty() {
            out.push('\n');
            out.push_str(sig);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_config_parses_all_five_engines_and_legacy_local_llm() {
        assert_eq!(
            EngineKind::from_config("openai_compat"),
            Some(EngineKind::OpenAiCompat)
        );
        assert_eq!(
            EngineKind::from_config("local_llm"),
            Some(EngineKind::OpenAiCompat)
        );
        assert_eq!(EngineKind::from_config("deepl"), Some(EngineKind::DeepL));
        assert_eq!(EngineKind::from_config("google"), Some(EngineKind::Google));
        assert_eq!(
            EngineKind::from_config("microsoft"),
            Some(EngineKind::Microsoft)
        );
        assert_eq!(
            EngineKind::from_config("libretranslate"),
            Some(EngineKind::LibreTranslate)
        );
        assert_eq!(EngineKind::from_config("off"), None);
    }

    #[test]
    fn decision_enforces_encryption_endpoint_model_and_key_rules() {
        let mut cfg = TranslateConfig {
            engine: "openai_compat".into(),
            api_url: "https://api.deepseek.com".into(),
            model: "deepseek-chat".into(),
            target_language: "system".into(),
            offer_reader: true,
            offer_composer: false,
            ..Default::default()
        };

        // 加密邮件始终拦截，即便 manual == true。
        assert_eq!(
            decide_config(&cfg, Surface::Reader, true, None, true, Some(true), true),
            Decision::Blocked(BlockReason::EncryptedMessage)
        );

        // 开关关闭时自动入口拦截，但手动触发放行。
        assert_eq!(
            decide_config(
                &cfg,
                Surface::Composer,
                false,
                None,
                false,
                Some(true),
                true
            ),
            Decision::Blocked(BlockReason::SurfaceDisabled)
        );
        assert!(matches!(
            decide_config(
                &cfg,
                Surface::Composer,
                true,
                Some("en"),
                false,
                Some(true),
                true
            ),
            Decision::Plan(ref p) if p.target == "en"
        ));

        // 公网 OpenAI 兼容地址缺密钥拦截，本地回环免密钥放行。
        assert_eq!(
            decide_config(&cfg, Surface::Reader, true, None, false, Some(false), true),
            Decision::Blocked(BlockReason::MissingApiKey)
        );
        cfg.api_url = "http://127.0.0.1:11434/v1".into();
        assert!(matches!(
            decide_config(&cfg, Surface::Reader, true, None, false, Some(false), true),
            Decision::Plan(_)
        ));

        // 缺模型名拦截。
        cfg.model.clear();
        cfg.openai_preset = "custom".into();
        assert_eq!(
            decide_config(&cfg, Surface::Reader, true, None, false, Some(false), true),
            Decision::Blocked(BlockReason::MissingModel)
        );
    }

    #[test]
    fn service_codes_map_chinese_and_portuguese_accurately() {
        assert_eq!(service_code(EngineKind::LibreTranslate, "system"), "zh");
        assert_eq!(service_code(EngineKind::LibreTranslate, "zh-CN"), "zh");
        assert_eq!(service_code(EngineKind::LibreTranslate, "zh-Hant"), "zt");
        assert_eq!(service_code(EngineKind::LibreTranslate, "pt-BR"), "pt");
        assert_eq!(service_code(EngineKind::DeepL, "en"), "EN-US");
        assert_eq!(service_code(EngineKind::DeepL, "zh-Hans"), "ZH-HANS");
        assert_eq!(service_code(EngineKind::Google, "zh-Hans"), "zh-CN");
        assert_eq!(service_code(EngineKind::Google, "pt-PT"), "pt");
        assert_eq!(service_code(EngineKind::Google, "he"), "iw");
        assert_eq!(service_code(EngineKind::Microsoft, "pt-PT"), "pt-pt");
        assert_eq!(service_code(EngineKind::Microsoft, "zh-Hans"), "zh-Hans");
    }

    #[test]
    fn signature_split_and_reattach_keep_signature_intact() {
        let with_sig = "你好。\n\n--\n张三\n研发部";
        let (main, sig) = split_signature(with_sig);
        assert_eq!(main, "你好。");
        assert_eq!(sig.as_deref(), Some("--\n张三\n研发部"));
        assert_eq!(
            reattach_signature("Hello.", sig.as_deref()),
            "Hello.\n--\n张三\n研发部"
        );
    }

    #[test]
    fn cache_key_varies_by_model_and_prompt() {
        let base_plan = TranslatePlan {
            engine: EngineKind::OpenAiCompat,
            endpoint: "https://api.deepseek.com".into(),
            credential_endpoint: "https://api.deepseek.com".into(),
            region: String::new(),
            model: "deepseek-chat".into(),
            prompt: "prompt-a".into(),
            profile_name: String::new(),
            target: "zh-Hans".into(),
        };
        let mut other_prompt = base_plan.clone();
        other_prompt.prompt = "prompt-b".into();
        let mut other_model = base_plan.clone();
        other_model.model = "deepseek-reasoner".into();

        assert_ne!(
            build_cache_key(&base_plan, "1:10"),
            build_cache_key(&other_prompt, "1:10")
        );
        assert_ne!(
            build_cache_key(&base_plan, "1:10"),
            build_cache_key(&other_model, "1:10")
        );
    }

    #[test]
    fn custom_named_endpoints_resolve_independently_and_isolate_credentials() {
        let mut prefs = AppPreferences {
            translation_engine: "openai_compat".into(),
            translation_openai_preset: format_custom_preset_id(2),
            translation_custom_endpoints: vec![
                CustomTranslationEndpoint {
                    id: 1,
                    name: "公司网关".into(),
                    api_url: "https://llm.example.com/v1".into(),
                    model: "qwen-plus".into(),
                    prompt: "Prompt A".into(),
                },
                CustomTranslationEndpoint {
                    id: 2,
                    name: "个人代理".into(),
                    api_url: "https://llm.example.com/v1".into(),
                    model: "gpt-4o-mini".into(),
                    prompt: "Prompt B".into(),
                },
            ],
            ..Default::default()
        };

        let cfg2 = TranslateConfig::from_prefs(&prefs);
        let Decision::Plan(plan2) =
            decide_config(&cfg2, Surface::Reader, true, None, false, Some(true), true)
        else {
            panic!("expected Plan for custom endpoint 2");
        };
        assert_eq!(plan2.endpoint, "https://llm.example.com/v1");
        assert_eq!(plan2.model, "gpt-4o-mini");
        assert_eq!(plan2.prompt, "Prompt B");
        assert_eq!(plan2.profile_name, "个人代理");
        assert_eq!(plan2.credential_endpoint, "custom-endpoint:2");
        assert_eq!(plan2.display_engine(), "个人代理 (gpt-4o-mini)");

        prefs.translation_openai_preset = format_custom_preset_id(1);
        let cfg1 = TranslateConfig::from_prefs(&prefs);
        let Decision::Plan(plan1) =
            decide_config(&cfg1, Surface::Reader, true, None, false, Some(true), true)
        else {
            panic!("expected Plan for custom endpoint 1");
        };
        assert_eq!(plan1.profile_name, "公司网关");
        assert_eq!(plan1.credential_endpoint, "custom-endpoint:1");
        assert_ne!(plan1.credential_endpoint, plan2.credential_endpoint);
    }

    #[test]
    fn libretranslate_uses_dedicated_url_with_legacy_fallback() {
        let mut prefs = AppPreferences {
            translation_engine: "libretranslate".into(),
            translation_api_url: "http://127.0.0.1:5000".into(),
            translation_libre_url: String::new(),
            ..Default::default()
        };
        let legacy_cfg = TranslateConfig::from_prefs(&prefs);
        assert_eq!(
            legacy_cfg.effective_endpoint(EngineKind::LibreTranslate),
            "http://127.0.0.1:5000"
        );

        prefs.translation_libre_url = "https://lt.example.com/".into();
        let dedicated_cfg = TranslateConfig::from_prefs(&prefs);
        assert_eq!(
            dedicated_cfg.effective_endpoint(EngineKind::LibreTranslate),
            "https://lt.example.com"
        );
    }
}
