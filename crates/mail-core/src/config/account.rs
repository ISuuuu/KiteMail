use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::instances::{
    default_installed_registry_dir, has_env_data_dir_override, list_known_data_dirs_in,
};
use super::prefs::{default_true, AppPreferences, SidebarFolderRef};
use super::storage::{accounts_file_in, atomic_write_file, normalized_path_key};
use super::ACCOUNTS_LOCK;

/// Transport encryption mode for IMAP and SMTP connections.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SecurityMode {
    #[default]
    Tls,
    StartTls,
}

/// Authentication & mail transport backend for an account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthBackend {
    #[default]
    Password,
    MicrosoftGraphOAuth2,
    Pop3Smtp,
    Jmap,
}

fn default_pop3_port() -> u16 {
    995
}

fn is_default_pop3_port(port: &u16) -> bool {
    *port == 995
}

fn is_default_tls(mode: &SecurityMode) -> bool {
    *mode == SecurityMode::Tls
}

fn is_true(val: &bool) -> bool {
    *val
}

/// 发信别名配置。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SendAsAlias {
    pub name: String,
    pub email: String,
    pub reply_to: String,
    pub is_default: bool,
}

/// 多命名 HTML/文本签名配置。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NamedSignature {
    pub name: String,
    pub body: String,
    pub is_html: bool,
}

/// WP-06：账号级特殊文件夹映射与 `server_saves_sent` 策略。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpecialFoldersConfig {
    pub sent: String,
    pub drafts: String,
    pub trash: String,
    pub junk: String,
    pub archive: String,
    pub server_saves_sent: bool,
}

/// 根据邮箱域名判断 `server_saves_sent` 默认值（Gmail/Outlook/iCloud 默认 true，自建 IMAP 默认 false）。
pub fn default_server_saves_sent_for_email(email: &str) -> bool {
    let domain = email
        .trim()
        .rsplit('@')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        domain.as_str(),
        "gmail.com"
            | "googlemail.com"
            | "outlook.com"
            | "hotmail.com"
            | "live.com"
            | "msn.com"
            | "icloud.com"
            | "me.com"
            | "mac.com"
    )
}

/// Non-sensitive configuration for one mail account.
/// Passwords and OAuth refresh tokens live in Windows Credential Manager.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountConfig {
    pub id: u32,
    #[serde(default)]
    pub auth_backend: AuthBackend,
    #[serde(default)]
    pub oauth_client_id: String,
    pub display_name: String,
    pub email: String,
    /// Optional user-defined nickname shown in the sidebar and account list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Whether this account is enabled for syncing and shown in the sidebar.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional custom accent color (`#rrggbb`) for account badges and avatars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Optional emoji shown in the account circle instead of initials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    /// Optional avatar picture file name stored under `avatars/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Whether to use the provider brand icon as the default avatar when no custom avatar or emoji is set.
    #[serde(default = "default_true")]
    pub use_brand_avatar: bool,
    /// Whether this account's mail is included in unified views (All Inboxes, Starred, Sent, Archive).
    #[serde(default = "default_true")]
    pub in_unified: bool,
    /// Per-account push override (`None` follows global setting, `Some(true/false)` forces on/off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_override: Option<bool>,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: SecurityMode,
    pub imap_username: String,
    /// POP3 入站服务器主机名（`auth_backend == Pop3Smtp` 时使用）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pop3_host: String,
    /// POP3 入站端口（默认 `995`）。
    #[serde(
        default = "default_pop3_port",
        skip_serializing_if = "is_default_pop3_port"
    )]
    pub pop3_port: u16,
    /// POP3 传输加密模式（默认 `SecurityMode::Tls`）。
    #[serde(default, skip_serializing_if = "is_default_tls")]
    pub pop3_security: SecurityMode,
    /// POP3 登录用户名。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pop3_username: String,
    /// POP3 收信后是否在服务端保留副本（默认 `true`）。
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub pop3_leave_on_server: bool,
    /// POP3 在服务端保留副本的天数；`Some(n)` 表示在首次同步 `n` 天后自动从服务器删除。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pop3_delete_after_days: Option<u32>,
    /// JMAP 服务根地址或 `.well-known/jmap` 发现地址（`auth_backend == Jmap` 时使用）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub jmap_url: String,
    /// JMAP 认证用户名（留空按 Bearer Token 模式认证；非空按 HTTP Basic 模式认证）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub jmap_username: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: SecurityMode,
    pub smtp_username: String,
    pub smtp_separate_credentials: bool,
    /// Optional plain-text email signature appended to newly composed / replied / forwarded mails.
    #[serde(default)]
    pub signature: String,
    /// WP-06：缓存的 IMAP `GETQUOTAROOT` 已用字节数（`None` 表示服务端未返回配额）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_used_bytes: Option<u64>,
    /// WP-06：缓存的 IMAP `GETQUOTAROOT` 总配额字节数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_total_bytes: Option<u64>,
    /// WP-06：发信别名列表。
    #[serde(default)]
    pub aliases: Vec<SendAsAlias>,
    /// WP-06：多命名 HTML/文本签名列表。
    #[serde(default)]
    pub signatures: Vec<NamedSignature>,
    /// WP-06：新邮件默认签名索引。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_new_signature: Option<usize>,
    /// WP-06：回复/转发默认签名索引。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reply_signature: Option<usize>,
    /// WP-06：特殊文件夹映射与服务器自动保存已发送邮件开关。
    #[serde(default)]
    pub special_folders: SpecialFoldersConfig,
    /// WP-06：账号级轮询周期覆盖（`None` 跟随全局，`Some(0)` 仅手动，`Some(n)` 每 n 分钟）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_interval_minutes: Option<u32>,
    /// WP-06：`Download messages from` 天数窗口（`0` = 全部，`30` / `90` / `365`）。
    #[serde(default)]
    pub download_window_days: u32,
    /// WP-06：自动清空废纸篓天数（`0` = 从不，`7` / `14` / `30`）。
    #[serde(default)]
    pub auto_empty_trash_days: u32,
    /// WP-06：自动清空垃圾邮件天数（`0` = 从不，`7` / `14` / `30`）。
    #[serde(default)]
    pub auto_empty_junk_days: u32,
    /// WP-06：账号级隐藏文件夹路径列表。
    #[serde(default)]
    pub hidden_folders: Vec<String>,
    /// 自定义的账号本地邮件目录名（位于 `mail_data_dir` 下；`None` 时按 `email` 自动归一化推导）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_dir: Option<String>,
}

impl AccountConfig {
    /// Return the custom nickname when non-empty, otherwise fall back to email.
    pub fn display_label(&self) -> String {
        self.label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.email)
            .to_string()
    }

    /// Resolve effective push policy for this account given the global `push_enabled`.
    pub fn effective_push(&self, global_push: bool) -> bool {
        self.push_override.unwrap_or(global_push)
    }

    fn resolve_signature(&self, index: Option<usize>) -> (String, bool) {
        if !self.signatures.is_empty() {
            return index
                .and_then(|idx| self.signatures.get(idx))
                .map(|sig| (sig.body.clone(), sig.is_html))
                .unwrap_or_default();
        }
        if !self.signature.trim().is_empty() {
            return (self.signature.clone(), false);
        }
        (String::new(), false)
    }

    /// 新邮件使用的签名正文，以及它是不是 HTML。
    /// `default_new_signature == None` 表示「不使用签名」；仅在尚未迁移命名签名列表时退回旧单签名 `signature`。
    pub fn primary_signature(&self) -> (String, bool) {
        self.resolve_signature(self.default_new_signature)
    }

    /// 回复/转发使用的签名正文，以及它是不是 HTML。
    /// `default_reply_signature == None` 表示「不使用签名」。
    pub fn reply_signature(&self) -> (String, bool) {
        self.resolve_signature(self.default_reply_signature)
    }

    /// 该账号是否隐藏了远端完整路径为 `path` 的文件夹。
    ///
    /// 这是隐藏状态的唯一生效来源（审计第 7 项）：侧栏完整列表、图标窄轨与账号表单
    /// 都读这一份数据，键为「账号 ID + 远端完整路径」，与文件夹显示名无关，
    /// 因此不同账号下的同名文件夹互不影响。
    ///
    /// 注意：**隐藏 ≠ 停止后台预取 ≠ 删除本地数据**。隐藏只让侧栏不渲染该行，
    /// 同步与后台预取仍照常覆盖它，本地缓存也不受影响。若以后需要
    /// 「同步时排除隐藏文件夹」，后台文件夹选择器应调用本方法（或读 `hidden_folders`），
    /// 不要再另存一份隐藏列表。
    pub fn is_folder_hidden(&self, path: &str) -> bool {
        self.hidden_folders.iter().any(|p| p == path)
    }

    /// 设置远端完整路径 `path` 的隐藏状态，返回是否真的发生了变化（重复写入不产生变化）。
    pub fn set_folder_hidden(&mut self, path: &str, hidden: bool) -> bool {
        set_path_hidden(&mut self.hidden_folders, path, hidden)
    }

    /// 取消本账号全部隐藏文件夹，返回是否真的发生了变化。
    pub fn clear_hidden_folders(&mut self) -> bool {
        if self.hidden_folders.is_empty() {
            return false;
        }
        self.hidden_folders.clear();
        true
    }
}

impl Default for AccountConfig {
    fn default() -> Self {
        Self {
            id: 1,
            auth_backend: AuthBackend::Password,
            oauth_client_id: String::new(),
            display_name: String::new(),
            email: String::new(),
            label: None,
            enabled: true,
            color: None,
            emoji: None,
            avatar: None,
            use_brand_avatar: true,
            in_unified: true,
            push_override: None,
            imap_host: String::new(),
            imap_port: 993,
            imap_security: SecurityMode::Tls,
            imap_username: String::new(),
            pop3_host: String::new(),
            pop3_port: 995,
            pop3_security: SecurityMode::Tls,
            pop3_username: String::new(),
            pop3_leave_on_server: true,
            pop3_delete_after_days: None,
            jmap_url: String::new(),
            jmap_username: String::new(),
            smtp_host: String::new(),
            smtp_port: 465,
            smtp_security: SecurityMode::Tls,
            smtp_username: String::new(),
            smtp_separate_credentials: false,
            signature: String::new(),
            quota_used_bytes: None,
            quota_total_bytes: None,
            aliases: Vec::new(),
            signatures: Vec::new(),
            default_new_signature: None,
            default_reply_signature: None,
            special_folders: SpecialFoldersConfig::default(),
            sync_interval_minutes: None,
            download_window_days: 0,
            auto_empty_trash_days: 0,
            auto_empty_junk_days: 0,
            hidden_folders: Vec::new(),
            storage_dir: None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AccountsFile {
    #[serde(default)]
    accounts: Vec<AccountConfig>,
}

pub(in crate::config) fn load_accounts_in_unlocked(
    dir: &Path,
) -> Result<Vec<AccountConfig>, String> {
    let path = accounts_file_in(dir);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("读取账号配置失败 ({}): {e}", path.display()))?;
    let parsed: AccountsFile =
        toml::from_str(&text).map_err(|e| format!("解析账号配置失败 ({}): {e}", path.display()))?;
    Ok(parsed.accounts)
}

pub(in crate::config) fn save_accounts_in_unlocked(
    dir: &Path,
    accounts: &[AccountConfig],
) -> Result<(), String> {
    let path = accounts_file_in(dir);
    let data = AccountsFile {
        accounts: accounts.to_vec(),
    };
    let text = toml::to_string_pretty(&data).map_err(|e| format!("序列化账号配置失败: {e}"))?;
    atomic_write_file(dir, &path, &text, "账号配置", false)
}

/// Load saved non-sensitive account configurations from `dir`.
pub fn load_accounts_in(dir: &Path) -> Result<Vec<AccountConfig>, String> {
    let _guard = ACCOUNTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_accounts_in_unlocked(dir)
}

/// Persist non-sensitive account configurations into `dir`.
pub fn save_accounts_in(dir: &Path, accounts: &[AccountConfig]) -> Result<(), String> {
    let _guard = ACCOUNTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    save_accounts_in_unlocked(dir, accounts)
}

/// 审计第 7 项：在隐藏文件夹路径列表里设置 `path` 的状态，返回是否真的发生了变化。
///
/// 账号表单的勾选、侧栏右键隐藏 / 恢复共用这一份语义：键是远端完整路径，
/// 重复写入不产生变化，避免出现重复项。
pub fn set_path_hidden(paths: &mut Vec<String>, path: &str, hidden: bool) -> bool {
    let present = paths.iter().any(|p| p == path);
    if present == hidden {
        return false;
    }
    if hidden {
        paths.push(path.to_string());
    } else {
        paths.retain(|p| p != path);
    }
    true
}

/// 审计第 7 项：旧偏好隐藏记录迁移进账号配置的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HiddenFolderMigration {
    /// 成功并入账号配置的旧记录数（已存在于账号配置的重复项也计入）。
    pub migrated: usize,
    /// 找不到对应账号、按「丢弃」策略处理的旧记录。
    pub dropped: Vec<SidebarFolderRef>,
    /// `hidden_folders` 真正被改动的账号 ID（调用方据此落盘）。
    pub changed_account_ids: Vec<u32>,
}

/// 审计第 7 项：把旧偏好 `prefs.sidebar_hidden_folders` 按账号合并进
/// `accounts[*].hidden_folders`，键为「账号 ID + 远端完整路径」，重复项去重。
///
/// 只改动 `accounts`，**不清旧记录**：必须等调用方把账号配置成功落盘后，
/// 再调用 [`commit_hidden_folder_migration`] 清理，避免落盘失败丢掉用户的隐藏列表。
///
/// 旧记录指向已不存在的账号 ID 时按「丢弃」处理：账号配置里没有可写入的位置，
/// 保留下来永远不会生效，反而会在这个 ID 被复用时误隐藏新账号的文件夹。
pub fn migrate_sidebar_hidden_folders(
    accounts: &mut [AccountConfig],
    prefs: &AppPreferences,
) -> HiddenFolderMigration {
    let mut outcome = HiddenFolderMigration::default();
    let mut seen: Vec<(u32, String)> = Vec::new();
    for legacy in &prefs.sidebar_hidden_folders {
        let Some(account) = accounts.iter_mut().find(|a| a.id == legacy.account_id) else {
            outcome.dropped.push(legacy.clone());
            continue;
        };
        let key = (legacy.account_id, legacy.path.clone());
        if !seen.contains(&key) {
            seen.push(key);
            outcome.migrated += 1;
        }
        if account.set_folder_hidden(&legacy.path, true)
            && !outcome.changed_account_ids.contains(&legacy.account_id)
        {
            outcome.changed_account_ids.push(legacy.account_id);
        }
    }
    outcome
}

/// 审计第 7 项：账号配置成功落盘后清空旧偏好的隐藏记录
/// （已迁移的记录与按策略丢弃的无效记录一并清理）。
pub fn commit_hidden_folder_migration(prefs: &mut AppPreferences) {
    prefs.sidebar_hidden_folders.clear();
}

pub fn normalized_oauth_client_id(account: &AccountConfig) -> &str {
    let trimmed = account.oauth_client_id.trim();
    if account.auth_backend == AuthBackend::MicrosoftGraphOAuth2 && trimmed.is_empty() {
        crate::oauth::DEFAULT_MICROSOFT_CLIENT_ID
    } else {
        trimmed
    }
}

/// Whether stored credentials remain bound to the same account and endpoints.
pub fn same_credential_endpoint(a: &AccountConfig, b: &AccountConfig) -> bool {
    a.id == b.id && same_server_endpoints(a, b)
}

pub fn same_server_endpoints(a: &AccountConfig, b: &AccountConfig) -> bool {
    let inbound_same = match a.auth_backend {
        AuthBackend::Pop3Smtp => {
            a.pop3_host.trim().eq_ignore_ascii_case(b.pop3_host.trim())
                && a.pop3_port == b.pop3_port
                && a.pop3_security == b.pop3_security
                && a.pop3_username.trim() == b.pop3_username.trim()
        }
        AuthBackend::Jmap => {
            a.jmap_url.trim().eq_ignore_ascii_case(b.jmap_url.trim())
                && a.jmap_username.trim() == b.jmap_username.trim()
        }
        AuthBackend::Password | AuthBackend::MicrosoftGraphOAuth2 => {
            a.imap_host.trim().eq_ignore_ascii_case(b.imap_host.trim())
                && a.imap_port == b.imap_port
                && a.imap_security == b.imap_security
                && a.imap_username.trim() == b.imap_username.trim()
        }
    };
    a.email.trim().eq_ignore_ascii_case(b.email.trim())
        && a.auth_backend == b.auth_backend
        && normalized_oauth_client_id(a) == normalized_oauth_client_id(b)
        && inbound_same
        && a.smtp_host.trim().eq_ignore_ascii_case(b.smtp_host.trim())
        && a.smtp_port == b.smtp_port
        && a.smtp_security == b.smtp_security
        && a.smtp_username.trim() == b.smtp_username.trim()
        && a.smtp_separate_credentials == b.smtp_separate_credentials
}

pub(in crate::config) fn validate_shared_credential_endpoint_unlocked(
    dir: &Path,
    account: &AccountConfig,
) -> Result<(), String> {
    let dirs = if cfg!(test) || has_env_data_dir_override() {
        vec![dir.to_path_buf()]
    } else if let Some(registry) = default_installed_registry_dir() {
        list_known_data_dirs_in(&registry, dir)
    } else {
        vec![dir.to_path_buf()]
    };
    for candidate_dir in dirs {
        let same_dir = normalized_path_key(&candidate_dir) == normalized_path_key(dir);
        for other in load_accounts_in_unlocked(&candidate_dir)? {
            if same_dir && other.id == account.id {
                continue;
            }
            if other
                .email
                .trim()
                .eq_ignore_ascii_case(account.email.trim())
                && !same_server_endpoints(&other, account)
            {
                return Err("同一邮箱不能关联不同服务器的共享凭据".to_string());
            }
        }
    }
    Ok(())
}

/// Refuse to share email-keyed credentials with a different server in any known instance.
pub fn validate_shared_credential_endpoint(
    dir: &Path,
    account: &AccountConfig,
) -> Result<(), String> {
    let _accounts_guard = ACCOUNTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    validate_shared_credential_endpoint_unlocked(dir, account)
}

/// Validate only accounts actually added by the merge, before any credentials or configuration are changed.
pub fn validate_discovered_account_import(
    dir: &Path,
    existing: &[AccountConfig],
    imported: &[AccountConfig],
    merged: &[AccountConfig],
) -> Result<Vec<(u32, String)>, String> {
    let _accounts_guard = ACCOUNTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dirs = if cfg!(test) {
        list_known_data_dirs_in(dir, dir)
    } else if has_env_data_dir_override() {
        vec![dir.to_path_buf()]
    } else if let Some(registry) = default_installed_registry_dir() {
        list_known_data_dirs_in(&registry, dir)
    } else {
        vec![dir.to_path_buf()]
    };
    let mut verified = Vec::new();
    for destination in merged.iter().skip(existing.len()) {
        let source = imported
            .iter()
            .find(|a| {
                a.email
                    .trim()
                    .eq_ignore_ascii_case(destination.email.trim())
            })
            .ok_or_else(|| "导入账号来源不明确".to_string())?;
        validate_shared_credential_endpoint_unlocked(dir, destination)?;
        let mut source_verified = false;
        for peer in &dirs {
            for account in load_accounts_in_unlocked(peer)? {
                if account.id == source.id && same_credential_endpoint(&account, source) {
                    source_verified = true;
                }
            }
        }
        if source_verified {
            verified.push((source.id, source.email.clone()));
        } else if crate::secrets::has_conflicting_bound_credentials(destination)? {
            return Err("导入账号与本机已绑定其他服务器或客户端的凭据冲突".to_string());
        }
    }
    Ok(verified)
}

/// Insert or replace an account in `accounts.toml` inside `dir`.
pub fn upsert_account_in(dir: &Path, account: AccountConfig) -> Result<Vec<AccountConfig>, String> {
    let _accounts_guard = ACCOUNTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut accounts = load_accounts_in_unlocked(dir)?;
    if let Some(existing) = accounts.iter_mut().find(|a| a.id == account.id) {
        *existing = account;
    } else {
        accounts.push(account);
    }
    save_accounts_in_unlocked(dir, &accounts)?;
    Ok(accounts)
}

/// Remove `account_id` from `accounts.toml` inside `dir`.
pub fn delete_account_in(dir: &Path, account_id: u32) -> Result<Vec<AccountConfig>, String> {
    let _accounts_guard = ACCOUNTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut accounts = load_accounts_in_unlocked(dir)?;
    accounts.retain(|a| a.id != account_id);
    save_accounts_in_unlocked(dir, &accounts)?;
    Ok(accounts)
}

/// Reorder saved accounts in `accounts.toml` according to `ordered_ids`.
/// Any existing accounts not listed in `ordered_ids` are preserved in order at the end.
pub fn reorder_accounts_in(dir: &Path, ordered_ids: &[u32]) -> Result<Vec<AccountConfig>, String> {
    let _accounts_guard = ACCOUNTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut remaining = load_accounts_in_unlocked(dir)?;
    let mut reordered = Vec::with_capacity(remaining.len());
    for &id in ordered_ids {
        if let Some(pos) = remaining.iter().position(|a| a.id == id) {
            reordered.push(remaining.remove(pos));
        }
    }
    reordered.extend(remaining);
    save_accounts_in_unlocked(dir, &reordered)?;
    Ok(reordered)
}

/// Toggle `enabled` for `account_id` in `accounts.toml` inside `dir`.
pub fn set_account_enabled_in(
    dir: &Path,
    account_id: u32,
    enabled: bool,
) -> Result<Option<AccountConfig>, String> {
    let _accounts_guard = ACCOUNTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut accounts = load_accounts_in_unlocked(dir)?;
    let Some(acc) = accounts.iter_mut().find(|a| a.id == account_id) else {
        return Ok(None);
    };
    acc.enabled = enabled;
    let updated = acc.clone();
    save_accounts_in_unlocked(dir, &accounts)?;
    Ok(Some(updated))
}

/// Return the next unused account ID for `accounts`.
pub fn next_account_id(accounts: &[AccountConfig]) -> u32 {
    accounts.iter().map(|a| a.id).max().unwrap_or(0) + 1
}
