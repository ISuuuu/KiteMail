use std::path::Path;

use serde::{Deserialize, Serialize};

use super::account::{
    load_accounts_in, load_accounts_in_unlocked, same_credential_endpoint, same_server_endpoints,
    save_accounts_in_unlocked, validate_shared_credential_endpoint_unlocked, AccountConfig,
};
use super::prefs::{load_preferences_in, save_preferences_in_unlocked, AppPreferences};
use super::{ACCOUNTS_LOCK, PREFERENCES_LOCK};

/// Current portable settings backup bundle version.
pub const SETTINGS_BACKUP_VERSION: u32 = 1;

/// Portable TOML settings backup bundle (excludes passwords, OAuth tokens, and cached mail).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsBackupBundle {
    pub version: u32,
    #[serde(default)]
    pub preferences: AppPreferences,
    #[serde(default)]
    pub accounts: Vec<AccountConfig>,
}

/// Export current `preferences.toml` and `accounts.toml` in `dir` as a TOML backup string.
pub fn export_settings_bundle_in(dir: &Path) -> Result<String, String> {
    let preferences = load_preferences_in(dir)?;
    let accounts = load_accounts_in(dir)?;
    let bundle = SettingsBackupBundle {
        version: SETTINGS_BACKUP_VERSION,
        preferences,
        accounts,
    };
    toml::to_string_pretty(&bundle).map_err(|e| format!("序列化设置备份失败: {e}"))
}

/// Parse and validate a settings backup TOML bundle (`version == 1`).
pub fn parse_settings_bundle(text: &str) -> Result<SettingsBackupBundle, String> {
    let bundle: SettingsBackupBundle =
        toml::from_str(text).map_err(|e| format!("解析设置备份文件失败: {e}"))?;
    if bundle.version != SETTINGS_BACKUP_VERSION {
        return Err(format!("不支持的备份版本: {}", bundle.version));
    }
    Ok(bundle)
}

/// Sanitize imported preferences and force dangerous automation/service flags off.
pub fn sanitize_imported_preferences(bundle_prefs: &AppPreferences) -> AppPreferences {
    let mut prefs = bundle_prefs.clone();
    prefs.sanitize();
    prefs.mcp_enabled = false;
    prefs.filter_forward_delivery_confirmed = false;
    prefs.auto_empty_confirmed = false;
    prefs
}

/// Import a validated [`SettingsBackupBundle`] into `dir` without touching credentials.
/// Returns the sanitized preferences and the number of restored accounts.
pub fn import_settings_bundle_in(
    dir: &Path,
    bundle: &SettingsBackupBundle,
) -> Result<(AppPreferences, usize), String> {
    if bundle.version != SETTINGS_BACKUP_VERSION {
        return Err(format!("不支持的备份版本: {}", bundle.version));
    }
    if bundle.accounts.iter().any(|account| account.id == 0) {
        return Err("备份中存在无效的账号 ID (0)".to_string());
    }
    let _prefs_guard = PREFERENCES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _accounts_guard = ACCOUNTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let existing = load_accounts_in_unlocked(dir)?;
    let mut ids = std::collections::HashSet::new();
    if bundle
        .accounts
        .iter()
        .any(|account| !ids.insert(account.id))
    {
        return Err("备份中存在重复的账号 ID".to_string());
    }
    for account in &bundle.accounts {
        validate_shared_credential_endpoint_unlocked(dir, account)?;
        if let Some(old) = existing.iter().find(|old| old.id == account.id) {
            if !same_credential_endpoint(old, account) {
                return Err(format!(
                    "备份中账号 {} 的服务器或身份与现有账号不一致，请先手动处理账号",
                    account.id
                ));
            }
        } else if crate::secrets::has_conflicting_bound_credentials(account)? {
            return Err(format!(
                "备份中账号 {} 与本机已绑定其他服务器或客户端的凭据冲突，请先手动处理账号",
                account.id
            ));
        }
        if existing.iter().chain(bundle.accounts.iter()).any(|other| {
            other.id != account.id
                && other
                    .email
                    .trim()
                    .eq_ignore_ascii_case(account.email.trim())
                && !same_server_endpoints(other, account)
        }) {
            return Err("同一邮箱不能关联不同服务器的共享凭据".to_string());
        }
    }
    let prefs = sanitize_imported_preferences(&bundle.preferences);
    save_preferences_in_unlocked(dir, &prefs)?;
    save_accounts_in_unlocked(dir, &bundle.accounts)?;
    Ok((prefs, bundle.accounts.len()))
}
