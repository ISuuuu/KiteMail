//! Brand Logo / BIMI / Favicon / Gravatar avatar service (pure Rust, no GTK).

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

const MAILBOX_DOMAINS: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "msn.com",
    "icloud.com",
    "me.com",
    "mac.com",
    "yahoo.com",
    "ymail.com",
    "proton.me",
    "protonmail.com",
    "pm.me",
    "fastmail.com",
    "qq.com",
    "163.com",
    "126.com",
    "yeah.net",
    "foxmail.com",
    "sina.com",
    "sohu.com",
    "aol.com",
    "gmx.com",
    "gmx.net",
    "web.de",
    "zoho.com",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrandMeta {
    pub name: &'static str,
    pub short: &'static str,
    pub color: &'static str,
}

const KNOWN_BRANDS: &[(&str, BrandMeta)] = &[
    (
        "github.com",
        BrandMeta {
            name: "GitHub",
            short: "GH",
            color: "#24292f",
        },
    ),
    (
        "apple.com",
        BrandMeta {
            name: "Apple",
            short: "AP",
            color: "#1d1d1f",
        },
    ),
    (
        "microsoft.com",
        BrandMeta {
            name: "Microsoft",
            short: "MS",
            color: "#0078d4",
        },
    ),
    (
        "google.com",
        BrandMeta {
            name: "Google",
            short: "GO",
            color: "#4285f4",
        },
    ),
    (
        "amazon.com",
        BrandMeta {
            name: "Amazon",
            short: "AZ",
            color: "#ff9900",
        },
    ),
    (
        "paypal.com",
        BrandMeta {
            name: "PayPal",
            short: "PP",
            color: "#003087",
        },
    ),
    (
        "stripe.com",
        BrandMeta {
            name: "Stripe",
            short: "ST",
            color: "#635bff",
        },
    ),
    (
        "linear.app",
        BrandMeta {
            name: "Linear",
            short: "LN",
            color: "#5e6ad2",
        },
    ),
    (
        "notion.so",
        BrandMeta {
            name: "Notion",
            short: "NO",
            color: "#2f3437",
        },
    ),
    (
        "cloudflare.com",
        BrandMeta {
            name: "Cloudflare",
            short: "CF",
            color: "#f38020",
        },
    ),
    (
        "vercel.com",
        BrandMeta {
            name: "Vercel",
            short: "VC",
            color: "#111111",
        },
    ),
    (
        "openai.com",
        BrandMeta {
            name: "OpenAI",
            short: "OA",
            color: "#10a37f",
        },
    ),
    (
        "gitlab.com",
        BrandMeta {
            name: "GitLab",
            short: "GL",
            color: "#fc6d26",
        },
    ),
];

pub fn is_mailbox_domain(domain: &str) -> bool {
    let d = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    MAILBOX_DOMAINS.iter().any(|&m| m == d)
}

fn is_valid_dns_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

const KNOWN_CC_SLDS: &[&str] = &[
    "ac", "ad", "co", "com", "ed", "edu", "firm", "gen", "go", "gov", "gr", "id", "ind", "info",
    "lg", "ltd", "me", "mil", "ne", "net", "nom", "or", "org", "plc", "presse", "res", "sch", "tm",
    "web",
];

fn is_three_label_public_suffix(labels: &[&str]) -> bool {
    if labels.len() < 3 {
        return false;
    }
    let tail = &labels[labels.len() - 3..];
    // 典型 3 段公共后缀：澳大利亚州级教育/政府域（*.edu.au / *.gov.au）与美国学区（*.k12.*.us）
    (tail[2] == "au"
        && matches!(tail[1], "edu" | "gov")
        && matches!(
            tail[0],
            "act" | "nsw" | "nt" | "qld" | "sa" | "tas" | "vic" | "wa"
        ))
        || (tail[2] == "us" && tail[0] == "k12" && tail[1].len() == 2)
}

pub fn domain_of(email: &str) -> Option<String> {
    let (_, raw_host) = email.trim().rsplit_once('@')?;
    let host = raw_host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 253
        || !host.contains('.')
        || host.parse::<std::net::IpAddr>().is_ok()
    {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || !labels.iter().all(|l| is_valid_dns_label(l)) {
        return None;
    }
    let tld = labels[labels.len() - 1];
    if tld.len() < 2 || tld.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let tail2 = &labels[labels.len() - 2..];
    let is_cc_two_part_suffix = tail2[1].len() == 2 && KNOWN_CC_SLDS.contains(&tail2[0]);
    if is_three_label_public_suffix(&labels) {
        if labels.len() == 3 {
            return None;
        }
        return Some(labels[labels.len() - 4..].join("."));
    }
    if is_cc_two_part_suffix {
        if labels.len() == 2 {
            return None;
        }
        return Some(labels[labels.len() - 3..].join("."));
    }
    Some(tail2.join("."))
}

pub fn lookup_builtin_brand(email: &str) -> Option<&'static BrandMeta> {
    let domain = domain_of(email)?;
    if is_mailbox_domain(&domain) {
        return None;
    }
    KNOWN_BRANDS
        .iter()
        .find(|(d, _)| *d == domain)
        .map(|(_, meta)| meta)
}

/// SHA-256 hex digest of the trimmed, lowercased email (supported by Gravatar v3).
pub fn gravatar_hash(email: &str) -> String {
    let normalized = email.trim().to_ascii_lowercase();
    let digest = Sha256::digest(normalized.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn gravatar_url(email: &str, size: u32) -> String {
    let hash = gravatar_hash(email);
    format!("https://gravatar.com/avatar/{hash}?s={size}&d=404")
}

pub fn bimi_dns_name(domain: &str) -> String {
    format!("default._bimi.{}", domain.trim().trim_end_matches('.'))
}

pub fn favicon_candidates(domain: &str) -> Vec<String> {
    let d = domain.trim().trim_end_matches('.');
    vec![
        format!("https://{d}/apple-touch-icon.png"),
        format!("https://{d}/favicon.ico"),
    ]
}

/// 发件人头像来源。原生阅读器、列表、独立窗与 HTML 卡片共用这一套分层，
/// 只有后两个来源受 `use_gravatar` / `sender_logos` 开关控制。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvatarSource {
    /// 本地联系人照片（不联网，应用内暂未存储照片，保留该层）。
    ContactPhoto,
    /// 随应用打包的内置品牌占位（不联网）。
    BuiltinBrand,
    /// 远程公司徽标（按域名抓取的站点图标）。
    SenderLogo,
    /// Gravatar 缓存（按邮箱哈希抓取）。
    Gravatar,
}

impl AvatarSource {
    /// 来源标识，用于缓存键与后台队列去重。
    pub fn key_prefix(self) -> &'static str {
        match self {
            AvatarSource::ContactPhoto => "contact",
            AvatarSource::BuiltinBrand => "brand",
            AvatarSource::SenderLogo => "logo",
            AvatarSource::Gravatar => "gravatar",
        }
    }

    /// 是否为需要联网的远程来源。
    pub fn is_remote(self) -> bool {
        matches!(self, AvatarSource::SenderLogo | AvatarSource::Gravatar)
    }
}

/// 两个远程头像来源的开关（对应偏好 `use_gravatar`、`sender_logos`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AvatarSourcePrefs {
    pub use_gravatar: bool,
    pub sender_logos: bool,
}

impl AvatarSourcePrefs {
    pub fn new(use_gravatar: bool, sender_logos: bool) -> Self {
        Self {
            use_gravatar,
            sender_logos,
        }
    }

    /// 该来源是否允许使用：内置占位与本地联系人照片不受开关影响。
    pub fn allows(self, source: AvatarSource) -> bool {
        match source {
            AvatarSource::ContactPhoto | AvatarSource::BuiltinBrand => true,
            AvatarSource::SenderLogo => self.sender_logos,
            AvatarSource::Gravatar => self.use_gravatar,
        }
    }
}

/// 来源与「地址或域」组成的缓存 / 队列键；非远程来源没有键。
///
/// 键里带来源前缀，避免把公司徽标缓存当成 Gravatar 命中（反之亦然）。
pub fn avatar_cache_key(source: AvatarSource, email: &str) -> Option<String> {
    match source {
        AvatarSource::SenderLogo => {
            let domain = domain_of(email)?;
            if is_mailbox_domain(&domain) {
                return None;
            }
            Some(format!("{}-{}", source.key_prefix(), domain))
        }
        AvatarSource::Gravatar => {
            let trimmed = email.trim();
            if !trimmed.contains('@') {
                return None;
            }
            Some(format!(
                "{}-{}",
                source.key_prefix(),
                gravatar_hash(trimmed)
            ))
        }
        AvatarSource::ContactPhoto | AvatarSource::BuiltinBrand => None,
    }
}

/// 按开关得出要依次尝试的来源层级（首字母兜底由界面自行处理）。
///
/// 顺序：本地联系人照片 → 内置品牌占位 → 公司徽标 → Gravatar；内置占位排在远程来源
/// 之前，已知品牌不再发起网络请求。
pub fn avatar_source_ladder(prefs: AvatarSourcePrefs, email: &str) -> Vec<AvatarSource> {
    let has_email = email.trim().contains('@');
    let mut ladder = vec![AvatarSource::ContactPhoto];
    if has_email {
        ladder.push(AvatarSource::BuiltinBrand);
    }
    for source in [AvatarSource::SenderLogo, AvatarSource::Gravatar] {
        if prefs.allows(source) && avatar_cache_key(source, email).is_some() {
            ladder.push(source);
        }
    }
    ladder
}

/// 该来源的磁盘缓存文件（只有远程来源落盘；旧的无来源文件名不再命中，
/// 由来源重新建立缓存键后抓取）。
pub fn cached_source_path(cache_dir: &Path, email: &str, source: AvatarSource) -> Option<PathBuf> {
    let key = avatar_cache_key(source, email)?;
    let (dir, name) = match source {
        AvatarSource::SenderLogo => ("logos", format!("{key}.img")),
        AvatarSource::Gravatar => ("avatars", format!("{key}.img")),
        AvatarSource::ContactPhoto | AvatarSource::BuiltinBrand => return None,
    };
    let path = cache_dir.join(dir).join(name);
    path.is_file().then_some(path)
}

/// 栅格图片字节按魔数给出 MIME 类型；只认已知格式，避免把任意响应体当图片解码。
pub fn raster_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"BM") {
        Some("image/bmp")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

fn supported_raster(bytes: &[u8]) -> bool {
    raster_mime(bytes).is_some()
}

/// 把缓存里的栅格图片转成 data URI，供 HTML 会话卡片复用同一份头像缓存。
pub fn raster_data_uri(bytes: &[u8]) -> Option<String> {
    use base64::Engine as _;
    let mime = raster_mime(bytes)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{mime};base64,{encoded}"))
}

const MAX_AVATAR_BYTES: usize = 512 * 1024;
const MISS_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_SAFE_REDIRECTS: usize = 3;

/// 判断 `.miss` 缓存标记是否在 TTL 内有效；超期则尝试清理并返回 `false` 以便重新抓取。
fn is_fresh_miss(miss_path: &Path, ttl: Duration) -> bool {
    let Ok(meta) = std::fs::metadata(miss_path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(modified) = meta.modified() else {
        return false;
    };
    match modified.elapsed() {
        Ok(elapsed) if elapsed < ttl => true,
        Ok(_) => {
            let _ = std::fs::remove_file(miss_path);
            false
        }
        // 系统时钟回拨等异常下保守视为未过期，避免反复请求。
        Err(_) => true,
    }
}

/// 校验重定向目标：解析相对路径并强制仅允许 `https://`（且随后会再次经过 `public_agent_builder` SSRF 校验）。
fn resolve_safe_https_redirect(current_url: &str, location: &str) -> Option<String> {
    let base = url::Url::parse(current_url).ok()?;
    let next = base.join(location.trim()).ok()?;
    if next.scheme() != "https" {
        return None;
    }
    Some(next.into())
}

fn get_with_safe_https_redirects(
    start_url: &str,
    label: &str,
) -> Result<Option<ureq::Response>, String> {
    let mut current = start_url.to_string();
    for _hop in 0..=MAX_SAFE_REDIRECTS {
        let (builder, _) = crate::proxy::public_agent_builder(&current)?;
        let agent = builder.redirects(0).timeout(Duration::from_secs(5)).build();
        match agent.get(&current).call() {
            Ok(resp) => {
                let status = resp.status();
                if status == 200 {
                    return Ok(Some(resp));
                }
                if matches!(status, 301 | 302 | 303 | 307 | 308) {
                    let Some(loc) = resp.header("location") else {
                        return Ok(None);
                    };
                    let Some(next) = resolve_safe_https_redirect(&current, loc) else {
                        return Ok(None);
                    };
                    current = next;
                    continue;
                }
                return Ok(None);
            }
            Err(ureq::Error::Status(301 | 302 | 303 | 307 | 308, resp)) => {
                let Some(loc) = resp.header("location") else {
                    return Ok(None);
                };
                let Some(next) = resolve_safe_https_redirect(&current, loc) else {
                    return Ok(None);
                };
                current = next;
            }
            Err(ureq::Error::Status(_, _)) => return Ok(None),
            Err(e) => return Err(format!("{label}请求失败: {e}")),
        }
    }
    Ok(None)
}

fn read_bounded_avatar(
    reader: impl std::io::Read,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > max_bytes {
        return Err(format!("{label}响应体积超过 {} KiB 上限", max_bytes / 1024));
    }
    Ok(bytes)
}

/// 抓取发件人域名的公司徽标并缓存（`sender_logos` 打开时才调用）。
///
/// 依次尝试站点图标候选地址；全部失败时写 `.miss` 标记，本会话内不再重复请求由调用方
/// 的后台队列去重负责。
pub fn fetch_and_cache_logo(cache_dir: &Path, email: &str) -> Result<Option<PathBuf>, String> {
    let key = match avatar_cache_key(AvatarSource::SenderLogo, email) {
        Some(key) => key,
        None => return Ok(None),
    };
    let logos_dir = cache_dir.join("logos");
    std::fs::create_dir_all(&logos_dir).map_err(|e| e.to_string())?;
    let dest = logos_dir.join(format!("{key}.img"));
    let miss = logos_dir.join(format!("{key}.miss"));
    if dest.is_file() {
        return Ok(Some(dest));
    }
    if is_fresh_miss(&miss, MISS_TTL) {
        return Ok(None);
    }
    let domain = match domain_of(email) {
        Some(domain) => domain,
        None => return Ok(None),
    };
    for url in favicon_candidates(&domain) {
        match get_with_safe_https_redirects(&url, "公司徽标")? {
            Some(resp) => {
                let bytes = read_bounded_avatar(resp.into_reader(), MAX_AVATAR_BYTES, "公司徽标")?;
                if supported_raster(&bytes) {
                    std::fs::write(&dest, &bytes).map_err(|e| e.to_string())?;
                    return Ok(Some(dest));
                }
            }
            None => continue,
        }
    }
    let _ = std::fs::write(&miss, b"");
    Ok(None)
}

/// Fetch Gravatar image bytes (when `use_gravatar` is enabled) and cache to disk.
pub fn fetch_and_cache_gravatar(
    cache_dir: &Path,
    email: &str,
    size: u32,
) -> Result<Option<PathBuf>, String> {
    let avatars_dir = cache_dir.join("avatars");
    std::fs::create_dir_all(&avatars_dir).map_err(|e| e.to_string())?;
    let key = avatar_cache_key(AvatarSource::Gravatar, email)
        .ok_or_else(|| "Gravatar 需要有效邮箱地址".to_string())?;
    let dest = avatars_dir.join(format!("{key}.img"));
    let miss = avatars_dir.join(format!("{key}.miss"));
    if dest.is_file() {
        return Ok(Some(dest));
    }
    if is_fresh_miss(&miss, MISS_TTL) {
        return Ok(None);
    }
    let url = gravatar_url(email, size);
    match get_with_safe_https_redirects(&url, "Gravatar")? {
        Some(resp) => {
            let bytes = read_bounded_avatar(resp.into_reader(), MAX_AVATAR_BYTES, "Gravatar")?;
            if supported_raster(&bytes) {
                std::fs::write(&dest, &bytes).map_err(|e| e.to_string())?;
                return Ok(Some(dest));
            }
            let _ = std::fs::write(&miss, b"");
            Ok(None)
        }
        None => {
            let _ = std::fs::write(&miss, b"");
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_brand_and_skips_mailbox_domains() {
        assert!(is_mailbox_domain("gmail.com"));
        assert!(!is_mailbox_domain("github.com"));
        assert!(lookup_builtin_brand("alice@gmail.com").is_none());
        let gh = lookup_builtin_brand("notifications@mail.github.com").unwrap();
        assert_eq!(gh.name, "GitHub");
        assert_eq!(gh.short, "GH");
    }

    #[test]
    fn builds_gravatar_and_bimi_names() {
        assert_eq!(bimi_dns_name("example.com"), "default._bimi.example.com");
        let url = gravatar_url("Alice@Example.com ", 96);
        assert!(url.starts_with("https://gravatar.com/avatar/"));
        assert!(url.ends_with("?s=96&d=404"));
    }

    #[test]
    fn raster_data_uri_only_accepts_images() {
        let uri = raster_data_uri(b"\x89PNG\r\n\x1a\nrest").unwrap();
        assert!(uri.starts_with("data:image/png;base64,"));
        // 非图片响应体（例如代理返回的 HTML）不能进 HTML 卡片。
        assert!(raster_data_uri(b"<html></html>").is_none());
    }

    #[test]
    fn ladder_skips_disabled_remote_sources() {
        // 两个开关都关闭：只剩本地层面，不应产出任何远程来源。
        let ladder = avatar_source_ladder(AvatarSourcePrefs::new(false, false), "ceo@acme.com");
        assert!(ladder.contains(&AvatarSource::ContactPhoto));
        assert!(ladder.contains(&AvatarSource::BuiltinBrand));
        assert!(!ladder.contains(&AvatarSource::SenderLogo));
        assert!(!ladder.contains(&AvatarSource::Gravatar));
    }

    #[test]
    fn ladder_offsets_each_switch_independently() {
        // 只开 Gravatar。
        let gravatar_only =
            avatar_source_ladder(AvatarSourcePrefs::new(true, false), "ceo@acme.com");
        assert!(gravatar_only.contains(&AvatarSource::Gravatar));
        assert!(!gravatar_only.contains(&AvatarSource::SenderLogo));
        // 只开公司徽标。
        let logo_only = avatar_source_ladder(AvatarSourcePrefs::new(false, true), "ceo@acme.com");
        assert!(logo_only.contains(&AvatarSource::SenderLogo));
        assert!(!logo_only.contains(&AvatarSource::Gravatar));
        // 都打开：顺序仍是内置占位 → 公司徽标 → Gravatar。
        let both = avatar_source_ladder(AvatarSourcePrefs::new(true, true), "ceo@acme.com");
        assert_eq!(
            both,
            vec![
                AvatarSource::ContactPhoto,
                AvatarSource::BuiltinBrand,
                AvatarSource::SenderLogo,
                AvatarSource::Gravatar
            ]
        );
        // 内置占位与联系人照片不受开关影响。
        for prefs in [
            AvatarSourcePrefs::new(false, false),
            AvatarSourcePrefs::new(true, true),
        ] {
            assert!(prefs.allows(AvatarSource::ContactPhoto));
            assert!(prefs.allows(AvatarSource::BuiltinBrand));
        }
    }

    #[test]
    fn ladder_skips_logo_for_mailbox_domains_and_invalid_addresses() {
        let prefs = AvatarSourcePrefs::new(true, true);
        let ladder = avatar_source_ladder(prefs, "alice@gmail.com");
        assert!(!ladder.contains(&AvatarSource::SenderLogo));
        assert!(ladder.contains(&AvatarSource::Gravatar));
        // 没有域名的地址既不能排公司徽标，也没有 Gravatar 键。
        let no_domain = avatar_source_ladder(prefs, "not-an-address");
        assert!(!no_domain.contains(&AvatarSource::SenderLogo));
        assert!(!no_domain.contains(&AvatarSource::Gravatar));
        assert!(!no_domain.contains(&AvatarSource::BuiltinBrand));
    }

    #[test]
    fn cache_keys_carry_source_tag() {
        let logo = avatar_cache_key(AvatarSource::SenderLogo, "ceo@mail.acme.com").unwrap();
        let gravatar = avatar_cache_key(AvatarSource::Gravatar, "ceo@mail.acme.com").unwrap();
        assert!(logo.starts_with("logo-"));
        assert!(logo.ends_with("acme.com"));
        assert!(gravatar.starts_with("gravatar-"));
        assert!(gravatar.ends_with(&gravatar_hash("ceo@mail.acme.com")));
        assert_ne!(logo, gravatar);
        // 非远程来源不落盘、不进队列。
        assert!(avatar_cache_key(AvatarSource::ContactPhoto, "ceo@acme.com").is_none());
        assert!(avatar_cache_key(AvatarSource::BuiltinBrand, "ceo@acme.com").is_none());
    }

    #[test]
    fn cached_paths_are_per_source() {
        let dir = std::env::temp_dir().join(format!("hylki-avatar-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let email = "ceo@mail.acme.com";
        // 没有任何缓存时两个来源都不命中。
        assert!(cached_source_path(&dir, email, AvatarSource::SenderLogo).is_none());
        assert!(cached_source_path(&dir, email, AvatarSource::Gravatar).is_none());

        let logo_dir = dir.join("logos");
        std::fs::create_dir_all(&logo_dir).unwrap();
        std::fs::write(logo_dir.join("logo-acme.com.img"), b"png").unwrap();
        let logo_path = cached_source_path(&dir, email, AvatarSource::SenderLogo).unwrap();
        assert!(logo_path.starts_with(&logo_dir));
        // 只有徽标缓存，不能当成 Gravatar 命中。
        assert!(cached_source_path(&dir, email, AvatarSource::Gravatar).is_none());

        let avatar_dir = dir.join("avatars");
        std::fs::create_dir_all(&avatar_dir).unwrap();
        std::fs::write(
            avatar_dir.join(format!("gravatar-{}.img", gravatar_hash(email))),
            b"png",
        )
        .unwrap();
        let gravatar_path = cached_source_path(&dir, email, AvatarSource::Gravatar).unwrap();
        assert!(gravatar_path.starts_with(&avatar_dir));
        assert_ne!(logo_path, gravatar_path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn domain_of_validates_dns_labels_and_rejects_traversal() {
        assert_eq!(
            domain_of("user@mail.github.com").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            domain_of("user@news.bbc.co.uk").as_deref(),
            Some("bbc.co.uk")
        );
        assert_eq!(domain_of("github.com"), None);
        assert_eq!(domain_of("user@evil.com/../../etc"), None);
        assert_eq!(domain_of("user@evil.com\\..\\x"), None);
        assert_eq!(domain_of("user@a..b.com"), None);
        assert_eq!(domain_of("user@-bad.com"), None);
        assert_eq!(domain_of("user@bad-.com"), None);
        assert_eq!(domain_of("user@127.0.0.1"), None);
        assert_eq!(domain_of("user@host name.com"), None);
        // 2/3 段后缀隐私保护：非公共 SLD 的 2~3 字母 ccTLD 主域不带入子域；公共后缀本身返回 None。
        assert_eq!(domain_of("user@internal.sap.de").as_deref(), Some("sap.de"));
        assert_eq!(
            domain_of("user@mail.school.vic.edu.au").as_deref(),
            Some("school.vic.edu.au")
        );
        assert_eq!(domain_of("user@co.uk"), None);
        assert_eq!(domain_of("user@vic.edu.au"), None);
    }

    #[test]
    fn bounded_avatar_reader_rejects_oversized_payload_without_truncating() {
        let exact = vec![0x42u8; MAX_AVATAR_BYTES];
        let got = read_bounded_avatar(exact.as_slice(), MAX_AVATAR_BYTES, "测试头像").unwrap();
        assert_eq!(got.len(), MAX_AVATAR_BYTES);

        let oversized = vec![0x42u8; MAX_AVATAR_BYTES + 1];
        let err =
            read_bounded_avatar(oversized.as_slice(), MAX_AVATAR_BYTES, "测试头像").unwrap_err();
        assert!(err.contains("512 KiB"), "{err}");
    }

    #[test]
    fn miss_marker_expires_after_ttl_and_redirects_require_https() {
        let dir =
            std::env::temp_dir().join(format!("kitemail-avatar-miss-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let miss = dir.join("demo.miss");
        std::fs::write(&miss, b"").unwrap();

        // 刚写入的 .miss 在 7 天 TTL 内有效。
        assert!(is_fresh_miss(&miss, MISS_TTL));
        assert!(miss.is_file());

        // 若 TTL 已过（用 0 秒 TTL 模拟超期），应返回 false 并清理旧 .miss。
        assert!(!is_fresh_miss(&miss, Duration::ZERO));
        assert!(!miss.exists());

        // 允许相对路径与 HTTPS 重定向，拒绝降级 HTTP。
        assert_eq!(
            resolve_safe_https_redirect("https://example.com/favicon.ico", "/assets/logo.png")
                .as_deref(),
            Some("https://example.com/assets/logo.png")
        );
        assert_eq!(
            resolve_safe_https_redirect(
                "https://example.com/favicon.ico",
                "https://cdn.example.com/logo.png"
            )
            .as_deref(),
            Some("https://cdn.example.com/logo.png")
        );
        assert_eq!(
            resolve_safe_https_redirect(
                "https://example.com/favicon.ico",
                "http://cdn.example.com/logo.png"
            ),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
