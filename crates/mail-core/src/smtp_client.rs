//! Async SMTP client supporting TLS/STARTTLS, attachments, and uncertain-delivery detection.

use std::path::Path;
use std::time::Duration;

use lettre::message::{Attachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, DEFAULT_MECHANISMS};
use lettre::transport::smtp::client::{AsyncSmtpConnection, AsyncTokioStream, TlsParameters};
use lettre::transport::smtp::commands::{Data, Mail, Rcpt};
use lettre::transport::smtp::extension::{ClientId, Extension, MailBodyParameter, MailParameter};
use lettre::transport::smtp::response::Severity;
use lettre::Message;

use crate::config::{AccountConfig, SecurityMode};

const SMTP_TIMEOUT: Duration = Duration::from_secs(25);

/// Outcome of an SMTP send attempt.
#[derive(Debug)]
pub enum SendOutcome {
    Accepted,
    /// Clear pre-send or server rejection (safe to edit/retry).
    Failed(String),
    /// Connection dropped or timed out after DATA; server state is unknown.
    Uncertain(String),
}

fn resolve_smtp_credentials(
    account: &AccountConfig,
    password: &str,
) -> Result<(String, Credentials), String> {
    if account.smtp_host.trim().is_empty() {
        return Err("SMTP 主机地址不能为空".to_string());
    }

    if account.smtp_separate_credentials && password.is_empty() {
        return Err("启用独立 SMTP 凭据时必须提供 SMTP 密码或授权码".to_string());
    }
    let username = if account.smtp_separate_credentials && !account.smtp_username.trim().is_empty()
    {
        account.smtp_username.clone()
    } else if !account.imap_username.trim().is_empty() {
        account.imap_username.clone()
    } else {
        account.email.clone()
    };

    let creds = Credentials::new(username.clone(), password.to_string());
    Ok((username, creds))
}

#[derive(Debug)]
struct TlsSmtpStream(async_native_tls::TlsStream<tokio::net::TcpStream>);

impl tokio::io::AsyncRead for TlsSmtpStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for TlsSmtpStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl AsyncTokioStream for TlsSmtpStream {
    fn peer_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.0.get_ref().peer_addr()
    }
}

async fn connect_and_auth_smtp(
    account: &AccountConfig,
    password: &str,
) -> Result<AsyncSmtpConnection, String> {
    let (_, creds) = resolve_smtp_credentials(account, password)?;
    let tcp = crate::proxy::connect_tcp_with_proxy(
        account.smtp_host.as_str(),
        account.smtp_port,
        SMTP_TIMEOUT,
    )
    .await
    .map_err(|e| format!("SMTP 连接失败: {e}"))?;
    let _ = tcp.set_nodelay(true);

    let hello = ClientId::default();
    let mut conn = match account.smtp_security {
        SecurityMode::Tls => {
            let tls = async_native_tls::TlsConnector::new()
                .min_protocol_version(Some(async_native_tls::Protocol::Tlsv12));
            let tls_stream =
                tokio::time::timeout(SMTP_TIMEOUT, tls.connect(account.smtp_host.as_str(), tcp))
                    .await
                    .map_err(|_| "SMTP TLS 握手超时".to_string())?
                    .map_err(|e| format!("SMTP TLS 握手失败: {e}"))?;
            tokio::time::timeout(
                SMTP_TIMEOUT,
                AsyncSmtpConnection::connect_with_transport(
                    Box::new(TlsSmtpStream(tls_stream)),
                    &hello,
                ),
            )
            .await
            .map_err(|_| "SMTP 欢迎握手超时".to_string())?
            .map_err(|e| format!("SMTP 连接失败: {e}"))?
        }
        SecurityMode::StartTls => {
            let tls_params = TlsParameters::new(account.smtp_host.clone())
                .map_err(|e| format!("初始化 SMTP TLS 参数失败: {e}"))?;
            let mut c = tokio::time::timeout(
                SMTP_TIMEOUT,
                AsyncSmtpConnection::connect_with_transport(Box::new(tcp), &hello),
            )
            .await
            .map_err(|_| "SMTP 欢迎握手超时".to_string())?
            .map_err(|e| format!("SMTP 连接失败: {e}"))?;
            match tokio::time::timeout(SMTP_TIMEOUT, c.starttls(tls_params, &hello)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    c.abort().await;
                    return Err(format!("SMTP STARTTLS 失败: {e}"));
                }
                Err(_) => {
                    c.abort().await;
                    return Err("SMTP STARTTLS 超时".to_string());
                }
            }
            c
        }
    };

    match tokio::time::timeout(SMTP_TIMEOUT, conn.auth(DEFAULT_MECHANISMS, &creds)).await {
        Ok(Ok(_)) => Ok(conn),
        Ok(Err(e)) => {
            conn.abort().await;
            Err(format!("SMTP 认证失败: {e}"))
        }
        Err(_) => {
            conn.abort().await;
            Err("SMTP 认证超时".to_string())
        }
    }
}

/// Verify SMTP connectivity and authentication.
pub async fn verify_login(account: &AccountConfig, password: &str) -> Result<(), String> {
    let mut conn = connect_and_auth_smtp(account, password).await?;
    let ok = tokio::time::timeout(SMTP_TIMEOUT, conn.test_connected())
        .await
        .map_err(|_| "SMTP 连接探测超时".to_string())?;
    if !ok {
        conn.abort().await;
        return Err("SMTP 服务器拒绝了连接测试".to_string());
    }
    let _ = tokio::time::timeout(SMTP_TIMEOUT, conn.quit()).await;
    Ok(())
}

/// Split a comma-separated address list while preserving commas inside `"..."` quotes.
pub(crate) fn split_address_list(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                parts.push(&raw[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&raw[start..]);
    parts
}

/// Parse a comma-separated address list into mailboxes; empty parts are skipped.
fn parse_mailbox_list(raw: &str, label: &str) -> Result<Vec<Mailbox>, String> {
    let mut mailboxes = Vec::new();
    for part in split_address_list(raw) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let mailbox: Mailbox = part
            .parse()
            .map_err(|e| format!("{label}地址格式无效 ({part}): {e}"))?;
        mailboxes.push(mailbox);
    }
    Ok(mailboxes)
}

/// 校验逗号分隔的邮箱地址列表格式，返回解析出的有效地址数量。
pub fn validate_mailbox_list(raw: &str, label: &str) -> Result<usize, String> {
    parse_mailbox_list(raw, label).map(|list| list.len())
}

/// 解析发件身份：`from_addr` 非空时覆盖账号默认身份。
fn resolve_from_mailbox(account: &AccountConfig, from_addr: &str) -> Result<Mailbox, String> {
    if from_addr.trim().is_empty() {
        let addr: lettre::Address = account
            .email
            .trim()
            .parse()
            .map_err(|e| format!("发件人地址格式无效: {e}"))?;
        let name = account.display_name.trim();
        let name_opt = if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        };
        return Ok(Mailbox::new(name_opt, addr));
    }
    from_addr
        .trim()
        .parse()
        .map_err(|e| format!("发件人地址格式无效: {e}"))
}

/// Build and send an email (with optional reply headers and file attachments).
#[allow(clippy::too_many_arguments)]
pub async fn send_message(
    account: &AccountConfig,
    password: &str,
    to_addr: &str,
    cc_addrs: &str,
    bcc_addrs: &str,
    subject: &str,
    body_text: &str,
    in_reply_to: &str,
    from_addr: &str,
    reply_to: &str,
    body_html: Option<&str>,
    attachment_paths: &[String],
) -> SendOutcome {
    send_message_with_raw(
        account,
        password,
        to_addr,
        cc_addrs,
        bcc_addrs,
        subject,
        body_text,
        in_reply_to,
        from_addr,
        reply_to,
        body_html,
        attachment_paths,
        None,
    )
    .await
    .0
}

/// 组装信体：有 HTML 正文时按 `multipart/alternative` 发送（`text/plain` 兜底），
/// 有附件时再套一层 `multipart/mixed`。
///
/// WP-10-3：写信器的富文本 / Markdown / HTML 三种格式都在应用层转成 HTML 后
/// 传进来；纯文本模式传 `None`，保持「一个 `text/plain` 单段」的老行为。
fn assemble_body(
    builder: lettre::message::MessageBuilder,
    body_text: &str,
    body_html: Option<&str>,
    attachment_paths: &[String],
) -> Result<Message, String> {
    // 正文里的 data: 图片提升成 cid: 内联段（multipart/related）。没有这一步，
    // Gmail / Outlook 会把 base64 图当外链拦掉，签名 logo 显示红叉。
    let (body_html, inline_images) = match body_html {
        Some(html) => {
            let (html, images) = crate::inline::extract_data_images(html);
            (Some(html), images)
        }
        None => (None, Vec::new()),
    };

    let alternative = body_html.map(|html| {
        let plain_fallback =
            crate::markup::resolve_delivery_plain_text(body_text, Some(html.as_str()));
        let alternative = MultiPart::alternative()
            .singlepart(SinglePart::plain(plain_fallback))
            .singlepart(SinglePart::html(html));
        if inline_images.is_empty() {
            return alternative;
        }
        let mut related = MultiPart::related().multipart(alternative);
        for image in &inline_images {
            let content_type = image.mime.parse().unwrap_or_else(|_| {
                "application/octet-stream"
                    .parse()
                    .expect("valid fallback mime")
            });
            related = related.singlepart(
                Attachment::new_inline_with_name(image.content_id.clone(), image.filename.clone())
                    .body(image.data.clone(), content_type),
            );
        }
        related
    });

    let built = if attachment_paths.is_empty() {
        match alternative {
            Some(alt) => builder.multipart(alt),
            None => builder.singlepart(SinglePart::plain(body_text.to_string())),
        }
    } else {
        let mut multipart = match alternative {
            Some(alt) => MultiPart::mixed().multipart(alt),
            None => MultiPart::mixed().singlepart(SinglePart::plain(body_text.to_string())),
        };
        for path_str in attachment_paths {
            let path = Path::new(path_str);
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment.bin")
                .to_string();
            let bytes = std::fs::read(path)
                .map_err(|e| format!("读取附件失败 ({}): {e}", path.display()))?;
            let content_type = crate::jmap::guess_mime_type(path)
                .parse()
                .unwrap_or_else(|_| {
                    "application/octet-stream"
                        .parse()
                        .expect("valid fallback mime")
                });
            multipart = multipart.singlepart(Attachment::new(filename).body(bytes, content_type));
        }
        builder.multipart(multipart)
    };
    built.map_err(|e| format!("构建邮件 MIME 失败: {e}"))
}

/// 构造信封与信头（From / To / Cc / Bcc / In-Reply-To / Reply-To）。
///
/// 抽成独立函数以便单测直接核对头字段，无需真正连 SMTP。
/// `from_addr` 非空时覆盖账号默认身份；`reply_to` 非空时写入 `Reply-To`。
#[allow(clippy::too_many_arguments)]
fn build_envelope(
    account: &AccountConfig,
    to_addr: &str,
    cc_addrs: &str,
    bcc_addrs: &str,
    subject: &str,
    in_reply_to: &str,
    from_addr: &str,
    reply_to: &str,
) -> Result<lettre::message::MessageBuilder, String> {
    let from_mailbox = resolve_from_mailbox(account, from_addr)?;
    let to_mailboxes = parse_mailbox_list(to_addr, "收件人")?;
    if to_mailboxes.is_empty() {
        return Err("收件人地址不能为空".to_string());
    }
    let cc_mailboxes = parse_mailbox_list(cc_addrs, "抄送")?;
    let bcc_mailboxes = parse_mailbox_list(bcc_addrs, "密送")?;

    let mut builder = Message::builder().from(from_mailbox).subject(subject);
    for mailbox in to_mailboxes {
        builder = builder.to(mailbox);
    }
    for mailbox in cc_mailboxes {
        builder = builder.cc(mailbox);
    }
    for mailbox in bcc_mailboxes {
        builder = builder.bcc(mailbox);
    }

    if !in_reply_to.trim().is_empty() {
        builder = builder
            .in_reply_to(in_reply_to.trim().to_string())
            .references(in_reply_to.trim().to_string());
    }

    // Reply-To 指向的是「回信落到哪里」，与信封 From 独立，多个地址按逗号分隔。
    for mailbox in parse_mailbox_list(reply_to, "Reply-To")? {
        builder = builder.reply_to(mailbox);
    }

    Ok(builder)
}

/// 构造 OpenPGP 封装后 `send_raw` 用的 SMTP 信封（收件人 = To + Cc + Bcc）。
fn build_smtp_envelope(
    account: &AccountConfig,
    to_addr: &str,
    cc_addrs: &str,
    bcc_addrs: &str,
    from_addr: &str,
) -> Result<lettre::address::Envelope, String> {
    let from = resolve_from_mailbox(account, from_addr)?.email;
    let mut rcpts = Vec::new();
    for (raw, label) in [(to_addr, "收件人"), (cc_addrs, "抄送"), (bcc_addrs, "密送")] {
        for mailbox in parse_mailbox_list(raw, label)? {
            rcpts.push(mailbox.email);
        }
    }
    if rcpts.is_empty() {
        return Err("收件人地址不能为空".to_string());
    }
    lettre::address::Envelope::new(Some(from), rcpts)
        .map_err(|e| format!("OpenPGP 发信信封无效: {e}"))
}

async fn send_envelope_on_connection(
    conn: &mut AsyncSmtpConnection,
    envelope: &lettre::address::Envelope,
    raw_bytes: &[u8],
    action_label: &str,
) -> SendOutcome {
    let mut mail_options = Vec::new();
    let has_non_ascii_addresses = envelope
        .from()
        .is_some_and(|a| !AsRef::<str>::as_ref(a).is_ascii())
        || envelope
            .to()
            .iter()
            .any(|a| !AsRef::<str>::as_ref(a).is_ascii());
    if has_non_ascii_addresses {
        if !conn.server_info().supports_feature(Extension::SmtpUtfEight) {
            conn.abort().await;
            return SendOutcome::Failed(
                "SMTP 服务器不支持 SMTPUTF8，无法发送非 ASCII 邮箱地址".to_string(),
            );
        }
        mail_options.push(MailParameter::SmtpUtfEight);
    }
    if !raw_bytes.is_ascii() {
        if !conn.server_info().supports_feature(Extension::EightBitMime) {
            conn.abort().await;
            return SendOutcome::Failed(
                "SMTP 服务器不支持 8BITMIME，无法发送非 ASCII 邮件内容".to_string(),
            );
        }
        mail_options.push(MailParameter::Body(MailBodyParameter::EightBitMime));
    }

    if let Err(e) = conn
        .command(Mail::new(envelope.from().cloned(), mail_options))
        .await
    {
        conn.abort().await;
        return SendOutcome::Failed(format!("SMTP {action_label}被拒绝: {e}"));
    }
    for to_address in envelope.to() {
        if let Err(e) = conn.command(Rcpt::new(to_address.clone(), vec![])).await {
            conn.abort().await;
            return SendOutcome::Failed(format!("SMTP {action_label}被拒绝: {e}"));
        }
    }
    match conn.command(Data).await {
        Ok(resp) if resp.code().severity == Severity::PositiveIntermediate => {}
        Ok(resp) => {
            conn.abort().await;
            let msg = resp.message().collect::<Vec<_>>().join(" ");
            return SendOutcome::Failed(format!(
                "SMTP {action_label}被拒绝 (DATA 状态 {}): {msg}",
                resp.code(),
            ));
        }
        Err(e) => {
            conn.abort().await;
            return SendOutcome::Failed(format!("SMTP {action_label}被拒绝: {e}"));
        }
    }

    match conn.message(raw_bytes).await {
        Ok(resp) if resp.code().severity == Severity::PositiveCompletion => {
            let _ = conn.quit().await;
            SendOutcome::Accepted
        }
        Ok(resp) => {
            conn.abort().await;
            let msg = resp.message().collect::<Vec<_>>().join(" ");
            SendOutcome::Failed(format!(
                "SMTP {action_label}被拒绝 ({}): {msg}",
                resp.code(),
            ))
        }
        Err(e) => {
            conn.abort().await;
            if e.is_permanent() || e.is_transient() || e.is_client() {
                SendOutcome::Failed(format!("SMTP {action_label}被拒绝: {e}"))
            } else {
                SendOutcome::Uncertain(format!(
                    "{action_label}结果待确认（传输未收到最终回执）: {e}"
                ))
            }
        }
    }
}

async fn connect_and_send_via_smtp(
    account: &AccountConfig,
    password: &str,
    envelope: &lettre::address::Envelope,
    raw_bytes: &[u8],
    action_label: &str,
) -> SendOutcome {
    let mut conn = match connect_and_auth_smtp(account, password).await {
        Ok(c) => c,
        Err(e) => return SendOutcome::Failed(e),
    };
    send_envelope_on_connection(&mut conn, envelope, raw_bytes, action_label).await
}

/// Build and send an email, also returning the serialized RFC 822 bytes when accepted
/// so the caller can independently append a Sent copy via IMAP.
///
/// `from_addr` 非空时覆盖账号默认身份（对齐原版写信器的自定义 From / 别名），
/// `reply_to` 非空时写入 `Reply-To` 信头。
///
/// `pgp_plan`（审计第 17 项）为 `Some` 时，在进入传输前用本机 GnuPG 对整封
/// MIME 做签名/加密封装（PGP/MIME），实际发出的是封装后的密文；封装失败时
/// 返回 `SendOutcome::Failed`，草稿保留可编辑。
#[allow(clippy::too_many_arguments)]
pub async fn send_message_with_raw(
    account: &AccountConfig,
    password: &str,
    to_addr: &str,
    cc_addrs: &str,
    bcc_addrs: &str,
    subject: &str,
    body_text: &str,
    in_reply_to: &str,
    from_addr: &str,
    reply_to: &str,
    body_html: Option<&str>,
    attachment_paths: &[String],
    pgp_plan: Option<crate::pgp::SealPlan>,
) -> (SendOutcome, Option<Vec<u8>>) {
    send_message_with_raw_and_passphrase(
        account,
        password,
        to_addr,
        cc_addrs,
        bcc_addrs,
        subject,
        body_text,
        in_reply_to,
        from_addr,
        reply_to,
        body_html,
        attachment_paths,
        pgp_plan,
        None,
    )
    .await
}

/// 带瞬时 OpenPGP 私钥口令的 SMTP 发信（返回发信结果与实际发出的原始 RFC822 字节）。
#[allow(clippy::too_many_arguments)]
pub async fn send_message_with_raw_and_passphrase(
    account: &AccountConfig,
    password: &str,
    to_addr: &str,
    cc_addrs: &str,
    bcc_addrs: &str,
    subject: &str,
    body_text: &str,
    in_reply_to: &str,
    from_addr: &str,
    reply_to: &str,
    body_html: Option<&str>,
    attachment_paths: &[String],
    pgp_plan: Option<crate::pgp::SealPlan>,
    pgp_passphrase: Option<&str>,
) -> (SendOutcome, Option<Vec<u8>>) {
    let builder = match build_envelope(
        account,
        to_addr,
        cc_addrs,
        bcc_addrs,
        subject,
        in_reply_to,
        from_addr,
        reply_to,
    ) {
        Ok(builder) => builder,
        Err(e) => return (SendOutcome::Failed(e), None),
    };

    let email = match assemble_body(builder, body_text, body_html, attachment_paths) {
        Ok(m) => m,
        Err(e) => return (SendOutcome::Failed(e), None),
    };

    if let Some(plan) = pgp_plan {
        let raw_rfc822 = email.formatted();
        let transient_pw =
            pgp_passphrase.map(|s| crate::pgp::TransientPassphrase::new(s.to_string()));
        let sealed = match tokio::task::spawn_blocking(move || {
            crate::pgp::seal_message_with_passphrase(
                raw_rfc822,
                &plan,
                transient_pw
                    .as_ref()
                    .map(crate::pgp::TransientPassphrase::as_str),
            )
        })
        .await
        {
            Ok(Ok(sealed)) => sealed,
            Ok(Err(e)) => return (SendOutcome::Failed(format!("OpenPGP 处理失败: {e}")), None),
            Err(e) => return (SendOutcome::Failed(format!("OpenPGP 任务异常: {e}")), None),
        };
        let envelope = match build_smtp_envelope(account, to_addr, cc_addrs, bcc_addrs, from_addr) {
            Ok(envelope) => envelope,
            Err(e) => return (SendOutcome::Failed(e), None),
        };
        match connect_and_send_via_smtp(account, password, &envelope, &sealed, "发送").await {
            SendOutcome::Accepted => (SendOutcome::Accepted, Some(sealed)),
            other => (other, None),
        }
    } else {
        let envelope = email.envelope().clone();
        let raw_rfc822 = email.formatted();
        match connect_and_send_via_smtp(account, password, &envelope, &raw_rfc822, "发送").await {
            SendOutcome::Accepted => (SendOutcome::Accepted, Some(raw_rfc822)),
            other => (other, None),
        }
    }
}

/// 发送一段已构造好的原始 MIME（RFC 8098 的 MDN 回执）。
///
/// 信封的收发件人单独给出（回执的 `To` 是请求回执的地址，信封发件人是本人身份），
/// 信体与信头一字不改地交给服务器，避免被复用为普通发信模板。
pub async fn send_raw_message(
    account: &AccountConfig,
    password: &str,
    from_addr: &str,
    to_addr: &str,
    raw: &[u8],
) -> SendOutcome {
    let from: lettre::Address = match from_addr.trim().parse() {
        Ok(addr) => addr,
        Err(e) => return SendOutcome::Failed(format!("回执发件人地址无效: {e}")),
    };
    let mut rcpts: Vec<lettre::Address> = Vec::new();
    for part in split_address_list(to_addr) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let addr: lettre::Address = match part.parse() {
            Ok(addr) => addr,
            Err(e) => return SendOutcome::Failed(format!("回执收件人地址无效 ({part}): {e}")),
        };
        rcpts.push(addr);
    }
    let envelope = match lettre::address::Envelope::new(Some(from), rcpts) {
        Ok(envelope) => envelope,
        Err(e) => return SendOutcome::Failed(format!("回执信封无效: {e}")),
    };
    connect_and_send_via_smtp(account, password, &envelope, raw, "回执发送").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn separate_smtp_password_is_required() {
        let account = AccountConfig {
            smtp_host: "smtp.example.invalid".into(),
            smtp_separate_credentials: true,
            ..AccountConfig::default()
        };
        assert!(
            matches!(resolve_smtp_credentials(&account, ""), Err(message) if message.contains("独立 SMTP 凭据"))
        );
        assert!(
            matches!(verify_login(&account, "").await, Err(message) if message.contains("独立 SMTP 凭据"))
        );
    }

    #[test]
    fn parse_mailbox_list_supports_multiple_comma_separated_addresses() {
        let list = parse_mailbox_list("Alice <alice@example.com>, bob@example.com, ", "收件人")
            .expect("multiple recipients should parse");
        assert_eq!(list.len(), 2);
        assert!(parse_mailbox_list("   ,  ", "收件人")
            .expect("empty list parses as empty")
            .is_empty());
        assert!(parse_mailbox_list("not-an-email", "收件人").is_err());
    }

    /// WP-10-2：自定义 From 与 Reply-To 必须真的写进 RFC822 头。
    #[test]
    fn custom_from_and_reply_to_land_in_headers() {
        let account = AccountConfig {
            email: "me@example.com".to_string(),
            display_name: "账号默认名".to_string(),
            ..Default::default()
        };
        let builder = build_envelope(
            &account,
            "to@example.com",
            "cc@example.com",
            "",
            "主题",
            "<prev@example.com>",
            "别名 <alias@example.com>",
            "replies@example.com",
        )
        .expect("envelope builds");
        let raw = String::from_utf8(builder.body("正文".to_string()).unwrap().formatted())
            .expect("utf8 message");
        assert!(raw.contains("From: "), "缺 From 头: {raw}");
        assert!(
            raw.contains("alias@example.com"),
            "自定义 From 未生效: {raw}"
        );
        assert!(
            !raw.contains("me@example.com>"),
            "仍在使用账号默认地址: {raw}"
        );
        assert!(
            raw.contains("Reply-To: replies@example.com"),
            "缺 Reply-To 头: {raw}"
        );
        assert!(
            raw.contains("In-Reply-To: <prev@example.com>"),
            "缺 In-Reply-To: {raw}"
        );
    }

    /// WP-10-3：带 HTML 正文时发出 multipart/alternative（纯文本兜底 + HTML）。
    #[test]
    fn html_body_produces_multipart_alternative() {
        let account = AccountConfig {
            email: "me@example.com".to_string(),
            display_name: "我".to_string(),
            ..Default::default()
        };
        let builder = build_envelope(&account, "to@example.com", "", "", "主题", "", "", "")
            .expect("envelope builds");
        let message = assemble_body(
            builder,
            "纯文本兜底",
            Some("<p>富文本<strong>正文</strong></p>"),
            &[],
        )
        .expect("body assembles");
        let raw = String::from_utf8(message.formatted()).expect("utf8 message");
        assert!(raw.contains("multipart/alternative"), "未发多段正文: {raw}");
        assert!(raw.contains("text/plain"), "缺纯文本兜底段: {raw}");
        assert!(raw.contains("text/html"), "缺 HTML 段: {raw}");
    }

    /// 正文里的 data: 图片提升成 multipart/related 里的 cid: 内联段，
    /// 收件端才会显示图片而不是红叉。
    #[test]
    fn inline_data_image_becomes_related_part() {
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let account = AccountConfig {
            email: "me@example.com".to_string(),
            display_name: "我".to_string(),
            ..Default::default()
        };
        let builder = build_envelope(&account, "to@example.com", "", "", "主题", "", "", "")
            .expect("envelope builds");
        let html = format!(r#"<p>正文<img src="data:image/png;base64,{PNG}"></p>"#);
        let message = assemble_body(builder, "正文", Some(&html), &[]).expect("body assembles");
        let raw = String::from_utf8(message.formatted()).expect("utf8 message");
        assert!(raw.contains("multipart/related"), "缺内联段容器: {raw}");
        assert!(
            raw.contains("Content-ID: <kitemail-"),
            "缺 Content-ID: {raw}"
        );
        assert!(raw.contains("cid:kitemail-"), "HTML 未改写成 cid: {raw}");
        assert!(!raw.contains("data:image/png"), "base64 仍留在正文: {raw}");
        assert!(raw.contains("image/png"), "缺图片类型: {raw}");

        let parsed = mail_parser::MessageParser::default()
            .parse(raw.as_bytes())
            .expect("roundtrip mime parses");
        let parsed_html = parsed.body_html(0).expect("html part exists").into_owned();
        let resolved = crate::mime::resolve_cid_inline_images(&parsed, parsed_html);
        assert!(
            resolved.contains(&format!("src=\"data:image/png;base64,{PNG}\"")),
            "往返解析后 cid 未还原为 data URI: {resolved}"
        );
    }

    /// 纯文本模式仍发单段 text/plain（带 UTF-8 Content-Type，不引入 multipart 开销）。
    #[test]
    fn plain_body_keeps_single_part() {
        let account = AccountConfig {
            email: "me@example.com".to_string(),
            display_name: "我".to_string(),
            ..Default::default()
        };
        let builder = build_envelope(&account, "to@example.com", "", "", "主题", "", "", "")
            .expect("envelope builds");
        let message = assemble_body(builder, "只有纯文本", None, &[]).expect("body assembles");
        let raw = String::from_utf8(message.formatted()).expect("utf8 message");
        assert!(
            !raw.contains("multipart/alternative"),
            "不该有多段正文: {raw}"
        );
        assert!(!raw.contains("text/html"), "不该有 HTML 段: {raw}");
        assert!(
            raw.contains("Content-Type: text/plain"),
            "应包含 text/plain Content-Type: {raw}"
        );
        assert!(
            raw.to_ascii_lowercase().contains("utf-8"),
            "应包含 utf-8 charset: {raw}"
        );
    }

    #[test]
    fn parse_mailbox_list_preserves_quoted_commas_and_display_name() {
        let list = parse_mailbox_list(
            "\"Doe, John\" <john@example.com>, Alice <alice@example.com>",
            "收件人",
        )
        .expect("quoted comma should not split mailbox");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name.as_deref(), Some("Doe, John"));
        assert_eq!(list[0].email.to_string(), "john@example.com");

        let account = AccountConfig {
            email: "me@example.com".to_string(),
            display_name: "Doe, John".to_string(),
            ..Default::default()
        };
        let from_mb = resolve_from_mailbox(&account, "").expect("display name with comma works");
        assert_eq!(from_mb.name.as_deref(), Some("Doe, John"));
    }

    #[tokio::test]
    async fn smtp_pre_data_failures_return_failed_and_post_data_drop_returns_uncertain() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        // 1. Pre-DATA connect failure (unreachable closed port) -> Failed, never Uncertain.
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);
        let account = AccountConfig {
            email: "me@example.com".to_string(),
            smtp_host: "127.0.0.1".to_string(),
            smtp_port: closed_port,
            smtp_security: SecurityMode::StartTls,
            ..Default::default()
        };
        let envelope = lettre::address::Envelope::new(
            Some("me@example.com".parse().unwrap()),
            vec!["to@example.com".parse().unwrap()],
        )
        .unwrap();
        let outcome =
            connect_and_send_via_smtp(&account, "pw", &envelope, b"Subject: x\r\n\r\nhi", "发送")
                .await;
        assert!(
            matches!(outcome, SendOutcome::Failed(_)),
            "expected Failed on connect error, got {outcome:?}"
        );

        // 2. Pre-DATA transient/4xx rejection at MAIL FROM -> Failed.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            w.write_all(b"220 localhost ESMTP\r\n").await.unwrap();
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            w.write_all(b"250-localhost\r\n250 8BITMIME\r\n")
                .await
                .unwrap();
            line.clear();
            let _ = reader.read_line(&mut line).await;
            w.write_all(b"451 4.7.0 Temporary local error\r\n")
                .await
                .unwrap();
        });
        let mut conn = AsyncSmtpConnection::connect_tokio1(
            ("127.0.0.1", port),
            Some(Duration::from_secs(5)),
            &ClientId::default(),
            None,
            None,
        )
        .await
        .unwrap();
        let pre_data_outcome =
            send_envelope_on_connection(&mut conn, &envelope, b"Subject: x\r\n\r\nhi", "发送")
                .await;
        srv.await.unwrap();
        assert!(
            matches!(pre_data_outcome, SendOutcome::Failed(_)),
            "expected Failed on pre-DATA 451, got {pre_data_outcome:?}"
        );

        // 3. Drop connection AFTER DATA 354 -> Uncertain.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let srv2 = tokio::spawn(async move {
            let (stream, _) = listener2.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            w.write_all(b"220 localhost ESMTP\r\n").await.unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            w.write_all(b"250-localhost\r\n250 8BITMIME\r\n")
                .await
                .unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap(); // MAIL FROM
            w.write_all(b"250 OK\r\n").await.unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap(); // RCPT TO
            w.write_all(b"250 OK\r\n").await.unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap(); // DATA
            w.write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                .await
                .unwrap();
            drop(w);
            drop(reader);
        });
        let mut conn2 = AsyncSmtpConnection::connect_tokio1(
            ("127.0.0.1", port2),
            Some(Duration::from_secs(5)),
            &ClientId::default(),
            None,
            None,
        )
        .await
        .unwrap();
        let post_data_outcome =
            send_envelope_on_connection(&mut conn2, &envelope, b"Subject: x\r\n\r\nhi", "发送")
                .await;
        srv2.await.unwrap();
        assert!(
            matches!(post_data_outcome, SendOutcome::Uncertain(_)),
            "expected Uncertain on post-DATA drop, got {post_data_outcome:?}"
        );
    }

    /// 未指定自定义 From / Reply-To 时沿用账号身份，且不产生 Reply-To 头。
    #[test]
    fn empty_overrides_fall_back_to_account_identity() {
        let account = AccountConfig {
            email: "me@example.com".to_string(),
            display_name: "我的名字".to_string(),
            ..Default::default()
        };
        let builder = build_envelope(&account, "to@example.com", "", "", "s", "", "", "")
            .expect("envelope builds");
        let raw = String::from_utf8(builder.body("b".to_string()).unwrap().formatted())
            .expect("utf8 message");
        assert!(raw.contains("me@example.com"), "缺默认 From: {raw}");
        assert!(!raw.contains("Reply-To"), "不该有 Reply-To 头: {raw}");
    }

    /// 自定义 From 非法时构造函数直接报错，避免带着坏地址发信。
    #[test]
    fn invalid_custom_from_is_rejected() {
        let account = AccountConfig {
            email: "me@example.com".to_string(),
            ..Default::default()
        };
        assert!(build_envelope(
            &account,
            "to@example.com",
            "",
            "",
            "s",
            "",
            "not-an-address",
            ""
        )
        .is_err());
    }

    #[test]
    fn assemble_body_infers_attachment_mime_and_sanitizes_plain_fallback() {
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

        struct TempDirGuard(std::path::PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir =
            std::env::temp_dir().join(format!("kitemail-smtp-mime-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let _guard = TempDirGuard(dir.clone());

        let pdf_path = dir.join("report.pdf");
        let png_path = dir.join("shot.png");
        std::fs::write(&pdf_path, b"%PDF-1.4\n").expect("write pdf");
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n").expect("write png");

        let account = AccountConfig {
            email: "me@example.com".to_string(),
            display_name: "我".to_string(),
            ..Default::default()
        };
        let builder = build_envelope(&account, "to@example.com", "", "", "MIME 测试", "", "", "")
            .expect("envelope builds");
        let raw_body_text = format!(
            "请查收 ![内联图](data:image/png;base64,{PNG}) 和 ![占位](kitemail-inline://img-1)"
        );
        let html = format!(
            r#"<p>请查收 <img src="data:image/png;base64,{PNG}" alt="内联图"> 和 <img src="kitemail-inline://img-1" alt="占位"></p>"#
        );
        let attachments = vec![
            pdf_path.to_string_lossy().into_owned(),
            png_path.to_string_lossy().into_owned(),
        ];

        let message = assemble_body(builder, &raw_body_text, Some(&html), &attachments)
            .expect("body assembles");
        let raw_bytes = message.formatted();
        let raw = String::from_utf8(raw_bytes.clone()).expect("utf8 message");

        assert!(
            raw.contains("Content-Type: application/pdf"),
            "PDF 附件 MIME 错误: {raw}"
        );
        assert!(
            raw.contains("Content-Type: image/png"),
            "PNG 附件 MIME 错误: {raw}"
        );

        let parsed = mail_parser::MessageParser::default()
            .parse(&raw_bytes)
            .expect("mime parses");
        let plain_part = parsed.body_text(0).expect("plain text fallback exists");
        assert!(plain_part.contains("请查收"), "{plain_part}");
        assert!(plain_part.contains("内联图"), "{plain_part}");
        assert!(plain_part.contains("占位"), "{plain_part}");
        assert!(
            !plain_part.contains("data:image"),
            "text/plain 泄露了 data:image: {plain_part}"
        );
        assert!(
            !plain_part.contains("kitemail-inline://"),
            "text/plain 泄露了 kitemail-inline://: {plain_part}"
        );
    }
}
