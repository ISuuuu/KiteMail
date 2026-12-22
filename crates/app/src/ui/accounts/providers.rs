use gpui_kit::{
    div, img, px, rems, rgb, white, AnyElement, FontWeight, Hsla, IntoElement, ObjectFit,
    ParentElement, SharedString, Styled, StyledImage,
};
use kitemail_mail_core::config::{AccountConfig, AuthBackend};

/// 服务商接入类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProviderKind {
    Manual,
    Microsoft,
    Pop3,
    Jmap,
    Preset,
}

/// 服务商预设定义（保留原版 Linux 全部可用服务商，并补充国内常用邮箱、Gmail 与 POP3 预设）。
#[derive(Clone, Copy, Debug)]
pub(crate) struct AccountProvider {
    pub id: &'static str,
    pub label: &'static str,
    pub kind: ProviderKind,
    pub brand: Option<&'static str>,
    pub featured_on_welcome: bool,
    pub imap_host: &'static str,
    pub imap_port: u16,
    pub imap_tls: bool,
    pub pop3_port: u16,
    pub pop3_tls: bool,
    pub smtp_host: &'static str,
    pub smtp_port: u16,
    pub smtp_tls: bool,
    pub hint: &'static str,
}

/// 服务商下拉菜单全部条目（共 19 项：IMAP 手动 + Microsoft OAuth2 + POP3 手动 + JMAP + 国内常用/主流 IMAP 预设）。
pub(crate) const ACCOUNT_PROVIDERS: &[AccountProvider] = &[
    AccountProvider {
        id: "manual",
        label: "手动设置（IMAP / SMTP）",
        kind: ProviderKind::Manual,
        brand: None,
        featured_on_welcome: false,
        imap_host: "",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "",
        smtp_port: 465,
        smtp_tls: true,
        hint: "手动填写邮件服务商提供的 IMAP 与 SMTP 服务器地址和端口。",
    },
    AccountProvider {
        id: "microsoft",
        label: "Microsoft 365 / Outlook",
        kind: ProviderKind::Microsoft,
        brand: Some("outlook"),
        featured_on_welcome: false,
        imap_host: "",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "",
        smtp_port: 587,
        smtp_tls: false,
        hint: "通过系统浏览器完成 Microsoft OAuth2 登录授权（支持 Outlook.com / Hotmail / Live / Microsoft 365）。",
    },
    AccountProvider {
        id: "pop3",
        label: "手动设置（POP3 / SMTP）",
        kind: ProviderKind::Pop3,
        brand: None,
        featured_on_welcome: false,
        imap_host: "",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "",
        smtp_port: 465,
        smtp_tls: true,
        hint: "手动填写邮件服务商提供的 POP3 与 SMTP 服务器地址和端口。",
    },
    AccountProvider {
        id: "jmap",
        label: "JMAP（Fastmail / Stalwart 等）",
        kind: ProviderKind::Jmap,
        brand: None,
        featured_on_welcome: false,
        imap_host: "",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "",
        smtp_port: 465,
        smtp_tls: true,
        hint: "支持标准 RFC 8620/8621 JMAP 服务（自动访问 .well-known/jmap，收发均经 HTTPS 完成）。",
    },
    AccountProvider {
        id: "qq",
        label: "QQ 邮箱",
        kind: ProviderKind::Preset,
        brand: Some("qq"),
        featured_on_welcome: true,
        imap_host: "imap.qq.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.qq.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "QQ 邮箱需在网页版「设置 → 账号」开启 IMAP/SMTP 服务，并填写生成的 16 位授权码（非 QQ 登录密码）。",
    },
    AccountProvider {
        id: "netease163",
        label: "网易 163",
        kind: ProviderKind::Preset,
        brand: Some("netease163"),
        featured_on_welcome: true,
        imap_host: "imap.163.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.163.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "网易 163 需在网页版「设置 → POP3/SMTP/IMAP」开启 IMAP/SMTP 服务，并填写客户端授权密码。",
    },
    AccountProvider {
        id: "netease126",
        label: "网易 126",
        kind: ProviderKind::Preset,
        brand: Some("netease126"),
        featured_on_welcome: true,
        imap_host: "imap.126.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.126.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "网易 126 需在网页版「设置 → POP3/SMTP/IMAP」开启 IMAP/SMTP 服务，并填写客户端授权密码。",
    },
    AccountProvider {
        id: "exmail",
        label: "腾讯企业邮",
        kind: ProviderKind::Preset,
        brand: Some("exmail"),
        featured_on_welcome: true,
        imap_host: "imap.exmail.qq.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.exmail.qq.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "若管理员开启了安全登录或微信绑定，请在腾讯企业邮网页端「设置 → 账号安全」生成客户端专用密码。",
    },
    AccountProvider {
        id: "aliyun_qiye",
        label: "阿里企业邮",
        kind: ProviderKind::Preset,
        brand: Some("aliyun_qiye"),
        featured_on_welcome: true,
        imap_host: "imap.qiye.aliyun.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.qiye.aliyun.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "请使用完整企业邮箱地址作为用户名；如开启三方客户端安全密码，请在阿里企业邮网页端生成专用密码。",
    },
    AccountProvider {
        id: "gmail",
        label: "Gmail",
        kind: ProviderKind::Preset,
        brand: Some("gmail"),
        featured_on_welcome: true,
        imap_host: "imap.gmail.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.gmail.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "Gmail 需在 Google 账号开启「两步验证」，并在安全性设置中生成 16 位「应用专用密码 (App Password)」。",
    },
    AccountProvider {
        id: "icloud",
        label: "iCloud",
        kind: ProviderKind::Preset,
        brand: Some("icloud"),
        featured_on_welcome: true,
        imap_host: "imap.mail.me.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.mail.me.com",
        smtp_port: 587,
        smtp_tls: false,
        hint: "iCloud 需在 account.apple.com 生成「App 专用密码」后填写，不支持直接使用 Apple ID 登录密码。",
    },
    AccountProvider {
        id: "yahoo",
        label: "Yahoo Mail",
        kind: ProviderKind::Preset,
        brand: Some("yahoo"),
        featured_on_welcome: false,
        imap_host: "imap.mail.yahoo.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.mail.yahoo.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "Yahoo 需在账号安全设置中开启「生成应用密码」并使用应用专用密码登录。",
    },
    AccountProvider {
        id: "proton",
        label: "Proton Mail (Bridge)",
        kind: ProviderKind::Preset,
        brand: Some("proton"),
        featured_on_welcome: false,
        imap_host: "127.0.0.1",
        imap_port: 1143,
        imap_tls: false,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "127.0.0.1",
        smtp_port: 1025,
        smtp_tls: false,
        hint: "需先在本机运行 Proton Mail Bridge，并填写 Bridge 面板显示的本地 IMAP/SMTP 密码与端口。",
    },
    AccountProvider {
        id: "fastmail",
        label: "Fastmail",
        kind: ProviderKind::Preset,
        brand: Some("fastmail"),
        featured_on_welcome: true,
        imap_host: "imap.fastmail.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.fastmail.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "Fastmail 需在「设置 → 隐私与安全 → 第三方应用密码」生成专用密码。",
    },
    AccountProvider {
        id: "aol",
        label: "AOL Mail",
        kind: ProviderKind::Preset,
        brand: Some("aol"),
        featured_on_welcome: false,
        imap_host: "imap.aol.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.aol.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "AOL 需在账号安全设置中生成「应用密码」后用于 IMAP/SMTP 登录。",
    },
    AccountProvider {
        id: "zoho",
        label: "Zoho Mail",
        kind: ProviderKind::Preset,
        brand: Some("zoho"),
        featured_on_welcome: false,
        imap_host: "imap.zoho.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.zoho.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "Zoho 建议启用双因素认证并使用应用专用密码；部分地区域名对应 imap.zoho.com.cn / imap.zoho.eu。",
    },
    AccountProvider {
        id: "gmx",
        label: "GMX",
        kind: ProviderKind::Preset,
        brand: Some("gmx"),
        featured_on_welcome: false,
        imap_host: "imap.gmx.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "mail.gmx.com",
        smtp_port: 587,
        smtp_tls: false,
        hint: "请先在 GMX 网页版设置中勾选允许通过 POP3/IMAP 收发邮件。",
    },
    AccountProvider {
        id: "yandex",
        label: "Yandex Mail",
        kind: ProviderKind::Preset,
        brand: Some("yandex"),
        featured_on_welcome: false,
        imap_host: "imap.yandex.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.yandex.com",
        smtp_port: 465,
        smtp_tls: true,
        hint: "Yandex 需在安全设置中开启「邮件客户端应用密码」后使用专用密码登录。",
    },
    AccountProvider {
        id: "mailcom",
        label: "Mail.com",
        kind: ProviderKind::Preset,
        brand: Some("mailcom"),
        featured_on_welcome: false,
        imap_host: "imap.mail.com",
        imap_port: 993,
        imap_tls: true,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: "smtp.mail.com",
        smtp_port: 587,
        smtp_tls: false,
        hint: "请先在 Mail.com 网页端邮箱设置中开启 POP3/IMAP 客户端访问权限。",
    },
];

/// 按账号配置与邮箱域名推断品牌图标 ID（对应 `brands/<id>.png`）。
pub(crate) fn brand_for_account(acc: &AccountConfig) -> Option<&'static str> {
    let (host, port) = match acc.auth_backend {
        AuthBackend::Pop3Smtp => (acc.pop3_host.as_str(), acc.pop3_port),
        AuthBackend::Jmap => (acc.jmap_url.as_str(), 443),
        AuthBackend::Password | AuthBackend::MicrosoftGraphOAuth2 => {
            (acc.imap_host.as_str(), acc.imap_port)
        }
    };
    brand_for_account_fields(acc.auth_backend, host, port, &acc.email)
}

/// 按认证方式、收信主机/端口与邮箱域名推断品牌图标 ID（对应 `brands/<id>.png`）。
pub(crate) fn brand_for_account_fields(
    auth_backend: AuthBackend,
    inbound_host: &str,
    inbound_port: u16,
    email: &str,
) -> Option<&'static str> {
    if auth_backend == AuthBackend::MicrosoftGraphOAuth2 {
        return Some("outlook");
    }
    let host = inbound_host.trim().to_ascii_lowercase();
    let domain = email
        .trim()
        .rsplit_once('@')
        .map(|(_, d)| d.to_ascii_lowercase())
        .unwrap_or_default();

    if host.contains("exmail.qq.com") {
        Some("exmail")
    } else if host.contains("imap.qq.com")
        || host.contains("pop.qq.com")
        || matches!(domain.as_str(), "qq.com" | "foxmail.com" | "vip.qq.com")
    {
        Some("qq")
    } else if host.contains("163.com") || matches!(domain.as_str(), "163.com" | "vip.163.com") {
        Some("netease163")
    } else if host.contains("126.com")
        || matches!(domain.as_str(), "126.com" | "yeah.net" | "vip.126.com")
    {
        Some("netease126")
    } else if host.contains("qiye.aliyun.com") || host.contains("mxhichina.com") {
        Some("aliyun_qiye")
    } else if host.contains("outlook.")
        || host.contains("office365.")
        || host.contains("hotmail.")
        || matches!(
            domain.as_str(),
            "outlook.com" | "hotmail.com" | "live.com" | "msn.com"
        )
        || domain.starts_with("outlook.")
        || domain.starts_with("hotmail.")
        || domain.starts_with("live.")
    {
        Some("outlook")
    } else if host.contains("gmail.com")
        || host.contains("googlemail.com")
        || matches!(domain.as_str(), "gmail.com" | "googlemail.com")
    {
        Some("gmail")
    } else if host.contains("mail.me.com")
        || matches!(domain.as_str(), "icloud.com" | "me.com" | "mac.com")
    {
        Some("icloud")
    } else if host.contains("yahoo.") || domain.starts_with("yahoo.") {
        Some("yahoo")
    } else if (host == "127.0.0.1" && inbound_port == 1143)
        || host.contains("proton")
        || domain.starts_with("proton.")
        || domain == "protonmail.com"
        || domain == "pm.me"
    {
        Some("proton")
    } else if host.contains("fastmail.") || domain.starts_with("fastmail.") {
        Some("fastmail")
    } else if host.contains("aol.") || domain == "aol.com" {
        Some("aol")
    } else if host.contains("zoho.") || domain.starts_with("zoho.") {
        Some("zoho")
    } else if host.contains("gmx.") || domain.starts_with("gmx.") {
        Some("gmx")
    } else if host.contains("yandex.") || domain.starts_with("yandex.") || domain == "ya.ru" {
        Some("yandex")
    } else if host.contains("imap.mail.com")
        || host.contains("pop.mail.com")
        || host.contains("pop3.mail.com")
        || domain == "mail.com"
    {
        Some("mailcom")
    } else if host.contains("stalwart") || domain.contains("stalwart") {
        Some("stalwart")
    } else {
        None
    }
}

/// 根据已有账号配置匹配 `ACCOUNT_PROVIDERS` 索引，未命中回退 `0`（手动设置）。
pub(crate) fn provider_index_for_account(acc: &AccountConfig) -> usize {
    if acc.auth_backend == AuthBackend::MicrosoftGraphOAuth2 {
        return ACCOUNT_PROVIDERS
            .iter()
            .position(|p| p.kind == ProviderKind::Microsoft)
            .unwrap_or(1);
    }
    if acc.auth_backend == AuthBackend::Pop3Smtp {
        return ACCOUNT_PROVIDERS
            .iter()
            .position(|p| p.kind == ProviderKind::Pop3)
            .unwrap_or(2);
    }
    if acc.auth_backend == AuthBackend::Jmap {
        return ACCOUNT_PROVIDERS
            .iter()
            .position(|p| p.kind == ProviderKind::Jmap)
            .unwrap_or(3);
    }
    let host = acc.imap_host.trim().to_ascii_lowercase();
    if host == "127.0.0.1" && acc.imap_port == 1143 {
        if let Some(idx) = ACCOUNT_PROVIDERS.iter().position(|p| p.id == "proton") {
            return idx;
        }
    }
    ACCOUNT_PROVIDERS
        .iter()
        .position(|p| p.kind == ProviderKind::Preset && host.eq_ignore_ascii_case(p.imap_host))
        .unwrap_or(0)
}

/// 渲染品牌 PNG 或通用蓝底白字协议徽章（列表 24px / 编辑页顶部 56px）。
pub(super) fn render_brand_mark_for_protocol(
    brand: Option<&'static str>,
    protocol_label: &'static str,
    size_px: f32,
) -> AnyElement {
    if let Some(b) = brand {
        return img(SharedString::from(format!("brands/{b}.png")))
            .size(px(size_px))
            .object_fit(ObjectFit::Contain)
            .into_any_element();
    }
    let pill_blue = Hsla::from(rgb(0x005bff));
    if size_px >= 40.0 {
        div()
            .size(px(size_px))
            .rounded(px(14.0))
            .bg(pill_blue)
            .flex()
            .items_center()
            .justify_center()
            .text_color(white())
            .text_size(px(size_px * 0.25))
            .font_weight(FontWeight::BOLD)
            .child(protocol_label)
            .into_any_element()
    } else {
        div()
            .w(px(38.0))
            .min_h(px(22.0))
            .py(px(1.0))
            .rounded(px(6.0))
            .bg(pill_blue)
            .flex()
            .items_center()
            .justify_center()
            .text_color(white())
            .text_size(rems(0.625))
            .font_weight(FontWeight::BOLD)
            .child(protocol_label)
            .into_any_element()
    }
}
