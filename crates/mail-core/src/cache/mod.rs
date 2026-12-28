//! Split SQLite mail cache:
//! - Global metadata (`global.db` in `app_data_dir`): `account_slots`, `tags`, `user_contacts`, `templates`, `outbox`, `drafts`
//! - Per-account storage (`<mail_data_dir>\<account_dir>\`): `mail.db` + lazy `content.db` + `attachments\<00..ff>\`
//!
//! External IDs (`folder_id`, `message_id`, `attachment_id`) encode `(slot << 24) | local_id` into `u32`
//! while keeping internal SQLite schemas inside each account folder free of any instance-specific IDs.

pub mod account_db;
mod coordinator;
pub mod global_db;
mod global_ops;
mod helpers;
pub mod id_codec;
mod merge;
pub mod migrate;
mod store;
mod types;
mod unified;
mod write_ops;

#[cfg(test)]
mod special_folder_tests;
#[cfg(test)]
mod tests;

use std::cell::{RefCell, RefMut};
use std::collections::HashMap;
#[cfg(test)]
use std::collections::HashSet;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;

#[cfg(test)]
use rusqlite::{params, Connection};

use account_db::{AccountDb, FolderRoleKind};
use global_db::GlobalDb;

/// `(account_id, path, has_more_remote, remote_next_link, min_cached_uid, cached_count)`
pub type FolderRemoteCursor = (u32, String, bool, String, Option<u32>, usize);
pub use coordinator::{
    ExclusiveMaintenanceGuard, StorageCoordinator, StorageGate, StorageLeaseGuard, StorageLeaseKind,
};
pub(crate) use helpers::{
    collect_attachment_paths, deduplicate_filename, is_deleted_account_dir, is_junk_folder,
    is_trash_folder, sanitize_attachment_filename, split_address, sync_message_rfc_refs,
    write_exported_attachment, write_exported_attachment_from_reader, ARCHIVE_FOLDER_MATCH,
    JUNK_FOLDER_MATCH, SENT_FOLDER_MATCH, SPAM_FOLDER_MATCH, TRASH_FOLDER_MATCH,
};
pub use helpers::{
    extract_rfc_message_ids, extract_unsubscribe_url, is_one_click_post, normalize_thread_subject,
    sanitize_filename, unique_attachment_path,
};
pub use id_codec::{decode_scoped_id, encode_scoped_id};
pub use migrate::{
    copy_mail_dir_contents, dir_has_account_mail_data, inspect_mail_data_dir,
    inspect_mail_data_dir_with_app_dir, merge_imported_accounts, validate_target_mail_dir,
    DiscoveredAccountDir, MailDirInspection, MailDirSwitchMode,
};
pub(crate) use types::InboxNotifyBaseline;
pub use types::{
    allowed_contact_origins, contact_origins, contact_visible_for_compose, AttachmentRecord,
    CachedAttachment, CachedAttachmentInput, CachedHeaderInput, ContactOrigin, FilterCandidateRow,
    FilterFolderState, KnownContact, RemoteFolder, TagItem,
};

use crate::config;
#[cfg(test)]
use crate::{
    LocalDraft, MailTemplate, MessageFilter, MessageSort, OutboxStatus, QuickFilterSet, UserContact,
};

struct AccountLease<'a> {
    db: RefMut<'a, AccountDb>,
    _lease: Option<StorageLeaseGuard>,
}

impl Deref for AccountLease<'_> {
    type Target = AccountDb;

    fn deref(&self) -> &Self::Target {
        &self.db
    }
}

impl DerefMut for AccountLease<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.db
    }
}

#[derive(Clone, Debug)]
struct GateBinding {
    app_data_dir: PathBuf,
    mail_data_dir: PathBuf,
    generation: u64,
}

#[derive(Clone, Debug)]
enum StoreMode {
    Disk {
        app_data_dir: PathBuf,
        mail_data_dir: PathBuf,
        read_only: bool,
    },
    InMemory,
}

enum RoleQueryFilter<'a> {
    Static(&'a str),
    Role(FolderRoleKind),
    Unread,
}

/// Split SQLite mail cache facade routing global tables to `global.db` and per-account mail data
/// to isolated `<mail_data_dir>/<email>/mail.db` + lazy `content.db` + sharded attachments.
pub struct CacheStore {
    mode: StoreMode,
    gate_binding: Option<GateBinding>,
    global: GlobalDb,
    accounts: RefCell<HashMap<u32, AccountDb>>,
    slot_to_account: RefCell<HashMap<u8, u32>>,
    account_to_slot: RefCell<HashMap<u32, (u8, String)>>,
    account_special_folders: RefCell<HashMap<u32, config::SpecialFoldersConfig>>,
    own_emails: Vec<String>,
}
