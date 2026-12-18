//! Microsoft OAuth2 (PKCE) sign-in via system browser + local loopback listener.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use base64::Engine;
use sha2::{Digest, Sha256};

/// Error message returned when an interactive OAuth2 browser sign-in is cancelled.
pub const OAUTH_CANCELLED_ERROR: &str = "已取消 OAuth2 授权";

static ACTIVE_MS_OAUTH_CANCEL: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// Register a fresh cancellation flag for an upcoming Microsoft OAuth2 login,
/// marking any previously registered active attempt as cancelled.
pub fn register_microsoft_oauth_cancel(cancel: Arc<AtomicBool>) {
    let mut guard = ACTIVE_MS_OAUTH_CANCEL
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = guard.replace(cancel) {
        prev.store(true, Ordering::Release);
    }
}

/// Clear the active Microsoft OAuth2 cancellation flag if it still matches `cancel`.
pub fn clear_microsoft_oauth_cancel(cancel: &Arc<AtomicBool>) {
    if let Ok(mut guard) = ACTIVE_MS_OAUTH_CANCEL.lock() {
        if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, cancel)) {
            *guard = None;
        }
    }
}

fn take_active_microsoft_oauth_cancel() -> Arc<AtomicBool> {
    let mut guard = ACTIVE_MS_OAUTH_CANCEL
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .take()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)))
}

/// KiteMail's public Entra ID client registration (PKCE, no secret required).
pub const DEFAULT_MICROSOFT_CLIENT_ID: &str = "01cdc012-c8d8-4d03-822c-76696a01c14e";
const MICROSOFT_AUTH_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
const MICROSOFT_TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const MICROSOFT_SCOPES: &str = "https://graph.microsoft.com/Mail.ReadWrite \
                                https://graph.microsoft.com/Mail.Send \
                                https://graph.microsoft.com/User.Read \
                                offline_access";
/// Authorize scope requesting both Microsoft Graph and Exchange Online IMAP IDLE permissions.
const MICROSOFT_AUTH_SCOPES: &str = "https://graph.microsoft.com/Mail.ReadWrite \
                                     https://graph.microsoft.com/Mail.Send \
                                     https://graph.microsoft.com/User.Read \
                                     https://outlook.office.com/IMAP.AccessAsUser.All \
                                     offline_access";
/// Token refresh scope for Exchange Online IMAP (`outlook.office365.com:993` XOAUTH2 + IDLE).
const MICROSOFT_IMAP_SCOPES: &str =
    "https://outlook.office.com/IMAP.AccessAsUser.All offline_access";

fn oauth_agent(target_url: &str) -> ureq::Agent {
    let (builder, _) = crate::proxy::agent_builder(target_url);
    builder
        .https_only(target_url.starts_with("https://"))
        .redirects(0)
        .timeout(Duration::from_secs(20))
        .build()
}

fn require_oauth_success(response: ureq::Response) -> Result<ureq::Response, String> {
    let status = response.status();
    if !(200..300).contains(&status) {
        return Err(format!("OAuth 服务返回非成功状态 (HTTP {status})"));
    }
    Ok(response)
}

const SUCCESS_HTML: &str = r##"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<title>KiteMail — 登录成功</title>
<style>
  body { font-family: "Segoe UI", system-ui, sans-serif; display: grid; place-items: center;
         height: 100vh; margin: 0; background: #f4f7fc; color: #182338; }
  .card { background: #fff; padding: 36px 40px; border-radius: 16px; text-align: center;
          box-shadow: 0 12px 36px rgba(24,38,64,.12); max-width: 420px; }
  h1 { font-size: 22px; margin: 0 0 10px; }
  p { color: #546482; font-size: 14px; line-height: 1.6; margin: 0; }
</style>
</head>
<body>
  <div class="card">
    <h1>Outlook 授权成功</h1>
    <p>你的账号已连接到 KiteMail，可以关闭此浏览器标签页返回客户端。</p>
  </div>
</body>
</html>"##;

/// Result of an interactive Microsoft OAuth2 sign-in.
#[derive(Clone)]
pub struct OAuthSignInResult {
    pub client_id: String,
    pub email: String,
    pub display_name: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in_secs: u64,
}

impl std::fmt::Debug for OAuthSignInResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthSignInResult")
            .field("client_id", &self.client_id)
            .field("email", &self.email)
            .field("display_name", &self.display_name)
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_in_secs", &self.expires_in_secs)
            .finish()
    }
}

/// Result of refreshing an access token.
#[derive(Clone)]
pub struct RefreshedTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in_secs: u64,
}

impl std::fmt::Debug for RefreshedTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshedTokens")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_in_secs", &self.expires_in_secs)
            .finish()
    }
}

fn random_base64url(num_bytes: usize) -> Result<String, String> {
    let mut bytes = vec![0u8; num_bytes];
    getrandom::getrandom(&mut bytes).map_err(|e| format!("生成随机数失败: {e}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes))
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

#[cfg(target_os = "windows")]
fn rundll32_exe_path() -> std::path::PathBuf {
    for key in ["SystemRoot", "WINDIR"] {
        if let Some(root) = std::env::var_os(key) {
            if !root.is_empty() {
                let candidate = std::path::PathBuf::from(root)
                    .join("System32")
                    .join("rundll32.exe");
                if candidate.is_absolute() && candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    std::path::PathBuf::from(r"C:\Windows\System32\rundll32.exe")
}

fn open_system_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new(rundll32_exe_path())
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .map_err(|e| format!("打开系统浏览器失败: {e}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = url;
        Err("当前非 Windows 环境".to_string())
    }
}

fn write_http_response_and_close(stream: &mut std::net::TcpStream, response: &[u8]) {
    let _ = stream.write_all(response);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
}

fn wait_for_oauth_callback(
    listener: &TcpListener,
    expected_state: &str,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("设置回调监听器失败: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(OAUTH_CANCELLED_ERROR.to_string());
        }
        if Instant::now() > deadline {
            return Err("等待浏览器 OAuth2 授权超时（180 秒），请重试".to_string());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                let Some(target) = first_line.split_whitespace().nth(1) else {
                    continue;
                };
                if !target.starts_with('/') {
                    write_http_response_and_close(
                        &mut stream,
                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                if target.starts_with("/favicon.ico") {
                    write_http_response_and_close(
                        &mut stream,
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }

                let full_url = format!("http://127.0.0.1{target}");
                let Ok(parsed) = url::Url::parse(&full_url) else {
                    write_http_response_and_close(
                        &mut stream,
                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                };

                let mut got_code = None;
                let mut got_state = None;
                let mut got_err = None;
                let mut got_err_desc = None;
                for (k, v) in parsed.query_pairs() {
                    match k.as_ref() {
                        "code" => got_code = Some(v.into_owned()),
                        "state" => got_state = Some(v.into_owned()),
                        "error" => got_err = Some(v.into_owned()),
                        "error_description" => got_err_desc = Some(v.into_owned()),
                        _ => {}
                    }
                }

                if got_code.is_none() && got_err.is_none() && got_state.is_none() {
                    write_http_response_and_close(
                        &mut stream,
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }

                if let Some(err) = got_err {
                    let body = format!("授权失败: {err}");
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    write_http_response_and_close(&mut stream, resp.as_bytes());
                    return Err(format!(
                        "Outlook 授权被拒绝或失败: {}",
                        got_err_desc.unwrap_or(err)
                    ));
                }

                if got_state.as_deref() != Some(expected_state) {
                    write_http_response_and_close(
                        &mut stream,
                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return Err("OAuth2 state 校验失败，请重试".to_string());
                }

                if let Some(c) = got_code {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        SUCCESS_HTML.len(),
                        SUCCESS_HTML
                    );
                    write_http_response_and_close(&mut stream, resp.as_bytes());
                    return Ok(c);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    return Err(OAUTH_CANCELLED_ERROR.to_string());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("接收 OAuth 回调失败: {e}")),
        }
    }
}

/// Run interactive Microsoft OAuth2 PKCE login in the user's system browser.
/// `login_hint`（可选）为表单中已填写的邮箱，非空时预填微软登录页的账号框。
pub fn run_microsoft_oauth_login(
    custom_client_id: &str,
    login_hint: Option<&str>,
) -> Result<OAuthSignInResult, String> {
    let cancel = take_active_microsoft_oauth_cancel();
    run_microsoft_oauth_login_with_cancel(custom_client_id, login_hint, &cancel)
}

/// Run interactive Microsoft OAuth2 PKCE login with an explicit cancellation flag.
pub fn run_microsoft_oauth_login_with_cancel(
    custom_client_id: &str,
    login_hint: Option<&str>,
    cancel: &AtomicBool,
) -> Result<OAuthSignInResult, String> {
    if cancel.load(Ordering::Acquire) {
        return Err(OAUTH_CANCELLED_ERROR.to_string());
    }

    let client_id = if custom_client_id.trim().is_empty() {
        DEFAULT_MICROSOFT_CLIENT_ID.to_string()
    } else {
        custom_client_id.trim().to_string()
    };

    let verifier = random_base64url(32)?;
    let challenge = pkce_challenge(&verifier);
    let state = random_base64url(16)?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("启动本地 OAuth 回调端口失败: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取回调端口失败: {e}"))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/");

    let mut auth_url =
        url::Url::parse(MICROSOFT_AUTH_URL).map_err(|e| format!("构造授权地址失败: {e}"))?;
    {
        let mut pairs = auth_url.query_pairs_mut();
        pairs
            .append_pair("client_id", &client_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("response_mode", "query")
            .append_pair("scope", MICROSOFT_AUTH_SCOPES)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("prompt", "select_account");
        if let Some(hint) = login_hint.map(str::trim).filter(|s| !s.is_empty()) {
            pairs.append_pair("login_hint", hint);
        }
    }

    if cancel.load(Ordering::Acquire) {
        return Err(OAUTH_CANCELLED_ERROR.to_string());
    }

    open_system_browser(auth_url.as_str())?;

    let code = wait_for_oauth_callback(&listener, &state, Duration::from_secs(180), Some(cancel))?;

    if cancel.load(Ordering::Acquire) {
        return Err(OAUTH_CANCELLED_ERROR.to_string());
    }

    let token_resp = oauth_agent(MICROSOFT_TOKEN_URL)
        .post(MICROSOFT_TOKEN_URL)
        .send_form(&[
            ("client_id", client_id.as_str()),
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("code_verifier", verifier.as_str()),
            ("scope", MICROSOFT_SCOPES),
        ])
        .map_err(format_ureq_error)
        .and_then(require_oauth_success)?;

    let json: serde_json::Value = token_resp
        .into_json()
        .map_err(|e| format!("解析 Token 响应失败: {e}"))?;

    let access_token = json["access_token"]
        .as_str()
        .ok_or_else(|| "微软未返回 access_token".to_string())?
        .to_string();
    let refresh_token = json["refresh_token"]
        .as_str()
        .ok_or_else(|| "微软未返回 refresh_token（请确认包含 offline_access 权限）".to_string())?
        .to_string();
    let expires_in_secs = json["expires_in"].as_u64().unwrap_or(3600);

    let (email, display_name) = fetch_me(&access_token)?;

    if cancel.load(Ordering::Acquire) {
        return Err(OAUTH_CANCELLED_ERROR.to_string());
    }

    Ok(OAuthSignInResult {
        client_id,
        email,
        display_name,
        access_token,
        refresh_token,
        expires_in_secs,
    })
}

/// Exchange a saved `refresh_token` for a fresh Microsoft Graph access token.
pub fn refresh_microsoft_token(
    custom_client_id: &str,
    refresh_token: &str,
) -> Result<RefreshedTokens, String> {
    refresh_microsoft_token_with_scope(custom_client_id, refresh_token, MICROSOFT_SCOPES)
}

/// Exchange a saved `refresh_token` for a fresh Exchange Online IMAP access token (`XOAUTH2` + `IDLE`).
pub fn refresh_microsoft_imap_token(
    custom_client_id: &str,
    refresh_token: &str,
) -> Result<RefreshedTokens, String> {
    refresh_microsoft_token_with_scope(custom_client_id, refresh_token, MICROSOFT_IMAP_SCOPES)
}

fn refresh_microsoft_token_with_scope(
    custom_client_id: &str,
    refresh_token: &str,
    scope: &str,
) -> Result<RefreshedTokens, String> {
    let client_id = if custom_client_id.trim().is_empty() {
        DEFAULT_MICROSOFT_CLIENT_ID
    } else {
        custom_client_id.trim()
    };

    let resp = oauth_agent(MICROSOFT_TOKEN_URL)
        .post(MICROSOFT_TOKEN_URL)
        .send_form(&[
            ("client_id", client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("scope", scope),
        ])
        .map_err(format_ureq_error)
        .and_then(require_oauth_success)?;

    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析刷新令牌响应失败: {e}"))?;

    let access_token = json["access_token"]
        .as_str()
        .ok_or_else(|| "刷新令牌未返回 access_token".to_string())?
        .to_string();
    let new_refresh = json["refresh_token"].as_str().map(|s| s.to_string());
    let expires_in_secs = json["expires_in"].as_u64().unwrap_or(3600);

    Ok(RefreshedTokens {
        access_token,
        refresh_token: new_refresh,
        expires_in_secs,
    })
}

fn fetch_me(access_token: &str) -> Result<(String, String), String> {
    const ME_URL: &str =
        "https://graph.microsoft.com/v1.0/me?$select=displayName,mail,userPrincipalName";
    let resp = oauth_agent(ME_URL)
        .get(ME_URL)
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(format_ureq_error)
        .and_then(require_oauth_success)?;

    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析 Microsoft 个人信息失败: {e}"))?;

    let email = json["mail"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| json["userPrincipalName"].as_str())
        .unwrap_or("outlook-user@outlook.com")
        .to_string();
    let display_name = json["displayName"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&email)
        .to_string();
    Ok((email, display_name))
}

fn format_ureq_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => format!("OAuth HTTP 错误 (HTTP {code})"),
        ureq::Error::Transport(t) => format!("网络请求失败: {:?}", t.kind()),
    }
}

pub const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const GOOGLE_MAIL_SCOPES: &str = "https://mail.google.com/ email profile";

/// Generic OAuth2 PKCE provider configuration (supports Google & Custom OAuth2).
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OAuthProviderConfig {
    pub auth_url: String,
    pub token_url: String,
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    pub scopes: String,
    #[serde(default)]
    pub userinfo_url: Option<String>,
}

impl std::fmt::Debug for OAuthProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthProviderConfig")
            .field("auth_url", &self.auth_url)
            .field("token_url", &self.token_url)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("scopes", &self.scopes)
            .field("userinfo_url", &self.userinfo_url)
            .finish()
    }
}

impl OAuthProviderConfig {
    pub fn google(client_id: impl Into<String>, client_secret: Option<String>) -> Self {
        Self {
            auth_url: GOOGLE_AUTH_URL.to_string(),
            token_url: GOOGLE_TOKEN_URL.to_string(),
            client_id: client_id.into(),
            client_secret,
            scopes: GOOGLE_MAIL_SCOPES.to_string(),
            userinfo_url: Some("https://www.googleapis.com/oauth2/v3/userinfo".to_string()),
        }
    }
}

/// Build the authorization URL for a PKCE flow (shared by Google & Custom OAuth2).
pub fn build_pkce_auth_url(
    cfg: &OAuthProviderConfig,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
    login_hint: Option<&str>,
) -> Result<String, String> {
    let mut url =
        url::Url::parse(&cfg.auth_url).map_err(|e| format!("无效的 OAuth2 auth_url: {e}"))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("client_id", cfg.client_id.trim());
        q.append_pair("response_type", "code");
        q.append_pair("redirect_uri", redirect_uri);
        q.append_pair("scope", cfg.scopes.trim());
        q.append_pair("code_challenge", challenge);
        q.append_pair("code_challenge_method", "S256");
        q.append_pair("state", state);
        q.append_pair("access_type", "offline");
        if let Some(hint) = login_hint.map(str::trim).filter(|s| !s.is_empty()) {
            q.append_pair("login_hint", hint);
        }
    }
    Ok(url.into())
}

/// Refresh an OAuth2 access token for Google or any custom OAuth2 provider.
pub fn refresh_custom_token(
    cfg: &OAuthProviderConfig,
    refresh_token: &str,
) -> Result<RefreshedTokens, String> {
    let parsed_token_url = url::Url::parse(cfg.token_url.trim())
        .map_err(|e| format!("无效的 OAuth2 token_url: {e}"))?;
    match parsed_token_url.scheme() {
        "https" => {}
        "http" => {
            let host = parsed_token_url
                .host_str()
                .ok_or_else(|| "OAuth2 token_url 缺少主机名".to_string())?;
            if !crate::proxy::is_loopback_host(host) {
                return Err(
                    "出于安全考虑，OAuth2 token_url 必须使用 https://（仅允许本地回环地址使用 http://）"
                        .to_string(),
                );
            }
        }
        _ => {
            return Err("OAuth2 token_url 仅支持 https://（或本地回环 http://）".to_string());
        }
    }
    let token_url = parsed_token_url.as_str();

    let mut form: Vec<(&str, &str)> = vec![
        ("client_id", cfg.client_id.trim()),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ];
    if let Some(secret) = cfg
        .client_secret
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        form.push(("client_secret", secret.trim()));
    }
    let resp = oauth_agent(token_url)
        .post(token_url)
        .send_form(&form)
        .map_err(format_ureq_error)
        .and_then(require_oauth_success)?;
    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析 OAuth2 刷新响应失败: {e}"))?;
    let access_token = json["access_token"]
        .as_str()
        .ok_or_else(|| "OAuth2 刷新响应缺少 access_token".to_string())?
        .to_string();
    let new_refresh = json["refresh_token"].as_str().map(str::to_string);
    let expires_in_secs = json["expires_in"].as_u64().unwrap_or(3600);
    Ok(RefreshedTokens {
        access_token,
        refresh_token: new_refresh,
        expires_in_secs,
    })
}

/// Refresh a Google OAuth2 token.
pub fn refresh_google_token(
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
) -> Result<RefreshedTokens, String> {
    let cfg = OAuthProviderConfig::google(client_id, client_secret.map(str::to_string));
    refresh_custom_token(&cfg, refresh_token)
}

const DROPBOX_AUTH_URL: &str = "https://www.dropbox.com/oauth2/authorize";
const DROPBOX_TOKEN_URL: &str = "https://api.dropboxapi.com/oauth2/token";
const DROPBOX_ACCOUNT_URL: &str = "https://api.dropboxapi.com/2/users/get_current_account";
const DROPBOX_SCOPES: &str =
    "files.content.write files.content.read sharing.write sharing.read account_info.read";

/// Result of an interactive Dropbox OAuth2 (PKCE) sign-in.
#[derive(Clone)]
pub struct DropboxOAuthResult {
    pub app_key: String,
    pub account_id: String,
    pub display_name: String,
    pub email: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in_secs: u64,
}

impl std::fmt::Debug for DropboxOAuthResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DropboxOAuthResult")
            .field("app_key", &self.app_key)
            .field("account_id", &self.account_id)
            .field("display_name", &self.display_name)
            .field("email", &self.email)
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_in_secs", &self.expires_in_secs)
            .finish()
    }
}

/// Build the Dropbox OAuth2 PKCE authorization URL.
pub fn build_dropbox_auth_url(
    app_key: &str,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
) -> Result<String, String> {
    let app_key = app_key.trim();
    if app_key.is_empty() {
        return Err("请先填写 Dropbox App Key".to_string());
    }
    let mut url =
        url::Url::parse(DROPBOX_AUTH_URL).map_err(|e| format!("构造 Dropbox 授权地址失败: {e}"))?;
    url.query_pairs_mut()
        .append_pair("client_id", app_key)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("token_access_type", "offline")
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("scope", DROPBOX_SCOPES);
    Ok(url.into())
}

fn fetch_dropbox_account_profile(access_token: &str) -> Result<(String, String, String), String> {
    let resp = oauth_agent(DROPBOX_ACCOUNT_URL)
        .post(DROPBOX_ACCOUNT_URL)
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(format_ureq_error)
        .and_then(require_oauth_success)?;
    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析 Dropbox 账号信息失败: {e}"))?;
    let account_id = json["account_id"].as_str().unwrap_or("").trim().to_string();
    let email = json["email"].as_str().unwrap_or("").trim().to_string();
    let display_name = json["name"]["display_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if !email.is_empty() {
                email.clone()
            } else {
                account_id.clone()
            }
        });
    Ok((account_id, display_name, email))
}

/// Run interactive Dropbox OAuth2 PKCE login in the user's system browser.
pub fn run_dropbox_oauth_login(app_key: &str) -> Result<DropboxOAuthResult, String> {
    let app_key = app_key.trim().to_string();
    if app_key.is_empty() {
        return Err("请先填写 Dropbox App Key".to_string());
    }

    let verifier = random_base64url(32)?;
    let challenge = pkce_challenge(&verifier);
    let state = random_base64url(16)?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("启动本地 OAuth 回调端口失败: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取回调端口失败: {e}"))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/");

    let auth_url = build_dropbox_auth_url(&app_key, &redirect_uri, &challenge, &state)?;
    open_system_browser(&auth_url)?;

    let code = wait_for_oauth_callback(&listener, &state, Duration::from_secs(180), None)?;

    let token_resp = oauth_agent(DROPBOX_TOKEN_URL)
        .post(DROPBOX_TOKEN_URL)
        .send_form(&[
            ("code", code.as_str()),
            ("grant_type", "authorization_code"),
            ("client_id", app_key.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("code_verifier", verifier.as_str()),
        ])
        .map_err(format_ureq_error)
        .and_then(require_oauth_success)?;

    let json: serde_json::Value = token_resp
        .into_json()
        .map_err(|e| format!("解析 Dropbox Token 响应失败: {e}"))?;
    let access_token = json["access_token"]
        .as_str()
        .ok_or_else(|| "Dropbox 未返回 access_token".to_string())?
        .to_string();
    let refresh_token = json["refresh_token"]
        .as_str()
        .ok_or_else(|| "Dropbox 未返回 refresh_token（请确认已启用离线访问权限）".to_string())?
        .to_string();
    let expires_in_secs = json["expires_in"].as_u64().unwrap_or(14400);
    let token_account_id = json["account_id"].as_str().unwrap_or("").trim().to_string();

    let (profile_account_id, display_name, email) = fetch_dropbox_account_profile(&access_token)?;
    let account_id = if profile_account_id.is_empty() {
        token_account_id
    } else {
        profile_account_id
    };

    Ok(DropboxOAuthResult {
        app_key,
        account_id,
        display_name,
        email,
        access_token,
        refresh_token,
        expires_in_secs,
    })
}

/// Exchange a saved Dropbox `refresh_token` for a fresh access token.
pub fn refresh_dropbox_access_token(
    app_key: &str,
    refresh_token: &str,
) -> Result<RefreshedTokens, String> {
    let app_key = app_key.trim();
    if app_key.is_empty() {
        return Err("Dropbox App Key 不能为空".to_string());
    }
    if refresh_token.trim().is_empty() {
        return Err("Dropbox Refresh Token 不能为空".to_string());
    }
    let resp = oauth_agent(DROPBOX_TOKEN_URL)
        .post(DROPBOX_TOKEN_URL)
        .send_form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", app_key),
        ])
        .map_err(format_ureq_error)
        .and_then(require_oauth_success)?;

    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("解析 Dropbox 刷新令牌响应失败: {e}"))?;
    let access_token = json["access_token"]
        .as_str()
        .ok_or_else(|| "Dropbox 刷新响应缺少 access_token".to_string())?
        .to_string();
    let new_refresh = json["refresh_token"].as_str().map(str::to_string);
    let expires_in_secs = json["expires_in"].as_u64().unwrap_or(14400);

    Ok(RefreshedTokens {
        access_token,
        refresh_token: new_refresh,
        expires_in_secs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_google_and_custom_pkce_urls() {
        let cfg = OAuthProviderConfig::google("google-client-123", None);
        let url = build_pkce_auth_url(
            &cfg,
            "http://127.0.0.1:54321/",
            "challenge_abc",
            "state_xyz",
            Some("user@gmail.com"),
        )
        .unwrap();
        assert!(url.starts_with(GOOGLE_AUTH_URL));
        assert!(url.contains("client_id=google-client-123"));
        assert!(url.contains("code_challenge=challenge_abc"));
        assert!(url.contains("login_hint=user%40gmail.com"));
    }

    #[test]
    fn oauth_error_redacts_body_and_rejects_redirects() {
        let resp = ureq::Response::new(400, "Bad Request", "secret token leak").unwrap();
        let formatted = format_ureq_error(ureq::Error::Status(400, resp));
        assert_eq!(formatted, "OAuth HTTP 错误 (HTTP 400)");
        assert!(!formatted.contains("secret"));

        assert!(require_oauth_success(ureq::Response::new(302, "Found", "").unwrap()).is_err());
        assert!(require_oauth_success(ureq::Response::new(200, "OK", "").unwrap()).is_ok());
    }

    #[test]
    fn oauth_callback_skips_empty_preconnect_and_non_callback_sockets() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            // 1. Empty preconnect socket that closes immediately.
            let preconnect = std::net::TcpStream::connect(addr).unwrap();
            drop(preconnect);

            // 2. Non-callback probe request (no code/error/state).
            let mut probe = std::net::TcpStream::connect(addr).unwrap();
            probe
                .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .unwrap();
            let mut probe_resp = String::new();
            let _ = probe.read_to_string(&mut probe_resp);
            assert!(probe_resp.starts_with("HTTP/1.1 404"), "{probe_resp}");

            // 3. Valid OAuth callback.
            let mut cb = std::net::TcpStream::connect(addr).unwrap();
            cb.write_all(b"GET /?code=auth-code-123&state=expected-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .unwrap();
            let mut cb_resp = String::new();
            cb.read_to_string(&mut cb_resp).unwrap();
            assert!(cb_resp.starts_with("HTTP/1.1 200 OK"), "{cb_resp}");
            assert!(cb_resp.contains("Outlook 授权成功"));
        });

        let code =
            wait_for_oauth_callback(&listener, "expected-state", Duration::from_secs(5), None)
                .unwrap();
        handle.join().unwrap();
        assert_eq!(code, "auth-code-123");
    }

    #[test]
    fn refresh_custom_token_rejects_non_loopback_http_token_url() {
        let cfg = OAuthProviderConfig {
            auth_url: "https://auth.example.com/authorize".into(),
            token_url: "http://auth.example.com/token".into(),
            client_id: "cid".into(),
            client_secret: Some("csec".into()),
            scopes: "openid".into(),
            userinfo_url: None,
        };
        let err = refresh_custom_token(&cfg, "rt-123").unwrap_err();
        assert!(err.contains("https://"), "{err}");

        let ftp_cfg = OAuthProviderConfig {
            token_url: "ftp://auth.example.com/token".into(),
            ..cfg.clone()
        };
        assert!(refresh_custom_token(&ftp_cfg, "rt-123").is_err());
    }

    #[test]
    fn debug_redacts_oauth_tokens_and_client_secret() {
        let sign_in = OAuthSignInResult {
            client_id: "cid-public".into(),
            email: "user@example.com".into(),
            display_name: "Test User".into(),
            access_token: "super-secret-access-token".into(),
            refresh_token: "super-secret-refresh-token".into(),
            expires_in_secs: 3600,
        };
        let sign_in_dbg = format!("{sign_in:?}");
        assert!(sign_in_dbg.contains("[REDACTED]"));
        assert!(!sign_in_dbg.contains("super-secret-access-token"));
        assert!(!sign_in_dbg.contains("super-secret-refresh-token"));
        assert!(sign_in_dbg.contains("user@example.com"));

        let refreshed = RefreshedTokens {
            access_token: "new-secret-access".into(),
            refresh_token: Some("new-secret-refresh".into()),
            expires_in_secs: 1800,
        };
        let refreshed_dbg = format!("{refreshed:?}");
        assert!(refreshed_dbg.contains("[REDACTED]"));
        assert!(!refreshed_dbg.contains("new-secret-access"));
        assert!(!refreshed_dbg.contains("new-secret-refresh"));

        let refreshed_none = RefreshedTokens {
            access_token: "only-access-secret".into(),
            refresh_token: None,
            expires_in_secs: 900,
        };
        let refreshed_none_dbg = format!("{refreshed_none:?}");
        assert!(refreshed_none_dbg.contains("[REDACTED]"));
        assert!(!refreshed_none_dbg.contains("only-access-secret"));
        assert!(refreshed_none_dbg.contains("None"));

        let cfg = OAuthProviderConfig {
            auth_url: "https://auth.example.com/authorize".into(),
            token_url: "https://auth.example.com/token".into(),
            client_id: "cid-public".into(),
            client_secret: Some("top-secret-client-secret".into()),
            scopes: "openid".into(),
            userinfo_url: None,
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(cfg_dbg.contains("[REDACTED]"));
        assert!(!cfg_dbg.contains("top-secret-client-secret"));
        assert!(cfg_dbg.contains("cid-public"));

        let cfg_none = OAuthProviderConfig {
            client_secret: None,
            ..cfg
        };
        let cfg_none_dbg = format!("{cfg_none:?}");
        assert!(!cfg_none_dbg.contains("[REDACTED]"));
        assert!(cfg_none_dbg.contains("None"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn rundll32_exe_path_returns_absolute_system32_path() {
        let path = rundll32_exe_path();
        assert!(path.is_absolute(), "{path:?}");
        assert!(path
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(r"\system32\rundll32.exe"));
    }

    #[test]
    fn dropbox_auth_url_contains_pkce_params_and_rejects_empty_app_key() {
        assert!(build_dropbox_auth_url("", "http://127.0.0.1:1234/", "chal", "st").is_err());
        assert!(build_dropbox_auth_url("   ", "http://127.0.0.1:1234/", "chal", "st").is_err());

        let raw = build_dropbox_auth_url(
            " dbx_app_key_123 ",
            "http://127.0.0.1:55555/",
            "challenge_val",
            "state_val",
        )
        .unwrap();
        assert!(raw.starts_with(DROPBOX_AUTH_URL));
        let parsed = url::Url::parse(&raw).unwrap();
        let params: std::collections::HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("dbx_app_key_123")
        );
        assert_eq!(
            params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some("http://127.0.0.1:55555/")
        );
        assert_eq!(
            params.get("token_access_type").map(String::as_str),
            Some("offline")
        );
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some("challenge_val")
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(params.get("state").map(String::as_str), Some("state_val"));
        assert_eq!(
            params.get("scope").map(String::as_str),
            Some("files.content.write files.content.read sharing.write sharing.read account_info.read")
        );
    }

    #[test]
    fn dropbox_oauth_result_debug_redacts_tokens() {
        let res = DropboxOAuthResult {
            app_key: "dbx-app-key".into(),
            account_id: "dbid:AAH4f99T0taONIb-OurWxbNQ6ywGRopQngc".into(),
            display_name: "Alice".into(),
            email: "alice@example.com".into(),
            access_token: "sl.secret-access-token".into(),
            refresh_token: "secret-refresh-token".into(),
            expires_in_secs: 14400,
        };
        let dbg = format!("{res:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("sl.secret-access-token"));
        assert!(!dbg.contains("secret-refresh-token"));
        assert!(dbg.contains("dbx-app-key"));
        assert!(dbg.contains("alice@example.com"));
        assert!(dbg.contains("Alice"));
    }

    #[test]
    fn refresh_dropbox_access_token_rejects_empty_inputs() {
        assert!(refresh_dropbox_access_token("", "rt").is_err());
        assert!(refresh_dropbox_access_token("   ", "rt").is_err());
        assert!(refresh_dropbox_access_token("app_key", "").is_err());
        assert!(refresh_dropbox_access_token("app_key", "   ").is_err());
    }

    #[test]
    fn oauth_callback_exits_immediately_when_cancel_flag_is_already_set() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cancel = AtomicBool::new(true);
        let started = Instant::now();
        let err = wait_for_oauth_callback(
            &listener,
            "expected-state",
            Duration::from_secs(10),
            Some(&cancel),
        )
        .unwrap_err();
        assert_eq!(err, OAUTH_CANCELLED_ERROR);
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn oauth_callback_exits_early_when_cancel_flag_triggers_mid_wait() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            cancel_bg.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let err = wait_for_oauth_callback(
            &listener,
            "expected-state",
            Duration::from_secs(10),
            Some(&cancel),
        )
        .unwrap_err();
        handle.join().unwrap();
        assert_eq!(err, OAUTH_CANCELLED_ERROR);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn microsoft_oauth_login_with_cancel_aborts_before_opening_browser() {
        let cancel = AtomicBool::new(true);
        let err = run_microsoft_oauth_login_with_cancel("", None, &cancel).unwrap_err();
        assert_eq!(err, OAUTH_CANCELLED_ERROR);
    }
}
