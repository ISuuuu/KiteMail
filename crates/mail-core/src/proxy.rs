//! 系统代理探测与 TLS 配置：更新检查与下载按实时代理配置路由并信任系统根证书。
//!
//! 顺序：环境变量（`NO_PROXY` 绕过、`HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY`）
//! → Windows WinHTTP（PAC 自动配置脚本、手动代理与 `ProxyOverride`、WPAD 自动检测）。
//! 每次构造请求都实时读取，不静态缓存，确保用户开关或切换代理端口后立即生效。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

/// 运行时代理覆盖模式（高于环境变量与系统代理）。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ProxyOverrideMode {
    #[default]
    System,
    Direct,
    Manual(ManualProxyConfig),
}

/// 用户配置的手动代理参数（密码通过 `Drop` 在内存中清零，不在 `Debug` 输出）。
#[derive(Clone, PartialEq, Eq)]
pub struct ManualProxyConfig {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub bypass: String,
}

impl std::fmt::Debug for ManualProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManualProxyConfig")
            .field("scheme", &self.scheme)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username.as_ref().map(|_| "[REDACTED]"))
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("bypass", &self.bypass)
            .finish()
    }
}

impl Drop for ManualProxyConfig {
    fn drop(&mut self) {
        if let Some(ref mut password) = self.password {
            crate::secrets::zeroize_string(password);
        }
    }
}

static PROXY_OVERRIDE: OnceLock<RwLock<ProxyOverrideMode>> = OnceLock::new();

fn proxy_override_lock() -> &'static RwLock<ProxyOverrideMode> {
    PROXY_OVERRIDE.get_or_init(|| RwLock::new(ProxyOverrideMode::System))
}

/// 更新全局运行时代理覆盖模式，立即作用于后续所有网络请求。
pub fn set_manual_proxy_override(mode: ProxyOverrideMode) {
    let mut guard = proxy_override_lock()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = mode;
}

/// 返回脱敏的当前代理模式摘要（绝不包含用户名或密码）。
pub fn current_proxy_override_summary() -> String {
    let guard = proxy_override_lock()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match &*guard {
        ProxyOverrideMode::System => "跟随系统".to_string(),
        ProxyOverrideMode::Direct => "直连（不使用代理）".to_string(),
        ProxyOverrideMode::Manual(cfg) => match validate_manual_proxy_parts(cfg) {
            Some((scheme, host, port)) => format!("手动代理: {scheme}://{host}:{port}"),
            None => "手动代理（配置不完整或无效，未生效）".to_string(),
        },
    }
}

/// 根据持久化偏好设置与可选密码构造运行时代理覆盖配置；非手动模式时忽略并擦除密码。
pub fn build_manual_proxy_override(
    prefs: &crate::config::AppPreferences,
    mut password: Option<String>,
) -> ProxyOverrideMode {
    match prefs.proxy_mode.trim().to_ascii_lowercase().as_str() {
        "direct" => {
            if let Some(ref mut pwd) = password {
                crate::secrets::zeroize_string(pwd);
            }
            ProxyOverrideMode::Direct
        }
        "manual" => {
            let scheme = match prefs
                .manual_proxy_scheme
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "socks5" => "socks5".to_string(),
                _ => "http".to_string(),
            };
            let username = {
                let trimmed = prefs.manual_proxy_username.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            };
            let clean_password = match password.take() {
                Some(mut pwd) => {
                    if pwd.is_empty() {
                        crate::secrets::zeroize_string(&mut pwd);
                        None
                    } else {
                        Some(pwd)
                    }
                }
                None => None,
            };
            ProxyOverrideMode::Manual(ManualProxyConfig {
                scheme,
                host: prefs.manual_proxy_host.trim().to_string(),
                port: prefs.manual_proxy_port,
                username,
                password: clean_password,
                bypass: prefs.manual_proxy_bypass.trim().to_string(),
            })
        }
        _ => {
            if let Some(ref mut pwd) = password {
                crate::secrets::zeroize_string(pwd);
            }
            ProxyOverrideMode::System
        }
    }
}

const HTTPS_ENV_KEYS: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

const HTTP_ENV_KEYS: [&str; 4] = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];

/// 结构化代理协议类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProxyProtocol {
    Http,
    Socks5,
    Socks4,
}

/// 结构化代理端点（供异步 TCP 隧道复用，避免重新解析 URL 串）。
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProxyEndpoint {
    pub protocol: ProxyProtocol,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl std::fmt::Debug for ProxyEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyEndpoint")
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username.as_ref().map(|_| "[REDACTED]"))
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// 已解析且可直接挂载到 `ureq` 或异步 TCP 隧道的代理配置；`display` 仅含脱敏后的 `scheme://host:port`。
pub(crate) struct ResolvedProxy {
    pub proxy: ureq::Proxy,
    pub display: String,
    pub cache_key: String,
    pub endpoint: ProxyEndpoint,
}

/// 实时探测目标 URL 应走的代理（运行时覆盖优先，其次环境变量，最后系统代理）。
pub(crate) fn resolve(target_url: &str) -> Option<ResolvedProxy> {
    let override_mode = proxy_override_lock()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    resolve_with_override(
        target_url,
        &override_mode,
        |key| std::env::var(key).ok(),
        platform,
    )
}

/// 构造更新请求用的 `AgentBuilder`，同时返回脱敏代理地址（直连时为 `None`）。
pub(crate) fn agent_builder(target_url: &str) -> (ureq::AgentBuilder, Option<String>) {
    build_agent(resolve(target_url))
}

/// 使用已解析的代理配置构造 `AgentBuilder`，避免重复调用 `resolve`。
pub(crate) fn agent_builder_from_resolved(
    resolved: Option<ResolvedProxy>,
) -> (ureq::AgentBuilder, Option<String>) {
    build_agent(resolved)
}

fn format_target_url(scheme: &str, host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("{scheme}://[{trimmed}]:{port}")
    } else {
        format!("{scheme}://{trimmed}:{port}")
    }
}

fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// 按当前系统/环境变量代理配置建立到目标 `(host, port)` 的异步 TCP 流：
/// - 无代理或命中绕过列表时直连；
/// - HTTP 代理走 `CONNECT` 隧道（含 `Basic` 凭据）；
/// - SOCKS5 代理走 RFC 1928 / RFC 1929 握手，并以 `ATYP=0x03` 域名透传避免本地 DNS 泄露。
pub(crate) async fn connect_tcp_with_proxy(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<tokio::net::TcpStream, String> {
    let trimmed_host = host.trim();
    if trimmed_host.is_empty() {
        return Err("目标主机地址不能为空".to_string());
    }
    let resolved = resolve(&format_target_url("https", trimmed_host, port))
        .or_else(|| resolve(&format_target_url("http", trimmed_host, port)));
    connect_tcp_with_resolved(trimmed_host, port, timeout, resolved).await
}

async fn connect_tcp_with_resolved(
    host: &str,
    port: u16,
    timeout: Duration,
    resolved: Option<ResolvedProxy>,
) -> Result<tokio::net::TcpStream, String> {
    if host.is_empty() || host.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err("目标主机名包含非法字符".to_string());
    }
    let Some(proxy) = resolved else {
        return tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host, port)))
            .await
            .map_err(|_| format!("连接 {host}:{port} 超时"))?
            .map_err(|e| format!("连接 {host}:{port} 失败: {e}"));
    };

    let display = proxy.display;
    let endpoint = proxy.endpoint;
    tokio::time::timeout(timeout, async {
        match endpoint.protocol {
            ProxyProtocol::Http => connect_via_http_proxy(&endpoint, &display, host, port).await,
            ProxyProtocol::Socks5 => {
                connect_via_socks5_proxy(&endpoint, &display, host, port).await
            }
            ProxyProtocol::Socks4 => Err(format!(
                "暂不支持通过 SOCKS4 代理 ({display}) 建立 TCP 隧道，请改用 HTTP 或 SOCKS5 代理"
            )),
        }
    })
    .await
    .map_err(|_| format!("通过代理 {display} 连接 {host}:{port} 超时"))?
}

async fn connect_via_http_proxy(
    endpoint: &ProxyEndpoint,
    display: &str,
    host: &str,
    port: u16,
) -> Result<tokio::net::TcpStream, String> {
    use base64::Engine as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const MAX_CONNECT_HEADER_BYTES: usize = 16 * 1024;

    let mut stream = tokio::net::TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(|e| format!("连接 HTTP 代理 {display} 失败: {e}"))?;

    let authority = format_authority(host, port);
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if endpoint.username.is_some() || endpoint.password.is_some() {
        let user = endpoint.username.as_deref().unwrap_or("");
        let pass = endpoint.password.as_deref().unwrap_or("");
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        req.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("向 HTTP 代理 {display} 发送 CONNECT 请求失败: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("刷新 HTTP 代理 {display} CONNECT 请求失败: {e}"))?;

    // 逐字节读取直至 `\r\n\r\n`，保证恰好消费完响应头而不超读后续 TLS / 欢迎报文字节。
    let mut header_buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = stream
            .read(&mut byte)
            .await
            .map_err(|e| format!("读取 HTTP 代理 {display} CONNECT 响应失败: {e}"))?;
        if n == 0 {
            return Err(format!("HTTP 代理 {display} 在完成 CONNECT 握手前关闭连接"));
        }
        header_buf.push(byte[0]);
        if header_buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if header_buf.len() >= MAX_CONNECT_HEADER_BYTES {
            return Err(format!("HTTP 代理 {display} CONNECT 响应头过长"));
        }
    }

    let header_text = String::from_utf8_lossy(&header_buf);
    let status_line = header_text.split("\r\n").next().unwrap_or("").trim();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    let status_code = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") || status_code != "200" {
        return Err(format!(
            "HTTP 代理 {display} 拒绝 CONNECT 隧道: {status_line}"
        ));
    }

    Ok(stream)
}

async fn connect_via_socks5_proxy(
    endpoint: &ProxyEndpoint,
    display: &str,
    host: &str,
    port: u16,
) -> Result<tokio::net::TcpStream, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let target_host = host.trim_start_matches('[').trim_end_matches(']');
    let host_bytes = target_host.as_bytes();
    if host_bytes.is_empty() || host_bytes.len() > u8::MAX as usize {
        return Err("SOCKS5 目标主机名长度无效".to_string());
    }

    let mut stream = tokio::net::TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(|e| format!("连接 SOCKS5 代理 {display} 失败: {e}"))?;

    let has_creds = endpoint.username.is_some() || endpoint.password.is_some();
    let greeting: &[u8] = if has_creds {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream
        .write_all(greeting)
        .await
        .map_err(|e| format!("发送 SOCKS5 握手请求失败: {e}"))?;

    let mut method_reply = [0u8; 2];
    stream
        .read_exact(&mut method_reply)
        .await
        .map_err(|e| format!("读取 SOCKS5 握手响应失败: {e}"))?;
    if method_reply[0] != 0x05 {
        return Err(format!(
            "SOCKS5 代理 {display} 返回无效协议版本: 0x{:02x}",
            method_reply[0]
        ));
    }
    match method_reply[1] {
        0x00 => {}
        0x02 if has_creds => {
            let user = endpoint.username.as_deref().unwrap_or("").as_bytes();
            let pass = endpoint.password.as_deref().unwrap_or("").as_bytes();
            if user.len() > u8::MAX as usize || pass.len() > u8::MAX as usize {
                return Err("SOCKS5 代理用户名或密码过长".to_string());
            }
            let mut auth_req = Vec::with_capacity(3 + user.len() + pass.len());
            auth_req.push(0x01);
            auth_req.push(user.len() as u8);
            auth_req.extend_from_slice(user);
            auth_req.push(pass.len() as u8);
            auth_req.extend_from_slice(pass);
            stream
                .write_all(&auth_req)
                .await
                .map_err(|e| format!("发送 SOCKS5 认证请求失败: {e}"))?;

            let mut auth_reply = [0u8; 2];
            stream
                .read_exact(&mut auth_reply)
                .await
                .map_err(|e| format!("读取 SOCKS5 认证响应失败: {e}"))?;
            if auth_reply[0] != 0x01 || auth_reply[1] != 0x00 {
                return Err(format!("SOCKS5 代理 {display} 认证失败"));
            }
        }
        0xff => return Err(format!("SOCKS5 代理 {display} 拒绝所有提供的认证方式")),
        other => {
            return Err(format!(
                "SOCKS5 代理 {display} 要求不支持的认证方式: 0x{other:02x}"
            ))
        }
    }

    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&port.to_be_bytes());
    stream
        .write_all(&req)
        .await
        .map_err(|e| format!("发送 SOCKS5 CONNECT 请求失败: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("刷新 SOCKS5 CONNECT 请求失败: {e}"))?;

    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| format!("读取 SOCKS5 CONNECT 响应失败: {e}"))?;
    if head[0] != 0x05 {
        return Err(format!(
            "SOCKS5 代理 {display} 返回无效响应版本: 0x{:02x}",
            head[0]
        ));
    }
    if head[1] != 0x00 {
        return Err(format!(
            "SOCKS5 代理 {display} 拒绝连接 (REP=0x{:02x})",
            head[1]
        ));
    }

    match head[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| format!("读取 SOCKS5 IPv4 绑定地址失败: {e}"))?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| format!("读取 SOCKS5 域名长度失败: {e}"))?;
            let mut skip = vec![0u8; len[0] as usize + 2];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| format!("读取 SOCKS5 域名绑定地址失败: {e}"))?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| format!("读取 SOCKS5 IPv6 绑定地址失败: {e}"))?;
        }
        other => {
            return Err(format!(
                "SOCKS5 代理 {display} 返回不支持的地址类型: 0x{other:02x}"
            ))
        }
    }

    Ok(stream)
}

/// 为开放式远程 HTTP 获取（头像/远程图片）校验目标 URL 不可指向私网/回环/链路本地地址，
/// 并构造接入系统代理与 DNS 重绑定防护的 `AgentBuilder`。
pub(crate) fn public_agent_builder(
    target_url: &str,
) -> Result<(ureq::AgentBuilder, Option<String>), String> {
    let resolved = resolve(target_url);
    let has_proxy = resolved.is_some();
    validate_public_http_url(target_url, has_proxy)?;
    let (mut builder, label) = build_agent(resolved);
    if !has_proxy {
        builder = builder.resolver(ssrf_safe_resolver);
    }
    Ok((builder, label))
}

/// 判断 IP 是否属于私网、回环、链路本地、未指定或保留网段（SSRF 防护）。
pub(crate) fn is_private_or_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_local_ipv4(v4),
        IpAddr::V6(v6) => is_private_or_local_ipv6(v6),
    }
}

fn is_private_or_local_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    // 0.0.0.0/8 ("this network"), 127.0.0.0/8 (loopback), 10.0.0.0/8, 172.16.0.0/12,
    // 192.168.0.0/16, 169.254.0.0/16 (link-local), 100.64.0.0/10 (CGNAT),
    // 192.0.0.0/24 (IETF Protocol Assignments), 198.18.0.0/15 (Benchmarking),
    // 224.0.0.0/4 (multicast) and 240.0.0.0/4 (reserved/broadcast).
    octets[0] == 0
        || v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.is_broadcast()
        || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
        || octets[0] >= 240
}

fn is_private_or_local_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_private_or_local_ipv4(mapped);
    }
    let segs = v6.segments();
    // IPv4-compatible IPv6 ::w.x.y.z (non-:: and non-::1)
    if segs[..6] == [0, 0, 0, 0, 0, 0] && !(segs[6] == 0 && segs[7] <= 1) {
        let octets = v6.octets();
        let compat = Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]);
        return is_private_or_local_ipv4(compat);
    }
    // NAT64 Well-Known Prefix 64:ff9b::/96 (RFC 6052)：提取低 32 位 IPv4 复检。
    if segs[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        let octets = v6.octets();
        let embedded = Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]);
        return is_private_or_local_ipv4(embedded);
    }
    v6.is_unspecified()
        || v6.is_loopback()
        || v6.is_multicast()
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // 2001:db8::/32 (IANA Documentation)
        || (segs[0] & 0xfe00) == 0xfc00 // fc00::/7 (Unique Local Address)
        || (segs[0] & 0xffc0) == 0xfe80 // fe80::/10 (Link-Local)
        || (segs[0] & 0xffc0) == 0xfec0 // fec0::/10 (Deprecated Site-Local)
}

/// 判断主机名或 IP 字面量是否为本地回环地址（用于允许本地调试的 `http://` 服务）。
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let trimmed = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if trimmed.eq_ignore_ascii_case("localhost")
        || trimmed.to_ascii_lowercase().ends_with(".localhost")
    {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// 校验远程 HTTP(S) 目标不得指向私网、回环或链路本地主机/IP（含本地 DNS 解析结果校验）。
pub(crate) fn validate_public_http_url(raw_url: &str, has_proxy: bool) -> Result<url::Url, String> {
    let parsed = url::Url::parse(raw_url).map_err(|_| "无效的远程 HTTP 地址".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("仅支持 http:// 或 https:// 协议".to_string());
    }
    let Some(host) = parsed.host() else {
        return Err("远程地址缺少主机名".to_string());
    };
    match host {
        url::Host::Ipv4(v4) => {
            if is_private_or_local_ipv4(v4) {
                return Err("出于安全考虑，已拦截对私网或本地回环 IP 的访问".to_string());
            }
        }
        url::Host::Ipv6(v6) => {
            if is_private_or_local_ipv6(v6) {
                return Err("出于安全考虑，已拦截对私网或本地回环 IP 的访问".to_string());
            }
        }
        url::Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty()
                || lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
            {
                return Err("出于安全考虑，已拦截对本地域名的访问".to_string());
            }
            if let Some(port) = parsed.port_or_known_default() {
                if let Ok(addrs) = (domain, port).to_socket_addrs() {
                    let resolved: Vec<SocketAddr> = addrs.collect();
                    if resolved
                        .iter()
                        .any(|addr| is_private_or_local_ip(addr.ip()))
                    {
                        return Err("出于安全考虑，目标域名解析到了私网或本地回环 IP".to_string());
                    }
                } else if has_proxy {
                    let is_internal_or_single_label = !lower.contains('.')
                        || lower == "home.arpa"
                        || [
                            ".local",
                            ".internal",
                            ".lan",
                            ".corp",
                            ".home.arpa",
                            ".localhost",
                        ]
                        .iter()
                        .any(|suffix| lower.ends_with(suffix));
                    if is_internal_or_single_label {
                        return Err("出于安全考虑，代理模式下已拦截内部或单标签域名".to_string());
                    }
                } else {
                    // 无代理时若 DNS 解析失败，后续 ureq 会返回标准网络错误；此处不伪造 DNS 错误。
                }
            }
        }
    }
    Ok(parsed)
}

fn ssrf_safe_resolver(netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> = netloc.to_socket_addrs()?.collect();
    if addrs.iter().any(|addr| is_private_or_local_ip(addr.ip())) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "出于安全考虑，已拦截解析为私网或本地回环 IP 的连接",
        ));
    }
    Ok(addrs)
}

fn build_agent(resolved: Option<ResolvedProxy>) -> (ureq::AgentBuilder, Option<String>) {
    let mut builder = ureq::AgentBuilder::new();
    // 使用系统原生 TLS（Windows 上走 SChannel），自动信任系统根证书与受信任的企业/代理根证书。
    if let Ok(tls) = native_tls::TlsConnector::builder()
        .min_protocol_version(Some(native_tls::Protocol::Tlsv12))
        .build()
    {
        builder = builder.tls_connector(Arc::new(tls));
    }
    match resolved {
        Some(resolved) => (builder.proxy(resolved.proxy), Some(resolved.display)),
        None => (builder, None),
    }
}

fn resolve_with_override(
    target_url: &str,
    override_mode: &ProxyOverrideMode,
    env: impl Fn(&str) -> Option<String>,
    platform_fn: impl Fn(&str) -> Option<ResolvedProxy>,
) -> Option<ResolvedProxy> {
    match override_mode {
        ProxyOverrideMode::Direct => None,
        ProxyOverrideMode::Manual(cfg) => resolve_manual(target_url, cfg),
        ProxyOverrideMode::System => resolve_with(target_url, env, platform_fn),
    }
}

fn resolve_manual(target_url: &str, cfg: &ManualProxyConfig) -> Option<ResolvedProxy> {
    let (_, target_host, target_port) = parse_target(target_url);
    if !cfg.bypass.trim().is_empty() {
        if let Some(host) = target_host.as_deref() {
            let normalized = cfg.bypass.replace([';', '\r', '\n'], ",");
            // 与 Windows ProxyOverride 保持一致，允许手动绕过列表中使用 `<local>` 匹配单标签内网主机。
            if matches_bypass(&normalized, ',', host, target_port, true) {
                return None;
            }
        }
    }
    manual_config_to_resolved(cfg)
}

fn validate_manual_proxy_parts(cfg: &ManualProxyConfig) -> Option<(&'static str, String, u16)> {
    let scheme = match cfg.scheme.trim().to_ascii_lowercase().as_str() {
        "http" => "http",
        "socks5" => "socks5",
        _ => return None,
    };
    if cfg.port == 0 {
        return None;
    }
    if cfg.host.chars().any(char::is_control) {
        return None;
    }
    let host = cfg.host.trim();
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '@' | '?' | '#' | '\\' | ':'))
    {
        return None;
    }
    let parsed = url::Url::parse(&format!("{scheme}://{host}:{}", cfg.port)).ok()?;
    if !matches!(parsed.path(), "" | "/") || parsed.query().is_some() || parsed.fragment().is_some()
    {
        return None;
    }
    let host_str = match parsed.host()? {
        url::Host::Domain(domain) if !domain.is_empty() => domain.to_string(),
        url::Host::Ipv4(ip) => ip.to_string(),
        _ => return None,
    };
    Some((scheme, host_str, cfg.port))
}

fn percent_encode_userinfo(input: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~'
        ) {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn manual_config_to_resolved(cfg: &ManualProxyConfig) -> Option<ResolvedProxy> {
    let (scheme, host, port) = validate_manual_proxy_parts(cfg)?;
    let raw_user = cfg
        .username
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty());
    let raw_pass = cfg.password.as_deref().filter(|p| !p.is_empty());

    let display = format!("{scheme}://{host}:{port}");
    let mut ureq_spec = if raw_user.is_some() || raw_pass.is_some() {
        let mut enc_user = percent_encode_userinfo(raw_user.unwrap_or(""));
        let mut enc_pass = percent_encode_userinfo(raw_pass.unwrap_or(""));
        let spec = format!("{scheme}://{enc_user}:{enc_pass}@{host}:{port}");
        crate::secrets::zeroize_string(&mut enc_user);
        crate::secrets::zeroize_string(&mut enc_pass);
        spec
    } else {
        display.clone()
    };

    let proxy = ureq::Proxy::new(&ureq_spec).ok();
    let cache_key: String = Sha256::digest(ureq_spec.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    crate::secrets::zeroize_string(&mut ureq_spec);
    let proxy = proxy?;

    let protocol = match scheme {
        "http" => ProxyProtocol::Http,
        "socks5" => ProxyProtocol::Socks5,
        _ => return None,
    };
    let endpoint = ProxyEndpoint {
        protocol,
        host,
        port,
        username: raw_user.map(str::to_string),
        password: raw_pass.map(str::to_string),
    };
    Some(ResolvedProxy {
        proxy,
        display,
        cache_key,
        endpoint,
    })
}

fn resolve_with(
    target_url: &str,
    env: impl Fn(&str) -> Option<String>,
    platform_fn: impl Fn(&str) -> Option<ResolvedProxy>,
) -> Option<ResolvedProxy> {
    let (target_scheme, target_host, target_port) = parse_target(target_url);

    let no_proxy = ["NO_PROXY", "no_proxy"]
        .into_iter()
        .filter_map(&env)
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty());
    if let (Some(list), Some(host)) = (no_proxy.as_deref(), target_host.as_deref()) {
        if matches_bypass(list, ',', host, target_port, false) {
            return None;
        }
    }

    let keys: &[&str] = if target_scheme == "https" {
        &HTTPS_ENV_KEYS
    } else {
        &HTTP_ENV_KEYS
    };

    if let Some(proxy) = keys
        .iter()
        .filter_map(|key| env(key))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .find_map(|value| parse(&value))
    {
        return Some(proxy);
    }

    platform_fn(target_url)
}

fn parse_target(target_url: &str) -> (String, Option<String>, Option<u16>) {
    let parsed = url::Url::parse(target_url).ok();
    let scheme = parsed
        .as_ref()
        .map(|url| url.scheme().to_ascii_lowercase())
        .filter(|scheme| !scheme.is_empty())
        .unwrap_or_else(|| "https".to_string());
    let host = parsed
        .as_ref()
        .and_then(|url| url.host_str().map(str::to_string));
    let port = parsed.as_ref().and_then(|url| url.port_or_known_default());
    (scheme, host, port)
}

fn parse(value: &str) -> Option<ResolvedProxy> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    let candidate = strip_pac_directive(trimmed)?;
    let (normalized_scheme, was_https, url_str) = match candidate.split_once("://") {
        Some((raw_scheme, rest)) => {
            let lower = raw_scheme.to_ascii_lowercase();
            let (scheme, is_https) = match lower.as_str() {
                "http" => ("http", false),
                "https" => ("http", true),
                "socks" | "socks5" | "socks5h" => ("socks5", false),
                "socks4" => ("socks4", false),
                "socks4a" => ("socks4a", false),
                _ => return None,
            };
            (scheme, is_https, format!("{scheme}://{rest}"))
        }
        None => ("http", false, format!("http://{candidate}")),
    };

    let parsed = url::Url::parse(&url_str).ok()?;
    if !matches!(parsed.path(), "" | "/") || parsed.query().is_some() || parsed.fragment().is_some()
    {
        return None;
    }

    let host_str = match parsed.host()? {
        url::Host::Domain(domain) if !domain.is_empty() => domain.to_string(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(_) => return None,
        _ => return None,
    };

    let username = parsed.username();
    let password = parsed.password();
    let has_creds = !username.is_empty() || password.is_some();

    if was_https {
        let is_loopback = host_str == "127.0.0.1" || host_str.eq_ignore_ascii_case("localhost");
        // 仅对无凭据的本地回环代理宽容回落为 HTTP；远程 HTTPS 代理或带凭据配置绝不降级明文。
        if !is_loopback || has_creds {
            return None;
        }
    }

    if !username.is_empty() && password.is_none() {
        return None;
    }
    if username.is_empty() && password == Some("") {
        return None;
    }

    let default_port = if normalized_scheme == "http" {
        80
    } else {
        1080
    };
    let port = match parsed.port() {
        Some(0) => return None,
        Some(port) => port,
        None => default_port,
    };

    let display = format!("{normalized_scheme}://{host_str}:{port}");
    let ureq_spec = match password {
        Some(pass) => format!("{normalized_scheme}://{username}:{pass}@{host_str}:{port}"),
        None => display.clone(),
    };
    let proxy = ureq::Proxy::new(&ureq_spec).ok()?;
    let cache_key: String = Sha256::digest(ureq_spec.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let protocol = match normalized_scheme {
        "http" => ProxyProtocol::Http,
        "socks5" => ProxyProtocol::Socks5,
        "socks4" | "socks4a" => ProxyProtocol::Socks4,
        _ => return None,
    };
    let endpoint = ProxyEndpoint {
        protocol,
        host: host_str,
        port,
        username: (!username.is_empty()).then(|| username.to_string()),
        password: password.map(str::to_string),
    };
    Some(ResolvedProxy {
        proxy,
        display,
        cache_key,
        endpoint,
    })
}

fn strip_pac_directive(value: &str) -> Option<String> {
    let mut parts = value.split_whitespace();
    let first = parts.next()?;
    let Some(second) = parts.next() else {
        if first.eq_ignore_ascii_case("DIRECT") {
            return None;
        }
        return Some(value.to_string());
    };
    if parts.next().is_some() {
        return None;
    }
    let prefix = if first.eq_ignore_ascii_case("DIRECT") {
        return None;
    } else if first.eq_ignore_ascii_case("PROXY") || first.eq_ignore_ascii_case("HTTP") {
        "http://"
    } else if first.eq_ignore_ascii_case("SOCKS")
        || first.eq_ignore_ascii_case("SOCKS5")
        || first.eq_ignore_ascii_case("SOCKS5H")
    {
        "socks5://"
    } else if first.eq_ignore_ascii_case("SOCKS4") {
        "socks4://"
    } else if first.eq_ignore_ascii_case("SOCKS4A") {
        "socks4a://"
    } else {
        return None;
    };

    if second.contains("://") {
        Some(second.to_string())
    } else {
        Some(format!("{prefix}{second}"))
    }
}

enum ProxySelection {
    Proxy(Box<ResolvedProxy>),
    Direct,
    Invalid,
}

/// 从分号或空白符分隔的代理列表（如 `http=host:port;https=host:port`、`http=a:1 https=b:2`
/// 或 PAC 返回串）中按目标协议挑选可用代理；遇到 `DIRECT` 立即短路直连，不再回退后续候选。
fn select_proxy_outcome(server_list: &str, target_scheme: &str) -> ProxySelection {
    let mut https_bucket = Vec::new();
    let mut http_bucket = Vec::new();
    let mut plain_bucket = Vec::new();
    let mut socks_bucket = Vec::new();
    let mut saw_direct = false;

    'outer: for chunk in server_list.split(';') {
        let mut tokens = chunk.split_whitespace().peekable();
        while let Some(tok) = tokens.next() {
            if tok.eq_ignore_ascii_case("DIRECT") {
                saw_direct = true;
                break 'outer;
            }
            if let Some((proto, addr)) = tok.split_once('=') {
                let proto = proto.trim();
                let addr = addr.trim();
                if addr.is_empty() {
                    continue;
                }
                if proto.eq_ignore_ascii_case("https") {
                    https_bucket.push(addr.to_string());
                } else if proto.eq_ignore_ascii_case("http") {
                    http_bucket.push(addr.to_string());
                } else if proto.eq_ignore_ascii_case("socks")
                    || proto.eq_ignore_ascii_case("socks5")
                    || proto.eq_ignore_ascii_case("socks5h")
                {
                    socks_bucket.push(with_default_scheme(addr, "socks5"));
                } else if proto.eq_ignore_ascii_case("socks4") {
                    socks_bucket.push(with_default_scheme(addr, "socks4"));
                } else if proto.eq_ignore_ascii_case("socks4a") {
                    socks_bucket.push(with_default_scheme(addr, "socks4a"));
                }
                continue;
            }
            let is_pac_directive = tok.eq_ignore_ascii_case("PROXY")
                || tok.eq_ignore_ascii_case("HTTP")
                || tok.eq_ignore_ascii_case("SOCKS")
                || tok.eq_ignore_ascii_case("SOCKS5")
                || tok.eq_ignore_ascii_case("SOCKS5H")
                || tok.eq_ignore_ascii_case("SOCKS4")
                || tok.eq_ignore_ascii_case("SOCKS4A");
            if is_pac_directive {
                if let Some(next) = tokens.peek() {
                    if !next.eq_ignore_ascii_case("DIRECT") && !next.contains('=') {
                        let addr = tokens.next().unwrap();
                        plain_bucket.push(format!("{tok} {addr}"));
                        continue;
                    }
                }
            }
            plain_bucket.push(tok.to_string());
        }
    }

    let buckets = if target_scheme.eq_ignore_ascii_case("https") {
        [https_bucket, plain_bucket, http_bucket, socks_bucket]
    } else {
        [http_bucket, plain_bucket, https_bucket, socks_bucket]
    };

    if let Some(proxy) = buckets
        .into_iter()
        .flatten()
        .find_map(|candidate| parse(&candidate))
    {
        ProxySelection::Proxy(Box::new(proxy))
    } else if saw_direct {
        ProxySelection::Direct
    } else {
        ProxySelection::Invalid
    }
}

fn select_proxy(server_list: &str, target_scheme: &str) -> Option<ResolvedProxy> {
    match select_proxy_outcome(server_list, target_scheme) {
        ProxySelection::Proxy(proxy) => Some(*proxy),
        ProxySelection::Direct | ProxySelection::Invalid => None,
    }
}

fn with_default_scheme(addr: &str, scheme: &str) -> String {
    if addr.contains("://") || addr.split_whitespace().nth(1).is_some() {
        addr.to_string()
    } else {
        format!("{scheme}://{addr}")
    }
}

fn matches_bypass(
    list: &str,
    sep: char,
    host: &str,
    port: Option<u16>,
    allow_local_token: bool,
) -> bool {
    let normalized_host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if normalized_host.is_empty() {
        return false;
    }

    for raw in list
        .split(sep)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        if raw == "*" {
            return true;
        }
        if allow_local_token && raw.eq_ignore_ascii_case("<local>") {
            let is_single_label_or_loopback = match normalized_host.parse::<IpAddr>() {
                Ok(ip) => ip.is_loopback(),
                Err(_) => !normalized_host.contains('.'),
            };
            if is_single_label_or_loopback {
                return true;
            }
            continue;
        }

        let (host_pat, pat_port) = split_bypass_host_port(raw);
        if let Some(expected_port) = pat_port {
            if port != Some(expected_port) {
                continue;
            }
        }

        let host_pat = host_pat.trim_end_matches('.').to_ascii_lowercase();
        if host_pat.is_empty() {
            continue;
        }
        if host_pat == "*" {
            return true;
        }
        if host_pat.contains('*') {
            if wildcard_match(&host_pat, &normalized_host) {
                return true;
            }
            continue;
        }
        if let Some(suffix) = host_pat.strip_prefix('.') {
            if !suffix.is_empty()
                && (normalized_host == suffix || normalized_host.ends_with(&host_pat))
            {
                return true;
            }
            continue;
        }
        if let Some((net_str, prefix_str)) = host_pat.split_once('/') {
            if matches_cidr(net_str, prefix_str, &normalized_host) {
                return true;
            }
            continue;
        }
        if host_pat.parse::<IpAddr>().is_ok() {
            if normalized_host == host_pat {
                return true;
            }
            continue;
        }
        if normalized_host == host_pat || normalized_host.ends_with(&format!(".{host_pat}")) {
            return true;
        }
    }

    false
}

fn matches_cidr(net_str: &str, prefix_str: &str, normalized_host: &str) -> bool {
    let Ok(host_ip) = normalized_host.parse::<IpAddr>() else {
        return false;
    };
    let Ok(net_ip) = net_str.parse::<IpAddr>() else {
        return false;
    };
    let Ok(prefix) = prefix_str.parse::<u8>() else {
        return false;
    };
    match (net_ip, host_ip) {
        (IpAddr::V4(net_v4), IpAddr::V4(host_v4)) if prefix <= 32 => {
            let mask = if prefix == 0 {
                0u32
            } else {
                u32::MAX << (32 - prefix)
            };
            (u32::from(net_v4) & mask) == (u32::from(host_v4) & mask)
        }
        (IpAddr::V6(net_v6), IpAddr::V6(host_v6)) if prefix <= 128 => {
            let mask = if prefix == 0 {
                0u128
            } else {
                u128::MAX << (128 - prefix)
            };
            (u128::from(net_v6) & mask) == (u128::from(host_v6) & mask)
        }
        _ => false,
    }
}

fn split_bypass_host_port(raw: &str) -> (&str, Option<u16>) {
    if let Some(rest) = raw.strip_prefix('[') {
        if let Some((host, after)) = rest.split_once(']') {
            if let Some(port_str) = after.strip_prefix(':') {
                if let Ok(port) = port_str.parse::<u16>() {
                    return (host, Some(port));
                }
            }
            if after.is_empty() {
                return (host, None);
            }
            return (raw, None);
        }
    }
    if let Some((left, right)) = raw.rsplit_once(':') {
        if !left.contains(':') {
            if let Ok(port) = right.parse::<u16>() {
                return (left, Some(port));
            }
        }
    }
    (raw, None)
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut match_ti) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

const WPAD_FAIL_TTL: Duration = Duration::from_secs(60);

fn wpad_negative_cache() -> &'static Mutex<Option<Instant>> {
    static CACHE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WpadProbeStatus {
    Ok,
    Failed,
}

fn resolve_wpad_cached_with<T>(
    cache: &Mutex<Option<Instant>>,
    now: Instant,
    ttl: Duration,
    probe: impl FnOnce() -> (WpadProbeStatus, Option<T>),
) -> Option<T> {
    {
        let guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(failed_at) = *guard {
            if now.saturating_duration_since(failed_at) < ttl {
                return None;
            }
        }
    }
    let (status, result) = probe();
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match status {
        WpadProbeStatus::Failed => *guard = Some(now),
        WpadProbeStatus::Ok => *guard = None,
    }
    result
}

#[cfg(windows)]
fn platform(target_url: &str) -> Option<ResolvedProxy> {
    winhttp::resolve(target_url)
}

#[cfg(not(windows))]
fn platform(_target_url: &str) -> Option<ResolvedProxy> {
    None
}

#[cfg(windows)]
mod winhttp {
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{GlobalFree, FALSE};
    use windows_sys::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl,
        WinHttpOpen, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_NAMED_PROXY,
        WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_AUTOPROXY_AUTO_DETECT, WINHTTP_AUTOPROXY_CONFIG_URL,
        WINHTTP_AUTOPROXY_OPTIONS, WINHTTP_AUTO_DETECT_TYPE_DHCP, WINHTTP_AUTO_DETECT_TYPE_DNS_A,
        WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO,
    };

    use super::{
        matches_bypass, parse_target, resolve_wpad_cached_with, select_proxy, select_proxy_outcome,
        wpad_negative_cache, ProxySelection, ResolvedProxy, WpadProbeStatus, WPAD_FAIL_TTL,
    };

    enum AutoProxyOutcome {
        Direct,
        Proxy(Box<ResolvedProxy>),
        Unavailable,
    }

    struct WinHttpSession(*mut core::ffi::c_void);

    impl WinHttpSession {
        fn open() -> Option<Self> {
            let agent = wide("Hylki");
            let handle = unsafe {
                WinHttpOpen(
                    agent.as_ptr(),
                    WINHTTP_ACCESS_TYPE_NO_PROXY,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                )
            };
            (!handle.is_null()).then_some(Self(handle))
        }
    }

    impl Drop for WinHttpSession {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 读取 WinHTTP 分配的 UTF-16 缓冲区并无条件调用 `GlobalFree` 释放。
    unsafe fn take_global_wide(ptr: windows_sys::core::PWSTR) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let value = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
        GlobalFree(ptr.cast());
        let trimmed = value.trim().to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    pub(super) fn resolve(target_url: &str) -> Option<ResolvedProxy> {
        let (target_scheme, target_host, target_port) = parse_target(target_url);

        let mut ie_config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG {
            fAutoDetect: FALSE,
            lpszAutoConfigUrl: std::ptr::null_mut(),
            lpszProxy: std::ptr::null_mut(),
            lpszProxyBypass: std::ptr::null_mut(),
        };
        if unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut ie_config) } == FALSE {
            return None;
        }
        let auto_config_url = unsafe { take_global_wide(ie_config.lpszAutoConfigUrl) };
        let manual_proxy = unsafe { take_global_wide(ie_config.lpszProxy) };
        let manual_bypass = unsafe { take_global_wide(ie_config.lpszProxyBypass) };

        if let Some(pac_url) = auto_config_url.as_deref() {
            match resolve_auto_proxy(
                target_url,
                &target_scheme,
                target_host.as_deref(),
                target_port,
                5000,
                Some(pac_url),
            ) {
                AutoProxyOutcome::Direct => return None,
                AutoProxyOutcome::Proxy(resolved) => return Some(*resolved),
                AutoProxyOutcome::Unavailable => {}
            }
        }

        if let Some(proxy_list) = manual_proxy.as_deref() {
            if let (Some(bypass), Some(host)) = (manual_bypass.as_deref(), target_host.as_deref()) {
                if matches_bypass(bypass, ';', host, target_port, true) {
                    return None;
                }
            }
            return select_proxy(proxy_list, &target_scheme);
        }

        if ie_config.fAutoDetect != FALSE {
            return resolve_wpad_cached_with(
                wpad_negative_cache(),
                Instant::now(),
                WPAD_FAIL_TTL,
                || match resolve_auto_proxy(
                    target_url,
                    &target_scheme,
                    target_host.as_deref(),
                    target_port,
                    2000,
                    None,
                ) {
                    AutoProxyOutcome::Proxy(resolved) => (WpadProbeStatus::Ok, Some(*resolved)),
                    AutoProxyOutcome::Direct => (WpadProbeStatus::Ok, None),
                    AutoProxyOutcome::Unavailable => (WpadProbeStatus::Failed, None),
                },
            );
        }

        None
    }

    fn resolve_auto_proxy(
        target_url: &str,
        target_scheme: &str,
        target_host: Option<&str>,
        target_port: Option<u16>,
        timeout_ms: i32,
        pac_url: Option<&str>,
    ) -> AutoProxyOutcome {
        let Some(session) = WinHttpSession::open() else {
            return AutoProxyOutcome::Unavailable;
        };
        unsafe {
            WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
        }

        let pac_wide = pac_url.map(wide);
        let mut options = match pac_wide.as_ref() {
            Some(url_w) => WINHTTP_AUTOPROXY_OPTIONS {
                dwFlags: WINHTTP_AUTOPROXY_CONFIG_URL,
                dwAutoDetectFlags: 0,
                lpszAutoConfigUrl: url_w.as_ptr(),
                lpvReserved: std::ptr::null_mut(),
                dwReserved: 0,
                // 禁止在 WPAD/PAC 质询时自动发送当前用户 NTLMv2 凭据哈希。
                fAutoLogonIfChallenged: FALSE,
            },
            None => WINHTTP_AUTOPROXY_OPTIONS {
                dwFlags: WINHTTP_AUTOPROXY_AUTO_DETECT,
                dwAutoDetectFlags: WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A,
                lpszAutoConfigUrl: std::ptr::null(),
                lpvReserved: std::ptr::null_mut(),
                dwReserved: 0,
                fAutoLogonIfChallenged: FALSE,
            },
        };

        let target_wide = wide(target_url);
        let mut proxy_info = WINHTTP_PROXY_INFO {
            dwAccessType: 0,
            lpszProxy: std::ptr::null_mut(),
            lpszProxyBypass: std::ptr::null_mut(),
        };

        let ok = unsafe {
            WinHttpGetProxyForUrl(
                session.0,
                target_wide.as_ptr(),
                &mut options,
                &mut proxy_info,
            )
        };
        if ok == FALSE {
            return AutoProxyOutcome::Unavailable;
        }

        let proxy_list = unsafe { take_global_wide(proxy_info.lpszProxy) };
        let bypass = unsafe { take_global_wide(proxy_info.lpszProxyBypass) };

        match proxy_info.dwAccessType {
            WINHTTP_ACCESS_TYPE_NO_PROXY => AutoProxyOutcome::Direct,
            WINHTTP_ACCESS_TYPE_NAMED_PROXY => {
                if let (Some(bypass), Some(host)) = (bypass.as_deref(), target_host) {
                    if matches_bypass(bypass, ';', host, target_port, true) {
                        return AutoProxyOutcome::Direct;
                    }
                }
                let Some(list) = proxy_list.as_deref() else {
                    return AutoProxyOutcome::Unavailable;
                };
                match select_proxy_outcome(list, target_scheme) {
                    ProxySelection::Proxy(resolved) => AutoProxyOutcome::Proxy(resolved),
                    ProxySelection::Direct => AutoProxyOutcome::Direct,
                    ProxySelection::Invalid => AutoProxyOutcome::Unavailable,
                }
            }
            _ => AutoProxyOutcome::Unavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn selects_proxies_by_protocol_with_fallback() {
        assert_eq!(
            select_proxy("http=127.0.0.1:7890;https=127.0.0.1:7890", "https")
                .map(|p| p.display)
                .as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            select_proxy("socks=127.0.0.1:7891;http=10.0.0.2:8080", "https")
                .map(|p| p.display)
                .as_deref(),
            Some("http://10.0.0.2:8080")
        );
        assert_eq!(
            select_proxy("http=10.0.0.2:8080;https=10.0.0.3:8443", "https")
                .map(|p| p.display)
                .as_deref(),
            Some("http://10.0.0.3:8443")
        );
        assert_eq!(
            select_proxy("https=;http=127.0.0.1:7897", "https")
                .map(|p| p.display)
                .as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            select_proxy("https=https://remote:443;http=127.0.0.1:7897", "https")
                .map(|p| p.display)
                .as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            select_proxy("socks=127.0.0.1:7891", "https")
                .map(|p| p.display)
                .as_deref(),
            Some("socks5://127.0.0.1:7891")
        );
        assert_eq!(
            select_proxy("PROXY 127.0.0.1:7897; DIRECT", "https")
                .map(|p| p.display)
                .as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            select_proxy("SOCKS5 127.0.0.1:7898", "https")
                .map(|p| p.display)
                .as_deref(),
            Some("socks5://127.0.0.1:7898")
        );
        assert!(select_proxy("DIRECT", "https").is_none());
    }

    #[test]
    fn parses_valid_proxies_and_rejects_malformed_or_unsafe_ones() {
        assert!(parse("").is_none());
        assert!(parse("   ").is_none());
        assert_eq!(
            parse("HTTP://127.0.0.1:7897").map(|p| p.display).as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            parse("socks5h://127.0.0.1:7898")
                .map(|p| p.display)
                .as_deref(),
            Some("socks5://127.0.0.1:7898")
        );
        assert_eq!(
            parse("socks4://127.0.0.1:1080")
                .map(|p| p.display)
                .as_deref(),
            Some("socks4://127.0.0.1:1080")
        );
        assert_eq!(
            parse("https://127.0.0.1:7897")
                .map(|p| p.display)
                .as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert!(parse("https://proxy.example.com:443").is_none());
        assert!(parse("https://user:secret@127.0.0.1:7897").is_none());
        assert!(parse("[::1]:7897").is_none());
        assert!(parse("http://127.0.0.1:7897/foo").is_none());

        let authed = parse("http://user:secret@127.0.0.1:7897").unwrap();
        assert_eq!(authed.display, "http://127.0.0.1:7897");
        assert!(!authed.display.contains("user"));
        assert!(!authed.display.contains("secret"));
        assert!(!authed.cache_key.contains("user"));
        assert!(!authed.cache_key.contains("secret"));
        assert_eq!(authed.cache_key.len(), 64);
        assert!(authed.cache_key.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn matches_no_proxy_and_windows_bypass_rules() {
        assert!(matches_bypass("*", ',', "github.com", Some(443), false));
        assert!(matches_bypass(
            ".github.com",
            ',',
            "api.github.com",
            Some(443),
            false
        ));
        assert!(matches_bypass(
            "github.com",
            ',',
            "github.com",
            Some(443),
            false
        ));
        assert!(matches_bypass(
            "github.com",
            ',',
            "objects.github.com",
            Some(443),
            false
        ));
        assert!(!matches_bypass(
            "github.com",
            ',',
            "notgithub.com",
            Some(443),
            false
        ));
        assert!(matches_bypass(
            "github.com:443",
            ',',
            "github.com",
            Some(443),
            false
        ));
        assert!(!matches_bypass(
            "github.com:8443",
            ',',
            "github.com",
            Some(443),
            false
        ));
        assert!(matches_bypass(
            "*.example.com",
            ',',
            "cdn.example.com",
            Some(443),
            false
        ));

        let win_override = "localhost;127.*;*.corp.local;<local>";
        assert!(matches_bypass(
            win_override,
            ';',
            "127.0.0.1",
            Some(80),
            true
        ));
        assert!(matches_bypass(
            win_override,
            ';',
            "git.corp.local",
            Some(443),
            true
        ));
        assert!(matches_bypass(
            win_override,
            ';',
            "intranet",
            Some(80),
            true
        ));
        assert!(!matches_bypass(
            win_override,
            ';',
            "github.com",
            Some(443),
            true
        ));
    }

    #[test]
    fn resolve_with_honours_env_no_proxy_and_live_changes() {
        let env_map = RefCell::new(HashMap::<String, String>::new());
        let platform_proxy = RefCell::new(Some("127.0.0.1:7897".to_string()));

        let lookup_env = |key: &str| env_map.borrow().get(key).cloned();
        let lookup_platform = |url: &str| {
            let (scheme, _, _) = parse_target(url);
            platform_proxy
                .borrow()
                .as_deref()
                .and_then(|s| select_proxy(s, &scheme))
        };

        // 1. 仅配置平台代理时使用平台代理；平台代理切换/关闭后立刻生效，无静态缓存。
        assert_eq!(
            resolve_with("https://github.com/a", lookup_env, lookup_platform)
                .map(|p| p.display)
                .as_deref(),
            Some("http://127.0.0.1:7897")
        );
        *platform_proxy.borrow_mut() = None;
        assert!(resolve_with("https://github.com/a", lookup_env, lookup_platform).is_none());

        // 2. 环境变量优先于平台代理。
        *platform_proxy.borrow_mut() = Some("127.0.0.1:7897".to_string());
        env_map
            .borrow_mut()
            .insert("HTTPS_PROXY".into(), "socks5://127.0.0.1:1080".into());
        assert_eq!(
            resolve_with("https://github.com/a", lookup_env, lookup_platform)
                .map(|p| p.display)
                .as_deref(),
            Some("socks5://127.0.0.1:1080")
        );

        // 3. NO_PROXY 命中时绕过代理直接连。
        env_map
            .borrow_mut()
            .insert("NO_PROXY".into(), ".github.com".into());
        assert!(resolve_with("https://api.github.com/a", lookup_env, lookup_platform).is_none());
    }

    #[test]
    fn http_proxy_agent_sends_connect_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
            req
        });

        let (builder, label) = build_agent(parse(&format!("http://{addr}")));
        assert_eq!(label.as_deref(), Some(format!("http://{addr}")).as_deref());
        let agent = builder.build();
        let err = agent
            .get("https://example.com/latest.json")
            .call()
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Transport(_)));

        let captured = server.join().unwrap();
        assert!(captured.starts_with("CONNECT example.com:443 HTTP/1.1\r\n"));
    }

    #[test]
    fn select_proxy_short_circuits_on_direct_and_supports_whitespace() {
        assert!(select_proxy("DIRECT; PROXY 127.0.0.1:7897", "https").is_none());
        assert!(select_proxy("DIRECT; https=127.0.0.1:7897", "https").is_none());
        assert!(select_proxy("PROXY :0; DIRECT; PROXY 127.0.0.1:7897", "https").is_none());
        assert!(select_proxy("PROXY [::1]:7897; DIRECT; PROXY 127.0.0.1:7897", "https").is_none());
        assert_eq!(
            select_proxy("http=127.0.0.1:7890 https=127.0.0.1:7891", "https")
                .map(|p| p.display)
                .as_deref(),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(
            select_proxy("127.0.0.1:7890 127.0.0.2:8080", "https")
                .map(|p| p.display)
                .as_deref(),
            Some("http://127.0.0.1:7890")
        );
    }

    #[test]
    fn wpad_negative_cache_skips_repeat_probes_within_ttl() {
        let cache = Mutex::new(None);
        let t0 = Instant::now();
        let mut calls = 0;

        let r1 = resolve_wpad_cached_with(&cache, t0, Duration::from_secs(60), || {
            calls += 1;
            (WpadProbeStatus::Failed, None::<u32>)
        });
        assert_eq!(r1, None);
        assert_eq!(calls, 1);

        let r2 = resolve_wpad_cached_with(
            &cache,
            t0 + Duration::from_secs(30),
            Duration::from_secs(60),
            || {
                calls += 1;
                (WpadProbeStatus::Ok, Some(42u32))
            },
        );
        assert_eq!(r2, None);
        assert_eq!(calls, 1, "TTL 内应命中负缓存跳过探测");

        let r3 = resolve_wpad_cached_with(
            &cache,
            t0 + Duration::from_secs(61),
            Duration::from_secs(60),
            || {
                calls += 1;
                (WpadProbeStatus::Ok, Some(42u32))
            },
        );
        assert_eq!(r3, Some(42));
        assert_eq!(calls, 2, "超过 TTL 应重新探测并清除负缓存");
    }

    #[test]
    fn private_and_local_ip_and_url_validation_blocks_ssrf_targets() {
        for addr in [
            "0.0.0.0",
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "192.0.0.1",
            "192.0.0.254",
            "198.18.0.1",
            "198.19.255.254",
            "2001:db8::1",
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b::192.168.1.1",
            "64:ff9b::192.0.0.1",
            "64:ff9b::198.18.0.1",
        ] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(is_private_or_local_ip(ip), "{addr} should be blocked");
        }
        for public in [
            "8.8.8.8",
            "1.1.1.1",
            "172.32.0.1",
            "192.0.1.1",
            "198.20.0.1",
            "2606:4700:4700::1111",
            "64:ff9b::8.8.8.8",
        ] {
            let ip: IpAddr = public.parse().unwrap();
            assert!(!is_private_or_local_ip(ip), "{public} should be allowed");
        }

        assert!(validate_public_http_url("http://127.0.0.1/admin", false).is_err());
        assert!(validate_public_http_url("http://169.254.169.254/latest", false).is_err());
        assert!(validate_public_http_url("http://[::1]:8080/", false).is_err());
        assert!(validate_public_http_url("https://localhost/api", false).is_err());
        assert!(validate_public_http_url("https://sub.localhost/api", false).is_err());
        assert!(validate_public_http_url("file:///etc/passwd", false).is_err());
        assert!(ssrf_safe_resolver("127.0.0.1:80").is_err());
        assert!(ssrf_safe_resolver("localhost:443").is_err());

        // 代理模式下本地 DNS 失败时，单标签与内部后缀必须被拦截。
        for internal_url in [
            "http://intranet/secret",
            "https://metadata/computeMetadata",
            "https://service.nonexistent-test.internal/api",
            "https://printer.nonexistent-test.lan/status",
            "https://hr.nonexistent-test.corp/login",
            "https://router.nonexistent-test.home.arpa/",
            "https://box.nonexistent-test.local/",
        ] {
            assert!(
                validate_public_http_url(internal_url, true).is_err(),
                "proxied internal URL should be rejected: {internal_url}"
            );
        }
    }

    #[test]
    fn select_proxy_outcome_distinguishes_direct_proxy_and_invalid() {
        assert!(matches!(
            select_proxy_outcome("DIRECT", "https"),
            ProxySelection::Direct
        ));
        assert!(matches!(
            select_proxy_outcome("PROXY :0; DIRECT; PROXY 127.0.0.1:7897", "https"),
            ProxySelection::Direct
        ));
        assert!(matches!(
            select_proxy_outcome("PROXY :0", "https"),
            ProxySelection::Invalid
        ));
        assert!(matches!(
            select_proxy_outcome("", "https"),
            ProxySelection::Invalid
        ));
        assert!(matches!(
            select_proxy_outcome("PROXY 127.0.0.1:7897; DIRECT", "https"),
            ProxySelection::Proxy(_)
        ));
    }

    #[tokio::test]
    async fn connect_tcp_with_resolved_supports_direct_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(b"* OK direct greeting\r\n").await.unwrap();
        });

        let mut stream = connect_tcp_with_resolved("127.0.0.1", port, Duration::from_secs(5), None)
            .await
            .expect("direct fallback should connect");
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"* OK direct greeting\r\n");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connect_tcp_via_mock_http_connect_proxy_handles_auth_headers_and_errors() {
        use base64::Engine as _;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. 无认证 HTTP CONNECT 成功，且紧跟响应头后的首包数据不被超读或丢失。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut byte = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                let n = sock.read(&mut byte).await.unwrap();
                assert!(n > 0);
                req.push(byte[0]);
            }
            sock.write_all(
                b"HTTP/1.1 200 Connection Established\r\nProxy-Agent: mock\r\n\r\n220 smtp.example.com ESMTP\r\n",
            )
            .await
            .unwrap();
            String::from_utf8(req).unwrap()
        });

        let resolved = parse(&format!("http://{addr}")).unwrap();
        let mut tunnel = connect_tcp_with_resolved(
            "smtp.example.com",
            587,
            Duration::from_secs(5),
            Some(resolved),
        )
        .await
        .expect("HTTP CONNECT should succeed");
        let captured = srv.await.unwrap();
        assert!(captured.starts_with("CONNECT smtp.example.com:587 HTTP/1.1\r\n"));
        assert!(captured.contains("Host: smtp.example.com:587\r\n"));
        assert!(!captured.contains("Proxy-Authorization:"));

        let mut greeting = vec![0u8; 28];
        tunnel.read_exact(&mut greeting).await.unwrap();
        assert_eq!(&greeting, b"220 smtp.example.com ESMTP\r\n");

        // 2. 带凭据 HTTP CONNECT：验证 Proxy-Authorization: Basic 头。
        let listener_auth = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_auth = listener_auth.local_addr().unwrap();
        let srv_auth = tokio::spawn(async move {
            let (mut sock, _) = listener_auth.accept().await.unwrap();
            let mut req = Vec::new();
            let mut byte = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                let n = sock.read(&mut byte).await.unwrap();
                assert!(n > 0);
                req.push(byte[0]);
            }
            sock.write_all(b"HTTP/1.0 200 Connection established\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(req).unwrap()
        });

        let resolved_auth = parse(&format!("http://alice:s3cret@{addr_auth}")).unwrap();
        let _tunnel_auth = connect_tcp_with_resolved(
            "imap.example.com",
            993,
            Duration::from_secs(5),
            Some(resolved_auth),
        )
        .await
        .expect("authed HTTP CONNECT should succeed");
        let captured_auth = srv_auth.await.unwrap();
        let expected_token = base64::engine::general_purpose::STANDARD.encode("alice:s3cret");
        assert!(
            captured_auth.contains(&format!("Proxy-Authorization: Basic {expected_token}\r\n")),
            "missing Basic auth header: {captured_auth}"
        );

        // 3. 错误状态码（407 / 502）必须拒绝建链并包含状态行。
        let listener_err = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_err = listener_err.local_addr().unwrap();
        let srv_err = tokio::spawn(async move {
            let (mut sock, _) = listener_err.accept().await.unwrap();
            let mut req = Vec::new();
            let mut byte = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                let n = sock.read(&mut byte).await.unwrap();
                if n == 0 {
                    break;
                }
                req.push(byte[0]);
            }
            sock.write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
        });

        let resolved_err = parse(&format!("http://{addr_err}")).unwrap();
        let err = connect_tcp_with_resolved(
            "imap.example.com",
            993,
            Duration::from_secs(5),
            Some(resolved_err),
        )
        .await
        .expect_err("407 must be rejected");
        srv_err.await.unwrap();
        assert!(err.contains("407"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn connect_tcp_via_mock_socks5_proxy_handles_atyp_domain_auth_and_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. 无认证 SOCKS5：校验 ATYP=0x03 域名透传与 BND.ADDR 完整消费。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            sock.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [0x05, 0x01, 0x00]);
            sock.write_all(&[0x05, 0x00]).await.unwrap();

            let mut head = [0u8; 5];
            sock.read_exact(&mut head).await.unwrap();
            assert_eq!(&head[..4], &[0x05, 0x01, 0x00, 0x03]);
            let domain_len = head[4] as usize;
            let mut domain_and_port = vec![0u8; domain_len + 2];
            sock.read_exact(&mut domain_and_port).await.unwrap();
            let target_host = String::from_utf8(domain_and_port[..domain_len].to_vec()).unwrap();
            let target_port =
                u16::from_be_bytes([domain_and_port[domain_len], domain_and_port[domain_len + 1]]);
            assert_eq!(target_host, "imap.example.org");
            assert_eq!(target_port, 993);

            // 返回 ATYP=0x01 IPv4 绑定地址，并紧接着发送应用层数据验证无字节污染。
            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x03, 0xe1])
                .await
                .unwrap();
            sock.write_all(b"* OK socks5 ready\r\n").await.unwrap();
        });

        let resolved = parse(&format!("socks5://{addr}")).unwrap();
        let mut tunnel = connect_tcp_with_resolved(
            "imap.example.org",
            993,
            Duration::from_secs(5),
            Some(resolved),
        )
        .await
        .expect("SOCKS5 no-auth should succeed");
        let mut buf = vec![0u8; 19];
        tunnel.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"* OK socks5 ready\r\n");
        srv.await.unwrap();

        // 2. 用户名/密码认证（RFC 1929, method 0x02）+ ATYP=0x03 BND.ADDR 响应。
        let listener_auth = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_auth = listener_auth.local_addr().unwrap();
        let srv_auth = tokio::spawn(async move {
            let (mut sock, _) = listener_auth.accept().await.unwrap();
            let mut greeting = [0u8; 4];
            sock.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [0x05, 0x02, 0x00, 0x02]);
            sock.write_all(&[0x05, 0x02]).await.unwrap();

            let mut auth_head = [0u8; 2];
            sock.read_exact(&mut auth_head).await.unwrap();
            assert_eq!(auth_head[0], 0x01);
            let mut user = vec![0u8; auth_head[1] as usize];
            sock.read_exact(&mut user).await.unwrap();
            let mut plen = [0u8; 1];
            sock.read_exact(&mut plen).await.unwrap();
            let mut pass = vec![0u8; plen[0] as usize];
            sock.read_exact(&mut pass).await.unwrap();
            assert_eq!(user, b"bob");
            assert_eq!(pass, b"pw123");
            sock.write_all(&[0x01, 0x00]).await.unwrap();

            let mut head = [0u8; 5];
            sock.read_exact(&mut head).await.unwrap();
            assert_eq!(&head[..4], &[0x05, 0x01, 0x00, 0x03]);
            let mut rest = vec![0u8; head[4] as usize + 2];
            sock.read_exact(&mut rest).await.unwrap();

            // 返回 ATYP=0x03 域名绑定地址。
            sock.write_all(&[
                0x05, 0x00, 0x00, 0x03, 5, b'p', b'r', b'o', b'x', b'y', 0x01, 0xd1,
            ])
            .await
            .unwrap();
            sock.write_all(b"220 ok\r\n").await.unwrap();
        });

        let resolved_auth = parse(&format!("socks5://bob:pw123@{addr_auth}")).unwrap();
        let mut tunnel_auth = connect_tcp_with_resolved(
            "smtp.example.org",
            465,
            Duration::from_secs(5),
            Some(resolved_auth),
        )
        .await
        .expect("SOCKS5 user/pass auth should succeed");
        let mut smtp_buf = vec![0u8; 8];
        tunnel_auth.read_exact(&mut smtp_buf).await.unwrap();
        assert_eq!(&smtp_buf, b"220 ok\r\n");
        srv_auth.await.unwrap();

        // 3. 认证失败与错误回复码（REP != 0x00）。
        let listener_fail = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_fail = listener_fail.local_addr().unwrap();
        let srv_fail = tokio::spawn(async move {
            let (mut sock, _) = listener_fail.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            sock.read_exact(&mut greeting).await.unwrap();
            sock.write_all(&[0x05, 0x00]).await.unwrap();
            let mut head = [0u8; 5];
            sock.read_exact(&mut head).await.unwrap();
            let mut rest = vec![0u8; head[4] as usize + 2];
            sock.read_exact(&mut rest).await.unwrap();
            sock.write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
        });

        let resolved_fail = parse(&format!("socks5://{addr_fail}")).unwrap();
        let err = connect_tcp_with_resolved(
            "imap.example.org",
            993,
            Duration::from_secs(5),
            Some(resolved_fail),
        )
        .await
        .expect_err("SOCKS5 REP=0x05 must fail");
        srv_fail.await.unwrap();
        assert!(err.contains("0x05"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn connect_tcp_with_resolved_enforces_handshake_timeout_and_rejects_socks4() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _srv = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let resolved_http = parse(&format!("http://{addr}")).unwrap();
        let err = connect_tcp_with_resolved(
            "imap.example.org",
            993,
            Duration::from_millis(80),
            Some(resolved_http),
        )
        .await
        .expect_err("stalled proxy handshake must time out");
        assert!(err.contains("超时"), "unexpected error: {err}");

        let resolved_socks4 = parse("socks4://127.0.0.1:1080").unwrap();
        let s4_err = connect_tcp_with_resolved(
            "imap.example.org",
            993,
            Duration::from_secs(1),
            Some(resolved_socks4),
        )
        .await
        .expect_err("SOCKS4 should return clear error");
        assert!(s4_err.contains("SOCKS4"), "unexpected error: {s4_err}");
    }

    fn make_manual_cfg(scheme: &str, host: &str, port: u16) -> ManualProxyConfig {
        ManualProxyConfig {
            scheme: scheme.to_string(),
            host: host.to_string(),
            port,
            username: None,
            password: None,
            bypass: String::new(),
        }
    }

    #[test]
    fn resolve_with_override_direct_ignores_env_and_platform() {
        let lookup_env = |key: &str| match key {
            "HTTPS_PROXY" | "HTTP_PROXY" | "ALL_PROXY" => Some("http://127.0.0.1:7890".to_string()),
            _ => None,
        };
        let lookup_platform = |_url: &str| parse("http://127.0.0.1:8888");

        assert!(resolve_with_override(
            "https://example.com/mail",
            &ProxyOverrideMode::Direct,
            lookup_env,
            lookup_platform,
        )
        .is_none());
    }

    #[test]
    fn resolve_with_override_system_preserves_env_and_platform_behavior() {
        let lookup_env = |key: &str| match key {
            "HTTPS_PROXY" => Some("http://127.0.0.1:7890".to_string()),
            _ => None,
        };
        let lookup_platform = |_url: &str| parse("http://127.0.0.1:8888");

        let from_env = resolve_with_override(
            "https://example.com/mail",
            &ProxyOverrideMode::System,
            lookup_env,
            lookup_platform,
        )
        .unwrap();
        assert_eq!(from_env.display, "http://127.0.0.1:7890");

        let from_platform = resolve_with_override(
            "https://example.com/mail",
            &ProxyOverrideMode::System,
            |_| None,
            lookup_platform,
        )
        .unwrap();
        assert_eq!(from_platform.display, "http://127.0.0.1:8888");
    }

    #[test]
    fn resolve_with_override_manual_http_socks5_and_special_char_credentials() {
        let lookup_env = |_: &str| Some("http://127.0.0.1:9999".to_string());
        let lookup_platform = |_: &str| parse("http://127.0.0.1:8888");

        let http_cfg = ManualProxyConfig {
            scheme: "HTTP".to_string(),
            host: " 127.0.0.1 ".to_string(),
            port: 7890,
            username: Some(" user@corp:1 ".to_string()),
            password: Some(" p@ss:w/ord%#? 123 ".to_string()),
            bypass: String::new(),
        };
        let resolved_http = resolve_with_override(
            "https://imap.example.com",
            &ProxyOverrideMode::Manual(http_cfg.clone()),
            lookup_env,
            lookup_platform,
        )
        .expect("manual http proxy with special-char password should resolve");
        assert_eq!(resolved_http.display, "http://127.0.0.1:7890");
        assert_eq!(resolved_http.endpoint.protocol, ProxyProtocol::Http);
        assert_eq!(resolved_http.endpoint.host, "127.0.0.1");
        assert_eq!(resolved_http.endpoint.port, 7890);
        assert_eq!(
            resolved_http.endpoint.username.as_deref(),
            Some("user@corp:1")
        );
        assert_eq!(
            resolved_http.endpoint.password.as_deref(),
            Some(" p@ss:w/ord%#? 123 ")
        );
        assert!(!resolved_http.display.contains("user@corp"));
        assert!(!resolved_http.display.contains("p@ss"));
        assert_eq!(resolved_http.cache_key.len(), 64);

        let socks_cfg = ManualProxyConfig {
            scheme: "socks5".to_string(),
            host: "proxy.example.com".to_string(),
            port: 1080,
            username: Some("alice".to_string()),
            password: Some("a@b:c/d%e".to_string()),
            bypass: String::new(),
        };
        let resolved_socks = resolve_with_override(
            "https://smtp.example.com",
            &ProxyOverrideMode::Manual(socks_cfg),
            lookup_env,
            lookup_platform,
        )
        .expect("manual socks5 proxy should resolve");
        assert_eq!(resolved_socks.display, "socks5://proxy.example.com:1080");
        assert_eq!(resolved_socks.endpoint.protocol, ProxyProtocol::Socks5);
        assert_eq!(resolved_socks.endpoint.username.as_deref(), Some("alice"));
        assert_eq!(
            resolved_socks.endpoint.password.as_deref(),
            Some("a@b:c/d%e")
        );
        assert!(!resolved_socks.display.contains("alice"));
        assert!(!resolved_socks.display.contains("a@b"));
        assert_ne!(resolved_http.cache_key, resolved_socks.cache_key);
    }

    #[test]
    fn manual_proxy_config_debug_redacts_credentials() {
        let cfg = ManualProxyConfig {
            scheme: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port: 7890,
            username: Some("secret-user".to_string()),
            password: Some("super-secret-pass".to_string()),
            bypass: "localhost".to_string(),
        };
        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("secret-user"));
        assert!(!dbg.contains("super-secret-pass"));
    }

    #[test]
    fn resolve_with_override_manual_bypass_rules() {
        let mut cfg = make_manual_cfg("http", "127.0.0.1", 7890);
        cfg.bypass = "localhost, .internal.example; 10.0.0.0/8; fc00::/7\n<local>".to_string();
        let mode = ProxyOverrideMode::Manual(cfg);

        // 逗号/分号/换行分隔、域名后缀、CIDR、<local> 均应绕过返回 None。
        for bypassed in [
            "http://localhost:8080/health",
            "https://mail.internal.example/api",
            "https://internal.example/api",
            "https://10.24.5.8:993/",
            "https://[fc00::1234]:443/",
            "http://intranet/portal",
        ] {
            assert!(
                resolve_with_override(bypassed, &mode, |_| None, |_| None).is_none(),
                "expected {bypassed} to bypass manual proxy"
            );
        }

        // 未命中绕过列表的目标应走手动代理。
        for proxied in [
            "https://11.0.0.1:443/",
            "https://api.example.com/v1",
            "https://[2606:4700:4700::1111]/",
        ] {
            assert_eq!(
                resolve_with_override(proxied, &mode, |_| None, |_| None)
                    .map(|p| p.display)
                    .as_deref(),
                Some("http://127.0.0.1:7890"),
                "expected {proxied} to use manual proxy"
            );
        }
    }

    #[test]
    fn resolve_with_override_manual_invalid_config_returns_none_without_fallback() {
        let lookup_env = |_: &str| Some("http://127.0.0.1:9999".to_string());
        let lookup_platform = |_: &str| parse("http://127.0.0.1:8888");

        let invalid_cases = [
            make_manual_cfg("http", "127.0.0.1", 0),
            make_manual_cfg("http", "", 7890),
            make_manual_cfg("http", "   ", 7890),
            make_manual_cfg("http", "127.0.0.1 8080", 7890),
            make_manual_cfg("http", "127.0.0.1\n", 7890),
            make_manual_cfg("http", "127.0.0.1/path", 7890),
            make_manual_cfg("http", "user@127.0.0.1", 7890),
            make_manual_cfg("http", "127.0.0.1?a=1", 7890),
            make_manual_cfg("http", "127.0.0.1#frag", 7890),
            make_manual_cfg("http", "127.0.0.1:7890", 7890),
            make_manual_cfg("socks4", "127.0.0.1", 1080),
            make_manual_cfg("", "127.0.0.1", 7890),
        ];
        for invalid in invalid_cases {
            assert!(
                resolve_with_override(
                    "https://example.com",
                    &ProxyOverrideMode::Manual(invalid),
                    lookup_env,
                    lookup_platform,
                )
                .is_none(),
                "invalid manual config must return None without falling back"
            );
        }
    }

    #[test]
    fn build_override_and_global_summary_and_setter() {
        static OVERRIDE_TEST_LOCK: Mutex<()> = Mutex::new(());
        let _guard = OVERRIDE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct ResetOverride;
        impl Drop for ResetOverride {
            fn drop(&mut self) {
                set_manual_proxy_override(ProxyOverrideMode::System);
            }
        }
        let _reset = ResetOverride;

        // 1. 非手动模式忽略传入的密码。
        let sys_prefs = crate::config::AppPreferences {
            proxy_mode: "system".to_string(),
            ..Default::default()
        };
        assert_eq!(
            build_manual_proxy_override(&sys_prefs, Some("ignored-secret".to_string())),
            ProxyOverrideMode::System
        );
        let direct_prefs = crate::config::AppPreferences {
            proxy_mode: "DIRECT".to_string(),
            ..Default::default()
        };
        assert_eq!(
            build_manual_proxy_override(&direct_prefs, Some("ignored-secret".to_string())),
            ProxyOverrideMode::Direct
        );

        // 2. 全局 setter 与摘要脱敏输出。
        set_manual_proxy_override(ProxyOverrideMode::System);
        assert_eq!(current_proxy_override_summary(), "跟随系统");

        set_manual_proxy_override(ProxyOverrideMode::Direct);
        assert_eq!(current_proxy_override_summary(), "直连（不使用代理）");

        let manual_prefs = crate::config::AppPreferences {
            proxy_mode: "manual".to_string(),
            manual_proxy_scheme: "http".to_string(),
            manual_proxy_host: " 127.0.0.1 ".to_string(),
            manual_proxy_port: 7890,
            manual_proxy_username: " alice ".to_string(),
            manual_proxy_bypass: " localhost ".to_string(),
            ..Default::default()
        };
        let manual_mode = build_manual_proxy_override(&manual_prefs, Some(" s3cret ".to_string()));
        set_manual_proxy_override(manual_mode);
        let summary = current_proxy_override_summary();
        assert_eq!(summary, "手动代理: http://127.0.0.1:7890");
        assert!(!summary.contains("alice"));
        assert!(!summary.contains("s3cret"));
        assert_eq!(
            resolve("https://example.com").map(|p| p.display).as_deref(),
            Some("http://127.0.0.1:7890")
        );

        // 不完整的手动配置返回未生效说明。
        set_manual_proxy_override(ProxyOverrideMode::Manual(make_manual_cfg("http", "", 0)));
        assert!(current_proxy_override_summary().contains("未生效"));
    }
}
