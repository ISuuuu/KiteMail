//! JMAP client (RFC 8620 / RFC 8621) over HTTPS (`ureq` + `serde_json`).
//!
//! # 模块接线状态与边界说明
//! - **特性门控**：受 `kitemail-mail-core` 的 `experimental-protocols` Cargo 特性门控保护（默认发布构建不暴露；单元测试与开启 `--features experimental-protocols` 时编译可用）。
//! - **当前状态**：实验性 / 未接入主流程（`worker` 与账号 UI 尚未接入 JMAP 传输后端）。
//! - **保留原因**：保留既有公共类型与会话/邮箱 JSON 解析单元测试，供后续 JMAP 支持复用。
//! - **使用前提与限制**：
//!   - 仅实现了 `.well-known/jmap` 会话发现、`Mailbox/get` 列表解析与关键词转换；
//!   - 内部直接使用 `ureq::AgentBuilder`，尚未接入 [`crate::proxy::agent_builder`] 与同源校验；
//!   - 调用方必须仅传入可信的 `https://` 基址，并从 [`crate::secrets`] 获取认证头。

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JmapSession {
    pub api_url: String,
    pub download_url: String,
    pub upload_url: String,
    pub account_id: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapMailbox {
    pub id: String,
    pub name: String,
    pub role: Option<String>,
    pub total_emails: u64,
    pub unread_emails: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JmapEmailSummary {
    pub id: String,
    pub blob_id: String,
    pub thread_id: String,
    pub subject: String,
    pub from: String,
    pub received_at: String,
    pub preview: String,
    pub unread: bool,
    pub flagged: bool,
}

fn validate_jmap_endpoint(raw_url: &str) -> Result<url::Url, String> {
    let parsed =
        url::Url::parse(raw_url.trim()).map_err(|_| "JMAP 端点地址格式无效".to_string())?;
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return Err("JMAP 端点缺少主机名".to_string());
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("JMAP 端点禁止内嵌凭据".to_string());
    }
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if crate::proxy::is_loopback_host(host) => Ok(parsed),
        "http" => Err("JMAP 非回环端点禁止使用明文 http://，请改用 https://".to_string()),
        _ => Err("JMAP 端点仅支持 https:// 协议".to_string()),
    }
}

fn ensure_same_origin(base: &url::Url, target: &str) -> Result<url::Url, String> {
    let parsed = validate_jmap_endpoint(target)?;
    let same = parsed.scheme().eq_ignore_ascii_case(base.scheme())
        && parsed.host() == base.host()
        && parsed.port_or_known_default() == base.port_or_known_default();
    if !same {
        return Err("已拦截跨源或协议降级的 JMAP apiUrl".to_string());
    }
    Ok(parsed)
}

pub fn discover_session(base_url: &str, bearer_or_basic_auth: &str) -> Result<JmapSession, String> {
    let base = validate_jmap_endpoint(base_url)?;
    let url = format!("{}/.well-known/jmap", base.as_str().trim_end_matches('/'));
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(15))
        .build();
    let resp = agent
        .get(&url)
        .set("Authorization", bearer_or_basic_auth)
        .set("Accept", "application/json")
        .call()
        .map_err(|e| format!("JMAP 会话发现失败: {e}"))?;
    let body: Value = resp
        .into_json()
        .map_err(|e| format!("JMAP 会话 JSON 解析失败: {e}"))?;
    parse_session_for_base(&body, base_url)
}

pub fn parse_session_for_base(body: &Value, base_url: &str) -> Result<JmapSession, String> {
    let base = validate_jmap_endpoint(base_url)?;
    let session = parse_session(body)?;
    ensure_same_origin(&base, &session.api_url)?;
    Ok(session)
}

pub fn parse_session(body: &Value) -> Result<JmapSession, String> {
    let api_url = body
        .get("apiUrl")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "JMAP 会话缺少 apiUrl".to_string())?
        .to_string();
    validate_jmap_endpoint(&api_url)?;
    let download_url = body
        .get("downloadUrl")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let upload_url = body
        .get("uploadUrl")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let primary_mail = body
        .pointer("/primaryAccounts/urn:ietf:params:jmap:mail")
        .and_then(|v| v.as_str())
        .or_else(|| {
            body.get("accounts")
                .and_then(|a| a.as_object())
                .and_then(|m| m.keys().next().map(String::as_str))
        })
        .ok_or_else(|| "JMAP 会话缺少主邮件账号".to_string())?
        .to_string();
    let capabilities = body
        .get("capabilities")
        .and_then(|c| c.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    Ok(JmapSession {
        api_url,
        download_url,
        upload_url,
        account_id: primary_mail,
        capabilities,
    })
}

pub fn jmap_call_for_base(
    session: &JmapSession,
    base_url: &str,
    auth_header: &str,
    method_calls: Vec<Value>,
) -> Result<Value, String> {
    let base = validate_jmap_endpoint(base_url)?;
    ensure_same_origin(&base, &session.api_url)?;
    jmap_call(session, auth_header, method_calls)
}

pub fn jmap_call(
    session: &JmapSession,
    auth_header: &str,
    method_calls: Vec<Value>,
) -> Result<Value, String> {
    validate_jmap_endpoint(&session.api_url)?;
    let payload = json!({
        "using": [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission"
        ],
        "methodCalls": method_calls,
    });
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(20))
        .build();
    let resp = agent
        .post(&session.api_url)
        .set("Authorization", auth_header)
        .set("Content-Type", "application/json")
        .send_json(payload)
        .map_err(|e| format!("JMAP RPC 请求失败: {e}"))?;
    resp.into_json()
        .map_err(|e| format!("JMAP RPC 响应解析失败: {e}"))
}

pub fn parse_mailboxes(response: &Value) -> Vec<JmapMailbox> {
    let Some(list) = response
        .pointer("/methodResponses/0/1/list")
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|item| {
            Some(JmapMailbox {
                id: item.get("id")?.as_str()?.to_string(),
                name: item.get("name")?.as_str()?.to_string(),
                role: item
                    .get("role")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                total_emails: item
                    .get("totalEmails")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                unread_emails: item
                    .get("unreadEmails")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
            })
        })
        .collect()
}

pub fn get_mailboxes(session: &JmapSession, auth_header: &str) -> Result<Vec<JmapMailbox>, String> {
    let resp = jmap_call(
        session,
        auth_header,
        vec![json!(["Mailbox/get", { "accountId": session.account_id }, "m0"])],
    )?;
    Ok(parse_mailboxes(&resp))
}

pub fn parse_keywords(keywords: &HashMap<String, bool>) -> (bool, bool) {
    let seen = keywords.get("$seen").copied().unwrap_or(false);
    let flagged = keywords.get("$flagged").copied().unwrap_or(false);
    (!seen, flagged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_and_mailboxes() {
        let sess_json = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "downloadUrl": "https://mail.example/jmap/download/{accountId}/{blobId}/{name}",
            "uploadUrl": "https://mail.example/jmap/upload/{accountId}/",
            "primaryAccounts": {
                "urn:ietf:params:jmap:mail": "u123"
            },
            "capabilities": {
                "urn:ietf:params:jmap:core": {},
                "urn:ietf:params:jmap:mail": {}
            }
        });
        let sess = parse_session(&sess_json).unwrap();
        assert_eq!(sess.account_id, "u123");
        assert_eq!(sess.capabilities.len(), 2);

        let mbox_resp = json!({
            "methodResponses": [[
                "Mailbox/get",
                {
                    "list": [{
                        "id": "mb-inbox",
                        "name": "Inbox",
                        "role": "inbox",
                        "totalEmails": 42,
                        "unreadEmails": 3
                    }]
                },
                "m0"
            ]]
        });
        let boxes = parse_mailboxes(&mbox_resp);
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].role.as_deref(), Some("inbox"));
        assert_eq!(boxes[0].unread_emails, 3);
    }

    #[test]
    fn parse_session_fallbacks_errors_and_keywords() {
        let fallback = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "accounts": {
                "acc-1": { "name": "Main" }
            }
        });
        let sess = parse_session(&fallback).unwrap();
        assert_eq!(sess.account_id, "acc-1");
        assert!(sess.download_url.is_empty());
        assert!(sess.capabilities.is_empty());

        assert!(parse_session(&json!({})).is_err());
        assert!(parse_session(&json!({ "apiUrl": "https://mail.example/api" })).is_err());

        let malformed_mbox = json!({
            "methodResponses": [[
                "Mailbox/get",
                {
                    "list": [
                        { "id": "only-id" },
                        { "id": "m1", "name": "Sent" }
                    ]
                },
                "m0"
            ]]
        });
        let parsed_boxes = parse_mailboxes(&malformed_mbox);
        assert_eq!(parsed_boxes.len(), 1);
        assert_eq!(parsed_boxes[0].id, "m1");
        assert_eq!(parsed_boxes[0].role, None);
        assert!(parse_mailboxes(&json!({})).is_empty());

        let mut kw = HashMap::new();
        assert_eq!(parse_keywords(&kw), (true, false));
        kw.insert("$seen".to_string(), true);
        kw.insert("$flagged".to_string(), true);
        assert_eq!(parse_keywords(&kw), (false, true));
    }

    #[test]
    fn validates_https_same_origin_and_allows_loopback_http() {
        let sess_body = json!({
            "apiUrl": "https://mail.example/jmap/api/",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session_for_base(&sess_body, "https://mail.example").is_ok());

        // 拒绝非回环明文 http:// 与跨源/端口不一致/协议降级 apiUrl。
        let http_body = json!({
            "apiUrl": "http://mail.example/jmap/api/",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        assert!(parse_session(&http_body).is_err());
        assert!(parse_session_for_base(&sess_body, "https://evil.example").is_err());
        assert!(parse_session_for_base(&sess_body, "https://mail.example:8443").is_err());

        // 回环测试允许 http:// 同源。
        let loopback_body = json!({
            "apiUrl": "http://127.0.0.1:8080/jmap/api/",
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "u1" }
        });
        let local_sess = parse_session_for_base(&loopback_body, "http://127.0.0.1:8080").unwrap();
        assert_eq!(local_sess.account_id, "u1");
        assert!(parse_session_for_base(&loopback_body, "http://127.0.0.1:9090").is_err());

        // jmap_call 直接校验 session.api_url。
        let insecure = JmapSession {
            api_url: "http://evil.example/api".to_string(),
            download_url: String::new(),
            upload_url: String::new(),
            account_id: "u1".to_string(),
            capabilities: Vec::new(),
        };
        assert!(jmap_call(&insecure, "Bearer tok", vec![]).is_err());
        let valid_sess = parse_session(&sess_body).unwrap();
        assert!(
            jmap_call_for_base(&valid_sess, "https://other.example", "Bearer tok", vec![]).is_err()
        );
    }
}
