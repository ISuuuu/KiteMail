//! 发件人双字母圆形彩色头像。
//!
//! 规则（方案文档第二节第 2 条，对齐 Linux 版 `src/ui/initials.rs`）：
//! - 显示名首字符：中文取 1 字（如「张三」→「张」），英文取前两个单词
//!   首字母（`Marcus Chen` → `MC`，与 Linux 版 `initials_of` 一样取首词
//!   与末词的首字母）。
//! - 对邮箱地址做 FNV-1a 哈希，从 10 个柔和高饱和预设色中稳定取背景色，
//!   文字固定白色。
//! - 圆形尺寸支持 36x36（列表）与 34x34（阅读卡片）等。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use gpui_kit::{
    div, hsla, img, px, white, Div, FontWeight, Hsla, Image, ImageFormat, ObjectFit, ParentElement,
    SharedString, Styled, StyledImage,
};
use kitemail_mail_core::config::{self, AccountConfig};

/// 头像文字高度与圆盘尺寸的比例（双字母时，与 Linux 版 0.42 对齐）。
const AVATAR_TEXT_SCALE: f32 = 0.42;

/// FNV-1a（32 位）哈希。
fn fnv1a(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// 头像背景预设色：10 个柔和高饱和色（取自 libadwaita 头像渐变的深端，
/// 与 Linux 版同一套观感），文字固定白色。
const AVATAR_COLORS: [&str; 10] = [
    "#337fdc", "#0f9ac8", "#29ae74", "#6ab85b", "#d29d09", "#d68400", "#ed5b00", "#e62d42",
    "#e33b6a", "#9945b5",
];

/// 账号外观面板可选的 10 色强调色调色板（十六进制 + 中文名称，对齐 Linux 版）。
pub const ACCOUNT_ACCENT_COLORS: [(&str, &str); 10] = [
    ("#337fdc", "海洋蓝"),
    ("#0f9ac8", "青碧"),
    ("#29ae74", "翠绿"),
    ("#6ab85b", "草绿"),
    ("#d29d09", "琥珀"),
    ("#d68400", "暖橙"),
    ("#ed5b00", "橘红"),
    ("#e62d42", "绯红"),
    ("#e33b6a", "玫红"),
    ("#9945b5", "紫罗兰"),
];

/// 解析 `#rrggbb` 十六进制颜色为 [`Hsla`]。
pub fn parse_hex_color(hex: &str) -> Option<Hsla> {
    let trimmed = hex.trim();
    let body = trimmed.strip_prefix('#')?;
    if body.len() != 6 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(body, 16).ok()?;
    Some(rgb_to_hsla(value))
}

/// 返回账号最终强调色十六进制串：优先合法自定义色，否则按邮箱 FNV-1a 取默认色。
pub fn account_accent_hex(email: &str, custom_color: Option<&str>) -> String {
    if let Some(custom) = custom_color {
        let trimmed = custom.trim();
        if parse_hex_color(trimmed).is_some() {
            return trimmed.to_ascii_lowercase();
        }
    }
    AVATAR_COLORS[(fnv1a(email) % AVATAR_COLORS.len() as u32) as usize].to_string()
}

/// 返回账号最终强调色 [`Hsla`]。
pub fn account_accent_color(email: &str, custom_color: Option<&str>) -> Hsla {
    let hex = account_accent_hex(email, custom_color);
    parse_hex_color(&hex).unwrap_or_else(|| avatar_bg_color(email))
}

/// 对邮箱地址（无邮箱时用显示名）做 FNV-1a 哈希，稳定取背景色。
pub fn avatar_bg_color(key: &str) -> Hsla {
    let hex = AVATAR_COLORS[(fnv1a(key) % AVATAR_COLORS.len() as u32) as usize];
    let value = u32::from_str_radix(&hex[1..], 16).expect("avatar palette hex must be valid");
    rgb_to_hsla(value)
}

struct CachedAvatarEntry {
    checked_at: std::time::Instant,
    stamp: u64,
    image: Option<Arc<Image>>,
}

type AvatarImageCache = HashMap<PathBuf, CachedAvatarEntry>;

const AVATAR_STAT_TTL: std::time::Duration = std::time::Duration::from_secs(5);

fn avatar_image_cache() -> &'static Mutex<AvatarImageCache> {
    static CACHE: OnceLock<Mutex<AvatarImageCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone)]
struct CachedSenderAvatar {
    checked_at: Instant,
    image: Option<Arc<Image>>,
    data_uri: Option<String>,
}

const SENDER_AVATAR_POSITIVE_TTL: Duration = Duration::from_secs(600);
const SENDER_AVATAR_NEGATIVE_TTL: Duration = Duration::from_secs(10);
const SENDER_AVATAR_CACHE_MAX_ENTRIES: usize = 2048;
const AVATAR_FETCH_SEEN_MAX_ENTRIES: usize = 4096;

fn sender_avatar_cache() -> &'static Mutex<HashMap<(PathBuf, String), CachedSenderAvatar>> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, String), CachedSenderAvatar>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn contact_photo_cache() -> &'static Mutex<HashMap<(PathBuf, String), CachedSenderAvatar>> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, String), CachedSenderAvatar>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 清除指定邮箱本地联系人照片的内存缓存（上传或清除照片后调用以立即刷新界面）。
pub(crate) fn invalidate_contact_photo(email: &str) {
    let Some(hash) = kitemail_mail_core::avatar::contact_photo_hash(email) else {
        return;
    };
    if let Ok(mut cache) = contact_photo_cache().lock() {
        cache.retain(|(_, k), _| k != &hash);
    }
}

/// 按 `(data_dir, email_hash)` 缓存读取本地联系人自定义照片，供 [`avatar_badge_spec`] 与 [`avatar`] 复用。
fn lookup_contact_photo(data_dir: &Path, email: &str) -> Option<CachedSenderAvatar> {
    let hash = kitemail_mail_core::avatar::contact_photo_hash(email)?;
    let cache_key = (data_dir.to_path_buf(), hash);
    let now = Instant::now();
    if let Ok(cache) = contact_photo_cache().lock() {
        if let Some(entry) = cache.get(&cache_key) {
            if now.duration_since(entry.checked_at) < entry_ttl(entry) {
                return Some(entry.clone());
            }
        }
    }
    let (image, data_uri) = kitemail_mail_core::avatar::contact_photo_path(data_dir, email)
        .map(|path| decode_sender_avatar_from_path(&path))
        .unwrap_or((None, None));
    let entry = CachedSenderAvatar {
        checked_at: now,
        image,
        data_uri,
    };
    if let Ok(mut cache) = contact_photo_cache().lock() {
        if cache.len() >= SENDER_AVATAR_CACHE_MAX_ENTRIES {
            cache.retain(|_, v| now.duration_since(v.checked_at) < entry_ttl(v));
            if cache.len() >= SENDER_AVATAR_CACHE_MAX_ENTRIES {
                cache.clear();
            }
        }
        cache.insert(cache_key, entry.clone());
    }
    Some(entry)
}

/// 当前生效的两个远程头像来源开关：启动与偏好变更时由 `HylkiApp` 写入，
/// 渲染路径只读，避免每次重绘都读一遍偏好文件。
fn source_prefs_cell() -> &'static Mutex<Option<kitemail_mail_core::avatar::AvatarSourcePrefs>> {
    static CELL: OnceLock<Mutex<Option<kitemail_mail_core::avatar::AvatarSourcePrefs>>> =
        OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

/// 写入 `use_gravatar` / `sender_logos` 开关，并丢弃按旧策略得出的解析结果。
pub(crate) fn set_source_prefs(use_gravatar: bool, sender_logos: bool) {
    let prefs = kitemail_mail_core::avatar::AvatarSourcePrefs::new(use_gravatar, sender_logos);
    let changed = match source_prefs_cell().lock() {
        Ok(mut cell) => {
            let changed = *cell != Some(prefs);
            *cell = Some(prefs);
            changed
        }
        Err(_) => false,
    };
    if changed {
        // 「无图」结论与队列去重都按旧开关得出，切换后重新判定。
        if let Ok(mut cache) = sender_avatar_cache().lock() {
            cache.clear();
        }
        if let Ok(mut seen) = avatar_fetch_seen().lock() {
            seen.clear();
        }
    }
}

fn source_prefs() -> kitemail_mail_core::avatar::AvatarSourcePrefs {
    if let Ok(cell) = source_prefs_cell().lock() {
        if let Some(prefs) = *cell {
            return prefs;
        }
    }
    // 尚未写入（例如演示模式先渲染）：读一次磁盘偏好兜底并记住。
    let prefs = config::load_preferences_in(&config::data_dir()).unwrap_or_default();
    let resolved =
        kitemail_mail_core::avatar::AvatarSourcePrefs::new(prefs.use_gravatar, prefs.sender_logos);
    if let Ok(mut cell) = source_prefs_cell().lock() {
        *cell = Some(resolved);
    }
    resolved
}

/// 后台头像抓取队列的去重集合：键为「来源 + 地址或域」，同一目标只排一次，带容量上限。
fn avatar_fetch_seen() -> &'static Mutex<std::collections::HashSet<String>> {
    static SEEN: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

fn insert_fetch_seen_key(seen: &mut std::collections::HashSet<String>, key: String) -> bool {
    if seen.contains(&key) {
        return false;
    }
    if seen.len() >= AVATAR_FETCH_SEEN_MAX_ENTRIES {
        seen.clear();
    }
    seen.insert(key)
}

type LocalAvatarJob = (PathBuf, ImageFormat);

enum AvatarFetchJob {
    Remote {
        source: kitemail_mail_core::avatar::AvatarSource,
        email: String,
        allow_remote: bool,
    },
    Local(LocalAvatarJob),
}

type AvatarFetchSender = std::sync::mpsc::Sender<AvatarFetchJob>;

/// 后台抓取线程的发送端（首次排队时创建，线程常驻并按需串行抓取）。
fn avatar_fetch_sender() -> &'static Mutex<Option<AvatarFetchSender>> {
    static TX: OnceLock<Mutex<Option<AvatarFetchSender>>> = OnceLock::new();
    TX.get_or_init(|| Mutex::new(None))
}

fn wakeup_senders() -> &'static Mutex<Vec<futures::channel::mpsc::Sender<()>>> {
    static SENDERS: OnceLock<Mutex<Vec<futures::channel::mpsc::Sender<()>>>> = OnceLock::new();
    SENDERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 订阅头像后台加载/抓取完成信号（供 UI 窗口做防抖 `cx.notify()`）。
pub(crate) fn subscribe_avatar_updates() -> futures::channel::mpsc::Receiver<()> {
    let (tx, rx) = futures::channel::mpsc::channel(4);
    if let Ok(mut list) = wakeup_senders().lock() {
        list.retain(|s| !s.is_closed());
        list.push(tx);
    }
    rx
}

fn notify_avatar_loaded() {
    if let Ok(mut list) = wakeup_senders().lock() {
        list.retain(|tx| match tx.clone().try_send(()) {
            Ok(()) => true,
            Err(e) if e.is_full() => true,
            Err(_) => false,
        });
    }
}

/// 清理指定账号本地头像的缓存占位，便于导入新头像后立即重新加载。
pub(crate) fn invalidate_local_avatar_cache(data_dir: &Path, filename: &str) {
    if let Some(path) = config::avatar_path_in(data_dir, filename) {
        if let Ok(mut cache) = avatar_image_cache().lock() {
            cache.remove(&path);
        }
    }
}

fn should_skip_remote_fetch(data_dir: &Path) -> bool {
    let pref_enabled = config::load_preferences_in(data_dir)
        .map(|p| p.metered_save_data)
        .unwrap_or(false);
    if !pref_enabled {
        return false;
    }
    crate::network_cost::query_network_cost_class().is_metered()
}

fn decode_sender_avatar_from_path(path: &Path) -> (Option<Arc<Image>>, Option<String>) {
    let Ok(bytes) = std::fs::read(path) else {
        return (None, None);
    };
    let image = image_format_for_bytes(&bytes)
        .map(|format| Arc::new(Image::from_bytes(format, bytes.clone())));
    let data_uri = kitemail_mail_core::avatar::raster_data_uri(&bytes);
    (image, data_uri)
}

fn load_local_avatar_from_disk(path: &Path, format: ImageFormat, now: Instant) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        let mut changed = false;
        if let Ok(mut cache) = avatar_image_cache().lock() {
            changed = cache.get(path).is_some_and(|entry| entry.image.is_some());
            cache.insert(
                path.to_path_buf(),
                CachedAvatarEntry {
                    checked_at: now,
                    stamp: 0,
                    image: None,
                },
            );
        }
        return changed;
    };
    let modified_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let stamp = modified_nanos ^ meta.len().rotate_left(17);

    if let Ok(mut cache) = avatar_image_cache().lock() {
        if let Some(entry) = cache.get_mut(path) {
            if entry.stamp == stamp && entry.image.is_some() {
                entry.checked_at = now;
                return false;
            }
        }
    }

    let bytes = std::fs::read(path).ok();
    let image = bytes.map(|b| Arc::new(Image::from_bytes(format, b)));
    let loaded = image.is_some();
    if let Ok(mut cache) = avatar_image_cache().lock() {
        cache.insert(
            path.to_path_buf(),
            CachedAvatarEntry {
                checked_at: now,
                stamp,
                image,
            },
        );
    }
    loaded
}

fn spawn_avatar_fetch_worker() -> Option<AvatarFetchSender> {
    use kitemail_mail_core::avatar::AvatarSource;

    let (tx, rx) = std::sync::mpsc::channel::<AvatarFetchJob>();
    std::thread::Builder::new()
        .name("kitemail-avatar-fetch".to_string())
        .spawn(move || {
            let mut metered_cache: Option<(Instant, bool)> = None;
            while let Ok(job) = rx.recv() {
                match job {
                    AvatarFetchJob::Local((path, format)) => {
                        if load_local_avatar_from_disk(&path, format, Instant::now()) {
                            notify_avatar_loaded();
                        }
                    }
                    AvatarFetchJob::Remote {
                        source,
                        email,
                        allow_remote,
                    } => {
                        let data_dir = config::data_dir();
                        let Some(key) =
                            kitemail_mail_core::avatar::avatar_cache_key(source, &email)
                        else {
                            continue;
                        };
                        // 优先读取本地磁盘缓存（不联网），避免在 UI 线程同步读盘。
                        let mut disk_path = kitemail_mail_core::avatar::cached_source_path(
                            &data_dir, &email, source,
                        );
                        if disk_path.is_none() && allow_remote {
                            let now = Instant::now();
                            let skip_metered = match metered_cache {
                                Some((checked_at, skip))
                                    if now.duration_since(checked_at) < Duration::from_secs(3) =>
                                {
                                    skip
                                }
                                _ => {
                                    let skip = should_skip_remote_fetch(&data_dir);
                                    metered_cache = Some((now, skip));
                                    skip
                                }
                            };
                            if skip_metered {
                                // 计费网络省流生效：跳过远程抓图，并移除去重键以便切回非计费网络后重试。
                                if let Ok(mut seen) = avatar_fetch_seen().lock() {
                                    seen.remove(&key);
                                }
                                continue;
                            }
                            // 失败不重排：去重集合仍含该键，本轮会话不再重复请求。
                            disk_path = match source {
                                AvatarSource::SenderLogo => {
                                    kitemail_mail_core::avatar::fetch_and_cache_logo(
                                        &data_dir, &email,
                                    )
                                    .ok()
                                    .flatten()
                                }
                                AvatarSource::Gravatar => {
                                    kitemail_mail_core::avatar::fetch_and_cache_gravatar(
                                        &data_dir, &email, 160,
                                    )
                                    .ok()
                                    .flatten()
                                }
                                AvatarSource::ContactPhoto | AvatarSource::BuiltinBrand => None,
                            };
                        }
                        if let Some(path) = disk_path {
                            let (image, data_uri) = decode_sender_avatar_from_path(&path);
                            if image.is_some() || data_uri.is_some() {
                                // 更新内存缓存并覆盖/失效之前的负缓存占位。
                                store_sender_avatar(
                                    (data_dir, key),
                                    Instant::now(),
                                    image,
                                    data_uri,
                                );
                            }
                        }
                    }
                }
            }
        })
        .ok()?;
    Some(tx)
}

fn enqueue_avatar_job(job: AvatarFetchJob) {
    let Ok(mut slot) = avatar_fetch_sender().lock() else {
        return;
    };
    if slot.is_none() {
        *slot = spawn_avatar_fetch_worker();
    }
    if let Some(tx) = slot.as_ref() {
        let _ = tx.send(job);
    }
}

/// 把一次磁盘读取 / 远程头像抓取排进后台队列（调用前已由来源层级确认开关打开）。
fn enqueue_avatar_fetch(source: kitemail_mail_core::avatar::AvatarSource, email: &str) {
    let Some(key) = kitemail_mail_core::avatar::avatar_cache_key(source, email) else {
        return;
    };
    let allow_remote = match avatar_fetch_seen().lock() {
        Ok(mut seen) => insert_fetch_seen_key(&mut seen, key),
        Err(_) => return,
    };
    enqueue_avatar_job(AvatarFetchJob::Remote {
        source,
        email: email.trim().to_string(),
        allow_remote,
    });
}

fn entry_ttl(entry: &CachedSenderAvatar) -> Duration {
    if entry.image.is_some() || entry.data_uri.is_some() {
        SENDER_AVATAR_POSITIVE_TTL
    } else {
        SENDER_AVATAR_NEGATIVE_TTL
    }
}

fn store_sender_avatar(
    cache_key: (PathBuf, String),
    now: Instant,
    image: Option<Arc<Image>>,
    data_uri: Option<String>,
) {
    let has_media = image.is_some() || data_uri.is_some();
    if let Ok(mut cache) = sender_avatar_cache().lock() {
        if cache.len() >= SENDER_AVATAR_CACHE_MAX_ENTRIES {
            cache.retain(|_, v| now.duration_since(v.checked_at) < entry_ttl(v));
            if cache.len() >= SENDER_AVATAR_CACHE_MAX_ENTRIES {
                cache.clear();
            }
        }
        cache.insert(
            cache_key,
            CachedSenderAvatar {
                checked_at: now,
                image,
                data_uri,
            },
        );
    }
    if has_media {
        notify_avatar_loaded();
    }
}

/// 仅查询内存缓存；未命中时写入短 TTL 负缓存占位并入队后台加载/抓取，绝不在 UI 线程读盘。
fn lookup_sender_avatar_in_memory(
    data_dir: &Path,
    email: &str,
    source: kitemail_mail_core::avatar::AvatarSource,
    now: Instant,
) -> Option<CachedSenderAvatar> {
    let key = kitemail_mail_core::avatar::avatar_cache_key(source, email)?;
    let cache_key = (data_dir.to_path_buf(), key.clone());
    if let Ok(mut cache) = sender_avatar_cache().lock() {
        if let Some(entry) = cache.get_mut(&cache_key) {
            let fresh = now.duration_since(entry.checked_at) < entry_ttl(entry);
            if fresh {
                return Some(entry.clone());
            }
            // 负缓存到期但本轮已尝试过抓取（仍在去重集合内）时，刷新时间戳即可，不再重复入队。
            let is_negative = entry.image.is_none() && entry.data_uri.is_none();
            if is_negative
                && avatar_fetch_seen()
                    .lock()
                    .is_ok_and(|seen| seen.contains(&key))
            {
                entry.checked_at = now;
                return Some(entry.clone());
            }
        }
    }
    store_sender_avatar(cache_key, now, None, None);
    enqueue_avatar_fetch(source, email);
    None
}

/// 按「来源分层」解析发送者缓存头像：公司徽标与 Gravatar 各自受开关控制，
/// 关闭的来源既不读缓存也不排队抓取；UI 渲染仅查询内存缓存，未命中则异步加载/抓取。
fn cached_sender_avatar_image(email: &str) -> Option<Arc<Image>> {
    let data_dir = config::data_dir();
    let now = Instant::now();
    let ladder = kitemail_mail_core::avatar::avatar_source_ladder(source_prefs(), email);

    for source in ladder.into_iter().filter(|s| s.is_remote()) {
        if let Some(hit) = lookup_sender_avatar_in_memory(&data_dir, email, source, now) {
            if hit.image.is_some() {
                return hit.image;
            }
        }
    }
    None
}

/// 缓存图片按魔数取格式（缓存文件名统一为 `.img`，不能靠扩展名判断）。
fn image_format_for_bytes(bytes: &[u8]) -> Option<ImageFormat> {
    match kitemail_mail_core::avatar::raster_mime(bytes)? {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::Webp),
        "image/gif" => Some(ImageFormat::Gif),
        // GPUI 无 BMP 解码，交给占位兜底。
        _ => None,
    }
}

fn image_format_for_path(path: &Path) -> Option<ImageFormat> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    match ext.as_str() {
        "png" => Some(ImageFormat::Png),
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "webp" => Some(ImageFormat::Webp),
        "gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

/// 从本地 `avatars/` 目录安全加载用户自定义账号头像图片并做内存缓存；
/// 渲染路径仅读内存缓存，未命中或缓存过期时排入后台线程异步 `stat/read` 并通过唤醒信号重绘。
pub fn load_local_avatar_image(data_dir: &Path, filename: &str) -> Option<Arc<Image>> {
    let path = config::avatar_path_in(data_dir, filename)?;
    let format = image_format_for_path(&path)?;
    let now = std::time::Instant::now();

    let mut cached_image = None;
    let mut should_enqueue = true;
    if let Ok(mut cache) = avatar_image_cache().lock() {
        if let Some(entry) = cache.get_mut(&path) {
            cached_image = entry.image.as_ref().map(Arc::clone);
            if now.duration_since(entry.checked_at) < AVATAR_STAT_TTL {
                should_enqueue = false;
            } else {
                // 刷新检查时间戳防止每帧重复入队，同时保留旧图避免刷新期间闪烁。
                entry.checked_at = now;
            }
        } else {
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(
                path.clone(),
                CachedAvatarEntry {
                    checked_at: now,
                    stamp: 0,
                    image: None,
                },
            );
        }
    }
    if should_enqueue {
        enqueue_avatar_job(AvatarFetchJob::Local((path, format)));
    }
    cached_image
}

/// 简化 sRGB → HSL 转换（预设色不透明、无色相丢失场景）。
fn rgb_to_hsla(value: u32) -> Hsla {
    let r = ((value >> 16) & 0xff) as f32 / 255.0;
    let g = ((value >> 8) & 0xff) as f32 / 255.0;
    let b = (value & 0xff) as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if max == min {
        return hsla(0.0, 0.0, l, 1.0);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    hsla(h / 6.0, s, l, 1.0)
}

/// 单词首字母列表：跳过括号 / 尖括号内容（`Name <a@b.c>` 只算 Name），
/// 取每个含字母数字单词的首个字母或数字。
fn word_initials(text: &str) -> Vec<char> {
    let outside = {
        let mut out = String::new();
        let mut depth = 0usize;
        for c in text.chars() {
            match c {
                '(' | '<' | '[' => depth += 1,
                ')' | '>' | ']' => {
                    depth = depth.saturating_sub(1);
                }
                _ if depth > 0 => {}
                _ => out.push(c),
            }
        }
        if out.chars().any(|c| c.is_alphanumeric()) {
            out
        } else {
            text.to_string()
        }
    };
    outside
        .split_whitespace()
        .filter_map(|w| w.chars().find(|c| c.is_alphanumeric()))
        .collect()
}

/// 首字符为 CJK 表意文字（中文取 1 字规则）。
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x30000..=0x3134F)
}

/// 发件人显示名 → 头像首字符。
pub fn sender_initials(name: &str) -> String {
    let trimmed = name.trim();
    if let Some(first) = trimmed.chars().find(|c| c.is_alphanumeric()) {
        if is_cjk(first) {
            return first.to_string();
        }
    }
    let letters = word_initials(&trimmed.to_uppercase());
    let mut out = String::new();
    if let Some(&first) = letters.first() {
        out.push(first);
        // 避免中英文混排拼出 "M帐" 这类怪异组合：首字母为 ASCII 时，
        // 仅在后续词首同样为 ASCII 字母数字时取末词首字母。
        if first.is_ascii_alphanumeric() {
            if let Some(&last_ascii) = letters[1..]
                .iter()
                .rev()
                .find(|c| c.is_ascii_alphanumeric())
            {
                out.push(last_ascii);
            }
        } else if letters.len() > 1 {
            out.extend(letters.last());
        }
    }
    if out.is_empty() {
        "?".to_string()
    } else {
        out
    }
}

/// HTML 会话卡片的头像展示数据（与原生 [`avatar`] 共用同一套来源层级）。
pub(crate) struct AvatarBadgeSpec {
    /// 图片不可用时显示的占位文字（首字母或内置品牌短名）。
    pub text: String,
    /// 占位背景色（十六进制）。
    pub color: &'static str,
    /// 缓存命中的头像图片 data URI（原生阅读器与卡片用同一份缓存）。
    pub image_uri: Option<String>,
}

/// 按「来源分层」得出 HTML 卡片的头像：内置品牌占位 → 公司徽标缓存 → Gravatar 缓存，
/// 远程来源关闭时不读其缓存也不排队抓取，最后回退到首字母占位。
pub(crate) fn avatar_badge_spec(name: &str, email: &str) -> AvatarBadgeSpec {
    use kitemail_mail_core::avatar::AvatarSource;

    let trimmed_email = email.trim();
    let color_key = if trimmed_email.is_empty() {
        name
    } else {
        trimmed_email
    };
    let mut spec = AvatarBadgeSpec {
        text: sender_initials(name),
        color: AVATAR_COLORS[(fnv1a(color_key) % AVATAR_COLORS.len() as u32) as usize],
        image_uri: None,
    };
    if trimmed_email.is_empty() {
        return spec;
    }
    let data_dir = config::data_dir();
    let now = Instant::now();
    for source in kitemail_mail_core::avatar::avatar_source_ladder(source_prefs(), trimmed_email) {
        match source {
            AvatarSource::ContactPhoto => {
                if let Some(hit) = lookup_contact_photo(&data_dir, trimmed_email) {
                    if let Some(uri) = hit.data_uri {
                        spec.image_uri = Some(uri);
                        return spec;
                    }
                }
            }
            AvatarSource::BuiltinBrand => {
                if let Some(brand) = kitemail_mail_core::avatar::lookup_builtin_brand(trimmed_email)
                {
                    spec.text = brand.short.to_string();
                    spec.color = brand.color;
                    return spec;
                }
            }
            AvatarSource::SenderLogo | AvatarSource::Gravatar => {
                if let Some(hit) =
                    lookup_sender_avatar_in_memory(&data_dir, trimmed_email, source, now)
                {
                    if let Some(uri) = hit.data_uri {
                        spec.image_uri = Some(uri);
                        return spec;
                    }
                }
            }
        }
    }
    spec
}

fn render_avatar_image(image: Arc<Image>, size: f32) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .rounded_full()
        .overflow_hidden()
        .size(px(size))
        .child(
            img(image)
                .size_full()
                .rounded_full()
                .object_fit(ObjectFit::Cover),
        )
}

/// 圆形头像：`size` x `size`（如 36.0 列表 / 34.0 阅读卡片）。
///
/// 层级与 [`avatar_badge_spec`] 一致：本地联系人照片 → 内置品牌占位 → 公司徽标缓存 → Gravatar 缓存，
/// 两个远程来源各自的开关关闭时一律跳过；远程都没命中则回退到发件人双字母彩色头像。
pub fn avatar(name: &str, email: &str, size: f32) -> Div {
    let trimmed_email = email.trim();
    if !trimmed_email.is_empty() {
        let data_dir = config::data_dir();
        if let Some(hit) = lookup_contact_photo(&data_dir, trimmed_email) {
            if let Some(image) = hit.image {
                return render_avatar_image(image, size);
            }
        }
        if let Some(brand) = kitemail_mail_core::avatar::lookup_builtin_brand(trimmed_email) {
            let bg = parse_hex_color(brand.color).unwrap_or_else(|| avatar_bg_color(trimmed_email));
            return div()
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .rounded_full()
                .size(px(size))
                .bg(bg)
                .text_color(white())
                .text_size(px(size * AVATAR_TEXT_SCALE))
                .font_weight(FontWeight::BOLD)
                .child(SharedString::from(brand.short));
        }
        if let Some(image) = cached_sender_avatar_image(trimmed_email) {
            return render_avatar_image(image, size);
        }
    }

    let initials = sender_initials(name);
    let color_key = if trimmed_email.is_empty() {
        name
    } else {
        trimmed_email
    };
    let bg = avatar_bg_color(color_key);
    let font_size = size * AVATAR_TEXT_SCALE;
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .rounded_full()
        .size(px(size))
        .bg(bg)
        .text_color(white())
        .text_size(px(font_size))
        .font_weight(FontWeight::BOLD)
        .child(SharedString::from(initials))
}

/// 账号外观圆盘：外层强调色圆环 + `ring_gap_px` 留白 + 内层圆盘（自定义图片 → Emoji → 品牌图标 → 首字母）。
#[allow(clippy::too_many_arguments)]
pub fn account_circle_visual(
    display_label: &str,
    email: &str,
    color_hex: Option<&str>,
    emoji: Option<&str>,
    avatar_file: Option<&str>,
    brand: Option<&str>,
    data_dir: &Path,
    size: f32,
    ring_px: f32,
    ring_gap_px: f32,
) -> Div {
    let accent = account_accent_color(email, color_hex);
    let mut inner = div()
        .size(px(size))
        .rounded_full()
        .overflow_hidden()
        .bg(accent)
        .flex()
        .items_center()
        .justify_center();

    if let Some(image) = avatar_file.and_then(|f| load_local_avatar_image(data_dir, f)) {
        inner = inner.child(
            img(image)
                .size_full()
                .rounded_full()
                .object_fit(ObjectFit::Cover),
        );
    } else if let Some(em) = emoji.map(str::trim).filter(|s| !s.is_empty()) {
        let glyph: String = em.chars().take(4).collect();
        inner = inner
            .text_color(white())
            .text_size(px(size * 0.52))
            .child(SharedString::from(glyph));
    } else if let Some(brand_id) = brand.map(str::trim).filter(|s| !s.is_empty()) {
        let is_tile_brand = matches!(
            brand_id,
            "qq" | "netease163"
                | "netease126"
                | "exmail"
                | "aliyun_qiye"
                | "yahoo"
                | "aol"
                | "mailcom"
        );
        if is_tile_brand {
            inner = inner.child(
                img(SharedString::from(format!("brands/{brand_id}.png")))
                    .size_full()
                    .rounded_full()
                    .object_fit(ObjectFit::Cover),
            );
        } else {
            let pad = (size * 0.14).max(2.0);
            inner = inner.bg(white()).p(px(pad)).child(
                img(SharedString::from(format!("brands/{brand_id}.png")))
                    .size_full()
                    .object_fit(ObjectFit::Contain),
            );
        }
    } else {
        let label = if display_label.trim().is_empty() {
            email
        } else {
            display_label
        };
        let initials = sender_initials(label);
        inner = inner
            .text_color(white())
            .text_size(px(size * AVATAR_TEXT_SCALE))
            .font_weight(FontWeight::BOLD)
            .child(SharedString::from(initials));
    }

    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .rounded_full()
        .size(px(size + 2.0 * (ring_px + ring_gap_px)))
        .border(px(ring_px))
        .border_color(accent)
        .p(px(ring_gap_px))
        .child(inner)
}

fn attach_unread_badge(base: Div, size: f32, unread: u32, accent: Hsla, border: Hsla) -> Div {
    if unread == 0 {
        return base;
    }
    let badge = size * 0.5;
    div().relative().flex_shrink_0().child(base).child(
        div()
            .absolute()
            .top(px(-badge * 0.3))
            .right(px(-badge * 0.3))
            .rounded_full()
            .min_w(px(badge))
            .min_h(px(badge))
            .bg(accent)
            .border_1()
            .border_color(border)
            .flex()
            .items_center()
            .justify_center()
            .px_0p5()
            .text_size(px(badge * 0.55))
            .text_color(white())
            .font_weight(FontWeight::BOLD)
            .child(SharedString::from(if unread > 99 {
                "99+".to_string()
            } else {
                unread.to_string()
            })),
    )
}

/// 账号头像（左栏账号分组），复用自定义外观圆盘并叠加右上角未读角标。
pub fn account_circle_with_badge(
    acc: &AccountConfig,
    data_dir: &Path,
    size: f32,
    unread: u32,
    badge_accent: Hsla,
    badge_border: Hsla,
) -> Div {
    let brand = if acc.use_brand_avatar {
        crate::ui::accounts::brand_for_account(acc)
    } else {
        None
    };
    let base = account_circle_visual(
        &acc.display_label(),
        &acc.email,
        acc.color.as_deref(),
        acc.emoji.as_deref(),
        acc.avatar.as_deref(),
        brand,
        data_dir,
        size,
        2.0,
        1.0,
    );
    attach_unread_badge(base, size, unread, badge_accent, badge_border)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_follow_the_avatar_rules() {
        assert_eq!(sender_initials("Marcus Chen"), "MC");
        assert_eq!(sender_initials("  sophie   turner "), "ST");
        assert_eq!(sender_initials("Apple"), "A");
        assert_eq!(sender_initials("张三"), "张");
        assert_eq!(sender_initials("  李雷  "), "李");
        assert_eq!(sender_initials("Microsoft 帐户团队"), "M");
        assert_eq!(sender_initials("Marcus Chen <marcus@studio.dev>"), "MC");
        assert_eq!(sender_initials("Marco Trevisan (3v1n0)"), "MT");
        assert_eq!(sender_initials("--- ..."), "?");
        assert_eq!(sender_initials(""), "?");
    }

    #[test]
    fn avatar_color_is_stable_per_key() {
        let a = avatar_bg_color("marcus@studio.dev");
        let b = avatar_bg_color("marcus@studio.dev");
        assert_eq!(a.h, b.h);
        assert_eq!(a.s, b.s);
        assert_eq!(a.l, b.l);
        // 任一取色都落在预设色表内。
        let c = avatar_bg_color("priya@studio.dev");
        let matched = AVATAR_COLORS.iter().any(|hex| {
            let value = u32::from_str_radix(&hex[1..], 16).unwrap();
            approx_hsla(rgb_to_hsla(value), c)
        });
        assert!(matched);
    }

    fn approx_hsla(a: Hsla, b: Hsla) -> bool {
        (a.h - b.h).abs() < 1e-4 && (a.s - b.s).abs() < 1e-4 && (a.l - b.l).abs() < 1e-4
    }

    #[test]
    fn parse_hex_color_and_accent_hex_handle_custom_and_default() {
        assert!(parse_hex_color("#337fdc").is_some());
        assert!(parse_hex_color("  #E62D42 ").is_some());
        assert!(parse_hex_color("337fdc").is_none());
        assert!(parse_hex_color("#12345").is_none());
        assert!(parse_hex_color("#zzzzzz").is_none());

        assert_eq!(
            account_accent_hex("alice@example.com", Some(" #E62D42 ")),
            "#e62d42"
        );
        let fallback = account_accent_hex("alice@example.com", Some("invalid"));
        assert!(AVATAR_COLORS.contains(&fallback.as_str()));
        assert_eq!(account_accent_hex("alice@example.com", None), fallback);

        let parsed = account_accent_color("alice@example.com", Some("#29ae74"));
        assert!(approx_hsla(parsed, parse_hex_color("#29ae74").unwrap()));
    }

    #[test]
    fn fetch_seen_respects_capacity_cap_and_allows_reinsertion_after_eviction() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..AVATAR_FETCH_SEEN_MAX_ENTRIES {
            assert!(insert_fetch_seen_key(&mut seen, format!("k-{i}")));
        }
        assert_eq!(seen.len(), AVATAR_FETCH_SEEN_MAX_ENTRIES);
        // 重复键返回 false，不扩容。
        assert!(!insert_fetch_seen_key(&mut seen, "k-0".to_string()));
        // 达到上限后继续插入新键会清理并受限于上限。
        assert!(insert_fetch_seen_key(&mut seen, "k-overflow".to_string()));
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn sender_avatar_memory_cache_serves_both_image_and_data_uri_and_invalidates_negative() {
        let dir = std::env::temp_dir().join(format!("hylki-avatar-test-{}", std::process::id()));
        let key = kitemail_mail_core::avatar::avatar_cache_key(
            kitemail_mail_core::avatar::AvatarSource::Gravatar,
            "cache-hit@example.com",
        )
        .unwrap();
        let cache_key = (dir, key);
        let now = Instant::now();
        // 先写入负缓存占位，随后写入正缓存应立刻覆盖负缓存。
        store_sender_avatar(cache_key.clone(), now, None, None);
        let uri = "data:image/png;base64,AAAA".to_string();
        store_sender_avatar(cache_key.clone(), now, None, Some(uri.clone()));

        let guard = sender_avatar_cache().lock().unwrap();
        let entry = guard.get(&cache_key).unwrap();
        assert_eq!(entry.data_uri.as_deref(), Some(uri.as_str()));
        drop(guard);
        sender_avatar_cache().lock().unwrap().remove(&cache_key);
    }

    #[test]
    fn avatar_wakeup_fires_only_when_media_stored() {
        let mut rx = subscribe_avatar_updates();
        let dir = std::env::temp_dir().join(format!("hylki-avatar-wake-{}", std::process::id()));
        let key = kitemail_mail_core::avatar::avatar_cache_key(
            kitemail_mail_core::avatar::AvatarSource::Gravatar,
            "wake-test@example.com",
        )
        .unwrap();
        let cache_key = (dir, key);
        let now = Instant::now();

        // 负缓存占位不触发唤醒。
        store_sender_avatar(cache_key.clone(), now, None, None);
        assert!(rx.try_recv().is_err());

        // 写入有效头像后立即触发唤醒信号。
        store_sender_avatar(
            cache_key.clone(),
            now,
            None,
            Some("data:image/png;base64,AAAA".to_string()),
        );
        assert!(rx.try_recv().is_ok());

        sender_avatar_cache().lock().unwrap().remove(&cache_key);
    }

    #[test]
    fn contact_photo_cache_loads_and_invalidates() {
        let dir =
            std::env::temp_dir().join(format!("hylki-contact-photo-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let email = "notifications@mail.github.com";

        // 尚未设置联系人照片时返回负缓存占位。
        let miss = lookup_contact_photo(&dir, email).unwrap();
        assert!(miss.image.is_none());
        assert!(miss.data_uri.is_none());

        // 落盘有效 PNG 后，在未失效前仍命中负缓存；调用 invalidate_contact_photo 后立刻读到新图。
        let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&64u32.to_be_bytes());
        png.extend_from_slice(&64u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        kitemail_mail_core::avatar::save_contact_photo(&dir, email, &png).unwrap();

        let still_cached = lookup_contact_photo(&dir, email).unwrap();
        assert!(still_cached.data_uri.is_none());

        invalidate_contact_photo(" NOTIFICATIONS@mail.github.com ");
        let hit = lookup_contact_photo(&dir, email).unwrap();
        assert!(hit.image.is_some());
        assert!(hit
            .data_uri
            .as_deref()
            .is_some_and(|u| u.starts_with("data:image/png;base64,")));

        invalidate_contact_photo(email);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
