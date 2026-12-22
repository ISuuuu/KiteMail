use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::storage::{atomic_write_file, preferences_file_in};
use super::ui_layout::{ListColumn, NotificationButtons, ReaderToolbarLayout, BUILTIN_SOUNDS};
use super::PREFERENCES_LOCK;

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
    /// Interface display language: `"system"` / `"zh-CN"` / `"en-US"`.
    #[serde(default = "default_system_key")]
    pub language: String,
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

pub(in crate::config) fn default_true() -> bool {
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
        self.language = match self.language.trim().to_ascii_lowercase().as_str() {
            "zh-cn" => "zh-CN".to_string(),
            "en-us" => "en-US".to_string(),
            _ => default_system_key(),
        };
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
            language: default_system_key(),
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

pub(in crate::config) fn load_preferences_in_unlocked(
    dir: &Path,
) -> Result<AppPreferences, String> {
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

pub(in crate::config) fn save_preferences_in_unlocked(
    dir: &Path,
    prefs: &AppPreferences,
) -> Result<(), String> {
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
