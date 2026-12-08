//! 翻译引擎 HTTP 协议适配、模型获取、URL/传输安全校验与批处理分块。

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{json, Value};

use super::{
    service_code, target_label, EngineKind, TranslatePlan, BATCH, DEFAULT_TRANSLATION_PROMPT,
};

/// 传统机翻请求超时（秒）。
const CLASSIC_HTTP_TIMEOUT_SECS: u64 = 45;
/// LLM 翻译请求超时（秒）：大模型首字及完整输出耗时较长，给足余量。
const LLM_HTTP_TIMEOUT_SECS: u64 = 60;
/// 模型列表获取超时（秒）。
const MODELS_HTTP_TIMEOUT_SECS: u64 = 20;

/// 翻译失败分类。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranslateFailure {
    /// 服务端拒绝了密钥（401 / 403）。
    BadApiKey,
    /// 请求参数、模型名或语言代码不被服务端接受（400 / 404 / 422）。
    BadRequest(String),
    /// 请求过于频繁（429）。
    RateLimited,
    /// 配额已耗尽（如 DeepL 456 / 402）。
    QuotaExceeded(String),
    /// 服务端异常（5xx 及其他状态码）。
    Server(u16, String),
    /// 连接 / 读取超时。
    Timeout,
    /// 其他网络错误。
    Network(String),
    /// 应答格式不符合协议约定或安全策略拒绝。
    BadResponse(String),
    /// 配置不完整。
    MissingConfig(&'static str),
}

impl TranslateFailure {
    /// 中文提示（Toast / 设置页反馈 / 阅读卡片横幅共用）。
    pub fn message(&self) -> String {
        match self {
            Self::BadApiKey => {
                "翻译服务拒绝了 API Key，请检查密钥是否有效（或改用免密钥的本地服务）".into()
            }
            Self::BadRequest(detail) if !detail.is_empty() => {
                format!("翻译服务拒绝了请求：{detail}")
            }
            Self::BadRequest(_) => "翻译服务拒绝了请求，请检查模型、目标语言或服务地址".into(),
            Self::RateLimited => "翻译请求过于频繁，请稍后再试".into(),
            Self::QuotaExceeded(detail) if !detail.is_empty() => {
                format!("翻译额度已耗尽：{detail}")
            }
            Self::QuotaExceeded(_) => "翻译额度已耗尽或账户余额不足".into(),
            Self::Server(code, detail) if !detail.is_empty() => {
                format!("翻译服务异常（HTTP {code}）：{detail}")
            }
            Self::Server(code, _) => format!("翻译服务异常（HTTP {code}），请稍后再试"),
            Self::Timeout => "翻译服务连接超时，请检查服务地址与网络".into(),
            Self::Network(msg) => format!("无法连接翻译服务：{msg}"),
            Self::BadResponse(msg) => msg.clone(),
            Self::MissingConfig(what) => format!("翻译配置不完整：{what}"),
        }
    }
}

/// 规范化通用服务地址：去首尾空白与结尾斜杠；用户粘贴完整 `/translate` 地址时裁回站点根。
pub fn normalize_endpoint(url: &str) -> String {
    let mut base = url.trim().trim_end_matches('/').to_string();
    if base.to_ascii_lowercase().ends_with("/translate") {
        base.truncate(base.len() - "/translate".len());
    }
    base.trim_end_matches('/').to_string()
}

/// 规范化 OpenAI 兼容基址：去首尾斜杠并裁剪误粘贴的 `/chat/completions` 或 `/models` 后缀。
pub fn normalize_openai_base(url: &str) -> String {
    let mut base = url.trim().trim_end_matches('/').to_string();
    let lower = base.to_ascii_lowercase();
    for suffix in ["/chat/completions", "/models"] {
        if lower.ends_with(suffix) {
            base.truncate(base.len() - suffix.len());
            break;
        }
    }
    base.trim_end_matches('/').to_string()
}

/// 构造 OpenAI 兼容端点候选地址列表（基址若未含 `/vN` 版本段，404 时回退尝试 `/v1/<path>`）。
fn openai_versioned_urls(base: &str, path: &str) -> Vec<String> {
    let clean = normalize_openai_base(base);
    if clean.is_empty() {
        return Vec::new();
    }
    let last_seg = clean.rsplit('/').next().unwrap_or("");
    let has_version_seg = last_seg.starts_with('v')
        && last_seg.len() >= 2
        && last_seg[1..].chars().all(|c| c.is_ascii_digit());
    let primary = format!("{clean}/{path}");
    if has_version_seg {
        vec![primary]
    } else {
        vec![primary, format!("{clean}/v1/{path}")]
    }
}

/// 构造 OpenAI 兼容 `/chat/completions` 完整地址。
pub fn openai_chat_completions_url(base: &str) -> String {
    format!("{}/chat/completions", normalize_openai_base(base))
}

/// 构造 OpenAI 兼容 `/chat/completions` 候选地址列表（基址若未含 `/vN` 版本段，404 时回退尝试 `/v1/chat/completions`）。
pub fn openai_chat_completions_urls(base: &str) -> Vec<String> {
    openai_versioned_urls(base, "chat/completions")
}

/// 构造 OpenAI 兼容 `/models` 候选地址列表（基址若未含 `/vN` 版本段，404 时回退尝试 `/v1/models`）。
pub fn openai_models_urls(base: &str) -> Vec<String> {
    openai_versioned_urls(base, "models")
}

/// LibreTranslate `/translate` 端点完整地址。
pub fn libretranslate_url(base: &str) -> String {
    format!("{}/translate", normalize_endpoint(base))
}

/// 校验服务端点是否为合法的 `http://` 或 `https://` URL。
pub fn is_valid_http_endpoint(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
}

/// 判断端点主机名是否为本机回环地址。
pub fn is_loopback_endpoint(url: &str) -> bool {
    url::Url::parse(url.trim())
        .ok()
        .and_then(|parsed| parsed.host_str().map(crate::proxy::is_loopback_host))
        .unwrap_or(false)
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

/// 构造 `ureq::Agent`，挂载系统代理且关闭重定向。
fn build_agent(url: &str, timeout_secs: u64) -> ureq::Agent {
    let (builder, _) = crate::proxy::agent_builder(url);
    builder
        .timeout(Duration::from_secs(timeout_secs))
        .redirects(0)
        .build()
}

fn extract_error_detail(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            [
                v["error"]["message"].as_str(),
                v["message"].as_str(),
                v["error"].as_str(),
                v["detail"].as_str(),
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(str::to_string)
        })
        .unwrap_or_default()
}

/// 把 HTTP 状态码分类为 [`TranslateFailure`]（纯函数，可单测）。
pub fn classify_status(code: u16) -> TranslateFailure {
    classify_status_with_body(code, "")
}

pub(crate) fn classify_status_with_body(code: u16, body: &str) -> TranslateFailure {
    let detail = extract_error_detail(body);
    match code {
        401 | 403 => TranslateFailure::BadApiKey,
        400 | 404 | 422 => TranslateFailure::BadRequest(detail),
        402 | 456 => TranslateFailure::QuotaExceeded(detail),
        429 => {
            if detail.to_ascii_lowercase().contains("quota") {
                TranslateFailure::QuotaExceeded(detail)
            } else {
                TranslateFailure::RateLimited
            }
        }
        code => TranslateFailure::Server(code, detail),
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

fn send_json(req: ureq::Request, body: Value) -> Result<Value, TranslateFailure> {
    let resp = req.send_json(body).map_err(|err| match err {
        ureq::Error::Status(code, resp) => {
            let text = resp.into_string().unwrap_or_default();
            classify_status_with_body(code, &text)
        }
        ureq::Error::Transport(t) => classify_transport(&t.to_string()),
    })?;
    resp.into_json::<Value>()
        .map_err(|_| TranslateFailure::BadResponse("无法解析翻译服务返回的 JSON 数据".into()))
}

/// 按字符上限合并文本块（单块超限时单独保留，不强行截断）。
pub(super) fn chunk_blocks(blocks: &[String], sep: &str, max_chunk: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for b in blocks {
        match out.last_mut() {
            Some(last) if last.len() + sep.len() + b.len() <= max_chunk => {
                last.push_str(sep);
                last.push_str(b);
            }
            _ => out.push(b.clone()),
        }
    }
    out
}

/// 将分块进一步切为单次 HTTP 请求批：LibreTranslate / OpenAI 兼容一次发 1 块，其余按服务上限合批。
pub(super) fn batches(chunks: &[String], engine: EngineKind) -> Vec<Vec<String>> {
    let single_only = matches!(
        engine,
        EngineKind::LibreTranslate | EngineKind::OpenAiCompat
    );
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut size = 0usize;
    for c in chunks {
        match out.last_mut() {
            Some(last) if !single_only && size + c.len() <= BATCH && last.len() < 50 => {
                size += c.len();
                last.push(c.clone());
            }
            _ => {
                size = c.len();
                out.push(vec![c.clone()]);
            }
        }
    }
    out
}

/// 构造 OpenAI 兼容 System Prompt：替换 `{{target}}` 占位符，并追加不可绕过的格式护栏。
pub fn build_llm_system_prompt(
    user_prompt: &str,
    target_code: &str,
    html_in_place: bool,
) -> String {
    let target_name = format!("{} ({target_code})", target_label(target_code));
    let base = if user_prompt.trim().is_empty() {
        DEFAULT_TRANSLATION_PROMPT.to_string()
    } else {
        user_prompt.trim().to_string()
    };
    let mut resolved = if base.contains("{{target}}") {
        base.replace("{{target}}", &target_name)
    } else {
        format!("{base}\n目标语言：{target_name}")
    };
    resolved.push_str("\n\n[输出格式约束]");
    if html_in_place {
        resolved.push_str(
            "\n- 输入内容包含 HTML 片段及定位属性 `data-hylki-run`、`data-hylki-a`。\
             \n- 你必须严格原样保留所有 HTML 标签、层级和 `data-hylki-run` / `data-hylki-a` 属性与编号，只翻译标签内可见自然语言文本。\
             \n- 仅直接输出翻译后的 HTML 片段，禁止使用 Markdown 代码块（```）、禁止添加任何解释或前后缀。",
        );
    } else {
        resolved.push_str(
            "\n- 仅直接输出翻译后的文本，保留原有分段与换行。\
             \n- 禁止使用 Markdown 代码块（```）、禁止添加任何解释、注释、引号或前后缀。",
        );
    }
    resolved
}

/// 剥离大模型可能误加的 Markdown 代码块围栏（如 ```` ```html\n...\n``` ````）。
pub fn strip_markdown_code_fence(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with("```") {
        return trimmed.to_string();
    }
    let Some(first_nl) = trimmed.find('\n') else {
        return trimmed.to_string();
    };
    let rest = &trimmed[first_nl + 1..];
    if let Some(body) = rest.strip_suffix("```") {
        body.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

/// 构造 LibreTranslate 请求体：`q` / `source` / `target` / `format` / 可选 `api_key`。
pub fn build_request_body(
    text: &str,
    source: &str,
    target: &str,
    api_key: Option<&str>,
    is_html: bool,
) -> Value {
    let mut body = json!({
        "q": text,
        "source": source,
        "target": target,
        "format": if is_html { "html" } else { "text" },
    });
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        body["api_key"] = json!(key);
    }
    body
}

/// 解析 LibreTranslate 单次应答。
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

/// 解析 OpenAI 兼容 `/models` 应答体（支持 `{"data":[{"id":"..."}]}`、`{"models":[...]}` 与字符串数组）。
pub fn parse_openai_models_response(body: &str) -> Result<Vec<String>, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("无法解析模型列表响应：{e}"))?;
    let mut set = BTreeSet::new();
    let collect_item = |item: &Value, out: &mut BTreeSet<String>| {
        if let Some(s) = item.as_str() {
            let t = s.trim();
            if !t.is_empty() {
                out.insert(t.to_string());
            }
        } else if let Some(id) = item
            .get("id")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
        {
            let t = id.trim();
            if !t.is_empty() {
                out.insert(t.to_string());
            }
        }
    };
    if let Some(arr) = v.get("data").and_then(Value::as_array) {
        for item in arr {
            collect_item(item, &mut set);
        }
    } else if let Some(arr) = v.get("models").and_then(Value::as_array) {
        for item in arr {
            collect_item(item, &mut set);
        }
    } else if let Some(arr) = v.as_array() {
        for item in arr {
            collect_item(item, &mut set);
        }
    } else {
        return Err("模型列表格式不符合 OpenAI 约定（缺少 data 数组）".into());
    }
    Ok(set.into_iter().collect())
}

/// 从 OpenAI 兼容接口实时拉取可用模型列表（`GET /models`）。
pub fn fetch_openai_models(
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<String>, TranslateFailure> {
    let urls = openai_models_urls(base_url);
    if urls.is_empty() || !urls.iter().all(|u| is_valid_http_endpoint(u)) {
        return Err(TranslateFailure::BadRequest(
            "请先填写有效的服务地址（如 https://api.deepseek.com）".into(),
        ));
    }
    ensure_secure_api_key_transport(&urls[0], api_key).map_err(TranslateFailure::BadResponse)?;
    let agent = build_agent(&urls[0], MODELS_HTTP_TIMEOUT_SECS);
    let mut last_err = None;
    for (idx, url) in urls.iter().enumerate() {
        let mut req = agent.get(url);
        if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
            req = req.set("Authorization", &format!("Bearer {key}"));
        }
        match req.call() {
            Ok(resp) => {
                let text = resp
                    .into_string()
                    .map_err(|_| TranslateFailure::BadResponse("无法读取模型列表响应".into()))?;
                return parse_openai_models_response(&text).map_err(TranslateFailure::BadResponse);
            }
            Err(ureq::Error::Status(code, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                let err = classify_status_with_body(code, &body);
                if code == 404 && idx + 1 < urls.len() {
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
            Err(ureq::Error::Transport(t)) => {
                return Err(classify_transport(&t.to_string()));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| TranslateFailure::BadRequest("获取模型列表失败".into())))
}

pub(super) type BatchAnswer = (Vec<String>, Option<String>);

/// 执行一批片段翻译，返回与输入等长的译文列表及可选检出源语言。
pub(super) fn translate_batch(
    plan: &TranslatePlan,
    api_key: Option<&str>,
    texts: &[String],
    is_html: bool,
) -> Result<BatchAnswer, TranslateFailure> {
    let to = service_code(plan.engine, &plan.target);
    match plan.engine {
        EngineKind::DeepL => {
            let key = require_non_empty_key(api_key)?;
            translate_deepl(key, texts, &to, is_html)
        }
        EngineKind::Google => {
            let key = require_non_empty_key(api_key)?;
            translate_google(key, texts, &to, is_html)
        }
        EngineKind::Microsoft => {
            let key = require_non_empty_key(api_key)?;
            translate_microsoft(key, &plan.region, texts, &to, is_html)
        }
        EngineKind::LibreTranslate => translate_libre(&plan.endpoint, api_key, texts, &to, is_html),
        EngineKind::OpenAiCompat => {
            if !is_loopback_endpoint(&plan.endpoint) {
                require_non_empty_key(api_key)?;
            }
            if plan.model.trim().is_empty() {
                return Err(TranslateFailure::MissingConfig("请填写或选择模型名称"));
            }
            let sys = build_llm_system_prompt(&plan.prompt, &plan.target, is_html);
            translate_openai_compat(&plan.endpoint, api_key, &plan.model, &sys, texts)
        }
    }
}

fn require_non_empty_key(api_key: Option<&str>) -> Result<&str, TranslateFailure> {
    api_key
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or(TranslateFailure::MissingConfig("该翻译服务需要 API Key"))
}

fn translate_deepl(
    key: &str,
    texts: &[String],
    to: &str,
    is_html: bool,
) -> Result<BatchAnswer, TranslateFailure> {
    let host = if key.ends_with(":fx") {
        "api-free.deepl.com"
    } else {
        "api.deepl.com"
    };
    let url = format!("https://{host}/v2/translate");
    let agent = build_agent(&url, CLASSIC_HTTP_TIMEOUT_SECS);
    let mut body = json!({ "text": texts, "target_lang": to });
    if is_html {
        body["tag_handling"] = json!("html");
    }
    let req = agent
        .post(&url)
        .set("Authorization", &format!("DeepL-Auth-Key {key}"));
    let v = send_json(req, body)?;
    let list = v["translations"].as_array().cloned().unwrap_or_default();
    let detected = list
        .first()
        .and_then(|t| t["detected_source_language"].as_str())
        .map(str::to_string);
    Ok((
        list.iter()
            .map(|t| t["text"].as_str().unwrap_or_default().to_string())
            .collect(),
        detected,
    ))
}

fn translate_google(
    key: &str,
    texts: &[String],
    to: &str,
    is_html: bool,
) -> Result<BatchAnswer, TranslateFailure> {
    let url = "https://translation.googleapis.com/language/translate/v2";
    let agent = build_agent(url, CLASSIC_HTTP_TIMEOUT_SECS);
    let req = agent.post(url).query("key", key);
    let body = json!({
        "q": texts,
        "target": to,
        "format": if is_html { "html" } else { "text" },
    });
    let v = send_json(req, body)?;
    let list = v["data"]["translations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let detected = list
        .first()
        .and_then(|t| t["detectedSourceLanguage"].as_str())
        .map(str::to_string);
    Ok((
        list.iter()
            .map(|t| t["translatedText"].as_str().unwrap_or_default().to_string())
            .collect(),
        detected,
    ))
}

fn translate_microsoft(
    key: &str,
    region: &str,
    texts: &[String],
    to: &str,
    is_html: bool,
) -> Result<BatchAnswer, TranslateFailure> {
    let url = "https://api.cognitive.microsofttranslator.com/translate";
    let agent = build_agent(url, CLASSIC_HTTP_TIMEOUT_SECS);
    let mut req = agent
        .post(url)
        .query("api-version", "3.0")
        .query("to", to)
        .query("textType", if is_html { "html" } else { "plain" })
        .set("Ocp-Apim-Subscription-Key", key);
    if !region.trim().is_empty() {
        req = req.set("Ocp-Apim-Subscription-Region", region.trim());
    }
    let body: Vec<Value> = texts.iter().map(|t| json!({ "Text": t })).collect();
    let v = send_json(req, Value::Array(body))?;
    let list = v.as_array().cloned().unwrap_or_default();
    let detected = list
        .first()
        .and_then(|t| t["detectedLanguage"]["language"].as_str())
        .map(str::to_string);
    Ok((
        list.iter()
            .map(|t| {
                t["translations"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect(),
        detected,
    ))
}

fn translate_libre(
    endpoint: &str,
    api_key: Option<&str>,
    texts: &[String],
    to: &str,
    is_html: bool,
) -> Result<BatchAnswer, TranslateFailure> {
    let url = libretranslate_url(endpoint);
    if !is_valid_http_endpoint(&url) {
        return Err(TranslateFailure::BadRequest(
            "LibreTranslate 服务地址无效".into(),
        ));
    }
    ensure_secure_api_key_transport(&url, api_key).map_err(TranslateFailure::BadResponse)?;
    let agent = build_agent(&url, CLASSIC_HTTP_TIMEOUT_SECS);
    let mut out = Vec::with_capacity(texts.len());
    let mut detected = None;
    for text in texts {
        let body = build_request_body(text, "auto", to, api_key, is_html);
        let v = send_json(
            agent.post(&url).set("Content-Type", "application/json"),
            body,
        )?;
        if detected.is_none() {
            detected = v["detectedLanguage"]["language"]
                .as_str()
                .map(str::to_string);
        }
        let translated = v["translatedText"].as_str().unwrap_or_default().to_string();
        if translated.is_empty() {
            return Err(TranslateFailure::BadResponse(
                "翻译服务应答中没有译文（translatedText 为空）".into(),
            ));
        }
        out.push(translated);
    }
    Ok((out, detected))
}

fn extract_openai_choice_content(v: &Value) -> Result<String, TranslateFailure> {
    let content = &v["choices"][0]["message"]["content"];
    let raw = if let Some(s) = content.as_str() {
        s.to_string()
    } else if let Some(parts) = content.as_array() {
        parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("")
    } else {
        String::new()
    };
    let clean = strip_markdown_code_fence(&raw);
    if clean.trim().is_empty() {
        return Err(TranslateFailure::BadResponse(
            "模型未返回有效译文（choices[0].message.content 为空）".into(),
        ));
    }
    Ok(clean)
}

fn send_openai_chat_request(
    agent: &ureq::Agent,
    url: &str,
    api_key: Option<&str>,
    body: Value,
) -> Result<Value, (Option<u16>, TranslateFailure)> {
    let mut req = agent.post(url).set("Content-Type", "application/json");
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        req = req.set("Authorization", &format!("Bearer {key}"));
    }
    let resp = req.send_json(body).map_err(|err| match err {
        ureq::Error::Status(code, resp) => {
            let text = resp.into_string().unwrap_or_default();
            (Some(code), classify_status_with_body(code, &text))
        }
        ureq::Error::Transport(t) => (None, classify_transport(&t.to_string())),
    })?;
    resp.into_json::<Value>().map_err(|_| {
        (
            None,
            TranslateFailure::BadResponse("无法解析翻译服务返回的 JSON 数据".into()),
        )
    })
}

fn translate_openai_compat(
    endpoint: &str,
    api_key: Option<&str>,
    model: &str,
    system_prompt: &str,
    texts: &[String],
) -> Result<BatchAnswer, TranslateFailure> {
    let candidates = openai_chat_completions_urls(endpoint);
    if candidates.is_empty() || !candidates.iter().all(|u| is_valid_http_endpoint(u)) {
        return Err(TranslateFailure::BadRequest(
            "OpenAI 兼容服务地址无效".into(),
        ));
    }
    ensure_secure_api_key_transport(&candidates[0], api_key)
        .map_err(TranslateFailure::BadResponse)?;
    let agent = build_agent(&candidates[0], LLM_HTTP_TIMEOUT_SECS);
    let mut active_url: Option<String> = None;
    let mut out = Vec::with_capacity(texts.len());
    for text in texts {
        let body = json!({
            "model": model.trim(),
            "temperature": 0.2,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": text }
            ]
        });
        let v = if let Some(ref url) = active_url {
            send_openai_chat_request(&agent, url, api_key, body).map_err(|(_, e)| e)?
        } else {
            let mut resolved = None;
            let mut last_err = None;
            for (idx, url) in candidates.iter().enumerate() {
                match send_openai_chat_request(&agent, url, api_key, body.clone()) {
                    Ok(v) => {
                        active_url = Some(url.clone());
                        resolved = Some(v);
                        break;
                    }
                    Err((Some(404), err)) if idx + 1 < candidates.len() => {
                        last_err = Some(err);
                    }
                    Err((_, err)) => return Err(err),
                }
            }
            match resolved {
                Some(v) => v,
                None => {
                    return Err(last_err.unwrap_or_else(|| {
                        TranslateFailure::BadRequest("OpenAI 兼容服务地址返回 404".into())
                    }));
                }
            }
        };
        out.push(extract_openai_choice_content(&v)?);
    }
    Ok((out, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_url_normalization_and_models_fallback() {
        assert_eq!(
            normalize_openai_base(" https://api.deepseek.com/chat/completions/ "),
            "https://api.deepseek.com"
        );
        assert_eq!(
            openai_chat_completions_url("https://api.deepseek.com/"),
            "https://api.deepseek.com/chat/completions"
        );
        assert_eq!(
            openai_chat_completions_url("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            openai_models_urls("https://api.deepseek.com"),
            vec![
                "https://api.deepseek.com/models".to_string(),
                "https://api.deepseek.com/v1/models".to_string()
            ]
        );
        assert_eq!(
            openai_models_urls("https://api.openai.com/v1"),
            vec!["https://api.openai.com/v1/models".to_string()]
        );
        assert_eq!(
            openai_models_urls("https://open.bigmodel.cn/api/paas/v4"),
            vec!["https://open.bigmodel.cn/api/paas/v4/models".to_string()]
        );
        assert_eq!(
            openai_chat_completions_urls("https://proxy.example.com"),
            vec![
                "https://proxy.example.com/chat/completions".to_string(),
                "https://proxy.example.com/v1/chat/completions".to_string()
            ]
        );
        assert_eq!(
            openai_chat_completions_urls("https://api.openai.com/v1"),
            vec!["https://api.openai.com/v1/chat/completions".to_string()]
        );
        assert_eq!(
            openai_chat_completions_urls("https://open.bigmodel.cn/api/paas/v4"),
            vec!["https://open.bigmodel.cn/api/paas/v4/chat/completions".to_string()]
        );
    }

    #[test]
    fn openai_models_parser_handles_standard_and_compat_shapes() {
        let std_json = r#"{"object":"list","data":[{"id":"deepseek-reasoner"},{"id":"deepseek-chat"},{"id":"deepseek-chat"}]}"#;
        assert_eq!(
            parse_openai_models_response(std_json).unwrap(),
            vec!["deepseek-chat".to_string(), "deepseek-reasoner".to_string()]
        );
        let alt_json = r#"{"models":[{"name":"qwen2.5:7b"},"llama3.1"]}"#;
        assert_eq!(
            parse_openai_models_response(alt_json).unwrap(),
            vec!["llama3.1".to_string(), "qwen2.5:7b".to_string()]
        );
        assert!(parse_openai_models_response(r#"{"foo":1}"#).is_err());
    }

    #[test]
    fn prompt_builder_replaces_target_and_strips_fences() {
        let plain_prompt =
            build_llm_system_prompt("Translate to {{target}} concisely.", "en", false);
        assert!(plain_prompt.contains("English (en)"));
        assert!(plain_prompt.contains("禁止使用 Markdown 代码块"));

        let html_prompt = build_llm_system_prompt("", "zh-Hans", true);
        assert!(html_prompt.contains("简体中文 (zh-Hans)"));
        assert!(html_prompt.contains("data-hylki-run"));

        assert_eq!(
            strip_markdown_code_fence("```html\n<p>你好</p>\n```"),
            "<p>你好</p>"
        );
        assert_eq!(strip_markdown_code_fence("  你好  "), "你好");
    }

    #[test]
    fn chunks_and_batches_respect_limits() {
        let x = |n: usize| "x".repeat(n);
        assert_eq!(chunk_blocks(&[x(2000), x(2500)], "", 4500), vec![x(4500)]);
        assert_eq!(
            chunk_blocks(&[x(3000), x(3000)], "", 4500),
            vec![x(3000), x(3000)]
        );
        assert_eq!(
            chunk_blocks(&["a".into(), "b".into()], "\n\n", 10),
            vec!["a\n\nb".to_string()]
        );
        let many: Vec<String> = (0..51).map(|_| x(1)).collect();
        let google_batches: Vec<usize> = batches(&many, EngineKind::Google)
            .iter()
            .map(Vec::len)
            .collect();
        assert_eq!(google_batches, vec![50, 1]);
        assert_eq!(batches(&many, EngineKind::LibreTranslate).len(), 51);
        assert_eq!(batches(&many, EngineKind::OpenAiCompat).len(), 51);
    }

    #[test]
    fn status_and_transport_errors_are_classified() {
        assert_eq!(classify_status(401), TranslateFailure::BadApiKey);
        assert_eq!(classify_status(403), TranslateFailure::BadApiKey);
        assert!(matches!(
            classify_status_with_body(400, r#"{"error":{"message":"bad lang"}}"#),
            TranslateFailure::BadRequest(ref msg) if msg == "bad lang"
        ));
        assert!(matches!(
            classify_status_with_body(456, r#"{"message":"Quota exceeded"}"#),
            TranslateFailure::QuotaExceeded(_)
        ));
        assert_eq!(classify_status(429), TranslateFailure::RateLimited);
        assert!(matches!(
            classify_status(502),
            TranslateFailure::Server(502, _)
        ));
        assert_eq!(
            classify_transport("Operation timed out after 30s"),
            TranslateFailure::Timeout
        );
    }
}
