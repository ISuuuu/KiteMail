use std::time::Duration;

use async_native_tls::TlsConnector;
use tokio::net::TcpStream;

use super::{ImapSession, TlsStream, IO_TIMEOUT};
use crate::config::{AccountConfig, SecurityMode};

/// XOAUTH2 SASL authenticator for async-imap (`AUTHENTICATE XOAUTH2`).
pub(super) struct XOAuth2 {
    pub(super) user: String,
    pub(super) token: String,
    pub(super) step: u8,
}

impl async_imap::Authenticator for XOAuth2 {
    type Response = Vec<u8>;
    fn process(&mut self, challenge: &[u8]) -> Self::Response {
        self.step += 1;
        if self.step == 1 {
            format!("user={}\x01auth=Bearer {}\x01\x01", self.user, self.token).into_bytes()
        } else {
            let _ = challenge;
            Vec::new()
        }
    }
}

pub(super) async fn imap_timeout_with<F, T, E>(
    duration: Duration,
    op_name: &str,
    fut: F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    tokio::time::timeout(duration, fut)
        .await
        .map_err(|_| format!("{op_name}超时"))?
        .map_err(|e| format!("{op_name}失败: {e}"))
}

pub(super) async fn imap_timeout<F, T, E>(op_name: &str, fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    imap_timeout_with(IO_TIMEOUT, op_name, fut).await
}

pub(super) fn verify_uid_validity(
    mailbox: &async_imap::types::Mailbox,
    expected_uid_validity: Option<u32>,
) -> Result<(), String> {
    if let Some(expected) = expected_uid_validity.filter(|&v| v != 0) {
        let remote = mailbox.uid_validity.unwrap_or(1);
        if remote != expected {
            return Err("UIDVALIDITY_CHANGED".to_string());
        }
    }
    Ok(())
}

pub(super) async fn read_imap_greeting<T>(client: &mut async_imap::Client<T>) -> Result<(), String>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let resp = tokio::time::timeout(IO_TIMEOUT, client.read_response())
        .await
        .map_err(|_| "读取 IMAP 欢迎响应超时".to_string())?
        .ok_or_else(|| "IMAP 服务器在发送欢迎响应前关闭连接".to_string())?
        .map_err(|e| format!("读取 IMAP 欢迎响应失败: {e}"))?;
    match resp.parsed() {
        async_imap::imap_proto::Response::Data {
            status,
            information,
            ..
        } => match status {
            async_imap::imap_proto::Status::Ok | async_imap::imap_proto::Status::PreAuth => Ok(()),
            async_imap::imap_proto::Status::Bye => {
                let info = information.as_deref().unwrap_or("服务器拒绝连接");
                Err(format!("IMAP 服务器拒绝连接 (BYE): {info}"))
            }
            other => {
                let info = information.as_deref().unwrap_or("");
                Err(format!("IMAP 服务器返回异常欢迎状态 ({other:?}): {info}"))
            }
        },
        other => Err(format!("IMAP 服务器返回无效欢迎响应: {other:?}")),
    }
}

/// Enable TCP keepalive (`SO_KEEPALIVE` + Windows `SIO_KEEPALIVE_VALS`) so half-open
/// connections dropped across sleep/NAT wakeups are detected instead of hanging indefinitely.
#[cfg(windows)]
pub(super) fn configure_tcp_keepalive(stream: &TcpStream) {
    use std::os::windows::io::AsRawSocket;

    const SOL_SOCKET: i32 = 0xffff;
    const SO_KEEPALIVE: i32 = 0x0008;
    const SIO_KEEPALIVE_VALS: u32 = 0x9800_0004;

    #[repr(C)]
    struct TcpKeepalive {
        onoff: u32,
        keepalivetime: u32,
        keepaliveinterval: u32,
    }

    #[link(name = "ws2_32")]
    extern "system" {
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
        fn WSAIoctl(
            s: usize,
            dwIoControlCode: u32,
            lpvInBuffer: *const u8,
            cbInBuffer: u32,
            lpvOutBuffer: *mut u8,
            cbOutBuffer: u32,
            lpcbBytesReturned: *mut u32,
            lpOverlapped: *mut u8,
            lpCompletionRoutine: *const u8,
        ) -> i32;
    }

    let sock = stream.as_raw_socket() as usize;
    let enable: i32 = 1;
    unsafe {
        let _ = setsockopt(
            sock,
            SOL_SOCKET,
            SO_KEEPALIVE,
            (&enable as *const i32).cast::<u8>(),
            std::mem::size_of::<i32>() as i32,
        );
        let mut vals = TcpKeepalive {
            onoff: 1,
            keepalivetime: 60_000,
            keepaliveinterval: 10_000,
        };
        let mut bytes_returned: u32 = 0;
        let _ = WSAIoctl(
            sock,
            SIO_KEEPALIVE_VALS,
            (&mut vals as *mut TcpKeepalive).cast::<u8>(),
            std::mem::size_of::<TcpKeepalive>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
            std::ptr::null(),
        );
    }
}

#[cfg(not(windows))]
pub(super) fn configure_tcp_keepalive(_stream: &TcpStream) {}

pub(super) async fn connect_imap_client(
    account: &AccountConfig,
) -> Result<async_imap::Client<TlsStream>, String> {
    if account.imap_host.trim().is_empty() {
        return Err("IMAP 主机地址不能为空".to_string());
    }
    let tcp = crate::proxy::connect_tcp_with_proxy(
        account.imap_host.as_str(),
        account.imap_port,
        IO_TIMEOUT,
    )
    .await?;
    configure_tcp_keepalive(&tcp);

    let tls = TlsConnector::new().min_protocol_version(Some(async_native_tls::Protocol::Tlsv12));
    let client = match account.imap_security {
        SecurityMode::StartTls => {
            let mut plain = async_imap::Client::new(tcp);
            read_imap_greeting(&mut plain).await?;
            tokio::time::timeout(IO_TIMEOUT, plain.run_command_and_check_ok("STARTTLS", None))
                .await
                .map_err(|_| "IMAP STARTTLS 握手超时".to_string())?
                .map_err(|e| format!("IMAP STARTTLS 失败: {e}"))?;
            let stream = tokio::time::timeout(
                IO_TIMEOUT,
                tls.connect(account.imap_host.as_str(), plain.into_inner()),
            )
            .await
            .map_err(|_| "IMAP TLS 升级超时".to_string())?
            .map_err(|e| format!("IMAP TLS 证书校验或握手失败: {e}"))?;
            async_imap::Client::new(stream)
        }
        SecurityMode::Tls => {
            let stream =
                tokio::time::timeout(IO_TIMEOUT, tls.connect(account.imap_host.as_str(), tcp))
                    .await
                    .map_err(|_| "IMAP TLS 握手超时".to_string())?
                    .map_err(|e| format!("IMAP TLS 证书校验或握手失败: {e}"))?;
            let mut c = async_imap::Client::new(stream);
            read_imap_greeting(&mut c).await?;
            c
        }
    };

    Ok(client)
}

fn imap_username_for(account: &AccountConfig) -> &str {
    if account.imap_username.trim().is_empty() {
        account.email.as_str()
    } else {
        account.imap_username.as_str()
    }
}

pub(super) async fn connect_imap(
    account: &AccountConfig,
    password: &str,
) -> Result<ImapSession, String> {
    let client = connect_imap_client(account).await?;
    let username = imap_username_for(account);

    let mut session = tokio::time::timeout(IO_TIMEOUT, client.login(username, password))
        .await
        .map_err(|_| "IMAP 登录超时".to_string())?
        .map_err(|(e, _)| {
            let msg = e.to_string();
            if msg.contains("Basic authentication is disabled") {
                "该邮箱服务商已禁用传统密码登录（Basic authentication is disabled），Outlook / Microsoft 365 需通过 OAuth2 授权登录；请先使用 QQ 邮箱、网易 163 或支持应用专用密码的邮箱测试。".to_string()
            } else {
                format!("IMAP 登录失败（请检查用户名或授权码）: {msg}")
            }
        })?;

    if is_netease_host(&account.imap_host) {
        send_netease_id_in_place(&mut session).await;
    }
    Ok(session)
}

/// Connect to an IMAP server using OAuth2 (`AUTHENTICATE XOAUTH2`).
pub async fn connect_imap_xoauth2(
    account: &AccountConfig,
    access_token: &str,
) -> Result<ImapSession, String> {
    if !account
        .imap_host
        .eq_ignore_ascii_case("outlook.office365.com")
    {
        return Err("Microsoft OAuth2 IMAP 仅允许连接 outlook.office365.com".to_string());
    }
    let client = connect_imap_client(account).await?;
    let auth = XOAuth2 {
        user: imap_username_for(account).to_string(),
        token: access_token.to_string(),
        step: 0,
    };
    let mut session = tokio::time::timeout(IO_TIMEOUT, client.authenticate("XOAUTH2", auth))
        .await
        .map_err(|_| "IMAP XOAUTH2 认证超时".to_string())?
        .map_err(|(e, _)| format!("IMAP XOAUTH2 认证失败: {e}"))?;

    if is_netease_host(&account.imap_host) {
        send_netease_id_in_place(&mut session).await;
    }
    Ok(session)
}

pub(super) fn is_netease_host(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    lower.ends_with(".163.com")
        || lower.ends_with(".126.com")
        || lower.ends_with(".yeah.net")
        || lower.ends_with(".188.com")
}

/// NetEase (163/126/yeah.net) requires RFC 2971 `ID` identification on some accounts
/// before `SELECT`/`EXAMINE` is permitted. Best-effort and ignored if unsupported.
pub(super) async fn send_netease_id_in_place(session: &mut ImapSession) {
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        session.run_command_and_check_ok(
            "ID (\"name\" \"KiteMail\" \"version\" \"1.0\" \"vendor\" \"KiteMail\")",
        ),
    )
    .await;
}

/// Result of one IMAP IDLE watch cycle on a mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleWatchEvent {
    /// The server announced new/expunged mail or the mailbox state changed.
    MailboxChanged,
    /// The connection was lost or authentication failed and needs to be re-established.
    Disconnected,
}

/// Open an examine-only IMAP session on `folder_path` (e.g. `"INBOX"`) and enter
/// `IDLE` push mode. Whenever the server pushes `NewData` (or the unseen/exists count
/// changes after a periodic 60-second heartbeat), calls `on_changed()` so the worker
/// can immediately sync new messages.
///
/// Works with both Password IMAP (163, 126, QQ, Gmail, iCloud, Exmail, Aliyun, etc.)
/// and OAuth2 XOAUTH2 IMAP (`outlook.office365.com:993`, `imap.gmail.com:993`).
pub async fn run_idle_inbox_session<F>(
    mut session: ImapSession,
    folder_path: &str,
    mut on_changed: F,
) -> Result<(), String>
where
    F: FnMut(),
{
    const IDLE_INIT_TIMEOUT: Duration = Duration::from_secs(15);
    const IDLE_DONE_TIMEOUT: Duration = Duration::from_secs(10);
    // Keep each IDLE round to 120 seconds so NAT/firewalls don't drop silent TCP sockets,
    // and so servers that don't push flag changes still get a lightweight UIDNEXT/EXISTS check.
    const IDLE_ROUND_DURATION: Duration = Duration::from_secs(120);

    let initial_mb = tokio::time::timeout(IO_TIMEOUT, session.examine(folder_path))
        .await
        .map_err(|_| format!("IDLE 监听打开 {folder_path} 超时"))?
        .map_err(|e| format!("IDLE 监听打开 {folder_path} 失败: {e}"))?;

    let mut last_exists = initial_mb.exists;
    let mut last_uid_next = initial_mb.uid_next;

    loop {
        let mut handle = session.idle();
        match tokio::time::timeout(IDLE_INIT_TIMEOUT, handle.init()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(format!("启动 IMAP IDLE 失败: {e}")),
            Err(_) => return Err("启动 IMAP IDLE 超时".to_string()),
        }

        let idle_res = {
            let (idle_fut, _stop) = handle.wait_with_timeout(IDLE_ROUND_DURATION);
            idle_fut.await
        };

        session = match tokio::time::timeout(IDLE_DONE_TIMEOUT, handle.done()).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(format!("结束 IMAP IDLE 握手失败: {e}")),
            Err(_) => return Err("结束 IMAP IDLE (DONE) 超时".to_string()),
        };

        let pushed_new_data = matches!(
            idle_res,
            Ok(async_imap::extensions::idle::IdleResponse::NewData(_))
        );

        // Re-examine to get fresh EXISTS / UIDNEXT and verify connection health.
        let mb = tokio::time::timeout(IO_TIMEOUT, session.examine(folder_path))
            .await
            .map_err(|_| "IDLE 状态校验超时".to_string())?
            .map_err(|e| format!("IDLE 状态校验失败: {e}"))?;

        let state_changed = mb.exists != last_exists || mb.uid_next != last_uid_next;
        last_exists = mb.exists;
        last_uid_next = mb.uid_next;

        if pushed_new_data || state_changed {
            on_changed();
        }
    }
}

/// Open an examine-only IMAP session using password credentials.
pub async fn connect_imap_password(
    account: &AccountConfig,
    password: &str,
) -> Result<ImapSession, String> {
    connect_imap(account, password).await
}

/// Verify IMAP connectivity and login credentials.
pub async fn verify_login(account: &AccountConfig, password: &str) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

/// Parse an RFC 2087 `* QUOTA ... (STORAGE <used_kb> <total_kb>)` response into `(used_bytes, total_bytes)`.
/// Returns `None` if no valid `STORAGE` quota tuple is present.
pub fn parse_quota_response(raw: &str) -> Option<(u64, u64)> {
    for line in raw.lines() {
        let trimmed = line.trim();
        let upper = trimmed.to_ascii_uppercase();
        if !upper.starts_with("* QUOTA ") && !upper.contains(" QUOTA ") {
            continue;
        }
        let Some(open) = trimmed.rfind('(') else {
            continue;
        };
        let Some(close) = trimmed[open + 1..].find(')') else {
            continue;
        };
        let inner = &trimmed[open + 1..open + 1 + close];
        let mut tokens = inner.split_whitespace();
        while let Some(tok) = tokens.next() {
            if tok.eq_ignore_ascii_case("STORAGE") {
                let used_kb = tokens.next()?.parse::<u64>().ok()?;
                let total_kb = tokens.next()?.parse::<u64>().ok()?;
                return Some((used_kb.saturating_mul(1024), total_kb.saturating_mul(1024)));
            }
        }
    }
    None
}

/// Query `GETQUOTAROOT INBOX` on an existing IMAP session.
/// Silently returns `None` if the server does not support the `QUOTA` extension or returns no quota.
pub async fn fetch_inbox_quota_with_session(session: &mut ImapSession) -> Option<(u64, u64)> {
    let tag = tokio::time::timeout(IO_TIMEOUT, session.run_command("GETQUOTAROOT INBOX"))
        .await
        .ok()?
        .ok()?;
    let mut found: Option<(u64, u64)> = None;
    loop {
        let next = tokio::time::timeout(IO_TIMEOUT, session.read_response())
            .await
            .ok()??
            .ok()?;
        if found.is_none() {
            if let async_imap::imap_proto::Response::Quota(quota) = next.parsed() {
                for res in &quota.resources {
                    if matches!(res.name, async_imap::imap_proto::QuotaResourceName::Storage) {
                        found = Some((
                            res.usage.saturating_mul(1024),
                            res.limit.saturating_mul(1024),
                        ));
                        break;
                    }
                }
            } else {
                let raw_line = String::from_utf8_lossy(next.borrow_owner());
                if let Some(parsed) = parse_quota_response(&raw_line) {
                    found = Some(parsed);
                }
            }
        }
        if matches!(
            next.parsed(),
            async_imap::imap_proto::Response::Done { tag: done_tag, .. } if done_tag == &tag
        ) {
            break;
        }
    }
    found
}

/// Connect to the account's IMAP server and query `GETQUOTAROOT INBOX`.
/// Silently returns `None` on unsupported servers or connection errors.
pub async fn fetch_inbox_quota(account: &AccountConfig, password: &str) -> Option<(u64, u64)> {
    let mut session = connect_imap(account, password).await.ok()?;
    let quota = fetch_inbox_quota_with_session(&mut session).await;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    quota
}

/// Blocking helper for UI/background threads to refresh `GETQUOTAROOT INBOX` for a password IMAP account.
pub fn fetch_inbox_quota_for_account_blocking(
    data_dir: &std::path::Path,
    account: &AccountConfig,
) -> Option<(u64, u64)> {
    if !account.enabled
        || account.auth_backend != crate::config::AuthBackend::Password
        || account.imap_host.trim().is_empty()
    {
        return None;
    }
    let secrets = crate::secrets::load_account_secrets_for_config_in(data_dir, account).ok()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(fetch_inbox_quota(account, &secrets.imap_password))
}
