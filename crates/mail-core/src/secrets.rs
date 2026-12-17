//! Credential storage backed by Windows Credential Manager via `keyring`.
//!
//! All keyring operations run serially on a dedicated background thread so a
//! save followed immediately by a read or delete is never reordered.

use std::path::{Component, Path, Prefix};
use std::sync::mpsc;
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

const DEFAULT_SERVICE_NAME: &str = "KiteMail.Windows";
const MAX_CREDENTIAL_BLOB_BYTES: usize = 2560;
const CHUNK_SIZE_BYTES: usize = 2400;
const CHUNK_MANIFEST_V1_LEGACY_PREFIX: &str = "__kitemail_chunks_v1__:";
const CHUNK_MANIFEST_V1_PREFIX: &str = "kitemail-chunked-v1:";
const CHUNK_MANIFEST_V2_PREFIX: &str = "kitemail-chunked-v2:";
const MAX_CREDENTIAL_CHUNKS: usize = 32;

pub(crate) fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` points to a valid mutable byte in the slice; volatile write
        // prevents the compiler from eliminating secret wiping as a dead store.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn zeroize_string(s: &mut String) {
    // SAFETY: writing `0u8` (valid UTF-8 NUL) over the buffer preserves UTF-8 validity
    // before `clear()` resets length to 0.
    unsafe { zeroize_bytes(s.as_bytes_mut()) };
    s.clear();
}

/// 词法规范化路径（解析相对路径、折叠 `.`/`..`、剥离 `\\?\` 前缀并统一小写），
/// 确保目录创建前后对同一路径计算出的指纹完全一致。
pub(crate) fn normalize_path_lexically(path: &Path) -> String {
    let abs = if path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };

    let mut prefix_part = String::new();
    let mut has_root = false;
    let mut segments: Vec<String> = Vec::new();

    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => {
                prefix_part = match p.kind() {
                    Prefix::VerbatimDisk(d) | Prefix::Disk(d) => {
                        format!("{}:", (d as char).to_ascii_lowercase())
                    }
                    Prefix::VerbatimUNC(server, share) | Prefix::UNC(server, share) => {
                        format!(
                            "\\\\{}\\{}",
                            server.to_string_lossy().to_ascii_lowercase(),
                            share.to_string_lossy().to_ascii_lowercase()
                        )
                    }
                    Prefix::Verbatim(s) | Prefix::DeviceNS(s) => {
                        let raw = s.to_string_lossy().to_ascii_lowercase();
                        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
                    }
                };
            }
            Component::RootDir => {
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                segments.pop();
            }
            Component::Normal(seg) => {
                segments.push(seg.to_string_lossy().to_ascii_lowercase());
            }
        }
    }

    let mut out = prefix_part;
    if has_root {
        out.push('\\');
    }
    out.push_str(&segments.join("\\"));
    out
}

/// 根据配置目录和自定义隔离标志推导 Windows 凭据管理器命名空间。
/// 安装版与便携版在同一台电脑上共享 `KiteMail.Windows` 命名空间，仅在显式指定自定义 `KITEMAIL_DATA_DIR` 时附加目录指纹隔离。
pub fn resolve_service_name_for(data_dir: &Path, isolated: bool) -> String {
    if !isolated {
        return DEFAULT_SERVICE_NAME.to_string();
    }
    let normalized = normalize_path_lexically(data_dir);
    let digest = Sha256::digest(normalized.as_bytes());
    let hex12: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{DEFAULT_SERVICE_NAME}.Portable.{hex12}")
}

pub(crate) fn current_service_name() -> String {
    if cfg!(test) {
        return format!("{DEFAULT_SERVICE_NAME}.Test.{}", std::process::id());
    }
    let has_env_override = std::env::var_os("KITEMAIL_DATA_DIR").is_some_and(|v| !v.is_empty());
    resolve_service_name_for(&crate::config::data_dir(), has_env_override)
}

type KeyringJob = Box<dyn FnOnce() + Send>;

fn keyring_sender() -> Option<&'static mpsc::Sender<KeyringJob>> {
    static SENDER: OnceLock<Option<mpsc::Sender<KeyringJob>>> = OnceLock::new();
    SENDER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<KeyringJob>();
            std::thread::Builder::new()
                .name("kitemail-win-keyring".to_string())
                .spawn(move || {
                    for job in rx {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

pub(crate) fn run_on_keyring_thread<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let Some(sender) = keyring_sender() else {
        return Err("无法启动系统凭据访问线程".to_string());
    };
    let (tx, rx) = mpsc::sync_channel(1);
    sender
        .send(Box::new(move || {
            let _ = tx.send(job());
        }))
        .map_err(|_| "系统凭据访问线程已停止".to_string())?;
    rx.recv()
        .map_err(|_| "系统凭据访问未返回结果".to_string())?
}

fn imap_entry_name(account_id: u32) -> String {
    format!("account-{account_id}-imap")
}

fn smtp_entry_name(account_id: u32) -> String {
    format!("account-{account_id}-smtp")
}

fn oauth_refresh_entry_name(account_id: u32) -> String {
    format!("account-{account_id}-oauth-refresh")
}

/// 规范化用于 Windows 凭据键名的邮箱地址（去首尾空白并转小写）。
pub fn normalize_credential_email(email: &str) -> String {
    email.trim().to_ascii_lowercase()
}

fn email_imap_entry_name(email: &str) -> Option<String> {
    let norm = normalize_credential_email(email);
    (!norm.is_empty()).then(|| format!("email-{norm}-imap"))
}

fn email_smtp_entry_name(email: &str) -> Option<String> {
    let norm = normalize_credential_email(email);
    (!norm.is_empty()).then(|| format!("email-{norm}-smtp"))
}

fn email_oauth_refresh_entry_name(email: &str) -> Option<String> {
    let norm = normalize_credential_email(email);
    (!norm.is_empty()).then(|| format!("email-{norm}-oauth-refresh"))
}

fn chunk_entry_key(key: &str, index: usize) -> String {
    format!("{key}#chunk-{index}")
}

fn chunk_v2_entry_key(key: &str, generation: u64, index: usize) -> String {
    format!("{key}#g{generation}#chunk-{index}")
}

fn starts_with_chunk_manifest_prefix(secret: &str) -> bool {
    secret.starts_with(CHUNK_MANIFEST_V2_PREFIX)
        || secret.starts_with(CHUNK_MANIFEST_V1_LEGACY_PREFIX)
        || secret.starts_with(CHUNK_MANIFEST_V1_PREFIX)
}

fn decode_utf16le_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    let decoded = String::from_utf16(&units).ok();
    for u in &mut units {
        // SAFETY: `u` points to a valid mutable `u16` in `units`; volatile write prevents dead-store removal.
        unsafe { std::ptr::write_volatile(u, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    decoded
}

/// 纯函数探测并解码凭据字节：区分 UTF-8（现行 `set_secret`）与旧版 `set_password` 写入的 UTF-16LE。
/// 返回 `Some(decoded)` 表示可直接从 `bytes` 解出，返回 `None` 时由调用方回退 `entry.get_password()`。
fn try_decode_secret_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    let is_even = bytes.len().is_multiple_of(2);
    // 旧版 `set_password` 写入 UTF-16LE：
    // 1) ASCII / U+00xx..U+07xx 含 0x00；
    // 2) U+0080..=U+1FFF（如西里尔/希腊/阿拉伯）与低字节 < 0x20 的 CJK（如“丁/三/上/不”）含控制字节；
    // 3) 其余纯非 ASCII UTF-16LE（如“测试”“密码”）通常不是合法 UTF-8。
    let has_utf16_control = bytes.iter().any(|&b| b < 0x20 || b == 0x7F);
    let invalid_utf8 = std::str::from_utf8(bytes).is_err();
    if is_even && (bytes.contains(&0) || has_utf16_control || invalid_utf8) {
        if let Some(decoded) = decode_utf16le_bytes(bytes) {
            return Some(decoded);
        }
    }
    if !invalid_utf8 {
        return std::str::from_utf8(bytes).ok().map(str::to_string);
    }
    None
}

fn decode_credential_bytes(
    entry: &keyring::Entry,
    mut bytes: Vec<u8>,
    read_err_prefix: &str,
) -> Result<String, String> {
    let decoded = try_decode_secret_bytes(&bytes);
    zeroize_bytes(&mut bytes);
    if let Some(val) = decoded {
        return Ok(val);
    }
    entry
        .get_password()
        .map_err(|e| format!("{read_err_prefix}: {e}"))
}

fn read_single_entry_optional(
    service_name: &str,
    key: &str,
    kind: &str,
    read_err_prefix: &str,
) -> Result<Option<String>, String> {
    let entry = keyring::Entry::new(service_name, key)
        .map_err(|e| format!("初始化 {kind} 凭据项失败: {e}"))?;
    match entry.get_secret() {
        Ok(bytes) => decode_credential_bytes(&entry, bytes, read_err_prefix).map(Some),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("{read_err_prefix}: {e}")),
    }
}

enum ChunkManifest<'a> {
    V1 {
        count: usize,
        expected_hex: &'a str,
    },
    V2 {
        generation: u64,
        count: usize,
        expected_hex: &'a str,
    },
}

fn is_valid_manifest_count_and_sha(count_str: &str, expected_hex: &str) -> Option<usize> {
    let count: usize = count_str.parse().ok()?;
    if count == 0
        || count > MAX_CREDENTIAL_CHUNKS
        || expected_hex.len() != 64
        || !expected_hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(count)
}

fn parse_chunk_manifest(raw: &str) -> Option<ChunkManifest<'_>> {
    if let Some(rest) = raw.strip_prefix(CHUNK_MANIFEST_V2_PREFIX) {
        let (gen_str, tail) = rest.split_once(':')?;
        let generation: u64 = gen_str.parse().ok()?;
        if generation == 0 {
            return None;
        }
        let (count_str, expected_hex) = tail.split_once(':')?;
        let count = is_valid_manifest_count_and_sha(count_str, expected_hex)?;
        return Some(ChunkManifest::V2 {
            generation,
            count,
            expected_hex,
        });
    }
    let rest = raw
        .strip_prefix(CHUNK_MANIFEST_V1_LEGACY_PREFIX)
        .or_else(|| raw.strip_prefix(CHUNK_MANIFEST_V1_PREFIX))?;
    let (count_str, expected_hex) = rest.split_once(':')?;
    let count = is_valid_manifest_count_and_sha(count_str, expected_hex)?;
    Some(ChunkManifest::V1 {
        count,
        expected_hex,
    })
}

fn assemble_chunks<F>(count: usize, expected_hex: &str, mut read_chunk: F) -> Result<String, String>
where
    F: FnMut(usize) -> Result<Vec<u8>, String>,
{
    let mut assembled = Vec::new();
    for idx in 0..count {
        let mut chunk = read_chunk(idx)?;
        assembled.extend_from_slice(&chunk);
        zeroize_bytes(&mut chunk);
    }
    let actual_hex: String = Sha256::digest(&assembled)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual_hex != expected_hex {
        zeroize_bytes(&mut assembled);
        return Err("分片凭据完整性校验失败".to_string());
    }
    match String::from_utf8(assembled) {
        Ok(val) => Ok(val),
        Err(err) => {
            let mut raw = err.into_bytes();
            zeroize_bytes(&mut raw);
            Err("分片凭据编码无效".to_string())
        }
    }
}

pub(crate) fn read_entry_optional(
    service_name: &str,
    key: &str,
    kind: &str,
    read_err_prefix: &str,
) -> Result<Option<String>, String> {
    let Some(raw) = read_single_entry_optional(service_name, key, kind, read_err_prefix)? else {
        return Ok(None);
    };
    if let Some(manifest) = parse_chunk_manifest(&raw) {
        let (count, expected_hex, generation) = match manifest {
            ChunkManifest::V1 {
                count,
                expected_hex,
            } => (count, expected_hex, None),
            ChunkManifest::V2 {
                generation,
                count,
                expected_hex,
            } => (count, expected_hex, Some(generation)),
        };
        let assembled = assemble_chunks(count, expected_hex, |idx| {
            let ckey = match generation {
                Some(gen_id) => chunk_v2_entry_key(key, gen_id, idx),
                None => chunk_entry_key(key, idx),
            };
            let centry = keyring::Entry::new(service_name, &ckey)
                .map_err(|e| format!("初始化 {kind} 分片凭据项失败: {e}"))?;
            centry
                .get_secret()
                .map_err(|e| format!("{read_err_prefix}: {e}"))
        })?;
        return Ok(Some(assembled));
    }
    Ok(Some(raw))
}

fn delete_chunk_entries_with(
    service_name: &str,
    start: usize,
    mut key_for: impl FnMut(usize) -> String,
) -> Result<(), String> {
    for idx in start..MAX_CREDENTIAL_CHUNKS {
        let ckey = key_for(idx);
        let entry = keyring::Entry::new(service_name, &ckey)
            .map_err(|e| format!("初始化分片凭据项失败: {e}"))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => continue,
            Err(e) => return Err(format!("删除分片凭据失败: {e}")),
        }
    }
    Ok(())
}

fn delete_chunk_entries_from(service_name: &str, key: &str, start: usize) -> Result<(), String> {
    delete_chunk_entries_with(service_name, start, |idx| chunk_entry_key(key, idx))
}

fn delete_v2_chunk_entries_from(
    service_name: &str,
    key: &str,
    generation: u64,
    start: usize,
) -> Result<(), String> {
    delete_chunk_entries_with(service_name, start, |idx| {
        chunk_v2_entry_key(key, generation, idx)
    })
}

fn next_chunk_generation(old_gen: Option<u64>) -> u64 {
    let mut buf = [0u8; 8];
    if getrandom::getrandom(&mut buf).is_ok() {
        let candidate = u64::from_le_bytes(buf);
        if candidate != 0 && Some(candidate) != old_gen {
            return candidate;
        }
    }
    match old_gen {
        Some(u64::MAX) | None => 1,
        Some(g) => g + 1,
    }
}

pub(crate) fn write_entry(
    service_name: &str,
    key: &str,
    secret: &str,
    kind: &str,
    write_err_prefix: &str,
) -> Result<(), String> {
    let old_chunk_gen = read_single_entry_optional(service_name, key, kind, write_err_prefix)
        .ok()
        .flatten()
        .and_then(|raw| match parse_chunk_manifest(&raw) {
            Some(ChunkManifest::V2 { generation, .. }) => Some(Some(generation)),
            Some(ChunkManifest::V1 { .. }) => Some(None),
            None => None,
        });

    let bytes = secret.as_bytes();
    let entry = keyring::Entry::new(service_name, key)
        .map_err(|e| format!("初始化 {kind} 凭据项失败: {e}"))?;
    if bytes.len() <= MAX_CREDENTIAL_BLOB_BYTES && !starts_with_chunk_manifest_prefix(secret) {
        entry
            .set_secret(bytes)
            .map_err(|e| format!("{write_err_prefix}: {e}"))?;
        match old_chunk_gen {
            Some(Some(old_gen)) => delete_v2_chunk_entries_from(service_name, key, old_gen, 0)?,
            Some(None) => delete_chunk_entries_from(service_name, key, 0)?,
            None => {}
        }
        return Ok(());
    }

    let chunks: Vec<&[u8]> = bytes.chunks(CHUNK_SIZE_BYTES).collect();
    if chunks.len() > MAX_CREDENTIAL_CHUNKS {
        return Err(format!("{write_err_prefix}: 凭据长度超出最大分片限制"));
    }
    let old_v2_gen = old_chunk_gen.flatten();
    let new_gen = next_chunk_generation(old_v2_gen);

    let rollback_new_chunks = |written_count: usize| {
        for rollback in 0..written_count {
            if let Ok(re) =
                keyring::Entry::new(service_name, &chunk_v2_entry_key(key, new_gen, rollback))
            {
                let _ = re.delete_credential();
            }
        }
    };

    for (idx, chunk) in chunks.iter().enumerate() {
        let ckey = chunk_v2_entry_key(key, new_gen, idx);
        let centry = keyring::Entry::new(service_name, &ckey)
            .map_err(|e| format!("初始化 {kind} 分片凭据项失败: {e}"))?;
        if let Err(e) = centry.set_secret(chunk) {
            rollback_new_chunks(idx);
            return Err(format!("{write_err_prefix}: {e}"));
        }
    }
    let sha256_hex: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let manifest = format!(
        "{CHUNK_MANIFEST_V2_PREFIX}{new_gen}:{}:{sha256_hex}",
        chunks.len()
    );
    if let Err(e) = entry.set_secret(manifest.as_bytes()) {
        rollback_new_chunks(chunks.len());
        return Err(format!("{write_err_prefix}: {e}"));
    }

    match old_chunk_gen {
        Some(Some(old_gen)) => delete_v2_chunk_entries_from(service_name, key, old_gen, 0)?,
        Some(None) => delete_chunk_entries_from(service_name, key, 0)?,
        None => {}
    }
    Ok(())
}

fn delete_entry(service_name: &str, key: &str) -> Result<(), String> {
    let old_v2_gen = read_single_entry_optional(service_name, key, "凭据", "读取凭据失败")
        .ok()
        .flatten()
        .and_then(|raw| match parse_chunk_manifest(&raw) {
            Some(ChunkManifest::V2 { generation, .. }) => Some(generation),
            _ => None,
        });
    let entry =
        keyring::Entry::new(service_name, key).map_err(|e| format!("初始化凭据项失败: {e}"))?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {}
        Err(e) => return Err(format!("删除凭据失败: {e}")),
    }
    if let Some(old_gen) = old_v2_gen {
        delete_v2_chunk_entries_from(service_name, key, old_gen, 0)?;
    }
    delete_chunk_entries_from(service_name, key, 0)
}

/// Secrets associated with one mail account.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct AccountSecrets {
    pub imap_password: String,
    pub smtp_password: Option<String>,
}

impl Drop for AccountSecrets {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl std::fmt::Debug for AccountSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSecrets")
            .field("imap_password", &"[REDACTED]")
            .field(
                "smtp_password",
                &self.smtp_password.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl AccountSecrets {
    /// 显式使用易失性写零擦除内存中的密码缓冲。
    pub fn zeroize(&mut self) {
        zeroize_string(&mut self.imap_password);
        if let Some(ref mut smtp) = self.smtp_password {
            zeroize_string(smtp);
        }
    }
}

/// 按邮箱地址优先（为空时回退账号 ID）保存 IMAP（及可选独立 SMTP）凭据到 Windows 凭据管理器。
pub fn save_account_secrets_for(
    account_id: u32,
    email: &str,
    secrets: AccountSecrets,
) -> Result<(), String> {
    let service_name = current_service_name();
    let imap_key = email_imap_entry_name(email).unwrap_or_else(|| imap_entry_name(account_id));
    let smtp_key = email_smtp_entry_name(email).unwrap_or_else(|| smtp_entry_name(account_id));
    run_on_keyring_thread(move || {
        write_entry(
            &service_name,
            &imap_key,
            &secrets.imap_password,
            "IMAP",
            "保存 IMAP 授权码失败",
        )?;
        match secrets.smtp_password.as_deref() {
            Some(pwd) if !pwd.is_empty() => {
                write_entry(
                    &service_name,
                    &smtp_key,
                    pwd,
                    "SMTP",
                    "保存 SMTP 授权码失败",
                )?;
            }
            _ => delete_entry(&service_name, &smtp_key)?,
        }
        Ok(())
    })
}

/// Detect orphaned keys without migrating, modifying, or exposing their values.
pub fn has_account_credentials(account_id: u32, email: &str) -> Result<bool, String> {
    let mut keys = vec![
        imap_entry_name(account_id),
        smtp_entry_name(account_id),
        oauth_refresh_entry_name(account_id),
    ];
    keys.extend(
        [
            email_imap_entry_name(email),
            email_smtp_entry_name(email),
            email_oauth_refresh_entry_name(email),
        ]
        .into_iter()
        .flatten(),
    );
    keys.push(bound_key(email, "password"));
    keys.push(bound_key(email, "oauth"));
    let service_name = current_service_name();
    run_on_keyring_thread(move || {
        for key in keys {
            if read_entry_optional(&service_name, &key, "账号", "读取账号凭据失败")?.is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

pub fn has_legacy_account_credentials(account_id: u32) -> Result<bool, String> {
    let keys = [
        imap_entry_name(account_id),
        smtp_entry_name(account_id),
        oauth_refresh_entry_name(account_id),
    ];
    let service_name = current_service_name();
    run_on_keyring_thread(move || {
        for key in keys {
            if read_entry_optional(&service_name, &key, "账号", "读取账号凭据失败")?.is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

fn credential_config_dir() -> std::path::PathBuf {
    if cfg!(test) {
        std::env::temp_dir().join(format!("kitemail-credential-test-{}", std::process::id()))
    } else {
        crate::config::data_dir()
    }
}

fn endpoint_fingerprint(account: &crate::config::AccountConfig) -> Result<String, String> {
    if account.auth_backend == crate::config::AuthBackend::Jmap {
        let fields = (
            normalize_credential_email(&account.email),
            &account.auth_backend,
            account.jmap_url.trim().to_ascii_lowercase(),
            account.jmap_username.trim(),
        );
        let encoded = serde_json::to_vec(&fields).map_err(|e| format!("生成凭据绑定失败: {e}"))?;
        return Ok(format!("{:x}", Sha256::digest(encoded)));
    }
    let fields = (
        normalize_credential_email(&account.email),
        &account.auth_backend,
        crate::config::normalized_oauth_client_id(account),
        account.imap_host.trim().to_ascii_lowercase(),
        account.imap_port,
        &account.imap_security,
        account.imap_username.trim(),
        account.smtp_host.trim().to_ascii_lowercase(),
        account.smtp_port,
        &account.smtp_security,
        account.smtp_username.trim(),
        account.smtp_separate_credentials,
    );
    let encoded = serde_json::to_vec(&fields).map_err(|e| format!("生成凭据绑定失败: {e}"))?;
    Ok(format!("{:x}", Sha256::digest(encoded)))
}

fn legacy_v1_endpoint_fingerprint(
    account: &crate::config::AccountConfig,
) -> Result<String, String> {
    let fields = (
        normalize_credential_email(&account.email),
        &account.auth_backend,
        &account.oauth_client_id,
        account.imap_host.to_ascii_lowercase(),
        account.imap_port,
        &account.imap_security,
        &account.imap_username,
        account.smtp_host.to_ascii_lowercase(),
        account.smtp_port,
        &account.smtp_security,
        &account.smtp_username,
        account.smtp_separate_credentials,
    );
    let encoded = serde_json::to_vec(&fields).map_err(|e| format!("生成凭据绑定失败: {e}"))?;
    Ok(format!("{:x}", Sha256::digest(encoded)))
}

fn accepted_endpoint_fingerprints(
    account: &crate::config::AccountConfig,
) -> Result<Vec<String>, String> {
    let mut accepted = vec![endpoint_fingerprint(account)?];
    let legacy = legacy_v1_endpoint_fingerprint(account)?;
    if !accepted.contains(&legacy) {
        accepted.push(legacy);
    }
    if account.auth_backend == crate::config::AuthBackend::MicrosoftGraphOAuth2
        && account.oauth_client_id.trim() == crate::oauth::DEFAULT_MICROSOFT_CLIENT_ID
    {
        let mut legacy_empty = account.clone();
        legacy_empty.oauth_client_id.clear();
        let legacy_empty_fp = legacy_v1_endpoint_fingerprint(&legacy_empty)?;
        if !accepted.contains(&legacy_empty_fp) {
            accepted.push(legacy_empty_fp);
        }
    }
    Ok(accepted)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct BoundCredential<T> {
    endpoint: String,
    secret: T,
}

#[derive(serde::Deserialize)]
struct BoundCredentialHeader {
    endpoint: String,
}

fn bound_key(email: &str, kind: &str) -> String {
    format!(
        "email-{}-bound-{kind}-v1",
        normalize_credential_email(email)
    )
}

fn has_conflicting_bound_in(
    service: &str,
    email: &str,
    accepted_endpoints: &[String],
) -> Result<bool, String> {
    if normalize_credential_email(email).is_empty() {
        return Ok(false);
    }
    for kind in ["password", "oauth"] {
        if let Some(raw) = read_entry_optional(
            service,
            &bound_key(email, kind),
            "绑定凭据",
            "读取绑定凭据失败",
        )? {
            let Ok(parsed) = serde_json::from_str::<BoundCredentialHeader>(&raw) else {
                return Ok(true);
            };
            if !accepted_endpoints.contains(&parsed.endpoint) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Return whether the keyring already holds a bound credential for `account.email`
/// whose endpoint does not match `account`, or is malformed. Legacy unbound entries
/// are ignored because they are never read or migrated.
pub fn has_conflicting_bound_credentials(
    account: &crate::config::AccountConfig,
) -> Result<bool, String> {
    if normalize_credential_email(&account.email).is_empty() {
        return Ok(false);
    }
    let accepted = accepted_endpoint_fingerprints(account)?;
    let service = current_service_name();
    let email = account.email.clone();
    run_on_keyring_thread(move || has_conflicting_bound_in(&service, &email, &accepted))
}

fn write_bound<T: serde::Serialize>(
    service: &str,
    account: &crate::config::AccountConfig,
    kind: &str,
    secret: T,
) -> Result<(), String> {
    if normalize_credential_email(&account.email).is_empty() {
        return Err("邮箱地址为空，无法绑定凭据".into());
    }
    let mut value = serde_json::to_string(&BoundCredential {
        endpoint: endpoint_fingerprint(account)?,
        secret,
    })
    .map_err(|e| format!("生成绑定凭据失败: {e}"))?;
    let res = write_entry(
        service,
        &bound_key(&account.email, kind),
        &value,
        "绑定凭据",
        "保存绑定凭据失败",
    );
    zeroize_string(&mut value);
    res
}

fn read_bound<T: serde::de::DeserializeOwned>(
    service: &str,
    account: &crate::config::AccountConfig,
    kind: &str,
) -> Result<T, String> {
    let mut value = read_entry_optional(
        service,
        &bound_key(&account.email, kind),
        "绑定凭据",
        "读取绑定凭据失败",
    )?
    .ok_or_else(|| "凭据未绑定当前服务器，请重新输入凭据或重新授权".to_string())?;
    let parsed: Result<BoundCredential<T>, _> = serde_json::from_str(&value);
    zeroize_string(&mut value);
    let bound = parsed.map_err(|_| "绑定凭据损坏，请重新输入凭据或重新授权".to_string())?;
    let accepted = accepted_endpoint_fingerprints(account)?;
    if !accepted.contains(&bound.endpoint) {
        return Err("凭据与当前连接端点不匹配，请重新输入凭据或重新授权".into());
    }
    Ok(bound.secret)
}

fn rotate_bound_oauth_in(
    service: &str,
    account: &crate::config::AccountConfig,
    previous: &str,
    token: &str,
) -> Result<(), String> {
    let key = bound_key(&account.email, "oauth");
    let mut old_value = read_entry_optional(service, &key, "绑定凭据", "读取绑定凭据失败")?
        .ok_or_else(|| "凭据未绑定当前服务器，请重新输入凭据或重新授权".to_string())?;
    let parsed: Result<BoundCredential<String>, _> = serde_json::from_str(&old_value);
    zeroize_string(&mut old_value);
    let mut bound = parsed.map_err(|_| "绑定凭据损坏，请重新输入凭据或重新授权".to_string())?;
    if !accepted_endpoint_fingerprints(account)?.contains(&bound.endpoint)
        || bound.secret != previous
    {
        zeroize_string(&mut bound.secret);
        return Err("凭据已更改或与当前连接端点不匹配，请重新授权".into());
    }
    zeroize_string(&mut bound.secret);
    bound.secret = token.to_string();
    let serialized = serde_json::to_string(&bound).map_err(|e| format!("生成绑定凭据失败: {e}"));
    zeroize_string(&mut bound.secret);
    let mut value = serialized?;
    let res = write_entry(service, &key, &value, "绑定凭据", "保存绑定凭据失败");
    zeroize_string(&mut value);
    res
}

pub fn rotate_bound_oauth_token_in(
    data_dir: Option<&Path>,
    account: &crate::config::AccountConfig,
    previous: &str,
    token: &str,
) -> Result<(), String> {
    let default_dir;
    let dir = match data_dir {
        Some(dir) => dir,
        None => {
            default_dir = credential_config_dir();
            &default_dir
        }
    };
    validate_account_config_in(dir, account)?;
    let service = current_service_name();
    let account = account.clone();
    let mut previous = previous.to_string();
    let mut token = token.to_string();
    run_on_keyring_thread(move || {
        let res = rotate_bound_oauth_in(&service, &account, &previous, &token);
        zeroize_string(&mut previous);
        zeroize_string(&mut token);
        res
    })
}

fn validate_account_config_in(
    dir: &Path,
    account: &crate::config::AccountConfig,
) -> Result<(), String> {
    let saved = crate::config::load_accounts_in(dir)?
        .into_iter()
        .find(|a| a.id == account.id)
        .ok_or_else(|| "账号配置不存在，请重新输入凭据或重新授权".to_string())?;
    if endpoint_fingerprint(&saved)? != endpoint_fingerprint(account)? {
        return Err("账号配置与连接端点不匹配".into());
    }
    crate::config::validate_shared_credential_endpoint(dir, account)
}

pub fn save_bound_account_secrets(
    account: &crate::config::AccountConfig,
    secrets: AccountSecrets,
) -> Result<(), String> {
    let service = current_service_name();
    let account = account.clone();
    run_on_keyring_thread(move || write_bound(&service, &account, "password", secrets))
}

pub fn load_account_secrets_for_config_in(
    data_dir: &Path,
    account: &crate::config::AccountConfig,
) -> Result<AccountSecrets, String> {
    validate_account_config_in(data_dir, account)?;
    let service = current_service_name();
    let account = account.clone();
    run_on_keyring_thread(move || read_bound(&service, &account, "password"))
}

pub fn load_account_secrets_for_config(
    account: &crate::config::AccountConfig,
) -> Result<AccountSecrets, String> {
    load_account_secrets_for_config_in(&credential_config_dir(), account)
}

pub fn save_bound_oauth_token(
    account: &crate::config::AccountConfig,
    token: String,
) -> Result<(), String> {
    let service = current_service_name();
    let account = account.clone();
    run_on_keyring_thread(move || write_bound(&service, &account, "oauth", token))
}

pub fn load_bound_oauth_token_in(
    data_dir: &Path,
    account: &crate::config::AccountConfig,
) -> Result<String, String> {
    validate_account_config_in(data_dir, account)?;
    let service = current_service_name();
    let account = account.clone();
    run_on_keyring_thread(move || read_bound(&service, &account, "oauth"))
}

pub fn load_bound_oauth_token(account: &crate::config::AccountConfig) -> Result<String, String> {
    load_bound_oauth_token_in(&credential_config_dir(), account)
}

/// 按邮箱地址优先读取 IMAP（及可选独立 SMTP）凭据；若新邮箱键尚不存在，则回退读取旧版 `account-{id}-*` 并懒镜像到邮箱键。
pub fn load_account_secrets_for(_account_id: u32, _email: &str) -> Result<AccountSecrets, String> {
    Err("读取凭据需要完整账号配置，请重新输入凭据".into())
}

/// 选择性删除账号关联的凭据项：可分别控制是否删除邮箱键 `email-{lower_email}-*` 与旧版 `account-{id}-*`。
pub fn delete_account_secrets_selective(
    account_id: u32,
    email: &str,
    delete_email_keys: bool,
    delete_legacy_id_keys: bool,
) -> Result<(), String> {
    let mut keys = Vec::new();
    if delete_legacy_id_keys {
        keys.push(imap_entry_name(account_id));
        keys.push(smtp_entry_name(account_id));
        keys.push(oauth_refresh_entry_name(account_id));
    }
    if delete_email_keys {
        keys.push(bound_key(email, "password"));
        keys.push(bound_key(email, "oauth"));
        if let Some(k) = email_imap_entry_name(email) {
            keys.push(k);
        }
        if let Some(k) = email_smtp_entry_name(email) {
            keys.push(k);
        }
        if let Some(k) = email_oauth_refresh_entry_name(email) {
            keys.push(k);
        }
    }
    if keys.is_empty() {
        return Ok(());
    }
    let service_name = current_service_name();
    run_on_keyring_thread(move || {
        for key in &keys {
            delete_entry(&service_name, key)?;
        }
        Ok(())
    })
}

/// 删除指定账号关联的旧版 `account-{id}-*` 及邮箱键 `email-{lower_email}-*` 凭据。
pub fn delete_account_secrets_for(account_id: u32, email: &str) -> Result<(), String> {
    delete_account_secrets_selective(account_id, email, true, true)
}

/// 保存 OAuth2 刷新令牌到主键（优先邮箱键），并静默同步所有“已存在且与主键不同”的旧版 `account-{id}-oauth-refresh` 键。
pub fn save_oauth_refresh_token_and_sync_legacy(
    account_id: u32,
    email: &str,
    legacy_ids_to_sync: &[u32],
    refresh_token: String,
) -> Result<(), String> {
    let service_name = current_service_name();
    let primary_key = email_oauth_refresh_entry_name(email)
        .unwrap_or_else(|| oauth_refresh_entry_name(account_id));
    let mut seen = std::collections::HashSet::new();
    let mut legacy_keys = Vec::new();
    for &lid in legacy_ids_to_sync {
        if !seen.insert(lid) {
            continue;
        }
        let lkey = oauth_refresh_entry_name(lid);
        if lkey != primary_key {
            legacy_keys.push(lkey);
        }
    }

    run_on_keyring_thread(move || {
        write_entry(
            &service_name,
            &primary_key,
            &refresh_token,
            "OAuth",
            "保存 OAuth 刷新令牌失败",
        )?;
        for lkey in &legacy_keys {
            if let Ok(Some(_)) =
                read_entry_optional(&service_name, lkey, "OAuth", "读取旧版 OAuth 刷新令牌失败")
            {
                let _ = write_entry(
                    &service_name,
                    lkey,
                    &refresh_token,
                    "OAuth",
                    "同步旧版 OAuth 刷新令牌失败",
                );
            }
        }
        Ok(())
    })
}

/// 按邮箱地址优先保存 OAuth2 刷新令牌（邮箱为空时回退账号 ID）。
pub fn save_oauth_refresh_token_for(
    account_id: u32,
    email: &str,
    refresh_token: String,
) -> Result<(), String> {
    save_oauth_refresh_token_and_sync_legacy(account_id, email, &[], refresh_token)
}

/// 依次读取给定无冲突 `legacy_ids` 对应的旧版 `account-{id}-oauth-refresh`，跳过空值及与 `already_tried` 相同或重复的令牌。
pub fn load_distinct_legacy_oauth_refresh_tokens(
    legacy_ids: &[u32],
    already_tried: &str,
) -> Vec<String> {
    let mut seen_ids = std::collections::HashSet::new();
    let mut keys = Vec::new();
    for &lid in legacy_ids {
        if seen_ids.insert(lid) {
            keys.push(oauth_refresh_entry_name(lid));
        }
    }
    if keys.is_empty() {
        return Vec::new();
    }

    let service_name = current_service_name();
    let tried = already_tried.to_string();
    run_on_keyring_thread(move || {
        let mut seen_tokens = std::collections::HashSet::new();
        seen_tokens.insert(tried);
        let mut out = Vec::new();
        for key in &keys {
            if let Ok(Some(val)) =
                read_entry_optional(&service_name, key, "OAuth", "读取旧版 OAuth 刷新令牌失败")
            {
                if !val.is_empty() && seen_tokens.insert(val.clone()) {
                    out.push(val);
                }
            }
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// 按邮箱地址优先读取 OAuth2 刷新令牌；若新邮箱键尚不存在，则回退读取旧版 `account-{id}-oauth-refresh` 并懒镜像到邮箱键。
pub fn load_oauth_refresh_token_for(_account_id: u32, _email: &str) -> Result<String, String> {
    Err("读取 OAuth 凭据需要完整账号配置，请重新授权".into())
}

/// 将旧版 `account-{legacy_account_id}-*` 凭据一次性复制迁移到邮箱键 `email-{lower_email}-*`（不覆盖已有邮箱键，也不删除旧键）。
pub fn migrate_legacy_secret_to_email(_legacy_account_id: u32, _email: &str) -> Result<(), String> {
    Err("旧版凭据未绑定服务器，请重新输入凭据或重新授权".into())
}

/// Save IMAP (and optional separate SMTP) credentials in Windows Credential Manager.
pub fn save_account_secrets(account_id: u32, secrets: AccountSecrets) -> Result<(), String> {
    save_account_secrets_for(account_id, "", secrets)
}

/// Load IMAP (and optional separate SMTP) credentials from Windows Credential Manager.
pub fn load_account_secrets(account_id: u32) -> Result<AccountSecrets, String> {
    load_account_secrets_for(account_id, "")
}

/// Remove saved credentials for `account_id` from Windows Credential Manager.
pub fn delete_account_secrets(account_id: u32) -> Result<(), String> {
    delete_account_secrets_for(account_id, "")
}

/// Save an OAuth2 refresh token in Windows Credential Manager.
pub fn save_oauth_refresh_token(account_id: u32, refresh_token: String) -> Result<(), String> {
    save_oauth_refresh_token_for(account_id, "", refresh_token)
}

/// Load an OAuth2 refresh token from Windows Credential Manager.
pub fn load_oauth_refresh_token(account_id: u32) -> Result<String, String> {
    load_oauth_refresh_token_for(account_id, "")
}

const APP_LOCK_PASSCODE_KEY: &str = "app-lock-passcode-hash";
const MANUAL_PROXY_PASSWORD_KEY: &str = "manual-proxy-password";

/// 云存储账号（审计第 18 项）凭据键名：按云账号 ID 独立存取，
/// 与邮箱账号键空间隔离，删除云账号时同步删除。
fn cloud_entry_name(cloud_account_id: u32) -> String {
    format!("cloud-{cloud_account_id}-password")
}

fn cloud_bound_entry_name(cloud_account_id: u32) -> String {
    format!("cloud-{cloud_account_id}-bound-v1")
}

fn cloud_oauth_refresh_entry_name(cloud_account_id: u32) -> String {
    format!("cloud-{cloud_account_id}-oauth-refresh")
}

fn normalize_service_url_for_binding(server_url: &str) -> String {
    let trimmed = server_url.trim().trim_end_matches('/');
    if let Ok(parsed) = url::Url::parse(trimmed) {
        let scheme = parsed.scheme().to_ascii_lowercase();
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        let port = parsed
            .port_or_known_default()
            .map(|p| format!(":{p}"))
            .unwrap_or_default();
        let path = parsed.path().trim_end_matches('/');
        return format!("{scheme}://{host}{port}{path}");
    }
    trimmed.to_ascii_lowercase()
}

fn integration_endpoint_fingerprint(server_url: &str, username: &str) -> Result<String, String> {
    let fields = (
        normalize_service_url_for_binding(server_url),
        username.trim(),
    );
    let encoded = serde_json::to_vec(&fields).map_err(|e| format!("生成凭据绑定失败: {e}"))?;
    Ok(format!("{:x}", Sha256::digest(encoded)))
}

struct ServiceBinding<'a> {
    service_name: &'a str,
    bound_key: &'a str,
    legacy_key: &'a str,
    server_url: &'a str,
    username: &'a str,
    kind: &'a str,
    err_prefix: &'a str,
}

fn write_service_bound(binding: &ServiceBinding<'_>, secret: &str) -> Result<(), String> {
    if secret.is_empty() {
        delete_entry(binding.service_name, binding.bound_key)?;
        delete_entry(binding.service_name, binding.legacy_key)?;
        return Ok(());
    }
    let mut payload = serde_json::to_string(&BoundCredential {
        endpoint: integration_endpoint_fingerprint(binding.server_url, binding.username)?,
        secret: secret.to_string(),
    })
    .map_err(|e| format!("生成{}绑定凭据失败: {e}", binding.kind))?;
    let res = write_entry(
        binding.service_name,
        binding.bound_key,
        &payload,
        binding.kind,
        binding.err_prefix,
    );
    zeroize_string(&mut payload);
    res?;
    delete_entry(binding.service_name, binding.legacy_key)
}

fn read_service_bound(binding: &ServiceBinding<'_>) -> Result<Option<String>, String> {
    if let Some(mut raw) = read_entry_optional(
        binding.service_name,
        binding.bound_key,
        binding.kind,
        binding.err_prefix,
    )? {
        let parsed: Result<BoundCredential<String>, _> = serde_json::from_str(&raw);
        zeroize_string(&mut raw);
        let bound =
            parsed.map_err(|_| format!("{}绑定凭据已损坏，请重新输入密码", binding.kind))?;
        let expected = integration_endpoint_fingerprint(binding.server_url, binding.username)?;
        if bound.endpoint != expected {
            return Err(format!(
                "{}凭据与当前服务器地址或用户名不匹配，请重新输入密码",
                binding.kind
            ));
        }
        return Ok(Some(bound.secret));
    }
    if let Some(mut legacy) = read_entry_optional(
        binding.service_name,
        binding.legacy_key,
        binding.kind,
        binding.err_prefix,
    )? {
        zeroize_string(&mut legacy);
        return Err(format!(
            "{}旧版凭据未绑定当前服务器地址或用户名，请重新输入密码",
            binding.kind
        ));
    }
    Ok(None)
}

/// 保存云存储账号密码/应用密码到 Windows 凭据管理器（空密码视为清除）。
pub fn save_cloud_secret(cloud_account_id: u32, secret: &str) -> Result<(), String> {
    let service_name = current_service_name();
    let key = cloud_entry_name(cloud_account_id);
    let secret = secret.to_string();
    run_on_keyring_thread(move || {
        if secret.is_empty() {
            delete_entry(&service_name, &key)
        } else {
            write_entry(&service_name, &key, &secret, "云盘", "保存云盘账号密码失败")
        }
    })
}

/// 绑定 `(server_url, username)` 保存云存储账号密码/应用密码（空密码视为清除）。
pub fn save_cloud_secret_bound(
    cloud_account_id: u32,
    server_url: &str,
    username: &str,
    secret: &str,
) -> Result<(), String> {
    let service_name = current_service_name();
    let bound_key = cloud_bound_entry_name(cloud_account_id);
    let legacy_key = cloud_entry_name(cloud_account_id);
    let server_url = server_url.to_string();
    let username = username.to_string();
    let secret = secret.to_string();
    run_on_keyring_thread(move || {
        write_service_bound(
            &ServiceBinding {
                service_name: &service_name,
                bound_key: &bound_key,
                legacy_key: &legacy_key,
                server_url: &server_url,
                username: &username,
                kind: "云盘",
                err_prefix: "保存云盘账号密码失败",
            },
            &secret,
        )
    })
}

/// 读取云存储账号密码/应用密码；未配置时返回 `Ok(None)`。
pub fn load_cloud_secret(cloud_account_id: u32) -> Result<Option<String>, String> {
    let service_name = current_service_name();
    let key = cloud_entry_name(cloud_account_id);
    run_on_keyring_thread(move || {
        read_entry_optional(&service_name, &key, "云盘", "读取云盘账号密码失败")
    })
}

/// 按 `(server_url, username)` 校验绑定指纹读取云盘密码；仅存在旧版未绑定条目时失败关闭要求重新输入。
pub fn load_cloud_secret_bound(
    cloud_account_id: u32,
    server_url: &str,
    username: &str,
) -> Result<Option<String>, String> {
    let service_name = current_service_name();
    let bound_key = cloud_bound_entry_name(cloud_account_id);
    let legacy_key = cloud_entry_name(cloud_account_id);
    let server_url = server_url.to_string();
    let username = username.to_string();
    run_on_keyring_thread(move || {
        read_service_bound(&ServiceBinding {
            service_name: &service_name,
            bound_key: &bound_key,
            legacy_key: &legacy_key,
            server_url: &server_url,
            username: &username,
            kind: "云盘",
            err_prefix: "读取云盘账号密码失败",
        })
    })
}

/// 删除云存储账号密码/应用密码及 OAuth 刷新令牌（不存在时幂等返回 `Ok(())`）。
pub fn delete_cloud_secret(cloud_account_id: u32) -> Result<(), String> {
    let service_name = current_service_name();
    let key = cloud_entry_name(cloud_account_id);
    let bound_key = cloud_bound_entry_name(cloud_account_id);
    let oauth_key = cloud_oauth_refresh_entry_name(cloud_account_id);
    run_on_keyring_thread(move || {
        delete_entry(&service_name, &bound_key)?;
        delete_entry(&service_name, &key)?;
        delete_entry(&service_name, &oauth_key)
    })
}

/// 保存云存储账号的 OAuth 刷新令牌（空串视为幂等删除）。
pub fn save_cloud_oauth_refresh_token(
    cloud_account_id: u32,
    refresh_token: &str,
) -> Result<(), String> {
    let service_name = current_service_name();
    let key = cloud_oauth_refresh_entry_name(cloud_account_id);
    let mut token_owned = refresh_token.to_string();
    run_on_keyring_thread(move || {
        let res = if token_owned.is_empty() {
            delete_entry(&service_name, &key)
        } else {
            write_entry(
                &service_name,
                &key,
                &token_owned,
                "云盘 OAuth",
                "保存云盘 OAuth 刷新令牌失败",
            )
        };
        zeroize_string(&mut token_owned);
        res
    })
}

/// 读取云存储账号的 OAuth 刷新令牌；未配置时返回 `Ok(None)`。
pub fn load_cloud_oauth_refresh_token(cloud_account_id: u32) -> Result<Option<String>, String> {
    let service_name = current_service_name();
    let key = cloud_oauth_refresh_entry_name(cloud_account_id);
    run_on_keyring_thread(move || {
        read_entry_optional(
            &service_name,
            &key,
            "云盘 OAuth",
            "读取云盘 OAuth 刷新令牌失败",
        )
    })
}

/// 删除云存储账号的 OAuth 刷新令牌（不存在时幂等返回 `Ok(())`）。
pub fn delete_cloud_oauth_refresh_token(cloud_account_id: u32) -> Result<(), String> {
    let service_name = current_service_name();
    let key = cloud_oauth_refresh_entry_name(cloud_account_id);
    run_on_keyring_thread(move || delete_entry(&service_name, &key))
}

/// CardDAV 通讯录源（审计第 20 项）凭据键名：按来源 ID 独立存取，
/// 与邮箱账号 / 云盘 / 翻译引擎键空间隔离，删除来源时同步删除。
fn carddav_entry_name(source_id: u32) -> String {
    format!("carddav-{source_id}-password")
}

fn carddav_bound_entry_name(source_id: u32) -> String {
    format!("carddav-{source_id}-bound-v1")
}

/// 保存 CardDAV 来源密码/应用密码到 Windows 凭据管理器（空密码视为清除）。
pub fn save_carddav_secret(source_id: u32, secret: &str) -> Result<(), String> {
    let service_name = current_service_name();
    let key = carddav_entry_name(source_id);
    let secret = secret.to_string();
    run_on_keyring_thread(move || {
        if secret.is_empty() {
            delete_entry(&service_name, &key)
        } else {
            write_entry(
                &service_name,
                &key,
                &secret,
                "CardDAV",
                "保存 CardDAV 密码失败",
            )
        }
    })
}

/// 绑定 `(server_url, username)` 保存 CardDAV 来源密码/应用密码（空密码视为清除）。
pub fn save_carddav_secret_bound(
    source_id: u32,
    server_url: &str,
    username: &str,
    secret: &str,
) -> Result<(), String> {
    let service_name = current_service_name();
    let bound_key = carddav_bound_entry_name(source_id);
    let legacy_key = carddav_entry_name(source_id);
    let server_url = server_url.to_string();
    let username = username.to_string();
    let secret = secret.to_string();
    run_on_keyring_thread(move || {
        write_service_bound(
            &ServiceBinding {
                service_name: &service_name,
                bound_key: &bound_key,
                legacy_key: &legacy_key,
                server_url: &server_url,
                username: &username,
                kind: "CardDAV",
                err_prefix: "保存 CardDAV 密码失败",
            },
            &secret,
        )
    })
}

/// 读取 CardDAV 来源密码/应用密码；未配置时返回 `Ok(None)`。
pub fn load_carddav_secret(source_id: u32) -> Result<Option<String>, String> {
    let service_name = current_service_name();
    let key = carddav_entry_name(source_id);
    run_on_keyring_thread(move || {
        read_entry_optional(&service_name, &key, "CardDAV", "读取 CardDAV 密码失败")
    })
}

/// 按 `(server_url, username)` 校验绑定指纹读取 CardDAV 密码；仅存在旧版未绑定条目时失败关闭要求重新输入。
pub fn load_carddav_secret_bound(
    source_id: u32,
    server_url: &str,
    username: &str,
) -> Result<Option<String>, String> {
    let service_name = current_service_name();
    let bound_key = carddav_bound_entry_name(source_id);
    let legacy_key = carddav_entry_name(source_id);
    let server_url = server_url.to_string();
    let username = username.to_string();
    run_on_keyring_thread(move || {
        read_service_bound(&ServiceBinding {
            service_name: &service_name,
            bound_key: &bound_key,
            legacy_key: &legacy_key,
            server_url: &server_url,
            username: &username,
            kind: "CardDAV",
            err_prefix: "读取 CardDAV 密码失败",
        })
    })
}

/// 删除 CardDAV 来源密码/应用密码（不存在时幂等返回 `Ok(())`）。
pub fn delete_carddav_secret(source_id: u32) -> Result<(), String> {
    let service_name = current_service_name();
    let key = carddav_entry_name(source_id);
    let bound_key = carddav_bound_entry_name(source_id);
    run_on_keyring_thread(move || {
        delete_entry(&service_name, &bound_key)?;
        delete_entry(&service_name, &key)
    })
}

/// 翻译引擎 API Key（审计第 19 项）凭据键名：按「引擎标识 + 服务端点指纹」
/// 命名空间隔离，换引擎或换服务地址互不影响；端点做哈希避免超长 URL 撑爆
/// 凭据键名。密钥只存 Windows 凭据管理器，不落配置文件，也不随备份导出
/// （备份只打包 `preferences.toml` / `accounts.toml`）。
fn translation_entry_name(engine: &str, endpoint: &str) -> String {
    let engine_key: String = engine
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(24)
        .collect::<String>()
        .to_ascii_lowercase();
    let endpoint_norm = crate::translate::normalize_endpoint(endpoint).to_ascii_lowercase();
    let digest = Sha256::digest(endpoint_norm.as_bytes());
    let hex12: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("translate-{engine_key}-{hex12}-apikey")
}

/// 保存翻译引擎 API Key（空 / 空白视为清除；不存在时幂等）。
pub fn save_translation_api_key(engine: &str, endpoint: &str, key: &str) -> Result<(), String> {
    let service_name = current_service_name();
    let entry = translation_entry_name(engine, endpoint);
    let trimmed = key.trim().to_string();
    run_on_keyring_thread(move || {
        if trimmed.is_empty() {
            delete_entry(&service_name, &entry)
        } else {
            write_entry(
                &service_name,
                &entry,
                &trimmed,
                "翻译",
                "保存翻译 API Key 失败",
            )
        }
    })
}

/// 读取翻译引擎 API Key；未配置时返回 `Ok(None)`。
pub fn load_translation_api_key(engine: &str, endpoint: &str) -> Result<Option<String>, String> {
    let service_name = current_service_name();
    let entry = translation_entry_name(engine, endpoint);
    run_on_keyring_thread(move || {
        read_entry_optional(&service_name, &entry, "翻译", "读取翻译 API Key 失败")
    })
}

/// 将应用锁屏密码哈希持久化到 Windows 凭据管理器。
pub fn save_app_lock_hash(hash: &str) -> Result<(), String> {
    let service_name = current_service_name();
    let hash_owned = hash.to_string();
    run_on_keyring_thread(move || {
        write_entry(
            &service_name,
            APP_LOCK_PASSCODE_KEY,
            &hash_owned,
            "锁屏密码",
            "保存锁屏密码失败",
        )
    })
}

/// 从 Windows 凭据管理器读取应用锁屏密码哈希；未配置时返回 `Ok(None)`。
pub fn load_app_lock_hash() -> Result<Option<String>, String> {
    let service_name = current_service_name();
    run_on_keyring_thread(move || {
        read_entry_optional(
            &service_name,
            APP_LOCK_PASSCODE_KEY,
            "锁屏密码",
            "读取锁屏密码失败",
        )
    })
}

/// 从 Windows 凭据管理器删除应用锁屏密码哈希（不存在时幂等返回 `Ok(())`）。
pub fn delete_app_lock_hash() -> Result<(), String> {
    let service_name = current_service_name();
    run_on_keyring_thread(move || delete_entry(&service_name, APP_LOCK_PASSCODE_KEY))
}

/// 将手动代理密码保存到 Windows 凭据管理器（空串视为幂等清除；非空时不裁剪首尾空白）。
pub fn save_manual_proxy_password(password: &str) -> Result<(), String> {
    let service_name = current_service_name();
    let mut password_owned = password.to_string();
    run_on_keyring_thread(move || {
        let res = if password_owned.is_empty() {
            delete_entry(&service_name, MANUAL_PROXY_PASSWORD_KEY)
        } else {
            write_entry(
                &service_name,
                MANUAL_PROXY_PASSWORD_KEY,
                &password_owned,
                "手动代理",
                "保存手动代理密码失败",
            )
        };
        zeroize_string(&mut password_owned);
        res
    })
}

/// 从 Windows 凭据管理器读取手动代理密码；未配置时返回 `Ok(None)`。
pub fn load_manual_proxy_password() -> Result<Option<String>, String> {
    let service_name = current_service_name();
    run_on_keyring_thread(move || {
        read_entry_optional(
            &service_name,
            MANUAL_PROXY_PASSWORD_KEY,
            "手动代理",
            "读取手动代理密码失败",
        )
    })
}

/// 从 Windows 凭据管理器删除手动代理密码（不存在时幂等返回 `Ok(())`）。
pub fn delete_manual_proxy_password() -> Result<(), String> {
    let service_name = current_service_name();
    run_on_keyring_thread(move || delete_entry(&service_name, MANUAL_PROXY_PASSWORD_KEY))
}

fn app_lock_state_key(data_dir: &Path) -> String {
    let normalized = normalize_path_lexically(data_dir);
    let digest = Sha256::digest(normalized.as_bytes());
    let hex12: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("app-lock-state-{hex12}")
}

/// 将锁屏状态同步写入/清除 Windows 凭据管理器，防止删掉本地 `app_lock.state` 绕过重启锁屏。
pub(crate) fn save_app_lock_state_in(data_dir: &Path, locked: bool) -> Result<(), String> {
    let service_name = current_service_name();
    let key = app_lock_state_key(data_dir);
    run_on_keyring_thread(move || {
        if locked {
            write_entry(
                &service_name,
                &key,
                "locked",
                "锁屏状态",
                "保存锁屏状态失败",
            )
        } else {
            delete_entry(&service_name, &key)
        }
    })
}

fn is_app_lock_state_persisted_with(
    state_res: Result<Option<String>, String>,
    hash_res: impl FnOnce() -> Result<Option<String>, String>,
) -> bool {
    match state_res {
        Ok(Some(v)) => v == "locked",
        Ok(None) => false,
        Err(_) => !matches!(hash_res(), Ok(None)),
    }
}

/// 查询 Windows 凭据管理器中是否记录了「处于锁定状态」；读取失败时若存在锁屏密码（或密码查询同样失败）则失败关闭返回 `true`。
pub(crate) fn is_app_lock_state_persisted_in(data_dir: &Path) -> bool {
    let service_name = current_service_name();
    let key = app_lock_state_key(data_dir);
    run_on_keyring_thread(move || {
        let state_res = read_entry_optional(&service_name, &key, "锁屏状态", "读取锁屏状态失败");
        Ok(is_app_lock_state_persisted_with(state_res, || {
            read_entry_optional(
                &service_name,
                APP_LOCK_PASSCODE_KEY,
                "锁屏密码",
                "读取锁屏密码失败",
            )
        }))
    })
    .unwrap_or(true)
}

#[cfg(all(test, windows))]
/// Windows 凭据管理器在高并发读写时偶发「写入成功后立刻读不到新值」，
/// 让访问真实凭据库的用例在进程内串行执行，避免互相干扰。
pub(crate) fn keyring_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(all(test, windows))]
/// 断言前轮询，最多 3 秒；用于规避凭据库「刚写完/刚删完」短暂读不到新状态。
pub(crate) fn retry_until<T>(mut op: impl FnMut() -> T, ok: impl Fn(&T) -> bool) -> T {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let value = op();
        if ok(&value) || std::time::Instant::now() >= deadline {
            return value;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[cfg(windows)]
    #[track_caller]
    fn assert_entry_eq_eventually(service: &str, key: &str, kind: &str, expected: &str) {
        let actual = retry_until(
            || read_entry_optional(service, key, kind, "读取失败"),
            |r| matches!(r, Ok(Some(value)) if value.as_str() == expected),
        )
        .unwrap_or_else(|e| panic!("reading entry `{key}` ({kind}) failed: {e}"));
        assert_eq!(
            actual.as_deref(),
            Some(expected),
            "entry `{key}` ({kind}) did not match expected value"
        );
    }

    #[cfg(windows)]
    #[track_caller]
    fn assert_entry_gone_eventually(service: &str, key: &str, kind: &str) {
        let actual = retry_until(
            || read_entry_optional(service, key, kind, "读取失败"),
            |r| matches!(r, Ok(None)),
        )
        .unwrap_or_else(|e| panic!("reading entry `{key}` ({kind}) failed: {e}"));
        assert_eq!(
            actual, None,
            "entry `{key}` ({kind}) was expected to be absent"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_credential_manager_bound_credentials_end_to_end() {
        let _guard = keyring_test_guard();
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let service = format!("KiteMail.Test.Isolated.{suffix}");
        let mut account = crate::config::AccountConfig {
            id: 1,
            email: format!("{suffix}@example.invalid"),
            imap_host: "imap.example.invalid".into(),
            smtp_host: "smtp.example.invalid".into(),
            ..Default::default()
        };
        struct Cleanup {
            service: String,
            keys: Vec<String>,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for key in &self.keys {
                    let _ = delete_entry(&self.service, key);
                }
            }
        }
        let _cleanup = Cleanup {
            service: service.clone(),
            keys: vec![
                bound_key(&account.email, "password"),
                bound_key(&account.email, "oauth"),
                email_imap_entry_name(&account.email).unwrap(),
            ],
        };
        let password = AccountSecrets {
            imap_password: "synthetic-secret".into(),
            smtp_password: Some("synthetic-smtp".into()),
        };
        write_entry(
            &service,
            &email_imap_entry_name(&account.email).unwrap(),
            "old-secret",
            "test",
            "test",
        )
        .unwrap();
        assert!(read_bound::<AccountSecrets>(&service, &account, "password").is_err());
        write_entry(
            &service,
            &bound_key(&account.email, "password"),
            "orphan-binding",
            "test",
            "test",
        )
        .unwrap();
        assert!(read_bound::<AccountSecrets>(&service, &account, "password").is_err());
        write_bound(&service, &account, "password", password).unwrap();
        let read: AccountSecrets = retry_until(
            || read_bound::<AccountSecrets>(&service, &account, "password"),
            |r| {
                r.as_ref()
                    .is_ok_and(|secrets| secrets.imap_password == "synthetic-secret")
            },
        )
        .unwrap();
        assert_eq!(read.imap_password, "synthetic-secret");
        assert_eq!(read.smtp_password.as_deref(), Some("synthetic-smtp"));
        let mut attacker = account.clone();
        attacker.imap_host = "attacker.invalid".into();
        assert!(read_bound::<AccountSecrets>(&service, &attacker, "password").is_err());
        write_bound(
            &service,
            &attacker,
            "password",
            AccountSecrets {
                imap_password: "new-secret".into(),
                smtp_password: None,
            },
        )
        .unwrap();
        assert!(retry_until(
            || read_bound::<AccountSecrets>(&service, &account, "password"),
            |r| r.is_err(),
        )
        .is_err());
        let attacker_read = retry_until(
            || read_bound::<AccountSecrets>(&service, &attacker, "password"),
            |r| {
                r.as_ref()
                    .is_ok_and(|secrets| secrets.imap_password == "new-secret")
            },
        );
        assert_eq!(attacker_read.unwrap().imap_password, "new-secret");
        account.auth_backend = crate::config::AuthBackend::MicrosoftGraphOAuth2;
        assert!(read_bound::<String>(&service, &account, "oauth").is_err());
        write_bound(&service, &account, "oauth", "synthetic-token").unwrap();
        assert_eq!(
            retry_until(
                || read_bound::<String>(&service, &account, "oauth"),
                |r| r.as_ref().is_ok_and(|token| token == "synthetic-token"),
            )
            .unwrap(),
            "synthetic-token"
        );
        account.oauth_client_id = "different-client".into();
        assert!(read_bound::<String>(&service, &account, "oauth").is_err());

        // 冲突探测：同端点允许，异端点与损坏条目拒绝，旧未绑定条目忽略。
        write_bound(
            &service,
            &account,
            "password",
            AccountSecrets {
                imap_password: "aligned-secret".into(),
                smtp_password: None,
            },
        )
        .unwrap();
        write_bound(&service, &account, "oauth", "aligned-token").unwrap();
        let accepted = accepted_endpoint_fingerprints(&account).unwrap();
        assert!(!retry_until(
            || has_conflicting_bound_in(&service, &account.email, &accepted),
            |r| r.as_ref().is_ok_and(|conflict| !*conflict),
        )
        .unwrap());
        let mut wrong_endpoint = account.clone();
        wrong_endpoint.imap_host = "other.invalid".into();
        let wrong_accepted = accepted_endpoint_fingerprints(&wrong_endpoint).unwrap();
        assert!(retry_until(
            || has_conflicting_bound_in(&service, &account.email, &wrong_accepted),
            |r| r.as_ref().is_ok_and(|conflict| *conflict),
        )
        .unwrap());

        write_entry(
            &service,
            &bound_key(&account.email, "password"),
            "corrupted-json",
            "test",
            "test",
        )
        .unwrap();
        assert!(retry_until(
            || has_conflicting_bound_in(&service, &account.email, &accepted),
            |r| r.as_ref().is_ok_and(|conflict| *conflict),
        )
        .unwrap());

        // 兼容 3f27df0e 旧版 v1 绑定指纹（默认微软客户端为空字符串、字段首尾带空格）且保持旧条目不变。
        delete_entry(&service, &bound_key(&account.email, "password")).unwrap();
        let mut legacy_oauth = account.clone();
        legacy_oauth.auth_backend = crate::config::AuthBackend::MicrosoftGraphOAuth2;
        legacy_oauth.oauth_client_id.clear();
        let legacy_oauth_fp = legacy_v1_endpoint_fingerprint(&legacy_oauth).unwrap();
        let legacy_oauth_payload = serde_json::to_string(&BoundCredential {
            endpoint: legacy_oauth_fp.clone(),
            secret: "legacy-v1-rt".to_string(),
        })
        .unwrap();
        write_entry(
            &service,
            &bound_key(&legacy_oauth.email, "oauth"),
            &legacy_oauth_payload,
            "test",
            "test",
        )
        .unwrap();

        let mut explicit_default_oauth = legacy_oauth.clone();
        explicit_default_oauth.oauth_client_id = crate::oauth::DEFAULT_MICROSOFT_CLIENT_ID.into();
        assert!(!retry_until(
            || has_conflicting_bound_in(
                &service,
                &legacy_oauth.email,
                &accepted_endpoint_fingerprints(&legacy_oauth).unwrap(),
            ),
            |r| r.as_ref().is_ok_and(|conflict| !*conflict),
        )
        .unwrap());
        assert!(!retry_until(
            || has_conflicting_bound_in(
                &service,
                &explicit_default_oauth.email,
                &accepted_endpoint_fingerprints(&explicit_default_oauth).unwrap(),
            ),
            |r| r.as_ref().is_ok_and(|conflict| !*conflict),
        )
        .unwrap());
        let mut other_client = legacy_oauth.clone();
        other_client.oauth_client_id = "other-client".into();
        assert!(retry_until(
            || has_conflicting_bound_in(
                &service,
                &other_client.email,
                &accepted_endpoint_fingerprints(&other_client).unwrap(),
            ),
            |r| r.as_ref().is_ok_and(|conflict| *conflict),
        )
        .unwrap());
        assert!(read_bound::<String>(&service, &other_client, "oauth").is_err());

        assert_eq!(
            retry_until(
                || read_bound::<String>(&service, &legacy_oauth, "oauth"),
                |r| r.as_ref().is_ok_and(|token| token == "legacy-v1-rt"),
            )
            .unwrap(),
            "legacy-v1-rt"
        );
        let migrated_oauth_raw = retry_until(
            || {
                read_entry_optional(
                    &service,
                    &bound_key(&legacy_oauth.email, "oauth"),
                    "绑定凭据",
                    "读取绑定凭据失败",
                )
            },
            |r| matches!(r, Ok(Some(raw)) if *raw == legacy_oauth_payload),
        )
        .unwrap()
        .unwrap();
        assert_eq!(migrated_oauth_raw, legacy_oauth_payload);
        let legacy_oauth_read: BoundCredential<String> =
            serde_json::from_str(&migrated_oauth_raw).unwrap();
        assert_eq!(legacy_oauth_read.endpoint, legacy_oauth_fp);
        assert_eq!(legacy_oauth_read.secret, "legacy-v1-rt");

        rotate_bound_oauth_in(&service, &legacy_oauth, "legacy-v1-rt", "rotated-rt").unwrap();
        let rotated_raw = retry_until(
            || {
                read_entry_optional(
                    &service,
                    &bound_key(&legacy_oauth.email, "oauth"),
                    "test",
                    "test",
                )
            },
            |r| matches!(r, Ok(Some(raw)) if raw.contains("rotated-rt")),
        )
        .unwrap()
        .unwrap();
        let rotated: BoundCredential<String> = serde_json::from_str(&rotated_raw).unwrap();
        assert_eq!(rotated.endpoint, legacy_oauth_fp);
        assert_eq!(rotated.secret, "rotated-rt");
        assert!(rotate_bound_oauth_in(&service, &other_client, "rotated-rt", "wrong").is_err());
        assert!(rotate_bound_oauth_in(&service, &legacy_oauth, "legacy-v1-rt", "stale").is_err());
        assert_eq!(
            retry_until(
                || {
                    read_entry_optional(
                        &service,
                        &bound_key(&legacy_oauth.email, "oauth"),
                        "test",
                        "test",
                    )
                },
                |r| matches!(r, Ok(Some(raw)) if *raw == rotated_raw),
            )
            .unwrap()
            .unwrap(),
            rotated_raw
        );
        delete_entry(&service, &bound_key(&account.email, "oauth")).unwrap();
        assert_entry_gone_eventually(&service, &bound_key(&account.email, "oauth"), "绑定凭据");
        assert!(rotate_bound_oauth_in(&service, &legacy_oauth, "rotated-rt", "missing").is_err());
        let padded_pwd = crate::config::AccountConfig {
            id: account.id,
            email: account.email.clone(),
            imap_host: " imap.example.invalid ".into(),
            smtp_host: " smtp.example.invalid ".into(),
            ..Default::default()
        };
        let legacy_pwd_fp = legacy_v1_endpoint_fingerprint(&padded_pwd).unwrap();
        let legacy_pwd_payload = serde_json::to_string(&BoundCredential {
            endpoint: legacy_pwd_fp.clone(),
            secret: AccountSecrets {
                imap_password: "legacy-v1-secret".into(),
                smtp_password: None,
            },
        })
        .unwrap();
        write_entry(
            &service,
            &bound_key(&padded_pwd.email, "password"),
            &legacy_pwd_payload,
            "test",
            "test",
        )
        .unwrap();
        assert!(!retry_until(
            || has_conflicting_bound_in(
                &service,
                &padded_pwd.email,
                &accepted_endpoint_fingerprints(&padded_pwd).unwrap(),
            ),
            |r| r.as_ref().is_ok_and(|conflict| !*conflict),
        )
        .unwrap());
        let read_legacy_pwd = retry_until(
            || read_bound::<AccountSecrets>(&service, &padded_pwd, "password"),
            |r| {
                r.as_ref()
                    .is_ok_and(|secrets| secrets.imap_password == "legacy-v1-secret")
            },
        )
        .unwrap();
        assert_eq!(read_legacy_pwd.imap_password, "legacy-v1-secret");
        let migrated_pwd_raw = retry_until(
            || {
                read_entry_optional(
                    &service,
                    &bound_key(&padded_pwd.email, "password"),
                    "绑定凭据",
                    "读取绑定凭据失败",
                )
            },
            |r| matches!(r, Ok(Some(raw)) if *raw == legacy_pwd_payload),
        )
        .unwrap()
        .unwrap();
        assert_eq!(migrated_pwd_raw, legacy_pwd_payload);
        let legacy_pwd_read: BoundCredential<AccountSecrets> =
            serde_json::from_str(&migrated_pwd_raw).unwrap();
        assert_eq!(legacy_pwd_read.endpoint, legacy_pwd_fp);
        assert_eq!(legacy_pwd_read.secret.imap_password, "legacy-v1-secret");
        let mut wrong_pwd_endpoint = padded_pwd.clone();
        wrong_pwd_endpoint.imap_host = "other.invalid".into();
        assert!(read_bound::<AccountSecrets>(&service, &wrong_pwd_endpoint, "password").is_err());
    }

    #[test]
    fn endpoint_binding_tracks_security_sensitive_fields() {
        let mut a = crate::config::AccountConfig {
            email: "Alice@example.com".into(),
            imap_host: "imap.example.com".into(),
            ..Default::default()
        };
        let original = endpoint_fingerprint(&a).unwrap();
        a.email = " alice@EXAMPLE.COM ".into();
        a.imap_host = " IMAP.EXAMPLE.COM ".into();
        assert_eq!(original, endpoint_fingerprint(&a).unwrap());
        a.imap_host = "attacker.invalid".into();
        assert_ne!(original, endpoint_fingerprint(&a).unwrap());
        a.imap_host = "imap.example.com".into();
        a.smtp_port += 1;
        assert_ne!(original, endpoint_fingerprint(&a).unwrap());
        a.smtp_port -= 1;
        a.oauth_client_id = "other-client".into();
        assert_ne!(original, endpoint_fingerprint(&a).unwrap());

        let mut oauth_empty = crate::config::AccountConfig {
            auth_backend: crate::config::AuthBackend::MicrosoftGraphOAuth2,
            email: "oauth@example.com".into(),
            ..Default::default()
        };
        let mut oauth_default = oauth_empty.clone();
        oauth_default.oauth_client_id = crate::oauth::DEFAULT_MICROSOFT_CLIENT_ID.into();
        assert_eq!(
            endpoint_fingerprint(&oauth_empty).unwrap(),
            endpoint_fingerprint(&oauth_default).unwrap()
        );
        oauth_empty.oauth_client_id = "custom".into();
        assert_ne!(
            endpoint_fingerprint(&oauth_empty).unwrap(),
            endpoint_fingerprint(&oauth_default).unwrap()
        );
    }

    #[test]
    fn validate_account_config_in_uses_explicit_data_dir() {
        let dir =
            std::env::temp_dir().join(format!("kitemail-validate-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let acc = crate::config::AccountConfig {
            id: 42,
            email: "custom-dir@example.invalid".into(),
            imap_host: "imap.example.invalid".into(),
            ..Default::default()
        };
        crate::config::save_accounts_in(&dir, std::slice::from_ref(&acc)).unwrap();

        assert!(validate_account_config_in(&dir, &acc).is_ok());
        let mut altered = acc.clone();
        altered.imap_host = "evil.invalid".into();
        assert!(validate_account_config_in(&dir, &altered).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_name_shares_installed_and_portable_and_isolates_env_override() {
        let installed =
            resolve_service_name_for(Path::new(r"C:\Users\Alice\AppData\Local\KiteMail"), false);
        let portable = resolve_service_name_for(Path::new(r"D:\PortableApps\KiteMail\data"), false);
        assert_eq!(installed, "KiteMail.Windows");
        assert_eq!(portable, installed);

        let dir_a = PathBuf::from(r"D:\PortableApps\KiteMailA\data");
        let dir_b = PathBuf::from(r"E:\USB\KiteMailB\data");
        let svc_a1 = resolve_service_name_for(&dir_a, true);
        let svc_a2 = resolve_service_name_for(&dir_a, true);
        let svc_b = resolve_service_name_for(&dir_b, true);

        assert!(svc_a1.starts_with("KiteMail.Windows.Portable."));
        assert_eq!(svc_a1.len(), "KiteMail.Windows.Portable.".len() + 12);
        assert_eq!(svc_a1, svc_a2);
        assert_ne!(svc_a1, svc_b);
    }

    #[test]
    fn carddav_entry_key_is_namespaced_by_source_id() {
        assert_eq!(carddav_entry_name(7), "carddav-7-password");
        assert_ne!(carddav_entry_name(7), carddav_entry_name(8));
    }

    #[test]
    fn cloud_entry_key_is_namespaced_by_account_id() {
        assert_eq!(cloud_entry_name(7), "cloud-7-password");
        assert_ne!(cloud_entry_name(7), cloud_entry_name(8));
    }

    /// 翻译 API Key 键名按引擎 + 端点指纹隔离：换引擎或换端点互不串号，
    /// 同一端点的不同写法（大小写 / 尾斜杠）指向同一个键。
    #[test]
    fn translation_entry_key_is_namespaced_by_engine_and_endpoint() {
        let a = translation_entry_name("libretranslate", "http://127.0.0.1:5000");
        assert!(a.starts_with("translate-libretranslate-"));
        assert!(a.ends_with("-apikey"));
        // 同端点不同写法 → 同一键（包括末尾 `/translate` 裁回站点根）。
        assert_eq!(
            a,
            translation_entry_name("libretranslate", " HTTP://127.0.0.1:5000/ ")
        );
        assert_eq!(
            translation_entry_name("libretranslate", "http://lt.example.com/translate"),
            translation_entry_name("libretranslate", "http://lt.example.com/")
        );
        // 换端点 / 换引擎 → 不同键。
        assert_ne!(
            a,
            translation_entry_name("libretranslate", "http://lt.example.com")
        );
        assert_ne!(a, translation_entry_name("deepl", "http://127.0.0.1:5000"));
    }

    #[test]
    fn email_entry_names_normalize_case_and_whitespace() {
        assert_eq!(
            normalize_credential_email("  Alice.User@Outlook.COM "),
            "alice.user@outlook.com"
        );
        assert_eq!(
            email_imap_entry_name("  Alice@Example.COM "),
            Some("email-alice@example.com-imap".to_string())
        );
        assert_eq!(
            email_smtp_entry_name("Alice@Example.COM"),
            Some("email-alice@example.com-smtp".to_string())
        );
        assert_eq!(
            email_oauth_refresh_entry_name("Alice@Example.COM"),
            Some("email-alice@example.com-oauth-refresh".to_string())
        );
        assert_eq!(email_imap_entry_name("   "), None);
        assert_eq!(email_smtp_entry_name(""), None);
        assert_eq!(email_oauth_refresh_entry_name(""), None);
    }

    #[cfg(windows)]
    #[test]
    fn app_lock_hash_roundtrip_and_delete() {
        let _guard = keyring_test_guard();
        struct Cleanup;
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = delete_app_lock_hash();
            }
        }
        let _cleanup = Cleanup;

        delete_app_lock_hash().expect("initial idempotent delete");
        assert_eq!(
            retry_until(load_app_lock_hash, |r| matches!(r, Ok(None))).expect("load empty"),
            None
        );

        save_app_lock_hash("pbkdf2_sha256$200000$c2FsdA==$ZGs=").expect("save hash");
        assert_eq!(
            retry_until(load_app_lock_hash, |r| {
                matches!(r, Ok(Some(h)) if h == "pbkdf2_sha256$200000$c2FsdA==$ZGs=")
            })
            .expect("load saved"),
            Some("pbkdf2_sha256$200000$c2FsdA==$ZGs=".to_string())
        );

        save_app_lock_hash("pbkdf2_sha256$200000$bmV3c2FsdA==$bmV3ZGs=").expect("update hash");
        assert_eq!(
            retry_until(load_app_lock_hash, |r| {
                matches!(r, Ok(Some(h)) if h == "pbkdf2_sha256$200000$bmV3c2FsdA==$bmV3ZGs=")
            })
            .expect("load updated"),
            Some("pbkdf2_sha256$200000$bmV3c2FsdA==$bmV3ZGs=".to_string())
        );

        delete_app_lock_hash().expect("delete hash");
        assert_eq!(
            retry_until(load_app_lock_hash, |r| matches!(r, Ok(None))).expect("load after delete"),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn bound_cloud_and_carddav_secrets_enforce_endpoint_and_fallback_to_legacy() {
        let _guard = keyring_test_guard();
        let mut random = [0u8; 8];
        getrandom::getrandom(&mut random).unwrap();
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let service = format!("KiteMail.Test.Bound.{suffix}");
        let cloud_b = cloud_bound_entry_name(991);
        let cloud_l = cloud_entry_name(991);
        let dav_b = carddav_bound_entry_name(992);
        let dav_l = carddav_entry_name(992);

        struct Cleanup {
            service: String,
            keys: Vec<String>,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for key in &self.keys {
                    let _ = delete_entry(&self.service, key);
                }
            }
        }
        let _cleanup = Cleanup {
            service: service.clone(),
            keys: vec![
                cloud_b.clone(),
                cloud_l.clone(),
                dav_b.clone(),
                dav_l.clone(),
            ],
        };

        // 旧版无绑定条目回退读取应失败关闭，强制重新输入绑定凭据。
        write_entry(&service, &cloud_l, "legacy-cloud", "云盘", "test").unwrap();
        assert!(retry_until(
            || read_service_bound(&ServiceBinding {
                service_name: &service,
                bound_key: &cloud_b,
                legacy_key: &cloud_l,
                server_url: "https://cloud.example.com",
                username: "alice",
                kind: "云盘",
                err_prefix: "test",
            }),
            |r| r.is_err(),
        )
        .is_err());

        // 写入绑定条目后，应立即删除旧 legacy_key；仅匹配 (server_url, username) 可读，改端点或改用户名均拒绝。
        write_entry(&service, &dav_l, "old-dav-secret", "CardDAV", "test").unwrap();
        write_service_bound(
            &ServiceBinding {
                service_name: &service,
                bound_key: &dav_b,
                legacy_key: &dav_l,
                server_url: "https://dav.example.com/",
                username: "alice",
                kind: "CardDAV",
                err_prefix: "test",
            },
            "dav-secret",
        )
        .unwrap();
        assert_entry_gone_eventually(&service, &dav_l, "CardDAV");
        assert_eq!(
            retry_until(
                || read_service_bound(&ServiceBinding {
                    service_name: &service,
                    bound_key: &dav_b,
                    legacy_key: &dav_l,
                    server_url: "https://DAV.EXAMPLE.COM:443",
                    username: "alice",
                    kind: "CardDAV",
                    err_prefix: "test",
                }),
                |r| matches!(r, Ok(Some(secret)) if secret == "dav-secret"),
            )
            .unwrap()
            .as_deref(),
            Some("dav-secret")
        );
        assert!(read_service_bound(&ServiceBinding {
            service_name: &service,
            bound_key: &dav_b,
            legacy_key: &dav_l,
            server_url: "https://evil.example.com",
            username: "alice",
            kind: "CardDAV",
            err_prefix: "test",
        })
        .is_err());
        assert!(read_service_bound(&ServiceBinding {
            service_name: &service,
            bound_key: &dav_b,
            legacy_key: &dav_l,
            server_url: "https://dav.example.com",
            username: "bob",
            kind: "CardDAV",
            err_prefix: "test",
        })
        .is_err());

        // delete_entry 对不存在条目忽略 NoEntry。
        assert!(delete_entry(&service, "nonexistent-key-xyz").is_ok());
    }

    #[test]
    fn account_secrets_debug_redacts_passwords_and_zeroize_wipes() {
        let mut sec = AccountSecrets {
            imap_password: "super-secret-imap".to_string(),
            smtp_password: Some("super-secret-smtp".to_string()),
        };
        let dbg = format!("{sec:?}");
        assert!(!dbg.contains("super-secret"));
        assert!(dbg.contains("[REDACTED]"));
        sec.zeroize();
        assert!(sec.imap_password.is_empty());
        assert_eq!(sec.smtp_password.as_deref(), Some(""));
    }

    #[test]
    fn resolve_service_name_is_invariant_before_and_after_dir_creation() {
        let base = std::env::temp_dir().join(format!("kitemail-svc-norm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let unnormalized = base.join(".").join("sub").join("..").join("profile");
        let before = resolve_service_name_for(&unnormalized, true);
        std::fs::create_dir_all(&unnormalized).unwrap();
        let after = resolve_service_name_for(&base.join("profile"), true);
        assert_eq!(before, after);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn windows_credential_manager_handles_oversized_utf8_tokens_and_legacy_passwords() {
        let _guard = keyring_test_guard();
        let mut random = [0u8; 8];
        getrandom::getrandom(&mut random).unwrap();
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let service = format!("KiteMail.Test.Chunk.{suffix}");
        let long_key = "entra-long-rt";
        let legacy_key = "legacy-utf16-pwd";

        struct Cleanup(String, Vec<String>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for k in &self.1 {
                    let _ = delete_entry(&self.0, k);
                }
            }
        }
        let _cleanup = Cleanup(
            service.clone(),
            vec![long_key.to_string(), legacy_key.to_string()],
        );

        // 1. 超出 2560 字节的长令牌（如企业版 Entra ID Refresh Token）分片写入并完整读回。
        let long_secret = format!("rt-{}-中文后缀", "x".repeat(4200));
        write_entry(&service, long_key, &long_secret, "OAuth", "保存失败").unwrap();
        let m0 = retry_until(
            || read_single_entry_optional(&service, long_key, "OAuth", "读取失败"),
            |r| {
                matches!(
                    r,
                    Ok(Some(raw)) if matches!(parse_chunk_manifest(raw), Some(ChunkManifest::V2 { .. }))
                )
            },
        )
        .unwrap()
        .unwrap();
        let g0 = match parse_chunk_manifest(&m0) {
            Some(ChunkManifest::V2 { generation, .. }) => generation,
            _ => panic!("expected v2 manifest, got {m0}"),
        };
        assert_entry_eq_eventually(&service, long_key, "OAuth", &long_secret);

        // 2. 覆盖写入短值时自动清理旧分片。
        write_entry(&service, long_key, "short-rt", "OAuth", "保存失败").unwrap();
        assert_entry_eq_eventually(&service, long_key, "OAuth", "short-rt");
        assert!(retry_until(
            || keyring::Entry::new(&service, &chunk_v2_entry_key(long_key, g0, 0))
                .unwrap()
                .get_secret()
                .is_err(),
            |gone| *gone,
        ));

        // 3. 兼容旧版 set_password 写入的 UTF-16LE 条目（包含 ASCII 与 Unicode）。
        keyring::Entry::new(&service, legacy_key)
            .unwrap()
            .set_password("old-密码-123")
            .unwrap();
        assert_entry_eq_eventually(&service, legacy_key, "密码", "old-密码-123");

        // 4. 覆盖写入新的超长凭据使用不同 generation，且清理上一代旧分片。
        let first_long = format!("first-{}", "a".repeat(3200));
        write_entry(&service, long_key, &first_long, "OAuth", "保存失败").unwrap();
        let m1 = retry_until(
            || read_single_entry_optional(&service, long_key, "OAuth", "读取失败"),
            |r| {
                matches!(
                    r,
                    Ok(Some(raw)) if matches!(parse_chunk_manifest(raw), Some(ChunkManifest::V2 { .. }))
                )
            },
        )
        .unwrap()
        .unwrap();
        let g1 = match parse_chunk_manifest(&m1) {
            Some(ChunkManifest::V2 { generation, .. }) => generation,
            _ => panic!("expected v2 manifest, got {m1}"),
        };
        let second_long = format!("second-{}", "b".repeat(5200));
        write_entry(&service, long_key, &second_long, "OAuth", "保存失败").unwrap();
        let m2 = retry_until(
            || read_single_entry_optional(&service, long_key, "OAuth", "读取失败"),
            |r| {
                matches!(
                    r,
                    Ok(Some(raw))
                        if raw != &m1
                            && matches!(parse_chunk_manifest(raw), Some(ChunkManifest::V2 { .. }))
                )
            },
        )
        .unwrap()
        .unwrap();
        let g2 = match parse_chunk_manifest(&m2) {
            Some(ChunkManifest::V2 { generation, .. }) => generation,
            _ => panic!("expected v2 manifest, got {m2}"),
        };
        assert_ne!(g1, g2);
        assert_entry_eq_eventually(&service, long_key, "OAuth", &second_long);
        assert!(retry_until(
            || keyring::Entry::new(&service, &chunk_v2_entry_key(long_key, g1, 0))
                .unwrap()
                .get_secret()
                .is_err(),
            |gone| *gone,
        ));

        // 5. 兼容读取旧版 v1 分片清单格式（__kitemail_chunks_v1__: 与 kitemail-chunked-v1:），
        //    并验证 delete_chunk_entries_from 遇到稀疏空洞不提前中止。
        let v1_key = "legacy-v1-chunked";
        let v1_payload = format!("v1-{}", "c".repeat(3000));
        let v1_chunks: Vec<&[u8]> = v1_payload.as_bytes().chunks(CHUNK_SIZE_BYTES).collect();
        for (idx, chunk) in v1_chunks.iter().enumerate() {
            keyring::Entry::new(&service, &chunk_entry_key(v1_key, idx))
                .unwrap()
                .set_secret(chunk)
                .unwrap();
        }
        let v1_sha: String = Sha256::digest(v1_payload.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let v1_manifest = format!("kitemail-chunked-v1:{}:{v1_sha}", v1_chunks.len());
        keyring::Entry::new(&service, v1_key)
            .unwrap()
            .set_secret(v1_manifest.as_bytes())
            .unwrap();
        assert_entry_eq_eventually(&service, v1_key, "OAuth", &v1_payload);
        // 删除 chunk 0 制造空洞后，delete_entry 仍能清掉 chunk 1。
        let _ = keyring::Entry::new(&service, &chunk_entry_key(v1_key, 0))
            .unwrap()
            .delete_credential();
        delete_entry(&service, v1_key).unwrap();
        assert!(retry_until(
            || keyring::Entry::new(&service, &chunk_entry_key(v1_key, 1))
                .unwrap()
                .get_secret()
                .is_err(),
            |gone| *gone,
        ));
    }

    #[test]
    fn app_lock_state_persisted_fails_closed_on_keyring_error_when_passcode_exists() {
        assert!(is_app_lock_state_persisted_with(
            Ok(Some("locked".into())),
            || Ok(None)
        ));
        assert!(!is_app_lock_state_persisted_with(
            Ok(Some("unlocked".into())),
            || Ok(Some("hash".into()))
        ));
        assert!(!is_app_lock_state_persisted_with(Ok(None), || {
            Ok(Some("hash".into()))
        }));
        assert!(!is_app_lock_state_persisted_with(
            Err("keyring err".into()),
            || Ok(None)
        ));
        assert!(is_app_lock_state_persisted_with(
            Err("keyring err".into()),
            || Ok(Some("hash".into()))
        ));
        assert!(is_app_lock_state_persisted_with(
            Err("keyring err".into()),
            || Err("hash err".into())
        ));
    }

    #[test]
    fn legacy_utf16le_detection_handles_pure_non_ascii_without_breaking_utf8() {
        let to_utf16le = |s: &str| -> Vec<u8> {
            s.encode_utf16()
                .flat_map(|u| u.to_le_bytes())
                .collect::<Vec<u8>>()
        };

        // 纯非 ASCII 旧版 UTF-16LE（无 0x00，包含无效 UTF-8、西里尔字符与低字节 < 0x20 的 CJK）。
        for sample in ["密码", "测试密码", "日本語", "привет", "丁三上不", "αβγ"]
        {
            let utf16_bytes = to_utf16le(sample);
            assert_eq!(
                try_decode_secret_bytes(&utf16_bytes).as_deref(),
                Some(sample),
                "UTF-16LE pure non-ASCII sample should decode: {sample}"
            );
            // 现行 UTF-8 写入路径对同一样本不得误判为 UTF-16LE。
            assert_eq!(
                try_decode_secret_bytes(sample.as_bytes()).as_deref(),
                Some(sample),
                "UTF-8 sample must remain intact: {sample}"
            );
        }

        // 合法偶数字节纯非 ASCII UTF-8（如 "éé"）不得被误判为 UTF-16LE。
        assert_eq!(
            try_decode_secret_bytes("éé".as_bytes()).as_deref(),
            Some("éé")
        );
        // 非法 UTF-8 且非合法 UTF-16（奇数长度或孤立代理项）返回 None 交由 get_password 兜底或报错。
        assert_eq!(try_decode_secret_bytes(&[0xff, 0xfe, 0x00]), None);
        assert_eq!(try_decode_secret_bytes(&[0x00, 0xd8]), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_credential_manager_handles_pure_non_ascii_legacy_set_password() {
        let _guard = keyring_test_guard();
        let mut random = [0u8; 8];
        getrandom::getrandom(&mut random).unwrap();
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let service = format!("KiteMail.Test.LegacyNonAscii.{suffix}");
        let keys = ["cjk-pure", "cyrillic-pure", "low-byte-cjk"];

        struct Cleanup(String, [&'static str; 3]);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for k in self.1 {
                    let _ = delete_entry(&self.0, k);
                }
            }
        }
        let _cleanup = Cleanup(service.clone(), keys);

        for (key, secret) in [
            ("cjk-pure", "测试纯中文密码"),
            ("cyrillic-pure", "привет"),
            ("low-byte-cjk", "丁三上不"),
        ] {
            keyring::Entry::new(&service, key)
                .unwrap()
                .set_password(secret)
                .unwrap();
            assert_entry_eq_eventually(&service, key, "密码", secret);
        }
    }

    #[cfg(windows)]
    #[test]
    fn manual_proxy_password_roundtrip_empty_clear_and_delete() {
        let _guard = keyring_test_guard();
        struct Cleanup;
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = delete_manual_proxy_password();
            }
        }
        let _cleanup = Cleanup;

        delete_manual_proxy_password().expect("initial idempotent delete");
        assert_eq!(
            retry_until(load_manual_proxy_password, |r| matches!(r, Ok(None))).expect("load empty"),
            None
        );

        // 保留首尾合法空格与特殊字符。
        let secret_with_spaces = " p@ss:word/@123 ";
        save_manual_proxy_password(secret_with_spaces).expect("save manual proxy password");
        assert_eq!(
            retry_until(load_manual_proxy_password, |r| {
                matches!(r, Ok(Some(val)) if val == secret_with_spaces)
            })
            .expect("load saved manual proxy password"),
            Some(secret_with_spaces.to_string())
        );

        // 空串视为清除。
        save_manual_proxy_password("").expect("empty string clears manual proxy password");
        assert_eq!(
            retry_until(load_manual_proxy_password, |r| matches!(r, Ok(None)))
                .expect("load after empty clear"),
            None
        );

        // 再次写入后调用 delete_manual_proxy_password 清除。
        save_manual_proxy_password("another-secret").expect("save again");
        assert_eq!(
            retry_until(load_manual_proxy_password, |r| {
                matches!(r, Ok(Some(val)) if val == "another-secret")
            })
            .expect("load saved again"),
            Some("another-secret".to_string())
        );

        delete_manual_proxy_password().expect("delete manual proxy password");
        assert_eq!(
            retry_until(load_manual_proxy_password, |r| matches!(r, Ok(None)))
                .expect("load after delete"),
            None
        );
    }

    #[test]
    fn cloud_oauth_refresh_entry_key_is_namespaced_by_account_id() {
        assert_eq!(cloud_oauth_refresh_entry_name(7), "cloud-7-oauth-refresh");
        assert_ne!(
            cloud_oauth_refresh_entry_name(7),
            cloud_oauth_refresh_entry_name(8)
        );
    }

    #[cfg(windows)]
    #[test]
    fn cloud_oauth_refresh_token_roundtrip_and_delete_cloud_secret_cleanup() {
        let _guard = keyring_test_guard();
        let cloud_id = 987_654;
        struct Cleanup(u32);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = delete_cloud_secret(self.0);
            }
        }
        let _cleanup = Cleanup(cloud_id);

        delete_cloud_oauth_refresh_token(cloud_id).expect("initial idempotent delete");
        assert_eq!(
            retry_until(
                || load_cloud_oauth_refresh_token(cloud_id),
                |r| matches!(r, Ok(None)),
            )
            .expect("load empty"),
            None
        );

        save_cloud_oauth_refresh_token(cloud_id, "dbx-refresh-token-1").expect("save token");
        assert_eq!(
            retry_until(
                || load_cloud_oauth_refresh_token(cloud_id),
                |r| matches!(r, Ok(Some(v)) if v == "dbx-refresh-token-1"),
            )
            .expect("load saved token"),
            Some("dbx-refresh-token-1".to_string())
        );

        // 空串视为幂等删除。
        save_cloud_oauth_refresh_token(cloud_id, "").expect("empty string clears token");
        assert_eq!(
            retry_until(
                || load_cloud_oauth_refresh_token(cloud_id),
                |r| matches!(r, Ok(None)),
            )
            .expect("load after empty clear"),
            None
        );

        // 写入后通过 delete_cloud_oauth_refresh_token 清除。
        save_cloud_oauth_refresh_token(cloud_id, "dbx-refresh-token-2").expect("save token 2");
        assert_eq!(
            retry_until(
                || load_cloud_oauth_refresh_token(cloud_id),
                |r| matches!(r, Ok(Some(v)) if v == "dbx-refresh-token-2"),
            )
            .expect("load token 2"),
            Some("dbx-refresh-token-2".to_string())
        );
        delete_cloud_oauth_refresh_token(cloud_id).expect("delete token 2");
        assert_eq!(
            retry_until(
                || load_cloud_oauth_refresh_token(cloud_id),
                |r| matches!(r, Ok(None)),
            )
            .expect("load after explicit delete"),
            None
        );

        // delete_cloud_secret 应联动清理云盘密码及 OAuth 刷新令牌。
        save_cloud_secret(cloud_id, "cloud-pass").expect("save cloud secret");
        save_cloud_oauth_refresh_token(cloud_id, "dbx-refresh-token-3").expect("save token 3");
        assert_eq!(
            retry_until(
                || load_cloud_oauth_refresh_token(cloud_id),
                |r| matches!(r, Ok(Some(v)) if v == "dbx-refresh-token-3"),
            )
            .expect("load token 3"),
            Some("dbx-refresh-token-3".to_string())
        );
        delete_cloud_secret(cloud_id).expect("delete_cloud_secret");
        assert_eq!(
            retry_until(
                || load_cloud_oauth_refresh_token(cloud_id),
                |r| matches!(r, Ok(None)),
            )
            .expect("oauth token cleared by delete_cloud_secret"),
            None
        );
        assert_eq!(
            retry_until(|| load_cloud_secret(cloud_id), |r| matches!(r, Ok(None)),)
                .expect("cloud secret cleared by delete_cloud_secret"),
            None
        );
    }
}
