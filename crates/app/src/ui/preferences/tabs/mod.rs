//! 偏好设置分 Tab 子模块与按需初始化状态容器。

pub(crate) mod appearance;
pub(crate) mod backup;
pub(crate) mod cloud_storage;
pub(crate) mod composing;
pub(crate) mod contacts_sources;
pub(crate) mod datetime;
pub(crate) mod filters;
pub(crate) mod focus_mode;
pub(crate) mod general;
pub(crate) mod mcp;
pub(crate) mod message_list;
pub(crate) mod openpgp;
pub(crate) mod privacy;
pub(crate) mod reading;
pub(crate) mod senders;
pub(crate) mod sidebar;
pub(crate) mod smart_folders;
pub(crate) mod system;
pub(crate) mod tags;
pub(crate) mod translation;

use backup::BackupTabState;
use cloud_storage::CloudStorageTabState;
use composing::ComposingTabState;
use contacts_sources::ContactsSourcesTabState;
use filters::FiltersTabState;
use mcp::McpTabState;
use openpgp::OpenPgpTabState;
use privacy::PrivacyTabState;
use senders::SendersTabState;
use smart_folders::SmartFoldersTabState;
use system::SystemTabState;
use tags::TagsTabState;
use translation::TranslationTabState;

/// `SettingsWindow` 内部各分页的懒加载状态槽位（仅在访问对应 Tab 时才分配控件与状态）。
#[derive(Default)]
pub(crate) struct PreferencesTabStates {
    pub(crate) senders: Option<SendersTabState>,
    pub(crate) composing: Option<ComposingTabState>,
    pub(crate) privacy: Option<PrivacyTabState>,
    pub(crate) system: Option<SystemTabState>,
    pub(crate) backup: Option<BackupTabState>,
    pub(crate) openpgp: Option<OpenPgpTabState>,
    pub(crate) cloud_storage: Option<CloudStorageTabState>,
    pub(crate) contacts_sources: Option<ContactsSourcesTabState>,
    pub(crate) tags: Option<TagsTabState>,
    pub(crate) filters: Option<FiltersTabState>,
    pub(crate) smart_folders: Option<SmartFoldersTabState>,
    pub(crate) translation: Option<TranslationTabState>,
    pub(crate) mcp: Option<McpTabState>,
}

impl PreferencesTabStates {
    pub(crate) fn system_ref(&self) -> Option<&SystemTabState> {
        self.system.as_ref()
    }

    pub(crate) fn system_mut(&mut self) -> &mut SystemTabState {
        self.system.get_or_insert_with(SystemTabState::default)
    }

    pub(crate) fn backup_ref(&self) -> Option<&BackupTabState> {
        self.backup.as_ref()
    }

    pub(crate) fn backup_mut(&mut self) -> &mut BackupTabState {
        self.backup.get_or_insert_with(BackupTabState::default)
    }
}
