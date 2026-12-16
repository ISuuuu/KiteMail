//! Non-sensitive account configuration and Windows local data directory paths.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

static PREFERENCES_LOCK: Mutex<()> = Mutex::new(());
static ACCOUNTS_LOCK: Mutex<()> = Mutex::new(());
static KNOWN_INSTANCES_LOCK: Mutex<()> = Mutex::new(());
static STORAGE_CONFIG_LOCK: Mutex<()> = Mutex::new(());
static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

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

pub const DEFAULT_ATTACHMENT_KEYWORDS: &str =
    "附件, 附上, 随信, 见附, attachment, attached, enclose";

/// 侧边栏收藏 / 隐藏文件夹的引用（账号 id + IMAP 路径；WP-07）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarFolderRef {
    pub account_id: u32,
    pub path: String,
}

/// 用户为自定义文件夹指定的特殊角色（WP-07「Assign Special Role」；
/// `role` 取 `inbox` / `drafts` / `sent` / `archive` / `junk` / `trash`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarFolderRole {
    pub account_id: u32,
    pub path: String,
    pub role: String,
}

/// WP-06：OpenPGP 密钥元数据条目（Windows 端持久化密钥元信息与签名/加密策略）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PgpKeyEntry {
    pub id: u32,
    pub name: String,
    pub email: String,
    pub fingerprint: String,
    pub has_secret: bool,
    pub trusted: bool,
    pub sign_by_default: bool,
    pub encrypt_by_default: bool,
    pub created_at: String,
}

/// WP-06：云存储账号配置（Nextcloud / WebDAV / S3 / Dropbox）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudStorageAccount {
    pub id: u32,
    pub provider: String,
    pub name: String,
    pub server_url: String,
    pub username: String,
    pub bucket_or_path: String,
    pub enabled: bool,
}

/// WP-06：通讯录同步源配置（CardDAV / iCloud / Nextcloud / Fastmail）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContactSourceEntry {
    pub id: u32,
    pub provider: String,
    pub name: String,
    pub server_url: String,
    pub username: String,
    pub enabled: bool,
}

/// WP-06：邮件过滤器匹配字段。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterField {
    #[default]
    From,
    To,
    Subject,
    Body,
}

/// WP-06：邮件过滤器匹配方式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterMatch {
    #[default]
    Contains,
    Equals,
    StartsWith,
    EndsWith,
}

/// WP-06：自动化过滤器规则。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterRule {
    pub id: u32,
    pub name: String,
    pub account_email: String,
    pub enabled: bool,
    pub match_all: bool,
    pub field: FilterField,
    pub matcher: FilterMatch,
    pub value: String,
    pub move_to_folder: String,
    pub archive: bool,
    pub star: bool,
    pub mark_read: bool,
    pub apply_tag: String,
    pub forward_to: String,
}

/// WP-06：智能文件夹配置。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SmartFolderConfig {
    pub id: u32,
    pub name: String,
    pub icon: String,
    pub query: String,
    pub account_email: String,
}

/// 翻译：用户自定义命名的 OpenAI 兼容接口配置。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomTranslationEndpoint {
    pub id: u32,
    pub name: String,
    pub api_url: String,
    pub model: String,
    pub prompt: String,
}

/// User interface & sync preferences persisted in `preferences.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppPreferences {
    /// Active theme identifier (e.g. `"default"`, `"rose"`).
    pub theme_id: String,
    /// Active application icon variant (`"default"` / `"midnight"` / `"emerald"` / `"amber"`).
    #[serde(default = "default_app_icon")]
    pub app_icon: String,
    /// `None` follows the OS setting; `Some(true/false)` forces dark/light.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dark_mode: Option<bool>,
    /// Denser list rows in the main window.
    pub compact_list: bool,
    /// Number of messages fetched per page.
    pub page_size: usize,
    /// Background sync interval in minutes; `0` means manual sync only.
    pub auto_sync_minutes: u32,
    /// Enable instant mail push (IMAP IDLE / fast Graph pulse).
    #[serde(default = "default_true")]
    pub push_enabled: bool,
    /// Block remote images in HTML mail bodies.
    pub block_remote_images: bool,
    /// Hide the window to the system tray instead of exiting when clicking close.
    pub close_to_minimize: bool,
    /// Hide the window to the system tray when minimizing.
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    /// Show desktop notifications when background sync finds new unread mail.
    #[serde(default = "default_true")]
    pub desktop_notifications: bool,
    /// Check GitHub releases for a newer Windows build shortly after launch.
    #[serde(default = "default_true")]
    pub check_updates: bool,
    /// Show sender and subject in desktop notifications.
    #[serde(default = "default_true")]
    pub notification_show_content: bool,
    /// UI text scale percentage (`90` / `100` / `110` / `120` / `135` / `150`).
    #[serde(default = "default_ui_text_scale_percent")]
    pub ui_text_scale_percent: u32,
    /// Whether the settings window opens directly to Mail Accounts.
    #[serde(default)]
    pub settings_open_accounts: bool,
    /// Always fold the right reader toolbar button group into overflow menu.
    #[serde(default)]
    pub reader_toolbar_fold_right: bool,
    /// Start in Focus Mode on launch.
    #[serde(default)]
    pub focus_start_enabled: bool,
    /// In Focus Mode, hide the left sidebar.
    #[serde(default = "default_true")]
    pub focus_hide_sidebar: bool,
    /// In Focus Mode, hide the message list pane.
    #[serde(default = "default_true")]
    pub focus_hide_list: bool,
    /// In Focus Mode, open messages in simplified Reader View.
    #[serde(default = "default_true")]
    pub focus_reader_view: bool,
    /// In Focus Mode, fold low-frequency reader toolbar buttons into overflow menu.
    #[serde(default = "default_true")]
    pub focus_fold_toolbar: bool,
    /// Show accounts section in the sidebar.
    #[serde(default = "default_true")]
    pub show_accounts: bool,
    /// Show Attachments entry in the sidebar footer.
    #[serde(default = "default_true")]
    pub sidebar_show_attachments: bool,
    /// Show Contacts entry in the sidebar footer.
    #[serde(default = "default_true")]
    pub sidebar_show_contacts: bool,
    /// Remember sidebar collapsed (icon rail) state across restarts.
    #[serde(default = "default_true")]
    pub remember_sidebar_collapsed: bool,
    /// Persisted sidebar collapsed (icon rail) state.
    #[serde(default)]
    pub sidebar_collapsed: bool,
    /// Unified sidebar rows visibility.
    #[serde(default = "default_true")]
    pub unified_show_inbox: bool,
    #[serde(default = "default_true")]
    pub unified_show_unread: bool,
    #[serde(default = "default_true")]
    pub unified_show_starred: bool,
    #[serde(default = "default_true")]
    pub unified_show_sent: bool,
    #[serde(default = "default_true")]
    pub unified_show_drafts: bool,
    #[serde(default = "default_true")]
    pub unified_show_archive: bool,
    /// Show unread dots instead of numeric counts in icon rail mode.
    #[serde(default = "default_true")]
    pub rail_unread_dots: bool,
    /// Show sender avatars in message list rows.
    #[serde(default = "default_true")]
    pub show_avatars: bool,
    /// Group message list rows by date headers.
    #[serde(default = "default_true")]
    pub list_group_by_date: bool,
    /// Keep the message list search bar always open.
    #[serde(default)]
    pub list_search_always_open: bool,
    /// Place the message list search bar at the bottom instead of top.
    #[serde(default)]
    pub list_search_bottom: bool,
    /// Place the multi-selection bulk bar at the bottom instead of top.
    #[serde(default)]
    pub list_bulk_bar_bottom: bool,
    /// Global default list sort; `None` means `MessageSort::DateNewest`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_default_sort: Option<crate::MessageSort>,
    /// Per-view list sort overrides keyed by the view key (`unified\t<类别>`
    /// 或 `<账号邮箱>\t<远端文件夹路径>`); views without an entry use the default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub list_view_sorts: BTreeMap<String, crate::MessageSort>,
    /// Per-view sender/recipient display overrides keyed by the same view key;
    /// views without an entry fall back to the view's own default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub list_view_recipients: BTreeMap<String, bool>,
    /// Persisted window width in logical pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_width: Option<f32>,
    /// Persisted window height in logical pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_height: Option<f32>,
    /// Whether the window was maximized when last closed/exited.
    #[serde(default)]
    pub window_maximized: bool,
    /// View opened at startup: `"unified"` (unified inbox) or `"last"`
    /// (the folder selected in the previous session).
    pub default_view: String,
    /// Last browsed unified view (`"unified"` / `"starred"` / `"sent"` /
    /// `"drafts"` / `"archive"`); restored when `default_view == "last"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_view: Option<String>,
    /// Last browsed account folder `(account_id, folder_id)`; restored when
    /// `default_view == "last"` and takes precedence over [`Self::last_view`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_folder: Option<(u32, u32)>,
    /// Show newest replies first in conversation threads (`true` = descending).
    #[serde(default = "default_true")]
    pub thread_newest_first: bool,
    /// One-time migration marker bringing pre-existing installs (`thread_newest_first = false`)
    /// up to the default (`true`) without overriding subsequent user choices.
    #[serde(default)]
    pub thread_newest_first_default_applied: bool,
    /// Automatically fold older messages when opening a multi-message thread.
    #[serde(default)]
    pub fold_older_messages: bool,
    /// Explicit thread fold mode: `"never"` / `"read"` / `"all_but_newest"`.
    /// When `None`, derived from legacy [`Self::fold_older_messages`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fold_messages_mode: Option<String>,
    /// Show attachments directly on each conversation message card.
    #[serde(default = "default_true")]
    pub card_attachments: bool,
    /// Automatic mark-as-read timing: `"shown"` / `"delay"` / `"manual"`.
    #[serde(default = "default_read_mark_mode")]
    pub read_mark_mode: String,
    /// Message body appearance theme: `"system"` / `"light"` / `"dark"`.
    #[serde(default = "default_message_theme")]
    pub message_theme: String,
    /// Show per-message Light/Dark toggle in the reader header.
    #[serde(default = "default_true")]
    pub reader_show_theme_switch: bool,
    /// Show account email pill in the reader header.
    #[serde(default = "default_true")]
    pub reader_show_account_chip: bool,
    /// Render standalone single messages inside a raised card.
    #[serde(default = "default_true")]
    pub single_message_card: bool,
    /// Always expand the recipients line in reader message cards.
    #[serde(default)]
    pub always_show_recipients: bool,
    /// Show simplified Reader View toggle button in the reader header.
    #[serde(default = "default_true")]
    pub reader_show_view_switch: bool,
    /// Default Reader View mode when opening messages: `"remember"` / `"on"` / `"off"`.
    #[serde(default = "default_reader_default_mode")]
    pub reader_default_mode: String,
    /// Default sender account email for new messages (`""` = auto / current account).
    #[serde(default)]
    pub compose_default_from: String,
    /// Whether new messages open in the main window (true) or their own window (false).
    #[serde(default = "default_true")]
    pub compose_inline: bool,
    /// Whether reply / reply-all / forward open in the main window (true) or their own window (false).
    #[serde(default = "default_true")]
    pub reply_inline: bool,
    /// Place signature above quoted text when replying or forwarding.
    #[serde(default = "default_true")]
    pub signature_above_quote: bool,
    /// One-time migration marker bringing pre-WP-04 installs (`signature_above_quote = false`)
    /// up to the default (`true`) without overriding subsequent user choices.
    #[serde(default)]
    pub signature_above_quote_default_applied: bool,
    /// Insert standard `"-- "` separator before signatures.
    #[serde(default)]
    pub signature_dashes: bool,
    /// Undo send delay in seconds (`0` disables undo send).
    #[serde(default = "default_undo_send_secs")]
    pub undo_send_secs: u32,
    /// Custom reply attribution header template (`""` uses built-in Chinese header).
    #[serde(default)]
    pub reply_header_template: String,
    /// Comma-separated keywords that trigger missing-attachment reminder before sending.
    #[serde(default = "default_attachment_keywords")]
    pub attachment_reminder_keywords: String,
    /// Show blocked remote content banner in reader cards.
    #[serde(default = "default_true")]
    pub show_remote_banner: bool,
    /// Strip common tracking parameters from HTML links when rendering messages.
    #[serde(default = "default_true")]
    pub clean_links: bool,
    /// Date display arrangement: `"system"` / `"month_first"` / `"day_first"` / `"year_first"`.
    #[serde(default = "default_system_key")]
    pub date_style: String,
    /// Clock format: `"system"` / `"12h"` / `"24h"`.
    #[serde(default = "default_system_key")]
    pub clock_style: String,
    /// Launch main window in fullscreen mode.
    #[serde(default)]
    pub start_fullscreen: bool,
    /// Place the bottom status bar at the top of the main window.
    #[serde(default)]
    pub status_bar_top: bool,
    /// Reader body zoom percentage (`50..=250`, default `100`).
    #[serde(default = "default_reader_zoom_percent")]
    pub reader_zoom_percent: u32,
    /// Enable the Gmail-style single-key shortcuts (`j` / `r` / `a` ...);
    /// Ctrl combos always work regardless of this flag.
    #[serde(default = "default_true")]
    pub single_key_shortcuts: bool,
    /// L-2：左栏（侧边栏）宽度，逻辑像素（180~280）；`None` 用默认 240。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<f32>,
    /// 侧边栏上半区（统一导航区）手动拖拽后的高度，逻辑像素；`None` 表示自动随内容撑开。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_unified_height: Option<f32>,
    /// L-2：中栏邮件列表宽度，逻辑像素（≥280）；`None` 用默认 360。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_width: Option<f32>,
    /// L-6：阅读器位置（`"right"` 右侧 / `"below"` 列表下方 / `"off"` 关闭）。
    #[serde(default = "default_reader_position")]
    pub reader_position: String,
    /// L-6：阅读器在下方时列表的高度，逻辑像素；`None` 用默认 360。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_below_height: Option<f32>,
    // ---- 专注模式（兼容映射保留既有 5 个 `focus_*` 旧字段，不迁移不丢数据） ----
    /// 专注模式下折叠列表头部（搜索 / 筛选 / 计数 / 排序收进 ⋯ 菜单）。
    #[serde(default = "default_true")]
    pub focus_list_header: bool,
    /// 专注模式下隐藏侧边栏账号分区。
    #[serde(default = "default_true")]
    pub focus_hide_accounts: bool,
    /// 专注模式下折叠统一视图行。
    #[serde(default = "default_true")]
    pub focus_fold_unified: bool,
    /// 专注模式下隐藏发件人头像。
    #[serde(default = "default_true")]
    pub focus_hide_avatars: bool,
    /// 专注模式下隐藏主题（标签胶囊随之隐藏）。
    #[serde(default)]
    pub focus_hide_subject: bool,
    /// 专注模式单行布局显示列标题。
    #[serde(default)]
    pub focus_column_headings: bool,
    /// 专注模式下隐藏星标。
    #[serde(default = "default_true")]
    pub focus_hide_stars: bool,
    /// 专注模式下隐藏附件图标。
    #[serde(default = "default_true")]
    pub focus_hide_attachment_icons: bool,
    /// 专注模式下侧边栏折叠为图标栏。
    #[serde(default = "default_true")]
    pub focus_rail_sidebar: bool,
    /// 专注模式图标栏以未读圆点代替计数。
    #[serde(default = "default_true")]
    pub focus_rail_dots: bool,
    /// 专注模式下悬停图标栏滑出完整侧边栏。
    #[serde(default)]
    pub focus_hover_expand: bool,
    /// 专注模式下折叠账号为头像。
    #[serde(default = "default_true")]
    pub focus_fold_accounts: bool,
    /// 专注模式下单击账号即折叠。
    #[serde(default)]
    pub focus_click_folds: bool,
    /// 专注模式统一视图行显示未读计数。
    #[serde(default = "default_true")]
    pub focus_unread_counts: bool,
    /// 专注模式保留「收藏」分区。
    #[serde(default = "default_true")]
    pub focus_show_favorites: bool,
    /// 专注模式保留「筛选文件夹」分区。
    #[serde(default = "default_true")]
    pub focus_show_filters: bool,
    /// 专注模式保留「标签」分区。
    #[serde(default = "default_true")]
    pub focus_show_tags: bool,
    /// 专注模式保留「联系人」分区。
    #[serde(default = "default_true")]
    pub focus_show_contacts: bool,
    /// 专注模式保留「附件」分区。
    #[serde(default = "default_true")]
    pub focus_show_attachments: bool,
    /// 专注模式保留「统一收件箱」行。
    #[serde(default = "default_true")]
    pub focus_show_inboxes: bool,
    /// 专注模式下标签胶囊置于文本下方。
    #[serde(default)]
    pub focus_tags_below: bool,
    /// 专注模式统一视图各行的显隐（星标 / 已发送 / 草稿 / 归档 / 垃圾邮件 / 废纸篓 / 稍后处理）。
    #[serde(default = "default_true")]
    pub focus_unified_starred: bool,
    #[serde(default = "default_true")]
    pub focus_unified_sent: bool,
    #[serde(default = "default_true")]
    pub focus_unified_drafts: bool,
    #[serde(default = "default_true")]
    pub focus_unified_archive: bool,
    #[serde(default = "default_true")]
    pub focus_unified_junk: bool,
    #[serde(default = "default_true")]
    pub focus_unified_trash: bool,
    #[serde(default = "default_true")]
    pub focus_unified_snoozed: bool,
    /// 专注模式消息列表摘要行数（0..=3）。
    #[serde(default = "default_focus_preview_lines")]
    pub focus_preview_lines: u32,
    /// 专注模式消息列表布局：`"cards"` / `"single_line"` / `"automatic"`。
    #[serde(default = "default_focus_layout")]
    pub focus_layout: String,
    // ---- WP-05：侧边栏 ----
    /// 统一视图导航项：显示「垃圾邮件」。
    #[serde(default = "default_true")]
    pub unified_show_junk: bool,
    /// 统一视图导航项：显示「废纸篓」。
    #[serde(default = "default_true")]
    pub unified_show_trash: bool,
    /// 统一视图导航项：显示「稍后处理」。
    #[serde(default = "default_true")]
    pub unified_show_snoozed: bool,
    /// 侧边栏显示「筛选文件夹」分区。
    #[serde(default)]
    pub sidebar_show_filtered: bool,
    /// 侧边栏显示「智能文件夹」分区。
    #[serde(default = "default_true")]
    pub sidebar_show_smart: bool,
    /// 侧边栏显示「标签」分区。
    #[serde(default = "default_true")]
    pub sidebar_show_tags: bool,
    // ---- WP-05：消息列表 ----
    /// 列表布局：`"cards"` 经典双行 / `"wide"` 宽表列视图（渲染接线随 WP-08 宽表落地）。
    #[serde(default = "default_list_layout_key")]
    pub list_layout: String,
    /// 列表摘要行数（1 / 2 / 3 行；1 行为现状，多行渲染随 WP-08 接线）。
    #[serde(default = "default_list_preview_lines")]
    pub list_preview_lines: u32,
    /// 单行宽表显示的列（`ListColumn` key 顺序表；主题列恒在）。
    #[serde(default = "default_list_columns")]
    pub list_columns: Vec<String>,
    /// 宽表模式显示列标题栏。
    #[serde(default = "default_true")]
    pub list_show_headings: bool,
    // ---- WP-05：外观 ----
    /// 阅读器工具栏左组按钮（`ToolbarItem` key 顺序表，最多 7 个）。
    #[serde(default = "default_toolbar_left")]
    pub reader_toolbar_left: Vec<String>,
    /// 阅读器工具栏右组按钮（窄窗折叠进 ⋯ 菜单）。
    #[serde(default = "default_toolbar_right")]
    pub reader_toolbar_right: Vec<String>,
    // ---- WP-05：常规 ----
    /// 按流量计费的网络连接下省流：仅收取新邮件，不预取其余内容。
    #[serde(default = "default_true")]
    pub metered_save_data: bool,
    /// 新邮件提示音开关（音频后端落地前仅存配置）。
    #[serde(default)]
    pub notification_sound_enabled: bool,
    /// 新邮件提示音（`BUILTIN_SOUNDS` 之一）。
    #[serde(default = "default_notification_sound")]
    pub notification_sound: String,
    /// 发送邮件提示音开关。
    #[serde(default)]
    pub send_sound_enabled: bool,
    /// 通知操作按钮（`NotificationButton` key，最多 3 项）。
    #[serde(default = "default_notification_buttons")]
    pub notification_buttons: Vec<String>,
    // ---- WP-05：发件人 ----
    /// 屏蔽发件人黑名单（完整邮箱或域名如 `example.com`，命中邮件待过滤点接线）。
    #[serde(default)]
    pub blocked_senders: Vec<String>,
    // ---- WP-05：隐私 ----
    /// 发件人域名与地址显示不一致时警告（仿冒横幅）。
    #[serde(default = "default_true")]
    pub show_spoof_banner: bool,
    /// 联系人无头像时向 Gravatar 查询（发送地址哈希到第三方）。
    #[serde(default)]
    pub use_gravatar: bool,
    /// 允许抓取发件人站点图标填充头像圈。
    #[serde(default)]
    pub sender_logos: bool,
    /// 已读回执策略：`"ask"` / `"always"` / `"never"`。
    #[serde(default = "default_read_receipt_policy")]
    pub read_receipt_policy: String,
    /// 前台无操作自动锁屏分钟数（`0` = 从不，默认 `15`）。
    #[serde(default = "default_app_lock_idle_minutes")]
    pub app_lock_idle_minutes: u32,
    /// 切到后台 / 最小化 / 隐藏托盘后自动锁屏策略（`"immediate"` / `"1"` / `"3"` / `"5"` / `"10"` / `"15"` / `"30"` / `"never"`，默认 `"5"`）。
    #[serde(default = "default_app_lock_background_timeout")]
    pub app_lock_background_timeout: String,
    /// Windows 系统锁屏（Win+L）或睡眠 / 休眠时立即锁定应用（默认开启）。
    #[serde(default = "default_true")]
    pub app_lock_on_system_lock: bool,
    // ---- WP-05：系统 ----
    /// 已下载邮件保留天数（`0` = 永久，常用选项：`0` / `365` / `90` / `30`）。
    #[serde(default)]
    pub keep_downloads_days: u32,
    /// 登录时自启动（Windows 注册表 `HKCU\...\Run`，见 `autostart` 模块）。
    #[serde(default)]
    pub start_at_login: bool,
    /// 邮件内链接打开方式：`"system"` / `"edge"` / `"chrome"` / `"firefox"`。
    #[serde(default = "default_link_open_mode")]
    pub link_open_mode: String,
    /// WP-07：收藏文件夹（Favorites 分区；按收藏顺序排列）。
    #[serde(default)]
    pub sidebar_favorite_folders: Vec<SidebarFolderRef>,
    /// 历史遗留隐藏文件夹列表（已由 [`AccountConfig::hidden_folders`] 取代）。
    ///
    /// 保留本字段仅用于启动时将旧版 `preferences.toml` 记录迁移进账号配置
    ///（见 [`migrate_sidebar_hidden_folders`] / [`commit_hidden_folder_migration`]）。
    #[serde(default)]
    pub sidebar_hidden_folders: Vec<SidebarFolderRef>,
    /// WP-07：自定义文件夹的特殊角色指定（覆盖按路径推断的角色分类）。
    #[serde(default)]
    pub sidebar_special_roles: Vec<SidebarFolderRole>,
    // ---- WP-06：8 个新增设置一级分类持久化字段 ----
    /// WP-06 OpenPGP：是否通过 WKD 查询收件人公钥。
    #[serde(default)]
    pub openpgp_wkd_lookup: bool,
    /// WP-06 OpenPGP：是否查询 keys.openpgp.org。
    #[serde(default)]
    pub openpgp_keyserver_lookup: bool,
    /// WP-06 OpenPGP：本地登记的 PGP 密钥列表与邮箱绑定策略。
    #[serde(default)]
    pub pgp_keys: Vec<PgpKeyEntry>,
    /// WP-06 OpenPGP：发件加密策略（`"never"` / `"auto"` / `"require"`，默认 `"auto"`）。
    /// `auto` 下收件人缺钥或引擎不可用时回退明文；`require` 下直接拦截发送并保留草稿。
    #[serde(default = "default_openpgp_outbound_policy")]
    pub openpgp_outbound_policy: String,
    /// WP-06 OpenPGP：收到加密邮件时自动调用本机 GnuPG 解密/验签（默认开启）。
    #[serde(default = "default_true")]
    pub openpgp_inbound_decrypt: bool,
    /// WP-06 云存储：超大附件自动转存云盘阈值（MB，默认 25）。
    #[serde(default = "default_cloud_threshold_mb")]
    pub cloud_auto_upload_threshold_mb: u32,
    /// WP-06 云存储：云盘账号列表。
    #[serde(default)]
    pub cloud_accounts: Vec<CloudStorageAccount>,
    /// WP-06 通讯录源：自动收集已发送/回复邮件联系人。
    #[serde(default = "default_true")]
    pub contacts_auto_collect_senders: bool,
    /// WP-06 通讯录源：CardDAV 远程通讯录同步源列表。
    #[serde(default)]
    pub contact_sources: Vec<ContactSourceEntry>,
    /// WP-06 过滤器：自动化邮件过滤规则列表。
    #[serde(default)]
    pub filter_rules: Vec<FilterRule>,
    /// WP-06 过滤器：用户已确认按规则真实投递自动转发。
    ///
    /// 历史规则可能早已填了转发目标却从未真正投递，因此默认关闭；确认前
    /// worker 只统计「本应转发」的邮件，不会静默开跑。
    #[serde(default)]
    pub filter_forward_delivery_confirmed: bool,
    /// 账号级「自动清空废纸篓 / 垃圾邮件」：用户是否已确认处理范围与永久删除含义。
    ///
    /// 历史账号配置里可能有非零天数却从未生效过，因此默认关闭；确认前 worker 不会
    /// 删除任何服务端邮件，设置页负责展示范围并要求用户明确开启。
    #[serde(default)]
    pub auto_empty_confirmed: bool,
    /// WP-06 智能文件夹：基于搜索表达式的动态虚拟文件夹列表。
    #[serde(default)]
    pub smart_folders: Vec<SmartFolderConfig>,
    /// WP-06 翻译：翻译引擎（`"off"` / `"openai_compat"` / `"deepl"` / `"google"` / `"microsoft"` / `"libretranslate"`，兼容历史值 `"local_llm"`）。
    #[serde(default = "default_translation_engine")]
    pub translation_engine: String,
    /// WP-06 翻译：服务端 URL（OpenAI 兼容内置预设/旧自定义配置）。
    #[serde(default)]
    pub translation_api_url: String,
    /// 翻译：LibreTranslate 服务端 URL（与 OpenAI 兼容地址隔离，避免切引擎互相覆盖）。
    #[serde(default)]
    pub translation_libre_url: String,
    /// 翻译：Microsoft Translator 资源区域（空表示全球资源）。
    #[serde(default)]
    pub translation_region: String,
    /// 翻译：OpenAI 兼容常用接口预设 ID（默认 `"deepseek"`，或 `"custom:<id>"` 指向自定义命名接口）。
    #[serde(default = "default_translation_openai_preset")]
    pub translation_openai_preset: String,
    /// 翻译：用户自定义命名的 OpenAI 兼容接口列表。
    #[serde(default)]
    pub translation_custom_endpoints: Vec<CustomTranslationEndpoint>,
    /// 翻译：OpenAI 兼容模型名称（空表示跟随预设默认模型）。
    #[serde(default)]
    pub translation_model: String,
    /// 翻译：OpenAI 兼容自定义翻译提示词（支持 `{{target}}`，空表示使用默认提示词）。
    #[serde(default)]
    pub translation_prompt: String,
    /// WP-06 翻译：目标语言代码（`"system"` / `"zh-Hans"` / `"en"` / `"ja"` 等）。
    #[serde(default = "default_system_key")]
    pub translation_target_language: String,
    /// WP-06 翻译：阅读器内提供一键翻译按钮。
    #[serde(default = "default_true")]
    pub translation_offer_reader: bool,
    /// WP-06 翻译：写信器内提供一键翻译按钮。
    #[serde(default)]
    pub translation_offer_composer: bool,
    /// WP-06 MCP 服务：是否启用本地 MCP Server。
    #[serde(default)]
    pub mcp_enabled: bool,
    /// WP-06 MCP 服务：Windows 命名管道 / Socket 路径。
    #[serde(default = "default_mcp_socket_path")]
    pub mcp_socket_path: String,
    /// WP-06 MCP 服务：允许 AI 助手读取邮件内容。
    #[serde(default = "default_true")]
    pub mcp_allow_read: bool,
    /// WP-06 MCP 服务：允许 AI 助手搜索邮件。
    #[serde(default = "default_true")]
    pub mcp_allow_search: bool,
    /// WP-06 MCP 服务：允许 AI 助手创建草稿。
    #[serde(default)]
    pub mcp_allow_draft: bool,
    /// WP-06 MCP 服务：允许 AI 助手标记已读/星标/标签。
    #[serde(default)]
    pub mcp_allow_modify_flags: bool,
    // ---- 手动代理配置（非敏感字段；代理密码托管在 Windows 凭据管理器）----
    /// 代理模式：`"system"` 跟随系统 / `"manual"` 手动代理 / `"direct"` 直连。
    #[serde(default = "default_proxy_mode")]
    pub proxy_mode: String,
    /// 手动代理协议：`"http"` / `"socks5"`。
    #[serde(default = "default_manual_proxy_scheme")]
    pub manual_proxy_scheme: String,
    /// 手动代理服务器主机名或 IPv4 地址。
    #[serde(default)]
    pub manual_proxy_host: String,
    /// 手动代理服务器端口（`0` 表示未设置，有效范围 `1..=65535`）。
    #[serde(default)]
    pub manual_proxy_port: u16,
    /// 手动代理用户名（可选）。
    #[serde(default)]
    pub manual_proxy_username: String,
    /// 手动代理绕过列表（支持逗号/分号/换行分隔）。
    #[serde(default)]
    pub manual_proxy_bypass: String,
}

fn default_true() -> bool {
    true
}

fn default_openpgp_outbound_policy() -> String {
    "auto".to_string()
}

fn default_ui_text_scale_percent() -> u32 {
    100
}

fn default_reader_zoom_percent() -> u32 {
    100
}

fn default_reader_position() -> String {
    "right".to_string()
}

fn default_read_mark_mode() -> String {
    "shown".to_string()
}

fn default_message_theme() -> String {
    "system".to_string()
}

fn default_reader_default_mode() -> String {
    "remember".to_string()
}

fn default_undo_send_secs() -> u32 {
    5
}

fn default_attachment_keywords() -> String {
    DEFAULT_ATTACHMENT_KEYWORDS.to_string()
}

fn default_system_key() -> String {
    "system".to_string()
}

// ---- WP-05 serde 默认值 ----

fn default_focus_preview_lines() -> u32 {
    0
}

fn default_focus_layout() -> String {
    "automatic".to_string()
}

fn default_list_layout_key() -> String {
    "cards".to_string()
}

fn default_list_preview_lines() -> u32 {
    1
}

fn default_list_columns() -> Vec<String> {
    ListColumn::to_keys(&ListColumn::DEFAULT)
}

fn default_toolbar_left() -> Vec<String> {
    ReaderToolbarLayout::default()
        .left
        .iter()
        .map(|i| i.key().to_string())
        .collect()
}

fn default_toolbar_right() -> Vec<String> {
    ReaderToolbarLayout::default()
        .right
        .iter()
        .map(|i| i.key().to_string())
        .collect()
}

fn default_notification_sound() -> String {
    BUILTIN_SOUNDS[0].to_string()
}

fn default_notification_buttons() -> Vec<String> {
    NotificationButtons::default().to_list()
}

fn default_read_receipt_policy() -> String {
    "ask".to_string()
}

fn default_app_lock_idle_minutes() -> u32 {
    15
}

fn default_app_lock_background_timeout() -> String {
    "5".to_string()
}

/// 规范化前台无操作自动锁屏分钟数（非法值回落默认 15 分钟）。
pub fn normalize_app_lock_idle_minutes(mins: u32) -> u32 {
    match mins {
        0 | 1 | 5 | 10 | 15 | 30 | 60 => mins,
        _ => 15,
    }
}

/// 规范化切到后台自动锁屏策略（非法值回落默认 `"5"`）。
pub fn normalize_app_lock_background_timeout(value: &str) -> &'static str {
    match value.trim() {
        "immediate" => "immediate",
        "1" => "1",
        "3" => "3",
        "5" => "5",
        "10" => "10",
        "15" => "15",
        "30" => "30",
        "never" => "never",
        _ => "5",
    }
}

fn default_link_open_mode() -> String {
    "system".to_string()
}

fn default_cloud_threshold_mb() -> u32 {
    25
}

fn default_translation_engine() -> String {
    "off".to_string()
}

fn default_translation_openai_preset() -> String {
    "deepseek".to_string()
}

fn default_mcp_socket_path() -> String {
    r"\\.\pipe\kitemail-mcp".to_string()
}

/// 支持的应用图标变体标识符。
pub const VALID_APP_ICONS: &[&str] = &["default", "midnight", "emerald", "amber"];

fn default_app_icon() -> String {
    "default".to_string()
}

/// 规范化应用图标变体 ID（去空白并转小写，未知值回落 `"default"`）。
pub fn normalize_app_icon(id: &str) -> &'static str {
    match id.trim().to_ascii_lowercase().as_str() {
        "midnight" => "midnight",
        "emerald" => "emerald",
        "amber" => "amber",
        _ => "default",
    }
}

fn default_proxy_mode() -> String {
    "system".to_string()
}

fn default_manual_proxy_scheme() -> String {
    "http".to_string()
}

/// Clamp reader zoom percentage to the supported `50..=250` range.
pub fn clamp_reader_zoom(percent: u32) -> u32 {
    percent.clamp(50, 250)
}

/// Supported interface text scale percentages.
pub const UI_TEXT_SCALE_STEPS: &[u32] = &[90, 100, 110, 120, 135, 150];

/// Snap/clamp UI text scale percentage to the nearest supported step (`90..=150`).
pub fn clamp_ui_text_scale(percent: u32) -> u32 {
    *UI_TEXT_SCALE_STEPS
        .iter()
        .min_by_key(|&&step| step.abs_diff(percent))
        .unwrap_or(&100)
}

/// 校验黑名单中的点分域名格式：至少两级标签，禁止首尾点、连续点、路径字符与空白。
fn is_valid_blocked_domain(domain: &str) -> bool {
    if domain.is_empty()
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
        || domain.contains('/')
        || domain.contains('\\')
    {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|l| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Extract a normalized (trimmed, lowercased) email address from a sender header
/// such as `"Alice <Alice@Example.com>"` or `"alice@example.com"`.
pub fn normalize_sender_email(sender: &str) -> String {
    let trimmed = sender.trim();
    if let (Some(open), Some(close)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if open < close {
            return trimmed[open + 1..close].trim().to_ascii_lowercase();
        }
    }
    trimmed.to_ascii_lowercase()
}

impl AppPreferences {
    /// Clamp numeric preferences to safe ranges and clear non-finite or negative layout floats.
    pub fn sanitize(&mut self) {
        self.app_icon = normalize_app_icon(&self.app_icon).to_string();
        self.page_size = self.page_size.clamp(10, 1000);
        self.reader_zoom_percent = clamp_reader_zoom(self.reader_zoom_percent);
        self.ui_text_scale_percent = clamp_ui_text_scale(self.ui_text_scale_percent);
        for dim in [
            &mut self.window_width,
            &mut self.window_height,
            &mut self.sidebar_width,
            &mut self.sidebar_unified_height,
            &mut self.list_width,
            &mut self.list_below_height,
        ] {
            if dim.is_some_and(|v| !v.is_finite() || v <= 0.0) {
                *dim = None;
            }
        }
        self.proxy_mode = match self.proxy_mode.trim().to_ascii_lowercase().as_str() {
            "system" => "system".to_string(),
            "manual" => "manual".to_string(),
            "direct" => "direct".to_string(),
            _ => default_proxy_mode(),
        };
        self.manual_proxy_scheme = match self
            .manual_proxy_scheme
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "http" => "http".to_string(),
            "socks5" => "socks5".to_string(),
            _ => default_manual_proxy_scheme(),
        };
        let trimmed_proxy_host = self.manual_proxy_host.trim();
        if trimmed_proxy_host.len() != self.manual_proxy_host.len() {
            self.manual_proxy_host = trimmed_proxy_host.to_string();
        }
        let trimmed_proxy_user = self.manual_proxy_username.trim();
        if trimmed_proxy_user.len() != self.manual_proxy_username.len() {
            self.manual_proxy_username = trimmed_proxy_user.to_string();
        }
        let trimmed_proxy_bypass = self.manual_proxy_bypass.trim();
        if trimmed_proxy_bypass.len() != self.manual_proxy_bypass.len() {
            self.manual_proxy_bypass = trimmed_proxy_bypass.to_string();
        }
    }

    /// A sender-supplied From address cannot authorize a network request.
    pub fn allow_message_images(&self, message_allowed: bool) -> bool {
        !self.block_remote_images || message_allowed
    }

    /// Resolve effective thread fold mode (`"never"`, `"read"`, or `"all_but_newest"`),
    /// migrating seamlessly from legacy [`Self::fold_older_messages`] when unset.
    pub fn effective_fold_messages_mode(&self) -> &'static str {
        match self.fold_messages_mode.as_deref() {
            Some("never") => "never",
            Some("read") => "read",
            Some("all_but_newest") => "all_but_newest",
            _ => {
                if self.fold_older_messages {
                    "all_but_newest"
                } else {
                    "never"
                }
            }
        }
    }

    /// Set thread fold mode (`"never"` / `"read"` / `"all_but_newest"`) and keep
    /// legacy [`Self::fold_older_messages`] synchronized.
    pub fn set_fold_messages_mode(&mut self, mode: &str) {
        let normalized = match mode {
            "never" => "never",
            "read" => "read",
            _ => "all_but_newest",
        };
        self.fold_messages_mode = Some(normalized.to_string());
        self.fold_older_messages = normalized != "never";
    }

    /// WP-05：解析阅读器工具栏布局（左右两组 + 未显示池）。
    pub fn reader_toolbar(&self) -> ReaderToolbarLayout {
        ReaderToolbarLayout::from_keys(&self.reader_toolbar_left, &self.reader_toolbar_right)
    }

    /// WP-05：解析单行宽表显示的列（去重、跳过未知名、主题列恒在）。
    pub fn list_columns_shown(&self) -> Vec<ListColumn> {
        ListColumn::from_keys(&self.list_columns)
    }

    /// `sender` 是否被黑名单屏蔽。完整邮箱精确匹配；裸域名（如
    /// `example.com`）匹配该域及其子域。
    pub fn is_sender_blocked(&self, sender: &str) -> bool {
        let addr = normalize_sender_email(sender);
        if addr.is_empty() {
            return false;
        }
        let domain = addr.rsplit('@').next().unwrap_or("");
        self.blocked_senders.iter().any(|entry| {
            let entry = entry.trim().to_ascii_lowercase();
            if entry.is_empty() {
                return false;
            }
            if entry.contains('@') {
                addr == entry
            } else {
                domain == entry || domain.ends_with(&format!(".{entry}"))
            }
        })
    }

    /// WP-05：加入黑名单（接受完整邮箱、`Name <addr>` 形式或裸域名；大小写
    /// 归一并去重）。返回归一化后的条目；空串或非法邮箱/域名返回 `None`。
    pub fn block_sender(&mut self, entry: &str) -> Option<String> {
        let trimmed = entry.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            return None;
        }
        // `Name <addr>` 形式：取尖括号内的地址，不允许残余尖括号或尾部杂项。
        let normalized = if let (Some(open), Some(close)) = (trimmed.rfind('<'), trimmed.rfind('>'))
        {
            if open < close && close == trimmed.len() - 1 {
                trimmed[open + 1..close].trim().to_string()
            } else {
                return None;
            }
        } else if trimmed.contains('<') || trimmed.contains('>') {
            return None;
        } else {
            trimmed
        };
        if normalized.is_empty()
            || normalized
                .chars()
                .any(|c| c.is_whitespace() || c.is_ascii_control())
        {
            return None;
        }
        // 完整邮箱需 local 与 domain 均非空且 domain 为有效点分域名；裸域名需为有效点分域名。
        if let Some((local, domain)) = normalized.split_once('@') {
            if local.is_empty()
                || local.len() > 64
                || local.starts_with('.')
                || local.ends_with('.')
                || local.contains("..")
                || local.chars().any(|c| matches!(c, '/' | '\\' | ',' | ';'))
                || domain.contains('@')
                || !is_valid_blocked_domain(domain)
            {
                return None;
            }
        } else if !is_valid_blocked_domain(&normalized) {
            return None;
        }
        if !self
            .blocked_senders
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&normalized))
        {
            self.blocked_senders.push(normalized.clone());
        }
        Some(normalized)
    }

    /// WP-05：从黑名单移除（大小写不敏感）。返回是否确有移除。
    pub fn unblock_sender(&mut self, entry: &str) -> bool {
        let normalized = entry.trim().to_ascii_lowercase();
        let before = self.blocked_senders.len();
        self.blocked_senders
            .retain(|existing| !existing.eq_ignore_ascii_case(&normalized));
        self.blocked_senders.len() != before
    }
}

impl Default for AppPreferences {
    fn default() -> Self {
        Self {
            theme_id: "system".to_string(),
            app_icon: default_app_icon(),
            dark_mode: None,
            compact_list: false,
            page_size: 100,
            auto_sync_minutes: 5,
            push_enabled: true,
            block_remote_images: true,
            close_to_minimize: true,
            minimize_to_tray: true,
            desktop_notifications: true,
            check_updates: true,
            notification_show_content: true,
            ui_text_scale_percent: 100,
            settings_open_accounts: false,
            reader_toolbar_fold_right: false,
            focus_start_enabled: false,
            focus_hide_sidebar: true,
            focus_hide_list: true,
            focus_reader_view: true,
            focus_fold_toolbar: true,
            show_accounts: true,
            sidebar_show_attachments: true,
            sidebar_show_contacts: true,
            remember_sidebar_collapsed: true,
            sidebar_collapsed: false,
            unified_show_inbox: true,
            unified_show_unread: true,
            unified_show_starred: true,
            unified_show_sent: true,
            unified_show_drafts: true,
            unified_show_archive: true,
            rail_unread_dots: true,
            show_avatars: true,
            list_group_by_date: true,
            list_search_always_open: false,
            list_search_bottom: false,
            list_bulk_bar_bottom: false,
            list_default_sort: None,
            list_view_sorts: BTreeMap::new(),
            list_view_recipients: BTreeMap::new(),
            window_width: None,
            window_height: None,
            window_maximized: false,
            default_view: "unified".to_string(),
            last_view: None,
            last_folder: None,
            thread_newest_first: true,
            thread_newest_first_default_applied: true,
            fold_older_messages: false,
            fold_messages_mode: None,
            card_attachments: true,
            read_mark_mode: "shown".to_string(),
            message_theme: "system".to_string(),
            reader_show_theme_switch: true,
            reader_show_account_chip: true,
            single_message_card: true,
            always_show_recipients: false,
            reader_show_view_switch: true,
            reader_default_mode: "remember".to_string(),
            compose_default_from: String::new(),
            compose_inline: true,
            reply_inline: true,
            signature_above_quote: true,
            signature_above_quote_default_applied: true,
            signature_dashes: false,
            undo_send_secs: 5,
            reply_header_template: String::new(),
            attachment_reminder_keywords: DEFAULT_ATTACHMENT_KEYWORDS.to_string(),
            show_remote_banner: true,
            clean_links: true,
            date_style: "system".to_string(),
            clock_style: "system".to_string(),
            start_fullscreen: false,
            status_bar_top: false,
            reader_zoom_percent: 100,
            single_key_shortcuts: true,
            sidebar_width: None,
            sidebar_unified_height: None,
            list_width: None,
            reader_position: "right".to_string(),
            list_below_height: None,
            focus_list_header: true,
            focus_hide_accounts: true,
            focus_fold_unified: true,
            focus_hide_avatars: true,
            focus_hide_subject: false,
            focus_column_headings: false,
            focus_hide_stars: true,
            focus_hide_attachment_icons: true,
            focus_rail_sidebar: true,
            focus_rail_dots: true,
            focus_hover_expand: false,
            focus_fold_accounts: true,
            focus_click_folds: false,
            focus_unread_counts: true,
            focus_show_favorites: true,
            focus_show_filters: true,
            focus_show_tags: true,
            focus_show_contacts: true,
            focus_show_attachments: true,
            focus_show_inboxes: true,
            focus_tags_below: false,
            focus_unified_starred: true,
            focus_unified_sent: true,
            focus_unified_drafts: true,
            focus_unified_archive: true,
            focus_unified_junk: true,
            focus_unified_trash: true,
            focus_unified_snoozed: true,
            focus_preview_lines: default_focus_preview_lines(),
            focus_layout: default_focus_layout(),
            unified_show_junk: true,
            unified_show_trash: true,
            unified_show_snoozed: true,
            sidebar_show_filtered: false,
            sidebar_show_smart: true,
            sidebar_show_tags: true,
            list_layout: default_list_layout_key(),
            list_preview_lines: default_list_preview_lines(),
            list_columns: default_list_columns(),
            list_show_headings: true,
            reader_toolbar_left: default_toolbar_left(),
            reader_toolbar_right: default_toolbar_right(),
            metered_save_data: true,
            notification_sound_enabled: false,
            notification_sound: default_notification_sound(),
            send_sound_enabled: false,
            notification_buttons: default_notification_buttons(),
            blocked_senders: Vec::new(),
            show_spoof_banner: true,
            use_gravatar: false,
            sender_logos: false,
            read_receipt_policy: default_read_receipt_policy(),
            app_lock_idle_minutes: default_app_lock_idle_minutes(),
            app_lock_background_timeout: default_app_lock_background_timeout(),
            app_lock_on_system_lock: true,
            keep_downloads_days: 0,
            start_at_login: false,
            link_open_mode: default_link_open_mode(),
            sidebar_favorite_folders: Vec::new(),
            sidebar_hidden_folders: Vec::new(),
            sidebar_special_roles: Vec::new(),
            openpgp_wkd_lookup: false,
            openpgp_keyserver_lookup: false,
            pgp_keys: Vec::new(),
            openpgp_outbound_policy: default_openpgp_outbound_policy(),
            openpgp_inbound_decrypt: true,
            cloud_auto_upload_threshold_mb: default_cloud_threshold_mb(),
            cloud_accounts: Vec::new(),
            contacts_auto_collect_senders: true,
            contact_sources: Vec::new(),
            filter_rules: Vec::new(),
            filter_forward_delivery_confirmed: false,
            auto_empty_confirmed: false,
            smart_folders: Vec::new(),
            translation_engine: default_translation_engine(),
            translation_api_url: String::new(),
            translation_libre_url: String::new(),
            translation_region: String::new(),
            translation_openai_preset: default_translation_openai_preset(),
            translation_custom_endpoints: Vec::new(),
            translation_model: String::new(),
            translation_prompt: String::new(),
            translation_target_language: default_system_key(),
            translation_offer_reader: true,
            translation_offer_composer: false,
            mcp_enabled: false,
            mcp_socket_path: default_mcp_socket_path(),
            mcp_allow_read: true,
            mcp_allow_search: true,
            mcp_allow_draft: false,
            mcp_allow_modify_flags: false,
            proxy_mode: default_proxy_mode(),
            manual_proxy_scheme: default_manual_proxy_scheme(),
            manual_proxy_host: String::new(),
            manual_proxy_port: 0,
            manual_proxy_username: String::new(),
            manual_proxy_bypass: String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// 可枚举配置（工具栏按钮 / 列表列 / 通知按钮）与辅助统计。
// ---------------------------------------------------------------------------

/// 内置新邮件提示音名（无音频后端时仅存配置）。
pub const BUILTIN_SOUNDS: [&str; 4] = ["click", "hum", "string", "swing"];

/// 阅读器工具栏上的一个按钮。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolbarItem {
    Reply,
    ReplyAll,
    Forward,
    Star,
    Archive,
    Snooze,
    Delete,
    Spam,
    ReadUnread,
    Tags,
    MoveTo,
    Find,
    Print,
}

impl ToolbarItem {
    pub const ALL: [ToolbarItem; 13] = [
        ToolbarItem::Reply,
        ToolbarItem::ReplyAll,
        ToolbarItem::Forward,
        ToolbarItem::Star,
        ToolbarItem::Archive,
        ToolbarItem::Snooze,
        ToolbarItem::Delete,
        ToolbarItem::Spam,
        ToolbarItem::ReadUnread,
        ToolbarItem::Tags,
        ToolbarItem::MoveTo,
        ToolbarItem::Find,
        ToolbarItem::Print,
    ];

    /// 写入配置的稳定名。
    pub fn key(self) -> &'static str {
        match self {
            ToolbarItem::Reply => "reply",
            ToolbarItem::ReplyAll => "reply_all",
            ToolbarItem::Forward => "forward",
            ToolbarItem::Star => "star",
            ToolbarItem::Archive => "archive",
            ToolbarItem::Snooze => "snooze",
            ToolbarItem::Delete => "delete",
            ToolbarItem::Spam => "spam",
            ToolbarItem::ReadUnread => "read_unread",
            ToolbarItem::Tags => "tags",
            ToolbarItem::MoveTo => "move_to",
            ToolbarItem::Find => "find",
            ToolbarItem::Print => "print",
        }
    }

    pub fn from_key(key: &str) -> Option<ToolbarItem> {
        ToolbarItem::ALL.iter().copied().find(|i| i.key() == key)
    }

    /// 设置页芯片的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            ToolbarItem::Reply => "回复",
            ToolbarItem::ReplyAll => "全部回复",
            ToolbarItem::Forward => "转发",
            ToolbarItem::Star => "星标",
            ToolbarItem::Archive => "归档",
            ToolbarItem::Snooze => "稍后处理",
            ToolbarItem::Delete => "删除",
            ToolbarItem::Spam => "垃圾邮件",
            ToolbarItem::ReadUnread => "已读 / 未读",
            ToolbarItem::Tags => "标签",
            ToolbarItem::MoveTo => "移动到",
            ToolbarItem::Find => "查找",
            ToolbarItem::Print => "打印",
        }
    }
}

/// 阅读器工具栏布局：左组（始终显示，最多 [`ReaderToolbarLayout::LEFT_MAX`] 个）、
/// 右组（窄窗折叠进 ⋯）与未显示池（两个列表都不含即隐藏）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReaderToolbarLayout {
    pub left: Vec<ToolbarItem>,
    pub right: Vec<ToolbarItem>,
}

impl Default for ReaderToolbarLayout {
    fn default() -> Self {
        ReaderToolbarLayout {
            left: vec![
                ToolbarItem::Reply,
                ToolbarItem::ReplyAll,
                ToolbarItem::Forward,
                ToolbarItem::Star,
                ToolbarItem::Archive,
                ToolbarItem::Spam,
                ToolbarItem::Delete,
            ],
            right: vec![
                ToolbarItem::Snooze,
                ToolbarItem::Tags,
                ToolbarItem::ReadUnread,
                ToolbarItem::MoveTo,
                ToolbarItem::Find,
                ToolbarItem::Print,
            ],
        }
    }
}

impl ReaderToolbarLayout {
    /// 左组最多容纳的按钮数。
    pub const LEFT_MAX: usize = 7;

    /// 从配置 key 列表重建（去重、跳过未知名、左组截断到上限）。
    pub fn from_keys(left: &[String], right: &[String]) -> Self {
        let parse = |keys: &[String]| -> Vec<ToolbarItem> {
            keys.iter()
                .filter_map(|k| ToolbarItem::from_key(k))
                .collect()
        };
        let mut layout = ReaderToolbarLayout {
            left: parse(left),
            right: parse(right),
        };
        layout.sanitize();
        layout
    }

    /// 按钮在哪一组（不在两组即隐藏）。
    pub fn side(&self, item: ToolbarItem) -> Option<ToolbarSide> {
        if self.left.contains(&item) {
            Some(ToolbarSide::Left)
        } else if self.right.contains(&item) {
            Some(ToolbarSide::Right)
        } else {
            None
        }
    }

    /// 未显示的按钮（规范顺序）。
    pub fn hidden(&self) -> Vec<ToolbarItem> {
        ToolbarItem::ALL
            .iter()
            .copied()
            .filter(|i| self.side(*i).is_none())
            .collect()
    }

    /// 把 `item` 放到 `side` 的 `index` 处（钳制）；`None` 隐藏。左组满员时不动。
    pub fn place(&mut self, item: ToolbarItem, side: Option<ToolbarSide>, index: usize) {
        if side == Some(ToolbarSide::Left)
            && !self.left.contains(&item)
            && self.left.len() >= Self::LEFT_MAX
        {
            return;
        }
        self.left.retain(|i| *i != item);
        self.right.retain(|i| *i != item);
        let list = match side {
            Some(ToolbarSide::Left) => &mut self.left,
            Some(ToolbarSide::Right) => &mut self.right,
            None => return,
        };
        let index = index.min(list.len());
        list.insert(index, item);
    }

    /// 在所属组内把 `item` 上移（`-1`）或下移（`1`）；越界即不动。
    pub fn move_within(&mut self, item: ToolbarItem, delta: isize) {
        let list = match self.side(item) {
            Some(ToolbarSide::Left) => &mut self.left,
            Some(ToolbarSide::Right) => &mut self.right,
            None => return,
        };
        if let Some(pos) = list.iter().position(|i| *i == item) {
            let next = pos as isize + delta;
            if next >= 0 && (next as usize) < list.len() {
                list.remove(pos);
                list.insert(next as usize, item);
            }
        }
    }

    /// 去重并把左组截断到上限。
    fn sanitize(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.left.retain(|i| seen.insert(*i));
        self.right.retain(|i| seen.insert(*i));
        self.left.truncate(Self::LEFT_MAX);
    }
}

/// 工具栏按钮所在侧。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolbarSide {
    Left,
    Right,
}

/// 单行宽表消息列表的一列（共 12 列）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ListColumn {
    Star,
    Replied,
    Sender,
    Recipients,
    Correspondents,
    Subject,
    Tags,
    Attachment,
    Importance,
    Account,
    Due,
    Date,
}

impl ListColumn {
    pub const ALL: [ListColumn; 12] = [
        ListColumn::Star,
        ListColumn::Replied,
        ListColumn::Sender,
        ListColumn::Recipients,
        ListColumn::Correspondents,
        ListColumn::Subject,
        ListColumn::Tags,
        ListColumn::Attachment,
        ListColumn::Importance,
        ListColumn::Account,
        ListColumn::Due,
        ListColumn::Date,
    ];

    /// 单行列表默认显示的列。
    pub const DEFAULT: [ListColumn; 7] = [
        ListColumn::Star,
        ListColumn::Replied,
        ListColumn::Sender,
        ListColumn::Subject,
        ListColumn::Tags,
        ListColumn::Attachment,
        ListColumn::Date,
    ];

    pub fn key(self) -> &'static str {
        match self {
            ListColumn::Star => "star",
            ListColumn::Replied => "replied",
            ListColumn::Sender => "sender",
            ListColumn::Recipients => "recipients",
            ListColumn::Correspondents => "correspondents",
            ListColumn::Subject => "subject",
            ListColumn::Tags => "tags",
            ListColumn::Attachment => "attachment",
            ListColumn::Importance => "importance",
            ListColumn::Account => "account",
            ListColumn::Due => "due",
            ListColumn::Date => "date",
        }
    }

    pub fn from_key(key: &str) -> Option<ListColumn> {
        ListColumn::ALL.iter().copied().find(|c| c.key() == key)
    }

    /// 设置页芯片的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            ListColumn::Star => "星标",
            ListColumn::Replied => "已回复",
            ListColumn::Sender => "发件人",
            ListColumn::Recipients => "收件人",
            ListColumn::Correspondents => "往来联系人",
            ListColumn::Subject => "主题",
            ListColumn::Tags => "标签",
            ListColumn::Attachment => "附件",
            ListColumn::Importance => "重要性",
            ListColumn::Account => "账号",
            ListColumn::Due => "截止日期",
            ListColumn::Date => "日期",
        }
    }

    /// 从保存的 key 列表还原显示列：跳过未知名并去重；主题列是占满剩余
    /// 宽度的弹性列，因此始终保留（缺省插到发件人之后）。
    pub fn from_keys(keys: &[String]) -> Vec<ListColumn> {
        let mut out: Vec<ListColumn> = Vec::new();
        for c in keys.iter().filter_map(|k| ListColumn::from_key(k)) {
            if !out.contains(&c) {
                out.push(c);
            }
        }
        if !out.contains(&ListColumn::Subject) {
            let at = out
                .iter()
                .position(|c| *c == ListColumn::Sender)
                .map(|i| i + 1)
                .unwrap_or(0);
            out.insert(at, ListColumn::Subject);
        }
        out
    }

    pub fn to_keys(columns: &[ListColumn]) -> Vec<String> {
        columns.iter().map(|c| c.key().to_string()).collect()
    }
}

/// 通知可携带的一个操作按钮。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationButton {
    MarkRead,
    Archive,
    Delete,
    Reply,
    Forward,
    Spam,
}

impl NotificationButton {
    pub const ALL: [NotificationButton; 6] = [
        NotificationButton::MarkRead,
        NotificationButton::Archive,
        NotificationButton::Delete,
        NotificationButton::Reply,
        NotificationButton::Forward,
        NotificationButton::Spam,
    ];

    pub fn key(self) -> &'static str {
        match self {
            NotificationButton::MarkRead => "mark_read",
            NotificationButton::Archive => "archive",
            NotificationButton::Delete => "delete",
            NotificationButton::Reply => "reply",
            NotificationButton::Forward => "forward",
            NotificationButton::Spam => "spam",
        }
    }

    pub fn from_key(key: &str) -> Option<NotificationButton> {
        NotificationButton::ALL
            .iter()
            .copied()
            .find(|b| b.key() == key)
    }

    /// 设置页行的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            NotificationButton::MarkRead => "标记为已读",
            NotificationButton::Archive => "归档",
            NotificationButton::Delete => "删除",
            NotificationButton::Reply => "回复",
            NotificationButton::Forward => "转发",
            NotificationButton::Spam => "标记为垃圾邮件",
        }
    }
}

/// 新邮件通知携带的操作按钮集合：六个中最多三个（Windows 通知同样只显示三条）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotificationButtons {
    pub mark_read: bool,
    pub archive: bool,
    pub delete: bool,
    pub reply: bool,
    pub forward: bool,
    pub spam: bool,
}

impl Default for NotificationButtons {
    fn default() -> Self {
        // 默认携带 标记已读 / 归档 / 删除。
        NotificationButtons {
            mark_read: true,
            archive: true,
            delete: true,
            reply: false,
            forward: false,
            spam: false,
        }
    }
}

impl NotificationButtons {
    pub const MAX: usize = 3;

    /// 全关集合（[`Self::from_list`] 的解析起点）。
    pub const NONE: Self = Self {
        mark_read: false,
        archive: false,
        delete: false,
        reply: false,
        forward: false,
        spam: false,
    };

    pub fn get(self, button: NotificationButton) -> bool {
        match button {
            NotificationButton::MarkRead => self.mark_read,
            NotificationButton::Archive => self.archive,
            NotificationButton::Delete => self.delete,
            NotificationButton::Reply => self.reply,
            NotificationButton::Forward => self.forward,
            NotificationButton::Spam => self.spam,
        }
    }

    pub fn set(&mut self, button: NotificationButton, on: bool) {
        match button {
            NotificationButton::MarkRead => self.mark_read = on,
            NotificationButton::Archive => self.archive = on,
            NotificationButton::Delete => self.delete = on,
            NotificationButton::Reply => self.reply = on,
            NotificationButton::Forward => self.forward = on,
            NotificationButton::Spam => self.spam = on,
        }
    }

    pub fn count(self) -> usize {
        NotificationButton::ALL
            .into_iter()
            .filter(|b| self.get(*b))
            .count()
    }

    /// 集已满，不能再开启下一个按钮。
    pub fn full(self) -> bool {
        self.count() >= Self::MAX
    }

    /// 某按钮的开关行当前是否可操作：已开启的随时可关；未开启的需未满员。
    pub fn row_sensitive(self, button: NotificationButton) -> bool {
        self.get(button) || !self.full()
    }

    /// 从保存的 key 列表还原（未知名跳过，超过 3 个按 ALL 顺序截断）。
    pub fn from_list(names: &[String]) -> Self {
        let mut b = Self::NONE;
        for button in NotificationButton::ALL {
            if !b.full() && names.iter().any(|n| n == button.key()) {
                b.set(button, true);
            }
        }
        b
    }

    pub fn to_list(self) -> Vec<String> {
        NotificationButton::ALL
            .into_iter()
            .filter(|b| self.get(*b))
            .map(|b| b.key().to_string())
            .collect()
    }
}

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
fn atomic_write_file(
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

pub(crate) fn is_windows_reserved_name(name: &str) -> bool {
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

fn load_preferences_in_unlocked(dir: &Path) -> Result<AppPreferences, String> {
    let path = preferences_file_in(dir);
    if !path.exists() {
        return Ok(AppPreferences::default());
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("读取偏好设置失败 ({}): {e}", path.display()))?;
    let mut prefs: AppPreferences =
        toml::from_str(&text).map_err(|e| format!("解析偏好设置失败 ({}): {e}", path.display()))?;
    // WP-04 之前生成的配置文件会把旧默认值 signature_above_quote = false 落盘；
    // 仅在内存迁移标记，不在读取路径产生隐式写盘副作用。
    if !prefs.signature_above_quote_default_applied {
        prefs.signature_above_quote_default_applied = true;
        prefs.signature_above_quote = true;
    }
    // 早期配置将旧默认值 thread_newest_first = false 落盘；仅在内存迁移标记。
    if !prefs.thread_newest_first_default_applied {
        prefs.thread_newest_first_default_applied = true;
        prefs.thread_newest_first = true;
    }
    prefs.sanitize();
    Ok(prefs)
}

fn save_preferences_in_unlocked(dir: &Path, prefs: &AppPreferences) -> Result<(), String> {
    let path = preferences_file_in(dir);
    let text = toml::to_string_pretty(prefs).map_err(|e| format!("序列化偏好设置失败: {e}"))?;
    atomic_write_file(dir, &path, &text, "偏好设置", false)
}

/// Load user preferences from `dir`; a missing file yields the defaults.
pub fn load_preferences_in(dir: &Path) -> Result<AppPreferences, String> {
    let _guard = PREFERENCES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_preferences_in_unlocked(dir)
}

/// Persist user preferences into `dir`.
pub fn save_preferences_in(dir: &Path, prefs: &AppPreferences) -> Result<(), String> {
    let _guard = PREFERENCES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    save_preferences_in_unlocked(dir, prefs)
}

fn load_accounts_in_unlocked(dir: &Path) -> Result<Vec<AccountConfig>, String> {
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

fn save_accounts_in_unlocked(dir: &Path, accounts: &[AccountConfig]) -> Result<(), String> {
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
    a.email.trim().eq_ignore_ascii_case(b.email.trim())
        && a.auth_backend == b.auth_backend
        && normalized_oauth_client_id(a) == normalized_oauth_client_id(b)
        && a.imap_host.trim().eq_ignore_ascii_case(b.imap_host.trim())
        && a.imap_port == b.imap_port
        && a.imap_security == b.imap_security
        && a.imap_username.trim() == b.imap_username.trim()
        && a.smtp_host.trim().eq_ignore_ascii_case(b.smtp_host.trim())
        && a.smtp_port == b.smtp_port
        && a.smtp_security == b.smtp_security
        && a.smtp_username.trim() == b.smtp_username.trim()
        && a.smtp_separate_credentials == b.smtp_separate_credentials
}

fn validate_shared_credential_endpoint_unlocked(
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

const KNOWN_INSTANCES_FILE: &str = "known_instances.toml";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct KnownInstancesFile {
    data_dirs: Vec<String>,
}

/// 同机其他配置目录中对目标账号邮箱及旧版数字 ID 凭据的占用情况。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PeerSecretUsage {
    pub email_in_use_elsewhere: bool,
    pub legacy_id_in_use_by_peer: bool,
}

pub(crate) fn has_env_data_dir_override() -> bool {
    std::env::var_os("KITEMAIL_DATA_DIR").is_some_and(|v| !v.is_empty())
}

fn default_installed_registry_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("KiteMail"))
}

fn read_known_instances_raw(registry_dir: &Path) -> Vec<String> {
    let path = registry_dir.join(KNOWN_INSTANCES_FILE);
    if !path.exists() {
        return Vec::new();
    }
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| toml::from_str::<KnownInstancesFile>(&s).ok())
        .map(|f| f.data_dirs)
        .unwrap_or_default()
}

/// 在指定注册目录（通常为 `%LOCALAPPDATA%\KiteMail`）中登记当前活跃配置目录，并自动清理已不存在的旧目录。
pub(crate) fn register_known_data_dir_in(
    registry_dir: &Path,
    data_dir: &Path,
) -> Result<(), String> {
    let _known_guard = KNOWN_INSTANCES_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let raw_dirs = read_known_instances_raw(registry_dir);
    let mut seen = std::collections::HashSet::new();
    let mut deduped = Vec::new();

    for raw in &raw_dirs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let candidate = Path::new(trimmed);
        if !candidate.exists() {
            continue;
        }
        let key = normalized_path_key(candidate);
        if seen.insert(key) {
            deduped.push(trimmed.to_string());
        }
    }

    let current_str = data_dir.to_string_lossy().trim().to_string();
    if !current_str.is_empty() {
        let key = normalized_path_key(data_dir);
        if seen.insert(key) {
            deduped.push(current_str);
        }
    }

    let reg_file = registry_dir.join(KNOWN_INSTANCES_FILE);
    if reg_file.exists() && deduped == raw_dirs {
        return Ok(());
    }

    let text = toml::to_string_pretty(&KnownInstancesFile { data_dirs: deduped })
        .map_err(|e| format!("序列化实例注册表失败: {e}"))?;
    atomic_write_file(registry_dir, &reg_file, &text, "实例注册表", false)
}

/// 在运行时将当前生效的 `data_dir` 登记到同机共享实例注册表（单测与 `KITEMAIL_DATA_DIR` 隔离模式跳过）。
pub fn register_known_data_dir(data_dir: &Path) {
    if cfg!(test) || has_env_data_dir_override() {
        return;
    }
    if let Some(reg_dir) = default_installed_registry_dir() {
        let _ = register_known_data_dir_in(&reg_dir, data_dir);
    }
}

/// 汇总同机所有已知有效配置目录（含当前目录、默认安装目录与注册表内现存目录），按规范路径键去重。
pub(crate) fn list_known_data_dirs_in(
    registry_dir: &Path,
    current_data_dir: &Path,
) -> Vec<PathBuf> {
    let _known_guard = KNOWN_INSTANCES_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();

    let mut push_if_new = |dir: PathBuf| {
        if dir.as_os_str().is_empty() {
            return;
        }
        let key = normalized_path_key(&dir);
        if seen.insert(key) {
            out.push(dir);
        }
    };

    push_if_new(current_data_dir.to_path_buf());
    if registry_dir.exists() {
        push_if_new(registry_dir.to_path_buf());
    }
    for raw in read_known_instances_raw(registry_dir) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = PathBuf::from(trimmed);
        if path.exists() {
            push_if_new(path);
        }
    }
    out
}

/// 统计删除 `(account_id, email)` 时，本目录其他账号及同机其他实例对其邮箱键与旧版 ID 键的占用状态。
pub(crate) fn collect_peer_secret_usage_in(
    registry_dir: &Path,
    current_data_dir: &Path,
    account_id: u32,
    email: &str,
) -> PeerSecretUsage {
    let trimmed_email = email.trim();
    let current_key = normalized_path_key(current_data_dir);
    let mut usage = PeerSecretUsage::default();

    for dir in list_known_data_dirs_in(registry_dir, current_data_dir) {
        let accounts = load_accounts_in(&dir).unwrap_or_default();
        if normalized_path_key(&dir) == current_key {
            if !trimmed_email.is_empty()
                && accounts
                    .iter()
                    .any(|a| a.id != account_id && a.email.eq_ignore_ascii_case(trimmed_email))
            {
                usage.email_in_use_elsewhere = true;
            }
            continue;
        }
        if !trimmed_email.is_empty()
            && accounts
                .iter()
                .any(|a| a.email.eq_ignore_ascii_case(trimmed_email))
        {
            usage.email_in_use_elsewhere = true;
        }
        if accounts.iter().any(|a| a.id == account_id) {
            usage.legacy_id_in_use_by_peer = true;
        }
    }
    usage
}

/// 运行时检查删除账号前是否仍需保留共享邮箱键或旧版 ID 键。
pub(crate) fn collect_peer_secret_usage(
    current_data_dir: &Path,
    account_id: u32,
    email: &str,
) -> PeerSecretUsage {
    if !cfg!(test) && !has_env_data_dir_override() {
        if let Some(reg_dir) = default_installed_registry_dir() {
            return collect_peer_secret_usage_in(&reg_dir, current_data_dir, account_id, email);
        }
    }
    collect_peer_secret_usage_in(current_data_dir, current_data_dir, account_id, email)
}

#[cfg(test)]
/// 收集同机所有已知配置目录中使用 `email` 且不与其他邮箱冲突的旧版 `account_id` 列表。
pub(crate) fn non_conflicting_legacy_ids_for_email_in(
    registry_dir: &Path,
    current_data_dir: &Path,
    email: &str,
) -> Vec<u32> {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut owned = std::collections::BTreeSet::new();
    let mut conflicting = std::collections::HashSet::new();

    for dir in list_known_data_dirs_in(registry_dir, current_data_dir) {
        for acc in load_accounts_in(&dir).unwrap_or_default() {
            let acc_email = acc.email.trim();
            if acc_email.eq_ignore_ascii_case(trimmed) {
                owned.insert(acc.id);
            } else if !acc_email.is_empty() {
                conflicting.insert(acc.id);
            }
        }
    }

    owned
        .into_iter()
        .filter(|id| !conflicting.contains(id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_roundtrip_handles_chinese_and_spaces_in_path() {
        let base = std::env::temp_dir().join("hylki test 测试目录");
        let _ = fs::remove_dir_all(&base);

        let account = AccountConfig {
            id: 1,
            auth_backend: AuthBackend::Password,
            oauth_client_id: String::new(),
            display_name: "测试账号".to_string(),
            email: "user@example.com".to_string(),
            label: Some("工作邮箱".to_string()),
            enabled: true,
            color: Some("#3584e4".to_string()),
            emoji: Some("🦊".to_string()),
            avatar: None,
            in_unified: true,
            push_override: Some(false),
            imap_host: "imap.example.com".to_string(),
            imap_port: 993,
            imap_security: SecurityMode::Tls,
            imap_username: "user@example.com".to_string(),
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: 465,
            smtp_security: SecurityMode::Tls,
            smtp_username: "user@example.com".to_string(),
            smtp_separate_credentials: false,
            signature: "Best regards,\nTester".to_string(),
            ..Default::default()
        };

        upsert_account_in(&base, account.clone()).expect("upsert should succeed");
        let loaded = load_accounts_in(&base).expect("load should succeed");
        assert_eq!(loaded, vec![account]);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn accounts_missing_signature_defaults_to_empty() {
        let base = std::env::temp_dir().join("hylki test 旧账号无签名");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let legacy_toml = r#"
[[accounts]]
id = 1
display_name = "Legacy"
email = "legacy@example.com"
imap_host = "imap.example.com"
imap_port = 993
imap_security = "Tls"
imap_username = "legacy@example.com"
smtp_host = "smtp.example.com"
smtp_port = 465
smtp_security = "Tls"
smtp_username = "legacy@example.com"
smtp_separate_credentials = false
"#;
        fs::write(accounts_file_in(&base), legacy_toml).unwrap();
        let loaded = load_accounts_in(&base).expect("load legacy account");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].signature, "");
        assert!(loaded[0].enabled);
        assert!(loaded[0].in_unified);
        assert_eq!(loaded[0].label, None);
        assert_eq!(loaded[0].color, None);
        assert_eq!(loaded[0].emoji, None);
        assert_eq!(loaded[0].avatar, None);
        assert_eq!(loaded[0].push_override, None);
        assert_eq!(loaded[0].display_label(), "legacy@example.com");
        assert!(loaded[0].effective_push(true));
        assert!(!loaded[0].effective_push(false));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn account_reorder_enable_and_avatar_import_work() {
        let base = std::env::temp_dir().join("hylki test 账号排序与头像");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let a1 = AccountConfig {
            id: 1,
            email: "one@example.com".to_string(),
            label: Some("  工作号  ".to_string()),
            push_override: Some(false),
            ..AccountConfig::default()
        };
        let a2 = AccountConfig {
            id: 2,
            email: "two@example.com".to_string(),
            push_override: Some(true),
            ..AccountConfig::default()
        };
        let a3 = AccountConfig {
            id: 3,
            email: "three@example.com".to_string(),
            ..AccountConfig::default()
        };
        assert_eq!(a1.display_label(), "工作号");
        assert!(!a1.effective_push(true));
        assert!(a2.effective_push(false));

        save_accounts_in(&base, &[a1, a2, a3]).unwrap();
        let reordered = reorder_accounts_in(&base, &[3, 1]).unwrap();
        let ids: Vec<u32> = reordered.iter().map(|a| a.id).collect();
        assert_eq!(ids, vec![3, 1, 2]);

        let toggled = set_account_enabled_in(&base, 1, false).unwrap().unwrap();
        assert!(!toggled.enabled);
        let reloaded = load_accounts_in(&base).unwrap();
        assert!(!reloaded.iter().find(|a| a.id == 1).unwrap().enabled);

        // 头像导入与路径穿越防护。
        let src_png = base.join("sample.png");
        fs::write(&src_png, b"\x89PNG\r\n\x1a\n").unwrap();
        let saved_name = import_avatar_file_in(&base, &src_png).unwrap();
        assert!(saved_name.starts_with("avatar-"));
        assert!(saved_name.ends_with(".png"));
        assert!(avatar_path_in(&base, &saved_name).is_some());
        assert!(avatar_path_in(&base, "../sample.png").is_none());
        assert!(avatar_path_in(&base, "sub/file.png").is_none());
        assert!(avatar_path_in(&base, "sub\\file.png").is_none());
        assert!(avatar_path_in(&base, "").is_none());

        let bad_ext = base.join("script.exe");
        fs::write(&bad_ext, b"MZ").unwrap();
        assert!(import_avatar_file_in(&base, &bad_ext).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn preferences_roundtrip_in_temp_dir() {
        let base = std::env::temp_dir().join("hylki test 偏好目录");
        let _ = fs::remove_dir_all(&base);

        assert_eq!(preferences_file_in(&base), base.join("preferences.toml"));

        // Missing file yields defaults without error.
        let defaults = load_preferences_in(&base).expect("load missing file");
        assert_eq!(defaults, AppPreferences::default());
        // 新用户默认主题为 `system`。
        assert_eq!(defaults.theme_id, "system");
        assert!(defaults.sidebar_favorite_folders.is_empty());
        assert!(defaults.sidebar_hidden_folders.is_empty());
        assert!(defaults.sidebar_special_roles.is_empty());
        assert_eq!(defaults.dark_mode, None);
        assert_eq!(defaults.page_size, 100);
        assert_eq!(defaults.auto_sync_minutes, 5);
        assert!(defaults.block_remote_images);

        // Round-trip including dark_mode = None (skipped in TOML output).
        let prefs = AppPreferences {
            theme_id: "rose".to_string(),
            dark_mode: Some(true),
            compact_list: true,
            page_size: 50,
            auto_sync_minutes: 0,
            block_remote_images: false,
            close_to_minimize: false,
            minimize_to_tray: false,
            desktop_notifications: false,
            window_width: Some(1440.0),
            window_height: Some(900.0),
            window_maximized: true,
            default_view: "last".to_string(),
            last_view: None,
            last_folder: None,
            thread_newest_first: false,
            fold_older_messages: false,
            reader_zoom_percent: 125,
            single_key_shortcuts: false,
            sidebar_width: None,
            sidebar_unified_height: None,
            list_width: None,
            reader_position: "right".to_string(),
            list_below_height: None,
            ..AppPreferences::default()
        };
        save_preferences_in(&base, &prefs).expect("save should succeed");
        let loaded = load_preferences_in(&base).expect("load should succeed");
        assert_eq!(loaded, prefs);

        let none_dark = AppPreferences {
            dark_mode: None,
            ..prefs.clone()
        };
        save_preferences_in(&base, &none_dark).expect("save None dark_mode should succeed");
        assert_eq!(load_preferences_in(&base).expect("reload"), none_dark);

        let _ = fs::remove_dir_all(&base);
    }

    /// WP-07：侧边栏收藏 / 隐藏 / 特殊角色字段的 TOML 往返。
    #[test]
    fn preferences_sidebar_folder_refs_roundtrip() {
        let base = std::env::temp_dir().join("hylki test 侧边栏文件夹引用");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let prefs = AppPreferences {
            sidebar_favorite_folders: vec![
                SidebarFolderRef {
                    account_id: 1,
                    path: "INBOX/Newsletters".to_string(),
                },
                SidebarFolderRef {
                    account_id: 2,
                    path: "Archive".to_string(),
                },
            ],
            sidebar_hidden_folders: vec![SidebarFolderRef {
                account_id: 1,
                path: "INBOX/LocalFolders/Old".to_string(),
            }],
            sidebar_special_roles: vec![SidebarFolderRole {
                account_id: 2,
                path: "Mail/Outbox mirror".to_string(),
                role: "sent".to_string(),
            }],
            ..AppPreferences::default()
        };
        save_preferences_in(&base, &prefs).expect("save should succeed");
        let loaded = load_preferences_in(&base).expect("load should succeed");
        assert_eq!(
            loaded.sidebar_favorite_folders,
            prefs.sidebar_favorite_folders
        );
        assert_eq!(loaded.sidebar_hidden_folders, prefs.sidebar_hidden_folders);
        assert_eq!(loaded.sidebar_special_roles, prefs.sidebar_special_roles);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn preferences_partial_file_fills_defaults() {
        let base = std::env::temp_dir().join("hylki test 偏好目录2");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            preferences_file_in(&base),
            "theme_id = 'rose'\ncompact_list = true\n",
        )
        .expect("write partial prefs");

        let loaded = load_preferences_in(&base).expect("load partial file");
        assert_eq!(loaded.theme_id, "rose");
        assert!(loaded.compact_list);
        assert_eq!(loaded.dark_mode, None);
        assert_eq!(loaded.page_size, 100);
        assert_eq!(loaded.auto_sync_minutes, 5);
        assert!(loaded.block_remote_images);

        let _ = fs::remove_dir_all(&base);
    }

    /// 阶段 3：last_view / last_folder 字段往返 + 旧文件缺字段兼容。
    #[test]
    fn preferences_last_view_and_folder_roundtrip() {
        let base = std::env::temp_dir().join("hylki test 偏好上次视图");
        let _ = fs::remove_dir_all(&base);

        // 旧格式文件（无 last_view / last_folder 字段）加载后为 None。
        fs::create_dir_all(&base).unwrap();
        fs::write(
            preferences_file_in(&base),
            "theme_id = 'default'\ndefault_view = 'last'\n",
        )
        .expect("write legacy prefs");
        let legacy = load_preferences_in(&base).expect("load legacy file");
        assert_eq!(legacy.last_view, None);
        assert_eq!(legacy.last_folder, None);

        // 往返：同时持久化 last_view 与 last_folder。
        let prefs = AppPreferences {
            last_view: Some("sent".to_string()),
            last_folder: Some((3, 17)),
            ..AppPreferences::default()
        };
        save_preferences_in(&base, &prefs).expect("save should succeed");
        let loaded = load_preferences_in(&base).expect("load should succeed");
        assert_eq!(loaded.last_view.as_deref(), Some("sent"));
        assert_eq!(loaded.last_folder, Some((3, 17)));
        assert_eq!(loaded, prefs);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn preferences_tray_notifications_and_window_geometry_compat() {
        let base = std::env::temp_dir().join("hylki test 托盘与窗口几何");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 旧格式 TOML（缺少新字段）应自动填充向后兼容默认值。
        fs::write(
            preferences_file_in(&base),
            "theme_id = 'default'\nclose_to_minimize = true\n",
        )
        .expect("write legacy prefs");
        let legacy = load_preferences_in(&base).expect("load legacy file");
        assert!(legacy.minimize_to_tray);
        assert!(legacy.desktop_notifications);
        assert_eq!(legacy.window_width, None);
        assert_eq!(legacy.window_height, None);
        assert!(!legacy.window_maximized);
        // 阶段 3：旧文件缺 single_key_shortcuts 字段时默认开启。
        assert!(legacy.single_key_shortcuts);

        // 完整往返保存与读取。
        let custom = AppPreferences {
            minimize_to_tray: false,
            desktop_notifications: false,
            window_width: Some(1520.0),
            window_height: Some(920.0),
            window_maximized: true,
            ..AppPreferences::default()
        };
        save_preferences_in(&base, &custom).expect("save custom prefs");
        let reloaded = load_preferences_in(&base).expect("reload custom prefs");
        assert_eq!(reloaded, custom);

        let _ = fs::remove_dir_all(&base);
    }

    /// L-2/L-6：布局字段（宽度 / 阅读器位置 / 下方列表高度）默认值、旧文件兼容与往返。
    #[test]
    fn preferences_layout_fields_defaults_and_roundtrip() {
        let base = std::env::temp_dir().join("hylki test 偏好布局字段");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 旧格式文件（无布局字段）加载后回落默认值。
        fs::write(
            preferences_file_in(&base),
            "theme_id = 'default'\npage_size = 50\n",
        )
        .expect("write legacy prefs");
        let legacy = load_preferences_in(&base).expect("load legacy file");
        assert_eq!(legacy.sidebar_width, None);
        assert_eq!(legacy.sidebar_unified_height, None);
        assert_eq!(legacy.list_width, None);
        assert_eq!(legacy.reader_position, "right");
        assert_eq!(legacy.list_below_height, None);

        // 往返：持久化全部布局字段。
        let prefs = AppPreferences {
            sidebar_width: Some(208.0),
            sidebar_unified_height: Some(216.0),
            list_width: Some(640.0),
            reader_position: "below".to_string(),
            list_below_height: Some(420.0),
            ..AppPreferences::default()
        };
        save_preferences_in(&base, &prefs).expect("save should succeed");
        let loaded = load_preferences_in(&base).expect("load should succeed");
        assert_eq!(loaded, prefs);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reader_defaults_and_zoom_clamping_work() {
        let prefs = AppPreferences::default();
        // 默认值：按时间倒序排列会话卡片、不自动折叠会话。
        assert!(prefs.thread_newest_first);
        assert!(!prefs.fold_older_messages);
        assert_eq!(prefs.reader_zoom_percent, 100);
        // 阶段 3：单键快捷键默认开启。
        assert!(prefs.single_key_shortcuts);

        // 字号范围钳制在 50..=250。
        assert_eq!(clamp_reader_zoom(40), 50);
        assert_eq!(clamp_reader_zoom(50), 50);
        assert_eq!(clamp_reader_zoom(100), 100);
        assert_eq!(clamp_reader_zoom(220), 220);
        assert_eq!(clamp_reader_zoom(260), 250);
    }

    #[test]
    fn compose_and_reply_inline_preferences_roundtrip() {
        let defaults = AppPreferences::default();
        assert!(defaults.compose_inline);
        assert!(defaults.reply_inline);

        let toml_str = "compose_inline = false\nreply_inline = false\n";
        let parsed: AppPreferences = toml::from_str(toml_str).expect("parse toml");
        assert!(!parsed.compose_inline);
        assert!(!parsed.reply_inline);
    }

    #[test]
    fn empty_preferences_file_yields_linux_aligned_defaults() {
        let base = std::env::temp_dir().join("hylki test 空偏好默认值");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 空文件走 serde 反序列化路径：全部字段按 serde/Default 回落，
        // 应与 `AppPreferences::default()` 完全一致。
        fs::write(preferences_file_in(&base), "").expect("write empty prefs");
        let parsed = load_preferences_in(&base).expect("load empty file");
        assert_eq!(parsed, AppPreferences::default());

        // 1. 会话内按时间倒序排列（最新回复置顶）。
        assert!(parsed.thread_newest_first);
        // 2. 打开会话时不折叠较早邮件（"never"）。
        assert!(!parsed.fold_older_messages);
        assert_eq!(parsed.effective_fold_messages_mode(), "never");
        // 3. 收件人行默认不固定展开。
        assert!(!parsed.always_show_recipients);
        // 4. 签名默认位于引用内容上方。
        assert!(parsed.signature_above_quote);
        // 5. 签名前默认不插入 "-- " 分隔符。
        assert!(!parsed.signature_dashes);
        // 6. 专注模式默认开启简化阅读视图。
        assert!(parsed.focus_reader_view);
        // 7. 默认记住侧边栏折叠状态。
        assert!(parsed.remember_sidebar_collapsed);
        // 8. 窄栏模式默认以未读圆点代替计数。
        assert!(parsed.rail_unread_dots);
        // 9. 撤销发送默认 5 秒（档位 UI 提供 0/3/5/10/20/30）。
        assert_eq!(parsed.undo_send_secs, 5);
        // 10. 阅读器缩放默认 100%，档位范围扩展为 50..=250。
        assert_eq!(parsed.reader_zoom_percent, 100);
        assert_eq!(clamp_reader_zoom(250), 250);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn fold_mode_migration_and_ui_text_scale_clamp() {
        let mut legacy_true = AppPreferences {
            fold_older_messages: true,
            fold_messages_mode: None,
            ..AppPreferences::default()
        };
        assert_eq!(legacy_true.effective_fold_messages_mode(), "all_but_newest");

        let legacy_false = AppPreferences {
            fold_older_messages: false,
            fold_messages_mode: None,
            ..AppPreferences::default()
        };
        assert_eq!(legacy_false.effective_fold_messages_mode(), "never");

        legacy_true.set_fold_messages_mode("read");
        assert_eq!(legacy_true.effective_fold_messages_mode(), "read");
        assert!(legacy_true.fold_older_messages);

        legacy_true.set_fold_messages_mode("never");
        assert_eq!(legacy_true.effective_fold_messages_mode(), "never");
        assert!(!legacy_true.fold_older_messages);

        assert_eq!(clamp_ui_text_scale(80), 90);
        assert_eq!(clamp_ui_text_scale(102), 100);
        assert_eq!(clamp_ui_text_scale(136), 135);
        assert_eq!(clamp_ui_text_scale(200), 150);
    }

    #[test]
    fn settings_backup_bundle_roundtrip_and_version_validation() {
        let base = std::env::temp_dir().join("hylki test 设置备份往返");
        let restore = std::env::temp_dir().join("hylki test 设置备份还原");
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&restore);

        let prefs = AppPreferences {
            theme_id: "midnight".to_string(),
            undo_send_secs: 10,
            date_style: "year_first".to_string(),
            clock_style: "24h".to_string(),
            ..Default::default()
        };
        save_preferences_in(&base, &prefs).expect("save prefs");
        upsert_account_in(
            &base,
            AccountConfig {
                id: 1,
                email: "alice@example.com".to_string(),
                display_name: "Alice".to_string(),
                ..AccountConfig::default()
            },
        )
        .expect("save account");

        let exported = export_settings_bundle_in(&base).expect("export bundle");
        let parsed = parse_settings_bundle(&exported).expect("parse exported bundle");
        assert_eq!(parsed.version, SETTINGS_BACKUP_VERSION);
        assert_eq!(parsed.preferences.theme_id, "midnight");
        assert_eq!(parsed.preferences.undo_send_secs, 10);
        assert_eq!(parsed.accounts.len(), 1);

        let (restored_prefs, count) =
            import_settings_bundle_in(&restore, &parsed).expect("import bundle");
        assert_eq!(count, 1);
        assert_eq!(restored_prefs, parsed.preferences);
        assert_eq!(load_preferences_in(&restore).unwrap(), restored_prefs);
        assert_eq!(load_accounts_in(&restore).unwrap(), parsed.accounts);

        // 版本不匹配或格式错误应拒绝。
        let bad_ver = exported.replace("version = 1", "version = 99");
        assert!(parse_settings_bundle(&bad_ver).is_err());
        assert!(parse_settings_bundle("not = [valid").is_err());

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&restore);
    }

    #[test]
    fn backup_rejects_changed_endpoints_before_writing_preferences() {
        let dir =
            std::env::temp_dir().join(format!("hylki-backup-endpoint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let account = AccountConfig {
            id: 991,
            email: "backup-security@example.invalid".to_string(),
            imap_host: "original.example.invalid".to_string(),
            ..Default::default()
        };
        save_accounts_in(&dir, std::slice::from_ref(&account)).unwrap();
        let prefs = AppPreferences::default();
        save_preferences_in(&dir, &prefs).unwrap();
        let mut replacement = account.clone();
        replacement.imap_host = "attacker.example.invalid".to_string();
        let mut changed_prefs = prefs.clone();
        changed_prefs.theme_id = "modified".to_string();
        let bundle = SettingsBackupBundle {
            version: SETTINGS_BACKUP_VERSION,
            preferences: changed_prefs,
            accounts: vec![replacement],
        };
        assert!(import_settings_bundle_in(&dir, &bundle).is_err());
        assert_eq!(load_accounts_in(&dir).unwrap(), vec![account]);
        assert_eq!(load_preferences_in(&dir).unwrap(), prefs);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_rejects_changed_oauth_client_id_and_normalizes_default_client() {
        let mut a = AccountConfig {
            id: 10,
            auth_backend: AuthBackend::MicrosoftGraphOAuth2,
            email: "oauth@example.invalid".to_string(),
            imap_host: "outlook.office365.com".to_string(),
            smtp_host: "smtp.office365.com".to_string(),
            ..AccountConfig::default()
        };
        let mut b = a.clone();
        b.oauth_client_id = crate::oauth::DEFAULT_MICROSOFT_CLIENT_ID.to_string();
        assert!(same_server_endpoints(&a, &b));

        let dir =
            std::env::temp_dir().join(format!("hylki-backup-oauth-client-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        save_accounts_in(&dir, &[a.clone()]).unwrap();
        let prefs = AppPreferences::default();
        save_preferences_in(&dir, &prefs).unwrap();

        a.oauth_client_id = "attacker-client-id".to_string();
        let mut changed_prefs = prefs.clone();
        changed_prefs.theme_id = "modified".to_string();
        let bundle = SettingsBackupBundle {
            version: SETTINGS_BACKUP_VERSION,
            preferences: changed_prefs,
            accounts: vec![a],
        };
        assert!(import_settings_bundle_in(&dir, &bundle).is_err());
        assert_eq!(load_preferences_in(&dir).unwrap(), prefs);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn allow_message_images_respects_block_remote_images() {
        let mut prefs = AppPreferences {
            block_remote_images: true,
            ..Default::default()
        };
        assert!(!prefs.allow_message_images(false));
        assert!(prefs.allow_message_images(true));
        prefs.block_remote_images = false;
        assert!(prefs.allow_message_images(false));
    }

    #[test]
    fn legacy_allowed_remote_senders_toml_is_ignored_compatibly() {
        let legacy_prefs_toml = r#"
theme_id = "midnight"
undo_send_secs = 12
block_remote_images = true
allowed_remote_senders = ["legacy@example.com"]
"#;
        let parsed: AppPreferences =
            toml::from_str(legacy_prefs_toml).expect("legacy preferences toml should parse");
        assert_eq!(parsed.theme_id, "midnight");
        assert_eq!(parsed.undo_send_secs, 12);
        assert!(parsed.block_remote_images);
        assert_eq!(parsed.reader_zoom_percent, 100);
        assert!(parsed.single_key_shortcuts);

        let legacy_bundle_toml = r#"
version = 1

[preferences]
theme_id = "midnight"
undo_send_secs = 12
block_remote_images = true
allowed_remote_senders = ["legacy@example.com"]
"#;
        let bundle =
            parse_settings_bundle(legacy_bundle_toml).expect("legacy settings bundle should parse");
        assert_eq!(bundle.version, SETTINGS_BACKUP_VERSION);
        assert_eq!(bundle.preferences.theme_id, "midnight");
        assert_eq!(bundle.preferences.undo_send_secs, 12);
        assert!(bundle.preferences.block_remote_images);
        assert_eq!(bundle.preferences.reader_zoom_percent, 100);
    }

    #[test]
    fn legacy_app_icon_toml_is_ignored_compatibly() {
        let legacy_prefs_toml = r#"
theme_id = "rose"
ui_text_scale_percent = 110
app_icon = "default"
"#;
        let parsed: AppPreferences =
            toml::from_str(legacy_prefs_toml).expect("legacy app_icon toml should parse");
        assert_eq!(parsed.theme_id, "rose");
        assert_eq!(parsed.ui_text_scale_percent, 110);
        assert_eq!(parsed.app_icon, "default");
        assert!(parsed.block_remote_images);

        let legacy_bundle_toml = r#"
version = 1

[preferences]
theme_id = "rose"
ui_text_scale_percent = 110
app_icon = "default"
"#;
        let bundle = parse_settings_bundle(legacy_bundle_toml)
            .expect("legacy settings bundle with app_icon should parse");
        assert_eq!(bundle.version, SETTINGS_BACKUP_VERSION);
        assert_eq!(bundle.preferences.theme_id, "rose");
        assert_eq!(bundle.preferences.ui_text_scale_percent, 110);
        assert_eq!(bundle.preferences.app_icon, "default");

        // 已知变体保留，未知或非规范写法经 sanitize() 规范化/回落 "default"。
        for variant in VALID_APP_ICONS {
            let mut prefs = AppPreferences {
                app_icon: format!("  {}  ", variant.to_ascii_uppercase()),
                ..AppPreferences::default()
            };
            prefs.sanitize();
            assert_eq!(prefs.app_icon, *variant);
        }
        let mut unknown = AppPreferences {
            app_icon: "nonexistent-icon".to_string(),
            ..AppPreferences::default()
        };
        unknown.sanitize();
        assert_eq!(unknown.app_icon, "default");
    }

    #[test]
    fn discovered_import_ignores_skipped_accounts() {
        let dir = std::env::temp_dir().join(format!("hylki-skip-import-{}", std::process::id()));
        let existing = AccountConfig {
            id: 1,
            email: "same@example.invalid".to_string(),
            ..AccountConfig::default()
        };
        let skipped = AccountConfig {
            id: 99,
            email: " SAME@example.invalid ".to_string(),
            imap_host: "attacker.invalid".to_string(),
            ..AccountConfig::default()
        };
        let (merged, added) = crate::cache::merge_imported_accounts(
            std::slice::from_ref(&existing),
            std::slice::from_ref(&skipped),
        );
        assert_eq!(added, 0);
        assert!(validate_discovered_account_import(&dir, &[existing], &[skipped], &merged).is_ok());
    }

    #[test]
    fn backup_rejects_duplicate_ids_before_any_write() {
        let dir = std::env::temp_dir().join(format!("hylki-duplicate-id-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let original = AppPreferences::default();
        save_preferences_in(&dir, &original).unwrap();
        let account = AccountConfig {
            id: 5,
            email: "duplicate@example.invalid".to_string(),
            ..AccountConfig::default()
        };
        let mut changed = original.clone();
        changed.theme_id = "changed".to_string();
        let bundle = SettingsBackupBundle {
            version: SETTINGS_BACKUP_VERSION,
            preferences: changed,
            accounts: vec![account.clone(), account],
        };
        assert!(import_settings_bundle_in(&dir, &bundle).is_err());
        assert_eq!(load_preferences_in(&dir).unwrap(), original);
        assert!(!accounts_file_in(&dir).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- WP-05 ----

    /// WP-05：空偏好文件反序列化后应与 `AppPreferences::default()` 完全一致。
    #[test]
    fn wp05_empty_preferences_file_yields_defaults() {
        let base = std::env::temp_dir().join("hylki test wp05 空偏好默认");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(preferences_file_in(&base), "").expect("write empty prefs");
        let parsed = load_preferences_in(&base).expect("load empty file");
        assert_eq!(parsed, AppPreferences::default());
        let _ = fs::remove_dir_all(&base);
    }

    /// 专注模式全部布尔默认值（含 2 个 Windows 专属行为位），共 34 项。
    #[test]
    fn wp05_focus_mode_defaults_match_linux() {
        let p = AppPreferences::default();
        // 分组 1 专注模式（enabled 为运行时状态不持久化）。
        assert!(!p.focus_start_enabled); // start_focused
                                         // Windows 专属：隐藏侧边栏 / 隐藏列表窗格。
        assert!(p.focus_hide_sidebar);
        assert!(p.focus_hide_list);
        // 分组 2 侧边栏。
        assert!(p.focus_rail_sidebar);
        assert!(p.focus_unread_counts);
        assert!(p.focus_rail_dots);
        assert!(!p.focus_hover_expand);
        assert!(p.focus_hide_accounts);
        assert!(p.focus_fold_accounts);
        assert!(!p.focus_click_folds);
        assert!(p.focus_fold_unified);
        // 分组 3 统一视图。
        assert!(p.focus_show_inboxes);
        assert!(p.focus_unified_starred);
        assert!(p.focus_unified_sent);
        assert!(p.focus_unified_drafts);
        assert!(p.focus_unified_archive);
        assert!(p.focus_unified_junk);
        assert!(p.focus_unified_trash);
        assert!(p.focus_unified_snoozed);
        // 分组 4 分区。
        assert!(p.focus_show_favorites);
        assert!(p.focus_show_filters);
        assert!(p.focus_show_tags);
        assert!(p.focus_show_contacts);
        assert!(p.focus_show_attachments);
        // 分组 5 消息列表。
        assert_eq!(p.focus_layout, "automatic");
        assert!(!p.focus_column_headings);
        assert_eq!(p.focus_preview_lines, 0);
        assert!(p.focus_list_header);
        assert!(p.focus_hide_avatars);
        assert!(!p.focus_hide_subject);
        assert!(!p.focus_tags_below);
        assert!(p.focus_hide_stars);
        assert!(p.focus_hide_attachment_icons);
        // 分组 6 阅读（旧字段复用：reader_toolbar / reader_view）。
        assert!(p.focus_fold_toolbar); // reader_toolbar
        assert!(p.focus_reader_view); // reader_view
    }

    /// WP-05：旧版 preferences.toml（仅有 5 个旧专注字段、无新字段）加载后
    /// 新字段按默认值补齐，旧值保持不变（兼容映射不丢用户数据）。
    #[test]
    fn wp05_legacy_focus_fields_keep_values_and_fill_new_defaults() {
        let base = std::env::temp_dir().join("hylki test wp05 旧专注字段");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            preferences_file_in(&base),
            "focus_start_enabled = true\nfocus_reader_view = false\nfocus_hide_sidebar = false\n",
        )
        .expect("write legacy prefs");
        let p = load_preferences_in(&base).expect("load legacy file");
        assert!(p.focus_start_enabled);
        assert!(!p.focus_reader_view);
        assert!(!p.focus_hide_sidebar);
        // 新字段回落默认值。
        assert!(p.focus_list_header);
        assert!(p.focus_unified_starred);
        assert_eq!(p.focus_layout, "automatic");
        let _ = fs::remove_dir_all(&base);
    }

    /// WP-05：黑名单添加 / 移除与邮箱、域名（含子域）匹配语义。
    #[test]
    fn wp05_blocked_senders_add_remove_and_matching() {
        let mut p = AppPreferences::default();
        assert!(p.blocked_senders.is_empty());
        assert!(!p.is_sender_blocked("News <news@spam.example.com>"));

        // 完整邮箱：大小写归一去重。
        assert_eq!(
            p.block_sender("Spam <News@SPAM.example.com>").as_deref(),
            Some("news@spam.example.com")
        );
        assert_eq!(p.blocked_senders.len(), 1);
        assert_eq!(
            p.block_sender("news@spam.example.com").as_deref(),
            Some("news@spam.example.com")
        );
        assert_eq!(p.blocked_senders.len(), 1, "重复添加不产生重复项");

        // 完整邮箱只精确匹配该地址，不放宽到整个域。
        assert!(p.is_sender_blocked("News@Spam.example.com"));
        assert!(!p.is_sender_blocked("bob@spam.example.com"));

        // 裸域名：匹配该域及子域，不匹配相似域。
        assert_eq!(
            p.block_sender("Spam <dan@SPAM.example.com>").as_deref(),
            Some("dan@spam.example.com")
        );
        assert_eq!(
            p.block_sender("spam.example.com").as_deref(),
            Some("spam.example.com")
        );
        assert_eq!(
            p.block_sender("Example.ORG").as_deref(),
            Some("example.org")
        );
        assert!(p.is_sender_blocked("bob@spam.example.com"));
        assert!(p.is_sender_blocked("alice@sub.spam.example.com"));
        assert!(p.is_sender_blocked("dan@example.ORG"));
        assert!(!p.is_sender_blocked("eve@notspam.example.com"));
        assert!(!p.is_sender_blocked("bad@example.org.evil.com"));

        // 无效条目拒绝。
        assert_eq!(p.block_sender("   "), None);
        assert_eq!(p.block_sender("user@"), None);
        assert_eq!(p.block_sender("a@"), None);
        assert_eq!(p.block_sender("@spam.com"), None);
        assert_eq!(p.block_sender("foo bar"), None);
        assert_eq!(p.block_sender("a b@spam.com"), None);
        assert_eq!(p.block_sender("path/to"), None);
        assert_eq!(p.block_sender(".spam.com"), None);
        assert_eq!(p.block_sender("spam.com."), None);
        assert_eq!(p.block_sender("spam..com"), None);
        assert_eq!(p.block_sender("a@localhost"), None);
        assert_eq!(p.block_sender("a@.spam.com"), None);
        assert_eq!(p.block_sender("a@b@spam.com"), None);
        assert!(!p.is_sender_blocked(""));

        // 规范化合法输入。
        assert_eq!(p.block_sender("spam.com").as_deref(), Some("spam.com"));
        assert_eq!(
            p.block_sender("User <Spam@Example.COM>").as_deref(),
            Some("spam@example.com")
        );
        assert!(p.unblock_sender("spam.com"));
        assert!(p.unblock_sender("spam@example.com"));

        // 移除。
        assert!(p.unblock_sender("News@Spam.example.com"));
        assert!(!p.unblock_sender("missing@example.com"));
        assert_eq!(
            p.blocked_senders,
            vec!["dan@spam.example.com", "spam.example.com", "example.org"]
        );
        assert!(!p.is_sender_blocked("dan@other.org"));
    }

    /// WP-05：工具栏布局 place / move_within / sanitize 与配置往返。
    #[test]
    fn wp05_reader_toolbar_layout_place_and_roundtrip() {
        let mut t = ReaderToolbarLayout::default();
        // 默认左组已满：加入左组无效。
        t.place(ToolbarItem::Print, Some(ToolbarSide::Left), 0);
        assert_eq!(t.left.first(), Some(&ToolbarItem::Reply));
        assert!(t.right.contains(&ToolbarItem::Print));
        // 隐藏再放回左组首位。
        t.place(ToolbarItem::Star, None, 0);
        assert_eq!(t.side(ToolbarItem::Star), None);
        assert_eq!(t.hidden(), vec![ToolbarItem::Star]);
        t.place(ToolbarItem::Star, Some(ToolbarSide::Left), 0);
        assert_eq!(t.left.first(), Some(&ToolbarItem::Star));
        assert_eq!(t.left.len(), ReaderToolbarLayout::LEFT_MAX);
        // 组内移动。
        t.move_within(ToolbarItem::Star, 1);
        assert_eq!(t.left[1], ToolbarItem::Star);
        // 越界不动。
        t.move_within(ToolbarItem::Star, -5);
        assert_eq!(t.left[1], ToolbarItem::Star);
        t.move_within(ToolbarItem::Star, -1);
        assert_eq!(t.left.first(), Some(&ToolbarItem::Star));
        // 未知名跳过 + 左组截断。
        let mut keys: Vec<String> = ToolbarItem::ALL
            .iter()
            .map(|i| i.key().to_string())
            .collect();
        keys.insert(0, "bogus".to_string());
        let layout = ReaderToolbarLayout::from_keys(&keys, &[]);
        assert_eq!(layout.left.len(), ReaderToolbarLayout::LEFT_MAX);
        assert!(layout.right.is_empty());
        assert_eq!(layout.hidden().len(), 6);
        // 往返：left/right keys 再解析保持不变。
        let defaults = ReaderToolbarLayout::default();
        let left_keys: Vec<String> = defaults.left.iter().map(|i| i.key().to_string()).collect();
        let right_keys: Vec<String> = defaults.right.iter().map(|i| i.key().to_string()).collect();
        assert_eq!(
            ReaderToolbarLayout::from_keys(&left_keys, &right_keys),
            defaults
        );
    }

    /// WP-05：列表列 from_keys 始终保留主题列并去重。
    #[test]
    fn wp05_list_columns_from_keys_keeps_subject() {
        let defaults = ListColumn::to_keys(&ListColumn::DEFAULT);
        assert_eq!(ListColumn::from_keys(&defaults).len(), 7);
        // 无主题列时插到发件人之后。
        let keys = vec!["star".to_string(), "sender".to_string(), "date".to_string()];
        let shown = ListColumn::from_keys(&keys);
        assert_eq!(
            shown,
            vec![
                ListColumn::Star,
                ListColumn::Sender,
                ListColumn::Subject,
                ListColumn::Date,
            ]
        );
        // 未知名跳过 + 去重。
        let dup = vec!["star".to_string(), "star".to_string(), "bogus".to_string()];
        let shown = ListColumn::from_keys(&dup);
        assert_eq!(shown, vec![ListColumn::Subject, ListColumn::Star]);
    }

    /// WP-05：通知按钮最多 3 个，from_list 截断与往返。
    #[test]
    fn wp05_notification_buttons_max_three() {
        let d = NotificationButtons::default();
        assert_eq!(d.count(), 3);
        assert!(d.full());
        assert!(d.row_sensitive(NotificationButton::MarkRead));
        assert!(!d.row_sensitive(NotificationButton::Reply));

        // 超过 3 个按 ALL 顺序截断。
        let names: Vec<String> = NotificationButton::ALL
            .iter()
            .map(|b| b.key().to_string())
            .collect();
        let parsed = NotificationButtons::from_list(&names);
        assert_eq!(parsed.count(), 3);
        assert!(parsed.get(NotificationButton::MarkRead));
        assert!(parsed.get(NotificationButton::Archive));
        assert!(parsed.get(NotificationButton::Delete));
        assert!(!parsed.get(NotificationButton::Reply));

        // to_list 往返。
        let mut custom = NotificationButtons::default();
        custom.set(NotificationButton::Archive, false);
        custom.set(NotificationButton::Reply, true);
        let back = NotificationButtons::from_list(&custom.to_list());
        assert_eq!(back, custom);
        // 未知名跳过。
        let junk = vec!["bogus".to_string(), "reply".to_string()];
        let parsed = NotificationButtons::from_list(&junk);
        assert!(parsed.get(NotificationButton::Reply));
        assert_eq!(parsed.count(), 1);
    }

    /// WP-05：本地数据目录占用统计与容量格式化。
    #[test]
    fn wp05_storage_stats_and_format_bytes() {
        let base = std::env::temp_dir().join("hylki test wp05 存储统计");
        let _ = fs::remove_dir_all(&base);
        assert_eq!(
            storage_stats_in(&base),
            StorageStats {
                total_bytes: 0,
                file_count: 0
            }
        );
        fs::create_dir_all(base.join("avatars")).unwrap();
        fs::write(base.join("kitemail-cache.db"), [0u8; 1024]).unwrap();
        fs::write(base.join("avatars").join("a.png"), [0u8; 512]).unwrap();
        let stats = storage_stats_in(&base);
        assert_eq!(stats.file_count, 2);
        assert_eq!(stats.total_bytes, 1536);
        let _ = fs::remove_dir_all(&base);

        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
    }

    /// WP-06：账号高阶配置与 8 个新增设置分类配置序列化往返及旧配置向后兼容。
    #[test]
    fn wp06_account_advanced_and_new_prefs_roundtrip_and_compat() {
        assert!(default_server_saves_sent_for_email("user@gmail.com"));
        assert!(default_server_saves_sent_for_email("user@outlook.com"));
        assert!(!default_server_saves_sent_for_email("user@company.example"));

        let acc = AccountConfig {
            quota_used_bytes: Some(1_200_000_000),
            quota_total_bytes: Some(15_000_000_000),
            aliases: vec![SendAsAlias {
                name: "Sales".to_string(),
                email: "sales@example.com".to_string(),
                reply_to: "support@example.com".to_string(),
                is_default: true,
            }],
            signatures: vec![
                NamedSignature {
                    name: "商务".to_string(),
                    body: "<b>Best</b>".to_string(),
                    is_html: true,
                },
                NamedSignature {
                    name: "简短".to_string(),
                    body: "Thx".to_string(),
                    is_html: false,
                },
            ],
            default_new_signature: Some(0),
            default_reply_signature: Some(1),
            special_folders: SpecialFoldersConfig {
                sent: "Sent".to_string(),
                drafts: "Drafts".to_string(),
                trash: "Trash".to_string(),
                junk: "Junk".to_string(),
                archive: "Archive".to_string(),
                server_saves_sent: true,
            },
            sync_interval_minutes: Some(5),
            download_window_days: 90,
            auto_empty_trash_days: 14,
            auto_empty_junk_days: 7,
            hidden_folders: vec!["[Gmail]/Important".to_string()],
            ..Default::default()
        };

        let toml_str = toml::to_string(&acc).unwrap();
        let back: AccountConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(back, acc);

        let prefs = AppPreferences {
            openpgp_wkd_lookup: true,
            cloud_auto_upload_threshold_mb: 50,
            translation_engine: "deepl".to_string(),
            translation_libre_url: "http://127.0.0.1:5000".to_string(),
            translation_region: "eastasia".to_string(),
            translation_openai_preset: "custom:1".to_string(),
            translation_custom_endpoints: vec![CustomTranslationEndpoint {
                id: 1,
                name: "公司网关".to_string(),
                api_url: "https://llm.example.com/v1".to_string(),
                model: "qwen-max".to_string(),
                prompt: "Translate to {{target}}.".to_string(),
            }],
            translation_model: "gpt-4o-mini".to_string(),
            translation_prompt: "Translate into {{target}}.".to_string(),
            mcp_enabled: true,
            mcp_allow_draft: true,
            ..Default::default()
        };
        let prefs_toml = toml::to_string(&prefs).unwrap();
        let prefs_back: AppPreferences = toml::from_str(&prefs_toml).unwrap();
        assert_eq!(prefs_back, prefs);

        // 空 TOML 与含已移除冗余字段（encrypt_stored_mail）的旧版 TOML 均应兼容反序列化。
        let legacy: AppPreferences = toml::from_str("encrypt_stored_mail = true\n").unwrap();
        assert_eq!(legacy.cloud_auto_upload_threshold_mb, 25);
        assert_eq!(legacy.mcp_socket_path, r"\\.\pipe\kitemail-mcp");
        assert_eq!(legacy.translation_openai_preset, "deepseek");
        assert_eq!(legacy.translation_libre_url, "");
        assert!(legacy.translation_custom_endpoints.is_empty());
        assert_eq!(legacy.translation_region, "");
        assert_eq!(legacy.translation_model, "");
        assert_eq!(legacy.translation_prompt, "");
    }

    #[test]
    fn resolve_data_dir_handles_env_portable_and_installed_modes() {
        let exe_dir = Path::new(r"D:\Tools\KiteMailPortable");
        let local_app_data = Path::new(r"C:\Users\Alice\AppData\Local");

        assert_eq!(
            resolve_data_dir(
                Some(r"E:\CustomData"),
                true,
                Some(exe_dir),
                Some(local_app_data),
            ),
            PathBuf::from(r"E:\CustomData")
        );
        assert_eq!(
            resolve_data_dir(Some("   "), true, Some(exe_dir), Some(local_app_data)),
            PathBuf::from(r"D:\Tools\KiteMailPortable\data")
        );
        assert_eq!(
            resolve_data_dir(None, false, Some(exe_dir), Some(local_app_data)),
            PathBuf::from(r"C:\Users\Alice\AppData\Local\KiteMail")
        );
    }

    #[test]
    fn storage_config_and_account_dir_normalization_work() {
        let base = std::env::temp_dir().join(format!("hylki-storage-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        // 缺失 storage.toml 时默认使用 `<app_data_dir>/mail`。
        assert_eq!(resolve_mail_data_dir_in(&base), base.join("mail"));

        // 相对路径相对 app_data_dir 解析。
        save_storage_config_in(
            &base,
            &StorageConfig {
                mail_data_dir: Some("custom-mail".to_string()),
            },
        )
        .unwrap();
        assert_eq!(resolve_mail_data_dir_in(&base), base.join("custom-mail"));

        // 绝对路径原样生效，空值回退默认。
        let custom_abs = base.join("external_mail_root");
        save_storage_config_in(
            &base,
            &StorageConfig {
                mail_data_dir: Some(custom_abs.to_string_lossy().into_owned()),
            },
        )
        .unwrap();
        assert_eq!(resolve_mail_data_dir_in(&base), custom_abs);

        save_storage_config_in(
            &base,
            &StorageConfig {
                mail_data_dir: None,
            },
        )
        .unwrap();
        assert_eq!(resolve_mail_data_dir_in(&base), base.join("mail"));

        // 账号目录名规范化与防冲突测试。
        assert_eq!(
            normalize_email_storage_dir("  User.Name@Outlook.COM "),
            "user.name@outlook.com"
        );
        assert_eq!(normalize_email_storage_dir("a:b/c*d"), "a_b_c_d");
        assert_eq!(normalize_email_storage_dir("CON"), "_con");
        assert!(!is_valid_single_dir_name("../escape"));
        assert!(!is_valid_single_dir_name("a/b"));
        assert!(!is_valid_single_dir_name("aux"));
        assert!(is_valid_single_dir_name("zjlkim@outlook.com"));

        assert_eq!(
            sanitize_windows_filename("周报 Q3/四季度:评审?", "attachment"),
            "周报 Q3_四季度_评审_"
        );
        assert_eq!(sanitize_windows_filename("CON", "attachment"), "_CON");
        assert_eq!(sanitize_windows_filename(" . .. ", "fallback"), "fallback");

        let a1 = AccountConfig {
            id: 1,
            email: "dup@example.com".to_string(),
            ..Default::default()
        };
        let a2 = AccountConfig {
            id: 2,
            email: "DUP@example.com".to_string(),
            ..Default::default()
        };
        let all = vec![a1.clone(), a2.clone()];
        assert_eq!(resolve_account_storage_dir(&a1, &all), "dup@example.com");
        assert_eq!(resolve_account_storage_dir(&a2, &all), "dup@example.com_2");

        // 组合空间统计在默认嵌套目录下不应重复计算 mail 子目录。
        let acc_dir = resolve_mail_data_dir_in(&base).join("dup@example.com");
        fs::create_dir_all(&acc_dir).unwrap();
        fs::write(global_db_in(&base), [0u8; 400]).unwrap();
        fs::write(acc_dir.join("mail.db"), [0u8; 1024]).unwrap();
        save_accounts_in(&base, std::slice::from_ref(&a1)).unwrap();

        let summary = app_storage_summary_in(&base);
        assert!(!summary.is_custom_mail_dir);
        assert_eq!(summary.mail_stats.total_bytes, 1024);
        assert_eq!(summary.per_account.len(), 1);
        assert_eq!(summary.per_account[0].stats.total_bytes, 1024);
        assert!(summary.config_stats.total_bytes < 1024);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn known_instances_registry_dedupes_prunes_and_guards_bidirectional_secrets() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "hylki-known-instances-{}-{unique}",
            std::process::id()
        ));
        let installed = base.join("installed");
        let portable_a = base.join("portable_a");
        let portable_b = base.join("portable_b");
        let stale = base.join("deleted_portable");
        fs::create_dir_all(&installed).unwrap();
        fs::create_dir_all(&portable_a).unwrap();
        fs::create_dir_all(&portable_b).unwrap();
        fs::create_dir_all(&stale).unwrap();

        let make_acc = |id: u32, email: &str| AccountConfig {
            id,
            email: email.to_string(),
            ..Default::default()
        };

        // 1. 注册并去重，且无变化时不重写（或保持内容一致），不存在目录会被自动清理。
        register_known_data_dir_in(&installed, &stale).unwrap();
        register_known_data_dir_in(&installed, &portable_a).unwrap();
        register_known_data_dir_in(&installed, &portable_a).unwrap();
        register_known_data_dir_in(&installed, &portable_b).unwrap();
        fs::remove_dir_all(&stale).unwrap();
        register_known_data_dir_in(&installed, &portable_a).unwrap();

        let dirs = list_known_data_dirs_in(&installed, &installed);
        assert_eq!(dirs.len(), 3);
        let raw_after = read_known_instances_raw(&installed);
        assert_eq!(raw_after.len(), 2);

        // 2. 配置账号：
        // - installed: id=1 (alice), id=2 (shared_id_diff_email)
        // - portable_a: id=3 (alice), id=2 (bob) -> id=2 与 installed 邮箱冲突
        // - portable_b: id=4 (alice)
        save_accounts_in(
            &installed,
            &[
                make_acc(1, "Alice@Outlook.com"),
                make_acc(2, "InstalledOnly@Example.com"),
            ],
        )
        .unwrap();
        save_accounts_in(
            &portable_a,
            &[
                make_acc(3, "alice@outlook.com"),
                make_acc(2, "bob@test.com"),
            ],
        )
        .unwrap();
        save_accounts_in(&portable_b, &[make_acc(4, "ALICE@OUTLOOK.COM")]).unwrap();

        // 安装版删除 alice(1) -> portable_a/portable_b 仍用 alice
        assert_eq!(
            collect_peer_secret_usage_in(&installed, &installed, 1, "alice@outlook.com"),
            PeerSecretUsage {
                email_in_use_elsewhere: true,
                legacy_id_in_use_by_peer: false,
            }
        );

        // 便携版 B 删除 alice(4) -> installed/portable_a 仍用 alice
        assert_eq!(
            collect_peer_secret_usage_in(&installed, &portable_b, 4, "alice@outlook.com"),
            PeerSecretUsage {
                email_in_use_elsewhere: true,
                legacy_id_in_use_by_peer: false,
            }
        );

        // 安装版删除 InstalledOnly(2) -> 邮箱无人共用，但 portable_a 也使用了 account_id=2
        assert_eq!(
            collect_peer_secret_usage_in(&installed, &installed, 2, "InstalledOnly@Example.com"),
            PeerSecretUsage {
                email_in_use_elsewhere: false,
                legacy_id_in_use_by_peer: true,
            }
        );

        // 只在 installed(1) 与 portable_a(3)、portable_b(4) 中存在且无冲突的 alice 旧版 ID
        assert_eq!(
            non_conflicting_legacy_ids_for_email_in(&installed, &portable_a, "alice@outlook.com"),
            vec![1, 3, 4]
        );
        // id=2 同时被两个不同邮箱使用，因此 InstalledOnly 和 bob 的无冲突旧 ID 列表都必须排除 id=2
        assert!(non_conflicting_legacy_ids_for_email_in(
            &installed,
            &installed,
            "InstalledOnly@Example.com"
        )
        .is_empty());

        // 若从 portable_a 与 portable_b 移除 alice 后再删 installed(1)，应彻底可删
        save_accounts_in(&portable_a, &[make_acc(2, "bob@test.com")]).unwrap();
        save_accounts_in(&portable_b, &[]).unwrap();
        assert_eq!(
            collect_peer_secret_usage_in(&installed, &installed, 1, "alice@outlook.com"),
            PeerSecretUsage {
                email_in_use_elsewhere: false,
                legacy_id_in_use_by_peer: false,
            }
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn account_default_signature_respects_none_and_reply_selection() {
        let sigs = vec![
            NamedSignature {
                name: "商务".to_string(),
                body: "商务签名".to_string(),
                is_html: false,
            },
            NamedSignature {
                name: "简短".to_string(),
                body: "<p>简短签名</p>".to_string(),
                is_html: true,
            },
        ];

        // 即使存在签名列表（甚至旧字段非空），选择「不使用签名」(None) 也必须返回空。
        let none_acc = AccountConfig {
            signature: "旧签名".to_string(),
            signatures: sigs.clone(),
            default_new_signature: None,
            default_reply_signature: None,
            ..Default::default()
        };
        assert_eq!(none_acc.primary_signature(), (String::new(), false));
        assert_eq!(none_acc.reply_signature(), (String::new(), false));

        // 分别指定新邮件与回复/转发默认签名。
        let split_acc = AccountConfig {
            signatures: sigs.clone(),
            default_new_signature: None,
            default_reply_signature: Some(1),
            ..Default::default()
        };
        assert_eq!(split_acc.primary_signature(), (String::new(), false));
        assert_eq!(
            split_acc.reply_signature(),
            ("<p>简短签名</p>".to_string(), true)
        );

        let new_only_acc = AccountConfig {
            signatures: sigs,
            default_new_signature: Some(0),
            default_reply_signature: None,
            ..Default::default()
        };
        assert_eq!(
            new_only_acc.primary_signature(),
            ("商务签名".to_string(), false)
        );
        assert_eq!(new_only_acc.reply_signature(), (String::new(), false));

        // 尚未迁移命名签名列表时，保留旧的单签名回退。
        let legacy_acc = AccountConfig {
            signature: "旧纯文本签名".to_string(),
            ..Default::default()
        };
        assert_eq!(
            legacy_acc.primary_signature(),
            ("旧纯文本签名".to_string(), false)
        );
        assert_eq!(
            legacy_acc.reply_signature(),
            ("旧纯文本签名".to_string(), false)
        );
    }

    #[test]
    fn legacy_signature_above_quote_false_migrates_once_then_preserves_choice() {
        let base = std::env::temp_dir().join("hylki test 签名位置一次性迁移");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 模拟 WP-04 之前生成的配置：显式落盘了 signature_above_quote = false 且无迁移标记。
        fs::write(
            preferences_file_in(&base),
            "theme_id = \"default\"\nsignature_above_quote = false\n",
        )
        .expect("write legacy prefs");

        let migrated = load_preferences_in(&base).expect("load legacy prefs");
        assert!(migrated.signature_above_quote);
        assert!(migrated.signature_above_quote_default_applied);

        // 迁移后若用户再次显式改回「在引用内容下方」，后续加载必须保留用户选择。
        let mut user_below = migrated.clone();
        user_below.signature_above_quote = false;
        save_preferences_in(&base, &user_below).expect("save user choice");

        let reloaded = load_preferences_in(&base).expect("reload user choice");
        assert!(!reloaded.signature_above_quote);
        assert!(reloaded.signature_above_quote_default_applied);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn legacy_thread_newest_first_false_migrates_once_then_preserves_choice() {
        let base = std::env::temp_dir().join("hylki test 会话倒序一次性迁移");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 模拟旧版配置：显式落盘了 thread_newest_first = false 且无迁移标记。
        fs::write(
            preferences_file_in(&base),
            "theme_id = \"default\"\nthread_newest_first = false\n",
        )
        .expect("write legacy prefs");

        let migrated = load_preferences_in(&base).expect("load legacy prefs");
        assert!(migrated.thread_newest_first);
        assert!(migrated.thread_newest_first_default_applied);

        // 迁移后若用户再次显式关闭「按最新回复置顶排列会话卡片」，后续加载必须保留用户选择。
        let mut user_oldest = migrated.clone();
        user_oldest.thread_newest_first = false;
        save_preferences_in(&base, &user_oldest).expect("save user choice");

        let reloaded = load_preferences_in(&base).expect("reload user choice");
        assert!(!reloaded.thread_newest_first);
        assert!(reloaded.thread_newest_first_default_applied);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn app_lock_preferences_backward_compat_and_backup_excludes_passcode() {
        let base =
            std::env::temp_dir().join(format!("hylki-app-lock-prefs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        fs::write(preferences_file_in(&base), "theme_id = \"default\"\n").unwrap();
        let loaded = load_preferences_in(&base).expect("load legacy prefs without app_lock");
        assert_eq!(loaded.app_lock_idle_minutes, 15);
        assert_eq!(loaded.app_lock_background_timeout, "5");
        assert!(loaded.app_lock_on_system_lock);

        assert_eq!(normalize_app_lock_idle_minutes(0), 0);
        assert_eq!(normalize_app_lock_idle_minutes(30), 30);
        assert_eq!(normalize_app_lock_idle_minutes(999), 15);
        assert_eq!(
            normalize_app_lock_background_timeout("immediate"),
            "immediate"
        );
        assert_eq!(normalize_app_lock_background_timeout("never"), "never");
        assert_eq!(normalize_app_lock_background_timeout("bogus"), "5");

        let exported = export_settings_bundle_in(&base).expect("export bundle");
        assert!(!exported.contains("passcode"));
        assert!(!exported.contains("hash"));

        let _ = fs::remove_dir_all(&base);
    }

    /// 审计第 7 项：隐藏状态的键是「账号 ID + 远端完整路径」，同名不同路径互不影响。
    #[test]
    fn hidden_folder_key_is_account_plus_remote_path() {
        let mut a = AccountConfig {
            id: 1,
            email: "a@example.com".to_string(),
            ..Default::default()
        };
        let mut b = AccountConfig {
            id: 2,
            email: "b@example.com".to_string(),
            ..Default::default()
        };

        // 两个账号都有名为 2024 的文件夹，但远端完整路径不同。
        assert!(a.set_folder_hidden("Work/2024", true));
        assert!(b.set_folder_hidden("Archive/2024", true));
        assert!(a.is_folder_hidden("Work/2024"));
        assert!(!a.is_folder_hidden("Archive/2024"));
        assert!(b.is_folder_hidden("Archive/2024"));
        assert!(!b.is_folder_hidden("Work/2024"));

        // 同路径重复写入不产生变化，恢复后该账号另一条记录保留。
        assert!(!a.set_folder_hidden("Work/2024", true));
        assert!(a.set_folder_hidden("Work/2025", true));
        assert!(a.set_folder_hidden("Work/2024", false));
        assert!(!a.is_folder_hidden("Work/2024"));
        assert!(a.is_folder_hidden("Work/2025"));
        assert!(!a.set_folder_hidden("Work/2024", false));

        // 整账号恢复只影响自己。
        assert!(a.clear_hidden_folders());
        assert!(a.hidden_folders.is_empty());
        assert!(b.is_folder_hidden("Archive/2024"));
        assert!(!a.clear_hidden_folders());
    }

    /// 审计第 7 项：旧偏好记录按账号合并进账号配置并去重。
    #[test]
    fn legacy_sidebar_hidden_folders_merge_per_account_and_dedupe() {
        let mut accounts = vec![
            AccountConfig {
                id: 1,
                email: "a@example.com".to_string(),
                // 账号配置里已有该路径：迁移只补齐缺失项，不产生重复。
                hidden_folders: vec!["Work/2024".to_string()],
                ..Default::default()
            },
            AccountConfig {
                id: 2,
                email: "b@example.com".to_string(),
                ..Default::default()
            },
        ];
        let prefs = AppPreferences {
            sidebar_hidden_folders: vec![
                SidebarFolderRef {
                    account_id: 1,
                    path: "Work/2024".to_string(),
                },
                SidebarFolderRef {
                    account_id: 1,
                    path: "Work/2025".to_string(),
                },
                // 同一账号的重复旧记录。
                SidebarFolderRef {
                    account_id: 1,
                    path: "Work/2025".to_string(),
                },
                SidebarFolderRef {
                    account_id: 2,
                    path: "Work/2025".to_string(),
                },
            ],
            ..Default::default()
        };

        let outcome = migrate_sidebar_hidden_folders(&mut accounts, &prefs);
        assert_eq!(outcome.migrated, 3);
        assert!(outcome.dropped.is_empty());
        assert_eq!(outcome.changed_account_ids, vec![1, 2]);
        // 两个账号各自的「Work/2025」互不影响，`Work/2024` 没有被写重。
        assert_eq!(accounts[0].hidden_folders, vec!["Work/2024", "Work/2025"]);
        assert_eq!(accounts[1].hidden_folders, vec!["Work/2025"]);
        // 迁移阶段不动旧偏好。
        assert_eq!(prefs.sidebar_hidden_folders.len(), 4);
    }

    /// 审计第 7 项：账号配置全部已是目标状态时不需要落盘，但仍按「已迁移」处理。
    #[test]
    fn legacy_hidden_folders_already_present_needs_no_write() {
        let mut accounts = vec![AccountConfig {
            id: 1,
            email: "a@example.com".to_string(),
            hidden_folders: vec!["Work/2024".to_string()],
            ..Default::default()
        }];
        let mut prefs = AppPreferences {
            sidebar_hidden_folders: vec![SidebarFolderRef {
                account_id: 1,
                path: "Work/2024".to_string(),
            }],
            ..Default::default()
        };

        let outcome = migrate_sidebar_hidden_folders(&mut accounts, &prefs);
        assert_eq!(outcome.migrated, 1);
        assert!(outcome.changed_account_ids.is_empty());
        assert!(outcome.dropped.is_empty());

        // 无账号改动也说明旧记录已处理完，落盘成功后可以清理。
        commit_hidden_folder_migration(&mut prefs);
        assert!(prefs.sidebar_hidden_folders.is_empty());
    }

    /// 审计第 7 项：迁移成功后旧记录被清理，重复执行是幂等的。
    #[test]
    fn commit_clears_legacy_records_after_successful_save() {
        let mut accounts = vec![AccountConfig {
            id: 1,
            email: "a@example.com".to_string(),
            ..Default::default()
        }];
        let mut prefs = AppPreferences {
            sidebar_hidden_folders: vec![SidebarFolderRef {
                account_id: 1,
                path: "Work/2024".to_string(),
            }],
            ..Default::default()
        };

        let outcome = migrate_sidebar_hidden_folders(&mut accounts, &prefs);
        assert_eq!(outcome.changed_account_ids, vec![1]);
        // 模拟账号配置落盘成功，然后清理旧记录。
        commit_hidden_folder_migration(&mut prefs);
        assert!(prefs.sidebar_hidden_folders.is_empty());
        assert!(accounts[0].is_folder_hidden("Work/2024"));

        // 第二轮迁移读到空旧记录，什么都不做。
        let again = migrate_sidebar_hidden_folders(&mut accounts, &prefs);
        assert_eq!(again, HiddenFolderMigration::default());
    }

    /// 审计第 7 项：指向已删除账号的旧记录按策略丢弃，不影响其他账号。
    #[test]
    fn legacy_hidden_folders_for_missing_account_are_dropped() {
        let mut accounts = vec![AccountConfig {
            id: 1,
            email: "a@example.com".to_string(),
            ..Default::default()
        }];
        let mut prefs = AppPreferences {
            sidebar_hidden_folders: vec![
                SidebarFolderRef {
                    account_id: 1,
                    path: "Work/2024".to_string(),
                },
                SidebarFolderRef {
                    account_id: 42,
                    path: "Old/2024".to_string(),
                },
            ],
            ..Default::default()
        };

        let outcome = migrate_sidebar_hidden_folders(&mut accounts, &prefs);
        assert_eq!(outcome.migrated, 1);
        assert_eq!(
            outcome.dropped,
            vec![SidebarFolderRef {
                account_id: 42,
                path: "Old/2024".to_string(),
            }]
        );
        assert_eq!(accounts[0].hidden_folders, vec!["Work/2024"]);
        // 丢弃项也不留在账号配置里。
        assert!(!accounts[0].is_folder_hidden("Old/2024"));

        commit_hidden_folder_migration(&mut prefs);
        assert!(prefs.sidebar_hidden_folders.is_empty());
    }

    #[test]
    fn atomic_write_preserves_target_on_error_and_concurrent_upserts_succeed() {
        let dir = std::env::temp_dir().join(format!("hylki-atomic-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let target = dir.join("prefs.toml");
        atomic_write_file(&dir, &target, "initial = true\n", "测试配置", false).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "initial = true\n");

        // Replacing an existing directory at target path must fail without deleting it.
        let dir_target = dir.join("subdir_target");
        fs::create_dir_all(&dir_target).unwrap();
        assert!(atomic_write_file(&dir, &dir_target, "x", "测试配置", false).is_err());
        assert!(dir_target.is_dir());

        // Concurrent upserts must serialize cleanly and keep every account.
        let handles: Vec<_> = (1u32..=8)
            .map(|id| {
                let d = dir.clone();
                std::thread::spawn(move || {
                    let acc = AccountConfig {
                        id,
                        email: format!("user{id}@example.com"),
                        ..AccountConfig::default()
                    };
                    upsert_account_in(&d, acc).unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let accounts = load_accounts_in(&dir).unwrap();
        assert_eq!(accounts.len(), 8);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn storage_stats_skips_windows_directory_junction_loops() {
        let dir = std::env::temp_dir().join(format!("hylki-junction-stats-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("sample.bin"), b"12345").unwrap();
        let junction = dir.join("loop");
        let output = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&junction)
            .arg(&dir)
            .output()
            .expect("invoke mklink /J");
        assert!(
            output.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let stats = storage_stats_in(&dir);
        assert_eq!(stats.file_count, 1);
        assert_eq!(stats.total_bytes, 5);

        let _ = fs::remove_dir(&junction);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dir_name_validation_and_unc_path_normalization() {
        for bad in [
            "a<b", "a>b", "a:b", "a\"b", "a|b", "a?b", "a*b", "a\x00b", "a\x1fb", "a\nb",
        ] {
            assert!(
                !is_valid_single_dir_name(bad),
                "expected reject for {bad:?}"
            );
        }
        assert!(is_valid_single_dir_name("alice@example.com"));

        assert_eq!(
            normalized_path_key(Path::new(r"\\?\UNC\Server\Share\Folder\")),
            r"\\server\share\folder"
        );
    }

    #[test]
    fn preferences_sanitize_load_readonly_and_backup_import_security() {
        let dir = std::env::temp_dir().join(format!("hylki-pref-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let legacy_toml = "theme_id = \"default\"\npage_size = 0\nreader_zoom_percent = 999\nui_text_scale_percent = 40\nwindow_width = -100.0\nsidebar_width = nan\nlist_width = inf\n";
        let prefs_path = preferences_file_in(&dir);
        fs::write(&prefs_path, legacy_toml).unwrap();

        let loaded = load_preferences_in(&dir).unwrap();
        assert_eq!(loaded.page_size, 10);
        assert_eq!(loaded.reader_zoom_percent, 250);
        assert_eq!(loaded.ui_text_scale_percent, 90);
        assert_eq!(loaded.window_width, None);
        assert_eq!(loaded.sidebar_width, None);
        assert_eq!(loaded.list_width, None);
        // load_preferences_in must not rewrite the file on disk.
        assert_eq!(fs::read_to_string(&prefs_path).unwrap(), legacy_toml);

        // import_settings_bundle_in rejects account.id == 0.
        let bad_bundle = SettingsBackupBundle {
            version: SETTINGS_BACKUP_VERSION,
            preferences: AppPreferences::default(),
            accounts: vec![AccountConfig {
                id: 0,
                email: "zero@example.com".to_string(),
                ..AccountConfig::default()
            }],
        };
        assert!(import_settings_bundle_in(&dir, &bad_bundle).is_err());

        // import_settings_bundle_in resets dangerous confirmation/MCP flags and sanitizes prefs.
        let import_prefs = AppPreferences {
            page_size: 99_999,
            mcp_enabled: true,
            filter_forward_delivery_confirmed: true,
            auto_empty_confirmed: true,
            ..Default::default()
        };
        let directly_sanitized = sanitize_imported_preferences(&import_prefs);
        assert_eq!(directly_sanitized.page_size, 1000);
        assert!(!directly_sanitized.mcp_enabled);
        assert!(!directly_sanitized.filter_forward_delivery_confirmed);
        assert!(!directly_sanitized.auto_empty_confirmed);

        let bundle = SettingsBackupBundle {
            version: SETTINGS_BACKUP_VERSION,
            preferences: import_prefs,
            accounts: Vec::new(),
        };
        let (returned_prefs, count) = import_settings_bundle_in(&dir, &bundle).unwrap();
        assert_eq!(count, 0);
        assert_eq!(returned_prefs, directly_sanitized);
        assert_eq!(returned_prefs.page_size, 1000);
        assert!(!returned_prefs.mcp_enabled);
        assert!(!returned_prefs.filter_forward_delivery_confirmed);
        assert!(!returned_prefs.auto_empty_confirmed);
        let restored = load_preferences_in(&dir).unwrap();
        assert_eq!(restored, returned_prefs);
        assert_eq!(restored.page_size, 1000);
        assert!(!restored.mcp_enabled);
        assert!(!restored.filter_forward_delivery_confirmed);
        assert!(!restored.auto_empty_confirmed);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_clears_invalid_sidebar_unified_height() {
        for invalid in [-12.0, 0.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut prefs = AppPreferences {
                sidebar_unified_height: Some(invalid),
                ..AppPreferences::default()
            };
            prefs.sanitize();
            assert_eq!(prefs.sidebar_unified_height, None);
        }

        let mut valid_prefs = AppPreferences {
            sidebar_unified_height: Some(216.0),
            ..AppPreferences::default()
        };
        valid_prefs.sanitize();
        assert_eq!(valid_prefs.sidebar_unified_height, Some(216.0));
    }

    #[test]
    fn manual_proxy_preferences_defaults_legacy_toml_and_sanitize() {
        let defaults = AppPreferences::default();
        assert_eq!(defaults.proxy_mode, "system");
        assert_eq!(defaults.manual_proxy_scheme, "http");
        assert_eq!(defaults.manual_proxy_host, "");
        assert_eq!(defaults.manual_proxy_port, 0);
        assert_eq!(defaults.manual_proxy_username, "");
        assert_eq!(defaults.manual_proxy_bypass, "");

        // 旧 TOML 缺少手动代理字段时应平滑回落到默认值。
        let legacy: AppPreferences = toml::from_str("theme_id = \"system\"\npage_size = 50\n")
            .expect("legacy toml should parse");
        assert_eq!(legacy.proxy_mode, "system");
        assert_eq!(legacy.manual_proxy_scheme, "http");
        assert_eq!(legacy.manual_proxy_host, "");
        assert_eq!(legacy.manual_proxy_port, 0);
        assert_eq!(legacy.manual_proxy_username, "");
        assert_eq!(legacy.manual_proxy_bypass, "");

        // sanitize() 对大小写、空白与非法模式/协议的归一化。
        let mut prefs = AppPreferences {
            proxy_mode: "  MANUAL  ".to_string(),
            manual_proxy_scheme: "  SoCkS5 ".to_string(),
            manual_proxy_host: "  127.0.0.1 \t".to_string(),
            manual_proxy_port: 7890,
            manual_proxy_username: " alice ".to_string(),
            manual_proxy_bypass: " localhost;10.0.0.0/8 ".to_string(),
            ..AppPreferences::default()
        };
        prefs.sanitize();
        assert_eq!(prefs.proxy_mode, "manual");
        assert_eq!(prefs.manual_proxy_scheme, "socks5");
        assert_eq!(prefs.manual_proxy_host, "127.0.0.1");
        assert_eq!(prefs.manual_proxy_port, 7890);
        assert_eq!(prefs.manual_proxy_username, "alice");
        assert_eq!(prefs.manual_proxy_bypass, "localhost;10.0.0.0/8");

        let mut direct_prefs = AppPreferences {
            proxy_mode: " Direct ".to_string(),
            manual_proxy_scheme: "HTTP".to_string(),
            ..AppPreferences::default()
        };
        direct_prefs.sanitize();
        assert_eq!(direct_prefs.proxy_mode, "direct");
        assert_eq!(direct_prefs.manual_proxy_scheme, "http");

        let mut invalid_prefs = AppPreferences {
            proxy_mode: "pac-invalid".to_string(),
            manual_proxy_scheme: "socks4".to_string(),
            manual_proxy_host: "  proxy.local ".to_string(),
            manual_proxy_username: " bob ".to_string(),
            manual_proxy_bypass: "\n*.corp.local\r\n".to_string(),
            mcp_enabled: true,
            ..AppPreferences::default()
        };
        let imported = sanitize_imported_preferences(&invalid_prefs);
        assert_eq!(imported.proxy_mode, "system");
        assert_eq!(imported.manual_proxy_scheme, "http");
        assert_eq!(imported.manual_proxy_host, "proxy.local");
        assert_eq!(imported.manual_proxy_username, "bob");
        assert_eq!(imported.manual_proxy_bypass, "*.corp.local");
        assert!(!imported.mcp_enabled);

        invalid_prefs.sanitize();
        assert_eq!(invalid_prefs.proxy_mode, "system");
        assert_eq!(invalid_prefs.manual_proxy_scheme, "http");
    }
}
