//! Async IMAP client supporting TLS and STARTTLS with MIME header/body parsing.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use async_imap::imap_proto::types::{
    BodyContentCommon, BodyContentSinglePart, BodyParams, BodyStructure, ContentEncoding,
    SectionPath,
};
use async_imap::types::NameAttribute;
use async_native_tls::TlsConnector;
use futures::StreamExt;
use mail_parser::{MessageParser, MimeHeaders};
use tokio::net::TcpStream;

use crate::cache::{CachedAttachmentInput, CachedHeaderInput, RemoteFolder};
use crate::config::{AccountConfig, SecurityMode};
use crate::receipt::ReceiptRequest;
use crate::{FetchedMessageBody, AUTO_CACHE_ATTACHMENT_MAX_BYTES};

const IO_TIMEOUT: Duration = Duration::from_secs(20);
/// 单封正文拉取的超时：附件较大的邮件给更宽的窗口，但必须封顶，
/// 否则卡住的连接会一直占住发信 / 读信请求的处理队列。
const BODY_FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// 按需下载大附件的超时窗口。
const ATTACHMENT_FETCH_TIMEOUT: Duration = Duration::from_secs(180);
/// 内联 `cid:` 图片允许自动随正文一并缓存的上限。
const MAX_INLINE_CID_BYTES: usize = 5 * 1024 * 1024;
const MAX_INITIAL_FETCH: usize = 100;

type TlsStream = async_native_tls::TlsStream<TcpStream>;
pub(crate) type ImapSession = async_imap::Session<TlsStream>;

/// XOAUTH2 SASL authenticator for async-imap (`AUTHENTICATE XOAUTH2`).
struct XOAuth2 {
    user: String,
    token: String,
    step: u8,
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

async fn imap_timeout_with<F, T, E>(duration: Duration, op_name: &str, fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    tokio::time::timeout(duration, fut)
        .await
        .map_err(|_| format!("{op_name}超时"))?
        .map_err(|e| format!("{op_name}失败: {e}"))
}

async fn imap_timeout<F, T, E>(op_name: &str, fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    imap_timeout_with(IO_TIMEOUT, op_name, fut).await
}

fn verify_uid_validity(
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

async fn read_imap_greeting<T>(client: &mut async_imap::Client<T>) -> Result<(), String>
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
fn configure_tcp_keepalive(stream: &TcpStream) {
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
fn configure_tcp_keepalive(_stream: &TcpStream) {}

async fn connect_imap_client(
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

async fn connect_imap(account: &AccountConfig, password: &str) -> Result<ImapSession, String> {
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

fn is_netease_host(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    lower.ends_with(".163.com")
        || lower.ends_with(".126.com")
        || lower.ends_with(".yeah.net")
        || lower.ends_with(".188.com")
}

/// NetEase (163/126/yeah.net) requires RFC 2971 `ID` identification on some accounts
/// before `SELECT`/`EXAMINE` is permitted. Best-effort and ignored if unsupported.
async fn send_netease_id_in_place(session: &mut ImapSession) {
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

/// Fetch mailbox folder list from the IMAP server.
pub async fn fetch_folders(
    account: &AccountConfig,
    password: &str,
) -> Result<Vec<RemoteFolder>, String> {
    let mut session = connect_imap(account, password).await?;
    let raw_entries = imap_timeout("拉取文件夹列表", async {
        let mut stream = session
            .list(None, Some("*"))
            .await
            .map_err(|e| format!("{e}"))?;
        let mut raw_entries = Vec::new();
        while let Some(item) = stream.next().await {
            if let Ok(name) = item {
                let (no_select, special_role) = classify_imap_attributes(name.attributes());
                raw_entries.push(RawImapFolderEntry {
                    path: name.name().to_string(),
                    delimiter: name.delimiter().map(str::to_string),
                    no_select,
                    special_role,
                });
            }
        }
        Ok::<Vec<RawImapFolderEntry>, String>(raw_entries)
    })
    .await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;

    let mut folders = resolve_imap_folders(&raw_entries);
    if folders.is_empty() {
        folders.push(RemoteFolder {
            name: "收件箱".to_string(),
            path: "INBOX".to_string(),
            unread_count: 0,
            total_count: 0,
        });
    }
    Ok(folders)
}

async fn fetch_headers_for_uids(
    session: &mut ImapSession,
    target_uids: &[u32],
) -> Result<Vec<CachedHeaderInput>, String> {
    if target_uids.is_empty() {
        return Ok(Vec::new());
    }
    let uid_list = target_uids
        .iter()
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join(",");

    let headers = imap_timeout("拉取邮件头", async {
        // 完整头部用于解析字段；单独保留有限全文前缀以生成预览。
        // PEEK 不改变服务器端的已读标记。
        let mut fetches = session
            .uid_fetch(
                &uid_list,
                "(UID FLAGS BODY.PEEK[HEADER] BODY.PEEK[]<0.4096>)",
            )
            .await
            .map_err(|e| format!("拉取邮件头失败: {e}"))?;

        let parser = MessageParser::default();
        let mut headers = Vec::with_capacity(target_uids.len());

        while let Some(fetch_res) = fetches.next().await {
            let fetch = fetch_res.map_err(|e| format!("读取邮件头失败: {e}"))?;
            if fetch.header().is_none() && fetch.body().is_none() {
                continue;
            }
            let Some(uid) = fetch.uid else {
                return Err("服务器返回的邮件头缺少 UID".to_string());
            };
            let mut unread = true;
            let mut flagged = false;
            for flag in fetch.flags() {
                match flag {
                    async_imap::types::Flag::Seen => unread = false,
                    async_imap::types::Flag::Flagged => flagged = true,
                    _ => {}
                }
            }
            let raw = fetch
                .header()
                .ok_or_else(|| format!("服务器返回的邮件 {uid} 缺少头部"))?;
            let mut header = parse_header_bytes(&parser, uid, unread, flagged, raw);
            let prefix = fetch
                .body()
                .ok_or_else(|| format!("服务器返回的邮件 {uid} 缺少正文前缀"))?;
            header.preview = parse_header_bytes(&parser, uid, unread, flagged, prefix).preview;
            headers.push(header);
        }
        Ok::<Vec<CachedHeaderInput>, String>(headers)
    })
    .await?;
    validate_fetched_uids(target_uids, headers.iter().map(|h| h.uid))?;
    Ok(headers)
}

fn validate_fetched_uids(
    target: &[u32],
    received: impl Iterator<Item = u32>,
) -> Result<(), String> {
    let target_set: HashSet<u32> = target.iter().copied().collect();
    let mut seen: HashSet<u32> = HashSet::new();
    for uid in received {
        if !target_set.contains(&uid) || !seen.insert(uid) {
            return Err("邮件 UID 已变化，稍后重新读取".to_string());
        }
    }
    Ok(())
}

/// Fetch recent message headers and flags for `folder_path`.
/// Returns `(uid_validity, headers, live_uids)`.
/// Server-side `FLAGGED` and `UNSEEN` UID sets returned alongside a folder sync
/// so older cached messages outside the header fetch window stay in sync.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderFlagSnapshot {
    pub flagged_uids: HashSet<u32>,
    pub unseen_uids: HashSet<u32>,
}

/// Fetch folder UIDVALIDITY, newest `MAX_INITIAL_FETCH` headers, and full live UID list.
pub async fn fetch_folder_headers(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
) -> Result<(u32, Vec<CachedHeaderInput>, Vec<u32>), String> {
    let (uid_validity, headers, live_uids, _) =
        fetch_folder_headers_with_flags(account, password, folder_path, None).await?;
    Ok((uid_validity, headers, live_uids))
}

/// Fetch folder UIDVALIDITY, newest `MAX_INITIAL_FETCH` headers, full live UID list,
/// and lightweight `UID SEARCH FLAGGED` / `UID SEARCH UNSEEN` snapshots.
/// `since` 为 `SINCE` 搜索的日期下限（历史下载窗口，审计第 6 项），`None` = 全部历史。
pub async fn fetch_folder_headers_with_flags(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    since: Option<&str>,
) -> Result<
    (
        u32,
        Vec<CachedHeaderInput>,
        Vec<u32>,
        Option<FolderFlagSnapshot>,
    ),
    String,
> {
    fetch_folder_headers_incremental(account, password, folder_path, None, since).await
}

/// `since` 为 IMAP `SINCE <日期>` 的时间下限（历史下载窗口，审计第 6 项）：
/// 只拉取下限当天的邮件头，`None` 表示不限（全部历史）。
///
/// 注意：`live_uids` 始终是全量 UID 列表（用于缓存对账，窗口外的老邮件不会被
/// 当成服务器已删除），窗口只收窄本次要拉取邮件头的 UID 集合。
pub(crate) async fn fetch_folder_headers_incremental(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    cached: Option<(u32, &HashSet<u32>)>,
    since: Option<&str>,
) -> Result<
    (
        u32,
        Vec<CachedHeaderInput>,
        Vec<u32>,
        Option<FolderFlagSnapshot>,
    ),
    String,
> {
    let mut session = connect_imap(account, password).await?;
    let mailbox = imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;

    let uid_validity = mailbox.uid_validity.unwrap_or(1);
    let uids_set = imap_timeout("搜索邮件 UID", session.uid_search("ALL")).await?;

    let mut live_uids: Vec<u32> = uids_set.into_iter().collect();
    live_uids.sort_unstable();

    if live_uids.is_empty() {
        let _ = imap_timeout("IMAP 登出", session.logout()).await;
        return Ok((
            uid_validity,
            Vec::new(),
            Vec::new(),
            Some(FolderFlagSnapshot::default()),
        ));
    }

    let flag_snapshot = match (
        tokio::time::timeout(IO_TIMEOUT, session.uid_search("FLAGGED")).await,
        tokio::time::timeout(IO_TIMEOUT, session.uid_search("UNSEEN")).await,
    ) {
        (Ok(Ok(flagged_uids)), Ok(Ok(unseen_uids))) => Some(FolderFlagSnapshot {
            flagged_uids,
            unseen_uids,
        }),
        _ => None,
    };

    // 历史下载窗口：`SINCE` 只用来收窄本次拉取的邮件头，`live_uids` 保持全量。
    // 搜索失败时退回不减窗口（宁可多拉，不因窗口丢同步）。
    let window_uids = match since {
        Some(date) => {
            match tokio::time::timeout(IO_TIMEOUT, session.uid_search(&format!("SINCE {date}")))
                .await
            {
                Ok(Ok(found)) => Some(found),
                _ => None,
            }
        }
        None => None,
    };

    let mut target_uids =
        select_sync_uids(&live_uids, uid_validity, cached, flag_snapshot.is_some());
    if let Some(ref window) = window_uids {
        target_uids.retain(|uid| window.contains(uid));
    }
    let headers = fetch_headers_for_uids(&mut session, &target_uids).await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;

    Ok((uid_validity, headers, live_uids, flag_snapshot))
}

fn select_sync_uids(
    live: &[u32],
    validity: u32,
    cached: Option<(u32, &HashSet<u32>)>,
    flags_available: bool,
) -> Vec<u32> {
    let start = live.len().saturating_sub(MAX_INITIAL_FETCH);
    let Some((_, known)) =
        cached.filter(|(v, known)| *v == validity && *v != 0 && !known.is_empty())
    else {
        return live[start..].to_vec();
    };
    let min_known = known.iter().copied().min().unwrap_or(0);
    let mut selected: Vec<u32> = live
        .iter()
        .copied()
        .filter(|uid| *uid >= min_known && !known.contains(uid))
        .take(MAX_INITIAL_FETCH)
        .collect();
    for &uid in &live[start..] {
        if (!known.contains(&uid) || !flags_available) && !selected.contains(&uid) {
            selected.push(uid);
        }
    }
    selected
}

fn select_history_uids(live: &[u32], known: &HashSet<u32>, limit: usize) -> (Vec<u32>, bool) {
    let mut missing = live
        .iter()
        .rev()
        .copied()
        .filter(|uid| !known.contains(uid));
    let mut selected: Vec<u32> = missing.by_ref().take(limit.max(1)).collect();
    let more = missing.next().is_some();
    selected.reverse();
    (selected, more)
}

/// Fetch up to `limit` older message headers with `uid < before_uid` for `folder_path`.
/// Returns `(uid_validity, headers, live_uids, has_more_older)`.
pub async fn fetch_older_folder_headers(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    before_uid: u32,
    expected_validity: u32,
    limit: usize,
    uid_snapshot: &mut Option<(u32, Vec<u32>)>,
) -> Result<(u32, Vec<CachedHeaderInput>, bool), String> {
    fetch_older_folder_headers_with_known(
        account,
        password,
        folder_path,
        before_uid,
        expected_validity,
        limit,
        uid_snapshot,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_older_folder_headers_with_known(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    before_uid: u32,
    expected_validity: u32,
    limit: usize,
    uid_snapshot: &mut Option<(u32, Vec<u32>)>,
    known: Option<&HashSet<u32>>,
) -> Result<(u32, Vec<CachedHeaderInput>, bool), String> {
    let mut session = connect_imap(account, password).await?;
    // 任务四：历史批次跑在后台，每一步网络调用都必须有限超时，
    // 避免一次卡住的服务器响应占住单队列。
    let mailbox = tokio::time::timeout(IO_TIMEOUT, session.select(folder_path))
        .await
        .map_err(|_| format!("打开文件夹 {folder_path} 超时"))?
        .map_err(|e| format!("打开文件夹 {folder_path} 失败: {e}"))?;

    let uid_validity = mailbox.uid_validity.unwrap_or(1);
    if expected_validity != 0 && uid_validity != expected_validity {
        *uid_snapshot = None;
        return Err("UIDVALIDITY_CHANGED".to_string());
    }
    if uid_snapshot
        .as_ref()
        .is_none_or(|(validity, _)| *validity != uid_validity)
    {
        let uids_set = tokio::time::timeout(IO_TIMEOUT, session.uid_search("ALL"))
            .await
            .map_err(|_| "搜索邮件 UID 超时".to_string())?
            .map_err(|e| format!("搜索邮件 UID 失败: {e}"))?;
        let mut uids: Vec<u32> = uids_set.into_iter().collect();
        uids.sort_unstable();
        *uid_snapshot = Some((uid_validity, uids));
    }
    let live_uids = &uid_snapshot.as_ref().unwrap().1;

    let (target_uids, has_more) = if let Some(known) = known {
        select_history_uids(live_uids, known, limit)
    } else {
        let end_idx = live_uids.partition_point(|uid| *uid < before_uid);
        let start_idx = end_idx.saturating_sub(limit.max(1));
        (live_uids[start_idx..end_idx].to_vec(), start_idx > 0)
    };
    if target_uids.is_empty() {
        let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;
        return Ok((uid_validity, Vec::new(), false));
    }
    let headers = match tokio::time::timeout(
        IO_TIMEOUT,
        fetch_headers_for_uids(&mut session, &target_uids),
    )
    .await
    {
        Ok(Ok(headers)) => headers,
        result => {
            *uid_snapshot = None;
            return Err(match result {
                Ok(Err(e)) => e,
                Err(_) => format!("拉取历史邮件头超时 ({folder_path})"),
                Ok(Ok(_)) => unreachable!(),
            });
        }
    };
    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;

    Ok((uid_validity, headers, has_more))
}

/// 批量读取有体积上限的 MIME 内容用于本地搜索：在同一个 IMAP 会话内抓取
/// `uids` 一批（最多 10 封）邮件正文并统一提取文本后登出，避免逐封重建
/// TCP+TLS 连接触发服务器频控。返回 `(uid, 索引文本, 纯文本正文, HTML 正文)`，
/// 超过体积上限的邮件文本为空，供服务器搜索覆盖。
pub async fn fetch_index_texts_batch(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uids: &[u32],
    expected_validity: u32,
) -> Result<Vec<(u32, String, Option<FetchedMessageBody>)>, String> {
    const MAX_BYTES: usize = 262_144;
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let mut session = connect_imap(account, password).await?;
    let mailbox = tokio::time::timeout(IO_TIMEOUT, session.select(folder_path))
        .await
        .map_err(|_| "打开索引文件夹超时".to_string())?
        .map_err(|e| format!("打开索引文件夹失败: {e}"))?;
    if expected_validity != 0 && mailbox.uid_validity.unwrap_or(1) != expected_validity {
        return Err("UIDVALIDITY_CHANGED".to_string());
    }
    let uid_set = uids
        .iter()
        .map(|uid| uid.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let fetched = tokio::time::timeout(IO_TIMEOUT, async {
        let mut stream = session
            .uid_fetch(uid_set, "(BODY.PEEK[]<0.262145>)")
            .await
            .map_err(|e| format!("拉取索引正文失败: {e}"))?;
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            let fetch = item.map_err(|e| format!("读取索引正文失败: {e}"))?;
            let Some(uid) = fetch.uid else { continue };
            let Some(body) = fetch.body() else { continue };
            out.push((uid, body.to_vec()));
        }
        Ok::<Vec<(u32, Vec<u8>)>, String>(out)
    })
    .await
    .map_err(|_| "拉取索引正文超时".to_string())??;
    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;

    let trusted_receivers =
        crate::verify::trusted_receiver_domains(&crate::verify::account_receiver_domains(account));
    Ok(fetched
        .into_iter()
        .map(|(uid, bytes)| {
            index_batch_entry_from_bytes(uid, &bytes, MAX_BYTES, &trusted_receivers)
        })
        .collect())
}

fn index_batch_entry_from_bytes(
    uid: u32,
    bytes: &[u8],
    max_bytes: usize,
    trusted_receivers: &[String],
) -> (u32, String, Option<FetchedMessageBody>) {
    if bytes.len() <= max_bytes {
        if crate::pgp::is_pgp_protected_candidate("", Some(bytes)) {
            return (uid, String::new(), None);
        }
        if let Ok(full) = parse_rfc822_message(bytes, trusted_receivers) {
            if crate::pgp::is_pgp_protected_candidate(&full.body_text, Some(bytes)) {
                return (uid, String::new(), None);
            }
            let index_text = if !full.body_text.is_empty() && full.body_text != "(此邮件无可读正文)"
            {
                full.body_text.clone()
            } else if let Some(ref html) = full.body_html {
                html_to_readable_text(html)
            } else {
                String::new()
            };
            return (uid, index_text, Some(full));
        }
    }
    (uid, String::new(), None)
}

/// 将单封邮件的 MIME 字节转换为 `(索引文本, 纯文本正文, HTML 正文)`。
/// 超过 `max_bytes` 或无法解析时全部返回空，供服务器搜索覆盖。
#[cfg_attr(not(test), allow(dead_code))]
fn index_parts_from_mime(
    bytes: &[u8],
    max_bytes: usize,
) -> (String, Option<String>, Option<String>) {
    if bytes.len() > max_bytes {
        return (String::new(), None, None);
    }
    let Some(parsed) = MessageParser::default().parse(bytes) else {
        return (String::new(), None, None);
    };
    let text = parsed.body_text(0).map(|t| t.into_owned());
    let html = parsed.body_html(0).map(|h| h.into_owned());
    let index_text = match (&text, &html) {
        (Some(t), _) => t.clone(),
        (None, Some(h)) => html_to_readable_text(h),
        (None, None) => String::new(),
    };
    (index_text, text, html)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlannedBodyPart {
    section: String,
    mime_type: String,
    charset: Option<String>,
    transfer_encoding: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlannedInlineCid {
    section: String,
    cid: String,
    mime_type: String,
    transfer_encoding: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlannedAttachment {
    section: String,
    filename: String,
    mime_type: String,
    estimated_size: usize,
    transfer_encoding: String,
    download_now: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct BodyStructureFetchPlan {
    body_parts: Vec<PlannedBodyPart>,
    inline_cids: Vec<PlannedInlineCid>,
    attachments: Vec<PlannedAttachment>,
    is_pgp_mime: bool,
}

impl BodyStructureFetchPlan {
    fn has_deferred_attachments(&self) -> bool {
        self.attachments.iter().any(|a| !a.download_now)
    }
}

fn estimated_decoded_size(
    common: &BodyContentCommon<'_>,
    other: &BodyContentSinglePart<'_>,
) -> usize {
    if let Some(size) = common
        .disposition
        .as_ref()
        .and_then(|d| body_param_value(&d.params, "size"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&s| s > 0)
    {
        return size;
    }
    let octets = other.octets as usize;
    match other.transfer_encoding {
        ContentEncoding::Base64 => {
            // Base64 按 RFC 2045 每 76 字符插入一对 `\r\n`（约占 2/78）。
            let effective = octets.saturating_sub((octets / 78) * 2);
            effective / 4 * 3
        }
        _ => octets,
    }
}

fn encoding_str(enc: &ContentEncoding<'_>) -> String {
    match enc {
        ContentEncoding::SevenBit => "7bit".to_string(),
        ContentEncoding::EightBit => "8bit".to_string(),
        ContentEncoding::Binary => "binary".to_string(),
        ContentEncoding::Base64 => "base64".to_string(),
        ContentEncoding::QuotedPrintable => "quoted-printable".to_string(),
        ContentEncoding::Other(s) => s.to_string(),
    }
}

fn decode_mime_param(raw: &str) -> String {
    let cleaned = raw.replace(['\r', '\n'], "").trim().to_string();
    if !cleaned.contains("=?") {
        return cleaned;
    }
    let synthetic = format!("Subject: {cleaned}\r\n\r\n");
    MessageParser::default()
        .parse(synthetic.as_bytes())
        .and_then(|msg| msg.subject().map(str::to_string))
        .unwrap_or(cleaned)
}

fn body_param_value(params: &BodyParams<'_>, key: &str) -> Option<String> {
    params.as_ref()?.iter().find_map(|(k, v)| {
        k.eq_ignore_ascii_case(key)
            .then(|| decode_mime_param(v.as_ref()))
            .filter(|s| !s.is_empty())
    })
}

fn percent_decode_bytes(raw: &str) -> Vec<u8> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn decode_charset_octets(bytes: &[u8], charset: Option<&str>) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let use_utf8 = charset.is_none_or(|cs| {
        let c = cs.trim();
        c.is_empty() || c.eq_ignore_ascii_case("utf-8") || c.eq_ignore_ascii_case("us-ascii")
    });
    let text = if use_utf8 {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        decode_text_section(b64.as_bytes(), "text/plain", charset, "base64", false)
            .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
    };
    text.replace(['\r', '\n'], "").trim().to_string()
}

fn decode_rfc2231_param(params: &BodyParams<'_>, base_key: &str) -> Option<String> {
    let list = params.as_ref()?;
    let prefix = format!("{base_key}*");
    let mut segments: Vec<(usize, bool, &str)> = Vec::new();
    for (k, v) in list {
        let raw_k = k.as_ref();
        if raw_k.len() <= prefix.len()
            || !raw_k
                .as_bytes()
                .get(..prefix.len())
                .is_some_and(|b| b.eq_ignore_ascii_case(prefix.as_bytes()))
        {
            continue;
        }
        let Some(suffix) = raw_k.get(prefix.len()..) else {
            continue;
        };
        let (digits, encoded) = match suffix.strip_suffix('*') {
            Some(d) => (d, true),
            None => (suffix, false),
        };
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(idx) = digits.parse::<usize>() {
                segments.push((idx, encoded, v.as_ref()));
            }
        }
    }
    if !segments.is_empty() {
        segments.sort_by_key(|(idx, _, _)| *idx);
        let mut charset: Option<String> = None;
        let mut octets: Vec<u8> = Vec::new();
        for (pos, (_idx, encoded, val)) in segments.into_iter().enumerate() {
            if encoded {
                let raw_part = if pos == 0 {
                    let mut parts = val.splitn(3, '\'');
                    match (parts.next(), parts.next(), parts.next()) {
                        (Some(cs), Some(_lang), Some(rest)) => {
                            let cs = cs.trim();
                            if !cs.is_empty() {
                                charset = Some(cs.to_string());
                            }
                            rest
                        }
                        _ => val,
                    }
                } else {
                    val
                };
                octets.extend_from_slice(&percent_decode_bytes(raw_part));
            } else {
                octets.extend_from_slice(val.as_bytes());
            }
        }
        let decoded = decode_charset_octets(&octets, charset.as_deref());
        if !decoded.is_empty() {
            return Some(decoded);
        }
    }

    if let Some((_, v)) = list
        .iter()
        .find(|(k, _)| k.as_ref().eq_ignore_ascii_case(&prefix))
    {
        let val = v.as_ref();
        let mut parts = val.splitn(3, '\'');
        let (charset, rest) = match (parts.next(), parts.next(), parts.next()) {
            (Some(cs), Some(_lang), Some(rest)) => {
                let cs = cs.trim();
                ((!cs.is_empty()).then_some(cs), rest)
            }
            _ => (None, val),
        };
        let octets = percent_decode_bytes(rest);
        let decoded = decode_charset_octets(&octets, charset);
        if !decoded.is_empty() {
            return Some(decoded);
        }
    }

    body_param_value(params, base_key)
}

fn extract_bs_filename(
    common: &BodyContentCommon<'_>,
    fallback_idx: usize,
    default_ext: &str,
) -> String {
    common
        .disposition
        .as_ref()
        .and_then(|d| decode_rfc2231_param(&d.params, "filename"))
        .or_else(|| decode_rfc2231_param(&common.ty.params, "name"))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("attachment-{fallback_idx}{default_ext}"))
}

fn plan_bodystructure_fetch(bs: &BodyStructure<'_>) -> BodyStructureFetchPlan {
    fn walk(bs: &BodyStructure<'_>, section: &str, plan: &mut BodyStructureFetchPlan) {
        match bs {
            BodyStructure::Multipart { bodies, .. } => {
                for (i, child) in bodies.iter().enumerate() {
                    let child_section = if section.is_empty() {
                        format!("{}", i + 1)
                    } else {
                        format!("{section}.{}", i + 1)
                    };
                    walk(child, &child_section, plan);
                }
            }
            BodyStructure::Text { common, other, .. } => {
                let is_att_disp = common
                    .disposition
                    .as_ref()
                    .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
                let is_plain = common.ty.ty.eq_ignore_ascii_case("text")
                    && common.ty.subtype.eq_ignore_ascii_case("plain");
                let is_html = common.ty.ty.eq_ignore_ascii_case("text")
                    && common.ty.subtype.eq_ignore_ascii_case("html");
                let is_calendar = common.ty.ty.eq_ignore_ascii_case("text")
                    && common.ty.subtype.eq_ignore_ascii_case("calendar");
                let mime_type = format!(
                    "{}/{}",
                    common.ty.ty.to_ascii_lowercase(),
                    common.ty.subtype.to_ascii_lowercase()
                );

                if !is_att_disp && (is_plain || is_html) && !is_calendar {
                    plan.body_parts.push(PlannedBodyPart {
                        section: section.to_string(),
                        mime_type,
                        charset: body_param_value(&common.ty.params, "charset"),
                        transfer_encoding: encoding_str(&other.transfer_encoding),
                    });
                } else if is_att_disp || is_calendar {
                    let size = estimated_decoded_size(common, other);
                    let default_ext = if is_calendar { ".ics" } else { ".txt" };
                    let filename =
                        extract_bs_filename(common, plan.attachments.len() + 1, default_ext);
                    plan.attachments.push(PlannedAttachment {
                        section: section.to_string(),
                        filename,
                        mime_type,
                        estimated_size: size,
                        transfer_encoding: encoding_str(&other.transfer_encoding),
                        download_now: size <= AUTO_CACHE_ATTACHMENT_MAX_BYTES,
                    });
                }
            }
            BodyStructure::Basic { common, other, .. }
            | BodyStructure::Message { common, other, .. } => {
                let mime_type = format!(
                    "{}/{}",
                    common.ty.ty.to_ascii_lowercase(),
                    common.ty.subtype.to_ascii_lowercase()
                );
                if mime_type == "message/disposition-notification" {
                    return;
                }
                let is_att_disp = common
                    .disposition
                    .as_ref()
                    .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
                let is_image = common.ty.ty.eq_ignore_ascii_case("image");
                let cid = other
                    .id
                    .as_deref()
                    .map(str::trim)
                    .map(|s| {
                        s.trim_matches(|c| c == '<' || c == '>')
                            .to_ascii_lowercase()
                    })
                    .filter(|s| !s.is_empty());
                let size = estimated_decoded_size(common, other);

                if let Some(cid) = cid {
                    if !is_att_disp && (is_image || mime_type == "application/octet-stream") {
                        if size <= MAX_INLINE_CID_BYTES {
                            plan.inline_cids.push(PlannedInlineCid {
                                section: section.to_string(),
                                cid,
                                mime_type,
                                transfer_encoding: encoding_str(&other.transfer_encoding),
                            });
                        }
                        return;
                    }
                }

                let default_ext = match mime_type.as_str() {
                    "message/rfc822" => ".eml",
                    _ => ".bin",
                };
                let filename = extract_bs_filename(common, plan.attachments.len() + 1, default_ext);
                plan.attachments.push(PlannedAttachment {
                    section: section.to_string(),
                    filename,
                    mime_type,
                    estimated_size: size,
                    transfer_encoding: encoding_str(&other.transfer_encoding),
                    download_now: size <= AUTO_CACHE_ATTACHMENT_MAX_BYTES,
                });
            }
        }
    }

    let mut plan = BodyStructureFetchPlan::default();
    if let BodyStructure::Multipart { common, .. } = bs {
        if common.ty.ty.eq_ignore_ascii_case("multipart") {
            let proto = body_param_value(&common.ty.params, "protocol")
                .map(|p| p.trim().trim_matches('"').trim().to_ascii_lowercase());
            let is_encrypted = common.ty.subtype.eq_ignore_ascii_case("encrypted")
                && proto
                    .as_deref()
                    .is_none_or(|p| p == "application/pgp-encrypted");
            let is_signed = common.ty.subtype.eq_ignore_ascii_case("signed")
                && proto
                    .as_deref()
                    .is_none_or(|p| p == "application/pgp-signature");
            if is_encrypted || is_signed {
                plan.is_pgp_mime = true;
            }
        }
    }
    let root_section = if matches!(bs, BodyStructure::Multipart { .. }) {
        ""
    } else {
        "1"
    };
    walk(bs, root_section, &mut plan);
    if !plan.is_pgp_mime
        && matches!(
            bs,
            BodyStructure::Multipart { common, .. }
                if common.ty.ty.eq_ignore_ascii_case("multipart")
                    && common.ty.subtype.eq_ignore_ascii_case("mixed")
        )
        && plan.attachments.iter().any(|a| {
            a.mime_type
                .eq_ignore_ascii_case("application/pgp-encrypted")
        })
    {
        plan.is_pgp_mime = true;
    }
    plan
}

fn section_path_for(section: &str) -> Option<SectionPath> {
    let nums: Option<Vec<u32>> = section
        .trim()
        .split('.')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<u32>().ok())
        .collect();
    let nums = nums?;
    if nums.is_empty() {
        None
    } else {
        Some(SectionPath::Part(nums, None))
    }
}

fn decode_text_section(
    raw: &[u8],
    mime_type: &str,
    charset: Option<&str>,
    transfer_encoding: &str,
    is_html: bool,
) -> Option<String> {
    let mut mime_bytes = Vec::with_capacity(raw.len() + 128);
    let safe_ct = mime_type.replace(['\r', '\n'], "");
    if let Some(cs) = charset.filter(|s| !s.trim().is_empty()) {
        let safe_cs = cs.replace(['\r', '\n', '"'], "");
        mime_bytes.extend_from_slice(
            format!("Content-Type: {safe_ct}; charset=\"{safe_cs}\"\r\n").as_bytes(),
        );
    } else {
        mime_bytes.extend_from_slice(format!("Content-Type: {safe_ct}\r\n").as_bytes());
    }
    if !transfer_encoding.trim().is_empty() {
        let safe_te = transfer_encoding.replace(['\r', '\n'], "");
        mime_bytes
            .extend_from_slice(format!("Content-Transfer-Encoding: {safe_te}\r\n").as_bytes());
    }
    mime_bytes.extend_from_slice(b"\r\n");
    mime_bytes.extend_from_slice(raw);

    let parsed = MessageParser::default().parse(&mime_bytes)?;
    if is_html {
        parsed.body_html(0).map(|h| h.into_owned())
    } else {
        parsed.body_text(0).map(|t| t.into_owned())
    }
}

fn decode_binary_section(raw: &[u8], mime_type: &str, transfer_encoding: &str) -> Vec<u8> {
    let enc = transfer_encoding.trim().to_ascii_lowercase();
    if enc.is_empty() || matches!(enc.as_str(), "7bit" | "8bit" | "binary") {
        return raw.to_vec();
    }
    let mut mime_bytes = Vec::with_capacity(raw.len() + 128);
    let safe_ct = mime_type.replace(['\r', '\n'], "");
    let safe_te = transfer_encoding.replace(['\r', '\n'], "");
    mime_bytes.extend_from_slice(
        format!("Content-Type: {safe_ct}\r\nContent-Transfer-Encoding: {safe_te}\r\n\r\n")
            .as_bytes(),
    );
    mime_bytes.extend_from_slice(raw);
    MessageParser::default()
        .parse(&mime_bytes)
        .and_then(|parsed| parsed.parts.first().map(|p| p.contents().to_vec()))
        .filter(|bytes| !bytes.is_empty() || raw.is_empty())
        .unwrap_or_else(|| raw.to_vec())
}

/// 只拉分段正文时额外请求的信头字段：一键退订、发件人校验结论、已读回执请求
/// （含 Message-ID）与仿冒判定所需的 From / Reply-To。
const PARTIAL_FETCH_HEADER_FIELDS: &str = "BODY.PEEK[HEADER.FIELDS (FROM MESSAGE-ID LIST-UNSUBSCRIBE LIST-UNSUBSCRIBE-POST AUTHENTICATION-RESULTS DISPOSITION-NOTIFICATION-TO RETURN-PATH ORIGINAL-RECIPIENT REPLY-TO)]";

#[derive(Default)]
struct ParsedHeaderMetadata {
    unsubscribe_url: Option<String>,
    unsubscribe_one_click: bool,
    auth_results: Option<String>,
    receipt: Option<ReceiptRequest>,
    sender_check: Option<crate::verify::SenderCheck>,
    fallback_from: Option<String>,
}

fn parse_header_metadata(
    header_bytes: &[u8],
    trusted_receivers: &[String],
) -> ParsedHeaderMetadata {
    if header_bytes.is_empty() {
        return ParsedHeaderMetadata::default();
    }
    let mut msg_bytes = Vec::with_capacity(header_bytes.len() + 4);
    msg_bytes.extend_from_slice(header_bytes);
    if !header_bytes.ends_with(b"\r\n\r\n") {
        msg_bytes.extend_from_slice(b"\r\n\r\n");
    }
    let Some(parsed) = MessageParser::default().parse(&msg_bytes) else {
        return ParsedHeaderMetadata::default();
    };
    let unsubscribe_url =
        raw_header_value(parsed.header_raw("List-Unsubscribe").unwrap_or_default())
            .and_then(crate::cache::extract_unsubscribe_url);
    let unsubscribe_one_click = raw_header_value(
        parsed
            .header_raw("List-Unsubscribe-Post")
            .unwrap_or_default(),
    )
    .map(crate::cache::is_one_click_post)
    .unwrap_or(false);
    let auth_results = raw_header_value(
        parsed
            .header_raw("Authentication-Results")
            .unwrap_or_default(),
    )
    .map(str::to_string)
    .filter(|v| !v.is_empty());
    let receipt = crate::receipt::detect(&parsed);
    // 发件人仿冒判定：与回执共用同一套原始信头提取，抓取时算好随正文落库。
    let sender_check = Some(crate::verify::check_headers(
        &crate::verify::headers_from_message(&parsed),
        trusted_receivers,
    ));
    let fallback_from = parsed
        .from()
        .and_then(|addrs| addrs.first())
        .and_then(|addr| addr.address())
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty());
    ParsedHeaderMetadata {
        unsubscribe_url,
        unsubscribe_one_click,
        auth_results,
        receipt,
        sender_check,
        fallback_from,
    }
}

/// Parse complete RFC 822 message bytes into [`FetchedMessageBody`], caching all
/// attachments within the payload.
pub(crate) fn parse_rfc822_message(
    bytes: &[u8],
    trusted_receivers: &[String],
) -> Result<FetchedMessageBody, String> {
    let parsed = MessageParser::default()
        .parse(bytes)
        .ok_or_else(|| "解析邮件 MIME 内容失败".to_string())?;

    let body_html = parsed
        .body_html(0)
        .map(|h| crate::mime::resolve_cid_inline_images(&parsed, h.into_owned()));
    let body_text = if let Some(text) = parsed.body_text(0) {
        text.into_owned()
    } else if let Some(ref html) = body_html {
        html_to_readable_text(html)
    } else {
        "(此邮件无可读正文)".to_string()
    };

    let mut attachments = Vec::new();
    for att in parsed.attachments() {
        let filename = att
            .attachment_name()
            .unwrap_or("attachment.bin")
            .to_string();
        let mime_type = att
            .content_type()
            .map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());
        attachments.push(CachedAttachmentInput::downloaded(
            filename,
            mime_type,
            att.contents().to_vec(),
        ));
    }

    let unsubscribe_url =
        raw_header_value(parsed.header_raw("List-Unsubscribe").unwrap_or_default())
            .and_then(crate::cache::extract_unsubscribe_url);
    let unsubscribe_one_click = raw_header_value(
        parsed
            .header_raw("List-Unsubscribe-Post")
            .unwrap_or_default(),
    )
    .map(crate::cache::is_one_click_post)
    .unwrap_or(false);
    let auth_results = raw_header_value(
        parsed
            .header_raw("Authentication-Results")
            .unwrap_or_default(),
    )
    .map(str::to_string)
    .filter(|v| !v.is_empty());
    let receipt = crate::receipt::detect(&parsed);
    let sender_check = Some(crate::verify::check_headers(
        &crate::verify::headers_from_message(&parsed),
        trusted_receivers,
    ));

    Ok(FetchedMessageBody {
        body_text,
        body_html,
        attachments,
        unsubscribe_url,
        unsubscribe_one_click,
        auth_results,
        receipt,
        sender_check,
        pgp_status: None,
    })
}

/// Fetch message body and auto-cached attachments for `uid` in `folder_path` using
/// `BODY.PEEK` so server `\Seen` flags are only updated explicitly by `SetSeen`.
///
/// `pgp_decrypt` 来自全局 OpenPGP 偏好：命中 PGP/MIME 或内联 armor 且开关开启时，
/// 调用本机 GnuPG 解密/验签并把结果写入 `FetchedMessageBody::pgp_status`。
pub async fn fetch_message_body(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    pgp_decrypt: bool,
    expected_uid_validity: Option<u32>,
) -> Result<FetchedMessageBody, String> {
    fetch_message_body_with_passphrase(
        account,
        password,
        folder_path,
        uid,
        pgp_decrypt,
        expected_uid_validity,
        None,
    )
    .await
}

/// 带瞬时 OpenPGP 私钥口令的正文与自动附件抓取（使用 `BODY.PEEK`）。
pub async fn fetch_message_body_with_passphrase(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    pgp_decrypt: bool,
    expected_uid_validity: Option<u32>,
    pgp_passphrase: Option<&str>,
) -> Result<FetchedMessageBody, String> {
    let trusted_receivers =
        crate::verify::trusted_receiver_domains(&crate::verify::account_receiver_domains(account));
    let mut session = connect_imap(account, password).await?;
    let mailbox = imap_timeout_with(
        BODY_FETCH_TIMEOUT,
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    verify_uid_validity(&mailbox, expected_uid_validity)?;

    // 先查 RFC822.SIZE + BODYSTRUCTURE：<= 2 MB 时整封拉取更省往返；
    // > 2 MB 时仅拉正文、内联图与 <= 2 MB 小附件，大附件只存元数据，点击时再按需下载。
    let probe = tokio::time::timeout(IO_TIMEOUT, async {
        let mut fetches = session
            .uid_fetch(uid.to_string(), "(RFC822.SIZE BODYSTRUCTURE)")
            .await
            .map_err(|e| format!("探测邮件结构失败 (UID {uid}): {e}"))?;
        let mut size_opt: Option<u32> = None;
        let mut plan_opt: Option<BodyStructureFetchPlan> = None;
        while let Some(fetch_res) = fetches.next().await {
            if let Ok(fetch) = fetch_res {
                if size_opt.is_none() {
                    size_opt = fetch.size;
                }
                if plan_opt.is_none() {
                    if let Some(bs) = fetch.bodystructure() {
                        plan_opt = Some(plan_bodystructure_fetch(bs));
                    }
                }
            }
        }
        Ok::<(Option<u32>, Option<BodyStructureFetchPlan>), String>((size_opt, plan_opt))
    })
    .await;

    let (size_opt, plan_opt) = match probe {
        Ok(Ok(pair)) => pair,
        _ => (None, None),
    };

    let fetch_full = size_opt.is_some_and(|s| (s as usize) <= AUTO_CACHE_ATTACHMENT_MAX_BYTES)
        || plan_opt
            .as_ref()
            .is_none_or(|p| p.body_parts.is_empty() || !p.has_deferred_attachments())
        || (plan_opt.as_ref().is_some_and(|p| p.is_pgp_mime)
            && size_opt.is_none_or(|s| (s as usize) <= crate::pgp::MAX_PGP_PAYLOAD_BYTES));

    if !fetch_full {
        if let Some(plan) = plan_opt {
            let mut body_and_att_items: Vec<String> = Vec::new();
            let mut seen_sections: HashSet<String> = HashSet::new();
            for s in plan
                .body_parts
                .iter()
                .map(|p| p.section.as_str())
                .chain(plan.inline_cids.iter().map(|c| c.section.as_str()))
                .chain(
                    plan.attachments
                        .iter()
                        .filter(|a| a.download_now)
                        .map(|a| a.section.as_str()),
                )
            {
                if seen_sections.insert(s.to_string()) {
                    body_and_att_items.push(format!("BODY.PEEK[{s}]"));
                }
            }
            let mut items_with_headers = vec![PARTIAL_FETCH_HEADER_FIELDS.to_string()];
            items_with_headers.extend(body_and_att_items.iter().cloned());

            let fetch_has_any_body = |fetches: &[async_imap::types::Fetch]| -> bool {
                plan.body_parts.iter().any(|bp| {
                    fetches.iter().any(|f| {
                        section_path_for(&bp.section)
                            .and_then(|path| f.section(&path))
                            .or_else(|| (bp.section == "1").then(|| f.text()).flatten())
                            .is_some()
                    })
                })
            };

            let mut fetches = uid_fetch_sections(&mut session, uid, &items_with_headers)
                .await
                .ok()
                .unwrap_or_default();
            if !fetch_has_any_body(&fetches) {
                // 部分 IMAP 服务器不支持在复合 FETCH 中混合 HEADER.FIELDS 与分段路径，
                // 先降级为纯正文/内联图/小附件分段请求，避免直接整封下载数十 MB 邮件。
                if let Ok(plain_fetches) =
                    uid_fetch_sections(&mut session, uid, &body_and_att_items).await
                {
                    fetches = plain_fetches;
                }
            }

            if !fetches.is_empty() {
                let find_section = |section: &str| -> Option<&[u8]> {
                    let path = section_path_for(section);
                    fetches.iter().find_map(|f| {
                        path.as_ref()
                            .and_then(|p| f.section(p))
                            .or_else(|| (section == "1").then(|| f.text()).flatten())
                    })
                };
                let header_bytes = fetches.iter().find_map(|f| f.header()).unwrap_or(&[]);

                let mut plain_text: Option<String> = None;
                let mut html_body: Option<String> = None;
                for part in &plan.body_parts {
                    let Some(raw) = find_section(&part.section) else {
                        continue;
                    };
                    let is_html = part.mime_type == "text/html";
                    let decoded = decode_text_section(
                        raw,
                        &part.mime_type,
                        part.charset.as_deref(),
                        &part.transfer_encoding,
                        is_html,
                    );
                    if let Some(content) = decoded {
                        if is_html && html_body.is_none() {
                            html_body = Some(content);
                        } else if !is_html && plain_text.is_none() {
                            plain_text = Some(content);
                        }
                    }
                }

                if plain_text.is_some() || html_body.is_some() {
                    let mut cid_map: HashMap<String, String> = HashMap::new();
                    for inline in &plan.inline_cids {
                        let Some(raw) = find_section(&inline.section) else {
                            continue;
                        };
                        let bytes = decode_binary_section(
                            raw,
                            &inline.mime_type,
                            &inline.transfer_encoding,
                        );
                        if bytes.is_empty() {
                            continue;
                        }
                        use base64::Engine as _;
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        cid_map.insert(
                            inline.cid.clone(),
                            format!("data:{};base64,{b64}", inline.mime_type),
                        );
                    }
                    let body_html = html_body.map(|h| crate::mime::replace_cid_urls(h, &cid_map));
                    let body_text = if let Some(text) = plain_text {
                        text
                    } else if let Some(ref html) = body_html {
                        html_to_readable_text(html)
                    } else {
                        "(此邮件无可读正文)".to_string()
                    };

                    let mut attachments = Vec::with_capacity(plan.attachments.len());
                    for att in &plan.attachments {
                        if att.download_now {
                            if let Some(raw) = find_section(&att.section) {
                                let bytes = decode_binary_section(
                                    raw,
                                    &att.mime_type,
                                    &att.transfer_encoding,
                                );
                                attachments.push(CachedAttachmentInput::downloaded(
                                    att.filename.clone(),
                                    att.mime_type.clone(),
                                    bytes,
                                ));
                                continue;
                            }
                        }
                        attachments.push(CachedAttachmentInput {
                            filename: att.filename.clone(),
                            mime_type: att.mime_type.clone(),
                            size_bytes: att.estimated_size,
                            content: None,
                            remote_part: att.section.clone(),
                            transfer_encoding: att.transfer_encoding.clone(),
                        });
                    }

                    let ParsedHeaderMetadata {
                        unsubscribe_url,
                        unsubscribe_one_click,
                        auth_results,
                        receipt,
                        sender_check,
                        fallback_from,
                    } = parse_header_metadata(header_bytes, &trusted_receivers);
                    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;
                    let mut fetched = FetchedMessageBody {
                        body_text,
                        body_html,
                        attachments,
                        unsubscribe_url,
                        unsubscribe_one_click,
                        auth_results,
                        receipt,
                        sender_check,
                        pgp_status: None,
                    };
                    // 按段拉取拿不到完整原文，传入信头提取的发件人地址供内联 PGP 校验身份。
                    crate::pgp::apply_inbound_with_sender_and_passphrase_async(
                        &mut fetched,
                        None,
                        fallback_from.as_deref(),
                        pgp_decrypt,
                        pgp_passphrase,
                    )
                    .await;
                    return Ok(fetched);
                }
            }
        }
    }

    // 回退路径（<= 2 MB 小邮件、无 BODYSTRUCTURE 或按段拉取未解析出正文）：整封 PEEK 拉取。
    let raw_body = tokio::time::timeout(BODY_FETCH_TIMEOUT, async {
        let mut fetches = session
            .uid_fetch(uid.to_string(), "BODY.PEEK[]")
            .await
            .map_err(|e| format!("拉取邮件正文失败 (UID {uid}): {e}"))?;
        let mut raw_body: Option<Vec<u8>> = None;
        while let Some(fetch_res) = fetches.next().await {
            if let Ok(fetch) = fetch_res {
                if let Some(body) = fetch.body() {
                    raw_body = Some(body.to_vec());
                    break;
                }
            }
        }
        Ok::<Option<Vec<u8>>, String>(raw_body)
    })
    .await
    .map_err(|_| format!("拉取邮件正文超时 (UID {uid})"))??;
    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;

    let bytes = raw_body.ok_or_else(|| format!("服务器未返回 UID {uid} 的邮件内容"))?;
    let mut fetched = parse_rfc822_message(&bytes, &trusted_receivers)?;
    // 有完整原文：PGP/MIME（multipart/encrypted）与内联 armor 都能检测。
    crate::pgp::apply_inbound_with_sender_and_passphrase_async(
        &mut fetched,
        Some(&bytes),
        None,
        pgp_decrypt,
        pgp_passphrase,
    )
    .await;
    Ok(fetched)
}

/// On-demand download of a single MIME attachment section via `BODY.PEEK[{section}]`,
/// falling back to `BODY.PEEK[]` filename matching when the section fetch fails.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_attachment_section(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    section: &str,
    transfer_encoding: &str,
    fallback_filename: &str,
    expected_uid_validity: Option<u32>,
) -> Result<Vec<u8>, String> {
    let mut session = connect_imap(account, password).await?;
    let mailbox = imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    verify_uid_validity(&mailbox, expected_uid_validity)?;

    if !section.trim().is_empty() {
        if let Some(target_path) = section_path_for(section) {
            let query = format!("BODY.PEEK[{section}]");
            let fetched = tokio::time::timeout(ATTACHMENT_FETCH_TIMEOUT, async {
                let mut fetches = session
                    .uid_fetch(uid.to_string(), &query)
                    .await
                    .map_err(|e| format!("按段下载附件失败 (UID {uid}, section {section}): {e}"))?;
                let mut bytes_opt: Option<Vec<u8>> = None;
                while let Some(fetch_res) = fetches.next().await {
                    if let Ok(fetch) = fetch_res {
                        if let Some(raw) = fetch.section(&target_path) {
                            bytes_opt = Some(raw.to_vec());
                            break;
                        }
                    }
                }
                Ok::<Option<Vec<u8>>, String>(bytes_opt)
            })
            .await;

            if let Ok(Ok(Some(raw))) = fetched {
                let decoded =
                    decode_binary_section(&raw, "application/octet-stream", transfer_encoding);
                let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;
                return Ok(decoded);
            }
        }
    }

    let raw_full = tokio::time::timeout(ATTACHMENT_FETCH_TIMEOUT, async {
        let mut fetches = session
            .uid_fetch(uid.to_string(), "BODY.PEEK[]")
            .await
            .map_err(|e| format!("整封下载附件失败 (UID {uid}): {e}"))?;
        let mut raw_body: Option<Vec<u8>> = None;
        while let Some(fetch_res) = fetches.next().await {
            if let Ok(fetch) = fetch_res {
                if let Some(body) = fetch.body() {
                    raw_body = Some(body.to_vec());
                    break;
                }
            }
        }
        Ok::<Option<Vec<u8>>, String>(raw_body)
    })
    .await
    .map_err(|_| format!("下载附件超时 (UID {uid})"))??;
    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;

    let bytes = raw_full.ok_or_else(|| format!("服务器未返回 UID {uid} 的邮件内容"))?;
    let parsed = MessageParser::default()
        .parse(&bytes)
        .ok_or_else(|| "解析附件所属 MIME 邮件失败".to_string())?;
    select_fallback_attachment(&parsed, fallback_filename)
        .ok_or_else(|| format!("未在邮件 UID {uid} 中找到附件 {fallback_filename}"))
}

async fn uid_fetch_sections(
    session: &mut ImapSession,
    uid: u32,
    items: &[String],
) -> Result<Vec<async_imap::types::Fetch>, String> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let query = format!("({})", items.join(" "));
    tokio::time::timeout(BODY_FETCH_TIMEOUT, async {
        let mut fetches = session
            .uid_fetch(uid.to_string(), &query)
            .await
            .map_err(|e| format!("按段拉取邮件正文失败 (UID {uid}): {e}"))?;
        let mut collected = Vec::new();
        while let Some(item) = fetches.next().await {
            if let Ok(fetch) = item {
                collected.push(fetch);
            }
        }
        Ok::<Vec<async_imap::types::Fetch>, String>(collected)
    })
    .await
    .map_err(|_| format!("按段拉取邮件正文超时 (UID {uid})"))?
}

fn select_fallback_attachment(
    parsed: &mail_parser::Message<'_>,
    fallback_filename: &str,
) -> Option<Vec<u8>> {
    let all_atts: Vec<_> = parsed.attachments().collect();
    if let Some(found) = all_atts
        .iter()
        .find(|att| att.attachment_name() == Some(fallback_filename))
    {
        return Some(found.contents().to_vec());
    }
    let target_trim = fallback_filename.trim();
    if let Some(found) = all_atts.iter().find(|att| {
        att.attachment_name()
            .is_some_and(|name| name.trim().eq_ignore_ascii_case(target_trim))
    }) {
        return Some(found.contents().to_vec());
    }
    let target_sanitized = crate::cache::sanitize_filename(fallback_filename);
    if let Some(found) = all_atts.iter().find(|att| {
        att.attachment_name().is_some_and(|name| {
            crate::cache::sanitize_filename(name).eq_ignore_ascii_case(&target_sanitized)
        })
    }) {
        return Some(found.contents().to_vec());
    }
    if all_atts.len() == 1 {
        return Some(all_atts[0].contents().to_vec());
    }
    None
}

/// 从原始头字段文本（含 `字段名:` 前缀）中剥出值部分。
fn raw_header_value(raw: &str) -> Option<&str> {
    let idx = raw.find(':')?;
    Some(raw[idx + 1..].trim())
}

/// Fetch the complete raw RFC 822 bytes for `uid` in `folder_path` via
/// `UID FETCH (BODY.PEEK[])` — PEEK 不改变服务器端 `\Seen` 标记（.eml 导出后端）。
pub async fn fetch_raw_message(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    expected_uid_validity: Option<u32>,
) -> Result<Vec<u8>, String> {
    let mut session = connect_imap(account, password).await?;
    let mailbox = imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    verify_uid_validity(&mailbox, expected_uid_validity)?;

    let raw_body = imap_timeout_with(
        BODY_FETCH_TIMEOUT,
        &format!("拉取邮件原文 (UID {uid})"),
        async {
            let mut fetches = session
                .uid_fetch(uid.to_string(), "(BODY.PEEK[])")
                .await
                .map_err(|e| format!("{e}"))?;

            let mut raw_body: Option<Vec<u8>> = None;
            while let Some(fetch_res) = fetches.next().await {
                if let Ok(fetch) = fetch_res {
                    if let Some(body) = fetch.body() {
                        raw_body = Some(body.to_vec());
                        break;
                    }
                }
            }
            Ok::<Option<Vec<u8>>, String>(raw_body)
        },
    )
    .await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;

    raw_body.ok_or_else(|| format!("服务器未返回 UID {uid} 的原始邮件内容"))
}

/// 内部会话操作错误分类：区分可重建恢复的传输层断线、应保持会话并直接返回
/// 的协议拒绝（NO/BAD），以及必须立刻中止的 `UIDVALIDITY` 变更。
enum SessionOpError {
    Transport(String),
    Protocol(String),
    UidValidityChanged,
}

impl SessionOpError {
    fn into_string(self) -> String {
        match self {
            Self::Transport(m) | Self::Protocol(m) => m,
            Self::UidValidityChanged => "UIDVALIDITY_CHANGED".to_string(),
        }
    }
}

fn classify_imap_error(op_name: &str, err: async_imap::error::Error) -> SessionOpError {
    let msg = format!("{op_name}失败: {err}");
    match err {
        async_imap::error::Error::Io(_)
        | async_imap::error::Error::ConnectionLost
        | async_imap::error::Error::Parse(_) => SessionOpError::Transport(msg),
        async_imap::error::Error::Bad(_)
        | async_imap::error::Error::No(_)
        | async_imap::error::Error::Validate(_)
        | async_imap::error::Error::Append
        | _ => SessionOpError::Protocol(msg),
    }
}

async fn imap_session_timeout<F, T>(op_name: &str, fut: F) -> Result<T, SessionOpError>
where
    F: std::future::Future<Output = Result<T, async_imap::error::Error>>,
{
    match tokio::time::timeout(IO_TIMEOUT, fut).await {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(e)) => Err(classify_imap_error(op_name, e)),
        Err(_) => Err(SessionOpError::Transport(format!("{op_name}超时"))),
    }
}

/// 持有单条已认证 IMAP 连接的当前 `SELECT` 邮箱与能力缓存。
struct SelectedImapState<T>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug,
{
    session: async_imap::Session<T>,
    selected_folder: Option<String>,
    selected_uid_validity: Option<u32>,
    caps: Option<(bool, bool)>,
}

impl<T> SelectedImapState<T>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    fn new(session: async_imap::Session<T>) -> Self {
        Self {
            session,
            selected_folder: None,
            selected_uid_validity: None,
            caps: None,
        }
    }

    async fn ensure_selected(
        &mut self,
        folder_path: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), SessionOpError> {
        if self.selected_folder.as_deref() == Some(folder_path) {
            if let Some(expected) = expected_uid_validity.filter(|&v| v != 0) {
                let remote = self.selected_uid_validity.unwrap_or(1);
                if remote != expected {
                    return Err(SessionOpError::UidValidityChanged);
                }
            }
            return Ok(());
        }
        // 切换邮箱前先清空旧选中状态，避免中途失败留下脏缓存。
        self.selected_folder = None;
        self.selected_uid_validity = None;
        let mailbox = imap_session_timeout(
            &format!("打开文件夹 {folder_path}"),
            self.session.select(folder_path),
        )
        .await?;
        let remote_validity = mailbox.uid_validity.unwrap_or(1);
        self.selected_folder = Some(folder_path.to_string());
        self.selected_uid_validity = Some(remote_validity);
        verify_uid_validity(&mailbox, expected_uid_validity)
            .map_err(|_| SessionOpError::UidValidityChanged)?;
        Ok(())
    }

    async fn ensure_capabilities(&mut self) -> Result<(bool, bool), SessionOpError> {
        if let Some(cached) = self.caps {
            return Ok(cached);
        }
        let caps = imap_session_timeout("读取 IMAP 能力", self.session.capabilities()).await?;
        let has_move = supports_imap_move(caps.iter().filter_map(|cap| match cap {
            async_imap::types::Capability::Atom(atom) => Some(atom.as_str()),
            _ => None,
        }));
        let has_targeted_expunge =
            supports_targeted_expunge(caps.iter().filter_map(|cap| match cap {
                async_imap::types::Capability::Atom(atom) => Some(atom.as_str()),
                _ => None,
            }));
        let pair = (has_move, has_targeted_expunge);
        self.caps = Some(pair);
        Ok(pair)
    }

    async fn store_flag_on_selected(
        &mut self,
        uid_set: &str,
        flag: &str,
        add: bool,
    ) -> Result<(), SessionOpError> {
        let op = if add {
            "+FLAGS.SILENT"
        } else {
            "-FLAGS.SILENT"
        };
        let cmd = format!("UID STORE {uid_set} {op} ({flag})");
        imap_session_timeout(
            &format!("同步邮件标记 {flag}"),
            self.session.run_command_and_check_ok(cmd),
        )
        .await
    }

    /// 执行移动第一阶段：支持 `MOVE` 时直接完成并返回 `Ok(true)`；否则仅执行 `UID COPY` 并返回
    /// `Ok(false)`，交由上层在独立可重连阶段完成 `STORE \Deleted` + `UID EXPUNGE`。
    async fn copy_or_move_uids_on_selected(
        &mut self,
        uid_set: &str,
        dest_folder: &str,
    ) -> Result<bool, SessionOpError> {
        if dest_folder.trim().is_empty() {
            return Err(SessionOpError::Protocol(
                "目标文件夹路径不能为空".to_string(),
            ));
        }
        let (has_move, has_targeted_expunge) = self.ensure_capabilities().await?;
        if has_move {
            imap_session_timeout(
                &format!("移动邮件到 {dest_folder}"),
                self.session.uid_mv(uid_set, dest_folder),
            )
            .await?;
            Ok(true)
        } else {
            if !has_targeted_expunge {
                return Err(SessionOpError::Protocol(
                    "服务器不支持 MOVE 或 UIDPLUS，无法安全移动邮件".to_string(),
                ));
            }
            let quoted_dest = quote_imap_mailbox(dest_folder).map_err(SessionOpError::Protocol)?;
            imap_session_timeout(
                &format!("复制邮件到 {dest_folder}"),
                self.session.uid_copy(uid_set, &quoted_dest),
            )
            .await?;
            Ok(false)
        }
    }

    async fn delete_uids_on_selected(&mut self, uid_set: &str) -> Result<(), SessionOpError> {
        let (_, has_targeted_expunge) = self.ensure_capabilities().await?;
        if !has_targeted_expunge {
            return Err(SessionOpError::Protocol(
                "服务器不支持按 UID 清除单封邮件，操作已取消".to_string(),
            ));
        }
        expunge_selected_uid_set(&mut self.session, uid_set).await
    }
}

pub(crate) type BoxedImapSessionFuture<'a, S> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<async_imap::Session<S>, String>> + Send + 'a>,
>;

pub(crate) trait ImapSessionConnector {
    type Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send;

    fn connect(&mut self) -> BoxedImapSessionFuture<'_, Self::Stream>;
}

struct AccountImapConnector {
    account: AccountConfig,
    password: String,
}

impl ImapSessionConnector for AccountImapConnector {
    type Stream = TlsStream;

    fn connect(&mut self) -> BoxedImapSessionFuture<'_, Self::Stream> {
        Box::pin(connect_imap(&self.account, &self.password))
    }
}

/// 支持断线单次安全重建、维持/切换当前 `SELECT` 邮箱的通用可复用会话内核。
pub(crate) struct ManagedImapSession<C: ImapSessionConnector> {
    connector: C,
    inner: Option<SelectedImapState<C::Stream>>,
}

impl<C: ImapSessionConnector> ManagedImapSession<C> {
    pub(crate) fn new(connector: C) -> Self {
        Self {
            connector,
            inner: None,
        }
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.inner.is_some()
    }

    #[cfg(test)]
    pub(crate) fn selected_folder(&self) -> Option<&str> {
        self.inner
            .as_ref()
            .and_then(|s| s.selected_folder.as_deref())
    }

    #[cfg(test)]
    pub(crate) fn selected_uid_validity(&self) -> Option<u32> {
        self.inner.as_ref().and_then(|s| s.selected_uid_validity)
    }

    async fn ensure_connected(&mut self) -> Result<&mut SelectedImapState<C::Stream>, String> {
        if self.inner.is_none() {
            let session = self.connector.connect().await?;
            self.inner = Some(SelectedImapState::new(session));
        }
        Ok(self.inner.as_mut().expect("session just initialized"))
    }

    async fn execute_with_reconnect<P, F, R>(&mut self, params: &P, mut op: F) -> Result<R, String>
    where
        P: Sync + ?Sized,
        F: for<'a> FnMut(
            &'a mut SelectedImapState<C::Stream>,
            &'a P,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<R, SessionOpError>> + Send + 'a>,
        >,
    {
        let state = self.ensure_connected().await?;
        match op(state, params).await {
            Ok(val) => Ok(val),
            Err(SessionOpError::Transport(_)) => {
                // 传输层断线或超时：丢弃失效连接并安全重建一次，重选邮箱后重试。
                self.inner = None;
                let state = self.ensure_connected().await?;
                match op(state, params).await {
                    Ok(val) => Ok(val),
                    Err(SessionOpError::Transport(retry_err)) => {
                        self.inner = None;
                        Err(retry_err)
                    }
                    Err(other) => Err(other.into_string()),
                }
            }
            Err(other) => Err(other.into_string()),
        }
    }

    pub(crate) async fn set_flag(
        &mut self,
        folder_path: &str,
        uid: u32,
        flag: &str,
        add: bool,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        let uid_str = uid.to_string();
        let params = (
            folder_path,
            uid_str.as_str(),
            flag,
            add,
            expected_uid_validity,
        );
        self.execute_with_reconnect(
            &params,
            |state, &(folder, uid_s, fl, add_flag, validity)| {
                Box::pin(async move {
                    state.ensure_selected(folder, validity).await?;
                    state.store_flag_on_selected(uid_s, fl, add_flag).await
                })
            },
        )
        .await
    }

    pub(crate) async fn set_flags_batch(
        &mut self,
        folder_path: &str,
        uids: &[u32],
        flag: &str,
        add: bool,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        let valid_uids: Vec<u32> = uids.iter().copied().filter(|&u| u > 0).collect();
        if valid_uids.is_empty() {
            return Ok(());
        }
        for chunk in valid_uids.chunks(500) {
            let set = uid_set(chunk);
            let params = (folder_path, set.as_str(), flag, add, expected_uid_validity);
            self.execute_with_reconnect(
                &params,
                |state, &(folder, set_ref, fl, add_flag, validity)| {
                    Box::pin(async move {
                        state.ensure_selected(folder, validity).await?;
                        state.store_flag_on_selected(set_ref, fl, add_flag).await
                    })
                },
            )
            .await?;
        }
        Ok(())
    }

    async fn move_uids(
        &mut self,
        src_folder: &str,
        uid_set: &str,
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        let params = (src_folder, uid_set, dest_folder, expected_uid_validity);
        let moved_directly = self
            .execute_with_reconnect(&params, |state, &(src, set_ref, dest, validity)| {
                Box::pin(async move {
                    state.ensure_selected(src, validity).await?;
                    state.copy_or_move_uids_on_selected(set_ref, dest).await
                })
            })
            .await?;
        if !moved_directly {
            // `UID COPY` 已完成，后续 `STORE \Deleted` / `UID EXPUNGE` 断线重连时不得重复 `UID COPY`。
            let expunge_params = (src_folder, uid_set, expected_uid_validity);
            self.execute_with_reconnect(&expunge_params, |state, &(src, set_ref, validity)| {
                Box::pin(async move {
                    state.ensure_selected(src, validity).await?;
                    state.delete_uids_on_selected(set_ref).await
                })
            })
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn move_message(
        &mut self,
        src_folder: &str,
        uid: u32,
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        if dest_folder.trim().is_empty() {
            return Err("目标文件夹路径不能为空".to_string());
        }
        let uid_str = uid.to_string();
        self.move_uids(
            src_folder,
            uid_str.as_str(),
            dest_folder,
            expected_uid_validity,
        )
        .await
    }

    pub(crate) async fn move_messages_batch(
        &mut self,
        src_folder: &str,
        uids: &[u32],
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        if dest_folder.trim().is_empty() {
            return Err("目标文件夹路径不能为空".to_string());
        }
        let valid_uids: Vec<u32> = uids.iter().copied().filter(|&u| u > 0).collect();
        if valid_uids.is_empty() {
            return Ok(());
        }
        for chunk in valid_uids.chunks(200) {
            let set = uid_set(chunk);
            self.move_uids(src_folder, set.as_str(), dest_folder, expected_uid_validity)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn delete_message(
        &mut self,
        folder_path: &str,
        uid: u32,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        let uid_str = uid.to_string();
        let params = (folder_path, uid_str.as_str(), expected_uid_validity);
        self.execute_with_reconnect(&params, |state, &(folder, uid_s, validity)| {
            Box::pin(async move {
                state.ensure_selected(folder, validity).await?;
                state.delete_uids_on_selected(uid_s).await
            })
        })
        .await
    }

    pub(crate) async fn close(mut self) {
        if let Some(mut state) = self.inner.take() {
            let _ = imap_timeout("IMAP 登出", state.session.logout()).await;
        }
    }
}

/// 短生命周期可复用 IMAP 会话：在批量操作期间复用同一 TCP+TLS+LOGIN 连接，
/// 维持或按需切换当前 `SELECT` 邮箱并缓存服务器能力，遇断线安全重建，
/// 遇 `UIDVALIDITY` 异常立即报错中止。
pub struct ReusableImapSession {
    account: AccountConfig,
    password: String,
    managed: ManagedImapSession<AccountImapConnector>,
}

impl ReusableImapSession {
    /// 创建一个惰性连接的短生命周期可复用会话（首次操作时建立连接）。
    pub fn new(account: AccountConfig, password: String) -> Self {
        let connector = AccountImapConnector {
            account: account.clone(),
            password: password.clone(),
        };
        Self {
            account,
            password,
            managed: ManagedImapSession::new(connector),
        }
    }

    /// 校验当前会话凭据与连接目标是否仍与最新账号配置一致。
    pub fn matches_credentials(&self, account: &AccountConfig, password: &str) -> bool {
        self.account.id == account.id
            && self.account.imap_host == account.imap_host
            && self.account.imap_port == account.imap_port
            && self.account.imap_security == account.imap_security
            && self.account.imap_username == account.imap_username
            && self.account.email == account.email
            && self.password == password
    }

    /// 在 `folder_path` 上为单个 `uid` 增删标记（复用连接与已选邮箱）。
    pub async fn set_flag(
        &mut self,
        folder_path: &str,
        uid: u32,
        flag: &str,
        add: bool,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        self.managed
            .set_flag(folder_path, uid, flag, add, expected_uid_validity)
            .await
    }

    /// 在 `folder_path` 上批量增删一组 `uids` 的标记。
    pub async fn set_flags_batch(
        &mut self,
        folder_path: &str,
        uids: &[u32],
        flag: &str,
        add: bool,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        self.managed
            .set_flags_batch(folder_path, uids, flag, add, expected_uid_validity)
            .await
    }

    /// 将 `src_folder` 内的 `uid` 移到 `dest_folder`（复用连接、已选邮箱与能力缓存）。
    pub async fn move_message(
        &mut self,
        src_folder: &str,
        uid: u32,
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        self.managed
            .move_message(src_folder, uid, dest_folder, expected_uid_validity)
            .await
    }

    /// 将 `src_folder` 内的批量 `uids` 移到 `dest_folder`。
    pub async fn move_messages_batch(
        &mut self,
        src_folder: &str,
        uids: &[u32],
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        self.managed
            .move_messages_batch(src_folder, uids, dest_folder, expected_uid_validity)
            .await
    }

    /// 在无废纸篓时对 `folder_path` 中的 `uid` 执行安全定向清除（`\Deleted` + `UID EXPUNGE`）。
    pub async fn delete_message(
        &mut self,
        folder_path: &str,
        uid: u32,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        self.managed
            .delete_message(folder_path, uid, expected_uid_validity)
            .await
    }

    /// 底层 IMAP 连接当前是否仍处于活动状态。
    pub fn is_connected(&self) -> bool {
        self.managed.is_connected()
    }

    /// 显式登出并关闭底层会话。
    pub async fn close(self) {
        self.managed.close().await;
    }
}

/// Add or remove `\Seen` or `\Flagged` on the server for `uid`.
pub async fn set_flag(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    flag: &str,
    add: bool,
    expected_uid_validity: Option<u32>,
) -> Result<(), String> {
    let mut session = ReusableImapSession::new(account.clone(), password.to_string());
    let res = session
        .set_flag(folder_path, uid, flag, add, expected_uid_validity)
        .await;
    session.close().await;
    res
}

/// Batch-mark every message in `folder_path` as `\Seen` on the server:
/// `UID SEARCH ALL` gathers the full uid set, then chunked
/// `UID STORE +FLAGS.SILENT (\Seen)` keeps each command line short.
pub async fn mark_folder_all_read(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    let uids_set = imap_timeout("搜索邮件 UID", session.uid_search("ALL")).await?;
    let mut uids: Vec<u32> = uids_set.into_iter().collect();
    uids.sort_unstable();
    for chunk in uids.chunks(500) {
        let set = chunk
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",");
        imap_timeout("批量标记已读", async {
            let mut stores = session
                .uid_store(&set, "+FLAGS.SILENT (\\Seen)")
                .await
                .map_err(|e| format!("{e}"))?;
            while stores.next().await.is_some() {}
            Ok::<(), String>(())
        })
        .await?;
    }
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

/// Empty `folder_path` on the server (Trash / Junk): every message is marked
/// `\Deleted` via chunked `UID STORE`, then one `EXPUNGE` removes them all.
pub async fn empty_folder(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    let uids_set = imap_timeout("搜索邮件 UID", session.uid_search("ALL")).await?;
    let mut uids: Vec<u32> = uids_set.into_iter().collect();
    uids.sort_unstable();
    for chunk in uids.chunks(500) {
        let set = chunk
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",");
        imap_timeout("批量标记删除", async {
            let mut stores = session
                .uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
                .await
                .map_err(|e| format!("{e}"))?;
            while stores.next().await.is_some() {}
            Ok::<(), String>(())
        })
        .await?;
    }
    if !uids.is_empty() {
        imap_timeout("执行 EXPUNGE", async {
            let mut expunged =
                std::pin::pin!(session.expunge().await.map_err(|e| format!("{e}"))?);
            while expunged.as_mut().next().await.is_some() {}
            Ok::<(), String>(())
        })
        .await?;
    }
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

/// Create a new mailbox `folder_path` on the IMAP server (`CREATE`).
pub async fn create_folder(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    imap_timeout(
        &format!("创建文件夹 {folder_path}"),
        session.create(folder_path),
    )
    .await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

/// Rename an existing mailbox using a new leaf name and the server hierarchy delimiter.
pub async fn rename_folder(
    account: &AccountConfig,
    password: &str,
    old_path: &str,
    new_name: &str,
) -> Result<Option<(String, Option<String>)>, String> {
    let mut session = connect_imap(account, password).await?;
    let (found, delimiter) = imap_timeout("拉取文件夹列表", async {
        let mut stream = session
            .list(None, Some("*"))
            .await
            .map_err(|e| format!("{e}"))?;
        let mut delimiter = None;
        let mut found = false;
        while let Some(item) = stream.next().await {
            let entry = item.map_err(|e| format!("读取文件夹列表失败: {e}"))?;
            if entry.name() == old_path {
                delimiter = entry.delimiter().map(str::to_owned);
                found = true;
            }
        }
        Ok::<(bool, Option<String>), String>((found, delimiter))
    })
    .await?;
    if !found {
        return Err(format!("文件夹不存在: {old_path}"));
    }
    let new_path = renamed_folder_path(old_path, new_name, delimiter.as_deref());
    if new_path == old_path {
        let _ = imap_timeout("IMAP 登出", session.logout()).await;
        return Ok(None);
    }
    imap_timeout(
        &format!("重命名文件夹 {old_path} -> {new_path}"),
        session.rename(old_path, &new_path),
    )
    .await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(Some((new_path, delimiter)))
}

fn renamed_folder_path(old_path: &str, new_name: &str, delimiter: Option<&str>) -> String {
    match delimiter
        .filter(|d| !d.is_empty())
        .and_then(|d| old_path.rfind(d).map(|i| (d, i)))
    {
        Some((d, i)) => format!("{}{}{}", &old_path[..i], d, new_name),
        None => new_name.to_string(),
    }
}

/// Delete a mailbox `folder_path` on the IMAP server (`DELETE`).
pub async fn delete_folder(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    imap_timeout(
        &format!("删除文件夹 {folder_path}"),
        session.delete(folder_path),
    )
    .await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

fn supports_imap_move<'a>(atoms: impl Iterator<Item = &'a str>) -> bool {
    atoms
        .into_iter()
        .any(|s| s.eq_ignore_ascii_case("MOVE") || s.eq_ignore_ascii_case("IMAP4rev2"))
}

fn quote_imap_mailbox(name: &str) -> Result<String, String> {
    if name.contains(['\r', '\n']) {
        return Err("目标文件夹路径包含非法换行符".to_string());
    }
    Ok(format!(
        "\"{}\"",
        name.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

async fn move_selected_uid<T>(
    session: &mut async_imap::Session<T>,
    uid: u32,
    dest_folder: &str,
) -> Result<(), String>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let caps = imap_timeout("读取 IMAP 能力", session.capabilities()).await?;
    let has_move = supports_imap_move(caps.iter().filter_map(|cap| match cap {
        async_imap::types::Capability::Atom(atom) => Some(atom.as_str()),
        _ => None,
    }));
    if has_move {
        imap_timeout(
            &format!("移动邮件到 {dest_folder}"),
            session.uid_mv(uid.to_string(), dest_folder),
        )
        .await
    } else {
        let has_targeted_expunge =
            supports_targeted_expunge(caps.iter().filter_map(|cap| match cap {
                async_imap::types::Capability::Atom(atom) => Some(atom.as_str()),
                _ => None,
            }));
        if !has_targeted_expunge {
            return Err("服务器不支持 MOVE 或 UIDPLUS，无法安全移动邮件".to_string());
        }
        let quoted_dest = quote_imap_mailbox(dest_folder)?;
        imap_timeout(
            &format!("复制邮件到 {dest_folder}"),
            session.uid_copy(uid.to_string(), &quoted_dest),
        )
        .await?;
        expunge_selected_uid(session, uid).await
    }
}

/// Move a message to another mailbox via `UID MOVE` (RFC 6851), falling back to
/// `UID COPY` + `UID STORE +FLAGS (\Deleted)` + `UID EXPUNGE` when `MOVE` is absent.
pub async fn move_message(
    account: &AccountConfig,
    password: &str,
    src_folder: &str,
    uid: u32,
    dest_folder: &str,
    expected_uid_validity: Option<u32>,
) -> Result<(), String> {
    let mut session = ReusableImapSession::new(account.clone(), password.to_string());
    let res = session
        .move_message(src_folder, uid, dest_folder, expected_uid_validity)
        .await;
    session.close().await;
    res
}

/// F-3 撤销：在 `current_folder` 中按 RFC Message-ID 头检索邮件并移回
/// `original_folder`（移动 / 删除后的邮件已不在本地缓存，需服务端检索定位）。
pub async fn undo_move_by_message_id(
    account: &AccountConfig,
    password: &str,
    current_folder: &str,
    rfc_message_id: &str,
    original_folder: &str,
) -> Result<(), String> {
    let id = rfc_message_id.trim();
    if id.is_empty() {
        return Err("缺少 Message-ID，无法撤销移动".to_string());
    }
    let mut session = connect_imap(account, password).await?;
    imap_timeout(
        &format!("打开文件夹 {current_folder}"),
        session.select(current_folder),
    )
    .await?;
    let query = format!("HEADER Message-ID \"{}\"", escape_imap_search_arg(id));
    let uids = imap_timeout("检索邮件 Message-ID", session.uid_search(&query)).await?;
    // 多个命中时取最新（最大 UID），避免旧副本干扰。
    let uid = uids
        .into_iter()
        .max()
        .ok_or_else(|| "在当前文件夹中未找到该邮件，无法撤销移动".to_string())?;
    move_selected_uid(&mut session, uid, original_folder).await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

fn supports_targeted_expunge<'a>(atoms: impl Iterator<Item = &'a str>) -> bool {
    atoms
        .into_iter()
        .any(|s| s.eq_ignore_ascii_case("UIDPLUS") || s.eq_ignore_ascii_case("IMAP4rev2"))
}

async fn require_targeted_expunge<T>(session: &mut async_imap::Session<T>) -> Result<(), String>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let caps = imap_timeout("读取 IMAP 能力", session.capabilities()).await?;
    let atoms = caps.iter().filter_map(|cap| match cap {
        async_imap::types::Capability::Atom(atom) => Some(atom.as_str()),
        _ => None,
    });
    if supports_targeted_expunge(atoms) {
        Ok(())
    } else {
        Err("服务器不支持按 UID 清除单封邮件，操作已取消".to_string())
    }
}

async fn expunge_selected_uid_set<T>(
    session: &mut async_imap::Session<T>,
    uid_set: &str,
) -> Result<(), SessionOpError>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    imap_session_timeout(
        "标记邮件删除",
        session.run_command_and_check_ok(format!("UID STORE {uid_set} +FLAGS.SILENT (\\Deleted)")),
    )
    .await?;
    imap_session_timeout(
        "清除指定邮件",
        session.run_command_and_check_ok(format!("UID EXPUNGE {uid_set}")),
    )
    .await
}

async fn expunge_selected_uid<T>(
    session: &mut async_imap::Session<T>,
    uid: u32,
) -> Result<(), String>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    expunge_selected_uid_set(session, &uid.to_string())
        .await
        .map_err(SessionOpError::into_string)
}

/// Permanently delete one message when the server has no dedicated trash folder.
pub async fn delete_message(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    expected_uid_validity: Option<u32>,
) -> Result<(), String> {
    let mut session = ReusableImapSession::new(account.clone(), password.to_string());
    let res = session
        .delete_message(folder_path, uid, expected_uid_validity)
        .await;
    session.close().await;
    res
}

/// 自动清空（审计第 5 项）用的精确 UID 清除。
///
/// 只在 `folder_path` 里按本地基于「移入文件夹时间」算出的超期 UID 动手：
/// 1. 核对目标文件夹的 `UIDVALIDITY` 与本地缓存一致（若已变更则中止本轮，防止 UID 纪元错位误删）；
/// 2. 对目标 UID 分批打 `\Deleted`，再用 `UID EXPUNGE <集合>` 只清除这一批。
///
/// 因此本文件夹里早已带 `\Deleted` 的无关邮件、以及别的文件夹里的邮件都不会被顺带
/// 清掉；服务器不支持 UIDPLUS / IMAP4rev2 时直接返回错误（调用方保留本地记录），
/// 绝不退化成整箱 `EXPUNGE`。返回值是 `(服务端确认清除的 UID, 中途或前置步骤失败信息)`，
/// 即使后续批次失败，前面已确认清除的 UID 仍会返回给调用方清理本地缓存。
pub async fn delete_uids_in_folder(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    expected_uid_validity: u32,
    uids: &[u32],
) -> (Vec<u32>, Option<String>) {
    if uids.is_empty() {
        return (Vec::new(), None);
    }
    let mut session = match connect_imap(account, password).await {
        Ok(s) => s,
        Err(e) => return (Vec::new(), Some(e)),
    };
    let res = delete_uids_in_session(
        &mut session,
        folder_path,
        expected_uid_validity,
        uids,
        AUTO_EMPTY_UID_BATCH,
    )
    .await;
    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;
    res
}

async fn delete_uids_in_session<T>(
    session: &mut async_imap::Session<T>,
    folder_path: &str,
    expected_uid_validity: u32,
    uids: &[u32],
    batch_size: usize,
) -> (Vec<u32>, Option<String>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let mut target_uids: Vec<u32> = uids.iter().copied().filter(|&u| u > 0).collect();
    target_uids.sort_unstable();
    target_uids.dedup();
    if target_uids.is_empty() {
        return (Vec::new(), None);
    }
    let mailbox = match tokio::time::timeout(IO_TIMEOUT, session.select(folder_path))
        .await
        .map_err(|_| format!("打开文件夹 {folder_path} 超时"))
        .and_then(|r| r.map_err(|e| format!("打开文件夹 {folder_path} 失败: {e}")))
    {
        Ok(m) => m,
        Err(e) => return (Vec::new(), Some(e)),
    };
    let remote_validity = mailbox.uid_validity.unwrap_or(1);
    if expected_uid_validity != 0 && remote_validity != expected_uid_validity {
        return (
            Vec::new(),
            Some(format!(
                "文件夹 {folder_path} UIDVALIDITY 已变化（本地 {expected_uid_validity}，远端 {remote_validity}），本轮取消自动清空"
            )),
        );
    }
    if let Err(e) = require_targeted_expunge(session).await {
        return (Vec::new(), Some(e));
    }
    // 一轮最多清 AUTO_EMPTY_IMAP_LIMIT 封，剩下的留给下一轮：一次账号同步不该因为它
    // 在后台占用连接太久（UID EXPUNGE 会重排整个邮箱的序号）。
    target_uids.truncate(AUTO_EMPTY_IMAP_LIMIT);
    let mut confirmed: Vec<u32> = Vec::new();
    for chunk in target_uids.chunks(batch_size.max(1)) {
        if let Err(e) = auto_empty_expunge_uids(session, chunk).await {
            return (confirmed, Some(e));
        }
        confirmed.extend_from_slice(chunk);
    }
    (confirmed, None)
}

/// [`delete_uids_in_folder`] 的单批实现：只对 `uids` 里这些 UID 打删除标志并
/// `UID EXPUNGE`，别的带 `\Deleted` 的邮件不受影响。
async fn auto_empty_expunge_uids<T>(
    session: &mut async_imap::Session<T>,
    uids: &[u32],
) -> Result<(), String>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    if uids.is_empty() {
        return Ok(());
    }
    let set = uid_set(uids);
    tokio::time::timeout(
        IO_TIMEOUT,
        session.run_command_and_check_ok(format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)")),
    )
    .await
    .map_err(|_| "标记超期邮件删除超时".to_string())?
    .map_err(|e| format!("标记超期邮件删除失败: {e}"))?;
    tokio::time::timeout(
        IO_TIMEOUT,
        session.run_command_and_check_ok(format!("UID EXPUNGE {set}")),
    )
    .await
    .map_err(|_| "清除超期邮件超时".to_string())?
    .map_err(|e| format!("清除超期邮件失败: {e}"))
}

/// 自动清空单批 UID 的条数上限：一条 `UID STORE` / `UID EXPUNGE` 命令行不会过长。
const AUTO_EMPTY_UID_BATCH: usize = 200;

/// 一轮自动清空最多删除的邮件数（其余留给下一轮）。
const AUTO_EMPTY_IMAP_LIMIT: usize = 1000;

/// 把 UID 列表拼成 IMAP 集合（`1,2,3`）。
fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(|uid| uid.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Append a sent RFC 822 message copy to `sent_folder_path` as an independent post-send step.
pub async fn append_sent_message(
    account: &AccountConfig,
    password: &str,
    sent_folder_path: &str,
    raw_rfc822: &[u8],
) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    tokio::time::timeout(
        IO_TIMEOUT,
        session.append(sent_folder_path, Some("(\\Seen)"), None, raw_rfc822),
    )
    .await
    .map_err(|_| format!("保存已发副本到 {sent_folder_path} 超时"))?
    .map_err(|e| format!("保存已发副本到 {sent_folder_path} 失败: {e}"))?;
    let _ = session.logout().await;
    Ok(())
}

/// Strip an attachment from message `uid` in `folder_path` on the IMAP server
/// (#289): fetches raw RFC822 + flags/internaldate, rewrites the MIME part to
/// `text/x-moz-deleted`, appends the rewritten copy, finds its new UID, and
/// expunges the original message.
pub async fn strip_imap_attachment(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    name: &str,
    size: u64,
    expected_uid_validity: Option<u32>,
) -> Result<(Option<u32>, Vec<u8>), String> {
    let mut session = connect_imap(account, password).await?;
    let mailbox = imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    verify_uid_validity(&mailbox, expected_uid_validity)?;
    let uid_next = mailbox
        .uid_next
        .ok_or_else(|| "服务器未提供 UIDNEXT，已取消剥离附件".to_string())?;
    require_targeted_expunge(&mut session).await?;

    let (raw_body, flags_str, date_str) = imap_timeout_with(
        BODY_FETCH_TIMEOUT,
        &format!("拉取原邮件 (UID {uid})"),
        async {
            let mut fetches = session
                .uid_fetch(uid.to_string(), "(UID FLAGS INTERNALDATE BODY.PEEK[])")
                .await
                .map_err(|e| format!("{e}"))?;

            let mut raw_body: Option<Vec<u8>> = None;
            let mut flags_str: Option<String> = None;
            let mut date_str: Option<String> = None;

            while let Some(fetch_res) = fetches.next().await {
                if let Ok(fetch) = fetch_res {
                    if fetch.uid == Some(uid) {
                        if let Some(body) = fetch.body() {
                            raw_body = Some(body.to_vec());
                        }
                        let kept: Vec<String> = fetch
                            .flags()
                            .filter_map(|f| match f {
                                async_imap::types::Flag::Seen => Some("\\Seen".to_string()),
                                async_imap::types::Flag::Answered => Some("\\Answered".to_string()),
                                async_imap::types::Flag::Flagged => Some("\\Flagged".to_string()),
                                async_imap::types::Flag::Draft => Some("\\Draft".to_string()),
                                async_imap::types::Flag::Custom(c) => Some(c.to_string()),
                                _ => None,
                            })
                            .collect();
                        if !kept.is_empty() {
                            flags_str = Some(format!("({})", kept.join(" ")));
                        }
                        date_str = fetch
                            .internal_date()
                            .map(|d| format!("\"{}\"", d.format("%d-%b-%Y %H:%M:%S %z")));
                    }
                }
            }
            Ok::<(Option<Vec<u8>>, Option<String>, Option<String>), String>((
                raw_body, flags_str, date_str,
            ))
        },
    )
    .await?;

    let raw = raw_body.ok_or_else(|| format!("服务器未返回 UID {uid} 的邮件内容"))?;
    let stripped = crate::strip::without_attachment(&raw, name, size, &crate::strip::note_date())
        .map_err(|e| e.text().to_string())?;

    tokio::time::timeout(
        IO_TIMEOUT,
        session.append(
            folder_path,
            flags_str.as_deref(),
            date_str.as_deref(),
            &stripped,
        ),
    )
    .await
    .map_err(|_| "上传剥离附件后的邮件副本超时".to_string())?
    .map_err(|e| format!("上传剥离附件后的邮件副本失败: {e}"))?;

    // APPEND succeeded. Only replace the local UID after identifying the exact
    // rewritten bytes among messages created since SELECT.
    let uncertain = "服务器已接收新副本，但无法确认其 UID。已保留原邮件，请刷新后检查副本。";
    let candidates = imap_timeout("查询新副本 UID", async {
        let mut sizes = session
            .uid_fetch(format!("{uid_next}:*"), "(UID RFC822.SIZE)")
            .await
            .map_err(|e| format!("{e}"))?;
        let mut candidates = Vec::new();
        while let Some(item) = sizes.next().await {
            let fetch = item.map_err(|e| format!("{e}"))?;
            if let Some(candidate) = fetch.uid.filter(|&u| u >= uid_next && u != uid) {
                if fetch.size.map(u64::from) == Some(stripped.len() as u64) {
                    candidates.push(candidate);
                }
            }
        }
        Ok::<Vec<u32>, String>(candidates)
    })
    .await
    .map_err(|_| uncertain.to_string())?;

    let mut new_uid = None;
    for candidate in candidates {
        let matched = imap_timeout_with(BODY_FETCH_TIMEOUT, "校验新副本内容", async {
            let mut bodies = session
                .uid_fetch(candidate.to_string(), "(UID BODY.PEEK[])")
                .await
                .map_err(|e| format!("{e}"))?;
            let mut found = false;
            while let Some(item) = bodies.next().await {
                let fetch = item.map_err(|e| format!("{e}"))?;
                if fetch.uid == Some(candidate) && fetch.body() == Some(stripped.as_slice()) {
                    if found {
                        return Err("duplicate".to_string());
                    }
                    found = true;
                }
            }
            Ok::<bool, String>(found)
        })
        .await
        .map_err(|_| uncertain.to_string())?;
        if matched && new_uid.replace(candidate).is_some() {
            return Err(uncertain.to_string());
        }
    }
    if new_uid.is_none() {
        return Err(uncertain.to_string());
    }
    expunge_selected_uid(&mut session, uid).await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok((new_uid, stripped))
}

/// Escape a string for an IMAP quoted search argument.
pub(crate) fn escape_imap_search_arg(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], " ")
}

/// Build an IMAP `UID SEARCH` query string matching `query` in subject or message text.
pub(crate) fn build_imap_search_query(query: &str) -> String {
    let escaped = escape_imap_search_arg(query.trim());
    if query.is_ascii() {
        format!("OR SUBJECT \"{escaped}\" TEXT \"{escaped}\"")
    } else {
        format!("CHARSET UTF-8 OR SUBJECT \"{escaped}\" TEXT \"{escaped}\"")
    }
}

/// Search messages on the IMAP server in `folder_path` using `UID SEARCH`,
/// returning headers for up to `limit` newest matching UIDs.
pub async fn search_folder_messages(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<CachedHeaderInput>, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let search_timeout = Duration::from_secs(15);
    let mut session = tokio::time::timeout(search_timeout, connect_imap(account, password))
        .await
        .map_err(|_| "IMAP 服务器搜索连接超时".to_string())??;

    tokio::time::timeout(search_timeout, session.select(folder_path))
        .await
        .map_err(|_| format!("打开文件夹 {folder_path} 超时"))?
        .map_err(|e| format!("打开文件夹 {folder_path} 失败: {e}"))?;

    let imap_query = build_imap_search_query(trimmed);
    let uids_res = tokio::time::timeout(search_timeout, session.uid_search(&imap_query))
        .await
        .map_err(|_| "IMAP 服务器搜索超时".to_string())?;

    let uids_set = match uids_res {
        Ok(set) => set,
        Err(_) if !trimmed.is_ascii() => {
            // Fallback for servers that reject CHARSET UTF-8 with OR: try simpler TEXT query.
            let fallback = format!("CHARSET UTF-8 TEXT \"{}\"", escape_imap_search_arg(trimmed));
            tokio::time::timeout(search_timeout, session.uid_search(&fallback))
                .await
                .map_err(|_| "IMAP 服务器搜索超时".to_string())?
                .map_err(|e| format!("IMAP 服务端搜索失败: {e}"))?
        }
        Err(e) => {
            let _ = session.logout().await;
            return Err(format!("IMAP 服务端搜索失败: {e}"));
        }
    };

    let mut uids: Vec<u32> = uids_set.into_iter().collect();
    uids.sort_unstable();
    if uids.is_empty() {
        let _ = session.logout().await;
        return Ok(Vec::new());
    }

    let cap = limit.max(1);
    let start = uids.len().saturating_sub(cap);
    let target_uids = &uids[start..];
    let headers = tokio::time::timeout(
        search_timeout,
        fetch_headers_for_uids(&mut session, target_uids),
    )
    .await
    .map_err(|_| "拉取服务端搜索结果邮件头超时".to_string())??;
    let _ = session.logout().await;
    Ok(headers)
}

/// 解析 FETCH 拉回的邮件前缀字节（含完整邮件头与正文开头）为缓存条目。
/// 任务四：正文开头经 mail_parser 解码后截取为真实预览，历史邮件无需打开
/// 正文即可按预览检索；解码失败或正文不可见时回退占位文案。
fn parse_header_bytes(
    parser: &MessageParser,
    uid: u32,
    unread: bool,
    flagged: bool,
    raw: &[u8],
) -> CachedHeaderInput {
    let Some(msg) = parser.parse(raw) else {
        return CachedHeaderInput {
            uid,
            message_id: String::new(),
            in_reply_to: String::new(),
            references_header: String::new(),
            sender: "(未知发件人)".to_string(),
            recipients: String::new(),
            cc: String::new(),
            subject: "(无法解析标题)".to_string(),
            preview: String::new(),
            date_ts: uid as i64,
            date_display: String::new(),
            unread,
            flagged,
            has_attachment: false,
        };
    };

    let sender = msg
        .from()
        .and_then(|addr| addr.first())
        .map(format_address)
        .unwrap_or_else(|| "(未知发件人)".to_string());

    let recipients = msg
        .to()
        .map(|list| {
            list.iter()
                .map(format_address)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    let cc = msg
        .cc()
        .map(|list| {
            list.iter()
                .map(format_address)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    let subject = msg
        .subject()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(无主题)")
        .to_string();

    let message_id = msg.message_id().unwrap_or_default().to_string();
    let in_reply_to = header_value_to_ids(msg.in_reply_to());
    let references_header = header_value_to_ids(msg.references());

    let (date_ts, date_display) = match msg.date() {
        Some(dt) => {
            let ts = dt.to_timestamp();
            let display = chrono::DateTime::from_timestamp(ts, 0)
                .map(|utc| {
                    utc.with_timezone(&chrono::Local)
                        .format("%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            (ts, display)
        }
        None => (uid as i64, String::new()),
    };

    let has_attachment = msg.content_type().is_some_and(|ct| {
        ct.ctype().eq_ignore_ascii_case("multipart") && ct.subtype() == Some("mixed")
    });

    // 任务四：正文开头作为真实预览（preview 级即可，不引入大批正文下载）；
    // 截断导致解码失败或纯 HTML 邮件转文本为空时回退占位文案。
    const PREVIEW_MAX_CHARS: usize = 200;
    let preview_from = |text: String| -> String {
        let compact = text
            .trim()
            .chars()
            .take(PREVIEW_MAX_CHARS)
            .collect::<String>();
        if compact.is_empty() {
            "点击加载邮件正文...".to_string()
        } else {
            compact
        }
    };
    let preview = if let Some(text) = msg.body_text(0) {
        preview_from(text.into_owned())
    } else if let Some(html) = msg.body_html(0) {
        preview_from(html_to_readable_text(&html))
    } else {
        "点击加载邮件正文...".to_string()
    };

    CachedHeaderInput {
        uid,
        message_id,
        in_reply_to,
        references_header,
        sender,
        recipients,
        cc,
        subject,
        preview,
        date_ts,
        date_display,
        unread,
        flagged,
        has_attachment,
    }
}

fn header_value_to_ids(val: &mail_parser::HeaderValue<'_>) -> String {
    match val {
        mail_parser::HeaderValue::Text(s) => s.trim().to_string(),
        mail_parser::HeaderValue::TextList(list) => list
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn format_address(addr: &mail_parser::Addr<'_>) -> String {
    match (addr.name(), addr.address()) {
        (Some(name), Some(email)) if !name.trim().is_empty() => {
            format!("{} <{}>", name.trim(), email)
        }
        (_, Some(email)) => email.to_string(),
        (Some(name), None) => name.to_string(),
        _ => "(未知)".to_string(),
    }
}

const IMAP_MUTF7_BASE64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::IMAP_MUTF7,
    base64::engine::general_purpose::NO_PAD
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
);

fn decode_imap_mutf7_run(run: &str) -> Option<String> {
    use base64::Engine;
    let bytes = IMAP_MUTF7_BASE64
        .decode(run)
        .ok()
        .filter(|b| !b.is_empty() && b.len() % 2 == 0)?;
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| u16::from_be_bytes([p[0], p[1]]))
        .collect();
    String::from_utf16(&units).ok()
}

/// Decode IMAP Modified UTF-7 (RFC 3501 §5.1.3) mailbox names for display.
/// Invalid or already-UTF-8 sequences are passed through unchanged.
pub(crate) fn decode_imap_mutf7(name: &str) -> String {
    if !name.contains('&') {
        return name.to_string();
    }

    let bytes = name.as_bytes();
    let mut out = String::with_capacity(name.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            let rest = &name[i..];
            let ch = rest.chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes.get(i + 1) == Some(&b'-') {
            out.push('&');
            i += 2;
            continue;
        }
        match bytes[i + 1..].iter().position(|&b| b == b'-') {
            Some(end) => {
                let run = &name[i + 1..i + 1 + end];
                match decode_imap_mutf7_run(run) {
                    Some(text) => {
                        out.push_str(&text);
                        i += end + 2;
                    }
                    None => {
                        out.push('&');
                        i += 1;
                    }
                }
            }
            None => {
                out.push('&');
                i += 1;
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ImapSpecialRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
}

impl ImapSpecialRole {
    fn friendly_name(self) -> &'static str {
        match self {
            Self::Inbox => "收件箱",
            Self::Sent => "已发送",
            Self::Drafts => "草稿箱",
            Self::Trash => "已删除",
            Self::Junk => "垃圾邮件",
            Self::Archive => "归档",
        }
    }

    fn from_leaf_name(leaf: &str) -> Option<Self> {
        match leaf.trim().to_ascii_lowercase().as_str() {
            "sent" | "sent messages" | "sent items" | "sent mail" | "已发送" | "已发邮件" => {
                Some(Self::Sent)
            }
            "drafts" | "draft" | "草稿" | "草稿箱" => Some(Self::Drafts),
            "trash" | "deleted" | "deleted messages" | "deleted items" | "bin" | "已删除"
            | "已删除邮件" | "废纸篓" => Some(Self::Trash),
            "junk" | "junk email" | "spam" | "垃圾邮件" => Some(Self::Junk),
            "archive" | "归档" | "存档" => Some(Self::Archive),
            _ => None,
        }
    }
}

struct RawImapFolderEntry {
    path: String,
    delimiter: Option<String>,
    no_select: bool,
    special_role: Option<ImapSpecialRole>,
}

fn classify_imap_attributes(attrs: &[NameAttribute<'_>]) -> (bool, Option<ImapSpecialRole>) {
    let mut no_select = false;
    let mut special_role = None;
    for attr in attrs {
        match attr {
            NameAttribute::NoSelect => no_select = true,
            NameAttribute::Extension(s) => {
                let lower = s.trim().to_ascii_lowercase();
                if lower == "\\noselect" || lower == "noselect" {
                    no_select = true;
                }
            }
            NameAttribute::Sent if special_role.is_none() => {
                special_role = Some(ImapSpecialRole::Sent);
            }
            NameAttribute::Drafts if special_role.is_none() => {
                special_role = Some(ImapSpecialRole::Drafts);
            }
            NameAttribute::Trash if special_role.is_none() => {
                special_role = Some(ImapSpecialRole::Trash);
            }
            NameAttribute::Junk if special_role.is_none() => {
                special_role = Some(ImapSpecialRole::Junk);
            }
            NameAttribute::Archive if special_role.is_none() => {
                special_role = Some(ImapSpecialRole::Archive);
            }
            _ => {}
        }
    }
    (no_select, special_role)
}

fn is_role_placement(path: &str, delimiter: Option<&str>) -> bool {
    let parts: Vec<&str> = match delimiter.filter(|d| !d.is_empty()) {
        Some(d) => path.split(d).collect(),
        None => vec![path],
    };
    match parts.as_slice() {
        [_] => true,
        [parent, _] => parent.eq_ignore_ascii_case("INBOX") || parent.starts_with('['),
        _ => false,
    }
}

fn resolve_imap_folders(entries: &[RawImapFolderEntry]) -> Vec<RemoteFolder> {
    let mut present_special_roles = HashSet::new();
    for entry in entries {
        if entry.no_select {
            continue;
        }
        if entry.path.eq_ignore_ascii_case("INBOX") {
            present_special_roles.insert(ImapSpecialRole::Inbox);
        } else if let Some(role) = entry.special_role {
            present_special_roles.insert(role);
        }
    }

    let mut folders = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.no_select {
            continue;
        }
        let delim = entry.delimiter.as_deref().filter(|d| !d.is_empty());
        let leaf_raw = match delim {
            Some(d) => entry.path.rsplit(d).next().unwrap_or(&entry.path),
            None => entry.path.as_str(),
        };
        let decoded_leaf = decode_imap_mutf7(leaf_raw);
        let display = if entry.path.eq_ignore_ascii_case("INBOX") {
            ImapSpecialRole::Inbox.friendly_name().to_string()
        } else if let Some(role) = entry.special_role {
            role.friendly_name().to_string()
        } else if is_role_placement(&entry.path, delim) {
            match ImapSpecialRole::from_leaf_name(&decoded_leaf) {
                Some(candidate) if !present_special_roles.contains(&candidate) => {
                    candidate.friendly_name().to_string()
                }
                _ if !decoded_leaf.is_empty() => decoded_leaf,
                _ => entry.path.clone(),
            }
        } else if !decoded_leaf.is_empty() {
            decoded_leaf
        } else {
            entry.path.clone()
        };
        folders.push(RemoteFolder {
            name: display,
            path: entry.path.clone(),
            unread_count: 0,
            total_count: 0,
        });
    }
    folders
}

pub use crate::html_sanitize::*;

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn single_delete_checks_tagged_replies_and_sends_only_target_uid() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for (store_ok, expunge_ok) in [(false, false), (true, false), (true, true)] {
            let (client, server) = tokio::io::duplex(2048);
            let server_task = tokio::spawn(async move {
                let mut io = BufReader::new(server);
                let mut expected = vec![
                    ("LOGIN", true),
                    ("UID STORE 42 +FLAGS.SILENT (\\Deleted)", store_ok),
                ];
                if store_ok {
                    expected.push(("UID EXPUNGE 42", expunge_ok));
                }
                for (command, ok) in expected {
                    let mut line = String::new();
                    io.read_line(&mut line).await.unwrap();
                    let (tag, received) = line.trim_end().split_once(' ').unwrap();
                    if command == "LOGIN" {
                        assert!(received.starts_with("LOGIN "));
                    } else {
                        assert_eq!(received, command);
                    }
                    let status = if ok { "OK" } else { "NO" };
                    io.get_mut()
                        .write_all(format!("{tag} {status} test\r\n").as_bytes())
                        .await
                        .unwrap();
                }
                let mut extra = String::new();
                assert_eq!(io.read_line(&mut extra).await.unwrap(), 0);
            });
            let mut session = async_imap::Client::new(client)
                .login("test", "test")
                .await
                .unwrap();
            let result = super::expunge_selected_uid(&mut session, 42).await;
            assert_eq!(result.is_ok(), store_ok && expunge_ok);
            drop(session);
            server_task.await.unwrap();
        }
    }

    #[test]
    fn targeted_expunge_requires_explicit_capability() {
        use super::supports_targeted_expunge;
        assert!(supports_targeted_expunge(["uidplus"].into_iter()));
        assert!(supports_targeted_expunge(["IMAP4REV2"].into_iter()));
        assert!(!supports_targeted_expunge(
            ["IMAP4rev1", "MOVE"].into_iter()
        ));
    }

    #[test]
    fn incremental_sync_preserves_initial_window_and_flag_fallback() {
        use super::{select_sync_uids, MAX_INITIAL_FETCH};
        use std::collections::HashSet;
        let live: Vec<u32> = (1..=250).collect();
        let known: HashSet<u32> = (1..=100).collect();
        assert_eq!(
            select_sync_uids(&live, 7, Some((7, &known)), true),
            (101..=250).collect::<Vec<_>>()
        );
        let all: HashSet<u32> = live.iter().copied().collect();
        assert!(select_sync_uids(&live, 7, Some((7, &all)), true).is_empty());
        assert_eq!(
            select_sync_uids(&live, 7, Some((7, &all)), false),
            live[250 - MAX_INITIAL_FETCH..]
        );
        assert_eq!(
            select_sync_uids(&live, 8, Some((7, &all)), true),
            live[250 - MAX_INITIAL_FETCH..]
        );
        let mut missing = all.clone();
        missing.remove(&200);
        assert_eq!(
            select_sync_uids(&live, 7, Some((7, &missing)), true),
            vec![200]
        );
    }

    #[test]
    fn fetched_uid_validation_allows_concurrent_expunges_and_rejects_duplicates_or_unexpected() {
        use super::validate_fetched_uids;
        assert!(validate_fetched_uids(&[1, 2], [2, 1].into_iter()).is_ok());
        assert!(validate_fetched_uids(&[1, 2], [1].into_iter()).is_ok());
        assert!(validate_fetched_uids(&[1, 2], std::iter::empty()).is_ok());
        assert!(validate_fetched_uids(&[1, 2], [1, 1].into_iter()).is_err());
        assert!(validate_fetched_uids(&[1, 2], [1, 3].into_iter()).is_err());
    }

    #[test]
    fn large_incremental_gap_is_bounded_and_history_can_fill_it() {
        use super::{select_history_uids, select_sync_uids, MAX_INITIAL_FETCH};
        use std::collections::HashSet;
        let live: Vec<u32> = (1..=50_000).collect();
        let mut known: HashSet<u32> = (1..=100).collect();
        let first = select_sync_uids(&live, 7, Some((7, &known)), true);
        assert_eq!(first.len(), MAX_INITIAL_FETCH * 2);
        assert_eq!(&first[..3], &[101, 102, 103]);
        assert_eq!(*first.last().unwrap(), 50_000);
        known.extend(first);
        let (history, more) = select_history_uids(&live, &known, 100);
        assert!(more);
        assert_eq!(history.len(), 100);
        assert_eq!(*history.last().unwrap(), 49_900);
        for _ in 0..500 {
            let next = select_sync_uids(&live, 7, Some((7, &known)), true);
            assert!(next.len() <= MAX_INITIAL_FETCH * 2);
            if next.is_empty() {
                break;
            }
            known.extend(next);
        }
        assert_eq!(known.len(), live.len());
        known.remove(&25_000);
        assert_eq!(
            select_sync_uids(&live, 7, Some((7, &known)), true),
            vec![25_000]
        );
        assert_eq!(
            select_history_uids(&live, &known, 100),
            (vec![25_000], false)
        );
    }

    #[test]
    fn rename_path_keeps_unchanged_nested_names_and_uses_server_delimiter() {
        assert_eq!(
            renamed_folder_path("Parent/Child", "Child", Some("/")),
            "Parent/Child"
        );
        assert_eq!(
            renamed_folder_path("Parent/Child.name", "New", Some("/")),
            "Parent/New"
        );
        assert_eq!(
            renamed_folder_path("Parent.Child", "New", Some(".")),
            "Parent.New"
        );
        assert_eq!(renamed_folder_path("Parent", "New", None), "New");
    }

    #[test]
    fn index_text_reads_mime_tail_and_limits_size() {
        let raw = b"Subject: hello\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nfirst line\r\nunique tail keyword";
        let (index, text, _) = super::index_parts_from_mime(raw, 1024);
        assert!(index.contains("unique tail keyword"));
        assert!(text
            .as_deref()
            .is_some_and(|t| t.contains("unique tail keyword")));
        let (empty, no_text, no_html) = super::index_parts_from_mime(raw, raw.len() - 1);
        assert_eq!(empty, "");
        assert_eq!(no_text, None);
        assert_eq!(no_html, None);
    }

    use super::*;

    #[test]
    fn build_imap_search_query_handles_ascii_and_utf8() {
        assert_eq!(
            build_imap_search_query("invoice \"2026\""),
            "OR SUBJECT \"invoice \\\"2026\\\"\" TEXT \"invoice \\\"2026\\\"\""
        );
        assert_eq!(
            build_imap_search_query("发票"),
            "CHARSET UTF-8 OR SUBJECT \"发票\" TEXT \"发票\""
        );
    }

    #[test]
    fn xoauth2_authenticator_sends_bearer_then_empty_on_error() {
        use async_imap::Authenticator;
        let mut auth = XOAuth2 {
            user: "user@outlook.com".to_string(),
            token: "test_token_123".to_string(),
            step: 0,
        };
        assert_eq!(
            auth.process(b""),
            b"user=user@outlook.com\x01auth=Bearer test_token_123\x01\x01".to_vec()
        );
        assert_eq!(auth.process(b"{\"status\":\"400\"}"), Vec::<u8>::new());
    }

    #[test]
    fn netease_host_detection_matches_163_126_yeah() {
        assert!(is_netease_host("imap.163.com"));
        assert!(is_netease_host("imap.126.com"));
        assert!(is_netease_host("imap.yeah.net"));
        assert!(!is_netease_host("imap.gmail.com"));
        assert!(!is_netease_host("outlook.office365.com"));
    }

    #[test]
    fn plan_bodystructure_separates_body_inline_cid_small_and_large_attachments() {
        use async_imap::imap_proto::types::{
            BodyContentCommon, BodyContentSinglePart, BodyStructure as Bs, ContentDisposition,
            ContentEncoding, ContentType,
        };
        use std::borrow::Cow;

        fn common(
            ty: &'static str,
            subtype: &'static str,
            disp: Option<(&'static str, Vec<(&'static str, &'static str)>)>,
            params: Vec<(&'static str, &'static str)>,
        ) -> BodyContentCommon<'static> {
            BodyContentCommon {
                ty: ContentType {
                    ty: Cow::Borrowed(ty),
                    subtype: Cow::Borrowed(subtype),
                    params: (!params.is_empty()).then(|| {
                        params
                            .into_iter()
                            .map(|(k, v)| (Cow::Borrowed(k), Cow::Borrowed(v)))
                            .collect()
                    }),
                },
                disposition: disp.map(|(d, dp)| ContentDisposition {
                    ty: Cow::Borrowed(d),
                    params: (!dp.is_empty()).then(|| {
                        dp.into_iter()
                            .map(|(k, v)| (Cow::Borrowed(k), Cow::Borrowed(v)))
                            .collect()
                    }),
                }),
                language: None,
                location: None,
            }
        }
        fn single(
            id: Option<&'static str>,
            enc: ContentEncoding<'static>,
            octets: u32,
        ) -> BodyContentSinglePart<'static> {
            BodyContentSinglePart {
                id: id.map(Cow::Borrowed),
                md5: None,
                description: None,
                transfer_encoding: enc,
                octets,
            }
        }

        let bs = Bs::Multipart {
            common: common("multipart", "mixed", None, vec![]),
            bodies: vec![
                Bs::Multipart {
                    common: common("multipart", "alternative", None, vec![]),
                    bodies: vec![
                        Bs::Text {
                            common: common("text", "plain", None, vec![("charset", "utf-8")]),
                            other: single(None, ContentEncoding::EightBit, 120),
                            lines: 4,
                            extension: None,
                        },
                        Bs::Text {
                            common: common("text", "html", None, vec![("charset", "utf-8")]),
                            other: single(None, ContentEncoding::QuotedPrintable, 300),
                            lines: 8,
                            extension: None,
                        },
                        Bs::Text {
                            common: common("text", "calendar", None, vec![("name", "invite.ics")]),
                            other: single(None, ContentEncoding::Base64, 800),
                            lines: 20,
                            extension: None,
                        },
                    ],
                    extension: None,
                },
                Bs::Basic {
                    common: common("image", "png", Some(("inline", vec![])), vec![]),
                    other: single(Some("<logo@cid>"), ContentEncoding::Base64, 40_000),
                    extension: None,
                },
                Bs::Basic {
                    common: common(
                        "application",
                        "pdf",
                        Some(("attachment", vec![("filename", "small.pdf")])),
                        vec![],
                    ),
                    other: single(None, ContentEncoding::Base64, 800_000),
                    extension: None,
                },
                Bs::Basic {
                    common: common(
                        "application",
                        "zip",
                        Some(("attachment", vec![("filename", "archive.zip")])),
                        vec![],
                    ),
                    other: single(None, ContentEncoding::Base64, 6_000_000),
                    extension: None,
                },
            ],
            extension: None,
        };

        let plan = super::plan_bodystructure_fetch(&bs);
        assert_eq!(plan.body_parts.len(), 2);
        assert_eq!(plan.body_parts[0].section, "1.1");
        assert_eq!(plan.body_parts[1].section, "1.2");

        assert_eq!(plan.inline_cids.len(), 1);
        assert_eq!(plan.inline_cids[0].section, "2");
        assert_eq!(plan.inline_cids[0].cid, "logo@cid");

        assert_eq!(plan.attachments.len(), 3);
        assert_eq!(plan.attachments[0].filename, "invite.ics");
        assert_eq!(plan.attachments[0].section, "1.3");
        assert!(plan.attachments[0].download_now);

        assert_eq!(plan.attachments[1].filename, "small.pdf");
        assert_eq!(plan.attachments[1].section, "3");
        assert_eq!(plan.attachments[1].estimated_size, 584_616);
        assert!(plan.attachments[1].download_now);
        assert!(plan.has_deferred_attachments());

        assert_eq!(plan.attachments[2].filename, "archive.zip");
        assert_eq!(plan.attachments[2].section, "4");
        assert_eq!(plan.attachments[2].estimated_size, 4_384_614);
        assert!(!plan.attachments[2].download_now);
        assert!(!plan.is_pgp_mime);

        let pgp_signed_bs = Bs::Multipart {
            common: common(
                "multipart",
                "signed",
                None,
                vec![("protocol", "application/pgp-signature")],
            ),
            bodies: vec![
                Bs::Multipart {
                    common: common("multipart", "mixed", None, vec![]),
                    bodies: vec![
                        Bs::Text {
                            common: common("text", "plain", None, vec![("charset", "utf-8")]),
                            other: single(None, ContentEncoding::EightBit, 120),
                            lines: 4,
                            extension: None,
                        },
                        Bs::Basic {
                            common: common(
                                "application",
                                "zip",
                                Some(("attachment", vec![("filename", "big.zip")])),
                                vec![],
                            ),
                            other: single(None, ContentEncoding::Base64, 6_000_000),
                            extension: None,
                        },
                    ],
                    extension: None,
                },
                Bs::Basic {
                    common: common("application", "pgp-signature", None, vec![]),
                    other: single(None, ContentEncoding::SevenBit, 512),
                    extension: None,
                },
            ],
            extension: None,
        };
        let pgp_signed_plan = super::plan_bodystructure_fetch(&pgp_signed_bs);
        assert!(pgp_signed_plan.is_pgp_mime);
        assert!(pgp_signed_plan.has_deferred_attachments());

        let smime_signed_bs = Bs::Multipart {
            common: common(
                "multipart",
                "signed",
                None,
                vec![("protocol", "application/pkcs7-signature")],
            ),
            bodies: vec![
                Bs::Text {
                    common: common("text", "plain", None, vec![("charset", "utf-8")]),
                    other: single(None, ContentEncoding::EightBit, 120),
                    lines: 4,
                    extension: None,
                },
                Bs::Basic {
                    common: common("application", "pkcs7-signature", None, vec![]),
                    other: single(None, ContentEncoding::Base64, 512),
                    extension: None,
                },
            ],
            extension: None,
        };
        assert!(!super::plan_bodystructure_fetch(&smime_signed_bs).is_pgp_mime);
    }

    #[test]
    fn rfc2231_and_rfc2183_size_are_decoded_in_bodystructure_plan() {
        use async_imap::imap_proto::types::{
            BodyContentCommon, BodyContentSinglePart, BodyStructure as Bs, ContentDisposition,
            ContentEncoding, ContentType,
        };
        use std::borrow::Cow;

        let bs_single = Bs::Basic {
            common: BodyContentCommon {
                ty: ContentType {
                    ty: Cow::Borrowed("application"),
                    subtype: Cow::Borrowed("pdf"),
                    params: None,
                },
                disposition: Some(ContentDisposition {
                    ty: Cow::Borrowed("attachment"),
                    params: Some(vec![
                        (
                            Cow::Borrowed("filename*"),
                            Cow::Borrowed("utf-8''%E6%B5%8B%E8%AF%95%E6%96%87%E6%A1%A3.pdf"),
                        ),
                        (Cow::Borrowed("size"), Cow::Borrowed("3145728")),
                    ]),
                }),
                language: None,
                location: None,
            },
            other: BodyContentSinglePart {
                id: None,
                md5: None,
                description: None,
                transfer_encoding: ContentEncoding::Base64,
                octets: 4_300_000,
            },
            extension: None,
        };
        let plan_single = super::plan_bodystructure_fetch(&bs_single);
        assert_eq!(plan_single.attachments.len(), 1);
        assert_eq!(plan_single.attachments[0].filename, "测试文档.pdf");
        assert_eq!(plan_single.attachments[0].estimated_size, 3_145_728);
        assert!(!plan_single.attachments[0].download_now);

        let bs_cont = Bs::Basic {
            common: BodyContentCommon {
                ty: ContentType {
                    ty: Cow::Borrowed("application"),
                    subtype: Cow::Borrowed("octet-stream"),
                    params: Some(vec![
                        (
                            Cow::Borrowed("name*0*"),
                            Cow::Borrowed("utf-8''%E4%B8%AD%E6%96%87"),
                        ),
                        (
                            Cow::Borrowed("name*1*"),
                            Cow::Borrowed("%E9%99%84%E4%BB%B6"),
                        ),
                        (Cow::Borrowed("name*2"), Cow::Borrowed(".bin")),
                    ]),
                },
                disposition: None,
                language: None,
                location: None,
            },
            other: BodyContentSinglePart {
                id: None,
                md5: None,
                description: None,
                transfer_encoding: ContentEncoding::Binary,
                octets: 512,
            },
            extension: None,
        };
        let plan_cont = super::plan_bodystructure_fetch(&bs_cont);
        assert_eq!(plan_cont.attachments[0].filename, "中文附件.bin");
        assert!(plan_cont.attachments[0].download_now);
        assert!(!plan_cont.has_deferred_attachments());
    }

    #[test]
    fn select_fallback_attachment_matches_case_and_sanitized_names() {
        let raw = concat!(
            "Subject: Att Test\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"B1\"\r\n\r\n",
            "--B1\r\n",
            "Content-Type: text/plain\r\n\r\nhello\r\n",
            "--B1\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment; filename=\"Report:2026?.bin\"\r\n\r\nfirst-bytes\r\n",
            "--B1\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename=\"Summary.PDF\"\r\n\r\nsecond-bytes\r\n",
            "--B1--\r\n"
        );
        let parsed = MessageParser::default().parse(raw.as_bytes()).unwrap();
        assert_eq!(
            super::select_fallback_attachment(&parsed, "summary.pdf").as_deref(),
            Some(b"second-bytes".as_slice())
        );
        assert_eq!(
            super::select_fallback_attachment(&parsed, "Report_2026_.bin").as_deref(),
            Some(b"first-bytes".as_slice())
        );
    }

    #[test]
    fn decode_binary_and_text_sections_via_mail_parser() {
        use base64::Engine as _;
        let payload = b"PDF-binary-\x00\xFF-data";
        let b64 = base64::engine::general_purpose::STANDARD.encode(payload);
        let decoded = super::decode_binary_section(b64.as_bytes(), "application/pdf", "base64");
        assert_eq!(decoded, payload);

        let text_b64 =
            base64::engine::general_purpose::STANDARD.encode("你好 MIME 正文".as_bytes());
        let decoded_text = super::decode_text_section(
            text_b64.as_bytes(),
            "text/plain",
            Some("utf-8"),
            "base64",
            false,
        );
        assert_eq!(decoded_text.as_deref(), Some("你好 MIME 正文"));
    }

    #[test]
    fn decode_imap_mutf7_decodes_gmail_chinese_labels_and_passes_invalid() {
        assert_eq!(decode_imap_mutf7("&g0l6Pw-"), "草稿");
        assert_eq!(decode_imap_mutf7("&kc2JgQ-"), "重要");
        assert_eq!(decode_imap_mutf7("&XfJSoGYfaAc-"), "已加星标");
        assert_eq!(decode_imap_mutf7("&V4NXPpCuTvY-"), "垃圾邮件");
        assert_eq!(decode_imap_mutf7("&XfJSIJZkkK5O9g-"), "已删除邮件");
        assert_eq!(decode_imap_mutf7("&YkBnCZCuTvY-"), "所有邮件");
        assert_eq!(decode_imap_mutf7("R&-D"), "R&D");
        assert_eq!(decode_imap_mutf7("&2D3eQg-"), "🙂");
        assert_eq!(decode_imap_mutf7("Tom & Jerry"), "Tom & Jerry");
        assert_eq!(decode_imap_mutf7("&!!!-"), "&!!!-");
        assert_eq!(decode_imap_mutf7("&"), "&");
        assert_eq!(decode_imap_mutf7("已加星标"), "已加星标");
    }

    #[test]
    fn resolve_imap_folders_filters_noselect_maps_special_use_and_decodes_leaves() {
        let (no_select, role) = classify_imap_attributes(&[
            NameAttribute::Extension("\\HasChildren".into()),
            NameAttribute::Extension("\\Noselect".into()),
        ]);
        assert!(no_select);
        assert_eq!(role, None);

        let entries = vec![
            RawImapFolderEntry {
                path: "INBOX".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: None,
            },
            RawImapFolderEntry {
                path: "[Gmail]".to_string(),
                delimiter: Some("/".to_string()),
                no_select: classify_imap_attributes(&[
                    NameAttribute::NoSelect,
                    NameAttribute::Extension("\\HasChildren".into()),
                ])
                .0,
                special_role: None,
            },
            RawImapFolderEntry {
                path: "[Gmail]/&g0l6Pw-".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: classify_imap_attributes(&[NameAttribute::Drafts]).1,
            },
            RawImapFolderEntry {
                path: "[Gmail]/&XfJT0ZABkK5O9g-".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: classify_imap_attributes(&[NameAttribute::Sent]).1,
            },
            RawImapFolderEntry {
                path: "[Gmail]/&XfJSIJZkkK5O9g-".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: classify_imap_attributes(&[NameAttribute::Trash]).1,
            },
            RawImapFolderEntry {
                path: "[Gmail]/&V4NXPpCuTvY-".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: classify_imap_attributes(&[NameAttribute::Junk]).1,
            },
            RawImapFolderEntry {
                path: "[Gmail]/&XfJSoGYfaAc-".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: classify_imap_attributes(&[NameAttribute::Flagged]).1,
            },
            RawImapFolderEntry {
                path: "[Gmail]/&kc2JgQ-".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: classify_imap_attributes(&[NameAttribute::Extension(
                    "\\Important".into(),
                )])
                .1,
            },
            RawImapFolderEntry {
                path: "[Gmail]/&YkBnCZCuTvY-".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: classify_imap_attributes(&[NameAttribute::All]).1,
            },
            // 同名顶层自定义标签不应在已有真实 \Trash 时冒充 "已删除"。
            RawImapFolderEntry {
                path: "Trash".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: None,
            },
            // 多级中文自定义目录保留完整 MUTF-7 路径，显示名取解码后叶子段。
            RawImapFolderEntry {
                path: "&XeVPXA-".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: None,
            },
            RawImapFolderEntry {
                path: "&XeVPXA-/&mHl27g-A".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: None,
            },
        ];

        let got = resolve_imap_folders(&entries);
        let pairs: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.name.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("INBOX", "收件箱"),
                ("[Gmail]/&g0l6Pw-", "草稿箱"),
                ("[Gmail]/&XfJT0ZABkK5O9g-", "已发送"),
                ("[Gmail]/&XfJSIJZkkK5O9g-", "已删除"),
                ("[Gmail]/&V4NXPpCuTvY-", "垃圾邮件"),
                ("[Gmail]/&XfJSoGYfaAc-", "已加星标"),
                ("[Gmail]/&kc2JgQ-", "重要"),
                ("[Gmail]/&YkBnCZCuTvY-", "所有邮件"),
                ("Trash", "Trash"),
                ("&XeVPXA-", "工作"),
                ("&XeVPXA-/&mHl27g-A", "项目A"),
            ]
        );
    }

    #[test]
    fn resolve_imap_folders_falls_back_by_leaf_name_without_special_use() {
        let entries = vec![
            RawImapFolderEntry {
                path: "INBOX".to_string(),
                delimiter: Some(".".to_string()),
                no_select: false,
                special_role: None,
            },
            RawImapFolderEntry {
                path: "INBOX.Sent".to_string(),
                delimiter: Some(".".to_string()),
                no_select: false,
                special_role: None,
            },
            RawImapFolderEntry {
                path: "Archive".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: None,
            },
            RawImapFolderEntry {
                path: "Archive/2020/Sent".to_string(),
                delimiter: Some("/".to_string()),
                no_select: false,
                special_role: None,
            },
            RawImapFolderEntry {
                path: "Sent Messages".to_string(),
                delimiter: None,
                no_select: false,
                special_role: None,
            },
        ];

        let got = resolve_imap_folders(&entries);
        let pairs: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.name.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("INBOX", "收件箱"),
                ("INBOX.Sent", "已发送"),
                ("Archive", "归档"),
                ("Archive/2020/Sent", "Sent"),
                ("Sent Messages", "已发送"),
            ]
        );
    }

    /// 自动清空只对服务端挑出的 UID 打删除标志并 `UID EXPUNGE`，
    /// 本文件夹里早被标 `\Deleted` 的无关邮件不会被顺带清掉（不是整箱 EXPUNGE）。
    #[tokio::test]
    async fn auto_empty_expunge_sends_only_the_given_uids() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client, server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let mut io = BufReader::new(server);
            let mut seen: Vec<String> = Vec::new();
            // LOGIN
            let mut line = String::new();
            io.read_line(&mut line).await.unwrap();
            let (tag, _) = line.trim_end().split_once(' ').unwrap();
            io.get_mut()
                .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                .await
                .unwrap();
            for _ in 0..2 {
                let mut line = String::new();
                io.read_line(&mut line).await.unwrap();
                let (tag, cmd) = line.trim_end().split_once(' ').unwrap();
                seen.push(cmd.to_string());
                io.get_mut()
                    .write_all(format!("{tag} OK done\r\n").as_bytes())
                    .await
                    .unwrap();
            }
            let mut extra = String::new();
            assert_eq!(io.read_line(&mut extra).await.unwrap(), 0);
            seen
        });
        let mut session = async_imap::Client::new(client)
            .login("test", "test")
            .await
            .unwrap();
        super::auto_empty_expunge_uids(&mut session, &[7, 8])
            .await
            .unwrap();
        drop(session);
        assert_eq!(
            server_task.await.unwrap(),
            vec![
                "UID STORE 7,8 +FLAGS.SILENT (\\Deleted)".to_string(),
                "UID EXPUNGE 7,8".to_string(),
            ]
        );
    }

    /// 空集合什么都不发：不能把整箱邮件连带清除。
    #[tokio::test]
    async fn auto_empty_expunge_skips_an_empty_set() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client, server) = tokio::io::duplex(2048);
        let server_task = tokio::spawn(async move {
            let mut io = BufReader::new(server);
            let mut line = String::new();
            io.read_line(&mut line).await.unwrap();
            let (tag, _) = line.trim_end().split_once(' ').unwrap();
            io.get_mut()
                .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                .await
                .unwrap();
            let mut extra = String::new();
            assert_eq!(io.read_line(&mut extra).await.unwrap(), 0);
        });
        let mut session = async_imap::Client::new(client)
            .login("test", "test")
            .await
            .unwrap();
        super::auto_empty_expunge_uids(&mut session, &[])
            .await
            .unwrap();
        drop(session);
        server_task.await.unwrap();
    }

    #[test]
    fn auto_empty_uid_set_is_comma_joined() {
        assert_eq!(super::uid_set(&[3, 1, 2]), "3,1,2");
    }

    #[tokio::test]
    async fn auto_empty_aborts_when_uidvalidity_mismatch() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client, server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let mut io = BufReader::new(server);
            // LOGIN
            let mut line = String::new();
            io.read_line(&mut line).await.unwrap();
            let (tag, _) = line.trim_end().split_once(' ').unwrap();
            io.get_mut()
                .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                .await
                .unwrap();
            // SELECT Trash (returns UIDVALIDITY 99, different from expected 42)
            let mut line = String::new();
            io.read_line(&mut line).await.unwrap();
            let (tag, _) = line.trim_end().split_once(' ').unwrap();
            io.get_mut()
                .write_all(
                    format!(
                        "* 2 EXISTS\r\n* OK [UIDVALIDITY 99] UIDs valid\r\n{tag} OK [READ-WRITE] SELECT completed\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            // Must NOT receive CAPABILITY / UID STORE / UID EXPUNGE.
            let mut extra = String::new();
            assert_eq!(io.read_line(&mut extra).await.unwrap(), 0);
        });
        let mut session = async_imap::Client::new(client)
            .login("test", "test")
            .await
            .unwrap();
        let (confirmed, err) =
            super::delete_uids_in_session(&mut session, "Trash", 42, &[7, 8], 10).await;
        drop(session);
        server_task.await.unwrap();
        assert!(confirmed.is_empty());
        assert!(err.is_some_and(|e| e.contains("UIDVALIDITY")));
    }

    #[test]
    fn partial_fetch_header_fields_includes_message_id() {
        assert!(
            super::PARTIAL_FETCH_HEADER_FIELDS.contains("MESSAGE-ID"),
            "{}",
            super::PARTIAL_FETCH_HEADER_FIELDS
        );
    }

    #[tokio::test]
    async fn delete_uids_in_session_returns_confirmed_uids_on_midway_failure() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client, server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let mut io = BufReader::new(server);
            for step in 0..7 {
                let mut line = String::new();
                if io.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let trimmed = line.trim_end();
                let (tag, cmd) = trimmed.split_once(' ').unwrap();
                let upper = cmd.to_ascii_uppercase();
                if upper.starts_with("LOGIN ") {
                    io.get_mut()
                        .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                        .await
                        .unwrap();
                } else if upper.starts_with("SELECT ") {
                    io.get_mut()
                        .write_all(
                            format!("* 3 EXISTS\r\n{tag} OK [READ-WRITE] selected\r\n").as_bytes(),
                        )
                        .await
                        .unwrap();
                } else if upper == "CAPABILITY" {
                    io.get_mut()
                        .write_all(
                            format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK cap\r\n")
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                } else if upper.starts_with("UID STORE 11,12")
                    || upper.starts_with("UID EXPUNGE 11,12")
                {
                    io.get_mut()
                        .write_all(format!("{tag} OK batch1\r\n").as_bytes())
                        .await
                        .unwrap();
                } else if upper.starts_with("UID STORE 13") {
                    io.get_mut()
                        .write_all(format!("{tag} NO temporary failure\r\n").as_bytes())
                        .await
                        .unwrap();
                    break;
                } else {
                    panic!("unexpected step {step}: {trimmed}");
                }
            }
        });

        let mut session = async_imap::Client::new(client)
            .login("test", "test")
            .await
            .unwrap();
        let (confirmed, err) =
            super::delete_uids_in_session(&mut session, "Trash", 0, &[11, 12, 13], 2).await;
        assert_eq!(confirmed, vec![11, 12]);
        assert!(err.is_some(), "中途失败应同时返回错误信息");
        drop(session);
        server_task.await.unwrap();
    }

    #[test]
    fn decode_rfc2231_param_handles_non_ascii_param_keys_without_panic() {
        use std::borrow::Cow;
        let params = Some(vec![
            (Cow::Borrowed("附件名称*0"), Cow::Borrowed("abc")),
            (
                Cow::Borrowed("filename*0*"),
                Cow::Borrowed("utf-8''%E4%B8%AD%E6%96%87"),
            ),
            (Cow::Borrowed("filename*1*"), Cow::Borrowed(".txt")),
        ]);
        assert_eq!(
            super::decode_rfc2231_param(&params, "filename").as_deref(),
            Some("中文.txt")
        );

        let non_ascii_only = Some(vec![(
            Cow::Borrowed("文件名*0"),
            Cow::Borrowed("report.pdf"),
        )]);
        assert_eq!(
            super::decode_rfc2231_param(&non_ascii_only, "filename"),
            None
        );
    }

    #[tokio::test]
    async fn read_imap_greeting_accepts_ok_and_rejects_bye_or_eof() {
        use tokio::io::AsyncWriteExt;

        let (client_ok, mut server_ok) = tokio::io::duplex(256);
        server_ok
            .write_all(b"* OK IMAP4rev1 ready\r\n")
            .await
            .unwrap();
        let mut c_ok = async_imap::Client::new(client_ok);
        assert!(super::read_imap_greeting(&mut c_ok).await.is_ok());

        let (client_bye, mut server_bye) = tokio::io::duplex(256);
        server_bye
            .write_all(b"* BYE server maintenance\r\n")
            .await
            .unwrap();
        let mut c_bye = async_imap::Client::new(client_bye);
        let err = super::read_imap_greeting(&mut c_bye).await.unwrap_err();
        assert!(err.contains("BYE"), "{err}");

        let (client_eof, server_eof) = tokio::io::duplex(256);
        drop(server_eof);
        let mut c_eof = async_imap::Client::new(client_eof);
        assert!(super::read_imap_greeting(&mut c_eof).await.is_err());
    }

    #[tokio::test]
    async fn move_selected_uid_falls_back_to_copy_store_expunge_when_move_absent() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client, server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let mut io = BufReader::new(server);
            let mut seen_cmds = Vec::new();
            loop {
                let mut line = String::new();
                if io.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let trimmed = line.trim_end();
                let (tag, cmd) = trimmed.split_once(' ').unwrap();
                seen_cmds.push(cmd.to_string());
                let upper = cmd.to_ascii_uppercase();
                if upper.starts_with("LOGIN ") {
                    io.get_mut()
                        .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                        .await
                        .unwrap();
                } else if upper == "CAPABILITY" {
                    io.get_mut()
                        .write_all(
                            format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK cap\r\n")
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                } else if upper.starts_with("UID COPY 42 \"ARCHIVE BOX\"")
                    || upper.starts_with("UID STORE 42 +FLAGS.SILENT (\\DELETED)")
                    || upper.starts_with("UID EXPUNGE 42")
                {
                    io.get_mut()
                        .write_all(format!("{tag} OK done\r\n").as_bytes())
                        .await
                        .unwrap();
                } else {
                    panic!("unexpected command: {trimmed}");
                }
            }
            seen_cmds
        });

        let mut session = async_imap::Client::new(client)
            .login("test", "test")
            .await
            .unwrap();
        super::move_selected_uid(&mut session, 42, "Archive Box")
            .await
            .unwrap();
        drop(session);
        let cmds = server_task.await.unwrap();
        assert!(cmds.iter().any(|c| c == "UID COPY 42 \"Archive Box\""));
        assert!(cmds
            .iter()
            .any(|c| c == "UID STORE 42 +FLAGS.SILENT (\\Deleted)"));
        assert!(cmds.iter().any(|c| c == "UID EXPUNGE 42"));
    }

    #[tokio::test]
    async fn verify_uid_validity_rejects_mismatch_on_select() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client, server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let mut io = BufReader::new(server);
            for _ in 0..2 {
                let mut line = String::new();
                if io.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let (tag, cmd) = line.trim_end().split_once(' ').unwrap();
                if cmd.to_ascii_uppercase().starts_with("LOGIN ") {
                    io.get_mut()
                        .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                        .await
                        .unwrap();
                } else if cmd.to_ascii_uppercase().starts_with("SELECT ") {
                    io.get_mut()
                        .write_all(
                            format!(
                                "* 1 EXISTS\r\n* OK [UIDVALIDITY 88] ok\r\n{tag} OK selected\r\n"
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                }
            }
        });
        let mut session = async_imap::Client::new(client)
            .login("test", "test")
            .await
            .unwrap();
        let mb = session.select("INBOX").await.unwrap();
        assert_eq!(
            super::verify_uid_validity(&mb, Some(77)).unwrap_err(),
            "UIDVALIDITY_CHANGED"
        );
        assert!(super::verify_uid_validity(&mb, Some(88)).is_ok());
        assert!(super::verify_uid_validity(&mb, None).is_ok());
        assert!(super::verify_uid_validity(&mb, Some(0)).is_ok());
        drop(session);
        server_task.await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn tcp_keepalive_enables_so_keepalive_on_socket() {
        use std::os::windows::io::AsRawSocket;

        const SOL_SOCKET: i32 = 0xffff;
        const SO_KEEPALIVE: i32 = 0x0008;

        #[link(name = "ws2_32")]
        extern "system" {
            fn getsockopt(
                s: usize,
                level: i32,
                optname: i32,
                optval: *mut u8,
                optlen: *mut i32,
            ) -> i32;
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        super::configure_tcp_keepalive(&client);

        let mut val: i32 = 0;
        let mut len: i32 = std::mem::size_of::<i32>() as i32;
        let rc = unsafe {
            getsockopt(
                client.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_KEEPALIVE,
                (&mut val as *mut i32).cast::<u8>(),
                &mut len,
            )
        };
        assert_eq!(rc, 0);
        assert_ne!(val, 0, "SO_KEEPALIVE should be enabled");
        let _ = accept.await.unwrap();
    }

    struct DuplexConnector {
        connect_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        drop_after_first_store: bool,
        supports_move: bool,
        inbox_uid_validity: u32,
        archive_uid_validity: u32,
        transcript: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    }

    impl super::ImapSessionConnector for DuplexConnector {
        type Stream = tokio::io::DuplexStream;

        fn connect(
            &mut self,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<async_imap::Session<Self::Stream>, String>>
                    + Send
                    + '_,
            >,
        > {
            use std::sync::atomic::Ordering;
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

            let attempt = self.connect_count.fetch_add(1, Ordering::SeqCst) + 1;
            let drop_first = self.drop_after_first_store && attempt == 1;
            let supports_move = self.supports_move;
            let inbox_v = self.inbox_uid_validity;
            let archive_v = self.archive_uid_validity;
            let transcript = std::sync::Arc::clone(&self.transcript);

            Box::pin(async move {
                let (client, server) = tokio::io::duplex(8192);
                tokio::spawn(async move {
                    let mut io = BufReader::new(server);
                    let mut cmds = Vec::new();
                    let mut stores_seen = 0usize;
                    loop {
                        let mut line = String::new();
                        let n = match io.read_line(&mut line).await {
                            Ok(n) => n,
                            Err(_) => break,
                        };
                        if n == 0 {
                            break;
                        }
                        let trimmed = line.trim_end();
                        let Some((tag, cmd)) = trimmed.split_once(' ') else {
                            break;
                        };
                        cmds.push(cmd.to_string());
                        let upper = cmd.to_ascii_uppercase();
                        if upper.starts_with("LOGIN ") {
                            let _ = io
                                .get_mut()
                                .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                                .await;
                        } else if upper.starts_with("SELECT ") {
                            let validity = if upper.contains("ARCHIVE") {
                                archive_v
                            } else {
                                inbox_v
                            };
                            let _ = io
                                .get_mut()
                                .write_all(
                                    format!(
                                        "* 5 EXISTS\r\n* OK [UIDVALIDITY {validity}] ok\r\n{tag} OK [READ-WRITE] selected\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        } else if upper == "CAPABILITY" {
                            let cap_line = if supports_move {
                                "* CAPABILITY IMAP4rev1 MOVE UIDPLUS"
                            } else {
                                "* CAPABILITY IMAP4rev1 UIDPLUS"
                            };
                            let _ = io
                                .get_mut()
                                .write_all(format!("{cap_line}\r\n{tag} OK cap\r\n").as_bytes())
                                .await;
                        } else if upper.starts_with("UID STORE ") {
                            stores_seen += 1;
                            if drop_first && stores_seen == 2 {
                                // 模拟第二条命令前/中对端意外断线（直接 EOF）。
                                break;
                            }
                            let _ = io
                                .get_mut()
                                .write_all(format!("{tag} OK stored\r\n").as_bytes())
                                .await;
                        } else if upper.starts_with("UID MOVE ") {
                            if upper.contains("FORBIDDEN") {
                                let _ = io
                                    .get_mut()
                                    .write_all(format!("{tag} NO mailbox forbidden\r\n").as_bytes())
                                    .await;
                            } else {
                                let _ = io
                                    .get_mut()
                                    .write_all(format!("{tag} OK moved\r\n").as_bytes())
                                    .await;
                            }
                        } else if upper.starts_with("UID COPY ") {
                            let _ = io
                                .get_mut()
                                .write_all(format!("{tag} OK copied\r\n").as_bytes())
                                .await;
                        } else if upper.starts_with("UID EXPUNGE ") {
                            let _ = io
                                .get_mut()
                                .write_all(format!("{tag} OK expunged\r\n").as_bytes())
                                .await;
                        } else if upper == "LOGOUT" {
                            let _ = io
                                .get_mut()
                                .write_all(format!("* BYE bye\r\n{tag} OK logout\r\n").as_bytes())
                                .await;
                            break;
                        } else {
                            let _ = io
                                .get_mut()
                                .write_all(format!("{tag} BAD unexpected\r\n").as_bytes())
                                .await;
                        }
                    }
                    transcript.lock().unwrap().push(cmds);
                });

                async_imap::Client::new(client)
                    .login("test", "test")
                    .await
                    .map_err(|(e, _)| format!("mock login failed: {e}"))
            })
        }
    }

    #[tokio::test]
    async fn managed_session_reuses_connection_and_switches_folder_on_demand() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let connect_count = Arc::new(AtomicUsize::new(0));
        let transcript = Arc::new(Mutex::new(Vec::new()));
        let mut session = super::ManagedImapSession::new(DuplexConnector {
            connect_count: Arc::clone(&connect_count),
            drop_after_first_store: false,
            supports_move: true,
            inbox_uid_validity: 100,
            archive_uid_validity: 200,
            transcript: Arc::clone(&transcript),
        });

        assert!(!session.is_connected());
        session
            .set_flag("INBOX", 10, "\\Seen", true, Some(100))
            .await
            .unwrap();
        session
            .set_flag("INBOX", 11, "\\Flagged", true, Some(100))
            .await
            .unwrap();
        session
            .move_message("INBOX", 12, "Archive", Some(100))
            .await
            .unwrap();
        session
            .move_message("INBOX", 13, "Trash", Some(100))
            .await
            .unwrap();
        assert_eq!(session.selected_folder(), Some("INBOX"));
        assert_eq!(session.selected_uid_validity(), Some(100));

        // 切换到另一邮箱时才发送新的 SELECT；随后在该邮箱连续操作继续复用。
        session
            .set_flag("Archive", 20, "\\Seen", false, Some(200))
            .await
            .unwrap();
        session
            .set_flag("Archive", 21, "\\Seen", true, Some(200))
            .await
            .unwrap();
        assert_eq!(session.selected_folder(), Some("Archive"));
        assert_eq!(session.selected_uid_validity(), Some(200));

        session.close().await;

        assert_eq!(connect_count.load(Ordering::SeqCst), 1);
        let log = transcript.lock().unwrap();
        assert_eq!(log.len(), 1);
        let select_cmds: Vec<&String> = log[0]
            .iter()
            .filter(|c| c.to_ascii_uppercase().starts_with("SELECT "))
            .collect();
        assert_eq!(select_cmds, vec!["SELECT \"INBOX\"", "SELECT \"Archive\""]);
        let cap_cmds = log[0]
            .iter()
            .filter(|c| c.eq_ignore_ascii_case("CAPABILITY"))
            .count();
        assert_eq!(cap_cmds, 1, "CAPABILITY 应在单次连接内缓存复用");
    }

    #[tokio::test]
    async fn managed_session_recovers_once_on_transport_drop_but_not_protocol_no() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let connect_count = Arc::new(AtomicUsize::new(0));
        let transcript = Arc::new(Mutex::new(Vec::new()));
        let mut session = super::ManagedImapSession::new(DuplexConnector {
            connect_count: Arc::clone(&connect_count),
            drop_after_first_store: true,
            supports_move: true,
            inbox_uid_validity: 100,
            archive_uid_validity: 200,
            transcript: Arc::clone(&transcript),
        });

        // 第 1 条命令正常执行。
        session
            .set_flag("INBOX", 1, "\\Seen", true, Some(100))
            .await
            .unwrap();
        // 第 2 条命令遇到对端断开：应自动重建第 2 条连接、重选 INBOX 并完成重试。
        session
            .set_flag("INBOX", 2, "\\Seen", true, Some(100))
            .await
            .unwrap();
        assert_eq!(connect_count.load(Ordering::SeqCst), 2);

        // IMAP NO 属于协议拒绝，不应触发重建连接，且会话仍可继续后续命令。
        let err = session
            .move_message("INBOX", 3, "FORBIDDEN", Some(100))
            .await
            .unwrap_err();
        assert!(err.contains("失败"), "{err}");
        assert_eq!(connect_count.load(Ordering::SeqCst), 2);

        session
            .set_flag("INBOX", 4, "\\Flagged", true, Some(100))
            .await
            .unwrap();
        assert_eq!(connect_count.load(Ordering::SeqCst), 2);
        session.close().await;
    }

    #[tokio::test]
    async fn managed_session_aborts_on_uidvalidity_mismatch_without_reconnect() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let connect_count = Arc::new(AtomicUsize::new(0));
        let transcript = Arc::new(Mutex::new(Vec::new()));
        let mut session = super::ManagedImapSession::new(DuplexConnector {
            connect_count: Arc::clone(&connect_count),
            drop_after_first_store: false,
            supports_move: true,
            inbox_uid_validity: 300,
            archive_uid_validity: 400,
            transcript: Arc::clone(&transcript),
        });

        let err = session
            .move_message("INBOX", 9, "Archive", Some(100))
            .await
            .unwrap_err();
        assert_eq!(err, "UIDVALIDITY_CHANGED");
        assert_eq!(connect_count.load(Ordering::SeqCst), 1);

        // 即使已经在 INBOX 上缓存了新 UIDVALIDITY=300，传入旧 expected=100 仍必须拒绝。
        let err2 = session
            .set_flag("INBOX", 9, "\\Seen", true, Some(100))
            .await
            .unwrap_err();
        assert_eq!(err2, "UIDVALIDITY_CHANGED");
        assert_eq!(connect_count.load(Ordering::SeqCst), 1);

        session.close().await;
        let log = transcript.lock().unwrap();
        assert!(
            !log[0].iter().any(|c| c.starts_with("UID ")),
            "UIDVALIDITY 不一致时不得下发任何 UID STORE/MOVE"
        );
    }

    #[tokio::test]
    async fn managed_session_batches_flags_moves_and_delete_fallback_on_single_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let connect_count = Arc::new(AtomicUsize::new(0));
        let transcript = Arc::new(Mutex::new(Vec::new()));
        let mut session = super::ManagedImapSession::new(DuplexConnector {
            connect_count: Arc::clone(&connect_count),
            drop_after_first_store: false,
            supports_move: false,
            inbox_uid_validity: 55,
            archive_uid_validity: 66,
            transcript: Arc::clone(&transcript),
        });

        session
            .set_flags_batch("INBOX", &[0, 10, 11, 12], "\\Seen", true, Some(55))
            .await
            .unwrap();
        session
            .move_messages_batch("INBOX", &[10, 11], "Archive Box", Some(55))
            .await
            .unwrap();
        session.delete_message("INBOX", 12, Some(55)).await.unwrap();
        session.close().await;

        assert_eq!(connect_count.load(Ordering::SeqCst), 1);
        let log = transcript.lock().unwrap();
        assert_eq!(log.len(), 1);
        let cmds = &log[0];
        assert!(cmds
            .iter()
            .any(|c| c == "UID STORE 10,11,12 +FLAGS.SILENT (\\Seen)"));
        assert!(cmds.iter().any(|c| c == "UID COPY 10,11 \"Archive Box\""));
        assert!(cmds.iter().any(|c| c == "UID EXPUNGE 10,11"));
        assert!(cmds.iter().any(|c| c == "UID EXPUNGE 12"));
        assert_eq!(
            cmds.iter()
                .filter(|c| c.eq_ignore_ascii_case("CAPABILITY"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn managed_session_copy_expunge_reconnect_does_not_duplicate_uid_copy() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let connect_count = Arc::new(AtomicUsize::new(0));
        let transcript = Arc::new(Mutex::new(Vec::new()));
        let mut session = super::ManagedImapSession::new(DuplexConnector {
            connect_count: Arc::clone(&connect_count),
            drop_after_first_store: true,
            supports_move: false,
            inbox_uid_validity: 55,
            archive_uid_validity: 66,
            transcript: Arc::clone(&transcript),
        });

        // 先执行一次 UID STORE（stores_seen = 1），随后的 move_message 在 UID COPY 成功后于 STORE \Deleted 阶段断线（stores_seen = 2）。
        session
            .set_flag("INBOX", 1, "\\Seen", true, Some(55))
            .await
            .unwrap();
        session
            .move_message("INBOX", 2, "Archive", Some(55))
            .await
            .unwrap();
        session.close().await;

        assert_eq!(connect_count.load(Ordering::SeqCst), 2);
        let log = transcript.lock().unwrap();
        assert_eq!(log.len(), 2);
        let copy_count: usize = log
            .iter()
            .flatten()
            .filter(|c| c.starts_with("UID COPY "))
            .count();
        assert_eq!(copy_count, 1, "EXPUNGE 阶段断线重连不得重复下发 UID COPY");
        assert!(
            !log[1].iter().any(|c| c.starts_with("UID COPY ")),
            "重连会话只应补发 STORE \\Deleted 与 UID EXPUNGE: {:?}",
            log[1]
        );
        assert!(log[1]
            .iter()
            .any(|c| c == "UID STORE 2 +FLAGS.SILENT (\\Deleted)"));
        assert!(log[1].iter().any(|c| c == "UID EXPUNGE 2"));
    }

    #[test]
    fn index_batch_skips_pgp_protected_messages_and_extracts_fallback_from() {
        let plain = b"From: alice@example.com\r\nContent-Type: text/plain\r\n\r\nHello world";
        let (uid, idx, full) = super::index_batch_entry_from_bytes(10, plain, 262_144, &[]);
        assert_eq!(uid, 10);
        assert_eq!(idx, "Hello world");
        assert!(full.is_some());

        let pgp_mime = concat!(
            "From: alice@example.com\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"bnd\"\r\n\r\n",
            "--bnd\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n",
            "--bnd\r\nContent-Type: application/octet-stream\r\n\r\n-----BEGIN PGP MESSAGE-----\r\ncipher\r\n-----END PGP MESSAGE-----\r\n",
            "--bnd--\r\n"
        );
        let (uid_pgp, idx_pgp, full_pgp) =
            super::index_batch_entry_from_bytes(11, pgp_mime.as_bytes(), 262_144, &[]);
        assert_eq!(uid_pgp, 11);
        assert!(idx_pgp.is_empty());
        assert!(full_pgp.is_none());

        let inline_pgp = concat!(
            "From: alice@example.com\r\n",
            "Content-Type: text/plain\r\n\r\n",
            "-----BEGIN PGP MESSAGE-----\r\ncipher\r\n-----END PGP MESSAGE-----\r\n"
        );
        let (_, idx_inline, full_inline) =
            super::index_batch_entry_from_bytes(12, inline_pgp.as_bytes(), 262_144, &[]);
        assert!(idx_inline.is_empty());
        assert!(full_inline.is_none());

        let meta = super::parse_header_metadata(
            b"From: Alice <alice@example.com>\r\nSubject: Hi\r\n",
            &[],
        );
        assert_eq!(meta.fallback_from.as_deref(), Some("alice@example.com"));
    }

    #[test]
    fn parse_quota_response_handles_standard_empty_and_malformed() {
        assert_eq!(
            super::parse_quota_response("* QUOTA \"\" (STORAGE 1024 10240)"),
            Some((1024 * 1024, 10240 * 1024))
        );
        assert_eq!(
            super::parse_quota_response(
                "* QUOTAROOT \"INBOX\" \"\"\r\n* QUOTA \"INBOX\" (MESSAGE 12 1000 storage 512 2048)\r\n"
            ),
            Some((512 * 1024, 2048 * 1024))
        );
        assert_eq!(super::parse_quota_response("* QUOTA \"\" ()"), None);
        assert_eq!(
            super::parse_quota_response("* QUOTA \"\" (MESSAGE 10 500)"),
            None
        );
        assert_eq!(
            super::parse_quota_response("BAD command not supported"),
            None
        );
        assert_eq!(
            super::parse_quota_response("* QUOTA \"\" (STORAGE abc 10240)"),
            None
        );
    }
}
