//! 审计第 19 项：翻译引擎最小闭环（先接 LibreTranslate）。
//!
//! 决策（两端开关、配置齐备性）与 HTTP 细节分离：[`decide`] /
//! [`build_request_body`] / [`parse_response`] / 错误分类等纯函数均可单测，
//! 真实请求走阻塞式 `ureq`，由界面层放到后台执行器调用。
//!
//! 凭据：API Key 按「引擎 + 服务端点」存入 Windows 凭据管理器
//! （[`crate::secrets`]），不落配置文件，也不随备份导出（备份只打包
//! `preferences.toml` / `accounts.toml`）。
//!
//! 参考 Linux 原版（hylki 415fd1b `src/services/translate.rs`）：LibreTranslate
//! HTTP `POST /translate`，表单字段 `q` / `source`（支持 `auto`）/ `target` /
//! `api_key`，JSON 应答取 `translatedText`。

use std::time::Duration;

use serde_json::{json, Value};

use crate::secrets;

/// 单次翻译请求超时。
const HTTP_TIMEOUT_SECS: u64 = 30;
/// 自带密钥的引擎做连通性测试用的固定短句。
pub const TEST_SENTENCE: &str = "你好，世界。Hello world.";

/// 引擎种类：本阶段只接入 LibreTranslate，其余留位便于后续扩展。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineKind {
    LibreTranslate,
}

impl EngineKind {
    /// 按偏好里的引擎字符串解析；`"off"` 与未接入引擎返回 `None`。
    pub fn from_config(value: &str) -> Option<Self> {
        match value.trim() {
            "libretranslate" => Some(Self::LibreTranslate),
            _ => None,
        }
    }

    /// 写回偏好 / 凭据键名用的稳定标识。
    pub fn config_key(self) -> &'static str {
        match self {
            Self::LibreTranslate => "libretranslate",
        }
    }

    /// 界面展示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::LibreTranslate => "LibreTranslate",
        }
    }

    /// 该引擎是否必须有 API Key（LibreTranslate 自建部署可不带密钥）。
    pub fn requires_api_key(self) -> bool {
        match self {
            Self::LibreTranslate => false,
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
    /// 偏好里引擎是「关闭」。
    EngineOff,
    /// 选了引擎但尚未接入（DeepL / Google / 本地 LLM 等）。
    EngineNotWired,
    /// 该端入口开关关闭。
    SurfaceDisabled,
    /// 没有可翻译的正文。
    NoText,
    /// 未配置服务地址。
    NoEndpoint,
}

impl BlockReason {
    /// 中文提示（设置页与 Toast 共用）。
    pub fn message(self) -> String {
        match self {
            Self::EngineOff => {
                "翻译引擎未启用，请先在偏好设置的「翻译」页选择 LibreTranslate".into()
            }
            Self::EngineNotWired => "所选翻译引擎尚未接入，请先选择 LibreTranslate".into(),
            Self::SurfaceDisabled => "该端的一键翻译入口已在偏好设置中关闭".into(),
            Self::NoText => "没有可翻译的正文".into(),
            Self::NoEndpoint => "请先在偏好设置的「翻译」页填写并保存服务地址".into(),
        }
    }
}

/// 一旦放行就完整可执行的请求计划（不含密钥明文，密钥在后台任务里按端点读取）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslatePlan {
    pub engine: EngineKind,
    pub endpoint: String,
    pub target: String,
}

/// [`decide`] 的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Blocked(BlockReason),
    Plan(TranslatePlan),
}

/// 开关 / 配置齐备性判定（纯函数）：两端开关关闭或正文为空时绝不发请求。
///
/// `has_api_key` 供未来强制密钥的引擎使用；LibreTranslate 不强制密钥，
/// 因此当前调用方允许传「未知」。
#[allow(clippy::too_many_arguments)]
pub fn decide(
    engine_config: &str,
    endpoint: &str,
    target_config: &str,
    has_api_key: bool,
    offer_reader: bool,
    offer_composer: bool,
    surface: Surface,
    text: &str,
) -> Decision {
    let Some(engine) = EngineKind::from_config(engine_config) else {
        return Decision::Blocked(if engine_config.trim() == "off" {
            BlockReason::EngineOff
        } else {
            BlockReason::EngineNotWired
        });
    };
    let surface_on = match surface {
        Surface::Reader => offer_reader,
        Surface::Composer => offer_composer,
    };
    if !surface_on {
        return Decision::Blocked(BlockReason::SurfaceDisabled);
    }
    if text.trim().is_empty() {
        return Decision::Blocked(BlockReason::NoText);
    }
    let endpoint = normalize_endpoint(endpoint);
    if endpoint.is_empty() || !is_valid_http_endpoint(&endpoint) {
        return Decision::Blocked(BlockReason::NoEndpoint);
    }
    let _ = has_api_key;
    Decision::Plan(TranslatePlan {
        engine,
        endpoint,
        target: resolve_target(target_config),
    })
}

/// 过期结果判定（纯函数）：请求发起后界面代际已推进则必须丢弃结果。
pub fn translation_result_is_stale(job_generation: u64, current_generation: u64) -> bool {
    job_generation != current_generation
}

/// 规范化服务地址：去首尾空白与结尾斜杠；用户粘贴完整 `/translate` 地址时裁回站点根。
pub fn normalize_endpoint(url: &str) -> String {
    let mut base = url.trim().trim_end_matches('/').to_string();
    if base.to_ascii_lowercase().ends_with("/translate") {
        base.truncate(base.len() - "/translate".len());
    }
    base.trim_end_matches('/').to_string()
}

/// 校验翻译服务端点是否为合法的 `http://` 或 `https://` URL。
pub fn is_valid_http_endpoint(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
}

/// 校验传输 API Key 时不得经非本地回环的明文 `http://` 发送。
pub fn ensure_secure_api_key_transport(url: &str, api_key: Option<&str>) -> Result<(), String> {
    let has_key = api_key.map(str::trim).is_some_and(|k| !k.is_empty());
    if !has_key {
        return Ok(());
    }
    let parsed = url::Url::parse(url.trim()).map_err(|_| "翻译服务地址无效".to_string())?;
    if parsed.scheme().eq_ignore_ascii_case("http") {
        let host = parsed.host_str().unwrap_or_default();
        if !crate::proxy::is_loopback_host(host) {
            return Err("非本地回环主机禁止通过明文 HTTP 传输 API Key，请改用 HTTPS".to_string());
        }
    }
    Ok(())
}

/// `"system"` / 空 → 简体中文（应用界面默认语言）；其余语言代码原样交回。
pub fn resolve_target(config_value: &str) -> String {
    let value = config_value.trim();
    if value.is_empty() || value == "system" {
        "zh-CN".to_string()
    } else {
        value.to_string()
    }
}

/// 目标语言的中文显示名（标注卡片用；未知代码原样显示）。
pub fn target_label(target: &str) -> String {
    match target {
        "zh-CN" => "简体中文".to_string(),
        "en" => "English".to_string(),
        "ja" => "日本語".to_string(),
        "ko" => "한국어".to_string(),
        "fr" => "Français".to_string(),
        "de" => "Deutsch".to_string(),
        "es" => "Español".to_string(),
        other => other.to_string(),
    }
}

/// LibreTranslate `/translate` 端点完整地址。
pub fn libretranslate_url(base: &str) -> String {
    format!("{}/translate", normalize_endpoint(base))
}

/// 构造 LibreTranslate 请求体：`q` / `source`（`auto` 自动检测）/ `target` /
/// 可选 `api_key`；自建无密钥部署不发送空密钥字段。
pub fn build_request_body(text: &str, source: &str, target: &str, api_key: Option<&str>) -> Value {
    let mut body = json!({
        "q": text,
        "source": source,
        "target": target,
        "format": "text",
    });
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        body["api_key"] = json!(key);
    }
    body
}

/// 解析 LibreTranslate 应答：取 `translatedText`；缺失或为空按错误处理。
pub fn parse_response(body: &str) -> Result<String, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|e| format!("无法解析翻译服务应答：{e}"))?;
    let text = value
        .get("translatedText")
        .and_then(Value::as_str)
        .unwrap_or("");
    if text.is_empty() {
        return Err("翻译服务应答中没有译文（translatedText 为空）".into());
    }
    Ok(text.to_string())
}

/// 翻译失败分类：无密钥 / 错密钥 / 超时 / 服务异常 / 应答格式等各有独立原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranslateFailure {
    /// 服务端拒绝了密钥（401 / 403）。
    BadApiKey,
    /// 请求被服务端拒绝（400 / 422，参数或语言代码问题）。
    BadRequest,
    /// 请求过于频繁（429）。
    RateLimited,
    /// 服务端异常（5xx 及其他状态码）。
    Server(u16),
    /// 连接 / 读取超时。
    Timeout,
    /// 其他网络错误。
    Network(String),
    /// 应答格式不符合 LibreTranslate 约定。
    BadResponse(String),
    /// 配置不完整（内部兜底，正常路径由 [`decide`] 拦截）。
    MissingConfig(&'static str),
}

impl TranslateFailure {
    /// 中文提示（Toast / 设置页反馈共用）。
    pub fn message(&self) -> String {
        match self {
            Self::BadApiKey => "翻译服务拒绝了 API Key，请检查密钥或改用无密钥的自建部署".into(),
            Self::BadRequest => "翻译服务拒绝了请求，请检查目标语言代码与服务地址".into(),
            Self::RateLimited => "翻译请求过于频繁，请稍后再试".into(),
            Self::Server(code) => format!("翻译服务异常（HTTP {code}），请稍后再试"),
            Self::Timeout => "翻译服务连接超时，请检查服务地址与网络".into(),
            Self::Network(msg) => format!("无法连接翻译服务：{msg}"),
            Self::BadResponse(msg) => msg.clone(),
            Self::MissingConfig(what) => format!("翻译配置不完整：{what}"),
        }
    }
}

/// 把 HTTP 状态码分类为 [`TranslateFailure`]（纯函数，可单测）。
pub fn classify_status(code: u16) -> TranslateFailure {
    match code {
        401 | 403 => TranslateFailure::BadApiKey,
        400 | 422 => TranslateFailure::BadRequest,
        429 => TranslateFailure::RateLimited,
        code => TranslateFailure::Server(code),
    }
}

/// 把 ureq 传输层错误文本分类（纯函数，超时识别可单测）。
pub fn classify_transport(message: &str) -> TranslateFailure {
    let lowered = message.to_ascii_lowercase();
    if lowered.contains("timed out") || lowered.contains("timeout") {
        TranslateFailure::Timeout
    } else {
        TranslateFailure::Network(message.to_string())
    }
}

/// 引擎抽象：后续接入 DeepL / Google 等时各实现一份即可，界面层不变。
pub trait TranslationEngine: Send + Sync {
    fn kind(&self) -> EngineKind;
    fn translate(
        &self,
        plan: &TranslatePlan,
        text: &str,
        api_key: Option<&str>,
    ) -> Result<String, TranslateFailure>;
}

/// LibreTranslate 引擎实现（阻塞 HTTP，调用方放到后台执行器）。
pub struct LibreTranslateEngine;

impl TranslationEngine for LibreTranslateEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::LibreTranslate
    }

    fn translate(
        &self,
        plan: &TranslatePlan,
        text: &str,
        api_key: Option<&str>,
    ) -> Result<String, TranslateFailure> {
        let url = libretranslate_url(&plan.endpoint);
        if !is_valid_http_endpoint(&url) {
            return Err(TranslateFailure::BadRequest);
        }
        if let Err(msg) = ensure_secure_api_key_transport(&url, api_key) {
            return Err(TranslateFailure::BadResponse(msg));
        }
        let body = build_request_body(text, "auto", &plan.target, api_key);
        let (builder, _) = crate::proxy::agent_builder(&url);
        let agent = builder
            .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
            .redirects(0)
            .build();
        let response = agent
            .post(&url)
            .set("Content-Type", "application/json")
            .send_json(body)
            .map_err(|err| match err {
                ureq::Error::Status(code, _) => classify_status(code),
                ureq::Error::Transport(t) => classify_transport(&t.to_string()),
            })?;
        let payload = response
            .into_string()
            .map_err(|_| TranslateFailure::BadResponse("无法读取翻译服务应答".into()))?;
        parse_response(&payload).map_err(TranslateFailure::BadResponse)
    }
}

/// 按偏好的引擎字符串取实现；未接入的引擎返回 `None`。
pub fn engine_for(config_value: &str) -> Option<Box<dyn TranslationEngine>> {
    EngineKind::from_config(config_value).map(|kind| match kind {
        EngineKind::LibreTranslate => Box::new(LibreTranslateEngine) as Box<dyn TranslationEngine>,
    })
}

/// 共享调用路径：按计划在后台执行一次翻译（密钥由凭据管理器按端点读取）。
///
/// 阅读端与写信端（含独立写信窗）都走这一个函数，避免逻辑复制。
pub fn run_translation(plan: &TranslatePlan, text: &str) -> Result<String, String> {
    let key = secrets::load_translation_api_key(plan.engine.config_key(), &plan.endpoint)
        .map_err(|e| format!("读取翻译 API Key 失败：{e}"))?;
    if plan.engine.requires_api_key() && key.as_deref().map(str::trim) == Some("") {
        return Err(TranslateFailure::MissingConfig("该引擎需要 API Key").message());
    }
    engine_for(plan.engine.config_key())
        .ok_or_else(|| TranslateFailure::MissingConfig("引擎尚未接入").message())?
        .translate(plan, text, key.as_deref())
        .map_err(|f| f.message())
}

/// 拆出标准 `-- ` 签名分隔行之后的签名块；写信译文应用时保持签名原样。
///
/// 没有分隔行时整段都是正文、签名 `None`；分隔行本身归入签名块。
pub fn split_signature(body: &str) -> (String, Option<String>) {
    let lines: Vec<&str> = body.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        if line.trim_end() == "--" {
            // 分隔行前的连续空行归入签名一侧，正文不以多余换行结尾。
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
    fn engine_config_parse_off_and_unwired() {
        assert_eq!(
            EngineKind::from_config("libretranslate"),
            Some(EngineKind::LibreTranslate)
        );
        assert_eq!(
            EngineKind::from_config(" libretranslate "),
            Some(EngineKind::LibreTranslate)
        );
        assert_eq!(EngineKind::from_config("off"), None);
        assert_eq!(EngineKind::from_config("deepl"), None);
        assert_eq!(EngineKind::from_config(""), None);
        assert!(!EngineKind::LibreTranslate.requires_api_key());
    }

    /// 两端开关关闭、引擎关闭、无正文、无服务地址时都不发请求；
    /// 只有全部齐备才产出计划。
    #[test]
    fn decision_blocks_when_switches_off_or_config_missing() {
        let base = |engine: &str, url: &str, reader: bool, composer: bool, text: &str| {
            decide(
                engine,
                url,
                "zh-CN",
                false,
                reader,
                composer,
                Surface::Reader,
                text,
            )
        };
        // 引擎关闭：任何输入都不发请求。
        assert_eq!(
            base("off", "http://127.0.0.1:5000", true, true, "hello"),
            Decision::Blocked(BlockReason::EngineOff)
        );
        // 未接入引擎。
        assert_eq!(
            base("deepl", "http://x", true, true, "hello"),
            Decision::Blocked(BlockReason::EngineNotWired)
        );
        // 该端开关关闭。
        assert_eq!(
            base("libretranslate", "http://x", false, true, "hello"),
            Decision::Blocked(BlockReason::SurfaceDisabled)
        );
        // 写信端开关关闭同样拦截。
        assert_eq!(
            decide(
                "libretranslate",
                "http://x",
                "zh-CN",
                false,
                true,
                false,
                Surface::Composer,
                "hello"
            ),
            Decision::Blocked(BlockReason::SurfaceDisabled)
        );
        // 正文为空（纯空白）不发请求。
        assert_eq!(
            base("libretranslate", "http://x", true, true, "   \n\t"),
            Decision::Blocked(BlockReason::NoText)
        );
        // 无服务地址不发请求。
        assert_eq!(
            base("libretranslate", "  ", true, true, "hello"),
            Decision::Blocked(BlockReason::NoEndpoint)
        );
        // 全部齐备：产出计划（地址规范化、目标语言解析）。
        assert_eq!(
            base(
                "libretranslate",
                "http://127.0.0.1:5000/",
                true,
                true,
                "hello"
            ),
            Decision::Plan(TranslatePlan {
                engine: EngineKind::LibreTranslate,
                endpoint: "http://127.0.0.1:5000".into(),
                target: "zh-CN".into(),
            })
        );
    }

    /// 过期结果按代际丢弃：两个开关关闭不发请求是决策层的约定，
    /// 已发出的请求结果在界面上也必须凭代际丢弃。
    #[test]
    fn stale_results_are_detected_by_generation() {
        assert!(translation_result_is_stale(3, 4));
        assert!(translation_result_is_stale(4, 3));
        assert!(!translation_result_is_stale(4, 4));
    }

    #[test]
    fn endpoint_normalization_trims_and_strips_translate_suffix() {
        assert_eq!(
            normalize_endpoint(" http://127.0.0.1:5000/ "),
            "http://127.0.0.1:5000"
        );
        assert_eq!(
            normalize_endpoint("http://lt.example.com/translate"),
            "http://lt.example.com"
        );
        assert_eq!(
            libretranslate_url("http://127.0.0.1:5000"),
            "http://127.0.0.1:5000/translate"
        );
        assert_eq!(normalize_endpoint("   "), "");
    }

    #[test]
    fn target_resolution_maps_system_to_chinese() {
        assert_eq!(resolve_target("system"), "zh-CN");
        assert_eq!(resolve_target(""), "zh-CN");
        assert_eq!(resolve_target(" ja "), "ja");
        assert_eq!(target_label("zh-CN"), "简体中文");
        assert_eq!(target_label("xx"), "xx");
    }

    /// 请求体构造：无密钥自建部署不带 api_key 字段，带密钥时带上。
    #[test]
    fn request_body_includes_q_source_target_and_optional_key() {
        let no_key = build_request_body("hi", "auto", "zh-CN", None);
        assert_eq!(no_key["q"], json!("hi"));
        assert_eq!(no_key["source"], json!("auto"));
        assert_eq!(no_key["target"], json!("zh-CN"));
        assert!(no_key.get("api_key").is_none());

        let with_key = build_request_body("hi", "auto", "en", Some(" secret "));
        assert_eq!(with_key["api_key"], json!("secret"));

        let empty_key = build_request_body("hi", "auto", "en", Some("  "));
        assert!(empty_key.get("api_key").is_none());
    }

    #[test]
    fn response_parse_accepts_translated_text_and_rejects_garbage() {
        let ok =
            r#"{"translatedText":"你好","detectedLanguage":{"confidence":1.0,"language":"en"}}"#;
        assert_eq!(parse_response(ok).unwrap(), "你好");
        assert!(parse_response(r#"{"alternatives":[]}"#).is_err());
        assert!(parse_response(r#"{"translatedText":""}"#).is_err());
        assert!(parse_response("not json").is_err());
    }

    /// 错误分类：错密钥 / 参数错 / 限流 / 服务端异常 / 超时各有独立原因。
    #[test]
    fn status_and_transport_errors_are_classified() {
        assert_eq!(classify_status(403), TranslateFailure::BadApiKey);
        assert_eq!(classify_status(401), TranslateFailure::BadApiKey);
        assert_eq!(classify_status(400), TranslateFailure::BadRequest);
        assert_eq!(classify_status(422), TranslateFailure::BadRequest);
        assert_eq!(classify_status(429), TranslateFailure::RateLimited);
        assert_eq!(classify_status(502), TranslateFailure::Server(502));
        assert_eq!(
            classify_transport("Network connect timed out"),
            TranslateFailure::Timeout
        );
        assert_eq!(
            classify_transport("Operation timed out after 30s"),
            TranslateFailure::Timeout
        );
        assert!(matches!(
            classify_transport("dns error"),
            TranslateFailure::Network(_)
        ));
        assert!(TranslateFailure::BadApiKey.message().contains("API Key"));
        assert!(TranslateFailure::Timeout.message().contains("超时"));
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
        let (no_sig_main, no_sig) = split_signature("只有正文");
        assert_eq!(no_sig_main, "只有正文");
        assert!(no_sig.is_none());
        // 行尾带空格的 `--`（用户常丢空格）也按签名分隔处理。
        let (_, loose) = split_signature("正文\n--  \n签名");
        assert_eq!(loose.as_deref(), Some("--  \n签名"));
    }

    #[test]
    fn test_sentence_is_non_empty() {
        assert!(!TEST_SENTENCE.trim().is_empty());
    }

    #[test]
    fn endpoint_validation_only_allows_http_and_https() {
        assert!(is_valid_http_endpoint("http://127.0.0.1:5000"));
        assert!(is_valid_http_endpoint("https://lt.example.com/translate"));
        assert!(!is_valid_http_endpoint("file:///etc/passwd"));
        assert!(!is_valid_http_endpoint("javascript:alert(1)"));
        assert!(!is_valid_http_endpoint("ftp://example.com"));
        assert!(!is_valid_http_endpoint("not-a-url"));
        assert_eq!(
            decide(
                "libretranslate",
                "file:///etc/passwd",
                "zh-CN",
                false,
                true,
                true,
                Surface::Reader,
                "hello",
            ),
            Decision::Blocked(BlockReason::NoEndpoint)
        );
    }

    #[test]
    fn rejects_plaintext_http_api_key_for_non_loopback_hosts() {
        assert!(
            ensure_secure_api_key_transport("https://lt.example.com/translate", Some("k")).is_ok()
        );
        assert!(
            ensure_secure_api_key_transport("http://127.0.0.1:5000/translate", Some("k")).is_ok()
        );
        assert!(
            ensure_secure_api_key_transport("http://localhost:5000/translate", Some("k")).is_ok()
        );
        assert!(ensure_secure_api_key_transport("http://[::1]:5000/translate", Some("k")).is_ok());
        assert!(ensure_secure_api_key_transport("http://lt.example.com/translate", None).is_ok());
        assert!(
            ensure_secure_api_key_transport("http://lt.example.com/translate", Some("  ")).is_ok()
        );
        assert!(ensure_secure_api_key_transport(
            "http://lt.example.com/translate",
            Some("secret-key")
        )
        .is_err());

        let plan = TranslatePlan {
            engine: EngineKind::LibreTranslate,
            endpoint: "http://lt.example.com".into(),
            target: "zh-CN".into(),
        };
        let err = LibreTranslateEngine
            .translate(&plan, "hi", Some("secret-key"))
            .unwrap_err();
        assert!(err.message().contains("HTTPS"));
    }
}
