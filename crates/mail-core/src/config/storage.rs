use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use serde::{Deserialize, Serialize};

use super::account::{load_accounts_in, AccountConfig};
use super::{ATOMIC_WRITE_SEQ, STORAGE_CONFIG_LOCK};

/// 本地数据目录占用统计：总字节数与文件数（纯 Rust 目录遍历，实时计算）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageStats {
    pub total_bytes: u64,
    pub file_count: u64,
}

/// 单个账号在邮件存储目录中的空间占用统计。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountStorageStat {
    pub account_id: u32,
    pub email: String,
    pub dir_name: String,
    pub stats: StorageStats,
}

/// 程序配置目录与独立邮件存储目录的组合空间统计摘要。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppStorageSummary {
    pub app_data_dir: PathBuf,
    pub mail_data_dir: PathBuf,
    pub is_portable: bool,
    pub is_custom_mail_dir: bool,
    pub config_stats: StorageStats,
    pub mail_stats: StorageStats,
    pub per_account: Vec<AccountStorageStat>,
}

/// 独立邮件存储配置（存于 `<app_data_dir>\storage.toml`）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// 自定义邮件数据根目录；`None` 或空串表示使用默认的 `<app_data_dir>\mail`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_data_dir: Option<String>,
}

/// 统计 `dir` 及其子目录的磁盘占用（跳过无法访问的条目）。`dir` 不存在时为零值。
pub fn storage_stats_in(dir: &Path) -> StorageStats {
    storage_stats_excluding_in(dir, None)
}

fn storage_stats_excluding_in(dir: &Path, skip_dir: Option<&Path>) -> StorageStats {
    let mut stats = StorageStats {
        total_bytes: 0,
        file_count: 0,
    };
    let canonical_skip =
        skip_dir.and_then(|p| fs::canonicalize(p).ok().or_else(|| Some(p.to_path_buf())));
    let Ok(entries) = fs::read_dir(dir) else {
        return stats;
    };
    let mut stack = vec![entries];
    while let Some(entries) = stack.pop() {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    continue;
                }
            }
            if ft.is_dir() {
                if let Some(ref skip) = canonical_skip {
                    let cmp_path = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if &cmp_path == skip {
                        continue;
                    }
                }
                if let Ok(sub) = fs::read_dir(&path) {
                    stack.push(sub);
                }
            } else if ft.is_file() {
                stats.total_bytes += meta.len();
                stats.file_count += 1;
            }
        }
    }
    stats
}

/// 把字节数格式化为人类可读的容量（`B` / `KB` / `MB` / `GB`，二进制换算）。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Atomically write UTF-8 contents via a unique same-directory temp file.
pub(in crate::config) fn atomic_write_file(
    dir: &Path,
    target: &Path,
    content: &str,
    kind: &str,
    _preserve_target: bool,
) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("创建数据目录失败 ({}): {e}", dir.display()))?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let pid = std::process::id();
    #[cfg(test)]
    {
        // Preserve test failure-injection compatibility with `worker::tests` which blocks `.{file_name}.{pid}.tmp` as a directory.
        let legacy_probe = dir.join(format!(".{file_name}.{pid}.tmp"));
        if legacy_probe.is_dir() {
            return Err(format!(
                "写入临时{kind}失败 ({}): test hook directory exists",
                legacy_probe.display()
            ));
        }
    }
    let (tmp_path, mut file) = loop {
        let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{file_name}.{pid}.{seq}.tmp"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!("写入临时{kind}失败 ({}): {e}", candidate.display()));
            }
        }
    };
    if let Err(e) = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("写入临时{kind}失败 ({}): {e}", tmp_path.display()));
    }
    drop(file);

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src: Vec<u16> = tmp_path.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
        let mut last_err = None;
        for attempt in 0..8 {
            if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), flags) } != 0 {
                last_err = None;
                break;
            }
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or_default() as u32;
            if (raw == ERROR_SHARING_VIOLATION || raw == ERROR_ACCESS_DENIED) && attempt < 7 {
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(10 * (attempt as u64 + 1)));
                continue;
            }
            last_err = Some(err);
            break;
        }
        if let Some(err) = last_err {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("写入{kind}失败 ({}): {err}", target.display()));
        }
    }

    #[cfg(not(windows))]
    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("写入{kind}失败 ({}): {err}", target.display()));
    }

    Ok(())
}

/// 解析程序配置与全局数据根目录：
/// `KITEMAIL_DATA_DIR` > 便携版（`<exe_dir>\data`）> 安装版（`%LOCALAPPDATA%\KiteMail`）。
pub fn resolve_data_dir(
    env_override: Option<&str>,
    is_portable: bool,
    exe_dir: Option<&Path>,
    local_app_data: Option<&Path>,
) -> PathBuf {
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(raw);
    }
    if is_portable {
        if let Some(dir) = exe_dir {
            return dir.join("data");
        }
    }
    local_app_data
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("KiteMail")
}

/// 返回当前运行时生效的 KiteMail 本地配置与全局数据库根目录。
/// 安装版为 `%LOCALAPPDATA%\KiteMail`；便携版（同级存在 `portable.flag`）为 `<exe_dir>\data`。
pub fn data_dir() -> PathBuf {
    #[cfg(not(test))]
    {
        static CACHED_DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        CACHED_DATA_DIR.get_or_init(compute_data_dir).clone()
    }
    #[cfg(test)]
    {
        compute_data_dir()
    }
}

fn compute_data_dir() -> PathBuf {
    let env_override = std::env::var("KITEMAIL_DATA_DIR").ok();
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let local_app_data = dirs::data_local_dir();
    resolve_data_dir(
        env_override.as_deref(),
        crate::update::is_portable(),
        exe_dir.as_deref(),
        local_app_data.as_deref(),
    )
}

/// 返回 `dir/storage.toml` 的路径。
pub fn storage_config_file_in(dir: &Path) -> PathBuf {
    dir.join("storage.toml")
}

/// 从 `dir` 加载邮件存储路径配置；文件缺失时返回默认值。
pub fn load_storage_config_in(dir: &Path) -> Result<StorageConfig, String> {
    let _guard = STORAGE_CONFIG_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let path = storage_config_file_in(dir);
    if !path.exists() {
        return Ok(StorageConfig::default());
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("读取存储路径配置失败 ({}): {e}", path.display()))?;
    toml::from_str(&text).map_err(|e| format!("解析存储路径配置失败 ({}): {e}", path.display()))
}

/// 将独立邮件存储路径配置原子写入 `dir/storage.toml`。
pub fn save_storage_config_in(dir: &Path, cfg: &StorageConfig) -> Result<(), String> {
    let _guard = STORAGE_CONFIG_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let normalized = StorageConfig {
        mail_data_dir: cfg
            .mail_data_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    };
    let path = storage_config_file_in(dir);
    let text =
        toml::to_string_pretty(&normalized).map_err(|e| format!("序列化存储路径配置失败: {e}"))?;
    atomic_write_file(dir, &path, &text, "存储路径配置", true)
}

/// 返回配置目录对应的默认独立邮件存储路径（`<app_data_dir>\mail`）。
pub fn default_mail_data_dir_in(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("mail")
}

/// 解析当前生效的独立邮件存储目录；若 `storage.toml` 配置了相对路径则相对于 `app_data_dir` 解析。
pub fn resolve_mail_data_dir_in(app_data_dir: &Path) -> PathBuf {
    if let Ok(cfg) = load_storage_config_in(app_data_dir) {
        if let Some(raw) = cfg
            .mail_data_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let path = PathBuf::from(raw);
            return if path.is_absolute() {
                path
            } else {
                app_data_dir.join(path)
            };
        }
    }
    default_mail_data_dir_in(app_data_dir)
}

fn is_single_normal_path_component(trimmed: &str) -> bool {
    let mut comps = Path::new(trimmed).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

/// 判断目录名是否为单一合法的普通子目录名（防路径穿越及 Windows 保留设备名）。
pub fn is_valid_single_dir_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.ends_with('.')
        || trimmed.ends_with(' ')
        || trimmed
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) <= 0x1f)
    {
        return false;
    }
    if !is_single_normal_path_component(trimmed) {
        return false;
    }
    !is_windows_reserved_name(trimmed)
}

pub(in crate::config) fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches(' ')
        .to_ascii_lowercase();
    matches!(
        stem.as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

/// 规范化的 Windows 文件/目录名片段清理器：替换 Windows 禁止字符与控制字符为 `_`，
/// 可选替换空白字符并截断最大字符数，去除首尾 `.` 与空白，命中 Windows 保留设备名时加 `_` 前缀。
pub(crate) fn sanitize_windows_component(
    raw: &str,
    replace_whitespace: bool,
    max_chars: Option<usize>,
) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() || (replace_whitespace && c.is_whitespace()) => '_',
            other => other,
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        return None;
    }
    let mut safe = match max_chars {
        Some(limit) if trimmed.chars().count() > limit => trimmed
            .chars()
            .take(limit)
            .collect::<String>()
            .trim_end_matches(['.', ' '])
            .to_string(),
        _ => trimmed.to_string(),
    };
    if safe.is_empty() {
        return None;
    }
    if is_windows_reserved_name(&safe) {
        safe = format!("_{safe}");
    }
    Some(safe)
}

/// 规范公共 Windows 文件名清理器：替换非法字符并规避 Windows 保留名，结果为空时使用 `fallback`。
pub fn sanitize_windows_filename(name: &str, fallback: &str) -> String {
    sanitize_windows_component(name, false, None).unwrap_or_else(|| {
        if fallback.is_empty() {
            "attachment".to_string()
        } else {
            fallback.to_string()
        }
    })
}

/// 将邮箱地址归一化为安全可读的 Windows 账号目录名（如 `user@outlook.com`）。
pub fn normalize_email_storage_dir(email: &str) -> String {
    let lowered = email.trim().to_lowercase();
    sanitize_windows_component(&lowered, true, Some(120)).unwrap_or_else(|| "account".to_string())
}

/// 为指定账号确定不冲突的邮件存储子目录名：优先采用显式且合法的 `account.storage_dir`，
/// 否则按 `email` 归一化；若同一客户端配置了多个同邮箱账号则追加 `_2`、`_3`。
pub fn resolve_account_storage_dir(
    account: &AccountConfig,
    all_accounts: &[AccountConfig],
) -> String {
    if let Some(ref custom) = account.storage_dir {
        let trimmed = custom.trim();
        if is_valid_single_dir_name(trimmed) {
            return trimmed.to_string();
        }
    }
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    for acc in all_accounts {
        if let Some(ref custom) = acc.storage_dir {
            let trimmed = custom.trim();
            if is_valid_single_dir_name(trimmed) {
                used.insert(trimmed.to_ascii_lowercase());
            }
        }
    }
    for acc in all_accounts {
        let dir_name = if let Some(ref custom) = acc.storage_dir {
            let trimmed = custom.trim();
            if is_valid_single_dir_name(trimmed) {
                trimmed.to_string()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let resolved = if !dir_name.is_empty() {
            dir_name
        } else {
            let base = normalize_email_storage_dir(&acc.email);
            let mut candidate = base.clone();
            let mut seq = 2u32;
            while used.contains(&candidate.to_ascii_lowercase()) {
                candidate = format!("{base}_{seq}");
                seq = seq.saturating_add(1);
            }
            used.insert(candidate.to_ascii_lowercase());
            candidate
        };
        if acc.id == account.id {
            return resolved;
        }
    }
    normalize_email_storage_dir(&account.email)
}

/// 拼接并校验账号独立邮件目录（`<mail_data_dir>\<storage_dir>`）。
pub fn account_mail_dir_in(mail_data_dir: &Path, storage_dir: &str) -> Result<PathBuf, String> {
    let trimmed = storage_dir.trim();
    if !is_valid_single_dir_name(trimmed) {
        return Err(format!("非法的账号存储目录名: {storage_dir}"));
    }
    Ok(mail_data_dir.join(trimmed))
}

/// 返回全局元数据 SQLite 库路径（`<app_data_dir>\global.db`）。
pub fn global_db_in(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("global.db")
}

/// 把路径规整为可用于等价/包含判断的规范键（解析已有祖先符号链接并去掉 Windows `\\?\` 前缀）。
pub(crate) fn normalized_path_key(path: &Path) -> String {
    let resolved = if path.exists() {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        // 目标末级目录尚未创建时，向上回溯到最近存在的祖先以消除大小写/盘符/符号链接差异。
        let mut cursor = Some(path);
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        let mut base = None;
        while let Some(cur) = cursor {
            if cur.exists() {
                if let Ok(canon) = fs::canonicalize(cur) {
                    base = Some(canon);
                    break;
                }
            }
            if let Some(name) = cur.file_name() {
                suffix.push(name.to_os_string());
                cursor = cur.parent();
            } else {
                break;
            }
        }
        if let Some(mut rebuilt) = base {
            for comp in suffix.into_iter().rev() {
                rebuilt.push(comp);
            }
            rebuilt
        } else {
            path.to_path_buf()
        }
    };
    let s = resolved.to_string_lossy();
    let normalized = s.replace('/', "\\");
    let stripped = if let Some(rest) = normalized
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| normalized.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = normalized.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        normalized
    };
    stripped.trim_end_matches('\\').to_ascii_lowercase()
}

/// 计算程序配置目录与独立邮件存储目录的分项磁盘占用摘要。
pub fn app_storage_summary_in(app_data_dir: &Path) -> AppStorageSummary {
    let default_mail_dir = default_mail_data_dir_in(app_data_dir);
    let mail_data_dir = resolve_mail_data_dir_in(app_data_dir);
    let is_custom_mail_dir =
        normalized_path_key(&mail_data_dir) != normalized_path_key(&default_mail_dir);
    let config_stats = storage_stats_excluding_in(app_data_dir, Some(&mail_data_dir));
    let mail_stats = storage_stats_in(&mail_data_dir);
    let accounts = load_accounts_in(app_data_dir).unwrap_or_default();
    let per_account = accounts
        .iter()
        .map(|acc| {
            let dir_name = resolve_account_storage_dir(acc, &accounts);
            let stats = storage_stats_in(&mail_data_dir.join(&dir_name));
            AccountStorageStat {
                account_id: acc.id,
                email: acc.email.clone(),
                dir_name,
                stats,
            }
        })
        .collect();
    AppStorageSummary {
        app_data_dir: app_data_dir.to_path_buf(),
        mail_data_dir,
        is_portable: crate::update::is_portable(),
        is_custom_mail_dir,
        config_stats,
        mail_stats,
        per_account,
    }
}

/// Return the directory storing imported custom account avatars under `dir`.
pub fn avatars_dir_in(dir: &Path) -> PathBuf {
    dir.join("avatars")
}

/// Resolve a stored avatar file name inside `dir/avatars/`, rejecting path traversal.
pub fn avatar_path_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
    {
        return None;
    }
    if !is_single_normal_path_component(trimmed) {
        return None;
    }
    let p = avatars_dir_in(dir).join(trimmed);
    p.is_file().then_some(p)
}

/// Validate and copy an image file into `dir/avatars/avatar-<unix_ms>.<ext>`.
pub fn import_avatar_file_in(dir: &Path, src: &Path) -> Result<String, String> {
    const MAX_AVATAR_BYTES: u64 = 8 * 1024 * 1024;
    let meta =
        fs::metadata(src).map_err(|e| format!("无法读取所选图片文件 ({}): {e}", src.display()))?;
    if !meta.is_file() {
        return Err("请选择有效的图片文件".to_string());
    }
    if meta.len() > MAX_AVATAR_BYTES {
        return Err("头像图片不能超过 8 MB".to_string());
    }
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif") {
        return Err("仅支持 PNG、JPG、WebP 或 GIF 格式的图片".to_string());
    }
    let avatars_dir = avatars_dir_in(dir);
    fs::create_dir_all(&avatars_dir)
        .map_err(|e| format!("创建头像目录失败 ({}): {e}", avatars_dir.display()))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut name = format!("avatar-{stamp}.{ext}");
    let mut dest = avatars_dir.join(&name);
    let mut seq = 1u32;
    while dest.exists() {
        name = format!("avatar-{stamp}-{seq}.{ext}");
        dest = avatars_dir.join(&name);
        seq = seq.saturating_add(1);
    }
    fs::copy(src, &dest).map_err(|e| format!("复制头像文件失败 ({}): {e}", dest.display()))?;
    Ok(name)
}

/// Return the path to `accounts.toml` inside `dir`.
pub fn accounts_file_in(dir: &Path) -> PathBuf {
    dir.join("accounts.toml")
}

/// Return the path to the SQLite cache database inside `dir`.
pub fn cache_db_in(dir: &Path) -> PathBuf {
    dir.join("kitemail-cache.db")
}

/// Return the path to `preferences.toml` inside `dir`.
pub fn preferences_file_in(dir: &Path) -> PathBuf {
    dir.join("preferences.toml")
}
