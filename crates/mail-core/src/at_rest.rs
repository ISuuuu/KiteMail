//! Local database encryption-at-rest key management & SQLCipher boundary.
//!
//! # 模块接线状态与边界说明
//! - **特性门控**：受 `kitemail-mail-core` 的 `experimental-protocols` Cargo 特性门控保护（默认发布构建不暴露；单元测试与开启 `--features experimental-protocols` 时编译可用）。
//! - **当前状态**：预留模块，当前**未接入**主缓存（`cache/`）与设置 UI 读写流程。
//! - **离线构建边界**：
//!   `Cargo.lock` 中 `rusqlite` 仅绑定标准 `sqlite3`（`bundled`），未启用 `sqlcipher`，
//!   因此 [`is_sqlcipher_available`] 在标准构建下固定返回 `false`。当 `encrypt == true`
//!   且运行时不支持 SQLCipher 时，[`prepare_with_store`] 会直接返回
//!   [`Problem::SqlCipherUnsupported`]，不会提前生成密钥或伪造加密状态。
//! - **已就绪能力**：32 字节随机密钥生成与内存清零、十六进制校验、Windows 凭据管理器存储
//!   （[`WindowsKeyringStore`]）以及明文/密文 SQLite 文件头探测（[`file_state`]）。

use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

const PLAIN_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Whether the linked SQLite library supports SQLCipher PRAGMAs (`PRAGMA cipher_version`).
pub fn is_sqlcipher_available() -> bool {
    rusqlite::Connection::open_in_memory()
        .ok()
        .and_then(|conn| {
            conn.query_row("PRAGMA cipher_version", [], |r| r.get::<_, String>(0))
                .ok()
        })
        .is_some_and(|v| !v.trim().is_empty())
}

#[derive(PartialEq, Eq)]
struct KeyInner([u8; 64]);

impl Drop for KeyInner {
    fn drop(&mut self) {
        crate::secrets::zeroize_bytes(&mut self.0);
    }
}

/// 32-byte random key encoded as 64 lowercase hex digits.
#[derive(Clone, PartialEq, Eq)]
pub struct Key(std::sync::Arc<KeyInner>);

impl Key {
    pub fn generate() -> Result<Key, String> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).map_err(|e| format!("无法生成随机密钥: {e}"))?;
        let mut hex = [0u8; 64];
        for (i, &b) in bytes.iter().enumerate() {
            hex[i * 2] = HEX[(b >> 4) as usize];
            hex[i * 2 + 1] = HEX[(b & 0x0f) as usize];
        }
        crate::secrets::zeroize_bytes(&mut bytes);
        let key = Key(std::sync::Arc::new(KeyInner(hex)));
        crate::secrets::zeroize_bytes(&mut hex);
        Ok(key)
    }

    pub fn from_hex(text: &str) -> Option<Key> {
        let text = text.trim();
        if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut hex = [0u8; 64];
        for (dst, src) in hex.iter_mut().zip(text.bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        let key = Key(std::sync::Arc::new(KeyInner(hex)));
        crate::secrets::zeroize_bytes(&mut hex);
        Some(key)
    }

    pub fn hex(&self) -> &str {
        std::str::from_utf8(&self.0 .0).expect("Key always contains 64 ASCII hex bytes")
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(..)")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Protection {
    Encrypted(Key),
    Plain,
}

static UNLOCKED: OnceLock<Protection> = OnceLock::new();

pub fn unlock(protection: Protection) {
    let _ = UNLOCKED.set(protection);
}

pub fn current_protection() -> Option<Protection> {
    UNLOCKED.get().cloned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState {
    Missing,
    Plain,
    Encrypted,
}

pub fn file_state(db: &Path) -> std::io::Result<FileState> {
    let mut head = Vec::with_capacity(PLAIN_MAGIC.len());
    match std::fs::File::open(db) {
        Ok(f) => {
            f.take(PLAIN_MAGIC.len() as u64).read_to_end(&mut head)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(FileState::Missing),
        Err(e) => return Err(e),
    }
    if head.as_slice() == PLAIN_MAGIC {
        return Ok(FileState::Plain);
    }
    if !head.is_empty() {
        return Ok(FileState::Encrypted);
    }
    Ok(FileState::Missing)
}

pub trait KeyStore {
    fn read(&self) -> Result<Option<String>, String>;
    fn store(&self, key: &Key) -> Result<(), String>;
}

/// Windows Credential Manager backed [`KeyStore`] via `keyring`.
pub struct WindowsKeyringStore {
    pub service: String,
    pub account: String,
}

impl Default for WindowsKeyringStore {
    fn default() -> Self {
        Self {
            service: crate::secrets::current_service_name(),
            account: "sqlite-at-rest-key".to_string(),
        }
    }
}

impl KeyStore for WindowsKeyringStore {
    fn read(&self) -> Result<Option<String>, String> {
        let service = self.service.clone();
        let account = self.account.clone();
        crate::secrets::run_on_keyring_thread(move || {
            crate::secrets::read_entry_optional(
                &service,
                &account,
                "数据库加密密钥",
                "读取凭据失败",
            )
        })
    }

    fn store(&self, key: &Key) -> Result<(), String> {
        let service = self.service.clone();
        let account = self.account.clone();
        let key = key.clone();
        crate::secrets::run_on_keyring_thread(move || {
            crate::secrets::write_entry(
                &service,
                &account,
                key.hex(),
                "数据库加密密钥",
                "保存凭据失败",
            )
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    KeyringUnavailable(String),
    KeyMissing,
    WrongKey(String),
    SqlCipherUnsupported,
    Storage(String),
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Problem::KeyringUnavailable(e) => write!(f, "凭据管理器不可用: {e}"),
            Problem::KeyMissing => write!(f, "本地缓存已加密，但凭据管理器中缺少密钥"),
            Problem::WrongKey(e) => write!(f, "密钥格式无效或无法解密缓存: {e}"),
            Problem::SqlCipherUnsupported => write!(
                f,
                "当前离线构建的 rusqlite 未启用 SQLCipher 特性，仅提供密钥管理与状态检测"
            ),
            Problem::Storage(e) => write!(f, "无法读取缓存文件: {e}"),
        }
    }
}

/// Ensure a key exists in `store` when `encrypt` is requested, and validate
/// whether the runtime can open encrypted databases.
pub fn prepare_with_store(
    db: &Path,
    encrypt: bool,
    store: &dyn KeyStore,
) -> Result<Protection, Problem> {
    let state = file_state(db).map_err(|e| Problem::Storage(e.to_string()))?;
    if !encrypt {
        if state == FileState::Encrypted && !is_sqlcipher_available() {
            return Err(Problem::SqlCipherUnsupported);
        }
        return Ok(Protection::Plain);
    }

    if !is_sqlcipher_available() {
        return Err(Problem::SqlCipherUnsupported);
    }

    let key = match store.read().map_err(Problem::KeyringUnavailable)? {
        Some(mut raw) => {
            let parsed = Key::from_hex(&raw)
                .ok_or_else(|| Problem::WrongKey("密钥长度或十六进制格式不合法".to_string()));
            crate::secrets::zeroize_string(&mut raw);
            parsed?
        }
        None => {
            if state == FileState::Encrypted {
                return Err(Problem::KeyMissing);
            }
            let fresh = Key::generate().map_err(Problem::Storage)?;
            store.store(&fresh).map_err(Problem::KeyringUnavailable)?;
            fresh
        }
    };

    Ok(Protection::Encrypted(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MemStore(RefCell<Option<String>>);

    impl KeyStore for MemStore {
        fn read(&self) -> Result<Option<String>, String> {
            Ok(self.0.borrow().clone())
        }

        fn store(&self, key: &Key) -> Result<(), String> {
            *self.0.borrow_mut() = Some(key.hex().to_string());
            Ok(())
        }
    }

    #[test]
    fn key_generation_and_hex_validation() {
        let k = Key::generate().unwrap();
        assert_eq!(k.hex().len(), 64);
        assert_eq!(Key::from_hex(&k.hex().to_uppercase()), Some(k));
        assert!(Key::from_hex("too-short").is_none());
    }

    #[test]
    fn plain_file_detection_and_sqlcipher_boundary() {
        let dir = std::env::temp_dir().join(format!("hylki-at-rest-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("test.db");
        std::fs::write(&db, b"SQLite format 3\0rest").unwrap();
        assert_eq!(file_state(&db).unwrap(), FileState::Plain);

        let store = MemStore(RefCell::new(None));
        let res = prepare_with_store(&db, true, &store);
        assert_eq!(res, Err(Problem::SqlCipherUnsupported));
        // SQLCipher 不可用时，不得提前生成并写入密钥到 KeyStore。
        assert!(store.read().unwrap().is_none());
        assert_eq!(
            WindowsKeyringStore::default().service,
            crate::secrets::current_service_name()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_debug_redaction_and_file_state_edge_cases() {
        let key = Key::generate().unwrap();
        assert_eq!(format!("{key:?}"), "Key(..)");
        assert!(Key::from_hex(&"z".repeat(64)).is_none());

        let dir =
            std::env::temp_dir().join(format!("kitemail-at-rest-edge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("missing.db");
        assert_eq!(file_state(&missing).unwrap(), FileState::Missing);

        let empty = dir.join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(file_state(&empty).unwrap(), FileState::Missing);

        let store = MemStore(RefCell::new(None));
        assert_eq!(
            prepare_with_store(&missing, false, &store).unwrap(),
            Protection::Plain
        );

        let encrypted = dir.join("cipher.db");
        std::fs::write(&encrypted, b"not-sqlite-header-bytes").unwrap();
        assert_eq!(file_state(&encrypted).unwrap(), FileState::Encrypted);
        assert_eq!(
            prepare_with_store(&encrypted, false, &store),
            Err(Problem::SqlCipherUnsupported)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_inner_drop_zeroizes_secret_bytes() {
        let mut inner = std::mem::ManuallyDrop::new(KeyInner([b'a'; 64]));
        // SAFETY: `inner` is owned and never dropped again after `ManuallyDrop::drop`.
        unsafe { std::mem::ManuallyDrop::drop(&mut inner) };
        assert!(inner.0.iter().all(|&b| b == 0));
    }
}
