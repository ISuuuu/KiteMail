//! Non-sensitive account configuration and Windows local data directory paths.

use std::sync::atomic::AtomicU64;
use std::sync::Mutex;

mod account;
mod backup;
mod instances;
mod prefs;
mod storage;
mod ui_layout;

#[cfg(test)]
mod tests;

static PREFERENCES_LOCK: Mutex<()> = Mutex::new(());
static ACCOUNTS_LOCK: Mutex<()> = Mutex::new(());
static KNOWN_INSTANCES_LOCK: Mutex<()> = Mutex::new(());
static STORAGE_CONFIG_LOCK: Mutex<()> = Mutex::new(());
static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

pub use account::{
    commit_hidden_folder_migration, default_server_saves_sent_for_email, delete_account_in,
    load_accounts_in, migrate_sidebar_hidden_folders, next_account_id, normalized_oauth_client_id,
    reorder_accounts_in, same_credential_endpoint, same_server_endpoints, save_accounts_in,
    set_account_enabled_in, set_path_hidden, upsert_account_in, validate_discovered_account_import,
    validate_shared_credential_endpoint, AccountConfig, AuthBackend, HiddenFolderMigration,
    NamedSignature, SecurityMode, SendAsAlias, SpecialFoldersConfig,
};
pub use backup::{
    export_settings_bundle_in, import_settings_bundle_in, parse_settings_bundle,
    sanitize_imported_preferences, SettingsBackupBundle, SETTINGS_BACKUP_VERSION,
};
pub(crate) use instances::collect_peer_secret_usage;
#[cfg(test)]
pub(crate) use instances::non_conflicting_legacy_ids_for_email_in;
pub use instances::register_known_data_dir;
#[cfg(test)]
use instances::{
    collect_peer_secret_usage_in, list_known_data_dirs_in, read_known_instances_raw,
    register_known_data_dir_in, PeerSecretUsage,
};
pub use prefs::{
    clamp_reader_zoom, clamp_ui_text_scale, load_preferences_in, normalize_app_icon,
    normalize_app_lock_background_timeout, normalize_app_lock_idle_minutes, normalize_sender_email,
    save_preferences_in, AppPreferences, CloudStorageAccount, ContactSourceEntry,
    CustomTranslationEndpoint, FilterField, FilterMatch, FilterRule, PgpKeyEntry, SidebarFolderRef,
    SidebarFolderRole, SmartFolderConfig, DEFAULT_ATTACHMENT_KEYWORDS, UI_TEXT_SCALE_STEPS,
    VALID_APP_ICONS,
};
#[cfg(test)]
use storage::atomic_write_file;
pub(crate) use storage::normalized_path_key;
#[cfg(any(test, feature = "experimental-protocols"))]
pub(crate) use storage::sanitize_windows_component;
pub use storage::{
    account_mail_dir_in, accounts_file_in, app_storage_summary_in, avatar_path_in, avatars_dir_in,
    cache_db_in, data_dir, default_mail_data_dir_in, format_bytes, global_db_in,
    import_avatar_file_in, is_valid_single_dir_name, load_storage_config_in,
    normalize_email_storage_dir, preferences_file_in, resolve_account_storage_dir,
    resolve_data_dir, resolve_mail_data_dir_in, sanitize_windows_filename, save_storage_config_in,
    storage_config_file_in, storage_stats_in, AccountStorageStat, AppStorageSummary, StorageConfig,
    StorageStats,
};
pub use ui_layout::{
    ListColumn, NotificationButton, NotificationButtons, ReaderToolbarLayout, ToolbarItem,
    ToolbarSide, BUILTIN_SOUNDS,
};
