//! Read receipts (RFC 8098): Message Disposition Notifications (MDN).

use serde::{Deserialize, Serialize};

/// 回执策略（偏好 `read_receipt_policy`：`never` / `ask` / `always`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReceiptPolicy {
    /// 不问也不发：隐藏卡片并拦截任何发送动作。
    Never,
    /// 显示卡片，由用户选择「发送回执」或「不发送」。
    #[default]
    Ask,
    /// 卡片显示时对满足 RFC 8098 条件的请求自动发送。
    Always,
}

impl ReceiptPolicy {
    /// 偏好里的字符串只认 `never` / `always`，其余（含空串与未知值）按 `ask`。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "never" => Self::Never,
            "always" => Self::Always,
            _ => Self::Ask,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::Ask => "ask",
            Self::Always => "always",
        }
    }
}

/// 按「账号 + 稳定邮件标识」持久化的处理结果；只有服务端确认受理后才算 `Sent`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReceiptAnswer {
    /// 已发起投递、尚未确认受理（重启后仍可重试，不会被当成已发）。
    Pending,
    Sent,
    Refused,
}

impl ReceiptAnswer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sent => "sent",
            Self::Refused => "refused",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "sent" => Some(Self::Sent),
            "refused" => Some(Self::Refused),
            _ => None,
        }
    }
}

/// 一张回执卡片该怎么处理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiptAction {
    /// 不显示卡片，并拦截任何发送动作。
    Suppress,
    /// 显示卡片，等用户选择发送或拒绝。
    Ask,
    /// 卡片已展示且满足自动发送的全部条件。
    AutoSend,
}

impl ReceiptAction {
    /// 卡片是否应出现在阅读器里（自动发送时不留卡片）。
    pub fn shows_card(self) -> bool {
        matches!(self, Self::Ask)
    }
}

/// [`decide`] 的输入：全部由调用方按账号与邮件现查，便于单测覆盖各种组合。
#[derive(Clone, Copy, Debug, Default)]
pub struct ReceiptFacts {
    pub policy: ReceiptPolicy,
    /// 这封邮件已经回过、被拒绝，或正在投递。
    pub answered: bool,
    /// 位于已发送 / 草稿 / 模板文件夹，或正由发件箱投递。
    pub outgoing: bool,
    /// 垃圾邮件或废纸篓：回执等于告诉发件人地址有人在读。
    pub junk: bool,
    /// 发件人就是本账号身份之一（自己发出的邮件）。
    pub from_self: bool,
    /// 卡片此刻真实展示在屏幕上（折叠卡片、关闭的阅读器为 false）。
    pub card_visible: bool,
    /// 本人身份出现在 To / Cc（确实写给本人，而不是只在 Bcc 或邮件列表里）。
    pub self_addressed: bool,
    /// 缺少稳定的邮件标识（RFC Message-ID），无法可靠记录处理状态。
    pub keyless: bool,
}

/// 统一判定：`never` 一律隐藏并拦截；`ask` 交给用户；`always` 只在卡片已显示、
/// 回执地址与 `Return-Path` 一致、本人确实在 To/Cc 且从未处理过时自动发送。
pub fn decide(request: Option<&ReceiptRequest>, facts: ReceiptFacts) -> ReceiptAction {
    if request.is_none()
        || facts.keyless
        || facts.answered
        || facts.outgoing
        || facts.junk
        || facts.from_self
        || facts.policy == ReceiptPolicy::Never
    {
        return ReceiptAction::Suppress;
    }
    if facts.policy == ReceiptPolicy::Always
        && facts.card_visible
        && request.is_some_and(|r| r.matches_return_path)
        && facts.self_addressed
    {
        return ReceiptAction::AutoSend;
    }
    ReceiptAction::Ask
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptRequest {
    pub to: String,
    #[serde(default)]
    pub matches_return_path: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub original_recipient: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadReport {
    pub message_id: String,
    pub by: String,
    pub at: i64,
}

fn unfold_header(value: &str) -> String {
    value
        .lines()
        .map(|l| l.trim())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// 读取一封信的原始信头值（含折行展开）：回执判定与发件人仿冒判定共用，
/// 保证 IMAP / Graph / 详情载入三方解析结果一致。
pub(crate) fn raw_header(parsed: &mail_parser::Message, name: &str) -> Option<String> {
    let raw = parsed.raw_message();
    parsed
        .headers()
        .iter()
        .find(|h| h.name().eq_ignore_ascii_case(name))
        .and_then(|h| raw.get(h.offset_start()..h.offset_end()))
        .map(|b| unfold_header(&String::from_utf8_lossy(b)))
        .filter(|v| !v.is_empty())
}

/// 读取一封信中全部同名原始信头（含折行展开），用于扫描多条 `Authentication-Results`。
pub(crate) fn raw_headers(parsed: &mail_parser::Message, name: &str) -> Vec<String> {
    let raw = parsed.raw_message();
    parsed
        .headers()
        .iter()
        .filter(|h| h.name().eq_ignore_ascii_case(name))
        .filter_map(|h| raw.get(h.offset_start()..h.offset_end()))
        .map(|b| unfold_header(&String::from_utf8_lossy(b)))
        .filter(|v| !v.is_empty())
        .collect()
}

fn addresses(value: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in value.split(',') {
        let addr = match item.rmatch_indices('<').find_map(|(a, _)| {
            item[a + 1..]
                .find('>')
                .map(|rel_b| item[a + 1..a + 1 + rel_b].trim().to_string())
        }) {
            Some(addr) => addr,
            None => item
                .split_whitespace()
                .find(|w| w.contains('@'))
                .unwrap_or_default()
                .trim_matches(|c| c == '"' || c == '(' || c == ')')
                .to_string(),
        };
        if addr.contains('@') && !out.iter().any(|o| o.eq_ignore_ascii_case(&addr)) {
            out.push(addr);
        }
    }
    out
}

/// 地址列表（`To` / `Cc` / `Disposition-Notification-To` 等头值）里的邮箱地址。
pub fn address_list(value: &str) -> Vec<String> {
    addresses(&unfold_header(value))
}

/// 地址列表里是否出现本账号的任一身份（大小写不敏感）。
pub fn contains_identity(value: &str, identities: &[String]) -> bool {
    addresses(&unfold_header(value))
        .iter()
        .any(|addr| identities.iter().any(|own| own.eq_ignore_ascii_case(addr)))
}

/// 账号的全部发信身份（主地址 + 别名），回执判定与发信都按同一份列表比对。
pub fn account_identities(account: &crate::config::AccountConfig) -> Vec<String> {
    let mut out = vec![account.email.trim().to_string()];
    for alias in &account.aliases {
        let addr = alias.email.trim();
        if !addr.is_empty() && !out.iter().any(|own| own.eq_ignore_ascii_case(addr)) {
            out.push(addr.to_string());
        }
    }
    out
}

fn clean_message_id(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_string()
}

/// 从已经解开的信头值组装回执请求：IMAP 原始 MIME、IMAP `HEADER.FIELDS`
/// 与 Graph `internetMessageHeaders` 都走这里，保证三方解析结果一致。
pub fn from_headers(
    notification_to: Option<&str>,
    return_path: Option<&str>,
    original_recipient: Option<&str>,
    message_id: &str,
) -> Option<ReceiptRequest> {
    let to = addresses(&unfold_header(notification_to.unwrap_or_default()));
    if to.is_empty() {
        return None;
    }
    let return_path = addresses(&unfold_header(return_path.unwrap_or_default()));
    // RFC 8098 (2.1)：回执地址只在「唯一且与 Return-Path 一致」时才可能是本人的。
    let matches_return_path = to.len() == 1
        && return_path
            .first()
            .is_some_and(|rp| rp.eq_ignore_ascii_case(&to[0]));
    Some(ReceiptRequest {
        to: to.join(", "),
        matches_return_path,
        original_recipient: unfold_header(original_recipient.unwrap_or_default()),
        message_id: clean_message_id(message_id),
    })
}

/// 回执处理状态的持久化键：优先 RFC Message-ID，缺失时退回本地邮件 ID。
pub fn answer_key(rfc_message_id: &str, local_id: u32) -> String {
    let clean = clean_message_id(rfc_message_id).to_ascii_lowercase();
    if clean.is_empty() {
        format!("local:{local_id}")
    } else {
        format!("mid:{clean}")
    }
}

/// 文件夹角色：`(自己发出的, 垃圾或废纸篓)`。
///
/// 已发送 / 草稿 / 模板 / 发件箱不自动回执（那是我自己发出的信），
/// 垃圾邮件与废纸篓同理：回执等于告诉对方地址有人在读。
pub fn folder_flags(path: &str) -> (bool, bool) {
    let upper = path.to_ascii_uppercase();
    let outgoing = upper.contains("SENT")
        || upper.contains("DRAFT")
        || upper.contains("TEMPLATE")
        || upper.contains("OUTBOX")
        || upper.contains("已发送")
        || upper.contains("草稿");
    let junk = upper.contains("JUNK")
        || upper.contains("SPAM")
        || upper.contains("BULK")
        || upper.contains("TRASH")
        || upper.contains("DELETED")
        || upper.contains("垃圾")
        || upper.contains("已删除");
    (outgoing, junk)
}

pub fn detect(parsed: &mail_parser::Message) -> Option<ReceiptRequest> {
    let to = raw_header(parsed, "Disposition-Notification-To")?;
    from_headers(
        Some(&to),
        raw_header(parsed, "Return-Path").as_deref(),
        raw_header(parsed, "Original-Recipient").as_deref(),
        parsed.message_id().unwrap_or_default(),
    )
}

pub fn detect_raw(raw: &[u8]) -> Option<ReceiptRequest> {
    let parsed = mail_parser::MessageParser::default().parse(raw)?;
    detect(&parsed)
}

pub fn read_report(parsed: &mail_parser::Message) -> Option<ReadReport> {
    let part = parsed.parts.iter().find(|p| is_report_part(p))?;
    let fields = report_lines(&String::from_utf8_lossy(part.contents()));
    let field = |name: &str| {
        fields.iter().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    };
    let shown = field("Disposition")
        .and_then(|d| d.split_once(';').map(|(_, kind)| kind.to_string()))
        .is_some_and(|kind| {
            kind.split('/')
                .next()
                .is_some_and(|k| k.trim().eq_ignore_ascii_case("displayed"))
        });
    if !shown {
        return None;
    }
    let message_id = field("Original-Message-ID")
        .or_else(|| raw_header(parsed, "In-Reply-To"))
        .map(|v| {
            v.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .trim()
                .to_string()
        })
        .filter(|v| !v.is_empty())?;
    let by = field("Final-Recipient")
        .map(|v| match v.split_once(';') {
            Some((_, addr)) => addr.trim().to_string(),
            None => v,
        })
        .or_else(|| {
            parsed
                .from()
                .and_then(|a| a.first())
                .and_then(|a| a.address())
                .map(str::to_string)
        })
        .unwrap_or_default();
    Some(ReadReport {
        message_id,
        by,
        at: parsed.date().map_or(0, |d| d.to_timestamp()),
    })
}

fn report_lines(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        match out.last_mut() {
            Some(last) if line.starts_with([' ', '\t']) => {
                last.push(' ');
                last.push_str(line.trim());
            }
            _ if !line.trim().is_empty() => out.push(line.to_string()),
            _ => {}
        }
    }
    out
}

fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '\r' | '\n') && !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

fn sanitize_single_addr(raw: &str) -> String {
    sanitize_header_value(raw)
        .chars()
        .filter(|c| !matches!(c, '<' | '>'))
        .collect::<String>()
        .trim()
        .to_string()
}

fn encode_rfc2047_subject(subject: &str) -> String {
    if subject.is_ascii() {
        return subject.to_string();
    }
    use base64::Engine as _;
    let mut words = Vec::new();
    let mut start = 0usize;
    while start < subject.len() {
        let mut end = (start + 45).min(subject.len());
        while end > start && !subject.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = subject[start..]
                .chars()
                .next()
                .map(|c| start + c.len_utf8())
                .unwrap_or(subject.len());
        }
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(&subject.as_bytes()[start..end]);
        words.push(format!("=?UTF-8?B?{encoded}?="));
        start = end;
    }
    words.join("\r\n ")
}

fn random_mdn_boundary() -> String {
    static FALLBACK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let mut buf = [0u8; 16];
    if getrandom::getrandom(&mut buf).is_ok() {
        let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
        format!("----=_KiteMail_MDN_{hex}")
    } else {
        let seq = FALLBACK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        format!("----=_KiteMail_MDN_{pid:08x}_{seq:016x}")
    }
}

fn address_field(addr: &str) -> String {
    let clean = sanitize_single_addr(addr);
    let kind = if clean.is_ascii() { "rfc822" } else { "utf-8" };
    format!("{kind};{clean}")
}

pub fn report_fields(
    recipient: &str,
    request: &ReceiptRequest,
    message_id: &str,
    automatic: bool,
) -> String {
    let mut out = String::from("Reporting-UA: KiteMail\r\n");
    let orig_rcpt = sanitize_header_value(&request.original_recipient);
    if !orig_rcpt.is_empty() {
        out.push_str(&format!("Original-Recipient: {orig_rcpt}\r\n"));
    }
    out.push_str(&format!(
        "Final-Recipient: {}\r\n",
        address_field(recipient)
    ));
    let clean_mid = sanitize_header_value(message_id)
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_string();
    if !clean_mid.is_empty() {
        out.push_str(&format!("Original-Message-ID: <{clean_mid}>\r\n"));
    }
    let mode = if automatic {
        "MDN-sent-automatically"
    } else {
        "MDN-sent-manually"
    };
    // RFC 8098 (3.2.6)：自动发出写 `automatic-action`，用户点的写 `manual-action`。
    let action = if automatic {
        "automatic-action"
    } else {
        "manual-action"
    };
    out.push_str(&format!("Disposition: {action}/{mode}; displayed\r\n"));
    out
}

pub fn build_mdn_raw(
    from_email: &str,
    subject: &str,
    request: &ReceiptRequest,
    automatic: bool,
) -> String {
    let clean_from = sanitize_single_addr(from_email);
    let clean_to = sanitize_header_value(&request.to);
    let clean_subject = sanitize_header_value(subject);
    let encoded_subject = encode_rfc2047_subject(&format!("Read: {clean_subject}"));
    let boundary = random_mdn_boundary();
    let fields = report_fields(&clean_from, request, &request.message_id, automatic);
    let human = format!(
        "This is a return receipt for the mail that you sent to {clean_from}.\r\n\r\nNote: This return receipt only acknowledges that the message was displayed on the recipient's computer."
    );
    format!(
        "From: <{clean_from}>\r\n\
         To: {clean_to}\r\n\
         Subject: {encoded_subject}\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/report; report-type=disposition-notification; boundary=\"{boundary}\"\r\n\
         \r\n\
         --{boundary}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         {human}\r\n\
         --{boundary}\r\n\
         Content-Type: message/disposition-notification\r\n\
         \r\n\
         {fields}\r\n\
         --{boundary}--\r\n"
    )
}

pub fn is_report_part(part: &mail_parser::MessagePart) -> bool {
    use mail_parser::MimeHeaders;
    part.content_type().is_some_and(|c| {
        c.ctype().eq_ignore_ascii_case("message")
            && c.subtype()
                .is_some_and(|s| s.eq_ignore_ascii_case("disposition-notification"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_parser::MessageParser;

    #[test]
    fn detects_request_and_builds_mdn() {
        let raw = concat!(
            "Return-Path: <ann@example.org>\r\n",
            "Disposition-Notification-To: Ann <ann@example.org>\r\n",
            "Message-ID: <msg-1@example.org>\r\n",
            "From: Ann <ann@example.org>\r\n",
            "Subject: Quarterly Report\r\n\r\nBody\r\n"
        );
        let parsed = MessageParser::default().parse(raw.as_bytes()).unwrap();
        let req = detect(&parsed).unwrap();
        assert_eq!(req.to, "ann@example.org");
        assert!(req.matches_return_path);
        assert_eq!(req.message_id, "msg-1@example.org");

        let mdn = build_mdn_raw("bob@example.com", "Quarterly Report", &req, false);
        assert!(mdn.contains("message/disposition-notification"));
        assert!(mdn.contains("Original-Message-ID: <msg-1@example.org>"));
        assert!(mdn.contains("MDN-sent-manually; displayed"));
    }

    fn parse(raw: &str) -> mail_parser::Message<'_> {
        MessageParser::default()
            .parse(raw.as_bytes())
            .expect("fixture parses")
    }

    fn request(to: &str) -> ReceiptRequest {
        ReceiptRequest {
            to: "ann@example.org".to_string(),
            matches_return_path: to == "match",
            original_recipient: String::new(),
            message_id: "msg-1@example.org".to_string(),
        }
    }

    fn always_facts() -> ReceiptFacts {
        ReceiptFacts {
            policy: ReceiptPolicy::Always,
            answered: false,
            outgoing: false,
            junk: false,
            from_self: false,
            card_visible: true,
            self_addressed: true,
            keyless: false,
        }
    }

    #[test]
    fn detects_folded_real_world_header_and_unfolds_it() {
        let parsed = parse(concat!(
            "Return-Path: <bounces+42@lists.example.org>\r\n",
            "Disposition-Notification-To: \"Ann\"\r\n",
            "\t<ann@example.org>\r\n",
            "Message-ID: <msg-1@example.org>\r\n",
            "From: Ann <ann@example.org>\r\n",
            "Subject: 周报\r\n\r\n正文\r\n"
        ));
        let req = detect(&parsed).expect("folded header still parses");
        assert_eq!(req.to, "ann@example.org");
        // 回执地址与 Return-Path 不同：不能自动发送（邮件经由列表转发）。
        assert!(!req.matches_return_path);
        assert_eq!(req.message_id, "msg-1@example.org");
    }

    #[test]
    fn missing_or_malformed_receipt_headers_yield_none() {
        let no_header = parse("From: Ann <ann@example.org>\r\nSubject: 无请求\r\n\r\n正文\r\n");
        assert!(detect(&no_header).is_none());

        let empty_value = parse("Disposition-Notification-To: \r\nSubject: 空值\r\n\r\n正文\r\n");
        assert!(detect(&empty_value).is_none());

        let garbage = parse("Disposition-Notification-To: 请回执\r\n\r\n正文\r\n");
        assert!(detect(&garbage).is_none());

        let two_addrs = parse(concat!(
            "Return-Path: <ann@example.org>\r\n",
            "Disposition-Notification-To: ann@example.org, bob@example.org\r\n",
            "\r\n正文\r\n"
        ));
        let req = detect(&two_addrs).expect("两个地址仍能解析");
        assert_eq!(req.to, "ann@example.org, bob@example.org");
        assert!(
            !req.matches_return_path,
            "多个地址时不可能与 Return-Path 唯一匹配"
        );
    }

    #[test]
    fn header_only_fetch_yields_the_same_request_as_full_message() {
        let headers = concat!(
            "Return-Path: <ann@example.org>\r\n",
            "Disposition-Notification-To: Ann <ann@example.org>\r\n",
            "Message-ID: <msg-1@example.org>\r\n",
            "Subject: 只有信头\r\n"
        );
        let full_raw = format!("{headers}\r\n正文\r\n");
        let partial_raw = format!("{headers}\r\n\r\n");
        let full = parse(&full_raw);
        let partial = parse(&partial_raw);
        assert_eq!(detect(&full), detect(&partial));
        assert!(detect(&partial).is_some_and(|r| r.matches_return_path));
    }

    #[test]
    fn graph_header_values_build_the_same_request() {
        let from_graph = from_headers(
            Some("Ann <ann@example.org>"),
            Some("<ann@example.org>"),
            Some("rfc822;ann@example.org"),
            "<msg-1@example.org>",
        )
        .expect("Graph 头同样能解析");
        let from_imap = detect(&parse(concat!(
            "Return-Path: <ann@example.org>\r\n",
            "Disposition-Notification-To: Ann <ann@example.org>\r\n",
            "Original-Recipient: rfc822;ann@example.org\r\n",
            "Message-ID: <msg-1@example.org>\r\n",
            "\r\n正文\r\n"
        )))
        .expect("IMAP 头能解析");
        assert_eq!(from_graph, from_imap);
    }

    #[test]
    fn never_policy_hides_card_and_blocks_send() {
        let req = request("match");
        let action = decide(
            Some(&req),
            ReceiptFacts {
                policy: ReceiptPolicy::Never,
                ..always_facts()
            },
        );
        assert_eq!(action, ReceiptAction::Suppress);
        assert!(!action.shows_card());
    }

    #[test]
    fn ask_policy_shows_card_even_when_everything_matches() {
        let req = request("match");
        let action = decide(
            Some(&req),
            ReceiptFacts {
                policy: ReceiptPolicy::Ask,
                ..always_facts()
            },
        );
        assert_eq!(action, ReceiptAction::Ask);
        assert!(action.shows_card());
    }

    #[test]
    fn always_policy_sends_automatically_only_with_all_four_conditions() {
        let req = request("match");
        assert_eq!(decide(Some(&req), always_facts()), ReceiptAction::AutoSend);

        // 条件一：卡片没有真正显示在屏幕上（折叠卡片 / 阅读器关闭）。
        assert_eq!(
            decide(
                Some(&req),
                ReceiptFacts {
                    card_visible: false,
                    ..always_facts()
                }
            ),
            ReceiptAction::Ask
        );
        // 条件二：回执地址与 Return-Path 不一致。
        assert_eq!(
            decide(Some(&request("other")), always_facts()),
            ReceiptAction::Ask
        );
        // 条件三：本人身份不在 To / Cc（只在 Bcc 或邮件列表里）。
        assert_eq!(
            decide(
                Some(&req),
                ReceiptFacts {
                    self_addressed: false,
                    ..always_facts()
                }
            ),
            ReceiptAction::Ask
        );
        // 条件四：这封邮件已经处理过（已发 / 已拒绝 / 待投递）。
        assert_eq!(
            decide(
                Some(&req),
                ReceiptFacts {
                    answered: true,
                    ..always_facts()
                }
            ),
            ReceiptAction::Suppress
        );
    }

    #[test]
    fn junk_outgoing_and_own_mail_never_get_a_receipt() {
        let req = request("match");
        for facts in [
            ReceiptFacts {
                junk: true,
                ..always_facts()
            },
            ReceiptFacts {
                outgoing: true,
                ..always_facts()
            },
            ReceiptFacts {
                from_self: true,
                ..always_facts()
            },
            ReceiptFacts {
                keyless: true,
                ..always_facts()
            },
        ] {
            assert_eq!(decide(Some(&req), facts), ReceiptAction::Suppress);
        }
        assert_eq!(decide(None, always_facts()), ReceiptAction::Suppress);
    }

    #[test]
    fn repeated_open_stops_after_the_first_automatic_send() {
        let req = request("match");
        // 第一次打开：卡片已显示、四条件齐备 → 自动发送。
        assert_eq!(decide(Some(&req), always_facts()), ReceiptAction::AutoSend);
        // 发送前先落「待投递」，此后重复打开都不再自动发送。
        assert_eq!(
            decide(
                Some(&req),
                ReceiptFacts {
                    answered: true,
                    ..always_facts()
                }
            ),
            ReceiptAction::Suppress
        );
    }

    #[test]
    fn identity_helpers_compare_addresses_case_insensitively() {
        let identities = vec!["Bob@Example.com".to_string()];
        assert!(contains_identity(
            "bob@example.com, carol@example.com",
            &identities
        ));
        assert!(contains_identity(
            "Carol <carol@example.com>, BOB <bob@example.com>",
            &identities
        ));
        assert!(!contains_identity("carol@example.com", &identities));
        assert!(!contains_identity("", &identities));
    }

    #[test]
    fn mdn_mime_is_a_multipart_report_with_disposition_notification() {
        let req = request("match");
        let mdn = build_mdn_raw("bob@example.com", "周报", &req, true);
        assert!(mdn.contains(
            "Content-Type: multipart/report; report-type=disposition-notification; boundary="
        ));
        assert!(mdn.contains("Content-Type: message/disposition-notification"));
        assert!(mdn.contains("Reporting-UA: KiteMail"));
        assert!(mdn.contains("Final-Recipient: rfc822;bob@example.com"));
        assert!(mdn.contains("Original-Message-ID: <msg-1@example.org>"));
        assert!(mdn.contains("Disposition: automatic-action/MDN-sent-automatically; displayed"));
        assert!(mdn.trim_end().ends_with("--"));
        assert!(mdn.starts_with("From: <bob@example.com>"));
        assert!(mdn.contains("To: ann@example.org"));
    }

    #[test]
    fn answer_key_prefers_the_rfc_message_id_and_falls_back_to_local_id() {
        assert_eq!(answer_key("<ABC@Example.org>", 7), "mid:abc@example.org");
        assert_eq!(answer_key("abc@example.org", 7), "mid:abc@example.org");
        assert_eq!(answer_key("   ", 7), "local:7");
        assert_eq!(ReceiptAnswer::parse("sent"), Some(ReceiptAnswer::Sent));
        assert_eq!(
            ReceiptAnswer::parse("REFUSED"),
            Some(ReceiptAnswer::Refused)
        );
        assert_eq!(
            ReceiptAnswer::parse("pending"),
            Some(ReceiptAnswer::Pending)
        );
        assert_eq!(ReceiptAnswer::parse("bogus"), None);
        assert_eq!(ReceiptPolicy::parse("always"), ReceiptPolicy::Always);
        assert_eq!(ReceiptPolicy::parse("Never"), ReceiptPolicy::Never);
        assert_eq!(ReceiptPolicy::parse(""), ReceiptPolicy::Ask);
    }

    #[test]
    fn mdn_strips_header_injection_encodes_non_ascii_subject_and_randomizes_boundary() {
        let req = ReceiptRequest {
            to: "ann@example.org\r\nBcc: evil@attacker.com".to_string(),
            matches_return_path: true,
            original_recipient: "rfc822;bob@example.com\r\nX-Injected: 1".to_string(),
            message_id: "<msg-1@example.org\r\nX-Evil: 2>".to_string(),
        };
        let mdn1 = build_mdn_raw(
            "bob@example.com\r\nCc: evil@attacker.com",
            "机密周报\r\nBcc: evil@attacker.com",
            &req,
            false,
        );
        let mdn2 = build_mdn_raw("bob@example.com", "Report", &req, false);
        assert!(!mdn1.contains("\r\nBcc:"), "{mdn1}");
        assert!(!mdn1.contains("\r\nCc:"), "{mdn1}");
        assert!(!mdn1.contains("\r\nX-Injected:"), "{mdn1}");
        assert!(!mdn1.contains("\r\nX-Evil:"), "{mdn1}");
        assert!(mdn1.contains("Subject: =?UTF-8?B?"), "{mdn1}");
        let b1 = mdn1
            .split("boundary=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap();
        let b2 = mdn2
            .split("boundary=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap();
        assert_ne!(b1, b2);
        let parsed = MessageParser::default().parse(mdn1.as_bytes()).unwrap();
        assert!(parsed
            .subject()
            .is_some_and(|s| s.contains("Read: 机密周报")));
    }

    #[test]
    fn addresses_uses_rightmost_angle_pair_ignoring_spoofed_display_addr() {
        let list = address_list(
            "\"Fake <a@b.com>\" <c@d.com>, \"Bob <x@y.com>\" <real@example.org> (Note)",
        );
        assert_eq!(list, vec!["c@d.com", "real@example.org"]);
        assert!(!contains_identity(
            "\"Fake <own@example.com>\" <attacker@evil.com>",
            &["own@example.com".to_string()]
        ));
    }
}
