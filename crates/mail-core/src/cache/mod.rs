//! Split SQLite mail cache:
//! - Global metadata (`global.db` in `app_data_dir`): `account_slots`, `tags`, `user_contacts`, `templates`, `outbox`, `drafts`
//! - Per-account storage (`<mail_data_dir>\<account_dir>\`): `mail.db` + lazy `content.db` + `attachments\<00..ff>\`
//!
//! External IDs (`folder_id`, `message_id`, `attachment_id`) encode `(slot << 24) | local_id` into `u32`
//! while keeping internal SQLite schemas inside each account folder free of any instance-specific IDs.

pub mod account_db;
pub mod global_db;
pub mod id_codec;
pub mod merge;
pub mod migrate;

#[cfg(test)]
mod tests;

use std::cell::{RefCell, RefMut};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use account_db::{AccountDb, FolderRoleKind};
use global_db::GlobalDb;

/// `(account_id, path, has_more_remote, remote_next_link, min_cached_uid, cached_count)`
pub type FolderRemoteCursor = (u32, String, bool, String, Option<u32>, usize);
pub use id_codec::{decode_scoped_id, encode_scoped_id};
use merge::{
    compare_message_summaries, dedup_search_candidates, parallel_account_disk_query, ContactAgg,
};
pub use migrate::{
    copy_mail_dir_contents, dir_has_account_mail_data, inspect_mail_data_dir,
    inspect_mail_data_dir_with_app_dir, merge_imported_accounts, validate_target_mail_dir,
    DiscoveredAccountDir, MailDirInspection, MailDirSwitchMode,
};

use crate::config::{self, AccountConfig};
use crate::search_query::SearchQuery;
use crate::{
    AttachmentMeta, FolderSummary, LocalDraft, MailPage, MailTemplate, MessageDetail,
    MessageFilter, MessageSort, MessageSummary, OutboxItem, OutboxStatus, QuickFilterSet,
    ThreadMessage, UserContact,
};

/// Remote folder metadata returned by IMAP LIST/STATUS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteFolder {
    pub name: String,
    pub path: String,
    pub unread_count: u32,
    pub total_count: usize,
}

/// Parsed message header batch item ready to commit into the cache.
#[derive(Clone, Debug)]
pub struct CachedHeaderInput {
    pub uid: u32,
    pub message_id: String,
    pub in_reply_to: String,
    pub references_header: String,
    pub sender: String,
    pub recipients: String,
    /// 逗号分隔的抄送人（Cc 头 / Graph ccRecipients），无抄送时为空。
    pub cc: String,
    pub subject: String,
    pub preview: String,
    pub date_ts: i64,
    pub date_display: String,
    pub unread: bool,
    pub flagged: bool,
    pub has_attachment: bool,
}

/// Attachment payload extracted from a fetched RFC 822 / Graph message
/// (or metadata-only placeholder when the payload exceeds the auto-cache threshold).
#[derive(Clone, Debug)]
pub struct CachedAttachmentInput {
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub content: Option<Vec<u8>>,
    pub remote_part: String,
    pub transfer_encoding: String,
}

impl CachedAttachmentInput {
    /// Construct an already-downloaded attachment payload.
    pub fn downloaded(
        filename: impl Into<String>,
        mime_type: impl Into<String>,
        content: Vec<u8>,
    ) -> Self {
        let size_bytes = content.len();
        Self {
            filename: filename.into(),
            mime_type: mime_type.into(),
            size_bytes,
            content: Some(content),
            remote_part: String::new(),
            transfer_encoding: String::new(),
        }
    }
}

/// Cached attachment joined with its owning message for the gallery view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedAttachment {
    pub id: u32,
    pub message_id: u32,
    pub account_id: u32,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub sender: String,
    pub subject: String,
    pub date_display: String,
    /// F-6 表头日期排序用的 Unix 时间戳（`date_display` 字符串排序无法跨年比较）。
    #[serde(default)]
    pub date_ts: i64,
    #[serde(default = "crate::default_true")]
    pub downloaded: bool,
    #[serde(default)]
    pub folder_path: String,
    #[serde(default)]
    pub folder_role: Option<String>,
}

/// Resolved attachment lookup result: either locally cached bytes or remote
/// download coordinates for an on-demand fetch.
#[derive(Clone, Debug)]
pub enum AttachmentRecord {
    Local {
        message_id: u32,
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
    },
    PendingRemote {
        message_id: u32,
        account_id: u32,
        folder_path: String,
        uid: u32,
        remote_msg_id: String,
        filename: String,
        mime_type: String,
        size_bytes: usize,
        remote_part: String,
        transfer_encoding: String,
    },
}

/// WP-06：持久化自定义标签（存入 SQLite `tags` 表，支持调色板颜色与 `1..9` 快捷键绑定）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagItem {
    pub id: u32,
    pub name: String,
    pub color: String,
    pub shortcut: Option<u8>,
}

/// 过滤规则的候选邮件快照（正文单独按需读取，查询本身不搬运正文）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterCandidateRow {
    /// 作用域邮件 id（可直接用于 `MailRequest`）。
    pub message_id: u32,
    pub uid: u32,
    pub sender: String,
    pub recipients: String,
    pub cc: String,
    pub subject: String,
    pub preview: String,
    /// 已打标签（逗号分隔，原样保留）。
    pub tags: String,
    pub rfc_message_id: String,
    pub date_ts: i64,
    pub unread: bool,
    pub flagged: bool,
    /// 正文是否已在本地缓存（正文条件只对已缓存正文求值）。
    pub body_loaded: bool,
    /// 邮件当前所在文件夹路径。
    pub folder_path: String,
}

/// 过滤规则在单个文件夹上的处理进度。
///
/// 收件箱同步只把「新到达邮件」与「待重试项」交给规划器：水位取已处理邮件的
/// UID 与时间上限（IMAP 的 UID 递增，Graph 的 UID 是远端 id 哈希，靠时间兜底），
/// `pending` 记录缺正文待求值与动作失败的 UID，下次同步重试。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterFolderState {
    pub max_uid: u32,
    pub max_date_ts: i64,
    pub pending: Vec<u32>,
}

/// Contact aggregated from cached senders/recipients for the contacts view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownContact {
    pub name: String,
    pub email: String,
    pub message_count: usize,
    /// 自定义联系人行 ID（聚合联系人恒为 0）。
    #[serde(default)]
    pub id: u32,
    /// 自定义联系人备注（聚合联系人为空）。
    #[serde(default)]
    pub notes: String,
    /// 是否为用户自定义联系人（列表中标注来源徽标并开放编辑 / 删除）。
    #[serde(default)]
    pub custom: bool,
    /// WP-10：电话、组织、职位、生日、分组标签与发信历史统计。
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub organization: String,
    #[serde(default)]
    pub job_title: String,
    #[serde(default)]
    pub birthday: String,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub sent_count: usize,
    /// 审计第 20 项：来自 CardDAV 远端同步（`remote_contacts` 缓存，非邮件派生）。
    #[serde(default)]
    pub remote_synced: bool,
}

/// 审计第 20 项：联系人聚合来源。自动收集开关只控制「邮件派生」是否进入
/// 写信补全；手工、导入与 CardDAV 远端同步的联系人始终可用。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ContactOrigin {
    /// 从邮件收发记录自动派生（受自动收集开关控制）。
    MailDerived,
    /// 手工维护的联系人（`user_contacts` 表）。
    Manual,
    /// 本地导入的联系人（`user_contacts` 表）。
    Imported,
    /// CardDAV 远端同步的联系人（`remote_contacts` 表）。
    RemoteSynced,
}

/// 审计第 20 项：写信补全可见的来源集合决策（纯函数，可单测）。
///
/// 输入自动收集开关与当前可用的来源集合，返回允许进入写信补全的来源集合：
/// 开关关闭时剔除 [`ContactOrigin::MailDerived`]，其余来源（手工 / 导入 /
/// 已同步的远端联系人）不受影响；开关开启时行为与原来完全一致（全部放行）。
pub fn allowed_contact_origins(
    auto_collect: bool,
    available: &[ContactOrigin],
) -> Vec<ContactOrigin> {
    available
        .iter()
        .copied()
        .filter(|origin| match origin {
            ContactOrigin::MailDerived => auto_collect,
            ContactOrigin::Manual | ContactOrigin::Imported | ContactOrigin::RemoteSynced => true,
        })
        .collect()
}

/// 单个联系人属于哪些来源（手工与导入共用 `user_contacts`，两者都算）。
pub fn contact_origins(custom: bool, remote_synced: bool) -> Vec<ContactOrigin> {
    let mut origins = Vec::new();
    if custom {
        origins.push(ContactOrigin::Manual);
        origins.push(ContactOrigin::Imported);
    }
    if remote_synced {
        origins.push(ContactOrigin::RemoteSynced);
    }
    if origins.is_empty() {
        origins.push(ContactOrigin::MailDerived);
    }
    origins
}

/// 审计第 20 项：该联系人是否允许进入写信补全（自动收集开关关闭时，
/// 邮件派生的候选不再出现；手工 / 导入 / 已同步联系人始终可用）。
pub fn contact_visible_for_compose(auto_collect: bool, custom: bool, remote_synced: bool) -> bool {
    let allowed = allowed_contact_origins(auto_collect, &[ContactOrigin::MailDerived]);
    contact_origins(custom, remote_synced)
        .iter()
        .any(|origin| allowed.contains(origin) || *origin != ContactOrigin::MailDerived)
}

/// SQL predicate matching every account's Sent folder by friendly name or raw path.
pub(crate) const SENT_FOLDER_MATCH: &str = "(f.name = '已发送' OR UPPER(f.path) LIKE '%SENT%')";

/// SQL predicate matching every account's Archive folder by friendly name or raw path.
pub(crate) const ARCHIVE_FOLDER_MATCH: &str = "(f.name = '归档' OR UPPER(f.path) LIKE '%ARCHIVE%')";

/// SQL predicate matching every account's Trash/Deleted folder by friendly name or raw path.
pub(crate) const TRASH_FOLDER_MATCH: &str =
    "(f.name = '已删除' OR UPPER(f.path) LIKE '%TRASH%' OR UPPER(f.path) LIKE '%DELETED%')";

/// SQL predicate matching every account's Junk/Spam folder by friendly name or raw path.
pub(crate) const JUNK_FOLDER_MATCH: &str =
    "(f.name = '垃圾邮件' OR UPPER(f.path) LIKE '%JUNK%' OR UPPER(f.path) LIKE '%SPAM%')";
pub(crate) const SPAM_FOLDER_MATCH: &str = JUNK_FOLDER_MATCH;

/// Normalize a subject line for conversation grouping by stripping common
/// reply/forward prefixes (`Re:`, `Fwd:`, `Fw:`, `回复:`, `转发:`).
pub fn normalize_thread_subject(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let stripped = if lower.starts_with("re:") {
            Some(&s[3..])
        } else if lower.starts_with("fwd:") {
            Some(&s[4..])
        } else if lower.starts_with("fw:") {
            Some(&s[3..])
        } else {
            s.strip_prefix("回复：")
                .or_else(|| s.strip_prefix("回复:"))
                .or_else(|| s.strip_prefix("转发："))
                .or_else(|| s.strip_prefix("转发:"))
        };
        match stripped {
            Some(rest) => s = rest.trim_start(),
            None => break,
        }
    }
    s.trim().to_lowercase()
}

/// Extract normalized RFC Message-ID tokens (without angle brackets, lowercased)
/// from `Message-ID`, `In-Reply-To`, `References`, or Graph `conversationId` headers.
pub fn extract_rfc_message_ids(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut ids = Vec::new();
    let mut rest = trimmed;
    while let Some(open) = rest.find('<') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('>') else {
            break;
        };
        let token = after_open[..close].trim().to_ascii_lowercase();
        if !token.is_empty() && !ids.contains(&token) {
            ids.push(token);
        }
        rest = &after_open[close + 1..];
    }
    if ids.is_empty() {
        for part in trimmed.split_whitespace() {
            let token = part
                .trim_matches(|c| c == '<' || c == '>' || c == ',' || c == ';')
                .trim()
                .to_ascii_lowercase();
            if !token.is_empty() && !ids.contains(&token) {
                ids.push(token);
            }
        }
    }
    ids
}

pub(crate) fn is_trash_folder(name: &str, path: &str) -> bool {
    let upper_path = path.to_ascii_uppercase();
    name == "已删除" || upper_path.contains("TRASH") || upper_path.contains("DELETED")
}

pub(crate) fn is_junk_folder(name: &str, path: &str) -> bool {
    let upper_path = path.to_ascii_uppercase();
    name == "垃圾邮件"
        || upper_path.contains("JUNK")
        || upper_path.contains("SPAM")
        || upper_path.contains("BULK")
}

/// Strip characters that Windows forbids in file names and trim surrounding whitespace / dots;
/// fall back to `attachment` when nothing usable remains.
pub fn sanitize_filename(name: &str) -> String {
    crate::config::sanitize_windows_filename(name, "attachment")
}

/// F-7：从 `List-Unsubscribe` 头的值中提取第一个可执行的退订地址。
pub fn extract_unsubscribe_url(header_value: &str) -> Option<String> {
    let value = header_value.trim();
    if value.is_empty() {
        return None;
    }
    let mut candidates: Vec<&str> = Vec::new();
    let mut rest = value;
    while let Some(open) = rest.find('<') {
        let after_open = &rest[open + 1..];
        match after_open.find('>') {
            Some(close) => {
                candidates.push(after_open[..close].trim());
                rest = &after_open[close + 1..];
            }
            None => {
                candidates.push(after_open.trim());
                break;
            }
        }
    }
    if candidates.is_empty() {
        candidates = value
            .split([',', ';', ' ', '\t'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
    }
    candidates
        .into_iter()
        .map(|c| c.trim_end_matches(',').trim())
        .find(|c| {
            c.to_ascii_lowercase().starts_with("https://")
                || c.to_ascii_lowercase().starts_with("http://")
                || c.to_ascii_lowercase().starts_with("mailto:")
        })
        .map(str::to_string)
}

/// F-7：判断 `List-Unsubscribe-Post` 头是否为 RFC 8058 的 `List-Unsubscribe=One-Click`。
pub fn is_one_click_post(header_value: &str) -> bool {
    header_value
        .trim()
        .trim_matches('"')
        .split([',', ';'])
        .any(|part| {
            let compact: String = part.chars().filter(|c| !c.is_whitespace()).collect();
            compact.eq_ignore_ascii_case("List-Unsubscribe=One-Click")
        })
}

/// Compute a non-colliding file path in `dir` for `filename`, appending `(1)`, `(2)`, ...
pub fn unique_attachment_path(dir: &Path, filename: &str) -> PathBuf {
    let safe_name = sanitize_attachment_filename(filename);

    let candidate = dir.join(&safe_name);
    if !candidate.exists() {
        return candidate;
    }

    let path_obj = Path::new(&safe_name);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&safe_name);
    let ext = path_obj.extension().and_then(|e| e.to_str());

    let mut idx = 1usize;
    loop {
        let numbered = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({idx}).{e}"),
            _ => format!("{stem} ({idx})"),
        };
        let next = dir.join(numbered);
        if !next.exists() {
            return next;
        }
        idx += 1;
    }
}

const DEFAULT_STORAGE_BARRIER_TIMEOUT: Duration = Duration::from_secs(15);

thread_local! {
    static THREAD_HELD_LEASES: RefCell<HashMap<String, usize>> = RefCell::new(HashMap::new());
}

pub(crate) fn dir_key(path: &Path) -> String {
    let key = config::normalized_path_key(path);
    if key.is_empty() {
        path.to_string_lossy().into_owned()
    } else {
        key
    }
}

fn is_ancestor_or_same_key(ancestor: &str, descendant: &str) -> bool {
    if ancestor.is_empty() || descendant.is_empty() {
        return false;
    }
    if ancestor == descendant {
        return true;
    }
    let Some(rest) = descendant.strip_prefix(ancestor) else {
        return false;
    };
    rest.starts_with('\\') || rest.starts_with('/')
}

fn thread_held_count(key: &str) -> usize {
    THREAD_HELD_LEASES.with(|map| {
        map.borrow()
            .iter()
            .filter(|(held_key, count)| **count > 0 && is_ancestor_or_same_key(held_key, key))
            .map(|(_, count)| *count)
            .sum()
    })
}

fn thread_holds_conflict_for_maintenance(maint_key: &str) -> bool {
    THREAD_HELD_LEASES.with(|map| {
        map.borrow().iter().any(|(held_key, count)| {
            *count > 0
                && (is_ancestor_or_same_key(maint_key, held_key)
                    || is_ancestor_or_same_key(held_key, maint_key))
        })
    })
}

fn thread_inc_lease(key: &str) {
    THREAD_HELD_LEASES.with(|map| {
        let mut map = map.borrow_mut();
        *map.entry(key.to_string()).or_insert(0) += 1;
    });
}

fn thread_dec_lease(key: &str) {
    THREAD_HELD_LEASES.with(|map| {
        let mut map = map.borrow_mut();
        if let Some(count) = map.get_mut(key) {
            if *count <= 1 {
                map.remove(key);
            } else {
                *count -= 1;
            }
        }
    });
}

/// Access mode for a process-level [`StorageCoordinator`] / [`StorageGate`] lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageLeaseKind {
    ReadOnly,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MaintenancePhase {
    None,
    Pending,
    Active,
}

#[derive(Debug)]
struct DirGateState {
    generation: u64,
    active_leases: usize,
    maintenance: MaintenancePhase,
    maintenance_owner: Option<u64>,
}

impl Default for DirGateState {
    fn default() -> Self {
        Self {
            generation: 1,
            active_leases: 0,
            maintenance: MaintenancePhase::None,
            maintenance_owner: None,
        }
    }
}

#[derive(Debug, Default)]
struct CoordinatorInner {
    dirs: HashMap<String, DirGateState>,
    /// Normalized `app_data_dir` -> `(normalized active mail_data_dir, generation)`
    active_mail_dirs: HashMap<String, (String, u64)>,
    next_owner_id: u64,
}

/// Process-wide SQLite storage barrier coordinating read/write leases, exclusive
/// maintenance windows (`ChangeMailDataDir`, `delete_account_data`), and active
/// directory generations to prevent Windows sharing violations and stale-dir reopens.
pub struct StorageCoordinator {
    mu: Mutex<CoordinatorInner>,
    cv: Condvar,
}

/// Alias matching the architecture specification (`StorageGate` / `StorageCoordinator`).
pub type StorageGate = StorageCoordinator;

/// RAII lease guard keeping a directory openable/accessible for read or read-write work.
pub struct StorageLeaseGuard {
    coord: &'static StorageCoordinator,
    dir: PathBuf,
    key: String,
    kind: StorageLeaseKind,
    generation: u64,
}

impl StorageLeaseGuard {
    pub fn kind(&self) -> StorageLeaseKind {
        self.kind
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for StorageLeaseGuard {
    fn drop(&mut self) {
        thread_dec_lease(&self.key);
        if let Ok(mut inner) = self.coord.mu.lock() {
            if let Some(state) = inner.dirs.get_mut(&self.key) {
                state.active_leases = state.active_leases.saturating_sub(1);
                if state.active_leases == 0 {
                    self.coord.cv.notify_all();
                }
            }
        }
    }
}

/// RAII exclusive maintenance barrier blocking conflicting opens/leases until dropped.
pub struct ExclusiveMaintenanceGuard {
    coord: &'static StorageCoordinator,
    dir: PathBuf,
    key: String,
    owner_id: u64,
    generation: u64,
    released: bool,
}

impl ExclusiveMaintenanceGuard {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if let Ok(mut inner) = self.coord.mu.lock() {
            if let Some(state) = inner.dirs.get_mut(&self.key) {
                if state.maintenance_owner == Some(self.owner_id) {
                    state.maintenance = MaintenancePhase::None;
                    state.maintenance_owner = None;
                    state.generation = state.generation.saturating_add(1);
                }
            }
            self.coord.cv.notify_all();
        }
    }
}

impl Drop for ExclusiveMaintenanceGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

impl StorageCoordinator {
    /// Return the process-wide singleton [`StorageCoordinator`].
    pub fn global() -> &'static Self {
        static INSTANCE: OnceLock<StorageCoordinator> = OnceLock::new();
        INSTANCE.get_or_init(|| StorageCoordinator {
            mu: Mutex::new(CoordinatorInner::default()),
            cv: Condvar::new(),
        })
    }

    /// Acquire a shared read-only lease for `dir`.
    pub fn acquire_read(&'static self, dir: &Path) -> Result<StorageLeaseGuard, String> {
        self.acquire_lease(dir, StorageLeaseKind::ReadOnly)
    }

    /// Acquire a shared read-write lease for `dir`.
    pub fn acquire_write(&'static self, dir: &Path) -> Result<StorageLeaseGuard, String> {
        self.acquire_lease(dir, StorageLeaseKind::ReadWrite)
    }

    /// Acquire a lease of `kind` for `dir`, waiting up to the default barrier timeout if
    /// an exclusive maintenance barrier is active on `dir` or an ancestor.
    pub fn acquire_lease(
        &'static self,
        dir: &Path,
        kind: StorageLeaseKind,
    ) -> Result<StorageLeaseGuard, String> {
        self.acquire_lease_with_timeout(dir, kind, DEFAULT_STORAGE_BARRIER_TIMEOUT)
    }

    pub(crate) fn acquire_lease_with_timeout(
        &'static self,
        dir: &Path,
        kind: StorageLeaseKind,
        timeout: Duration,
    ) -> Result<StorageLeaseGuard, String> {
        self.acquire_lease_impl(dir, kind, false, timeout)
    }

    pub(crate) fn acquire_nested_read(
        &'static self,
        dir: &Path,
    ) -> Result<StorageLeaseGuard, String> {
        self.acquire_lease_impl(
            dir,
            StorageLeaseKind::ReadOnly,
            true,
            DEFAULT_STORAGE_BARRIER_TIMEOUT,
        )
    }

    fn acquire_lease_impl(
        &'static self,
        dir: &Path,
        kind: StorageLeaseKind,
        nested_only_block_active: bool,
        timeout: Duration,
    ) -> Result<StorageLeaseGuard, String> {
        let key = dir_key(dir);
        let reentrant = thread_held_count(&key) > 0;
        let deadline = Instant::now() + timeout;
        let mut inner = self
            .mu
            .lock()
            .map_err(|_| "存储协调器状态锁异常".to_string())?;

        loop {
            let blocked = inner.dirs.iter().any(|(d_key, state)| {
                if !is_ancestor_or_same_key(d_key, &key) {
                    return false;
                }
                if reentrant || nested_only_block_active {
                    state.maintenance == MaintenancePhase::Active
                } else {
                    state.maintenance != MaintenancePhase::None
                }
            });
            if !blocked {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "邮件存储目录正在维护中，等待租约超时 ({})",
                    dir.display()
                ));
            }
            let wait_dur = deadline.saturating_duration_since(now);
            let (guard, _) = self
                .cv
                .wait_timeout(inner, wait_dur)
                .map_err(|_| "等待存储协调器租约失败".to_string())?;
            inner = guard;
        }

        let entry = inner.dirs.entry(key.clone()).or_default();
        entry.active_leases = entry.active_leases.saturating_add(1);
        let generation = entry.generation;
        drop(inner);

        thread_inc_lease(&key);
        Ok(StorageLeaseGuard {
            coord: self,
            dir: dir.to_path_buf(),
            key,
            kind,
            generation,
        })
    }

    /// Acquire an exclusive maintenance barrier on `dir` (and its descendants),
    /// waiting for active leases to drain and blocking new conflicting opens.
    pub fn acquire_exclusive_maintenance(
        &'static self,
        dir: &Path,
    ) -> Result<ExclusiveMaintenanceGuard, String> {
        self.acquire_exclusive_maintenance_with_timeout(dir, DEFAULT_STORAGE_BARRIER_TIMEOUT)
    }

    /// Acquire exclusive maintenance guards for `a` and `b` in canonical `dir_key` order
    /// (acquiring once if both paths normalize to the same canonical key).
    pub(crate) fn acquire_exclusive_maintenance_pair(
        &'static self,
        a: &Path,
        b: &Path,
    ) -> Result<(ExclusiveMaintenanceGuard, Option<ExclusiveMaintenanceGuard>), String> {
        let key_a = dir_key(a);
        let key_b = dir_key(b);
        if key_a == key_b {
            let guard = self.acquire_exclusive_maintenance(a)?;
            Ok((guard, None))
        } else if key_a < key_b {
            let guard_a = self.acquire_exclusive_maintenance(a)?;
            let guard_b = self.acquire_exclusive_maintenance(b)?;
            Ok((guard_a, Some(guard_b)))
        } else {
            let guard_b = self.acquire_exclusive_maintenance(b)?;
            let guard_a = self.acquire_exclusive_maintenance(a)?;
            Ok((guard_a, Some(guard_b)))
        }
    }

    pub(crate) fn acquire_exclusive_maintenance_with_timeout(
        &'static self,
        dir: &Path,
        timeout: Duration,
    ) -> Result<ExclusiveMaintenanceGuard, String> {
        let key = dir_key(dir);
        if thread_holds_conflict_for_maintenance(&key) {
            return Err(format!(
                "当前线程已持有存储租约，无法对同一目录进入独占维护 ({})",
                dir.display()
            ));
        }

        let deadline = Instant::now() + timeout;
        let mut inner = self
            .mu
            .lock()
            .map_err(|_| "存储协调器状态锁异常".to_string())?;

        loop {
            let conflicting_maint = inner.dirs.iter().any(|(d_key, state)| {
                state.maintenance != MaintenancePhase::None
                    && (is_ancestor_or_same_key(d_key, &key)
                        || is_ancestor_or_same_key(&key, d_key))
            });
            if !conflicting_maint {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "存储目录已有其他维护任务进行中 ({})",
                    dir.display()
                ));
            }
            let (guard, _) = self
                .cv
                .wait_timeout(inner, deadline.saturating_duration_since(now))
                .map_err(|_| "等待独占维护窗口失败".to_string())?;
            inner = guard;
        }

        inner.next_owner_id = inner.next_owner_id.saturating_add(1);
        let owner_id = inner.next_owner_id;
        {
            let entry = inner.dirs.entry(key.clone()).or_default();
            entry.maintenance = MaintenancePhase::Pending;
            entry.maintenance_owner = Some(owner_id);
        }

        loop {
            let active_conflicting: usize = inner
                .dirs
                .iter()
                .filter(|(d_key, _)| {
                    is_ancestor_or_same_key(&key, d_key) || is_ancestor_or_same_key(d_key, &key)
                })
                .map(|(_, state)| state.active_leases)
                .sum();
            if active_conflicting == 0 {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                if let Some(entry) = inner.dirs.get_mut(&key) {
                    if entry.maintenance_owner == Some(owner_id) {
                        entry.maintenance = MaintenancePhase::None;
                        entry.maintenance_owner = None;
                    }
                }
                self.cv.notify_all();
                return Err(format!(
                    "等待活动存储租约排空超时，无法进入独占维护 ({})",
                    dir.display()
                ));
            }
            let (guard, _) = self
                .cv
                .wait_timeout(inner, deadline.saturating_duration_since(now))
                .map_err(|_| "等待活动存储租约排空失败".to_string())?;
            inner = guard;
        }

        let generation = {
            let entry = inner.dirs.entry(key.clone()).or_default();
            entry.maintenance = MaintenancePhase::Active;
            entry.generation
        };
        Ok(ExclusiveMaintenanceGuard {
            coord: self,
            dir: dir.to_path_buf(),
            key,
            owner_id,
            generation,
            released: false,
        })
    }

    /// Current generation number for `dir` (monotonically incremented across maintenance barriers).
    pub fn current_generation(&self, dir: &Path) -> u64 {
        let key = dir_key(dir);
        let Ok(inner) = self.mu.lock() else {
            return 1;
        };
        inner.dirs.get(&key).map(|s| s.generation).unwrap_or(1)
    }

    /// Return whether `dir` (or an ancestor) currently has an exclusive maintenance barrier.
    pub fn is_maintenance_active(&self, dir: &Path) -> bool {
        let key = dir_key(dir);
        let Ok(inner) = self.mu.lock() else {
            return false;
        };
        inner.dirs.iter().any(|(d_key, state)| {
            state.maintenance != MaintenancePhase::None && is_ancestor_or_same_key(d_key, &key)
        })
    }

    /// Register `mail_data_dir` as the active mail storage directory for `app_data_dir`,
    /// bumping generation if `app_data_dir` switched from a different directory.
    pub fn register_active_mail_dir(&self, app_data_dir: &Path, mail_data_dir: &Path) -> u64 {
        let app_key = dir_key(app_data_dir);
        let mail_key = dir_key(mail_data_dir);
        let Ok(mut inner) = self.mu.lock() else {
            return 1;
        };
        let existing_mail_gen = inner.dirs.entry(mail_key.clone()).or_default().generation;
        match inner.active_mail_dirs.get(&app_key).cloned() {
            Some((prev_mail, prev_gen)) if prev_mail == mail_key => {
                let effective = prev_gen.max(existing_mail_gen);
                if effective != prev_gen {
                    inner
                        .active_mail_dirs
                        .insert(app_key, (mail_key, effective));
                }
                effective
            }
            Some((_, prev_gen)) => {
                let next_gen = existing_mail_gen.max(prev_gen).saturating_add(1);
                if let Some(state) = inner.dirs.get_mut(&mail_key) {
                    state.generation = next_gen;
                }
                inner.active_mail_dirs.insert(app_key, (mail_key, next_gen));
                next_gen
            }
            None => {
                inner
                    .active_mail_dirs
                    .insert(app_key, (mail_key, existing_mail_gen));
                existing_mail_gen
            }
        }
    }

    /// Validate that `mail_data_dir` (and optional `expected_generation`) still matches
    /// the active directory registered for `app_data_dir`.
    pub fn validate_active_mail_dir(
        &self,
        app_data_dir: &Path,
        mail_data_dir: &Path,
        expected_generation: Option<u64>,
    ) -> Result<(), String> {
        let app_key = dir_key(app_data_dir);
        let mail_key = dir_key(mail_data_dir);
        let inner = self
            .mu
            .lock()
            .map_err(|_| "存储协调器状态锁异常".to_string())?;
        if let Some((active_mail, active_gen)) = inner.active_mail_dirs.get(&app_key) {
            if active_mail != &mail_key {
                return Err(format!(
                    "邮件存储目录已切换，禁止重开旧目录 ({})",
                    mail_data_dir.display()
                ));
            }
            if let Some(expected) = expected_generation {
                if expected != *active_gen {
                    return Err("邮件存储目录代际已过期，请重新打开缓存连接".to_string());
                }
            }
        }
        Ok(())
    }
}

fn open_resolved_mail_dir(
    app_data_dir: &Path,
    kind: StorageLeaseKind,
) -> Result<(PathBuf, StorageLeaseGuard), String> {
    let coord = StorageCoordinator::global();
    for _ in 0..4 {
        let mail_dir = config::resolve_mail_data_dir_in(app_data_dir);
        let lease = coord.acquire_lease(&mail_dir, kind)?;
        let refreshed = config::resolve_mail_data_dir_in(app_data_dir);
        if dir_key(&refreshed) == dir_key(&mail_dir) {
            return Ok((mail_dir, lease));
        }
    }
    let mail_dir = config::resolve_mail_data_dir_in(app_data_dir);
    let lease = coord.acquire_lease(&mail_dir, kind)?;
    Ok((mail_dir, lease))
}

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

impl CacheStore {
    /// Open or create the split cache storage rooted at `app_data_dir`, automatically resolving
    /// `mail_data_dir` via `storage.toml` and migrating any legacy `hylki-cache.db` if present.
    pub fn open_for_data_dir(app_data_dir: &Path) -> Result<Self, String> {
        let _app_lease = StorageCoordinator::global().acquire_write(app_data_dir)?;
        let (mail_data_dir, _mail_lease) =
            open_resolved_mail_dir(app_data_dir, StorageLeaseKind::ReadWrite)?;
        Self::open_split_internal(app_data_dir, &mail_data_dir, None)
    }

    /// Open an already-initialized split cache storage in read-write mode (skipping migration).
    pub fn open_for_data_dir_existing(app_data_dir: &Path) -> Result<Self, String> {
        let _app_lease = StorageCoordinator::global().acquire_write(app_data_dir)?;
        let global_path = config::global_db_in(app_data_dir);
        if !global_path.exists() {
            return Self::open_for_data_dir(app_data_dir);
        }
        let (mail_data_dir, _mail_lease) =
            open_resolved_mail_dir(app_data_dir, StorageLeaseKind::ReadWrite)?;
        sweep_deleted_account_dirs(&mail_data_dir);
        let global = GlobalDb::open_existing(&global_path)?;
        let mut store = Self::from_parts(
            StoreMode::Disk {
                app_data_dir: app_data_dir.to_path_buf(),
                mail_data_dir,
                read_only: false,
            },
            global,
        )?;
        if let Ok(accounts) = config::load_accounts_in(app_data_dir) {
            let _ = store.sync_account_registry(&accounts);
        }
        store.migrate_existing_accounts();
        Ok(store)
    }

    /// Open a read-only split cache connection for fast UI-thread lookups.
    pub fn open_for_data_dir_read_only(app_data_dir: &Path) -> Result<Self, String> {
        let _app_lease = StorageCoordinator::global().acquire_read(app_data_dir)?;
        let global_path = config::global_db_in(app_data_dir);
        let (mail_data_dir, _mail_lease) =
            open_resolved_mail_dir(app_data_dir, StorageLeaseKind::ReadOnly)?;
        let global = GlobalDb::open_read_only(&global_path)?;
        Self::from_parts(
            StoreMode::Disk {
                app_data_dir: app_data_dir.to_path_buf(),
                mail_data_dir,
                read_only: true,
            },
            global,
        )
    }

    /// Open or create a split cache store using explicit `(app_data_dir, mail_data_dir)`.
    pub fn open_split(app_data_dir: &Path, mail_data_dir: &Path) -> Result<Self, String> {
        Self::open_split_internal(app_data_dir, mail_data_dir, None)
    }

    /// Compatibility wrapper: treats `path.parent()` as `app_data_dir` and triggers lossless
    /// migration if `path` itself is an existing legacy single-SQLite database file.
    pub fn open(path: &Path) -> Result<Self, String> {
        let app_data_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let _app_lease = StorageCoordinator::global().acquire_write(app_data_dir)?;
        let (mail_data_dir, _mail_lease) =
            open_resolved_mail_dir(app_data_dir, StorageLeaseKind::ReadWrite)?;
        let legacy_override = path.is_file().then_some(path);
        Self::open_split_internal(app_data_dir, &mail_data_dir, legacy_override)
    }

    /// Compatibility wrapper: opens existing split store rooted at `path.parent()`.
    pub fn open_existing(path: &Path) -> Result<Self, String> {
        let app_data_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Self::open_for_data_dir_existing(app_data_dir)
    }

    /// Compatibility wrapper: opens read-only split store rooted at `path.parent()`.
    pub fn open_read_only(path: &Path) -> Result<Self, String> {
        let app_data_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Self::open_for_data_dir_read_only(app_data_dir)
    }

    /// Open an isolated in-memory split cache database for unit tests.
    pub fn open_in_memory() -> Result<Self, String> {
        let global = GlobalDb::open_in_memory()?;
        Self::from_parts(StoreMode::InMemory, global)
    }

    fn open_split_internal(
        app_data_dir: &Path,
        mail_data_dir: &Path,
        legacy_override: Option<&Path>,
    ) -> Result<Self, String> {
        let _app_lease = StorageCoordinator::global().acquire_write(app_data_dir)?;
        let _mail_lease = StorageCoordinator::global().acquire_write(mail_data_dir)?;
        std::fs::create_dir_all(app_data_dir)
            .map_err(|e| format!("创建数据目录失败 ({}): {e}", app_data_dir.display()))?;
        std::fs::create_dir_all(mail_data_dir)
            .map_err(|e| format!("创建邮件存储目录失败 ({}): {e}", mail_data_dir.display()))?;
        sweep_deleted_account_dirs(mail_data_dir);

        let global_path = config::global_db_in(app_data_dir);
        let legacy_arg = if !global_path.exists() {
            legacy_override
        } else {
            None
        };
        let _ = migrate::migrate_legacy_cache_if_needed(app_data_dir, mail_data_dir, legacy_arg)?;

        let global = GlobalDb::open(&global_path)?;
        let mut store = Self::from_parts(
            StoreMode::Disk {
                app_data_dir: app_data_dir.to_path_buf(),
                mail_data_dir: mail_data_dir.to_path_buf(),
                read_only: false,
            },
            global,
        )?;
        if let Ok(accounts) = config::load_accounts_in(app_data_dir) {
            let _ = store.sync_account_registry(&accounts);
        }
        store.migrate_existing_accounts();
        Ok(store)
    }

    fn from_parts(mode: StoreMode, global: GlobalDb) -> Result<Self, String> {
        let gate_binding = match &mode {
            StoreMode::Disk {
                app_data_dir,
                mail_data_dir,
                ..
            } => {
                let generation = StorageCoordinator::global()
                    .register_active_mail_dir(app_data_dir, mail_data_dir);
                Some(GateBinding {
                    app_data_dir: app_data_dir.clone(),
                    mail_data_dir: mail_data_dir.clone(),
                    generation,
                })
            }
            StoreMode::InMemory => None,
        };
        let slots = global.list_account_slots()?;
        let mut slot_to_account = HashMap::new();
        let mut account_to_slot = HashMap::new();
        for (acc_id, slot, dir_name) in slots {
            slot_to_account.insert(slot, acc_id);
            account_to_slot.insert(acc_id, (slot, dir_name));
        }
        Ok(Self {
            mode,
            gate_binding,
            global,
            accounts: RefCell::new(HashMap::new()),
            slot_to_account: RefCell::new(slot_to_account),
            account_to_slot: RefCell::new(account_to_slot),
            account_special_folders: RefCell::new(HashMap::new()),
            own_emails: Vec::new(),
        })
    }

    fn is_read_only(&self) -> bool {
        matches!(
            self.mode,
            StoreMode::Disk {
                read_only: true,
                ..
            }
        )
    }

    fn validate_binding(&self) -> Result<(), String> {
        let Some(ref binding) = self.gate_binding else {
            return Ok(());
        };
        if let Err(err) = StorageCoordinator::global().validate_active_mail_dir(
            &binding.app_data_dir,
            &binding.mail_data_dir,
            Some(binding.generation),
        ) {
            self.accounts.borrow_mut().clear();
            return Err(err);
        }
        Ok(())
    }

    fn begin_mail_op(&self, kind: StorageLeaseKind) -> Result<Option<StorageLeaseGuard>, String> {
        if kind == StorageLeaseKind::ReadWrite && self.is_read_only() {
            return Err("只读缓存连接不允许写入账号数据".to_string());
        }
        self.validate_binding()?;
        let StoreMode::Disk {
            ref mail_data_dir, ..
        } = self.mode
        else {
            return Ok(None);
        };
        StorageCoordinator::global()
            .acquire_lease(mail_data_dir, kind)
            .map(Some)
    }

    fn begin_global_op(&self, kind: StorageLeaseKind) -> Result<Option<StorageLeaseGuard>, String> {
        if kind == StorageLeaseKind::ReadWrite && self.is_read_only() {
            return Err("只读缓存连接不允许写入全局数据".to_string());
        }
        self.validate_binding()?;
        let StoreMode::Disk {
            ref app_data_dir, ..
        } = self.mode
        else {
            return Ok(None);
        };
        StorageCoordinator::global()
            .acquire_lease(app_data_dir, kind)
            .map(Some)
    }

    /// Synchronize configured `accounts.toml` entries with `global.db` `account_slots`.
    pub fn sync_account_registry(&mut self, accounts: &[AccountConfig]) -> Result<(), String> {
        {
            let mut special_map = self.account_special_folders.borrow_mut();
            for acc in accounts {
                special_map.insert(acc.id, acc.special_folders.clone());
            }
        }
        let read_only = matches!(
            self.mode,
            StoreMode::Disk {
                read_only: true,
                ..
            }
        );
        if read_only || matches!(self.mode, StoreMode::InMemory) {
            return Ok(());
        }
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        for acc in accounts {
            let preferred = config::resolve_account_storage_dir(acc, accounts);
            let (slot, actual_dir) = self.global.ensure_account_slot(acc.id, Some(&preferred))?;
            if actual_dir != preferred && actual_dir.starts_with("account_") {
                let _ = self.global.update_account_storage_dir(acc.id, &preferred);
                self.account_to_slot
                    .borrow_mut()
                    .insert(acc.id, (slot, preferred));
            } else {
                self.account_to_slot
                    .borrow_mut()
                    .insert(acc.id, (slot, actual_dir));
            }
            self.slot_to_account.borrow_mut().insert(slot, acc.id);
        }
        Ok(())
    }

    /// Checkpoint all WAL logs and close every opened SQLite connection.
    pub fn checkpoint_and_close_all(&mut self) {
        let drained: Vec<(u32, AccountDb)> = self.accounts.borrow_mut().drain().collect();
        for (_, db) in drained {
            let _ = db.checkpoint();
            drop(db);
        }
        self.global.checkpoint();
    }

    /// Checkpoint WAL logs and drop the cached SQLite connection for `account_id`.
    pub fn close_account_handle(&mut self, account_id: u32) {
        if let Some(db) = self.accounts.borrow_mut().remove(&account_id) {
            let _ = db.checkpoint();
            drop(db);
        }
    }

    /// 在读写模式下打开已注册但尚未打开的账号索引库，确保立即运行幂等 schema 迁移，
    /// 避免后续只读 UI / MCP 连接命中旧表结构。
    fn migrate_existing_accounts(&self) {
        if matches!(
            self.mode,
            StoreMode::InMemory
                | StoreMode::Disk {
                    read_only: true,
                    ..
                }
        ) {
            return;
        }
        for acc_id in self.all_known_account_ids() {
            if let Err(err) = self.open_existing_account_for_read(acc_id) {
                eprintln!("[cache] 迁移已有账号索引库 #{acc_id} 失败: {err}");
            }
        }
    }

    /// Update configured account email addresses used by the `To Me` quick filter.
    pub fn set_own_emails(&mut self, emails: Vec<String>) {
        self.own_emails = emails
            .into_iter()
            .map(|e| e.trim().to_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
    }

    /// Update per-account special folder path overrides in memory (useful for tests or callers
    /// that mutate account config without rewriting `accounts.toml`).
    pub fn set_account_special_folders(
        &mut self,
        account_id: u32,
        special_folders: config::SpecialFoldersConfig,
    ) {
        self.account_special_folders
            .borrow_mut()
            .insert(account_id, special_folders);
    }

    fn load_special_folders_map(&self) -> HashMap<u32, config::SpecialFoldersConfig> {
        let mut map = self.account_special_folders.borrow().clone();
        if let StoreMode::Disk { app_data_dir, .. } = &self.mode {
            if let Ok(accounts) = config::load_accounts_in(app_data_dir) {
                for acc in accounts {
                    map.insert(acc.id, acc.special_folders);
                }
            }
        }
        map
    }

    fn special_folders_for_account(&self, account_id: u32) -> Option<config::SpecialFoldersConfig> {
        if let StoreMode::Disk { app_data_dir, .. } = &self.mode {
            if let Ok(accounts) = config::load_accounts_in(app_data_dir) {
                if let Some(acc) = accounts.into_iter().find(|a| a.id == account_id) {
                    return Some(acc.special_folders);
                }
            }
        }
        self.account_special_folders
            .borrow()
            .get(&account_id)
            .cloned()
    }

    fn refresh_slots_cache(&self) {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadOnly) else {
            return;
        };
        if let Ok(slots) = self.global.list_account_slots() {
            let mut s2a = self.slot_to_account.borrow_mut();
            let mut a2s = self.account_to_slot.borrow_mut();
            s2a.clear();
            a2s.clear();
            for (acc_id, slot, dir_name) in slots {
                s2a.insert(slot, acc_id);
                a2s.insert(acc_id, (slot, dir_name));
            }
        }
    }

    fn resolve_preferred_dir_for_account(&self, account_id: u32) -> Option<String> {
        match &self.mode {
            StoreMode::Disk { app_data_dir, .. } => {
                let accounts = config::load_accounts_in(app_data_dir).ok()?;
                let acc = accounts.iter().find(|a| a.id == account_id)?;
                Some(config::resolve_account_storage_dir(acc, &accounts))
            }
            StoreMode::InMemory => Some(format!("account_{account_id}")),
        }
    }

    fn ensure_account_registered(&self, account_id: u32) -> Result<(u8, String), String> {
        if let Some(existing) = self.account_to_slot.borrow().get(&account_id).cloned() {
            return Ok(existing);
        }
        let preferred = self.resolve_preferred_dir_for_account(account_id);
        let (slot, dir_name) = self
            .global
            .ensure_account_slot(account_id, preferred.as_deref())?;
        self.slot_to_account.borrow_mut().insert(slot, account_id);
        self.account_to_slot
            .borrow_mut()
            .insert(account_id, (slot, dir_name.clone()));
        Ok((slot, dir_name))
    }

    fn account_id_for_slot(&self, slot: u8) -> Option<u32> {
        if let Some(&id) = self.slot_to_account.borrow().get(&slot) {
            return Some(id);
        }
        self.refresh_slots_cache();
        self.slot_to_account.borrow().get(&slot).copied()
    }

    fn has_account(&self, account_id: u32) -> bool {
        if self.accounts.borrow().contains_key(&account_id)
            || self.account_to_slot.borrow().contains_key(&account_id)
        {
            return true;
        }
        self.refresh_slots_cache();
        if self.account_to_slot.borrow().contains_key(&account_id) {
            return true;
        }
        if let StoreMode::Disk {
            app_data_dir,
            mail_data_dir,
            ..
        } = &self.mode
        {
            if let Ok(accounts) = config::load_accounts_in(app_data_dir) {
                if let Some(acc) = accounts.iter().find(|a| a.id == account_id) {
                    let dir_name = config::resolve_account_storage_dir(acc, &accounts);
                    let acc_dir = mail_data_dir.join(dir_name);
                    if !is_deleted_account_dir(&acc_dir)
                        && AccountDb::mail_db_path_in(&acc_dir).is_file()
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn open_or_get_account_for_write(&self, account_id: u32) -> Result<AccountLease<'_>, String> {
        if self.is_read_only() {
            return Err("只读缓存连接不允许写入账号数据".to_string());
        }
        self.validate_binding()?;
        let lease = if let StoreMode::Disk { mail_data_dir, .. } = &self.mode {
            let (slot, dir_name) = self.ensure_account_registered(account_id)?;
            let dir = config::account_mail_dir_in(mail_data_dir, &dir_name)?;
            let lease = StorageCoordinator::global().acquire_write(&dir)?;
            let stale = self
                .accounts
                .borrow()
                .get(&account_id)
                .is_some_and(|db| db.dir_generation != lease.generation());
            if stale {
                self.accounts.borrow_mut().remove(&account_id);
            }
            if !self.accounts.borrow().contains_key(&account_id) {
                if is_deleted_account_dir(&dir) {
                    let _ = std::fs::remove_dir_all(&dir);
                }
                let db = AccountDb::open_in_dir(account_id, slot, &dir)?;
                self.accounts.borrow_mut().insert(account_id, db);
            }
            Some(lease)
        } else {
            if !self.accounts.borrow().contains_key(&account_id) {
                let (slot, _) = self.ensure_account_registered(account_id)?;
                let db = AccountDb::open_in_memory(account_id, slot)?;
                self.accounts.borrow_mut().insert(account_id, db);
            }
            None
        };
        let guard = self.accounts.borrow_mut();
        Ok(AccountLease {
            db: RefMut::map(guard, |map| map.get_mut(&account_id).unwrap()),
            _lease: lease,
        })
    }

    fn open_existing_account_for_read(
        &self,
        account_id: u32,
    ) -> Result<Option<AccountLease<'_>>, String> {
        self.validate_binding()?;
        match &self.mode {
            StoreMode::InMemory => {
                if self.accounts.borrow().contains_key(&account_id) {
                    let guard = self.accounts.borrow_mut();
                    return Ok(Some(AccountLease {
                        db: RefMut::map(guard, |map| map.get_mut(&account_id).unwrap()),
                        _lease: None,
                    }));
                }
                Ok(None)
            }
            StoreMode::Disk {
                mail_data_dir,
                read_only,
                ..
            } => {
                if !self.has_account(account_id) {
                    return Ok(None);
                }
                let Some((mut slot, mut dir_name)) =
                    self.account_to_slot.borrow().get(&account_id).cloned()
                else {
                    return Ok(None);
                };
                let mut dir = config::account_mail_dir_in(mail_data_dir, &dir_name)?;
                let kind = if *read_only {
                    StorageLeaseKind::ReadOnly
                } else {
                    StorageLeaseKind::ReadWrite
                };
                let mut lease = StorageCoordinator::global().acquire_lease(&dir, kind)?;
                let stale = self
                    .accounts
                    .borrow()
                    .get(&account_id)
                    .is_some_and(|db| db.dir_generation != lease.generation());
                if stale {
                    drop(lease);
                    self.accounts.borrow_mut().remove(&account_id);
                    self.refresh_slots_cache();
                    let Some((new_slot, new_dir_name)) =
                        self.account_to_slot.borrow().get(&account_id).cloned()
                    else {
                        return Ok(None);
                    };
                    slot = new_slot;
                    dir_name = new_dir_name;
                    let _ = &dir_name;
                    dir = config::account_mail_dir_in(mail_data_dir, &dir_name)?;
                    lease = StorageCoordinator::global().acquire_lease(&dir, kind)?;
                }
                if !self.accounts.borrow().contains_key(&account_id) {
                    if is_deleted_account_dir(&dir) || !AccountDb::mail_db_path_in(&dir).is_file() {
                        return Ok(None);
                    }
                    let db = if *read_only {
                        match AccountDb::open_read_only_in_dir(account_id, slot, &dir)? {
                            Some(ro) => ro,
                            None => return Ok(None),
                        }
                    } else {
                        AccountDb::open_existing_in_dir(account_id, slot, &dir)?
                    };
                    self.accounts.borrow_mut().insert(account_id, db);
                }
                let guard = self.accounts.borrow_mut();
                Ok(Some(AccountLease {
                    db: RefMut::map(guard, |map| map.get_mut(&account_id).unwrap()),
                    _lease: Some(lease),
                }))
            }
        }
    }

    fn resolve_target_account_ids(&self, allowed: Option<&[u32]>) -> Vec<u32> {
        if let Some(ids) = allowed {
            let mut deduped = ids.to_vec();
            deduped.sort_unstable();
            deduped.dedup();
            return deduped;
        }
        self.all_known_account_ids()
    }

    fn all_known_account_ids(&self) -> Vec<u32> {
        if !matches!(self.mode, StoreMode::InMemory) {
            self.refresh_slots_cache();
        }
        let mut set: BTreeSet<u32> = self.account_to_slot.borrow().keys().copied().collect();
        set.extend(self.accounts.borrow().keys().copied());
        if let StoreMode::Disk {
            app_data_dir,
            mail_data_dir,
            ..
        } = &self.mode
        {
            if let Ok(accounts) = config::load_accounts_in(app_data_dir) {
                for acc in &accounts {
                    let dir_name = config::resolve_account_storage_dir(acc, &accounts);
                    let acc_dir = mail_data_dir.join(dir_name);
                    if !is_deleted_account_dir(&acc_dir)
                        && AccountDb::mail_db_path_in(&acc_dir).is_file()
                    {
                        set.insert(acc.id);
                    }
                }
            }
        }
        set.into_iter().collect()
    }

    fn disk_query_targets(&self, account_ids: &[u32]) -> Option<Vec<(u32, u8, PathBuf)>> {
        let StoreMode::Disk { mail_data_dir, .. } = &self.mode else {
            return None;
        };
        if account_ids.len() < 2 {
            return None;
        }
        let mut out = Vec::new();
        for &acc_id in account_ids {
            if let Ok(Some(db)) = self.open_existing_account_for_read(acc_id) {
                let dir_name = self
                    .account_to_slot
                    .borrow()
                    .get(&acc_id)
                    .map(|(_, d)| d.clone())?;
                let dir = mail_data_dir.join(dir_name);
                if AccountDb::mail_db_path_in(&dir).is_file() {
                    out.push((acc_id, db.slot, dir));
                }
            }
        }
        (out.len() >= 2).then_some(out)
    }

    fn resolve_scoped_account(&self, external_id: u32) -> Result<Option<(u32, u32)>, String> {
        let Some((slot, local_id)) = decode_scoped_id(external_id) else {
            return Ok(None);
        };
        let Some(account_id) = self.account_id_for_slot(slot) else {
            return Ok(None);
        };
        Ok(Some((account_id, local_id)))
    }

    /// Upsert folder list for `account_id` and return the resulting local folder summaries.
    pub fn sync_folders(
        &mut self,
        account_id: u32,
        remote_folders: &[RemoteFolder],
    ) -> Result<Vec<FolderSummary>, String> {
        let with_flags: Vec<(RemoteFolder, bool)> = remote_folders
            .iter()
            .map(|f| {
                let is_inbox = f.path.eq_ignore_ascii_case("INBOX");
                (f.clone(), is_inbox)
            })
            .collect();
        self.sync_folders_with_flags(account_id, &with_flags)
    }

    /// Upsert folder list for `account_id` with explicit `is_inbox` flags.
    pub fn sync_folders_with_flags(
        &mut self,
        account_id: u32,
        remote_folders: &[(RemoteFolder, bool)],
    ) -> Result<Vec<FolderSummary>, String> {
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.sync_folders_with_flags(remote_folders)
    }

    /// WP-07: Rename a cached folder's path and display name after IMAP `RENAME`.
    pub fn rename_folder_entry(
        &mut self,
        account_id: u32,
        folder_id: u32,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        delimiter: Option<&str>,
    ) -> Result<Vec<FolderSummary>, String> {
        let Some((_, local_fid)) = decode_scoped_id(folder_id) else {
            return self.list_folders(account_id);
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.rename_folder_entry(local_fid, old_path, new_path, new_name, delimiter)
    }

    /// WP-07: Remove a cached folder (and cascade-delete its cached messages) after IMAP `DELETE`.
    pub fn delete_folder_entry(
        &mut self,
        account_id: u32,
        folder_id: u32,
    ) -> Result<Vec<FolderSummary>, String> {
        let Some((_, local_fid)) = decode_scoped_id(folder_id) else {
            return self.list_folders(account_id);
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.delete_folder_entry(local_fid)
    }

    /// List cached folders for `account_id`.
    pub fn list_folders(&self, account_id: u32) -> Result<Vec<FolderSummary>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.list_folders()
    }

    /// Return `(account_id, path, has_more_remote, remote_next_link, min_cached_uid, cached_count)`
    /// for `folder_id` to drive incremental older-message fetching.
    pub fn folder_remote_cursor(
        &self,
        folder_id: u32,
    ) -> Result<Option<FolderRemoteCursor>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.folder_remote_cursor(local_fid)
    }

    /// Return `(folder_id, account_id, path)` for all inbox folders that still have older remote mail.
    pub fn list_inbox_folders_with_more_remote(&self) -> Result<Vec<(u32, u32, String)>, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        let mut all = Vec::new();
        for acc_id in self.all_known_account_ids() {
            if let Some(db) = self.open_existing_account_for_read(acc_id)? {
                all.extend(db.list_inbox_folders_with_more_remote()?);
            }
        }
        Ok(all)
    }

    /// 后台索引候选：尚未同步、仍有远端历史或有待索引正文的文件夹。
    pub fn list_backfill_folders(&self) -> Result<Vec<(u32, u32, String, bool)>, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        let special_map = self.load_special_folders_map();
        let mut all = Vec::new();
        for acc_id in self.all_known_account_ids() {
            if let Some(db) = self.open_existing_account_for_read(acc_id)? {
                all.extend(db.list_backfill_folders(special_map.get(&acc_id))?);
            }
        }
        all.sort_by(|a, b| {
            let a_inbox = a.2.eq_ignore_ascii_case("INBOX");
            let b_inbox = b.2.eq_ignore_ascii_case("INBOX");
            b_inbox.cmp(&a_inbox).then_with(|| a.0.cmp(&b.0))
        });
        Ok(all)
    }

    /// 返回一批仍缺少可搜索正文的邮件，包括升级前缓存的邮件头。
    /// `since_ts` 为历史下载窗口下限（审计第 6 项），`None` 表示不限。
    pub fn list_unindexed_messages(
        &self,
        folder_id: u32,
        limit: usize,
        since_ts: Option<i64>,
    ) -> Result<Vec<(u32, u32, String)>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.list_unindexed_messages(local_fid, limit, since_ts)
    }

    /// 该文件夹已缓存邮件里最早的接收时间（Unix 秒；无缓存为 `None`）。
    /// 后台历史索引用它判断是否已到历史下载窗口下限（审计第 6 项）。
    pub fn folder_oldest_received_ts(&self, folder_id: u32) -> Result<Option<i64>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.folder_oldest_received_ts(local_fid)
    }

    /// 保存独立的搜索正文，空串表示已检查此邮件。
    pub fn store_index_text(&mut self, message_id: u32, text: &str) -> Result<(), String> {
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        if self.open_existing_account_for_read(account_id)?.is_none() {
            return Ok(());
        }
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.store_index_text(local_msg_id, text)
    }

    /// Persist whether `folder_id` has more older remote messages and its Graph `@odata.nextLink`.
    pub fn set_folder_remote_cursor(
        &mut self,
        folder_id: u32,
        has_more_remote: bool,
        remote_next_link: &str,
    ) -> Result<(), String> {
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(());
        };
        if self.open_existing_account_for_read(account_id)?.is_none() {
            return Ok(());
        }
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_folder_remote_cursor(local_fid, has_more_remote, remote_next_link)
    }

    /// Look up folder path and stored UIDVALIDITY for `folder_id`.
    pub fn folder_meta(&self, folder_id: u32) -> Result<Option<(String, u32)>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.folder_meta(local_fid)
    }

    pub(crate) fn folder_cached_uids(&self, folder_id: u32) -> Result<HashSet<u32>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(HashSet::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(HashSet::new());
        };
        db.folder_cached_uids(local_fid)
    }

    /// 列出 `folder_id` 内已缓存邮件的 `(message_id, sender)`（屏蔽名单存量扫描用）。
    pub fn folder_message_senders(&self, folder_id: u32) -> Result<Vec<(u32, String)>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.folder_message_senders(local_fid)
    }

    /// Commit a batch of synced headers and folder UIDVALIDITY in a single transaction.
    pub fn commit_folder_headers(
        &mut self,
        account_id: u32,
        folder_id: u32,
        uid_validity: u32,
        headers: &[CachedHeaderInput],
        prune_missing_uids: Option<&[u32]>,
    ) -> Result<(), String> {
        let wrapped: Vec<(CachedHeaderInput, String)> =
            headers.iter().map(|h| (h.clone(), String::new())).collect();
        self.commit_folder_headers_with_remote(
            account_id,
            folder_id,
            uid_validity,
            &wrapped,
            prune_missing_uids,
        )
    }

    /// Commit a batch of synced headers (with optional Graph `remote_id`) and folder UIDVALIDITY.
    pub fn commit_folder_headers_with_remote(
        &mut self,
        account_id: u32,
        folder_id: u32,
        uid_validity: u32,
        headers: &[(CachedHeaderInput, String)],
        prune_missing_uids: Option<&[u32]>,
    ) -> Result<(), String> {
        let Some((_, local_fid)) = decode_scoped_id(folder_id) else {
            return Err("无效的文件夹 ID".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.commit_folder_headers_with_remote(local_fid, uid_validity, headers, prune_missing_uids)
    }

    /// 供测试或精确控制入夹时间戳：提交同步邮件头并指定本次新插入行的 `entered_folder_at`。
    pub fn commit_folder_headers_with_entered_at(
        &mut self,
        account_id: u32,
        folder_id: u32,
        uid_validity: u32,
        headers: &[(CachedHeaderInput, String)],
        prune_missing_uids: Option<&[u32]>,
        entered_at: i64,
    ) -> Result<(), String> {
        let Some((_, local_fid)) = decode_scoped_id(folder_id) else {
            return Err("无效的文件夹 ID".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.commit_folder_headers_with_remote_at(
            local_fid,
            uid_validity,
            headers,
            prune_missing_uids,
            entered_at,
        )
    }

    /// Reconcile `unread` and `flagged` state for all cached messages in `folder_id`.
    pub fn reconcile_folder_flags(
        &mut self,
        folder_id: u32,
        flagged_uids: &HashSet<u32>,
        unseen_uids: &HashSet<u32>,
    ) -> Result<usize, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(0);
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.reconcile_folder_flags(local_fid, flagged_uids, unseen_uids)
    }

    /// Query a page of cached message summaries for `folder_id`, optionally filtered by `query`.
    pub fn list_messages_page(
        &self,
        folder_id: u32,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_messages_page_filtered(folder_id, query, MessageFilter::All, offset, limit)
    }

    /// Query a page of cached message summaries for `folder_id`, applying both `query` and `filter`.
    pub fn list_messages_page_filtered(
        &self,
        folder_id: u32,
        query: &str,
        filter: MessageFilter,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_messages_page_with_options(
            folder_id,
            query,
            QuickFilterSet::from_message_filter(filter),
            MessageSort::DateNewest,
            offset,
            limit,
        )
    }

    /// Query a page of cached message summaries for `folder_id`.
    pub fn list_messages_page_with_options(
        &self,
        folder_id: u32,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(MailPage {
                folder_id,
                offset,
                total: 0,
                items: Vec::new(),
            });
        };
        let contact_emails = if quick_filters.from_contacts {
            let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
            self.global.list_user_contact_emails_lower()
        } else {
            Vec::new()
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(MailPage {
                folder_id,
                offset,
                total: 0,
                items: Vec::new(),
            });
        };
        let page_req = account_db::FolderPageRequest {
            query,
            quick_filters,
            sort,
            own_emails: &self.own_emails,
            contact_emails_lower: &contact_emails,
            offset,
            limit,
        };
        db.list_messages_page_with_options(local_fid, folder_id, &page_req)
    }

    pub fn list_unified_inbox(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_unified_inbox_filtered(query, MessageFilter::All, offset, limit)
    }

    pub fn list_unified_inbox_filtered(
        &self,
        query: &str,
        filter: MessageFilter,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_unified_inbox_with_options(
            query,
            QuickFilterSet::from_message_filter(filter),
            MessageSort::DateNewest,
            offset,
            limit,
        )
    }

    pub fn list_unified_inbox_with_options(
        &self,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options(
            RoleQueryFilter::Static("(UPPER(f.path) = 'INBOX' OR f.is_inbox = 1)"),
            "统一收件箱",
            query,
            quick_filters,
            sort,
            offset,
            limit,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_unified_inbox_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Static("(UPPER(f.path) = 'INBOX' OR f.is_inbox = 1)"),
            "统一收件箱",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            true,
        )
    }

    pub fn list_starred_messages(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_starred_messages_filtered(query, MessageFilter::All, offset, limit)
    }

    pub fn list_starred_messages_filtered(
        &self,
        query: &str,
        filter: MessageFilter,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_starred_messages_with_options(
            query,
            QuickFilterSet::from_message_filter(filter),
            MessageSort::DateNewest,
            offset,
            limit,
        )
    }

    pub fn list_starred_messages_with_options(
        &self,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options(
            RoleQueryFilter::Static("m.flagged = 1"),
            "星标邮件",
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_unread_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_unread_messages_with_retained_for_accounts(
            allowed_account_ids,
            query,
            quick_filters,
            sort,
            offset,
            limit,
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_unread_messages_with_retained_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
        retained_external_ids: &[u32],
    ) -> Result<MailPage, String> {
        let mut retained_by_slot: HashMap<u8, Vec<u32>> = HashMap::new();
        for &ext_id in retained_external_ids {
            if let Some((slot, local_id)) = decode_scoped_id(ext_id) {
                retained_by_slot.entry(slot).or_default().push(local_id);
            }
        }
        for ids in retained_by_slot.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }
        let retained_opt = (!retained_by_slot.is_empty()).then_some(&retained_by_slot);
        self.list_role_messages_with_options_and_retained_for_accounts(
            RoleQueryFilter::Unread,
            "未读邮件",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
            retained_opt,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_starred_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Static("m.flagged = 1"),
            "星标邮件",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    pub fn list_sent_messages(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_sent_messages_filtered(query, MessageFilter::All, offset, limit)
    }

    pub fn list_sent_messages_filtered(
        &self,
        query: &str,
        filter: MessageFilter,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_sent_messages_with_options(
            query,
            QuickFilterSet::from_message_filter(filter),
            MessageSort::DateNewest,
            offset,
            limit,
        )
    }

    pub fn list_sent_messages_with_options(
        &self,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options(
            RoleQueryFilter::Role(FolderRoleKind::Sent),
            "已发送",
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_sent_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Role(FolderRoleKind::Sent),
            "已发送",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    pub fn list_archived_messages(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_archived_messages_filtered(query, MessageFilter::All, offset, limit)
    }

    pub fn list_archived_messages_filtered(
        &self,
        query: &str,
        filter: MessageFilter,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_archived_messages_with_options(
            query,
            QuickFilterSet::from_message_filter(filter),
            MessageSort::DateNewest,
            offset,
            limit,
        )
    }

    pub fn list_archived_messages_with_options(
        &self,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options(
            RoleQueryFilter::Role(FolderRoleKind::Archive),
            "归档",
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_archived_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Role(FolderRoleKind::Archive),
            "归档",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_junk_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Role(FolderRoleKind::Junk),
            "垃圾邮件",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_trash_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Role(FolderRoleKind::Trash),
            "已删除",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_snoozed_messages_for_accounts(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            RoleQueryFilter::Static("m.snoozed_until_ts > 0"),
            "稍后处理",
            Some(allowed_account_ids),
            query,
            quick_filters,
            sort,
            offset,
            limit,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn list_role_messages_with_options(
        &self,
        role_filter: RoleQueryFilter<'_>,
        label: &str,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
        collapse_threads: bool,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_for_accounts(
            role_filter,
            label,
            None,
            query,
            quick_filters,
            sort,
            offset,
            limit,
            collapse_threads,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn list_role_messages_with_options_for_accounts(
        &self,
        role_filter: RoleQueryFilter<'_>,
        label: &str,
        allowed_account_ids: Option<&[u32]>,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
        collapse_threads: bool,
    ) -> Result<MailPage, String> {
        self.list_role_messages_with_options_and_retained_for_accounts(
            role_filter,
            label,
            allowed_account_ids,
            query,
            quick_filters,
            sort,
            offset,
            limit,
            collapse_threads,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn list_role_messages_with_options_and_retained_for_accounts(
        &self,
        role_filter: RoleQueryFilter<'_>,
        label: &str,
        allowed_account_ids: Option<&[u32]>,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
        collapse_threads: bool,
        unread_retained_by_slot: Option<&HashMap<u8, Vec<u32>>>,
    ) -> Result<MailPage, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        let target_ids = self.resolve_target_account_ids(allowed_account_ids);
        if target_ids.is_empty() {
            return Ok(MailPage {
                folder_id: 0,
                offset,
                total: 0,
                items: Vec::new(),
            });
        }
        let contact_emails = if quick_filters.from_contacts {
            self.global.list_user_contact_emails_lower()
        } else {
            Vec::new()
        };
        let fetch_limit = offset.saturating_add(limit);
        let special_map = self.load_special_folders_map();

        let mut total = 0usize;
        let mut candidates: Vec<MessageSummary> = Vec::new();
        for acc_id in &target_ids {
            if let Some(db) = self.open_existing_account_for_read(*acc_id)? {
                let special = special_map.get(acc_id);
                let (eff_predicate, eff_args) = match role_filter {
                    RoleQueryFilter::Static(pred) => (pred.to_string(), Vec::new()),
                    RoleQueryFilter::Role(kind) => db.resolve_role_predicate(kind, special)?,
                    RoleQueryFilter::Unread => {
                        let (trash_sql, trash_args) =
                            db.resolve_role_predicate(FolderRoleKind::Trash, special)?;
                        let (junk_sql, junk_args) =
                            db.resolve_role_predicate(FolderRoleKind::Junk, special)?;
                        let mut args = Vec::new();
                        let unread_cond = if let Some(local_ids) = unread_retained_by_slot
                            .and_then(|map| map.get(&db.slot))
                            .filter(|ids| !ids.is_empty())
                        {
                            let json_ids = serde_json::to_string(local_ids)
                                .map_err(|e| format!("序列化未读保留 ID 失败: {e}"))?;
                            args.push(rusqlite::types::Value::Text(json_ids));
                            "(m.unread = 1 OR m.id IN (SELECT value FROM json_each(?)))"
                        } else {
                            "m.unread = 1"
                        };
                        args.extend(trash_args);
                        args.extend(junk_args);
                        (
                            format!("{unread_cond} AND NOT ({trash_sql} OR {junk_sql})"),
                            args,
                        )
                    }
                };
                let (acc_total, acc_items) = db.query_role_candidates(
                    &eff_predicate,
                    &eff_args,
                    label,
                    query,
                    quick_filters,
                    sort,
                    &self.own_emails,
                    &contact_emails,
                    fetch_limit,
                    collapse_threads,
                )?;
                total = total.saturating_add(acc_total);
                candidates.extend(acc_items);
            }
        }

        candidates.sort_by(|a, b| compare_message_summaries(sort, a, b));
        let mut page_items: Vec<MessageSummary> =
            candidates.into_iter().skip(offset).take(limit).collect();
        self.fill_thread_counts_for_mixed(&mut page_items);

        Ok(MailPage {
            folder_id: 0,
            offset,
            total,
            items: page_items,
        })
    }

    /// Cross-account, cross-folder local search.
    pub fn search_all_folders(
        &self,
        allowed_account_ids: &[u32],
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    ) -> Result<MailPage, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        if allowed_account_ids.is_empty() {
            return Ok(MailPage {
                folder_id: 0,
                offset,
                total: 0,
                items: Vec::new(),
            });
        }
        let target_ids = self.resolve_target_account_ids(Some(allowed_account_ids));
        let parsed = SearchQuery::parse(query);
        let contact_emails = if quick_filters.from_contacts {
            self.global.list_user_contact_emails_lower()
        } else {
            Vec::new()
        };
        let fetch_limit = offset.saturating_add(limit);

        let own_emails = &self.own_emails;
        let special_map = self.load_special_folders_map();
        let mut sum_acc_total = 0usize;
        let all_candidates = if let Some(disk_targets) = self.disk_query_targets(&target_ids) {
            let ref_targets: Vec<(u32, u8, &Path)> = disk_targets
                .iter()
                .map(|(acc, slot, p)| (*acc, *slot, p.as_path()))
                .collect();
            let batches = parallel_account_disk_query(&ref_targets, &|db| {
                db.query_search_candidates(
                    &parsed,
                    quick_filters,
                    sort,
                    own_emails,
                    &contact_emails,
                    fetch_limit,
                    special_map.get(&db.account_id),
                )
            })?;
            let mut combined = Vec::new();
            for (_, (acc_total, rows)) in batches {
                sum_acc_total = sum_acc_total.saturating_add(acc_total);
                combined.extend(rows);
            }
            combined
        } else {
            let mut combined = Vec::new();
            for acc_id in &target_ids {
                if let Some(db) = self.open_existing_account_for_read(*acc_id)? {
                    let (acc_total, rows) = db.query_search_candidates(
                        &parsed,
                        quick_filters,
                        sort,
                        &self.own_emails,
                        &contact_emails,
                        fetch_limit,
                        special_map.get(acc_id),
                    )?;
                    sum_acc_total = sum_acc_total.saturating_add(acc_total);
                    combined.extend(rows);
                }
            }
            combined
        };

        let raw_len = all_candidates.len();
        let mut deduped = dedup_search_candidates(all_candidates);
        let dup_removed = raw_len.saturating_sub(deduped.len());
        let total = sum_acc_total.saturating_sub(dup_removed);
        deduped.sort_by(|a, b| compare_message_summaries(sort, a, b));
        let mut items: Vec<MessageSummary> = deduped.into_iter().skip(offset).take(limit).collect();
        self.fill_thread_counts_for_mixed(&mut items);

        Ok(MailPage {
            folder_id: 0,
            offset,
            total,
            items,
        })
    }

    fn fill_thread_counts_for_mixed(&self, items: &mut [MessageSummary]) {
        if items.is_empty() {
            return;
        }
        let mut by_account: HashMap<u32, Vec<usize>> = HashMap::new();
        for (idx, item) in items.iter().enumerate() {
            by_account.entry(item.account_id).or_default().push(idx);
        }
        let special_map = self.load_special_folders_map();
        for (acc_id, indices) in by_account {
            if let Ok(Some(db)) = self.open_existing_account_for_read(acc_id) {
                let mut sub: Vec<MessageSummary> =
                    indices.iter().map(|&i| items[i].clone()).collect();
                db.fill_thread_counts_with_special(&mut sub, special_map.get(&acc_id));
                for (pos, orig_idx) in indices.into_iter().enumerate() {
                    items[orig_idx].thread_count = sub[pos].thread_count;
                }
            }
        }
    }

    pub fn find_inbox_folder(&self, account_id: u32) -> Result<Option<(u32, String)>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.find_inbox_folder()
    }

    pub fn list_summaries_by_uids(
        &self,
        folder_id: u32,
        uids: &[u32],
    ) -> Result<Vec<MessageSummary>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.list_summaries_by_uids(local_fid, uids)
    }

    pub fn get_message_detail(
        &self,
        message_id: u32,
    ) -> Result<Option<(MessageDetail, u32, bool)>, String> {
        self.get_message_detail_ordered(message_id, true)
    }

    pub fn get_message_detail_ordered(
        &self,
        message_id: u32,
        newest_first: bool,
    ) -> Result<Option<(MessageDetail, u32, bool)>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.get_message_detail_ordered(local_msg_id, newest_first)
    }

    pub fn find_sent_folder(&self, account_id: u32) -> Result<Option<(u32, String)>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        let special = self.special_folders_for_account(account_id);
        db.find_sent_folder(special.as_ref())
    }

    pub fn list_thread_messages(
        &self,
        account_id: u32,
        message_id: u32,
        subject: &str,
        newest_first: bool,
    ) -> Result<Vec<ThreadMessage>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        let local_anchor_id = if message_id == 0 {
            0
        } else {
            decode_scoped_id(message_id)
                .map(|(_, lid)| lid)
                .unwrap_or(0)
        };
        db.list_thread_messages(local_anchor_id, subject, newest_first)
    }

    pub fn store_message_body(
        &mut self,
        message_id: u32,
        body_text: &str,
        attachments: &[CachedAttachmentInput],
    ) -> Result<(), String> {
        self.store_message_body_with_html(
            message_id,
            body_text,
            None,
            attachments,
            None,
            false,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn store_message_body_with_html(
        &mut self,
        message_id: u32,
        body_text: &str,
        body_html: Option<&str>,
        attachments: &[CachedAttachmentInput],
        unsubscribe_url: Option<&str>,
        unsubscribe_one_click: bool,
        auth_results: Option<&str>,
        receipt: Option<&crate::receipt::ReceiptRequest>,
        sender_check: Option<&crate::verify::SenderCheck>,
    ) -> Result<(), String> {
        self.store_message_body_inner(
            message_id,
            body_text,
            body_html,
            attachments,
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check,
            account_db::PgpStatusUpdate::Keep,
        )
    }

    /// 同一事务落盘邮件正文缓存与 OpenPGP 状态；`pgp_status = None` 时显式清空旧状态。
    #[allow(clippy::too_many_arguments)]
    pub fn store_message_body_with_pgp_status(
        &mut self,
        message_id: u32,
        body_text: &str,
        body_html: Option<&str>,
        attachments: &[CachedAttachmentInput],
        unsubscribe_url: Option<&str>,
        unsubscribe_one_click: bool,
        auth_results: Option<&str>,
        receipt: Option<&crate::receipt::ReceiptRequest>,
        sender_check: Option<&crate::verify::SenderCheck>,
        pgp_status: Option<&crate::pgp::PgpInboundStatus>,
    ) -> Result<(), String> {
        self.store_message_body_inner(
            message_id,
            body_text,
            body_html,
            attachments,
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check,
            account_db::PgpStatusUpdate::Replace(pgp_status),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn store_message_body_inner(
        &mut self,
        message_id: u32,
        body_text: &str,
        body_html: Option<&str>,
        attachments: &[CachedAttachmentInput],
        unsubscribe_url: Option<&str>,
        unsubscribe_one_click: bool,
        auth_results: Option<&str>,
        receipt: Option<&crate::receipt::ReceiptRequest>,
        sender_check: Option<&crate::verify::SenderCheck>,
        pgp_status: account_db::PgpStatusUpdate<'_>,
    ) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Err("无法定位邮件所属账号".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        let meta = account_db::MessageBodyMeta {
            unsubscribe_url,
            unsubscribe_one_click,
            auth_results,
            receipt,
            sender_check,
            pgp_status,
        };
        db.store_message_body_with_html(local_msg_id, body_text, body_html, attachments, &meta)
    }

    /// 记录一封邮件的 OpenPGP 收件处理状态（抓取路径检测/解密/验签结果）。
    pub fn store_message_pgp_status(
        &mut self,
        message_id: u32,
        status: &crate::pgp::PgpInboundStatus,
    ) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Err("无法定位邮件所属账号".to_string());
        };
        let db = self.open_or_get_account_for_write(account_id)?;
        db.store_message_pgp_status(local_msg_id, status)
    }

    /// 回执处理状态的持久化键（与账号库内部使用的一致）：优先 RFC Message-ID。
    pub fn receipt_answer_key(&self, message_id: u32, rfc_message_id: &str) -> String {
        let local = self
            .resolve_scoped_account(message_id)
            .ok()
            .flatten()
            .map(|(_, local_id)| local_id)
            .unwrap_or(0);
        crate::receipt::answer_key(rfc_message_id, local)
    }

    /// 记录一封邮件的回执处理结果（已发 / 已拒绝 / 待投递），按账号与稳定邮件标识落盘。
    pub fn set_receipt_answer(
        &mut self,
        message_id: u32,
        rfc_message_id: &str,
        state: crate::receipt::ReceiptAnswer,
    ) -> Result<String, String> {
        let Some((account_id, local_id)) = self.resolve_scoped_account(message_id)? else {
            return Err("无法定位邮件所属账号".to_string());
        };
        let key = crate::receipt::answer_key(rfc_message_id, local_id);
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_receipt_answer(&key, state)?;
        Ok(key)
    }

    pub fn clear_message_bodies(&mut self) -> Result<usize, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let mut cleared = 0usize;
        for acc_id in self.all_known_account_ids() {
            if self.open_existing_account_for_read(acc_id)?.is_some() {
                let mut db = self.open_or_get_account_for_write(acc_id)?;
                cleared += db.clear_message_bodies()?;
            }
        }
        Ok(cleared)
    }

    pub fn prune_expired_downloads(
        &mut self,
        keep_days: u32,
        now_ts: i64,
    ) -> Result<usize, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        if keep_days == 0 {
            return Ok(0);
        }
        let mut pruned = 0usize;
        for acc_id in self.all_known_account_ids() {
            if self.open_existing_account_for_read(acc_id)?.is_some() {
                let mut db = self.open_or_get_account_for_write(acc_id)?;
                pruned += db.prune_expired_downloads(keep_days, now_ts)?;
            }
        }
        Ok(pruned)
    }

    pub fn get_message_remote_id(&self, message_id: u32) -> Result<Option<String>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.get_message_remote_id(local_msg_id)
    }

    pub fn list_cached_attachments(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<CachedAttachment>, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        let fetch_limit = offset.saturating_add(limit);
        let special_map = self.load_special_folders_map();
        let mut combined = Vec::new();
        for acc_id in self.all_known_account_ids() {
            if let Some(db) = self.open_existing_account_for_read(acc_id)? {
                combined.extend(db.list_cached_attachments(
                    query,
                    fetch_limit,
                    special_map.get(&acc_id),
                )?);
            }
        }
        combined.sort_by(|a, b| b.date_ts.cmp(&a.date_ts).then_with(|| a.id.cmp(&b.id)));
        Ok(combined.into_iter().skip(offset).take(limit).collect())
    }

    /// 联系人页查询：包含邮件派生联系人（往来统计口径不变），并合并启用的
    /// CardDAV 远端联系人。
    pub fn list_known_contacts(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<KnownContact>, String> {
        self.list_known_contacts_scoped(query, offset, limit, true, &[])
    }

    /// 审计第 20 项：带来源选项的合并联系人查询。
    ///
    /// `allow_mail_derived == false`（自动收集开关关闭时的写信补全路径）时
    /// 邮件派生候选不再进入结果，只保留手工、导入与已同步的远端联系人；
    /// `enabled_remote_source_ids` 为当前启用的 CardDAV 来源 ID 集合。
    pub fn list_known_contacts_scoped(
        &self,
        query: &str,
        offset: usize,
        limit: usize,
        allow_mail_derived: bool,
        enabled_remote_source_ids: &[u32],
    ) -> Result<Vec<KnownContact>, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _mail_lease = self.begin_mail_op(StorageLeaseKind::ReadOnly)?;
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut sent_counts: HashMap<String, usize> = HashMap::new();
        let mut names: HashMap<String, String> = HashMap::new();
        let mut emails: HashMap<String, String> = HashMap::new();

        if allow_mail_derived {
            let special_map = self.load_special_folders_map();
            let all_ids = self.all_known_account_ids();
            if let Some(disk_targets) = self.disk_query_targets(&all_ids) {
                let ref_targets: Vec<(u32, u8, &Path)> = disk_targets
                    .iter()
                    .map(|(acc, slot, p)| (*acc, *slot, p.as_path()))
                    .collect();
                let batches = parallel_account_disk_query(&ref_targets, &|db| {
                    db.aggregate_contacts(special_map.get(&db.account_id))
                })?;
                for (_, agg) in batches {
                    ContactAgg::merge_into(
                        &agg,
                        &mut counts,
                        &mut sent_counts,
                        &mut names,
                        &mut emails,
                    );
                }
            } else {
                for acc_id in all_ids {
                    if let Some(db) = self.open_existing_account_for_read(acc_id)? {
                        let agg = db.aggregate_contacts(special_map.get(&acc_id))?;
                        agg.merge_into(&mut counts, &mut sent_counts, &mut names, &mut emails);
                    }
                }
            }
        }

        let trimmed = query.trim().to_lowercase();
        let mut contacts: Vec<KnownContact> = counts
            .into_iter()
            .map(|(key, message_count)| KnownContact {
                name: names.get(&key).cloned().unwrap_or_default(),
                email: emails.get(&key).cloned().unwrap_or_else(|| key.clone()),
                message_count,
                sent_count: sent_counts.get(&key).copied().unwrap_or(0),
                ..KnownContact::default()
            })
            .collect();
        let mut index_by_email: HashMap<String, usize> = HashMap::with_capacity(contacts.len());
        for (idx, c) in contacts.iter().enumerate() {
            let key = c.email.trim().to_lowercase();
            if !key.is_empty() {
                index_by_email.entry(key).or_insert(idx);
            }
        }

        for user in self.list_user_contacts()? {
            let key = user.email.trim().to_lowercase();
            if key.is_empty() {
                continue;
            }
            if let Some(&idx) = index_by_email.get(&key) {
                let existing = &mut contacts[idx];
                existing.id = user.id;
                existing.notes = user.notes;
                existing.phone = user.phone;
                existing.organization = user.organization;
                existing.job_title = user.job_title;
                existing.birthday = user.birthday;
                existing.groups = user.groups;
                existing.custom = true;
                if !user.display_name.trim().is_empty() {
                    existing.name = user.display_name;
                }
            } else {
                let idx = contacts.len();
                contacts.push(KnownContact {
                    name: user.display_name,
                    email: user.email,
                    message_count: 0,
                    id: user.id,
                    notes: user.notes,
                    custom: true,
                    phone: user.phone,
                    organization: user.organization,
                    job_title: user.job_title,
                    birthday: user.birthday,
                    groups: user.groups,
                    sent_count: 0,
                    remote_synced: false,
                });
                index_by_email.insert(key, idx);
            }
        }

        // 审计第 20 项：合并 CardDAV 远端联系人（仅启用的来源）。同名同邮箱去重：
        // 手工 / 导入与本地数据优先，远端只补充缺失的邮箱条目或回填空缺字段。
        let remote = self
            .global
            .list_remote_contacts(enabled_remote_source_ids)?;
        for rc in remote {
            let key = rc.email.trim().to_lowercase();
            if key.is_empty() {
                continue;
            }
            if let Some(&idx) = index_by_email.get(&key) {
                let existing = &mut contacts[idx];
                existing.remote_synced = true;
                if existing.name.trim().is_empty() && !rc.display_name.trim().is_empty() {
                    existing.name = rc.display_name.clone();
                }
                if existing.phone.trim().is_empty() && !rc.phone.trim().is_empty() {
                    existing.phone = rc.phone.clone();
                }
            } else {
                let idx = contacts.len();
                contacts.push(KnownContact {
                    name: rc.display_name.clone(),
                    email: rc.email.clone(),
                    message_count: 0,
                    phone: rc.phone.clone(),
                    remote_synced: true,
                    ..KnownContact::default()
                });
                index_by_email.insert(key, idx);
            }
        }

        let mut contacts: Vec<KnownContact> = contacts
            .into_iter()
            .filter(|c| {
                trimmed.is_empty()
                    || c.name.to_lowercase().contains(&trimmed)
                    || c.email.to_lowercase().contains(&trimmed)
            })
            .collect();

        contacts.sort_by(|a, b| {
            b.custom
                .cmp(&a.custom)
                .then_with(|| b.message_count.cmp(&a.message_count))
                .then_with(|| a.email.cmp(&b.email))
        });
        Ok(contacts.into_iter().skip(offset).take(limit).collect())
    }

    pub fn list_user_contacts(&self) -> Result<Vec<UserContact>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_user_contacts()
    }

    /// 审计第 20 项：整体替换某个 CardDAV 来源的远端联系人缓存（仅 crate 内同步链路使用）。
    pub(crate) fn replace_remote_contacts(
        &mut self,
        source_id: u32,
        rows: &[global_db::RemoteContactRow],
    ) -> Result<usize, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.replace_remote_contacts(source_id, rows)
    }

    /// 审计第 20 项：删除某个来源的远端联系人缓存（删除来源时调用）。
    pub(crate) fn delete_remote_contacts_for_source(
        &mut self,
        source_id: u32,
    ) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_remote_contacts_for_source(source_id)
    }

    pub fn upsert_user_contact(&mut self, contact: &UserContact) -> Result<u32, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.upsert_user_contact(contact)
    }

    pub fn delete_user_contact(&mut self, contact_id: u32) -> Result<bool, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_user_contact(contact_id)
    }

    pub fn list_tags(&self) -> Result<Vec<TagItem>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_tags()
    }

    fn cascade_tag_to_accounts<F>(&mut self, mut op: F) -> Result<(), String>
    where
        F: FnMut(&mut AccountDb) -> Result<usize, String>,
    {
        for acc_id in self.all_known_account_ids() {
            if self.open_existing_account_for_read(acc_id)?.is_some() {
                let mut db = self.open_or_get_account_for_write(acc_id)?;
                op(&mut db)?;
            }
        }
        Ok(())
    }

    pub fn upsert_tag(
        &mut self,
        id: Option<u32>,
        name: &str,
        color: &str,
        shortcut: Option<u8>,
    ) -> Result<TagItem, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        let _mail_lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let (item, renamed_from) = self.global.upsert_tag(id, name, color, shortcut)?;
        if let Some(old_name) = renamed_from {
            self.cascade_tag_to_accounts(|db| db.rename_message_tag(&old_name, &item.name))?;
        }
        Ok(item)
    }

    pub fn delete_tag(&mut self, tag_id: u32) -> Result<bool, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        let _mail_lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let Some(old_name) = self.global.delete_tag(tag_id)? else {
            return Ok(false);
        };
        self.cascade_tag_to_accounts(|db| db.remove_message_tag(&old_name))?;
        Ok(true)
    }

    /// 自动清空候选邮件（按移入文件夹时间升序，供超期永久删除决策使用）。
    pub fn folder_auto_empty_candidates(
        &self,
        folder_id: u32,
    ) -> Result<Vec<crate::auto_empty::AutoEmptyCandidate>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(meta) = self.folder_meta(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.folder_auto_empty_candidates(local_fid, &meta.0)
    }

    /// 过滤规则候选邮件（按本地缓存顺序，正文不在查询里搬运）。
    pub fn folder_filter_candidates(
        &self,
        folder_id: u32,
    ) -> Result<Vec<FilterCandidateRow>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(meta) = self.folder_meta(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.folder_filter_candidates(local_fid, &meta.0)
    }

    /// 读取指定邮件已缓存的正文纯文本（缺正文的邮件不在结果里）。
    pub fn message_body_texts(&self, message_ids: &[u32]) -> Result<HashMap<u32, String>, String> {
        let mut by_account: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
        for id in message_ids {
            let Some((account_id, local_id)) = decode_scoped_id(*id) else {
                continue;
            };
            let Some(account_id) = self.account_id_for_slot(account_id) else {
                continue;
            };
            by_account
                .entry(account_id)
                .or_default()
                .push((*id, local_id));
        }
        let mut out = HashMap::new();
        for (account_id, entries) in by_account {
            let Some(db) = self.open_existing_account_for_read(account_id)? else {
                continue;
            };
            let locals: Vec<u32> = entries.iter().map(|(_, local)| *local).collect();
            let bodies = db.message_body_texts(&locals)?;
            for (external, local) in entries {
                if let Some(text) = bodies.get(&local) {
                    out.insert(external, text.clone());
                }
            }
        }
        Ok(out)
    }

    /// 过滤规则在某个文件夹上的已处理水位与待重试项（若尚未建立基线则返回 `None`）。
    pub fn filter_folder_state_opt(
        &self,
        account_id: u32,
        folder_id: u32,
    ) -> Option<FilterFolderState> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly).ok()?;
        let key = format!("filter_state:{account_id}:{folder_id}");
        self.global
            .get_meta(&key)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
    }

    /// 过滤规则在某个文件夹上的已处理水位与待重试项。
    pub fn filter_folder_state(&self, account_id: u32, folder_id: u32) -> FilterFolderState {
        self.filter_folder_state_opt(account_id, folder_id)
            .unwrap_or_default()
    }

    /// 记录过滤规则在某个文件夹上的处理进度（重启后继续增量处理）。
    pub fn save_filter_folder_state(
        &mut self,
        account_id: u32,
        folder_id: u32,
        state: &FilterFolderState,
    ) {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadWrite) else {
            return;
        };
        let key = format!("filter_state:{account_id}:{folder_id}");
        if let Ok(raw) = serde_json::to_string(state) {
            let _ = self.global.set_meta(&key, &raw);
        }
    }

    /// 读取规则转发的起算时间表（规则键 → Unix 秒）。
    pub fn filter_forward_starts(&self) -> HashMap<String, i64> {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadOnly) else {
            return HashMap::new();
        };
        self.global
            .filter_forward_starts()
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    /// 为尚无起算时间的转发规则落一条起算时间，返回最终生效的值。
    ///
    /// 已有记录不会被改写：规则起算时间只向前固定，避免每次同步把旧邮件
    /// 重新纳入转发范围。
    pub fn ensure_filter_forward_start(&mut self, rule_key: &str, now: i64) -> i64 {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadWrite) else {
            return now;
        };
        self.global
            .ensure_filter_forward_start(rule_key, now)
            .unwrap_or(now)
    }

    /// 按去重键查询单条自动转发记录的 `(status, outbox_id)`。
    pub fn filter_forward_entry(&self, key: &str) -> Option<(String, u32)> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly).ok()?;
        self.global.filter_forward_entry(key).ok().flatten()
    }

    /// 已记录的转发去重键（含仍在发件箱及结果待确认的），用于跳过重复投递。
    pub fn filter_forward_taken(&self) -> HashSet<String> {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadOnly) else {
            return HashSet::new();
        };
        self.global
            .filter_forwards()
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, status)| status != "failed")
            .map(|(key, _)| key)
            .collect()
    }

    /// 记下一条转发（入队时 `queued`，确认受理后 `sent`）。
    #[allow(clippy::too_many_arguments)]
    pub fn record_filter_forward(
        &mut self,
        key: &str,
        account_id: u32,
        message_ref: &str,
        rule_key: &str,
        targets: &str,
        status: &str,
        outbox_id: u32,
        now: i64,
    ) {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadWrite) else {
            return;
        };
        let _ = self.global.record_filter_forward(
            key,
            account_id,
            message_ref,
            rule_key,
            targets,
            status,
            outbox_id,
            now,
        );
    }

    /// 更新一条转发的状态（投递确认或失败重试）。
    pub fn update_filter_forward_status(&mut self, key: &str, status: &str, now: i64) {
        let Ok(_lease) = self.begin_global_op(StorageLeaseKind::ReadWrite) else {
            return;
        };
        let _ = self.global.update_filter_forward_status(key, status, now);
    }

    pub fn import_user_contacts(
        &mut self,
        contacts: &[UserContact],
    ) -> Result<(usize, usize), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.import_user_contacts(contacts)
    }

    pub fn find_archive_folder(&self, account_id: u32) -> Result<Option<(u32, String)>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        let special = self.special_folders_for_account(account_id);
        db.find_archive_folder(special.as_ref())
    }

    pub fn find_trash_folder(&self, account_id: u32) -> Result<Option<(u32, String)>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        let special = self.special_folders_for_account(account_id);
        db.find_trash_folder(special.as_ref())
    }

    pub fn find_spam_folder(&self, account_id: u32) -> Result<Option<(u32, String)>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        let special = self.special_folders_for_account(account_id);
        db.find_spam_folder(special.as_ref())
    }

    pub fn remove_message(&mut self, message_id: u32) -> Result<Option<u32>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(None);
        };
        if self.open_existing_account_for_read(account_id)?.is_none() {
            return Ok(None);
        }
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.remove_message(local_msg_id)
    }

    pub fn get_attachment_record(
        &self,
        attachment_id: u32,
    ) -> Result<Option<AttachmentRecord>, String> {
        let Some((account_id, local_att_id)) = self.resolve_scoped_account(attachment_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.get_attachment_record(local_att_id)
    }

    pub fn store_downloaded_attachment_bytes(
        &mut self,
        attachment_id: u32,
        bytes: &[u8],
    ) -> Result<usize, String> {
        let Some((account_id, local_att_id)) = self.resolve_scoped_account(attachment_id)? else {
            return Err("目标附件记录不存在".to_string());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.store_downloaded_attachment_bytes(local_att_id, bytes)
    }

    pub fn list_message_attachment_ids(&self, message_id: u32) -> Result<Vec<u32>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.list_message_attachment_ids(local_msg_id)
    }

    pub fn get_attachment_bytes(
        &self,
        attachment_id: u32,
    ) -> Result<Option<(String, String, Vec<u8>)>, String> {
        let Some((account_id, local_att_id)) = self.resolve_scoped_account(attachment_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.get_attachment_bytes(local_att_id)
    }

    pub fn get_message_location(&self, message_id: u32) -> Result<Option<(String, u32)>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(None);
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(None);
        };
        db.get_message_location(local_msg_id)
    }

    pub fn delete_attachment_and_update_uid(
        &mut self,
        message_id: u32,
        attachment_id: u32,
        new_uid: Option<u32>,
    ) -> Result<Vec<AttachmentMeta>, String> {
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(Vec::new());
        };
        let Some((att_acc_id, local_att_id)) = self.resolve_scoped_account(attachment_id)? else {
            return Ok(Vec::new());
        };
        if att_acc_id != account_id {
            return Err("邮件与附件所属账号不一致".to_string());
        }
        if self.open_existing_account_for_read(account_id)?.is_none() {
            return Ok(Vec::new());
        }
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.delete_attachment_and_update_uid(local_msg_id, local_att_id, new_uid)
    }

    pub fn export_message_attachments(
        &self,
        message_id: u32,
        dest_dir: &Path,
    ) -> Result<Vec<PathBuf>, String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.export_message_attachments(local_msg_id, dest_dir)
    }

    pub fn set_message_seen(&mut self, message_id: u32, seen: bool) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_message_seen(local_msg_id, seen)
    }

    pub fn set_folder_all_seen(&mut self, folder_id: u32) -> Result<(), String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_folder_all_seen(local_fid)
    }

    pub fn clear_folder(&mut self, folder_id: u32) -> Result<(), String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.clear_folder(local_fid)
    }

    pub fn folder_unread_remote_ids(&self, folder_id: u32) -> Result<Vec<(u32, String)>, String> {
        let Some((account_id, local_fid)) = self.resolve_scoped_account(folder_id)? else {
            return Ok(Vec::new());
        };
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        db.folder_unread_remote_ids(local_fid)
    }

    pub fn set_message_flagged(&mut self, message_id: u32, flagged: bool) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_message_flagged(local_msg_id, flagged)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_outbox(
        &mut self,
        account_id: u32,
        to_addr: &str,
        cc_addr: &str,
        bcc_addr: &str,
        subject: &str,
        body_text: &str,
        in_reply_to: &str,
        attachment_paths: &[String],
        created_at: i64,
        send_at: Option<i64>,
    ) -> Result<u32, String> {
        self.enqueue_outbox_from_draft(
            account_id,
            to_addr,
            cc_addr,
            bcc_addr,
            subject,
            body_text,
            in_reply_to,
            "",
            "",
            "",
            None,
            attachment_paths,
            created_at,
            send_at,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_outbox_from_draft(
        &mut self,
        account_id: u32,
        to_addr: &str,
        cc_addr: &str,
        bcc_addr: &str,
        subject: &str,
        body_text: &str,
        in_reply_to: &str,
        from_addr: &str,
        reply_to: &str,
        body_format: &str,
        body_html: Option<&str>,
        attachment_paths: &[String],
        created_at: i64,
        send_at: Option<i64>,
        local_draft_id: Option<u32>,
    ) -> Result<u32, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.enqueue_outbox_from_draft(
            account_id,
            to_addr,
            cc_addr,
            bcc_addr,
            subject,
            body_text,
            in_reply_to,
            from_addr,
            reply_to,
            body_format,
            body_html,
            attachment_paths,
            created_at,
            send_at,
            local_draft_id,
        )
    }

    pub fn update_outbox_status(
        &mut self,
        outbox_id: u32,
        status: OutboxStatus,
        last_error: &str,
    ) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global
            .update_outbox_status(outbox_id, status, last_error)
    }

    pub fn delete_outbox(&mut self, outbox_id: u32) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_outbox(outbox_id)
    }

    pub(crate) fn recover_interrupted_outbox(&self) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.recover_interrupted_outbox()
    }

    pub fn claim_outbox_for_delivery(
        &mut self,
        outbox_id: u32,
        now: i64,
    ) -> Result<Option<OutboxItem>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.claim_outbox_for_delivery(outbox_id, now)
    }

    pub fn claim_outbox_for_retry(&mut self, outbox_id: u32) -> Result<Option<OutboxItem>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.claim_outbox_for_retry(outbox_id)
    }

    pub fn list_due_queued_ids(
        &self,
        account_id: Option<u32>,
        now: i64,
    ) -> Result<Vec<(u32, u32)>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_due_queued_ids(account_id, now)
    }

    pub fn next_queued_send_at(&self, now: i64) -> Result<Option<i64>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.next_queued_send_at(now)
    }

    pub fn outbox_status(
        &self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<Option<OutboxStatus>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.load_outbox_status(account_id, outbox_id)
    }

    pub fn undo_queued_outbox(
        &mut self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<Option<u32>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.undo_queued_outbox(account_id, outbox_id)
    }

    pub fn restore_outbox_to_draft(
        &mut self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<Option<u32>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.restore_outbox_to_draft(account_id, outbox_id)
    }

    pub fn delete_queued_outbox(&mut self, outbox_id: u32) -> Result<bool, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_queued_outbox(outbox_id)
    }

    pub fn delete_removable_outbox(
        &mut self,
        account_id: u32,
        outbox_id: u32,
    ) -> Result<bool, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_removable_outbox(account_id, outbox_id)
    }

    pub fn list_outbox(&self, account_id: u32) -> Result<Vec<OutboxItem>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_outbox(account_id)
    }

    pub fn upsert_draft(&mut self, draft: &LocalDraft) -> Result<u32, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.upsert_draft(draft)
    }

    pub fn list_drafts(&self) -> Result<Vec<LocalDraft>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_drafts()
    }

    pub(crate) fn referenced_attachment_paths(&self) -> Result<Vec<String>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.referenced_attachment_paths()
    }

    pub fn load_draft(&self, draft_id: u32) -> Result<Option<LocalDraft>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.load_draft(draft_id)
    }

    pub fn list_templates(&self) -> Result<Vec<MailTemplate>, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        self.global.list_templates()
    }

    pub fn upsert_template(&mut self, template: &MailTemplate) -> Result<u32, String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.upsert_template(template)
    }

    pub fn delete_template(&mut self, template_id: u32) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_template(template_id)
    }

    pub fn delete_draft(&mut self, draft_id: u32) -> Result<(), String> {
        let _lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
        self.global.delete_draft(draft_id)
    }

    /// Remove all cached folders, messages, outbox, drafts, and on-disk account folder for `account_id`.
    pub fn delete_account_data(&mut self, account_id: u32) -> Result<(), String> {
        if self.is_read_only() {
            return Err("只读缓存连接不允许删除账号数据".to_string());
        }
        self.validate_binding()?;

        let mut dir_to_remove: Option<PathBuf> = None;
        if let Some(db) = self.accounts.borrow_mut().remove(&account_id) {
            dir_to_remove = db.dir.clone();
            let _ = db.checkpoint();
            drop(db);
        }
        if let Some((slot, dir_name)) = self.account_to_slot.borrow_mut().remove(&account_id) {
            self.slot_to_account.borrow_mut().remove(&slot);
            if dir_to_remove.is_none() {
                if let StoreMode::Disk {
                    ref mail_data_dir, ..
                } = self.mode
                {
                    if let Ok(p) = config::account_mail_dir_in(mail_data_dir, &dir_name) {
                        dir_to_remove = Some(p);
                    }
                }
            }
        }

        let mut maint_guard = dir_to_remove
            .as_deref()
            .map(|dir| StorageCoordinator::global().acquire_exclusive_maintenance(dir))
            .transpose()?;

        let db_dir = {
            let _global_lease = self.begin_global_op(StorageLeaseKind::ReadWrite)?;
            self.global.remove_account_records(account_id)?
        };
        if dir_to_remove.is_none() {
            if let (Some(dir_name), StoreMode::Disk { mail_data_dir, .. }) = (db_dir, &self.mode) {
                dir_to_remove = config::account_mail_dir_in(mail_data_dir, &dir_name).ok();
                if maint_guard.is_none() {
                    maint_guard = dir_to_remove
                        .as_deref()
                        .map(|dir| StorageCoordinator::global().acquire_exclusive_maintenance(dir))
                        .transpose()?;
                }
            }
        }
        if let Some(dir) = dir_to_remove {
            if dir.exists() {
                let mut removed = false;
                for attempt in 0..4 {
                    match std::fs::remove_dir_all(&dir) {
                        Ok(()) => {
                            removed = true;
                            break;
                        }
                        Err(_) if attempt < 3 => {
                            std::thread::sleep(std::time::Duration::from_millis(
                                25 * (attempt as u64 + 1),
                            ));
                        }
                        Err(_) => break,
                    }
                }
                if !removed && dir.exists() {
                    let mut quarantined = false;
                    if let Some(parent) = dir.parent() {
                        let ts = chrono::Utc::now().timestamp_millis();
                        let tombstone = parent.join(format!(".deleted-{account_id}-{ts}"));
                        if std::fs::rename(&dir, &tombstone).is_ok() {
                            quarantined = true;
                            let _ = std::fs::remove_dir_all(&tombstone);
                        }
                    }
                    if !quarantined && dir.exists() {
                        // Windows 上若同进程其他只读/异步句柄仍持有空闲 SQLite 连接，
                        // rename 目录会返回 os error 5/32；写入 `.deleted` 标记让所有路径
                        // 立即将其视为已删除，并在下次打开或句柄释放后由 sweep 清理。
                        std::fs::write(dir.join(DELETED_ACCOUNT_MARKER), b"").map_err(|e| {
                            format!("无法删除或隔离账号数据目录 ({}): {e}", dir.display())
                        })?;
                    }
                }
            }
        }
        drop(maint_guard);
        Ok(())
    }

    pub fn list_thread_summaries(
        &self,
        account_id: u32,
        head_message_id: u32,
        subject: &str,
    ) -> Result<Vec<MessageSummary>, String> {
        let Some(db) = self.open_existing_account_for_read(account_id)? else {
            return Ok(Vec::new());
        };
        let local_head_id = decode_scoped_id(head_message_id)
            .map(|(_, lid)| lid)
            .unwrap_or(0);
        db.list_thread_summaries(local_head_id, subject)
    }

    pub fn set_message_tags(&mut self, message_id: u32, tags: &[String]) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.set_message_tags(local_msg_id, tags)
    }

    pub fn snooze_message(&mut self, message_id: u32, until_ts: i64) -> Result<(), String> {
        let Some((account_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Ok(());
        };
        let mut db = self.open_or_get_account_for_write(account_id)?;
        db.snooze_message(local_msg_id, until_ts)
    }

    pub fn wake_due_snoozed(&mut self, now_ts: i64) -> Result<Vec<(u32, u32, String)>, String> {
        let _global_lease = self.begin_global_op(StorageLeaseKind::ReadOnly)?;
        let _lease = self.begin_mail_op(StorageLeaseKind::ReadWrite)?;
        let mut woken = Vec::new();
        for acc_id in self.all_known_account_ids() {
            if self.open_existing_account_for_read(acc_id)?.is_some() {
                let mut db = self.open_or_get_account_for_write(acc_id)?;
                woken.extend(db.wake_due_snoozed(now_ts)?);
            }
        }
        Ok(woken)
    }

    pub fn copy_message_to_folder(
        &mut self,
        message_id: u32,
        target_account_id: u32,
        target_folder_path: &str,
    ) -> Result<(), String> {
        let Some((src_acc_id, local_msg_id)) = self.resolve_scoped_account(message_id)? else {
            return Err("未找到要复制的源邮件".to_string());
        };
        if src_acc_id == target_account_id {
            let mut db = self.open_or_get_account_for_write(src_acc_id)?;
            return db.copy_message_within_same_account(local_msg_id, target_folder_path);
        }
        let payload = {
            let Some(src_db) = self.open_existing_account_for_read(src_acc_id)? else {
                return Err("未找到源账号缓存库".to_string());
            };
            let Some(p) = src_db.export_message_for_cross_account_copy(local_msg_id)? else {
                return Err("源邮件不存在".to_string());
            };
            p
        };
        let mut dst_db = self.open_or_get_account_for_write(target_account_id)?;
        dst_db.insert_copied_message(target_folder_path, &payload)
    }

    #[cfg(test)]
    pub(crate) fn global_conn(&self) -> &Connection {
        &self.global.conn
    }

    #[cfg(test)]
    pub(crate) fn with_account_mail_conn<T>(
        &mut self,
        account_id: u32,
        f: impl FnOnce(&Connection) -> T,
    ) -> T {
        let db = self.open_or_get_account_for_write(account_id).unwrap();
        f(&db.mail_conn)
    }

    #[cfg(test)]
    pub(crate) fn account_dir_for(&self, account_id: u32) -> Option<PathBuf> {
        self.accounts
            .borrow()
            .get(&account_id)
            .and_then(|db| db.dir.clone())
    }
}

pub(crate) fn sync_message_rfc_refs(
    conn: &Connection,
    message_row_id: u32,
    message_id: &str,
    in_reply_to: &str,
    references_header: &str,
) -> Result<(), String> {
    {
        let mut del_stmt = conn
            .prepare_cached("DELETE FROM message_rfc_refs WHERE message_row_id = ?1")
            .map_err(|e| format!("准备清理旧 RFC 会话索引失败: {e}"))?;
        del_stmt
            .execute(params![message_row_id])
            .map_err(|e| format!("清理旧 RFC 会话索引失败: {e}"))?;
    }

    let mut tokens: HashSet<String> = HashSet::new();
    for tok in extract_rfc_message_ids(message_id)
        .into_iter()
        .chain(extract_rfc_message_ids(in_reply_to))
        .chain(extract_rfc_message_ids(references_header))
    {
        tokens.insert(tok);
    }
    if tokens.is_empty() {
        return Ok(());
    }

    let mut stmt = conn
        .prepare_cached(
            "INSERT OR IGNORE INTO message_rfc_refs (message_row_id, token)
             VALUES (?1, ?2)",
        )
        .map_err(|e| format!("准备写入 RFC 会话索引失败: {e}"))?;
    for tok in tokens {
        stmt.execute(params![message_row_id, tok])
            .map_err(|e| format!("写入 RFC 会话索引失败: {e}"))?;
    }
    Ok(())
}

pub(crate) fn collect_attachment_paths<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("准备查询附件路径失败: {e}"))?;
    let rows = stmt
        .query_map(params, |row| row.get::<_, String>(0))
        .map_err(|e| format!("读取附件路径失败: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("收集附件路径失败: {e}"))?;
    Ok(rows)
}

pub(crate) fn split_address(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    if let (Some(start), Some(end)) = (trimmed.find('<'), trimmed.find('>')) {
        if start < end {
            return (
                trimmed[..start].trim().to_string(),
                trimmed[start + 1..end].trim().to_string(),
            );
        }
    }
    (String::new(), trimmed.to_string())
}

pub(crate) fn sanitize_attachment_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment.bin");
    config::sanitize_windows_filename(base, "attachment.bin")
}

pub(crate) const DELETED_ACCOUNT_MARKER: &str = ".deleted";

pub(crate) fn is_deleted_account_dir(dir: &Path) -> bool {
    dir.join(DELETED_ACCOUNT_MARKER).exists()
}

fn sweep_deleted_account_dirs(mail_data_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(mail_data_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let path = entry.path();
        let is_tombstone =
            name.to_string_lossy().starts_with(".deleted-") || is_deleted_account_dir(&path);
        if !is_tombstone {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let is_reparse = {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                meta.file_type().is_symlink() || meta.file_attributes() & 0x400 != 0
            }
            #[cfg(not(windows))]
            {
                meta.file_type().is_symlink()
            }
        };
        if !is_reparse && meta.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[cfg(windows)]
fn volume_supports_named_streams(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
    const FILE_NAMED_STREAMS: u32 = 0x0004_0000;

    let path_w: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut vol_buf = vec![0u16; 261];
    if unsafe { GetVolumePathNameW(path_w.as_ptr(), vol_buf.as_mut_ptr(), vol_buf.len() as u32) }
        == 0
    {
        return true;
    }
    let mut fs_flags: u32 = 0;
    if unsafe {
        GetVolumeInformationW(
            vol_buf.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut fs_flags,
            std::ptr::null_mut(),
            0,
        )
    } == 0
    {
        return true;
    }
    (fs_flags & FILE_NAMED_STREAMS) != 0
}

pub(crate) fn deduplicate_filename(filename: &str, used: &mut HashSet<String>) -> String {
    let lower = filename.to_lowercase();
    if used.insert(lower) {
        return filename.to_string();
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    let ext = path.extension().and_then(|e| e.to_str());
    for idx in 1..10_000 {
        let candidate = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({idx}).{e}"),
            _ => format!("{stem} ({idx})"),
        };
        if used.insert(candidate.to_lowercase()) {
            return candidate;
        }
    }
    filename.to_string()
}

/// Write an untrusted mail attachment to disk atomically and mark it with
/// Windows Mark-of-the-Web (`Zone.Identifier` / `ZoneId=3`).
pub(crate) fn write_exported_attachment(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut cursor = std::io::Cursor::new(bytes);
    write_exported_attachment_from_reader(path, &mut cursor)
}

/// Stream an untrusted mail attachment to disk atomically and mark it with
/// Windows Mark-of-the-Web (`Zone.Identifier` / `ZoneId=3`).
pub(crate) fn write_exported_attachment_from_reader(
    path: &Path,
    reader: &mut dyn std::io::Read,
) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_EXPORT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let (temp, mut file) = loop {
        let temp = parent.join(format!(
            ".kitemail-export-{}-{}.tmp",
            std::process::id(),
            NEXT_EXPORT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = (|| {
        std::io::copy(reader, &mut file)?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Foundation::{
                ERROR_INVALID_NAME, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
            };
            use windows_sys::Win32::Storage::FileSystem::{
                MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
            };
            let mut stream = temp.as_os_str().to_os_string();
            stream.push(":Zone.Identifier");
            if let Err(e) = std::fs::write(&stream, b"[ZoneTransfer]\r\nZoneId=3\r\n") {
                let raw = e.raw_os_error().map(|c| c as u32);
                let ads_unsupported = matches!(
                    raw,
                    Some(c) if c == ERROR_NOT_SUPPORTED
                        || c == ERROR_INVALID_PARAMETER
                        || c == ERROR_INVALID_NAME
                        || c == 120
                        || c == 282
                ) || e.kind() == std::io::ErrorKind::Unsupported
                    || !volume_supports_named_streams(&temp);
                if !ads_unsupported {
                    return Err(std::io::Error::new(
                        e.kind(),
                        format!("无法设置 Windows 来源标记，原目标未更改: {e}"),
                    ));
                }
            }
            let source: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
            let dest: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            if unsafe {
                MoveFileExW(
                    source.as_ptr(),
                    dest.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        #[cfg(not(windows))]
        std::fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod special_folder_tests {
    use super::*;
    use crate::config::SpecialFoldersConfig;

    fn sample_header(uid: u32, msg_id: &str, subject: &str, unread: bool) -> CachedHeaderInput {
        CachedHeaderInput {
            uid,
            message_id: msg_id.to_string(),
            in_reply_to: String::new(),
            references_header: String::new(),
            sender: "Alice <alice@example.com>".to_string(),
            recipients: "bob@example.com".to_string(),
            cc: String::new(),
            subject: subject.to_string(),
            preview: "preview".to_string(),
            date_ts: 1_700_000_000 + i64::from(uid),
            date_display: "10:00".to_string(),
            unread,
            flagged: false,
            has_attachment: false,
        }
    }

    fn remote_folder(name: &str, path: &str) -> RemoteFolder {
        RemoteFolder {
            name: name.to_string(),
            path: path.to_string(),
            unread_count: 0,
            total_count: 0,
        }
    }

    #[test]
    fn custom_special_folders_drive_unified_queries_unread_roles_and_attachments() {
        let mut cache = CacheStore::open_in_memory().unwrap();
        let folders = cache
            .sync_folders_with_flags(
                1,
                &[
                    (remote_folder("收件箱", "INBOX"), true),
                    (remote_folder("Archive", "Archive"), false),
                    (remote_folder("Vault", "Custom/Vault"), false),
                    (remote_folder("Sent", "Sent"), false),
                    (remote_folder("OutboxSent", "OutboxSent"), false),
                    (remote_folder("BinCustom", "BinCustom"), false),
                    (remote_folder("SpamCustom", "SpamCustom"), false),
                ],
            )
            .unwrap();
        let id_of = |path: &str| folders.iter().find(|f| f.path == path).unwrap().id;

        cache
            .commit_folder_headers(
                1,
                id_of("INBOX"),
                1,
                &[sample_header(1, "<inbox@t>", "Inbox Mail", true)],
                None,
            )
            .unwrap();
        cache
            .commit_folder_headers(
                1,
                id_of("Custom/Vault"),
                1,
                &[sample_header(2, "<vault@t>", "Vault Mail", false)],
                None,
            )
            .unwrap();
        cache
            .commit_folder_headers(
                1,
                id_of("Archive"),
                1,
                &[sample_header(
                    3,
                    "<heur-arch@t>",
                    "Heuristic Archive",
                    false,
                )],
                None,
            )
            .unwrap();
        cache
            .commit_folder_headers(
                1,
                id_of("OutboxSent"),
                1,
                &[sample_header(
                    4,
                    "<outboxsent@t>",
                    "Custom Sent Mail",
                    false,
                )],
                None,
            )
            .unwrap();
        cache
            .commit_folder_headers(
                1,
                id_of("Sent"),
                1,
                &[sample_header(5, "<heur-sent@t>", "Heuristic Sent", false)],
                None,
            )
            .unwrap();
        cache
            .commit_folder_headers(
                1,
                id_of("BinCustom"),
                1,
                &[sample_header(6, "<bin@t>", "Custom Trash Unread", true)],
                None,
            )
            .unwrap();
        cache
            .commit_folder_headers(
                1,
                id_of("SpamCustom"),
                1,
                &[sample_header(7, "<spam@t>", "Custom Junk Unread", true)],
                None,
            )
            .unwrap();

        let custom_vault_msg_id = cache
            .list_messages_page(id_of("Custom/Vault"), "", 0, 10)
            .unwrap()
            .items[0]
            .id;
        cache
            .store_message_body(
                custom_vault_msg_id,
                "body",
                &[CachedAttachmentInput::downloaded(
                    "vault.pdf",
                    "application/pdf",
                    b"pdf".to_vec(),
                )],
            )
            .unwrap();

        let mut acc = AccountConfig {
            id: 1,
            email: "u@example.com".to_string(),
            special_folders: SpecialFoldersConfig {
                sent: "OutboxSent".to_string(),
                archive: "Custom/Vault".to_string(),
                trash: "BinCustom".to_string(),
                junk: "SpamCustom".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        cache
            .sync_account_registry(std::slice::from_ref(&acc))
            .unwrap();

        // 文件夹角色解析命中自定义目录。
        assert_eq!(
            cache.find_archive_folder(1).unwrap().map(|(_, p)| p),
            Some("Custom/Vault".to_string())
        );
        assert_eq!(
            cache.find_sent_folder(1).unwrap().map(|(_, p)| p),
            Some("OutboxSent".to_string())
        );
        assert_eq!(
            cache.find_trash_folder(1).unwrap().map(|(_, p)| p),
            Some("BinCustom".to_string())
        );
        assert_eq!(
            cache.find_spam_folder(1).unwrap().map(|(_, p)| p),
            Some("SpamCustom".to_string())
        );

        // 统一归档 / 已发送 / 回收站 / 垃圾邮件视图仅命中自定义路径。
        let archived = cache
            .list_archived_messages_for_accounts(
                &[1],
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                10,
            )
            .unwrap();
        assert_eq!(
            archived
                .items
                .iter()
                .map(|m| m.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["Vault Mail"]
        );

        let sent = cache
            .list_sent_messages_for_accounts(
                &[1],
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                10,
            )
            .unwrap();
        assert_eq!(
            sent.items
                .iter()
                .map(|m| m.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["Custom Sent Mail"]
        );

        let trash = cache
            .list_trash_messages_for_accounts(
                &[1],
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                10,
            )
            .unwrap();
        assert_eq!(
            trash
                .items
                .iter()
                .map(|m| m.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["Custom Trash Unread"]
        );

        let junk = cache
            .list_junk_messages_for_accounts(
                &[1],
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                10,
            )
            .unwrap();
        assert_eq!(
            junk.items
                .iter()
                .map(|m| m.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["Custom Junk Unread"]
        );

        // 统一未读视图排除自定义回收站与垃圾邮件目录。
        let unread = cache
            .list_unread_messages_for_accounts(
                &[1],
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                10,
            )
            .unwrap();
        assert_eq!(
            unread
                .items
                .iter()
                .map(|m| m.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["Inbox Mail"]
        );

        // 附件总览的角色解析命中自定义归档目录。
        let attachments = cache.list_cached_attachments("", 0, 10).unwrap();
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].folder_role.as_deref(), Some("archive"));

        // 配置不存在的路径时回落到启发式目录。
        acc.special_folders.archive = "Missing/Archive".to_string();
        acc.special_folders.sent = String::new();
        cache.sync_account_registry(&[acc]).unwrap();
        assert_eq!(
            cache.find_archive_folder(1).unwrap().map(|(_, p)| p),
            Some("Archive".to_string())
        );
        assert_eq!(
            cache.find_sent_folder(1).unwrap().map(|(_, p)| p),
            Some("Sent".to_string())
        );
    }

    #[test]
    fn disk_cache_reads_updated_accounts_toml_special_folders() {
        let dir = std::env::temp_dir().join(format!(
            "kitemail-s06-disk-cache-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut acc = AccountConfig {
            id: 1,
            email: "disk@example.com".to_string(),
            ..Default::default()
        };
        config::save_accounts_in(&dir, std::slice::from_ref(&acc)).unwrap();

        let mut cache = CacheStore::open_for_data_dir(&dir).unwrap();
        let folders = cache
            .sync_folders_with_flags(
                1,
                &[
                    (remote_folder("收件箱", "INBOX"), true),
                    (remote_folder("Vault", "Custom/Vault"), false),
                    (remote_folder("Dispatched", "Custom/OutboxCopy"), false),
                ],
            )
            .unwrap();
        let vault_id = folders
            .iter()
            .find(|f| f.path == "Custom/Vault")
            .unwrap()
            .id;
        let sent_id = folders
            .iter()
            .find(|f| f.path == "Custom/OutboxCopy")
            .unwrap()
            .id;
        cache
            .commit_folder_headers(
                1,
                vault_id,
                1,
                &[sample_header(10, "<disk-vault@t>", "Disk Vault", false)],
                None,
            )
            .unwrap();
        cache
            .commit_folder_headers(
                1,
                sent_id,
                1,
                &[sample_header(11, "<disk-sent@t>", "Disk Sent", false)],
                None,
            )
            .unwrap();

        // 初始未配置特殊目录时，统一查询不命中 Custom/Vault / Custom/OutboxCopy。
        assert_eq!(cache.find_archive_folder(1).unwrap(), None);
        assert_eq!(cache.find_sent_folder(1).unwrap(), None);

        // 外部写入 accounts.toml（模拟侧栏右键或账号页更新）后，已打开的 CacheStore 与只读实例都能立即生效。
        acc.special_folders.archive = "Custom/Vault".to_string();
        acc.special_folders.sent = "Custom/OutboxCopy".to_string();
        config::upsert_account_in(&dir, acc).unwrap();

        assert_eq!(
            cache.find_archive_folder(1).unwrap().map(|(_, p)| p),
            Some("Custom/Vault".to_string())
        );
        assert_eq!(
            cache.find_sent_folder(1).unwrap().map(|(_, p)| p),
            Some("Custom/OutboxCopy".to_string())
        );

        let ro = CacheStore::open_for_data_dir_read_only(&dir).unwrap();
        let archived = ro
            .list_archived_messages_for_accounts(
                &[1],
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                10,
            )
            .unwrap();
        assert_eq!(archived.total, 1);
        assert_eq!(archived.items[0].subject, "Disk Vault");

        let sent = ro
            .list_sent_messages_for_accounts(
                &[1],
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                10,
            )
            .unwrap();
        assert_eq!(sent.total, 1);
        assert_eq!(sent.items[0].subject, "Disk Sent");

        drop(ro);
        cache.checkpoint_and_close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
