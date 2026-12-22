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
    /// 本地联系人照片（不联网，存储于 <data_dir>/avatars/contacts/）。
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
/// 本地联系人自定义照片最大文件体积（2 MiB）。
pub const MAX_CONTACT_PHOTO_BYTES: usize = 2 * 1024 * 1024;
/// 本地联系人自定义照片最大宽高像素（4096×4096）。
pub const MAX_CONTACT_PHOTO_DIMENSION: u32 = 4096;
const MISS_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_SAFE_REDIRECTS: usize = 3;

static CONTACT_PHOTO_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 计算规范化邮箱（去空白转小写，须含 `@` 且局部名与域名非空）的 SHA-256 64 位小写 hex 哈希。
pub fn contact_photo_hash(email: &str) -> Option<String> {
    let normalized = email.trim().to_ascii_lowercase();
    let (local, domain) = normalized.split_once('@')?;
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return None;
    }
    let digest = Sha256::digest(normalized.as_bytes());
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// 返回本地联系人自定义照片的目标落盘路径：`<data_dir>/avatars/contacts/<sha256>.img`。
pub fn contact_photo_target_path(data_dir: &Path, email: &str) -> Option<PathBuf> {
    let hash = contact_photo_hash(email)?;
    Some(
        data_dir
            .join("avatars")
            .join("contacts")
            .join(format!("{hash}.img")),
    )
}

/// 若本地联系人自定义照片文件真实存在，返回其路径。
pub fn contact_photo_path(data_dir: &Path, email: &str) -> Option<PathBuf> {
    let path = contact_photo_target_path(data_dir, email)?;
    path.is_file().then_some(path)
}

fn parse_png_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
        return Err("PNG 图片缺少有效的 IHDR 文件头".to_string());
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((w, h))
}

fn parse_gif_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 10 {
        return Err("GIF 图片文件头不完整".to_string());
    }
    let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    Ok((w, h))
}

fn parse_bmp_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 22 {
        return Err("BMP 图片文件头不完整".to_string());
    }
    let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    if dib_size == 12 {
        let w = u16::from_le_bytes([bytes[18], bytes[19]]) as u32;
        let h = u16::from_le_bytes([bytes[20], bytes[21]]) as u32;
        return Ok((w, h));
    }
    if dib_size >= 40 && bytes.len() >= 26 {
        let raw_w = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]);
        let raw_h = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]);
        if raw_w <= 0 {
            return Err("BMP 图片宽度无效".to_string());
        }
        return Ok((raw_w as u32, raw_h.unsigned_abs()));
    }
    Err("BMP 图片 DIB 头无效或不完整".to_string())
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    let mut i = 2usize;
    while i < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if i + 2 > bytes.len() {
            return Err("JPEG 图片分段头不完整".to_string());
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            return Err("JPEG 图片分段长度无效".to_string());
        }
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            if seg_len < 7 {
                return Err("JPEG 帧头长度不足".to_string());
            }
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return Ok((w, h));
        }
        i += seg_len;
    }
    Err("JPEG 图片缺少有效的尺寸帧头".to_string())
}

fn parse_webp_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 20 {
        return Err("WebP 图片文件头不完整".to_string());
    }
    match &bytes[12..16] {
        b"VP8 " => {
            if bytes.len() < 30 || bytes[23..26] != [0x9D, 0x01, 0x2A] {
                return Err("WebP (VP8) 关键帧头无效".to_string());
            }
            let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32;
            Ok((w, h))
        }
        b"VP8L" => {
            if bytes.len() < 25 || bytes[20] != 0x2F {
                return Err("WebP (VP8L) 文件头无效".to_string());
            }
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Ok((w, h))
        }
        b"VP8X" => {
            if bytes.len() < 30 {
                return Err("WebP (VP8X) 文件头不完整".to_string());
            }
            let w = 1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
            let h = 1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
            Ok((w, h))
        }
        _ => Err("不支持的 WebP 子格式".to_string()),
    }
}

/// 校验本地联系人照片字节：非空、不超过 2 MiB、合法栅格魔数，且宽高在 `1..=4096` 范围内。
pub fn validate_contact_photo_bytes(bytes: &[u8]) -> Result<&'static str, String> {
    if bytes.is_empty() {
        return Err("照片文件为空".to_string());
    }
    if bytes.len() > MAX_CONTACT_PHOTO_BYTES {
        return Err(format!(
            "照片体积超过 {} MiB 上限",
            MAX_CONTACT_PHOTO_BYTES / (1024 * 1024)
        ));
    }
    let mime = raster_mime(bytes)
        .ok_or_else(|| "不支持的图片格式（仅支持 PNG / JPEG / GIF / BMP / WebP）".to_string())?;
    let (width, height) = match mime {
        "image/png" => parse_png_dimensions(bytes)?,
        "image/gif" => parse_gif_dimensions(bytes)?,
        "image/bmp" => parse_bmp_dimensions(bytes)?,
        "image/jpeg" => parse_jpeg_dimensions(bytes)?,
        "image/webp" => parse_webp_dimensions(bytes)?,
        _ => return Err("不支持的图片格式".to_string()),
    };
    if width == 0
        || height == 0
        || width > MAX_CONTACT_PHOTO_DIMENSION
        || height > MAX_CONTACT_PHOTO_DIMENSION
    {
        return Err(format!(
            "图片尺寸 {width}x{height} 超出 1..={MAX_CONTACT_PHOTO_DIMENSION} 像素限制"
        ));
    }
    Ok(mime)
}

/// 校验并原子保存联系人照片到 `<data_dir>/avatars/contacts/<sha256>.img`。
pub fn save_contact_photo(data_dir: &Path, email: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    validate_contact_photo_bytes(bytes)?;
    let target = contact_photo_target_path(data_dir, email)
        .ok_or_else(|| "联系人邮箱地址无效，无法保存照片".to_string())?;
    let parent = target
        .parent()
        .ok_or_else(|| "联系人照片目录路径无效".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| format!("创建联系人照片目录失败: {e}"))?;

    let seq = CONTACT_PHOTO_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_path = parent.join(format!(".tmp-{}-{seq}.img", std::process::id()));
    std::fs::write(&tmp_path, bytes).map_err(|e| format!("写入临时照片文件失败: {e}"))?;

    #[cfg(windows)]
    {
        const ERROR_SHARING_VIOLATION: u32 = 32;
        const ERROR_ACCESS_DENIED: u32 = 5;
        let mut last_err = None;
        for attempt in 0..8 {
            match std::fs::rename(&tmp_path, &target) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(err) => {
                    let raw = err.raw_os_error().unwrap_or_default() as u32;
                    if (raw == ERROR_SHARING_VIOLATION || raw == ERROR_ACCESS_DENIED) && attempt < 7
                    {
                        last_err = Some(err);
                        std::thread::sleep(Duration::from_millis(10 * (attempt as u64 + 1)));
                        continue;
                    }
                    last_err = Some(err);
                    break;
                }
            }
        }
        if let Some(err) = last_err {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("保存联系人照片失败: {err}"));
        }
    }

    #[cfg(not(windows))]
    if let Err(err) = std::fs::rename(&tmp_path, &target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("保存联系人照片失败: {err}"));
    }

    Ok(target)
}

/// 限量读取本地图片文件并校验保存为联系人照片（防止超大文件 OOM）。
pub fn save_contact_photo_from_file(
    data_dir: &Path,
    email: &str,
    src_path: &Path,
) -> Result<PathBuf, String> {
    use std::io::Read;
    let file = std::fs::File::open(src_path).map_err(|e| format!("无法打开图片文件: {e}"))?;
    let mut bytes = Vec::new();
    file.take((MAX_CONTACT_PHOTO_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取图片文件失败: {e}"))?;
    if bytes.len() > MAX_CONTACT_PHOTO_BYTES {
        return Err(format!(
            "照片体积超过 {} MiB 上限",
            MAX_CONTACT_PHOTO_BYTES / (1024 * 1024)
        ));
    }
    save_contact_photo(data_dir, email, &bytes)
}

/// 幂等删除本地联系人自定义照片，返回删除前文件是否真实存在。
pub fn delete_contact_photo(data_dir: &Path, email: &str) -> Result<bool, String> {
    let Some(target) = contact_photo_target_path(data_dir, email) else {
        return Ok(false);
    };
    match std::fs::remove_file(&target) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("删除联系人照片失败: {e}")),
    }
}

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

    fn make_png_header(w: u32, h: u32) -> Vec<u8> {
        let mut bytes = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&w.to_be_bytes());
        bytes.extend_from_slice(&h.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes
    }

    fn make_gif_header(w: u16, h: u16) -> Vec<u8> {
        let mut bytes = Vec::from(&b"GIF89a"[..]);
        bytes.extend_from_slice(&w.to_le_bytes());
        bytes.extend_from_slice(&h.to_le_bytes());
        bytes
    }

    fn make_bmp_header(w: i32, h: i32) -> Vec<u8> {
        let mut bytes = vec![0u8; 26];
        bytes[0..2].copy_from_slice(b"BM");
        bytes[14..18].copy_from_slice(&40u32.to_le_bytes());
        bytes[18..22].copy_from_slice(&w.to_le_bytes());
        bytes[22..26].copy_from_slice(&h.to_le_bytes());
        bytes
    }

    fn make_jpeg_header(w: u16, h: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0];
        bytes.extend_from_slice(&11u16.to_be_bytes());
        bytes.push(8);
        bytes.extend_from_slice(&h.to_be_bytes());
        bytes.extend_from_slice(&w.to_be_bytes());
        bytes.extend_from_slice(&[3, 1, 0x11, 0]);
        bytes
    }

    fn make_webp_vp8_header(w: u16, h: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 30];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"VP8 ");
        bytes[23..26].copy_from_slice(&[0x9D, 0x01, 0x2A]);
        bytes[26..28].copy_from_slice(&w.to_le_bytes());
        bytes[28..30].copy_from_slice(&h.to_le_bytes());
        bytes
    }

    fn make_webp_vp8l_header(w: u32, h: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 25];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"VP8L");
        bytes[20] = 0x2F;
        let bits = (w - 1) | ((h - 1) << 14);
        bytes[21..25].copy_from_slice(&bits.to_le_bytes());
        bytes
    }

    fn make_webp_vp8x_header(w: u32, h: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 30];
        bytes[0..4].copy_from_slice(b"RIFF");
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"VP8X");
        let wm1 = w - 1;
        let hm1 = h - 1;
        bytes[24] = (wm1 & 0xFF) as u8;
        bytes[25] = ((wm1 >> 8) & 0xFF) as u8;
        bytes[26] = ((wm1 >> 16) & 0xFF) as u8;
        bytes[27] = (hm1 & 0xFF) as u8;
        bytes[28] = ((hm1 >> 8) & 0xFF) as u8;
        bytes[29] = ((hm1 >> 16) & 0xFF) as u8;
        bytes
    }

    #[test]
    fn contact_photo_hash_normalizes_and_rejects_invalid_emails() {
        let h1 = contact_photo_hash("Alice@Example.COM").unwrap();
        let h2 = contact_photo_hash("  alice@example.com  ").unwrap();
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);
        assert!(h1
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

        assert!(contact_photo_hash("").is_none());
        assert!(contact_photo_hash("   ").is_none());
        assert!(contact_photo_hash("no-at-sign").is_none());
        assert!(contact_photo_hash("@example.com").is_none());
        assert!(contact_photo_hash("alice@").is_none());
        assert!(contact_photo_hash("a@b@c.com").is_none());
    }

    #[test]
    fn contact_photo_validation_accepts_valid_headers_and_rejects_oversized_or_invalid() {
        assert_eq!(
            validate_contact_photo_bytes(&make_png_header(256, 256)),
            Ok("image/png")
        );
        assert_eq!(
            validate_contact_photo_bytes(&make_gif_header(128, 128)),
            Ok("image/gif")
        );
        assert_eq!(
            validate_contact_photo_bytes(&make_bmp_header(64, -64)),
            Ok("image/bmp")
        );
        assert_eq!(
            validate_contact_photo_bytes(&make_jpeg_header(512, 384)),
            Ok("image/jpeg")
        );
        assert_eq!(
            validate_contact_photo_bytes(&make_webp_vp8_header(200, 200)),
            Ok("image/webp")
        );
        assert_eq!(
            validate_contact_photo_bytes(&make_webp_vp8l_header(320, 240)),
            Ok("image/webp")
        );
        assert_eq!(
            validate_contact_photo_bytes(&make_webp_vp8x_header(1024, 768)),
            Ok("image/webp")
        );

        // 超大尺寸（8000x8000 伪造 PNG IHDR）拦截。
        let huge_dim = make_png_header(8000, 8000);
        assert!(validate_contact_photo_bytes(&huge_dim).is_err());

        // 零尺寸拦截。
        assert!(validate_contact_photo_bytes(&make_png_header(0, 128)).is_err());

        // 超过 2 MiB 拦截。
        let mut too_big = make_png_header(128, 128);
        too_big.resize(MAX_CONTACT_PHOTO_BYTES + 1, 0);
        assert!(validate_contact_photo_bytes(&too_big).is_err());

        // 空数据与非法魔数拦截。
        assert!(validate_contact_photo_bytes(&[]).is_err());
        assert!(validate_contact_photo_bytes(b"<html>not an image</html>").is_err());
    }

    #[test]
    fn contact_photo_save_read_delete_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "kitemail-contact-photo-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let email = "Alice@Example.com";

        assert!(contact_photo_path(&dir, email).is_none());
        assert!(!delete_contact_photo(&dir, email).unwrap());

        let png1 = make_png_header(128, 128);
        let saved = save_contact_photo(&dir, email, &png1).unwrap();
        assert!(saved.is_file());
        assert_eq!(
            contact_photo_path(&dir, "  alice@example.com ").as_deref(),
            Some(saved.as_path())
        );

        // 通过文件导入并覆盖已有照片。
        let src_file = dir.join("upload.webp");
        let webp = make_webp_vp8l_header(256, 256);
        std::fs::write(&src_file, &webp).unwrap();
        let overwritten = save_contact_photo_from_file(&dir, email, &src_file).unwrap();
        assert_eq!(overwritten, saved);
        assert_eq!(std::fs::read(&saved).unwrap(), webp);

        // 超大源文件的限量读取拒绝写入且不覆盖原文件。
        let huge_src = dir.join("huge.png");
        let mut huge_bytes = make_png_header(64, 64);
        huge_bytes.resize(MAX_CONTACT_PHOTO_BYTES + 16, 0xAA);
        std::fs::write(&huge_src, &huge_bytes).unwrap();
        assert!(save_contact_photo_from_file(&dir, email, &huge_src).is_err());
        assert_eq!(std::fs::read(&saved).unwrap(), webp);

        // 幂等删除。
        assert!(delete_contact_photo(&dir, email).unwrap());
        assert!(contact_photo_path(&dir, email).is_none());
        assert!(!delete_contact_photo(&dir, email).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
