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
    let auth_list = crate::receipt::raw_headers(parsed, "Authentication-Results");
    let auth_results = (!auth_list.is_empty()).then(|| auth_list.join("\n"));
    SenderHeaders {
        reply_to: crate::receipt::raw_header(parsed, "Reply-To"),
        return_path: crate::receipt::raw_header(parsed, "Return-Path"),
        auth_results,
        from,
    }
}

const PROVIDER_GROUPS: &[&[&str]] = &[
    &["gmail.com", "googlemail.com", "google.com"],
    &[
        "outlook.com",
        "hotmail.com",
        "live.com",
        "office365.com",
        "microsoft.com",
    ],
    &["qq.com", "foxmail.com"],
    &["163.com", "126.com"],
    &["icloud.com", "me.com", "apple.com"],
    &["proton.me", "protonmail.com"],
    &["sina.com"],
    &["aliyun.com"],
    &["yahoo.com"],
    &["fastmail.com"],
    &["zoho.com"],
    &["yandex.com"],
];

fn expand_provider_group(domain: &str, out: &mut Vec<String>) {
    let norm = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if norm.is_empty() {
        return;
    }
    if !out.contains(&norm) {
        out.push(norm.clone());
    }
    for group in PROVIDER_GROUPS {
        if group.iter().any(|p| norm == *p || same_site(&norm, p)) {
            for &member in *group {
                let m = member.to_ascii_lowercase();
                if !out.contains(&m) {
                    out.push(m);
                }
            }
        }
    }
}

/// 可信接收服务的接收域：仅围绕当前账号自己的收件域（及其所属已知服务商的收件域）去重展开，
/// 不再无条件注入无关外部公共服务商。
///
/// 只有 authserv-id 落在这些域内的 `Authentication-Results` 才参与
/// `Pass` / `Fail` 判定；任意伪造的认证头不产生可信标记。
pub fn trusted_receiver_domains(account_domains: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in account_domains {
        let domain = if raw.contains('@') {
            domain_of(raw).unwrap_or_default()
        } else {
            raw.trim().trim_end_matches('.').to_ascii_lowercase()
        };
        expand_provider_group(&domain, &mut out);
    }
    out
}

/// 账号的全部收件服务域（主地址、别名与 `imap_host` 域名；若属于已知服务商则附带该服务商自身收件域）。
pub fn account_receiver_domains(account: &AccountConfig) -> Vec<String> {
    let mut out = Vec::new();
    for addr in std::iter::once(account.email.trim())
        .chain(account.aliases.iter().map(|a| a.email.trim()))
        .filter(|a| !a.is_empty())
    {
        if let Some(domain) = domain_of(addr) {
            expand_provider_group(&domain, &mut out);
        }
    }
    let imap_host = account.imap_host.trim().trim_end_matches('.');
    if !imap_host.is_empty() && imap_host.parse::<std::net::IpAddr>().is_err() {
        if let Some(domain) = domain_of(&format!("x@{imap_host}")) {
            expand_provider_group(&domain, &mut out);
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
    dkim_domains: Vec<String>,
    dmarc: Option<String>,
}

fn auth_result_priority(val: &str) -> u8 {
    match val {
        "fail" => 4,
        "softfail" | "permerror" => 3,
        "temperror" | "policy" | "neutral" | "none" => 2,
        "pass" => 1,
        _ => 0,
    }
}

fn merge_auth_result(slot: &mut Option<String>, candidate: String) {
    let replace = match slot.as_deref() {
        None => true,
        Some(existing) => auth_result_priority(&candidate) > auth_result_priority(existing),
    };
    if replace {
        *slot = Some(candidate);
    }
}

impl AuthResults {
    /// 可信来源下的最终结论：仅当 `dmarc=pass` 或对齐的 `dkim=pass` 时判 `Pass`；
    /// `softfail` / `permerror` 绝不判 `Pass`；任何 `fail` 判 `Fail`（`fail` 优先于 `pass`）。
    fn verdict(&self, from_domain: &str) -> SenderTrust {
        let results = [
            self.spf.as_deref(),
            self.dkim.as_deref(),
            self.dmarc.as_deref(),
        ];
        if results.iter().any(|v| matches!(v, Some("fail"))) {
            return SenderTrust::Fail;
        }
        if matches!(self.dmarc.as_deref(), Some("pass")) {
            return SenderTrust::Pass;
        }
        if matches!(self.dkim.as_deref(), Some("pass")) {
            let dmarc_bad = matches!(self.dmarc.as_deref(), Some("softfail" | "permerror"));
            let spf_bad = matches!(self.spf.as_deref(), Some("softfail" | "permerror"));
            if !dmarc_bad
                && !spf_bad
                && !from_domain.is_empty()
                && self
                    .dkim_domains
                    .iter()
                    .any(|dkim_d| same_site(dkim_d, from_domain))
            {
                return SenderTrust::Pass;
            }
        }
        SenderTrust::Unverified
    }
}

/// 剥离 RFC 8601 `Authentication-Results` 中的 `(...)` 注释（支持嵌套括号）。
fn strip_auth_comments(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth > 0 {
                    depth -= 1;
                    out.push(' ');
                }
            }
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

fn is_valid_authserv_token(tok: &str) -> bool {
    let t = tok.trim().trim_end_matches('.');
    !t.is_empty()
        && t.contains('.')
        && t.is_ascii()
        && t.split('.').all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && !t
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_digit()))
}

/// 解析 `Authentication-Results` 头：先剥离 `(...)` 注释，严格要求首段第一个 token 为合法 `authserv-id`，
/// 其后扫描全部段的 `spf=` / `dkim=` / `dmarc=`（`fail` 优先于 `pass`）与全部 `dkim=pass` 的对齐域。
fn parse_auth_results(raw: &str) -> Option<AuthResults> {
    let cleaned = strip_auth_comments(raw);
    let mut segments = cleaned.split(';');
    let authserv_raw = segments.next()?.trim();
    if authserv_raw.is_empty() {
        return None;
    }
    let first_tok = authserv_raw.split_whitespace().next()?;
    if !is_valid_authserv_token(first_tok) {
        return None;
    }
    let authserv = first_tok.trim_end_matches('.').to_ascii_lowercase();

    let mut spf: Option<String> = None;
    let mut dkim: Option<String> = None;
    let mut dmarc: Option<String> = None;
    let mut dkim_domains: Vec<String> = Vec::new();

    for seg in segments {
        let mut seg_dkim_pass = false;
        let mut seg_dkim_domain: Option<String> = None;
        for token in seg.split_whitespace() {
            let Some((key, value)) = token.split_once('=') else {
                continue;
            };
            let val_norm = value.trim().trim_matches('.').to_ascii_lowercase();
            if key.eq_ignore_ascii_case("spf") {
                merge_auth_result(&mut spf, val_norm);
            } else if key.eq_ignore_ascii_case("dkim") {
                if val_norm == "pass" {
                    seg_dkim_pass = true;
                }
                merge_auth_result(&mut dkim, val_norm);
            } else if key.eq_ignore_ascii_case("dmarc") {
                merge_auth_result(&mut dmarc, val_norm);
            } else if key.eq_ignore_ascii_case("header.d") {
                if let Some(d) = domain_of(&format!("x@{}", value.trim())) {
                    seg_dkim_domain = Some(d);
                }
            } else if key.eq_ignore_ascii_case("header.i") && seg_dkim_domain.is_none() {
                if let Some(d) = domain_of(value.trim()) {
                    seg_dkim_domain = Some(d);
                }
            }
        }
        if seg_dkim_pass {
            if let Some(d) = seg_dkim_domain {
                if !dkim_domains.contains(&d) {
                    dkim_domains.push(d);
                }
            }
        }
    }

    Some(AuthResults {
        authserv,
        spf,
        dkim,
        dkim_domains,
        dmarc,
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
    for (a, _) in trimmed.rmatch_indices('<') {
        if let Some(rel_b) = trimmed[a + 1..].find('>') {
            let b = a + 1 + rel_b;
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

/// 展开 RFC 5322 折叠信头续行（`\r\n` 或 `\n` 后紧跟空格或制表符合并为单个空格）。
fn unfold_header_lines(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r'
            && bytes.get(i + 1) == Some(&b'\n')
            && matches!(bytes.get(i + 2), Some(b' ' | b'\t'))
        {
            out.push(' ');
            i += 3;
            while matches!(bytes.get(i), Some(b' ' | b'\t')) {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'\n' && matches!(bytes.get(i + 1), Some(b' ' | b'\t')) {
            out.push(' ');
            i += 2;
            while matches!(bytes.get(i), Some(b' ' | b'\t')) {
                i += 1;
            }
            continue;
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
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

    // 认证结论只采信可信接收服务的 authserv-id；扫描全部 Authentication-Results 头（fail 优先于 pass）。
    if let Some(auth_raw) = ev.auth_results.as_deref() {
        let unfolded = unfold_header_lines(auth_raw);
        for line in unfolded.lines() {
            let Some(ar) = parse_auth_results(line) else {
                continue;
            };
            if is_trusted_authserv(&ar.authserv, trusted_receivers) {
                match ar.verdict(&ev.from_domain) {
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
    }

    for claimed in domains_in_display_name(&ev.from_name) {
        if !ev.from_domain.is_empty() && !same_site(&claimed, &ev.from_domain) {
            let msg =
                format!("仿冒风险：发件人显示名称声称来自 \"{claimed}\"，但实际发件域名为 {from}");
            findings.push(msg.clone());
            lookalike_warning.get_or_insert_with(|| msg.clone());
            escalate(&mut trust, &mut summary, SenderTrust::Suspicious, &msg);
        }
    }
    if display_name_has_confusable_domain(&ev.from_name) {
        let msg = format!("仿冒风险：发件人显示名称包含易混淆域名字符，实际发件域名为 {from}");
        findings.push(msg.clone());
        lookalike_warning.get_or_insert_with(|| msg.clone());
        escalate(&mut trust, &mut summary, SenderTrust::Suspicious, &msg);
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
        "co", "com", "net", "org", "gov", "edu", "ac", "or", "ne", "gouv", "go", "mil", "lg", "nic",
    ];
    const MULTI_TENANT_TWO_PART: &[&str] = &[
        "github.io",
        "gitlab.io",
        "bitbucket.io",
        "sourceforge.io",
        "readthedocs.io",
        "pages.dev",
        "workers.dev",
        "r2.dev",
        "trycloudflare.com",
        "netlify.app",
        "vercel.app",
        "herokuapp.com",
        "appspot.com",
        "firebaseapp.com",
        "web.app",
        "azurewebsites.net",
        "cloudfront.net",
        "blogspot.com",
        "wordpress.com",
        "tumblr.com",
        "wixsite.com",
        "webflow.io",
        "notion.site",
        "fly.dev",
        "onrender.com",
        "railway.app",
        "surge.sh",
        "duckdns.org",
        "ddns.net",
        "eu.org",
        "pythonanywhere.com",
        "glitch.me",
        "repl.co",
        "ngrok.io",
        "ngrok-free.app",
        "myshopify.com",
        "zendesk.com",
        "force.com",
        "salesforce.com",
        "azurecontainer.io",
    ];
    const MULTI_TENANT_THREE_PART: &[&str] = &[
        "s3.amazonaws.com",
        "execute-api.amazonaws.com",
        "blob.core.windows.net",
    ];

    let norm = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = norm.split('.').filter(|l| !l.is_empty()).collect();
    let n = labels.len();
    if n < 3 {
        return labels.join(".");
    }
    if n >= 4 {
        let last3 = labels[n - 3..].join(".");
        if MULTI_TENANT_THREE_PART.contains(&last3.as_str()) {
            return labels[n - 4..].join(".");
        }
    }
    let last2 = labels[n - 2..].join(".");
    if MULTI_TENANT_TWO_PART.contains(&last2.as_str()) {
        return labels[n - 3..].join(".");
    }
    let take = if labels[n - 1].len() == 2
        && labels[n - 1].chars().all(|c| c.is_ascii_alphabetic())
        && TWO_PART.contains(&labels[n - 2])
    {
        3
    } else {
        2
    };
    labels[n - take..].join(".")
}

fn normalize_confusable_punctuation(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '\u{FF20}' => '@',
            '\u{FF0E}' | '\u{3002}' => '.',
            _ => c,
        })
        .collect::<String>()
        .to_ascii_lowercase()
}

fn domains_in_display_name(name: &str) -> Vec<String> {
    let lower = normalize_confusable_punctuation(name);
    let mut out = Vec::new();
    for (at, _) in lower.match_indices('@') {
        let rest = &lower[at + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
            .unwrap_or(rest.len());
        let domain = rest[..end].trim_end_matches('.');
        if domain.contains('.') && !out.iter().any(|d| d == domain) {
            out.push(domain.to_string());
        }
    }
    for word in lower.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-')) {
        let word = word.trim_end_matches('.');
        if let Some((host, tld)) = word.rsplit_once('.') {
            if !host.is_empty()
                && (2..=24).contains(&tld.len())
                && tld.chars().all(|c| c.is_ascii_alphabetic())
                && !out.iter().any(|d| d == word)
            {
                out.push(word.to_string());
            }
        }
    }
    out
}

fn display_name_has_confusable_domain(name: &str) -> bool {
    for raw_tok in name.split_whitespace() {
        let tok =
            raw_tok.trim_matches(|c: char| matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | ','));
        if tok.is_ascii() {
            continue;
        }
        // 包含非 ASCII 字符同时形似邮箱或域名（含 `@` / `＠` 或 `.` 后跟纯 ASCII TLD）。
        let norm = normalize_confusable_punctuation(tok);
        if norm.contains('@') {
            return true;
        }
        if let Some((left, tld)) = norm.rsplit_once('.') {
            if !left.is_empty()
                && (2..=24).contains(&tld.len())
                && tld.chars().all(|c| c.is_ascii_alphabetic())
            {
                return true;
            }
        }
    }
    false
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
        let raw = "From: \"support@apple.com\" <phish@evil.com>\r\n\r\nhi\r\n";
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
        assert!(merged.iter().any(|d| d == "googlemail.com"));
        assert!(!merged.iter().any(|d| d == "outlook.com"));
        assert!(!merged.iter().any(|d| d == "qq.com"));
        assert_eq!(merged.iter().filter(|d| *d == "gmail.com").count(), 1);

        let custom = trusted_receiver_domains(&["acme.corp".to_string()]);
        assert_eq!(custom, vec!["acme.corp".to_string()]);
    }

    #[test]
    fn account_receiver_domains_include_imap_host_and_only_matching_provider() {
        let acc = AccountConfig {
            email: "alice@custom.example".into(),
            imap_host: "imap.custom.example".into(),
            ..Default::default()
        };
        let domains = account_receiver_domains(&acc);
        assert!(domains.contains(&"custom.example".to_string()));
        assert!(domains.contains(&"imap.custom.example".to_string()));
        assert!(!domains.contains(&"gmail.com".to_string()));
        assert!(!domains.contains(&"outlook.com".to_string()));
    }

    #[test]
    fn auth_results_strips_comments_picks_first_domain_and_checks_verdict() {
        let forged_comment = concat!(
            "Authentication-Results: evil.example (mx.example.com); dkim=pass header.d=other.example\r\n",
            "From: Victim <v@example.com>\r\n\r\nhi\r\n"
        );
        let res = check_sender(forged_comment.as_bytes(), &trusted());
        assert_eq!(res.trust, SenderTrust::Unverified);

        // 仅 spf=pass 或 softfail/permerror 或无对齐第三方 dkim=pass 均不判 Pass。
        for header in [
            "Authentication-Results: mx.example.com; spf=pass\r\nFrom: A <a@example.com>\r\n\r\nhi\r\n",
            "Authentication-Results: mx.example.com; spf=softfail\r\nFrom: A <a@example.com>\r\n\r\nhi\r\n",
            "Authentication-Results: mx.example.com; dmarc=permerror\r\nFrom: A <a@example.com>\r\n\r\nhi\r\n",
            "Authentication-Results: mx.example.com; dkim=pass header.d=thirdparty.example\r\nFrom: A <a@example.com>\r\n\r\nhi\r\n",
        ] {
            let check = check_sender(header.as_bytes(), &trusted());
            assert_ne!(check.trust, SenderTrust::Pass, "不应判 Pass: {header}");
        }

        // 对齐的 dkim=pass 应判 Pass。
        let aligned = "Authentication-Results: mx.example.com; dkim=pass header.d=example.com\r\nFrom: A <a@example.com>\r\n\r\nhi\r\n";
        assert_eq!(
            check_sender(aligned.as_bytes(), &trusted()).trust,
            SenderTrust::Pass
        );
    }

    #[test]
    fn registrable_handles_three_letter_gtlds_and_display_name_multi_at_non_ascii() {
        assert_eq!(registrable("mail.co.com"), "co.com");
        assert_eq!(registrable("news.bbc.co.uk"), "bbc.co.uk");

        let multi_at = "From: \"me@evil.com support@apple.com\" <phish@evil.com>\r\n\r\nhi\r\n";
        assert_eq!(
            check_sender(multi_at.as_bytes(), &[]).trust,
            SenderTrust::Suspicious
        );

        let homograph_display = "From: \"p\u{0430}ypal.com\" <phish@evil.com>\r\n\r\nhi\r\n";
        assert_eq!(
            check_sender(homograph_display.as_bytes(), &[]).trust,
            SenderTrust::Suspicious
        );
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

    #[test]
    fn spoofed_nested_angle_bracket_prefix_authserv_multi_dkim_and_multi_tenant_suffix() {
        // 显示名内嵌 <admin@bank.com> 必须识别仿冒而非被 find('<') 误切。
        let nested_from = "From: \"Fake <admin@bank.com>\" <phish@evil.com>\r\n\r\nhi\r\n";
        let res = check_sender(nested_from.as_bytes(), &trusted());
        assert_eq!(res.trust, SenderTrust::Suspicious);
        assert_eq!(res.from_domain, "evil.com");
        assert!(res.lookalike_warning.is_some());

        // authserv-id 必须是第 0 段第一个 token，不可跳过无点号前缀。
        assert!(parse_auth_results("evil mx.example.com; dmarc=pass").is_none());

        // 同一头内 dkim=fail 优先于 dkim=pass；多条 Authentication-Results 头均参与判定。
        let multi_dkim = concat!(
            "Authentication-Results: mx.example.com; dkim=pass header.d=example.com; dkim=fail header.d=example.com\r\n",
            "From: A <a@example.com>\r\n\r\nhi\r\n"
        );
        assert_eq!(
            check_sender(multi_dkim.as_bytes(), &trusted()).trust,
            SenderTrust::Fail
        );

        let multi_headers = concat!(
            "Authentication-Results: mx1.example.com; dmarc=pass\r\n",
            "Authentication-Results: mx2.example.com; dkim=fail header.d=example.com\r\n",
            "From: A <a@example.com>\r\n\r\nhi\r\n"
        );
        assert_eq!(
            check_sender(multi_headers.as_bytes(), &trusted()).trust,
            SenderTrust::Fail
        );

        // 多租户公共后缀不得互认同站。
        assert_eq!(registrable("alice.github.io"), "alice.github.io");
        assert_eq!(registrable("sub.alice.github.io"), "alice.github.io");
        assert!(!same_site("alice.github.io", "phish.github.io"));
    }

    #[test]
    fn folded_auth_results_trailing_angle_bracket_and_azurecontainer_two_part() {
        // 1. 折叠续行的 Authentication-Results（如 via SenderHeaders::from_parts）不得丢失 fail 结论。
        let headers = SenderHeaders::from_parts(
            "Boss <boss@example.com>",
            None,
            None,
            Some("mx.example.com;\r\n  dkim=pass header.d=example.com;\r\n\tdmarc=fail"),
        );
        let folded_res = check_headers(&headers, &trusted());
        assert_eq!(folded_res.trust, SenderTrust::Fail);

        // 2. 尾部存在未闭合 `<`（如 `(<1)`）不得吞掉真正 `<phish@evil.com>` 与显示名。
        let trailing_headers = SenderHeaders::from_parts(
            "\"support@apple.com\" <phish@evil.com> (<1)",
            None,
            None,
            None,
        );
        let trailing_res = check_headers(&trailing_headers, &trusted());
        assert_eq!(trailing_res.from_domain, "evil.com");
        assert_eq!(trailing_res.trust, SenderTrust::Suspicious);
        assert!(trailing_res.lookalike_warning.is_some());

        // 3. azurecontainer.io 属于二段多租户公共后缀，不同子域不得互认同站。
        assert_eq!(
            registrable("foo.azurecontainer.io"),
            "foo.azurecontainer.io"
        );
        assert_eq!(
            registrable("bar.azurecontainer.io"),
            "bar.azurecontainer.io"
        );
        assert!(!same_site("foo.azurecontainer.io", "bar.azurecontainer.io"));
    }
}
