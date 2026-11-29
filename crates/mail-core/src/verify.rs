//! Sender authentication verification (SPF / DKIM / DMARC) and lookalike /
//! display-name spoofing detection.

use serde::{Deserialize, Serialize};

use crate::config::AccountConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SenderTrust {
    Pass,
    #[default]
    Unverified,
    Suspicious,
    Fail,
}

/// `SenderTrust` 的严重程度排序（`Fail` 最高），用于逐级抬升结论而不回退。
fn rank_of(trust: SenderTrust) -> u8 {
    match trust {
        SenderTrust::Unverified => 0,
        SenderTrust::Pass => 1,
        SenderTrust::Suspicious => 2,
        SenderTrust::Fail => 3,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SenderCheck {
    pub trust: SenderTrust,
    pub summary: String,
    pub findings: Vec<String>,
    pub from_domain: String,
    pub dkim_domain: Option<String>,
    pub authority: Option<String>,
    pub lookalike_warning: Option<String>,
}

/// 判定所需的结构化信头集合；与已读回执（`receipt`）共用同一套信头提取来源。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SenderHeaders {
    /// `From` 头原文（可为「名称 <地址>」或纯地址）。
    pub from: String,
    /// `Reply-To` 头原文（可为地址列表）。
    pub reply_to: Option<String>,
    /// `Return-Path` 头原文（如 `<bounce@example.com>`）。
    pub return_path: Option<String>,
    /// `Authentication-Results` 头原文（首段为 authserv-id）。
    pub auth_results: Option<String>,
}

impl SenderHeaders {
    /// 各信头均为原文片段（IMAP `HEADER.FIELDS` / Graph `internetMessageHeaders`）。
    pub fn from_parts(
        from: &str,
        reply_to: Option<&str>,
        return_path: Option<&str>,
        auth_results: Option<&str>,
    ) -> Self {
        Self {
            from: from.trim().to_string(),
            reply_to: reply_to
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string),
            return_path: return_path
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string),
            auth_results: auth_results
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string),
        }
    }
}

/// 从已解析的邮件提取 [`SenderHeaders`]；原始信头读取方式与
/// `receipt::detect` 一致（同一套 `raw_header` 提取），保证三方解析结果一致。
pub fn headers_from_message(parsed: &mail_parser::Message) -> SenderHeaders {
    let from = parsed
        .from()
        .and_then(|a| a.first())
        .map(|x| match x.name().filter(|n| !n.trim().is_empty()) {
            Some(name) => format!("{name} <{}>", x.address().unwrap_or_default()),
            None => x.address().unwrap_or_default().to_string(),
        })
        .unwrap_or_default();
    SenderHeaders {
        reply_to: crate::receipt::raw_header(parsed, "Reply-To"),
        return_path: crate::receipt::raw_header(parsed, "Return-Path"),
        auth_results: crate::receipt::raw_header(parsed, "Authentication-Results"),
        from,
    }
}

/// 可信接收服务的接收域：应用自身 / 已知收件服务商域名与账号收件域合并去重。
///
/// 只有 authserv-id 落在这些域内的 `Authentication-Results` 才参与
/// `Pass` / `Fail` 判定；任意伪造的认证头不产生可信标记。
pub fn trusted_receiver_domains(account_domains: &[String]) -> Vec<String> {
    const KNOWN_RECEIVING_DOMAINS: &[&str] = &[
        "gmail.com",
        "googlemail.com",
        "google.com",
        "outlook.com",
        "hotmail.com",
        "live.com",
        "office365.com",
        "microsoft.com",
        "qq.com",
        "foxmail.com",
        "163.com",
        "126.com",
        "sina.com",
        "aliyun.com",
        "icloud.com",
        "me.com",
        "apple.com",
        "yahoo.com",
        "proton.me",
        "protonmail.com",
        "fastmail.com",
        "zoho.com",
        "yandex.com",
    ];
    let mut out: Vec<String> = Vec::new();
    for domain in account_domains
        .iter()
        .map(|d| d.trim().trim_end_matches('.').to_ascii_lowercase())
        .chain(
            KNOWN_RECEIVING_DOMAINS
                .iter()
                .map(|d| (*d).to_ascii_lowercase()),
        )
    {
        if !domain.is_empty() && !out.iter().any(|o| *o == domain) {
            out.push(domain);
        }
    }
    out
}

/// 账号的全部收件服务域（主地址与别名的域名部分）。
pub fn account_receiver_domains(account: &AccountConfig) -> Vec<String> {
    let mut out = Vec::new();
    for addr in std::iter::once(account.email.trim())
        .chain(account.aliases.iter().map(|a| a.email.trim()))
        .filter(|a| !a.is_empty())
    {
        if let Some(domain) = domain_of(addr) {
            if !out.iter().any(|o| *o == domain) {
                out.push(domain);
            }
        }
    }
    out
}

/// `Authentication-Results` 的解析结果（仅保留结论相关的字段）。
#[derive(Debug, Default, PartialEq, Eq)]
struct AuthResults {
    authserv: String,
    spf: Option<String>,
    dkim: Option<String>,
    dmarc: Option<String>,
}

impl AuthResults {
    /// 可信来源下的最终结论。
    fn verdict(&self) -> SenderTrust {
        let results = [
            self.spf.as_deref(),
            self.dkim.as_deref(),
            self.dmarc.as_deref(),
        ];
        let failed = results.iter().any(|v| matches!(v, Some("fail")));
        if failed {
            return SenderTrust::Fail;
        }
        let passed = results.iter().any(|v| matches!(v, Some("pass")));
        if passed {
            SenderTrust::Pass
        } else {
            SenderTrust::Unverified
        }
    }
}

/// 解析 `Authentication-Results` 头：首段为 authserv-id（可能带版本号），
/// 其后各段为 `method=result` 序列。
fn parse_auth_results(raw: &str) -> Option<AuthResults> {
    let mut segments = raw.split(';');
    let authserv_raw = segments.next()?.trim();
    if authserv_raw.is_empty() {
        return None;
    }
    // authserv-id 可能带版本号（如 "example.com 1"）：取其中含点的段落作为域。
    let authserv = authserv_raw
        .split_whitespace()
        .filter(|t| t.contains('.'))
        .last()
        .unwrap_or(authserv_raw)
        .trim_matches('.')
        .to_ascii_lowercase();
    let method = |name: &str| -> Option<String> {
        segments.clone().find_map(|seg| {
            seg.split_whitespace().find_map(|token| {
                let token = token.split('(').next().unwrap_or(token);
                let (key, value) = token.split_once('=')?;
                key.eq_ignore_ascii_case(name)
                    .then(|| value.trim().trim_matches('.').to_ascii_lowercase())
            })
        })
    };
    Some(AuthResults {
        authserv,
        spf: method("spf"),
        dkim: method("dkim"),
        dmarc: method("dmarc"),
    })
}

/// authserv-id 是否属于可信接收服务（注册域匹配即可，接受其子域）。
pub fn is_trusted_authserv(authserv_id: &str, trusted_receivers: &[String]) -> bool {
    let Some(domain) = domain_of(&format!("x@{authserv_id}")) else {
        return false;
    };
    trusted_receivers
        .iter()
        .any(|t| same_site(&domain, t) || domain.eq_ignore_ascii_case(t.trim()))
}

#[derive(Debug, Default)]
struct Evidence {
    from_domain: String,
    from_name: String,
    reply_to_domain: Option<String>,
    return_path_domain: Option<String>,
    auth_results: Option<String>,
}

/// Verify sender authenticity from a raw RFC 822 message.
pub fn check_sender(raw: &[u8], trusted_receivers: &[String]) -> SenderCheck {
    let Some(parsed) = mail_parser::MessageParser::default().parse(raw) else {
        return SenderCheck::default();
    };
    check_headers(&headers_from_message(&parsed), trusted_receivers)
}

/// 结构化判定的纯函数入口：输入信头与可信接收域，输出显示判定模型。
pub fn check_headers(headers: &SenderHeaders, trusted_receivers: &[String]) -> SenderCheck {
    let mut ev = Evidence::default();
    let (name, email) = split_display_and_email(&headers.from);
    ev.from_name = name;
    ev.from_domain = domain_of(&email).unwrap_or_default();
    ev.reply_to_domain = headers
        .reply_to
        .as_deref()
        .and_then(|v| crate::receipt::address_list(v).into_iter().next())
        .and_then(|addr| domain_of(&addr));
    ev.return_path_domain = headers
        .return_path
        .as_deref()
        .and_then(|v| domain_of(v.trim().trim_start_matches('<').trim_end_matches('>')));
    ev.auth_results = headers.auth_results.clone();
    judge(&ev, trusted_receivers)
}

fn split_display_and_email(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    if let (Some(a), Some(b)) = (trimmed.find('<'), trimmed.rfind('>')) {
        if a < b {
            return (
                trimmed[..a].trim().trim_matches('"').to_string(),
                trimmed[a + 1..b].trim().to_ascii_lowercase(),
            );
        }
    }
    if trimmed.contains('@') {
        (String::new(), trimmed.to_ascii_lowercase())
    } else {
        (trimmed.to_string(), String::new())
    }
}

/// 逐级抬升结论（只升不降），并只在真正抬升时改写摘要。
fn escalate(trust: &mut SenderTrust, summary: &mut String, next: SenderTrust, text: &str) {
    if rank_of(next) > rank_of(*trust) {
        *trust = next;
        *summary = text.to_string();
    }
}

fn judge(ev: &Evidence, trusted_receivers: &[String]) -> SenderCheck {
    let from = if ev.from_domain.is_empty() {
        "(未知域名)"
    } else {
        &ev.from_domain
    };
    let mut trust = SenderTrust::Unverified;
    let mut summary = "无法确认认证结果来自可信的邮件服务商。".to_string();
    let mut findings = Vec::new();

    let mut lookalike_warning: Option<String> = None;

    // 认证结论只采信可信接收服务的 authserv-id；伪造头不产生可信标记。
    if let Some(ar) = ev.auth_results.as_deref().and_then(parse_auth_results) {
        if is_trusted_authserv(&ar.authserv, trusted_receivers) {
            match ar.verdict() {
                SenderTrust::Fail => escalate(
                    &mut trust,
                    &mut summary,
                    SenderTrust::Fail,
                    "可信邮件服务商的认证结论为失败，发件人可能被伪造。",
                ),
                SenderTrust::Pass => escalate(
                    &mut trust,
                    &mut summary,
                    SenderTrust::Pass,
                    "可信邮件服务商的认证结论为通过。",
                ),
                SenderTrust::Unverified | SenderTrust::Suspicious => {}
            }
        }
    }

    if let Some(claimed) = domain_in_display_name(&ev.from_name) {
        if !ev.from_domain.is_empty() && !same_site(&claimed, &ev.from_domain) {
            let msg =
                format!("仿冒风险：发件人显示名称声称来自 \"{claimed}\"，但实际发件域名为 {from}");
            findings.push(msg.clone());
            lookalike_warning = Some(msg.clone());
            escalate(&mut trust, &mut summary, SenderTrust::Suspicious, &msg);
        }
    }

    if ev.from_domain.contains("xn--") || is_homograph_suspect(&ev.from_domain) {
        let msg = format!("仿冒域名警告：发件域名 {from} 包含国际化编码或易混淆字符");
        findings.push(msg.clone());
        lookalike_warning.get_or_insert(msg.clone());
        escalate(&mut trust, &mut summary, SenderTrust::Suspicious, &msg);
    }

    if let Some(reply) = &ev.reply_to_domain {
        if !ev.from_domain.is_empty() && !same_site(reply, &ev.from_domain) {
            let msg = format!(
                "回复地址域名 ({reply}) 与发件域名 ({from}) 不同，回复可能不会回到发件邮箱"
            );
            findings.push(msg.clone());
            escalate(&mut trust, &mut summary, SenderTrust::Suspicious, &msg);
        }
    }
    if let Some(rp) = &ev.return_path_domain {
        if !ev.from_domain.is_empty() && !same_site(rp, &ev.from_domain) {
            let msg = format!("退信地址域名 ({rp}) 与发件域名 ({from}) 不一致");
            findings.push(msg.clone());
            escalate(&mut trust, &mut summary, SenderTrust::Suspicious, &msg);
        }
    }

    SenderCheck {
        trust,
        summary,
        findings,
        from_domain: ev.from_domain.clone(),
        dkim_domain: None,
        authority: None,
        lookalike_warning,
    }
}

/// 三处阅读器（原生阅读卡片 / WebView 会话卡片 / 独立阅读窗）共用的
/// 发件人仿冒警告显示模型；渲染层只做展示，不再各自判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoofWarning {
    pub trust: SenderTrust,
    /// 发件人旁的徽标文字（`Unverified` 不显示徽标 → `None`）。
    pub badge: Option<&'static str>,
    /// 顶部警告横幅文本：`Fail` 恒显，`Suspicious` 仅在开关开启时存在。
    pub banner: Option<String>,
}

impl SpoofWarning {
    /// 缺少信头的旧缓存按「未核验」处理。
    pub fn unverified() -> Self {
        spoof_warning(&SenderCheck::default(), false)
    }
}

/// 把判定结果套上开关语义：`Suspicious` 级别仅在 `show_spoof_banner` 开启时
/// 出横幅，`Fail`（可信来源的认证失败）始终提示。
pub fn spoof_warning(check: &SenderCheck, show_spoof_banner: bool) -> SpoofWarning {
    let trust = check.trust;
    let badge = match trust {
        SenderTrust::Pass => Some("已验证"),
        SenderTrust::Suspicious => Some("可疑"),
        SenderTrust::Fail => Some("认证失败"),
        SenderTrust::Unverified => None,
    };
    let reason = check
        .lookalike_warning
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if check.summary.is_empty() {
                check.findings.first().cloned().unwrap_or_default()
            } else {
                check.summary.clone()
            }
        });
    let banner = match trust {
        SenderTrust::Fail => Some(format!("发件人仿冒警告：认证失败——{reason}")),
        SenderTrust::Suspicious if show_spoof_banner => {
            Some(format!("发件人仿冒警告：可疑——{reason}"))
        }
        _ => None,
    };
    SpoofWarning {
        trust,
        badge,
        banner,
    }
}

fn is_homograph_suspect(domain: &str) -> bool {
    !domain.is_ascii()
}

pub fn domain_of(addr: &str) -> Option<String> {
    let (_, domain) = addr.rsplit_once('@')?;
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    (!domain.is_empty()).then_some(domain)
}

fn same_site(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && registrable(a) == registrable(b)
}

pub fn registrable(domain: &str) -> String {
    const TWO_PART: &[&str] = &[
        "co", "com", "net", "org", "gov", "edu", "ac", "or", "ne", "gouv",
    ];
    let labels: Vec<&str> = domain.split('.').filter(|l| !l.is_empty()).collect();
    let n = labels.len();
    if n < 3 {
        return labels.join(".");
    }
    let take = if labels[n - 1].len() <= 3 && TWO_PART.contains(&labels[n - 2]) {
        3
    } else {
        2
    };
    labels[n - take..].join(".")
}

fn domain_in_display_name(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if let Some(at) = lower.find('@') {
        let rest = &lower[at + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
            .unwrap_or(rest.len());
        let domain = rest[..end].trim_end_matches('.');
        if domain.contains('.') {
            return Some(domain.to_string());
        }
    }
    lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
        .find(|word| {
            let word = word.trim_end_matches('.');
            match word.rsplit_once('.') {
                Some((host, tld)) => {
                    !host.is_empty()
                        && (2..=24).contains(&tld.len())
                        && tld.chars().all(|c| c.is_ascii_alphabetic())
                }
                None => false,
            }
        })
        .map(|w| w.trim_end_matches('.').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trusted() -> Vec<String> {
        vec!["example.com".to_string()]
    }

    #[test]
    fn suspicious_reply_and_return_path_domains() {
        let raw = concat!(
            "Authentication-Results: mx.example.com; dmarc=pass\r\n",
            "From: User <user@example.com>\r\n",
            "Reply-To: reply@other.example\r\n",
            "Return-Path: <bounce@third.example>\r\n\r\nbody"
        );
        let result = check_sender(raw.as_bytes(), &trusted());
        assert_eq!(result.trust, SenderTrust::Suspicious);
        assert!(result.findings.iter().any(|s| s.contains("other.example")));
        assert!(result.findings.iter().any(|s| s.contains("third.example")));
    }

    #[test]
    fn forged_authentication_results_never_produce_trust_marks() {
        let raw = concat!(
            "Authentication-Results: forge.evil.example; dmarc=pass; spf=pass\r\n",
            "From: Bank <bank@example.com>\r\n\r\nhi\r\n"
        );
        let res = check_sender(raw.as_bytes(), &trusted());
        assert_eq!(res.trust, SenderTrust::Unverified);
        assert_eq!(res.summary, "无法确认认证结果来自可信的邮件服务商。");
    }

    #[test]
    fn trusted_receiver_fail_is_always_reported() {
        let raw = concat!(
            "Authentication-Results: mx1.example.com; spf=fail; dmarc=fail\r\n",
            "From: Boss <boss@example.com>\r\n\r\nhi\r\n"
        );
        let res = check_sender(raw.as_bytes(), &trusted());
        assert_eq!(res.trust, SenderTrust::Fail);
        let warn = spoof_warning(&res, false);
        assert_eq!(warn.trust, SenderTrust::Fail);
        assert_eq!(warn.badge, Some("认证失败"));
        assert!(warn
            .banner
            .is_some_and(|b| b.starts_with("发件人仿冒警告：认证失败")));
    }

    #[test]
    fn trusted_receiver_pass_is_recognized() {
        let raw = concat!(
            "Authentication-Results: example.com 1; dkim=pass header.d=example.com; dmarc=pass\r\n",
            "From: Amazon <update@example.com>\r\n\r\nhi\r\n"
        );
        let res = check_sender(raw.as_bytes(), &trusted());
        assert_eq!(res.trust, SenderTrust::Pass);
        assert!(res.lookalike_warning.is_none());
        let warn = spoof_warning(&res, false);
        assert_eq!(warn.badge, Some("已验证"));
        assert!(warn.banner.is_none());
    }

    #[test]
    fn missing_headers_yield_unverified_and_no_badge() {
        let res = check_headers(&SenderHeaders::default(), &trusted());
        assert_eq!(res.trust, SenderTrust::Unverified);
        assert!(res.findings.is_empty());
        let warn = spoof_warning(&res, true);
        assert_eq!(warn.badge, None);
        assert!(warn.banner.is_none());
        assert_eq!(warn, SpoofWarning::unverified());
    }

    #[test]
    fn suspicious_banner_follows_the_preference_switch() {
        let raw = concat!("From: \"support@apple.com\" <phish@evil.com>\r\n\r\nhi\r\n");
        let res = check_sender(raw.as_bytes(), &[]);
        assert_eq!(res.trust, SenderTrust::Suspicious);
        let off = spoof_warning(&res, false);
        assert!(off.banner.is_none());
        assert_eq!(off.badge, Some("可疑"));
        let on = spoof_warning(&res, true);
        assert!(on
            .banner
            .is_some_and(|b| b.starts_with("发件人仿冒警告：可疑")));
    }

    #[test]
    fn dmarc_pass_and_spoof_detection() {
        let ok_raw = concat!(
            "Authentication-Results: mx.example.com; spf=pass; dkim=pass header.d=amazon.in; dmarc=pass\r\n",
            "From: Amazon <update@amazon.in>\r\n\r\nhi\r\n"
        );
        let res = check_sender(ok_raw.as_bytes(), &trusted());
        assert_eq!(res.trust, SenderTrust::Pass);
        assert!(res.lookalike_warning.is_none());

        let spoof_raw = concat!(
            "Authentication-Results: mx.example.com; spf=pass; dkim=pass header.d=evil.com; dmarc=pass\r\n",
            "From: \"support@apple.com\" <phish@evil.com>\r\n\r\nhi\r\n"
        );
        let spoof = check_sender(spoof_raw.as_bytes(), &trusted());
        assert_eq!(spoof.trust, SenderTrust::Suspicious);
        assert!(spoof.lookalike_warning.is_some());
    }

    #[test]
    fn untrusted_authentication_still_checks_reply_and_return_path() {
        let raw = concat!(
            "Authentication-Results: fake.example; dmarc=pass\r\n",
            "From: User <user@example.com>\r\n",
            "Reply-To: reply@other.example\r\n",
            "Return-Path: <bounce@third.example>\r\n\r\nbody"
        );
        let result = check_sender(raw.as_bytes(), &[]);
        // 伪造的认证头不产生可信标记；Reply-To / Return-Path 不一致仍按可疑信号处理。
        assert_eq!(result.trust, SenderTrust::Suspicious);
        assert!(result.findings.iter().any(|s| s.contains("other.example")));
        assert!(result.findings.iter().any(|s| s.contains("third.example")));
    }

    #[test]
    fn authserv_id_parsing_accepts_versions_and_subdomains() {
        let ar = parse_auth_results("example.com 1; dmarc=pass").expect("解析成功");
        assert_eq!(ar.authserv, "example.com");
        assert_eq!(ar.dmarc.as_deref(), Some("pass"));
        assert!(is_trusted_authserv("mx1.example.com", &trusted()));
        assert!(!is_trusted_authserv("evil.example", &trusted()));
        assert!(!is_trusted_authserv("", &trusted()));
    }

    #[test]
    fn trusted_receiver_domains_merge_account_and_known_providers() {
        let merged = trusted_receiver_domains(&["Bob@Gmail.com".to_string()]);
        assert!(merged.iter().any(|d| d == "gmail.com"));
        assert!(merged.iter().any(|d| d == "outlook.com"));
        assert_eq!(merged.iter().filter(|d| *d == "gmail.com").count(), 1);
    }

    #[test]
    fn headers_from_message_reuses_receipt_header_extraction() {
        let parsed = mail_parser::MessageParser::default()
            .parse(
                concat!(
                    "From: Ann <ann@example.org>\r\n",
                    "Reply-To: Ann <ann@other.example>\r\n",
                    "Return-Path: <bounce@example.org>\r\n",
                    "Authentication-Results: mx.example.org; spf=pass\r\n\r\n正文\r\n"
                )
                .as_bytes(),
            )
            .expect("fixture parses");
        let headers = headers_from_message(&parsed);
        assert_eq!(headers.from, "Ann <ann@example.org>");
        assert_eq!(headers.reply_to.as_deref(), Some("Ann <ann@other.example>"));
        assert_eq!(headers.return_path.as_deref(), Some("<bounce@example.org>"));
        assert!(headers
            .auth_results
            .as_deref()
            .is_some_and(|v| v.contains("spf=pass")));
        let check = check_headers(&headers, &trusted());
        assert_eq!(check.trust, SenderTrust::Suspicious);
    }
}
