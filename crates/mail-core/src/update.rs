//! 发布清单（latest.json）检查、更新包下载与安装。
//!
//! Windows 版只有两种发布物：NSIS 安装包（`windows-x86_64`）与便携 zip
//! （`windows-x86_64-portable`）。清单由 `.github/workflows/windows.yml`
//! 在发布标签时生成，挂在最新 GitHub Release 上。

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::proxy;

/// 最新发布的更新清单（`releases/latest` 不会指向预发布版本）。
pub const MANIFEST_URL: &str =
    "https://github.com/ISuuuu/KiteMail/releases/latest/download/latest.json";

/// 安装版与便携版在清单里的平台键。
pub const TARGET_INSTALLER: &str = "windows-x86_64";
pub const TARGET_PORTABLE: &str = "windows-x86_64-portable";

const MAX_PACKAGE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_RETRIES_WITHOUT_PROGRESS: u32 = 4;
const MAX_TOTAL_DOWNLOAD_ATTEMPTS: u32 = 12;
const MAX_REDIRECTS: usize = 5;
const DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;
const STALE_UPDATE_DIR_MAX_AGE: Duration = Duration::from_secs(3600);
fn format_user_agent(version_override: Option<&str>) -> String {
    let ver = version_override
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    format!("KiteMail/{ver}")
}

fn user_agent() -> &'static str {
    static UA: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    UA.get_or_init(|| format_user_agent(option_env!("KITEMAIL_VERSION")))
}
const EXPECTED_RELEASE_PATH_PREFIX: &str = "/isuuuu/kitemail/releases/";
const ALLOWED_RELEASE_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

/// 离线 Ed25519 清单验签接口预留（供后续注入发布公钥验签）。
pub trait ManifestVerifier {
    fn verify_manifest(&self, raw_payload: &[u8], signature_b64: &str) -> Result<(), String>;
}

/// 清单里比当前版本更新的一次发布。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub version: String,
    pub current_version: String,
    /// 发布说明（来自发布页正文，可为空）。
    #[serde(default)]
    pub notes: String,
    /// 发布时间（ISO 8601，可为空）。
    #[serde(default)]
    pub pub_date: String,
    /// 更新包下载地址（HTTPS）。
    pub url: String,
    /// 更新包 SHA-256（小写十六进制）。
    pub sha256: String,
    /// 命中的平台键。
    pub target: String,
}

#[derive(Deserialize)]
struct Manifest {
    version: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    pub_date: String,
    #[serde(default)]
    #[allow(dead_code)]
    signature: Option<String>,
    #[serde(default)]
    platforms: BTreeMap<String, Artifact>,
}

#[derive(Deserialize)]
struct Artifact {
    url: String,
    #[serde(default)]
    sha256: String,
}

/// 当前运行形态对应的平台键：便携版目录里有 `portable.flag` 即视为便携版。
pub fn current_target() -> &'static str {
    if is_portable() {
        TARGET_PORTABLE
    } else {
        TARGET_INSTALLER
    }
}

/// 便携版目录里有 `portable.flag` 标记；文件缺失即视为安装版。
pub fn is_portable() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("portable.flag").is_file()))
        .unwrap_or(false)
}

/// 拉取默认清单并与 `current_version` 比较；有更新时返回对应平台的更新信息。
pub fn check(current_version: &str) -> Result<Option<UpdateInfo>, String> {
    check_manifest(MANIFEST_URL, current_version, current_target())
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn resolve_redirect_url(current_url: &str, location: &str) -> Result<String, String> {
    let base = url::Url::parse(current_url).map_err(|_| "当前请求地址格式无效".to_string())?;
    let next = base
        .join(location.trim())
        .map_err(|_| "重定向目标地址格式无效".to_string())?;
    Ok(next.to_string())
}

fn validate_manifest_redirect(initial_url: &str, next_url: &str) -> Result<(), String> {
    let init = url::Url::parse(initial_url).map_err(|_| "更新清单地址无效".to_string())?;
    let next = url::Url::parse(next_url).map_err(|_| "更新清单跳转地址无效".to_string())?;
    if next.scheme() != "https"
        || !next.username().is_empty()
        || next.password().is_some()
        || next.port().is_some_and(|p| p != 443)
    {
        return Err("更新清单跳转目标必须使用标准 HTTPS 且不得包含内嵌凭据".into());
    }
    let Some(next_host) = next.host_str().map(str::to_ascii_lowercase) else {
        return Err("更新清单跳转目标缺少主机名".into());
    };
    let init_is_official = init
        .host_str()
        .map(str::to_ascii_lowercase)
        .is_some_and(|h| ALLOWED_RELEASE_HOSTS.contains(&h.as_str()));
    if init_is_official {
        if !ALLOWED_RELEASE_HOSTS.contains(&next_host.as_str()) {
            return Err("更新清单重定向目标不在受信任的托管域名白名单内".into());
        }
        if next_host == "github.com"
            && !next
                .path()
                .to_ascii_lowercase()
                .starts_with(EXPECTED_RELEASE_PATH_PREFIX)
        {
            return Err("更新清单重定向路径不属于受信任的 KiteMail Release 仓库".into());
        }
    } else {
        let same_origin = init
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(&next_host))
            && init.port_or_known_default() == next.port_or_known_default();
        if !same_origin && !ALLOWED_RELEASE_HOSTS.contains(&next_host.as_str()) {
            return Err("更新清单重定向目标不在同源或受信任域名白名单内".into());
        }
    }
    Ok(())
}

fn validate_download_redirect(next_url: &str, https_only: bool) -> Result<(), String> {
    if https_only {
        return validate_release_artifact_url(next_url);
    }
    let parsed = url::Url::parse(next_url).map_err(|_| "更新包重定向地址格式无效".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("测试模式更新包重定向仅允许 http/https".into());
    }
    let Some(host) = parsed.host_str() else {
        return Err("更新包重定向地址缺少主机名".into());
    };
    if !proxy::is_loopback_host(host) {
        return Err("更新包重定向目标不在本地测试回环白名单内".into());
    }
    Ok(())
}

/// 拉取指定清单地址（便于测试与私有镜像）。
pub fn check_manifest(
    manifest_url: &str,
    current_version: &str,
    target: &str,
) -> Result<Option<UpdateInfo>, String> {
    if !manifest_url.starts_with("https://") {
        return Err("更新清单地址必须使用 HTTPS".into());
    }
    let mut current_url = manifest_url.to_string();
    let mut final_resp = None;
    for _ in 0..=MAX_REDIRECTS {
        let (builder, proxy_label) = proxy::agent_builder(&current_url);
        let agent = builder
            .https_only(true)
            .redirects(0)
            .timeout_connect(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .build();
        let resp = agent
            .get(&current_url)
            .set("User-Agent", user_agent())
            .call()
            .map_err(|e| format_proxy_error("无法获取更新清单", proxy_label.as_deref(), e))?;
        if is_redirect_status(resp.status()) {
            let loc = resp
                .header("Location")
                .ok_or_else(|| "更新清单重定向响应缺少 Location 头".to_string())?;
            let next_url = resolve_redirect_url(&current_url, loc)?;
            validate_manifest_redirect(manifest_url, &next_url)?;
            current_url = next_url;
            continue;
        }
        if !(200..300).contains(&resp.status()) {
            return Err(format_proxy_error(
                "无法获取更新清单",
                proxy_label.as_deref(),
                format!("意外的 HTTP 状态码 {}", resp.status()),
            ));
        }
        final_resp = Some((resp, proxy_label));
        break;
    }
    let (resp, proxy_label) = final_resp.ok_or_else(|| "更新清单重定向次数过多".to_string())?;
    let body = resp
        .into_string()
        .map_err(|e| format_proxy_error("读取更新清单失败", proxy_label.as_deref(), e))?;
    // 兼容带 UTF-8 BOM 的清单（某些 Windows 工具默认会写入）。
    let manifest: Manifest = serde_json::from_str(body.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("更新清单无效: {e}"))?;
    select_update(manifest, current_version, target)
}

/// 校验更新包下载地址必须为预期的 GitHub Release 托管源（HTTPS、无内嵌凭据、白名单主机）。
pub fn validate_release_artifact_url(raw_url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(raw_url.trim()).map_err(|_| "更新包地址格式无效".to_string())?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some_and(|p| p != 443)
    {
        return Err("更新包地址必须使用标准 HTTPS 且不得包含内嵌凭据".into());
    }
    let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return Err("更新包地址缺少主机名".into());
    };
    if !ALLOWED_RELEASE_HOSTS.contains(&host.as_str()) {
        return Err("更新包地址不在受信任的 GitHub Release 托管域名白名单内".into());
    }
    if host == "github.com"
        && !parsed
            .path()
            .to_ascii_lowercase()
            .starts_with(EXPECTED_RELEASE_PATH_PREFIX)
    {
        return Err("更新包地址路径不属于受信任的 KiteMail Release 仓库".into());
    }
    Ok(())
}

fn select_update(
    manifest: Manifest,
    current_version: &str,
    target: &str,
) -> Result<Option<UpdateInfo>, String> {
    if !is_newer(&manifest.version, current_version)? {
        return Ok(None);
    }
    let artifact = manifest
        .platforms
        .get(target)
        .ok_or_else(|| format!("更新清单没有 {target} 的构建"))?;
    if artifact.sha256.trim().is_empty() {
        return Err("更新包地址或校验值无效".into());
    }
    validate_release_artifact_url(&artifact.url)?;
    Ok(Some(UpdateInfo {
        version: manifest.version,
        current_version: current_version.to_string(),
        notes: manifest.notes,
        pub_date: manifest.pub_date,
        url: artifact.url.clone(),
        sha256: artifact.sha256.trim().to_ascii_lowercase(),
        target: target.to_string(),
    }))
}

/// 远端版本是否比当前版本新（预发布版本按 semver 规则比较）。
fn is_newer(remote: &str, current: &str) -> Result<bool, String> {
    let parse = |value: &str| {
        semver::Version::parse(value.trim().trim_start_matches('v'))
            .map_err(|e| format!("版本号无效（{value}）: {e}"))
    };
    let remote = parse(remote)?;
    let current = parse(current)?;
    Ok((!current.pre.is_empty() || remote.pre.is_empty()) && remote > current)
}

/// 流式下载更新包到临时文件并增量校验 SHA-256（避免 512 MB 整包内存缓冲）；
/// 传输中断或遇临时网络错误时自动使用 HTTP Range 续传。
pub fn download_package(info: &UpdateInfo) -> Result<PathBuf, String> {
    validate_release_artifact_url(&info.url)?;
    cleanup_stale_update_dirs();
    let dir = unique_update_dir()?;
    let dest = dir.join("package.bin");
    if let Err(err) = download_package_to_file_with(
        &info.url,
        &info.sha256,
        true,
        MAX_PACKAGE_BYTES,
        &dest,
        proxy::agent_builder,
        std::thread::sleep,
    ) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(err);
    }
    Ok(dest)
}

/// 下载更新包并在返回前校验 SHA-256；内部经流式临时文件与增量 SHA-256 实现。
pub fn download(info: &UpdateInfo) -> Result<Vec<u8>, String> {
    let path = download_package(info)?;
    let result = std::fs::read(&path).map_err(|e| format!("读取已下载更新包失败: {e}"));
    if let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
    result
}

enum BodyReadError {
    TooLarge,
    Io(std::io::Error),
}

#[cfg(test)]
fn download_with<F, S>(
    url: &str,
    expected_sha256: &str,
    https_only: bool,
    max_bytes: u64,
    make_agent: F,
    sleep: S,
) -> Result<Vec<u8>, String>
where
    F: FnMut(&str) -> (ureq::AgentBuilder, Option<String>),
    S: FnMut(Duration),
{
    let dir = unique_update_dir()?;
    let dest = dir.join("package.bin");
    let res = download_package_to_file_with(
        url,
        expected_sha256,
        https_only,
        max_bytes,
        &dest,
        make_agent,
        sleep,
    );
    let out = match res {
        Ok(()) => std::fs::read(&dest).map_err(|e| format!("读取更新包失败: {e}")),
        Err(e) => Err(e),
    };
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn sha256_hex_from_hasher(hasher: &Sha256) -> String {
    let digest = hasher.clone().finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn download_package_to_file_with<F, S>(
    url: &str,
    expected_sha256: &str,
    https_only: bool,
    max_bytes: u64,
    dest_path: &Path,
    mut make_agent: F,
    mut sleep: S,
) -> Result<(), String>
where
    F: FnMut(&str) -> (ureq::AgentBuilder, Option<String>),
    S: FnMut(Duration),
{
    let expected_lower = expected_sha256.trim().to_ascii_lowercase();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .read(true)
        .truncate(true)
        .open(dest_path)
        .map_err(|e| format!("创建临时更新包文件失败: {e}"))?;
    let mut downloaded: u64 = 0;
    let mut hasher = Sha256::new();
    let mut expected_total: Option<u64> = None;
    let mut consecutive_failures: u32 = 0;
    let mut attempts: u32 = 0;

    let reset_download = |file: &mut std::fs::File,
                          downloaded: &mut u64,
                          hasher: &mut Sha256,
                          expected_total: &mut Option<u64>,
                          clear_total: bool|
     -> Result<(), String> {
        file.set_len(0)
            .and_then(|_| file.seek(SeekFrom::Start(0)))
            .map_err(|e| format!("重置临时更新文件失败: {e}"))?;
        *downloaded = 0;
        *hasher = Sha256::new();
        if clear_total {
            *expected_total = None;
        }
        Ok(())
    };

    loop {
        attempts += 1;
        let can_retry = |failures: u32| {
            attempts < MAX_TOTAL_DOWNLOAD_ATTEMPTS && failures <= MAX_RETRIES_WITHOUT_PROGRESS
        };

        let mut active_url = url.to_string();
        let mut active_proxy_label = None;
        let mut hop_result = None;
        let mut hop_err: Option<(ureq::Error, Option<String>)> = None;

        for _ in 0..=MAX_REDIRECTS {
            let (builder, proxy_label) = make_agent(&active_url);
            active_proxy_label = proxy_label.clone();
            let agent = builder
                .https_only(https_only)
                .redirects(0)
                .timeout_connect(Duration::from_secs(20))
                .timeout_read(Duration::from_secs(60))
                .timeout_write(Duration::from_secs(30))
                .build();

            let mut request = agent
                .get(&active_url)
                .set("User-Agent", user_agent())
                // 显式要求未压缩原始字节，保证首轮下载与后续 Range 续传偏移一致。
                .set("Accept-Encoding", "identity");
            if downloaded > 0 {
                request = request.set("Range", &format!("bytes={downloaded}-"));
            }

            match request.call() {
                Ok(resp) if is_redirect_status(resp.status()) => {
                    let loc = resp
                        .header("Location")
                        .ok_or_else(|| "更新包重定向响应缺少 Location 头".to_string())?;
                    let next_url = resolve_redirect_url(&active_url, loc)?;
                    validate_download_redirect(&next_url, https_only)?;
                    active_url = next_url;
                }
                Ok(resp) => {
                    hop_result = Some(resp);
                    break;
                }
                Err(err) => {
                    hop_err = Some((err, proxy_label));
                    break;
                }
            }
        }

        let proxy_label = active_proxy_label;
        let response = match (hop_result, hop_err) {
            (Some(resp), _) => resp,
            (None, None) => {
                return Err(format_proxy_error(
                    "下载更新包失败",
                    proxy_label.as_deref(),
                    "重定向次数过多",
                ));
            }
            (None, Some((ureq::Error::Status(416, _), pl))) if downloaded > 0 => {
                if expected_total == Some(downloaded)
                    && sha256_hex_from_hasher(&hasher) == expected_lower
                {
                    file.flush()
                        .map_err(|e| format!("刷新临时更新文件失败: {e}"))?;
                    return Ok(());
                }
                reset_download(
                    &mut file,
                    &mut downloaded,
                    &mut hasher,
                    &mut expected_total,
                    true,
                )?;
                consecutive_failures += 1;
                if can_retry(consecutive_failures) {
                    sleep(retry_backoff(consecutive_failures));
                    continue;
                }
                return Err(format_proxy_error(
                    "下载更新包失败",
                    pl.as_deref(),
                    "服务器拒绝续传区间（HTTP 416）",
                ));
            }
            (None, Some((err, pl))) => {
                consecutive_failures += 1;
                if is_retryable_ureq_error(&err) && can_retry(consecutive_failures) {
                    sleep(retry_backoff(consecutive_failures));
                    continue;
                }
                return Err(format_proxy_error("下载更新包失败", pl.as_deref(), err));
            }
        };

        match response.status() {
            206 if downloaded > 0 => {
                let valid_range = response
                    .header("Content-Range")
                    .and_then(parse_content_range)
                    .filter(|(start, _, _)| *start == downloaded);
                let Some((_, end, total)) = valid_range else {
                    reset_download(
                        &mut file,
                        &mut downloaded,
                        &mut hasher,
                        &mut expected_total,
                        true,
                    )?;
                    consecutive_failures += 1;
                    if can_retry(consecutive_failures) {
                        sleep(retry_backoff(consecutive_failures));
                        continue;
                    }
                    return Err(format_proxy_error(
                        "读取更新包失败",
                        proxy_label.as_deref(),
                        "续传响应缺少有效的 Content-Range",
                    ));
                };
                if let Some(total) = total {
                    if total > max_bytes {
                        return Err("更新包超出大小限制".into());
                    }
                    if let Some(prev_total) = expected_total {
                        if prev_total != total {
                            reset_download(
                                &mut file,
                                &mut downloaded,
                                &mut hasher,
                                &mut expected_total,
                                true,
                            )?;
                            consecutive_failures += 1;
                            if can_retry(consecutive_failures) {
                                sleep(retry_backoff(consecutive_failures));
                                continue;
                            }
                            return Err(format_proxy_error(
                                "下载更新包失败",
                                proxy_label.as_deref(),
                                "远端更新包总大小在续传过程中发生变化",
                            ));
                        }
                    } else {
                        expected_total = Some(total);
                    }
                } else if end.saturating_add(1) > max_bytes {
                    return Err("更新包超出大小限制".into());
                }
            }
            200 => {
                reset_download(
                    &mut file,
                    &mut downloaded,
                    &mut hasher,
                    &mut expected_total,
                    false,
                )?;
                let content_length = response
                    .header("Content-Length")
                    .and_then(|value| value.trim().parse::<u64>().ok());
                if let Some(len) = content_length {
                    if len > max_bytes {
                        return Err("更新包超出大小限制".into());
                    }
                }
                expected_total = content_length;
            }
            status => {
                return Err(format_proxy_error(
                    "下载更新包失败",
                    proxy_label.as_deref(),
                    format!("意外的 HTTP 状态码 {status}"),
                ));
            }
        }

        let before = downloaded;
        match read_body_to_file_bounded(
            &mut response.into_reader(),
            &mut file,
            &mut hasher,
            &mut downloaded,
            max_bytes,
        ) {
            Err(BodyReadError::TooLarge) => return Err("更新包超出大小限制".into()),
            Err(BodyReadError::Io(io_err)) => {
                if downloaded > before {
                    consecutive_failures = 0;
                } else {
                    consecutive_failures += 1;
                }
                if can_retry(consecutive_failures) {
                    sleep(retry_backoff(consecutive_failures));
                    continue;
                }
                return Err(format_proxy_error(
                    "读取更新包失败",
                    proxy_label.as_deref(),
                    io_err,
                ));
            }
            Ok(()) => match expected_total {
                Some(total) if downloaded == total => break,
                Some(total) if downloaded < total => {
                    if downloaded > before {
                        consecutive_failures = 0;
                    } else {
                        consecutive_failures += 1;
                    }
                    if can_retry(consecutive_failures) {
                        sleep(retry_backoff(consecutive_failures));
                        continue;
                    }
                    return Err(format_proxy_error(
                        "读取更新包失败",
                        proxy_label.as_deref(),
                        format!("响应在 {downloaded}/{total} 字节处提前结束"),
                    ));
                }
                Some(_) => {
                    reset_download(
                        &mut file,
                        &mut downloaded,
                        &mut hasher,
                        &mut expected_total,
                        true,
                    )?;
                    consecutive_failures += 1;
                    if can_retry(consecutive_failures) {
                        sleep(retry_backoff(consecutive_failures));
                        continue;
                    }
                    return Err(format_proxy_error(
                        "读取更新包失败",
                        proxy_label.as_deref(),
                        "实际接收字节数超出预期总长度",
                    ));
                }
                None => break,
            },
        }
    }

    file.flush()
        .map_err(|e| format!("刷新临时更新文件失败: {e}"))?;
    if sha256_hex_from_hasher(&hasher) != expected_lower {
        return Err("更新包校验失败（SHA-256 不匹配）".into());
    }
    Ok(())
}

fn read_body_to_file_bounded(
    reader: &mut dyn Read,
    file: &mut std::fs::File,
    hasher: &mut Sha256,
    downloaded: &mut u64,
    max_bytes: u64,
) -> Result<(), BodyReadError> {
    let mut buf = [0u8; DOWNLOAD_CHUNK_BYTES];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                if downloaded.saturating_add(n as u64) > max_bytes {
                    return Err(BodyReadError::TooLarge);
                }
                file.write_all(&buf[..n]).map_err(BodyReadError::Io)?;
                hasher.update(&buf[..n]);
                *downloaded = downloaded.saturating_add(n as u64);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(BodyReadError::Io(err)),
        }
    }
}

fn parse_content_range(header: &str) -> Option<(u64, u64, Option<u64>)> {
    let (unit, spec) = header.trim().split_once(char::is_whitespace)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range_part, total_part) = spec.trim().split_once('/')?;
    let (start_str, end_str) = range_part.trim().split_once('-')?;
    let start: u64 = start_str.trim().parse().ok()?;
    let end: u64 = end_str.trim().parse().ok()?;
    if start > end {
        return None;
    }
    let total = match total_part.trim() {
        "*" => None,
        raw => Some(raw.parse::<u64>().ok()?),
    };
    if let Some(total) = total {
        if end >= total {
            return None;
        }
    }
    Some((start, end, total))
}

fn is_retryable_ureq_error(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Status(code, _) => matches!(code, 408 | 429 | 500 | 502 | 503 | 504),
        ureq::Error::Transport(transport) => matches!(
            transport.kind(),
            ureq::ErrorKind::ConnectionFailed
                | ureq::ErrorKind::Io
                | ureq::ErrorKind::Dns
                | ureq::ErrorKind::ProxyConnect
        ),
    }
}

fn retry_backoff(consecutive_failures: u32) -> Duration {
    match consecutive_failures {
        0 | 1 => Duration::from_secs(1),
        2 => Duration::from_secs(2),
        3 => Duration::from_secs(4),
        _ => Duration::from_secs(5),
    }
}

fn format_proxy_error(
    prefix: &str,
    proxy_label: Option<&str>,
    err: impl std::fmt::Display,
) -> String {
    match proxy_label {
        Some(proxy) => format!("{prefix}（代理 {proxy}）: {err}"),
        None => format!("{prefix}: {err}"),
    }
}

#[cfg(test)]
fn verify_sha256(expected: &str, bytes: &[u8]) -> Result<(), String> {
    let digest = Sha256::digest(bytes);
    let actual: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if actual != expected.trim().to_ascii_lowercase() {
        return Err("更新包校验失败（SHA-256 不匹配）".into());
    }
    Ok(())
}

/// 清理超过宽限期的残留 `%TEMP%\kitemail-update-*` 目录，避免重复更新堆积临时安装包。
fn cleanup_stale_update_dirs() {
    cleanup_stale_update_dirs_in(
        &std::env::temp_dir(),
        STALE_UPDATE_DIR_MAX_AGE,
        SystemTime::now(),
    );
}

fn cleanup_stale_update_dirs_in(temp_dir: &Path, max_age: Duration, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(temp_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("kitemail-update-") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let is_stale = meta
            .modified()
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= max_age);
        if is_stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// 剥离 Windows 扩展长度前缀（`\\?\` / `\\?\UNC\`），避免 NSIS `/D=` 参数解析失败。
#[cfg(any(windows, test))]
fn strip_verbatim_prefix(path: &Path) -> std::ffi::OsString {
    let raw = path.to_string_lossy();
    if let Some(unc_rest) = raw.strip_prefix(r"\\?\UNC\") {
        std::ffi::OsString::from(format!(r"\\{unc_rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        std::ffi::OsString::from(rest)
    } else {
        path.as_os_str().to_os_string()
    }
}

/// 安装已下载的更新包：安装版静默运行安装程序，便携版由后台脚本替换 exe。
/// 返回后调用方应立即退出，把运行位置让给新版本。
pub fn install(info: &UpdateInfo, bytes: &[u8]) -> Result<(), String> {
    if info.target.ends_with("-portable") {
        install_portable(bytes)
    } else {
        install_installer(bytes)
    }
}

/// 从已流式下载并校验通过的本地临时包路径安装更新（避免把大安装包读回内存）。
pub fn install_package(info: &UpdateInfo, package_path: &Path) -> Result<(), String> {
    if info.target.ends_with("-portable") {
        install_portable_from_file(package_path)
    } else {
        install_installer_from_file(package_path)
    }
}

fn unique_update_dir() -> Result<std::path::PathBuf, String> {
    for attempt in 0..100 {
        let path = std::env::temp_dir().join(format!(
            "kitemail-update-{}-{}-{attempt}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建更新目录失败: {e}")),
        }
    }
    Err("创建更新目录失败".into())
}

#[cfg(windows)]
fn read_magic_prefix(path: &Path) -> Result<[u8; 4], String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("打开更新包失败: {e}"))?;
    let mut head = [0u8; 4];
    let n = file
        .read(&mut head)
        .map_err(|e| format!("读取更新包文件头失败: {e}"))?;
    if n < 4 {
        return Err("更新包文件损坏或过短".into());
    }
    Ok(head)
}

#[cfg(windows)]
fn install_installer(bytes: &[u8]) -> Result<(), String> {
    cleanup_stale_update_dirs();
    if !bytes.starts_with(b"MZ") {
        return Err("更新包不是有效的安装程序".into());
    }
    let path = unique_update_dir()?.join("setup.exe");
    std::fs::write(&path, bytes).map_err(|e| format!("写入安装程序失败: {e}"))?;
    launch_installer(&path)
}

#[cfg(windows)]
fn install_installer_from_file(package_path: &Path) -> Result<(), String> {
    cleanup_stale_update_dirs();
    let magic = read_magic_prefix(package_path)?;
    if !magic.starts_with(b"MZ") {
        return Err("更新包不是有效的安装程序".into());
    }
    let setup_path = package_path
        .parent()
        .map(|p| p.join("setup.exe"))
        .ok_or("无法定位临时更新目录")?;
    if setup_path != package_path {
        std::fs::rename(package_path, &setup_path)
            .map_err(|e| format!("准备安装程序文件失败: {e}"))?;
    }
    launch_installer(&setup_path)
}

#[cfg(windows)]
fn launch_installer(setup_path: &Path) -> Result<(), String> {
    use std::ffi::OsString;
    use std::os::windows::process::CommandExt;

    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序: {e}"))?;
    let install_dir = exe.parent().ok_or("无法定位安装目录")?;
    let mut directory_arg = OsString::from("/D=");
    directory_arg.push(strip_verbatim_prefix(install_dir));
    std::process::Command::new(setup_path)
        .args(["/S", "/R", &format!("/PID={}", std::process::id())])
        // NSIS 要求 /D 参数位于末尾，带空格的路径也不加引号。
        .raw_arg(directory_arg)
        .spawn()
        .map_err(|e| format!("启动安装程序失败: {e}"))?;
    Ok(())
}

#[cfg(windows)]
fn powershell_exe_path() -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe")
}

#[cfg(windows)]
fn install_portable(bytes: &[u8]) -> Result<(), String> {
    cleanup_stale_update_dirs();
    if !bytes.starts_with(b"PK\x03\x04") {
        return Err("更新包不是有效的便携 zip".into());
    }
    let zip = unique_update_dir()?.join("portable.zip");
    std::fs::write(&zip, bytes).map_err(|e| format!("写入便携更新包失败: {e}"))?;
    launch_portable_updater(&zip)
}

#[cfg(windows)]
fn install_portable_from_file(package_path: &Path) -> Result<(), String> {
    cleanup_stale_update_dirs();
    let magic = read_magic_prefix(package_path)?;
    if &magic != b"PK\x03\x04" {
        return Err("更新包不是有效的便携 zip".into());
    }
    let zip = package_path
        .parent()
        .map(|p| p.join("portable.zip"))
        .ok_or("无法定位临时更新目录")?;
    if zip != package_path {
        std::fs::rename(package_path, &zip).map_err(|e| format!("准备便携更新包失败: {e}"))?;
    }
    launch_portable_updater(&zip)
}

#[cfg(windows)]
fn launch_portable_updater(zip: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序: {e}"))?;
    if !exe
        .parent()
        .is_some_and(|dir| dir.join("portable.flag").is_file())
    {
        return Err("当前不是便携版运行环境".into());
    }
    let pid = std::process::id();
    let script = portable_script();
    let encoded = utf16le_base64(script);
    std::process::Command::new(powershell_exe_path())
        .creation_flags(CREATE_NO_WINDOW)
        .env("KITEMAIL_UPDATE_PID", pid.to_string())
        .env("KITEMAIL_UPDATE_ZIP", zip)
        .env("KITEMAIL_UPDATE_EXE", &exe)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .spawn()
        .map_err(|e| format!("启动便携更新脚本失败: {e}"))?;
    Ok(())
}

#[cfg(not(windows))]
fn install_installer(_bytes: &[u8]) -> Result<(), String> {
    Err("更新安装仅支持 Windows".into())
}

#[cfg(not(windows))]
fn install_installer_from_file(_package_path: &Path) -> Result<(), String> {
    Err("更新安装仅支持 Windows".into())
}

#[cfg(not(windows))]
fn install_portable(_bytes: &[u8]) -> Result<(), String> {
    Err("更新安装仅支持 Windows".into())
}

#[cfg(not(windows))]
fn install_portable_from_file(_package_path: &Path) -> Result<(), String> {
    Err("更新安装仅支持 Windows".into())
}

/// 等待当前进程退出后解压覆盖 exe 并重新启动；失败时把原程序拉起来。
/// 路径与 PID 全部通过 `$env:...` 传入，不在脚本源码中插值任何路径，防止单引号/Unicode 引号逃逸。
#[cfg(windows)]
fn portable_script() -> &'static str {
    "$ErrorActionPreference = 'Stop'\n\
     $pidVal = [int]$env:KITEMAIL_UPDATE_PID\n\
     $zip = $env:KITEMAIL_UPDATE_ZIP\n\
     $exe = $env:KITEMAIL_UPDATE_EXE\n\
     $stage = Join-Path (Split-Path -LiteralPath $zip) 'extract'\n\
     $new = $exe + '.new-' + $pidVal; $backup = $exe + '.old-' + $pidVal; $exited = $false\n\
     try {\n\
       $process = Get-Process -Id $pidVal -ErrorAction SilentlyContinue\n\
       if ($process -and -not $process.WaitForExit(60000)) { exit 1 }\n\
       $exited = $true\n\
       Expand-Archive -LiteralPath $zip -DestinationPath $stage\n\
       $src = Join-Path $stage 'kitemail.exe'\n\
       Copy-Item -LiteralPath $src -Destination $new\n\
       [System.IO.File]::Replace($new, $exe, $backup)\n\
       Start-Process -FilePath $exe\n\
       Remove-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue\n\
     } catch {\n\
       if (Test-Path -LiteralPath $backup) {\n\
         if (Test-Path -LiteralPath $exe) { [System.IO.File]::Replace($backup, $exe, $new) }\n\
         else { [System.IO.File]::Move($backup, $exe) }\n\
       }\n\
       if ($exited -and (Test-Path -LiteralPath $exe)) { Start-Process -FilePath $exe -ErrorAction SilentlyContinue }\n\
       exit 1\n\
     } finally {\n\
       Remove-Item -LiteralPath $new -Force -ErrorAction SilentlyContinue\n\
       Remove-Item -LiteralPath (Split-Path -LiteralPath $zip) -Recurse -Force -ErrorAction SilentlyContinue\n\
     }\n"
}

/// PowerShell 的 `-EncodedCommand` 需要 UTF-16LE + Base64，避开命令行引号问题。
#[cfg(windows)]
fn utf16le_base64(script: &str) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = script
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(version: &str) -> Manifest {
        serde_json::from_str(&format!(
            r#"{{
                "version": "{version}",
                "notes": "修复若干问题",
                "pub_date": "2026-11-23T00:00:00Z",
                "platforms": {{
                    "windows-x86_64": {{ "url": "https://github.com/ISuuuu/KiteMail/releases/download/v1.50.0/setup.exe", "sha256": "AA" }},
                    "windows-x86_64-portable": {{ "url": "https://github.com/ISuuuu/KiteMail/releases/download/v1.50.0/portable.zip", "sha256": "bb" }}
                }}
            }}"#
        ))
        .unwrap()
    }

    #[test]
    fn selects_artifact_for_running_target_only_when_newer() {
        let update = select_update(manifest("1.50.0"), "1.49.0", TARGET_INSTALLER)
            .unwrap()
            .unwrap();
        assert_eq!(update.version, "1.50.0");
        assert_eq!(
            update.url,
            "https://github.com/ISuuuu/KiteMail/releases/download/v1.50.0/setup.exe"
        );
        assert_eq!(update.sha256, "aa");

        let portable = select_update(manifest("1.50.0"), "1.49.0", TARGET_PORTABLE)
            .unwrap()
            .unwrap();
        assert_eq!(portable.target, TARGET_PORTABLE);

        assert!(
            select_update(manifest("1.49.0"), "1.49.0", TARGET_INSTALLER)
                .unwrap()
                .is_none()
        );
        assert!(
            select_update(manifest("2.0.0-beta.1"), "1.49.0", TARGET_INSTALLER)
                .unwrap()
                .is_none()
        );
        assert!(
            select_update(manifest("2.0.0-beta.2"), "2.0.0-beta.1", TARGET_INSTALLER)
                .unwrap()
                .is_some()
        );
        assert!(
            select_update(manifest("1.49.0-beta.1"), "1.49.0", TARGET_INSTALLER)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_manifest_without_matching_target() {
        let error = select_update(manifest("2.0.0"), "1.0.0", "windows-aarch64").unwrap_err();
        assert!(error.contains("windows-aarch64"));
    }

    #[test]
    fn verifies_sha256_of_downloaded_package() {
        let bytes = b"payload";
        let digest: String = Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert!(verify_sha256(&digest, bytes).is_ok());
        assert!(verify_sha256(&digest.to_ascii_uppercase(), bytes).is_ok());
        assert!(verify_sha256(&digest, b"tampered").is_err());
    }

    #[test]
    #[cfg(windows)]
    fn portable_script_uses_env_vars_without_path_interpolation() {
        let script = portable_script();
        assert!(script.contains("$env:KITEMAIL_UPDATE_PID"));
        assert!(script.contains("$env:KITEMAIL_UPDATE_ZIP"));
        assert!(script.contains("$env:KITEMAIL_UPDATE_EXE"));
        assert!(script.contains("$process.WaitForExit(60000)"));
        assert!(script.contains("[System.IO.File]::Replace($new, $exe, $backup)"));
        assert!(script.contains("[System.IO.File]::Replace($backup, $exe, $new)"));
        let ps = powershell_exe_path();
        assert!(ps.is_absolute());
        assert!(ps
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(r"\system32\windowspowershell\v1.0\powershell.exe"));
    }

    #[test]
    fn rejects_untrusted_release_artifact_urls() {
        assert!(validate_release_artifact_url(
            "https://github.com/ISuuuu/KiteMail/releases/download/v1.50.0/KiteMail_1.50.0_x64-setup.exe"
        )
        .is_ok());
        assert!(validate_release_artifact_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        )
        .is_ok());
        for bad in [
            "http://github.com/ISuuuu/KiteMail/releases/download/v1.50.0/setup.exe",
            "https://evil.example.com/setup.exe",
            "https://github.com.evil.example/ISuuuu/KiteMail/releases/download/v1/setup.exe",
            "https://github.com/other/repo/releases/download/v1/setup.exe",
            "https://user@github.com/ISuuuu/KiteMail/releases/download/v1/setup.exe",
        ] {
            assert!(validate_release_artifact_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn strips_verbatim_prefix_and_cleans_stale_update_dirs() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Program Files\KiteMail")),
            std::ffi::OsStr::new(r"C:\Program Files\KiteMail")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\KiteMail")),
            std::ffi::OsStr::new(r"\\server\share\KiteMail")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"C:\KiteMail")),
            std::ffi::OsStr::new(r"C:\KiteMail")
        );

        let root =
            std::env::temp_dir().join(format!("kitemail-cleanup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let stale = root.join("kitemail-update-old-1");
        let unrelated = root.join("other-dir");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();
        let future_now = SystemTime::now() + Duration::from_secs(7200);
        cleanup_stale_update_dirs_in(&root, Duration::from_secs(3600), future_now);
        assert!(!stale.exists(), "过期更新目录应被清理");
        assert!(unrelated.exists(), "非更新目录不得误删");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn formats_errors_with_optional_proxy_context() {
        assert_eq!(
            format_proxy_error("无法获取更新清单", None, "timeout"),
            "无法获取更新清单: timeout"
        );
        assert_eq!(
            format_proxy_error("下载更新包失败", Some("http://127.0.0.1:7897"), "reset"),
            "下载更新包失败（代理 http://127.0.0.1:7897）: reset"
        );
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn spawn_mock_server<F>(
        max_requests: usize,
        handler: F,
    ) -> (String, std::thread::JoinHandle<Vec<String>>)
    where
        F: Fn(usize, &str, &mut std::net::TcpStream) + Send + 'static,
    {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut recorded = Vec::new();
            for index in 0..max_requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 1024];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let req = String::from_utf8_lossy(&raw).into_owned();
                recorded.push(req.clone());
                handler(index, &req, &mut stream);
                let _ = stream.flush();
            }
            recorded
        });
        (format!("http://{addr}/setup.exe"), handle)
    }

    #[test]
    fn parses_valid_and_invalid_content_range_headers() {
        assert_eq!(
            parse_content_range("bytes 100-199/200"),
            Some((100, 199, Some(200)))
        );
        assert_eq!(parse_content_range("BYTES 50-99/*"), Some((50, 99, None)));
        assert!(parse_content_range("bytes */200").is_none());
        assert!(parse_content_range("bytes 20-10/30").is_none());
        assert!(parse_content_range("items 0-9/10").is_none());
        assert!(parse_content_range("bytes 0-10/10").is_none());
    }

    #[test]
    fn resumes_interrupted_download_with_range_header() {
        use std::io::Write;
        let payload: Vec<u8> = (0..256).map(|i| (i % 251) as u8).collect();
        let expected_hash = sha256_hex(&payload);
        let payload_clone = payload.clone();

        let (url, server) = spawn_mock_server(2, move |attempt, req, stream| {
            if attempt == 0 {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_clone.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(&payload_clone[..100]).unwrap();
            } else {
                assert!(req.contains("Range: bytes=100-\r\n"));
                assert!(req.contains("Accept-Encoding: identity\r\n"));
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 100-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_clone.len() - 1,
                    payload_clone.len(),
                    payload_clone.len() - 100
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(&payload_clone[100..]).unwrap();
            }
        });

        let downloaded = download_with(
            &url,
            &expected_hash,
            false,
            1024,
            |_| (ureq::AgentBuilder::new(), None),
            |_| {},
        )
        .unwrap();
        assert_eq!(downloaded, payload);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn restarts_cleanly_when_server_ignores_range_with_200() {
        use std::io::Write;
        let payload: Vec<u8> = (0..200).map(|i| (i * 3 % 256) as u8).collect();
        let expected_hash = sha256_hex(&payload);
        let payload_clone = payload.clone();

        let (url, server) = spawn_mock_server(2, move |attempt, req, stream| {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload_clone.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            if attempt == 0 {
                stream.write_all(&payload_clone[..80]).unwrap();
            } else {
                assert!(req.contains("Range: bytes=80-\r\n"));
                stream.write_all(&payload_clone).unwrap();
            }
        });

        let downloaded = download_with(
            &url,
            &expected_hash,
            false,
            1024,
            |_| (ureq::AgentBuilder::new(), None),
            |_| {},
        )
        .unwrap();
        assert_eq!(downloaded, payload);
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn retries_transient_503_and_stops_immediately_on_404() {
        use std::io::Write;
        let payload = b"ok-payload".to_vec();
        let expected_hash = sha256_hex(&payload);
        let payload_clone = payload.clone();

        let (url, server) = spawn_mock_server(2, move |attempt, _, stream| {
            if attempt == 0 {
                stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .unwrap();
            } else {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_clone.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(&payload_clone).unwrap();
            }
        });

        let downloaded = download_with(
            &url,
            &expected_hash,
            false,
            1024,
            |_| (ureq::AgentBuilder::new(), None),
            |_| {},
        )
        .unwrap();
        assert_eq!(downloaded, payload);
        assert_eq!(server.join().unwrap().len(), 2);

        let (url_404, server_404) = spawn_mock_server(1, move |_, _, stream| {
            stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        });
        let err = download_with(
            &url_404,
            &expected_hash,
            false,
            1024,
            |_| (ureq::AgentBuilder::new(), None),
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("404"));
        assert_eq!(server_404.join().unwrap().len(), 1);
    }

    #[test]
    fn rejects_oversized_package_without_retrying() {
        use std::io::Write;
        let (url, server) = spawn_mock_server(1, move |_, _, stream| {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2048\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let err = download_with(
            &url,
            "00",
            false,
            1024,
            |_| (ureq::AgentBuilder::new(), None),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err, "更新包超出大小限制");
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn stops_after_retry_limit_on_persistent_failure() {
        use std::io::Write;
        let expected_attempts = (1 + MAX_RETRIES_WITHOUT_PROGRESS) as usize;
        let (url, server) = spawn_mock_server(expected_attempts, move |_, _, stream| {
            stream
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let err = download_with(
            &url,
            "00",
            false,
            1024,
            |_| {
                (
                    ureq::AgentBuilder::new(),
                    Some("http://127.0.0.1:7897".into()),
                )
            },
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("503"));
        assert!(err.contains("http://127.0.0.1:7897"));
        assert_eq!(server.join().unwrap().len(), expected_attempts);
    }

    #[test]
    fn redirect_validation_blocks_untrusted_hosts_and_allows_trusted_mirrors() {
        assert!(
            validate_download_redirect("https://objects.githubusercontent.com/pkg.exe", true)
                .is_ok()
        );
        assert!(validate_download_redirect("https://evil.example/pkg.exe", true).is_err());
        assert!(
            validate_download_redirect("https://github.com/other/repo/releases/x", true).is_err()
        );
        assert!(validate_manifest_redirect(
            MANIFEST_URL,
            "https://objects.githubusercontent.com/latest.json"
        )
        .is_ok());
        assert!(
            validate_manifest_redirect(MANIFEST_URL, "https://evil.example/latest.json").is_err()
        );

        use std::io::Write;
        let payload = b"redirected-ok".to_vec();
        let expected_hash = sha256_hex(&payload);
        let payload_clone = payload.clone();
        let (target_url, target_srv) = spawn_mock_server(1, move |_, _, stream| {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload_clone.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&payload_clone).unwrap();
        });
        let target_clone = target_url.clone();
        let (redir_url, redir_srv) = spawn_mock_server(1, move |_, _, stream| {
            let header = format!(
                "HTTP/1.1 302 Found\r\nLocation: {target_clone}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(header.as_bytes()).unwrap();
        });
        let got = download_with(
            &redir_url,
            &expected_hash,
            false,
            1024,
            |_| (ureq::AgentBuilder::new(), None),
            |_| {},
        )
        .unwrap();
        assert_eq!(got, payload);
        redir_srv.join().unwrap();
        target_srv.join().unwrap();

        let (bad_redir_url, bad_srv) = spawn_mock_server(1, move |_, _, stream| {
            stream
                .write_all(b"HTTP/1.1 302 Found\r\nLocation: https://evil.example/pkg.exe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let err = download_with(
            &bad_redir_url,
            &expected_hash,
            false,
            1024,
            |_| (ureq::AgentBuilder::new(), None),
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("白名单"), "{err}");
        bad_srv.join().unwrap();
    }

    #[test]
    fn user_agent_uses_trimmed_override_or_falls_back_to_pkg_version() {
        assert_eq!(
            format_user_agent(Some(" 0.3.4-beta.1 ")),
            "KiteMail/0.3.4-beta.1"
        );
        assert_eq!(
            format_user_agent(Some("   ")),
            concat!("KiteMail/", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            format_user_agent(None),
            concat!("KiteMail/", env!("CARGO_PKG_VERSION"))
        );

        let ua = user_agent();
        assert_eq!(ua, format_user_agent(option_env!("KITEMAIL_VERSION")));
        assert!(ua.starts_with("KiteMail/"));
    }
}
