//! Dedicated Tokio worker thread orchestrating cache, credentials, IMAP, SMTP, and Graph OAuth2.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::auto_empty;
use crate::cache::{write_exported_attachment, AttachmentRecord, CacheStore};
use crate::config::{self, AccountConfig, AppPreferences, AuthBackend};
use crate::filter_plan;
use crate::search_query::SearchQuery;
use crate::secrets::{self, AccountSecrets};
use crate::smtp_client::SendOutcome;
use crate::{
    graph_client, imap_client, jmap, oauth, smtp_client, FetchedMessageBody, FilterRunReport,
    FolderSummary, MailRequest, MessageDetail, MessageFilter, MessageSort, MessageSummary,
    OutboxItem, OutboxStatus, QuickFilterSet, UnifiedView, WorkerEvent,
};

mod actions;
mod filters;
mod send;
mod sync;
#[cfg(test)]
mod tests;

#[cfg(test)]
use actions::needs_target_credential_check;
use actions::{
    handle_change_mail_data_dir, handle_create_folder, handle_create_local_archive_folder,
    handle_delete_account, handle_delete_folder, handle_delete_local_archive_message,
    handle_empty_folder, handle_export_archive, handle_export_forward_attachments,
    handle_fetch_attachment_bytes, handle_fetch_raw_message, handle_import_mbox_to_local_archive,
    handle_list_local_archive_folders, handle_list_local_archive_messages, handle_load_all_cached,
    handle_load_local_archive_message, handle_load_message_body, handle_mark_folder_all_read,
    handle_move_local_archive_message, handle_rename_folder, handle_save_all_attachments,
    handle_save_and_sync_account, handle_save_attachment, handle_set_account_enabled,
    handle_start_microsoft_oauth, handle_strip_attachment, handle_undo_message_move,
    handle_verify_account, merge_filter_options, move_message_inner, scope_search_account_ids,
    search_server_inner, unsubscribe_one_click_post, MoveTarget,
};
use filters::{
    handle_run_filter_rules, handle_sweep_blocked_senders, push_message_flag_to_server,
    MessageFlagKind,
};
use send::{
    answer_read_receipt, deliver_due_outbox, deliver_due_outbox_tick, handle_undo_outbox_item,
    next_outbox_wait, prune_forward_copies, resolve_send_due_ts, retry_outbox_item,
    send_outbox_item, OUTBOX_TICK_MAX,
};
pub(crate) use sync::resolve_account_role_folder;
use sync::{
    load_older_messages_inner, refresh_account_watcher, stop_account_idle_watcher,
    wake_due_snoozed_messages, BackgroundTasks,
};

type TokenCache = HashMap<u32, (String, Instant, AccountConfig)>;

type IdleWatchers = HashMap<u32, tokio::task::JoinHandle<()>>;

type SharedAsyncCache = Arc<std::sync::Mutex<Option<CacheStore>>>;

/// Bounded capacity for the external UI -> worker request channel.
const EXTERNAL_REQ_CHANNEL_CAP: usize = 512;

/// Bounded capacity for internal watcher / timer / maintenance wakeups.
const INTERNAL_CMD_CHANNEL_CAP: usize = 256;

/// Bounded capacity for the worker -> UI event channel.
const WORKER_EVENT_CHANNEL_CAP: usize = 4096;

/// Tracks spawned async tasks so shutdown or data-dir migration can abort them cleanly.
#[derive(Clone, Default)]
struct TaskRegistry {
    next_id: Arc<std::sync::atomic::AtomicU64>,
    epoch: Arc<std::sync::atomic::AtomicU64>,
    tasks: Arc<std::sync::Mutex<HashMap<u64, tokio::task::AbortHandle>>>,
}

struct TaskCleanupGuard {
    id: u64,
    tasks: Arc<std::sync::Mutex<HashMap<u64, tokio::task::AbortHandle>>>,
}

impl Drop for TaskCleanupGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.tasks.lock() {
            guard.remove(&self.id);
        }
    }
}

impl TaskRegistry {
    fn current_epoch(&self) -> u64 {
        self.epoch.load(std::sync::atomic::Ordering::Acquire)
    }

    fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cleanup_guard = TaskCleanupGuard {
            id,
            tasks: Arc::clone(&self.tasks),
        };
        let mut guard = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let handle = tokio::spawn(async move {
            let _cleanup = cleanup_guard;
            fut.await;
        });
        guard.insert(id, handle.abort_handle());
    }

    fn spawn_if_epoch<F>(&self, expected_epoch: u64, fut: F) -> Option<tokio::task::AbortHandle>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut guard = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if self.epoch.load(std::sync::atomic::Ordering::Acquire) != expected_epoch {
            return None;
        }
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cleanup_guard = TaskCleanupGuard {
            id,
            tasks: Arc::clone(&self.tasks),
        };
        let handle = tokio::spawn(async move {
            let _cleanup = cleanup_guard;
            fut.await;
        });
        let abort_handle = handle.abort_handle();
        guard.insert(id, abort_handle.clone());
        Some(abort_handle)
    }

    fn abort_all(&self) {
        let handles: Vec<tokio::task::AbortHandle> = match self.tasks.lock() {
            Ok(mut guard) => {
                self.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                guard.drain().map(|(_, h)| h).collect()
            }
            Err(_) => {
                self.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Vec::new()
            }
        };
        for handle in handles {
            handle.abort();
        }
    }
}

/// Per-key async mutex slots so mailbox/outbox operations serialize per account
/// without blocking other accounts or the main `worker_loop`.
#[derive(Clone, Default)]
struct SlotLocks {
    slots: Arc<std::sync::Mutex<HashMap<u32, Arc<tokio::sync::Mutex<()>>>>>,
}

impl SlotLocks {
    fn for_key(&self, key: u32) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn clear(&self) {
        if let Ok(mut guard) = self.slots.lock() {
            guard.clear();
        }
    }
}

/// 交互式连续/批量 IMAP 写操作在空闲此时间后自动登出并释放底层连接。
const SHORT_LIVED_IMAP_IDLE_TTL: Duration = Duration::from_secs(15);

/// 确定性批次（过滤规则扫描、屏蔽名单清扫、同步后联动）内的惰性可复用 IMAP 会话。
///
/// 未触发任何需要远端 IMAP 写入的操作时不会建立连接；一旦触发写入，则在批次内
/// 复用同一 TCP+TLS+LOGIN 连接与已选邮箱，账号或凭据变化时自动登出旧会话并重建，
/// 批次结束时由调用方显式 [`BatchImapSession::close`] 释放。
struct BatchImapSession {
    session: Option<imap_client::ReusableImapSession>,
}

impl BatchImapSession {
    fn new() -> Self {
        Self { session: None }
    }

    async fn get_or_init(
        &mut self,
        account: &AccountConfig,
        password: &str,
    ) -> &mut imap_client::ReusableImapSession {
        let need_replace = match self.session.as_ref() {
            Some(existing) => !existing.matches_credentials(account, password),
            None => true,
        };
        if need_replace {
            if let Some(old) = self.session.take() {
                old.close().await;
            }
            self.session = Some(imap_client::ReusableImapSession::new(
                account.clone(),
                password.to_string(),
            ));
        }
        self.session
            .as_mut()
            .expect("batch IMAP session initialized")
    }

    async fn close(mut self) {
        if let Some(session) = self.session.take() {
            session.close().await;
        }
    }
}

struct PooledImapEntry {
    session: imap_client::ReusableImapSession,
    generation: u64,
}

type PooledImapSlots =
    Arc<std::sync::Mutex<HashMap<u32, Arc<tokio::sync::Mutex<Option<PooledImapEntry>>>>>>;

type EvictTimerMap = Arc<std::sync::Mutex<HashMap<u32, (u64, tokio::task::AbortHandle)>>>;

/// 交互式高频操作（批量标记已读/星标、批量移动/归档/删除）的短生命周期每账号会话池。
///
/// 每账号最多持有一条 [`imap_client::ReusableImapSession`]，并通过账号级异步互斥锁
/// 串行复用，避免前端连续下发多封操作时并发新建大量 TCP+TLS+LOGIN 触发服务商限流；
/// 空闲满 `idle_ttl` 后自动触发 `LOGOUT` 回收连接。
#[derive(Clone)]
struct ShortLivedImapPool {
    idle_ttl: Duration,
    slots: PooledImapSlots,
    evict_timers: EvictTimerMap,
    next_gen: Arc<std::sync::atomic::AtomicU64>,
    tasks: TaskRegistry,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
}

impl ShortLivedImapPool {
    fn new(
        idle_ttl: Duration,
        tasks: TaskRegistry,
        shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Self {
        Self {
            idle_ttl,
            slots: Arc::new(std::sync::Mutex::new(HashMap::new())),
            evict_timers: Arc::new(std::sync::Mutex::new(HashMap::new())),
            next_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            tasks,
            shutdown_rx,
        }
    }

    fn slot_for(&self, account_id: u32) -> Arc<tokio::sync::Mutex<Option<PooledImapEntry>>> {
        let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(account_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone()
    }

    async fn lease(&self, account: &AccountConfig, password: &str) -> ImapPoolLease {
        let slot = self.slot_for(account.id);
        let mut guard = slot.clone().lock_owned().await;
        let task_epoch = self.tasks.current_epoch();
        let stale = match guard.as_ref() {
            Some(entry) if !entry.session.matches_credentials(account, password) => guard.take(),
            _ => None,
        };
        if let Some(old) = stale {
            let _ = tokio::time::timeout(Duration::from_secs(2), old.session.close()).await;
        }
        if guard.is_none() {
            let gen = self
                .next_gen
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                + 1;
            *guard = Some(PooledImapEntry {
                session: imap_client::ReusableImapSession::new(
                    account.clone(),
                    password.to_string(),
                ),
                generation: gen,
            });
        }
        ImapPoolLease {
            pool: self.clone(),
            account_id: account.id,
            task_epoch,
            slot,
            guard: Some(guard),
        }
    }

    fn cancel_idle_evict(&self, account_id: u32) {
        let prev = {
            let mut timers = self.evict_timers.lock().unwrap_or_else(|e| e.into_inner());
            timers.remove(&account_id)
        };
        if let Some((_, handle)) = prev {
            handle.abort();
        }
    }

    fn schedule_idle_evict(
        &self,
        account_id: u32,
        slot: Arc<tokio::sync::Mutex<Option<PooledImapEntry>>>,
        expected_gen: u64,
        task_epoch: u64,
    ) {
        if *self.shutdown_rx.borrow() {
            self.cancel_idle_evict(account_id);
            return;
        }
        let idle_ttl = self.idle_ttl;
        let mut shutdown_rx = self.shutdown_rx.clone();
        let evict_timers = Arc::clone(&self.evict_timers);
        let mut timers = self.evict_timers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, prev_handle)) = timers.remove(&account_id) {
            prev_handle.abort();
        }
        let timers_for_task = Arc::clone(&evict_timers);
        let Some(handle) = self.tasks.spawn_if_epoch(task_epoch, async move {
            tokio::select! {
                _ = tokio::time::sleep(idle_ttl) => {}
                _ = shutdown_rx.changed() => {}
            }
            {
                let mut map = timers_for_task.lock().unwrap_or_else(|e| e.into_inner());
                if map
                    .get(&account_id)
                    .is_some_and(|(gen, _)| *gen == expected_gen)
                {
                    map.remove(&account_id);
                }
            }
            let stale = {
                let mut guard = slot.lock().await;
                match guard.as_ref() {
                    Some(entry) if entry.generation == expected_gen => guard.take(),
                    _ => None,
                }
            };
            if let Some(entry) = stale {
                let _ = tokio::time::timeout(Duration::from_secs(2), entry.session.close()).await;
            }
        }) else {
            return;
        };
        timers.insert(account_id, (expected_gen, handle));
    }

    async fn evict_account(&self, account_id: u32) {
        self.cancel_idle_evict(account_id);
        let slot = {
            let map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&account_id).cloned()
        };
        if let Some(slot) = slot {
            let entry = slot.lock().await.take();
            if let Some(entry) = entry {
                let _ = tokio::time::timeout(Duration::from_secs(2), entry.session.close()).await;
            }
        }
    }

    async fn close_all(&self) {
        let handles: Vec<tokio::task::AbortHandle> = {
            let mut timers = self.evict_timers.lock().unwrap_or_else(|e| e.into_inner());
            timers.drain().map(|(_, (_, h))| h).collect()
        };
        for handle in handles {
            handle.abort();
        }
        let slots: Vec<Arc<tokio::sync::Mutex<Option<PooledImapEntry>>>> = {
            let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, slot)| slot).collect()
        };
        for slot in slots {
            let entry = slot.lock().await.take();
            if let Some(entry) = entry {
                let _ =
                    tokio::time::timeout(Duration::from_millis(500), entry.session.close()).await;
            }
        }
    }
}

struct ImapPoolLease {
    pool: ShortLivedImapPool,
    account_id: u32,
    task_epoch: u64,
    slot: Arc<tokio::sync::Mutex<Option<PooledImapEntry>>>,
    guard: Option<tokio::sync::OwnedMutexGuard<Option<PooledImapEntry>>>,
}

impl ImapPoolLease {
    fn session_mut(&mut self) -> &mut imap_client::ReusableImapSession {
        &mut self
            .guard
            .as_mut()
            .expect("pool guard active")
            .as_mut()
            .expect("pooled session initialized")
            .session
    }
}

impl Drop for ImapPoolLease {
    fn drop(&mut self) {
        let Some(mut guard) = self.guard.take() else {
            return;
        };
        let keep_gen = match guard.as_mut() {
            Some(entry) if entry.session.is_connected() => {
                let g = self
                    .pool
                    .next_gen
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    + 1;
                entry.generation = g;
                Some(g)
            }
            _ => {
                guard.take();
                None
            }
        };
        drop(guard);
        if let Some(expected_gen) = keep_gen {
            self.pool.schedule_idle_evict(
                self.account_id,
                Arc::clone(&self.slot),
                expected_gen,
                self.task_epoch,
            );
        } else {
            self.pool.cancel_idle_evict(self.account_id);
        }
    }
}

enum ImapSessionTarget<'a> {
    Batch(&'a mut BatchImapSession),
    Pool(&'a ShortLivedImapPool),
}

impl ImapSessionTarget<'_> {
    #[allow(clippy::too_many_arguments)]
    async fn set_flag(
        &mut self,
        account: &AccountConfig,
        password: &str,
        folder_path: &str,
        uid: u32,
        flag: &str,
        add: bool,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        match self {
            Self::Batch(batch) => {
                let session = batch.get_or_init(account, password).await;
                session
                    .set_flag(folder_path, uid, flag, add, expected_uid_validity)
                    .await
            }
            Self::Pool(pool) => {
                let mut lease = pool.lease(account, password).await;
                lease
                    .session_mut()
                    .set_flag(folder_path, uid, flag, add, expected_uid_validity)
                    .await
            }
        }
    }

    async fn move_message(
        &mut self,
        account: &AccountConfig,
        password: &str,
        src_folder: &str,
        uid: u32,
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        match self {
            Self::Batch(batch) => {
                let session = batch.get_or_init(account, password).await;
                session
                    .move_message(src_folder, uid, dest_folder, expected_uid_validity)
                    .await
            }
            Self::Pool(pool) => {
                let mut lease = pool.lease(account, password).await;
                lease
                    .session_mut()
                    .move_message(src_folder, uid, dest_folder, expected_uid_validity)
                    .await
            }
        }
    }

    async fn delete_message(
        &mut self,
        account: &AccountConfig,
        password: &str,
        folder_path: &str,
        uid: u32,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        match self {
            Self::Batch(batch) => {
                let session = batch.get_or_init(account, password).await;
                session
                    .delete_message(folder_path, uid, expected_uid_validity)
                    .await
            }
            Self::Pool(pool) => {
                let mut lease = pool.lease(account, password).await;
                lease
                    .session_mut()
                    .delete_message(folder_path, uid, expected_uid_validity)
                    .await
            }
        }
    }
}

/// Thread-safe handle to a lazily opened `CacheStore`.
///
/// Every `rusqlite` operation runs inside `tokio::task::spawn_blocking`, ensuring the
/// async lock is never held across `.await` and Tokio worker threads are never blocked
/// by synchronous SQLite I/O.
#[derive(Clone)]
struct CacheHandle {
    inner: SharedAsyncCache,
    data_dir: PathBuf,
    generation: Arc<std::sync::atomic::AtomicU64>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl CacheHandle {
    fn new(data_dir: PathBuf, initial: Option<CacheStore>) -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(initial)),
            data_dir,
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn current_gen(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Acquire)
    }

    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut CacheStore) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let expected_gen = self.current_gen();
        self.run_if_gen(expected_gen, f).await
    }

    async fn run_if_gen<T: Send + 'static>(
        &self,
        expected_gen: u64,
        f: impl FnOnce(&mut CacheStore) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let inner = Arc::clone(&self.inner);
        let data_dir = self.data_dir.clone();
        let generation = Arc::clone(&self.generation);
        let closed = Arc::clone(&self.closed);
        tokio::task::spawn_blocking(move || {
            let mut guard = inner.lock().map_err(|_| "异步缓存锁已损坏".to_string())?;
            if closed.load(std::sync::atomic::Ordering::Acquire)
                || generation.load(std::sync::atomic::Ordering::Acquire) != expected_gen
            {
                return Err("缓存正在切换或已关闭".to_string());
            }
            with_shared_cache_locked(&mut guard, &data_dir, f)
        })
        .await
        .map_err(|e| format!("数据库工作任务异常: {e}"))?
    }

    async fn close_account(&self, account_id: u32) {
        let inner = Arc::clone(&self.inner);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = inner.lock() {
                if let Some(ref mut c) = *guard {
                    c.close_account_handle(account_id);
                }
            }
        })
        .await;
    }

    async fn checkpoint_and_close(&self, bump_gen: bool, mark_closed: bool) {
        let inner = Arc::clone(&self.inner);
        let generation = Arc::clone(&self.generation);
        let closed = Arc::clone(&self.closed);
        let _ = tokio::task::spawn_blocking(move || {
            let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
            if mark_closed {
                closed.store(true, std::sync::atomic::Ordering::Release);
            }
            if bump_gen {
                generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
            if let Some(ref mut c) = *guard {
                c.checkpoint_and_close_all();
            }
            *guard = None;
        })
        .await;
    }

    async fn install_reopened(&self, new_cache: Option<CacheStore>) {
        let inner = Arc::clone(&self.inner);
        let generation = Arc::clone(&self.generation);
        let closed = Arc::clone(&self.closed);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = inner.lock() {
                *guard = new_cache;
            }
            generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            closed.store(false, std::sync::atomic::Ordering::Release);
        })
        .await;
    }

    async fn allow_reopen(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.closed
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Internal wakeups from IDLE watchers, local-write task, or background jobs.
/// Kept strictly separate from `MailWorkerHandle`'s external `req_tx` so dropping
/// `MailWorkerHandle` immediately disconnects the external request stream.
enum InternalCmd {
    TriggerAutoSync { account_id: u32 },
    TriggerSyncAll { user_initiated: bool },
    RefreshWatcher(Box<AccountConfig>),
    StopWatcher { account_id: u32 },
    RefreshOutboxTimer,
}

/// Sequential local SQLite / config writes executed in FIFO order on a dedicated
/// task (each operation runs inside `spawn_blocking`).
enum LocalWriteCmd {
    AutosaveLocalDraft(Box<crate::LocalDraft>),
    SaveLocalDraft(Box<crate::LocalDraft>),
    DeleteLocalDraft {
        draft_id: u32,
    },
    SaveTemplate(Box<crate::MailTemplate>),
    DeleteTemplate {
        template_id: u32,
    },
    SendDraft {
        account_id: u32,
        draft: Box<crate::ComposeDraft>,
        local_draft_id: Option<u32>,
        undo_token: u64,
        timing: crate::SendTiming,
        pgp_override: crate::pgp::OutboundPgpOverride,
        pgp_passphrase: Option<crate::pgp::TransientPassphrase>,
    },
    DeleteOutboxItem {
        account_id: u32,
        outbox_id: u32,
    },
    UndoOutboxItem {
        account_id: u32,
        outbox_id: u32,
        token: u64,
    },
    DeliverDueOutboxTick,
    SetSeen {
        account_id: u32,
        folder_path: String,
        message_id: u32,
        uid: u32,
        seen: bool,
    },
    SetFlagged {
        account_id: u32,
        folder_path: String,
        message_id: u32,
        uid: u32,
        flagged: bool,
    },
    SetMessageTags {
        account_id: u32,
        message_id: u32,
        tags: Vec<String>,
    },
    SnoozeMessage {
        account_id: u32,
        message_id: u32,
        until_ts: i64,
    },
    CopyMessage {
        account_id: u32,
        message_id: u32,
        target_account_id: u32,
        target_folder_path: String,
    },
    ReorderAccounts {
        account_ids: Vec<u32>,
    },
    SaveUserContact(Box<crate::UserContact>),
    DeleteUserContact {
        contact_id: u32,
    },
    ImportUserContacts {
        contacts: Vec<crate::UserContact>,
    },
    ClearBodyCaches,
    PruneExpiredDownloads {
        keep_days: u32,
    },
    Fence(tokio::sync::oneshot::Sender<()>),
}

#[derive(Clone, Default)]
struct SharedTokenCache {
    cache: Arc<tokio::sync::Mutex<TokenCache>>,
    imap_cache: Arc<tokio::sync::Mutex<TokenCache>>,
    refresh_locks: Arc<std::sync::Mutex<HashMap<u32, Arc<tokio::sync::Mutex<()>>>>>,
    data_dir: Option<PathBuf>,
}

impl SharedTokenCache {
    fn for_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
            ..Self::default()
        }
    }

    async fn insert(&self, account: &AccountConfig, token: String, expires_at: Instant) {
        let mut guard = self.cache.lock().await;
        guard.insert(account.id, (token, expires_at, account.clone()));
    }

    async fn insert_imap(&self, account: &AccountConfig, token: String, expires_at: Instant) {
        let mut guard = self.imap_cache.lock().await;
        guard.insert(account.id, (token, expires_at, account.clone()));
    }

    async fn invalidate_graph_token(&self, account_id: u32) {
        let mut guard = self.cache.lock().await;
        guard.remove(&account_id);
    }

    async fn invalidate_imap_token(&self, account_id: u32) {
        let mut guard = self.imap_cache.lock().await;
        guard.remove(&account_id);
    }

    async fn remove(&self, account_id: u32) {
        {
            let mut guard = self.cache.lock().await;
            guard.remove(&account_id);
        }
        {
            let mut guard = self.imap_cache.lock().await;
            guard.remove(&account_id);
        }
        let mut locks = self.refresh_locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.remove(&account_id);
    }

    fn account_refresh_lock(&self, account_id: u32) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.refresh_locks.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(account_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn cached_valid_token_in(
        cache: &tokio::sync::Mutex<TokenCache>,
        account: &AccountConfig,
    ) -> Option<String> {
        let guard = cache.lock().await;
        guard
            .get(&account.id)
            .filter(|(_, exp, saved)| {
                Instant::now() < *exp
                    && config::same_credential_endpoint(saved, account)
                    && saved.oauth_client_id == account.oauth_client_id
            })
            .map(|(tok, _, _)| tok.clone())
    }

    #[cfg(test)]
    async fn cached_valid_token(&self, account: &AccountConfig) -> Option<String> {
        Self::cached_valid_token_in(&self.cache, account).await
    }

    async fn ensure_scoped_token(
        &self,
        account: &AccountConfig,
        imap_scope: bool,
    ) -> Result<String, String> {
        let target_cache = if imap_scope {
            &self.imap_cache
        } else {
            &self.cache
        };
        if let Some(tok) = Self::cached_valid_token_in(target_cache, account).await {
            return Ok(tok);
        }
        let refresh_lock = self.account_refresh_lock(account.id);
        let _refresh_guard = refresh_lock.lock().await;
        if let Some(tok) = Self::cached_valid_token_in(target_cache, account).await {
            return Ok(tok);
        }

        let refreshed =
            refresh_microsoft_oauth_token_with_sync(self.data_dir.as_deref(), account, imap_scope)
                .await?;
        let expires_at =
            Instant::now() + Duration::from_secs(refreshed.expires_in_secs.saturating_sub(120));
        if imap_scope {
            self.insert_imap(account, refreshed.access_token.clone(), expires_at)
                .await;
        } else {
            self.insert(account, refreshed.access_token.clone(), expires_at)
                .await;
        }
        Ok(refreshed.access_token)
    }

    async fn ensure_graph_token(&self, account: &AccountConfig) -> Result<String, String> {
        self.ensure_scoped_token(account, false).await
    }

    async fn ensure_imap_token(&self, account: &AccountConfig) -> Result<String, String> {
        self.ensure_scoped_token(account, true).await
    }
}

async fn run_single_microsoft_refresh(
    client_id: &str,
    refresh_token: &str,
    imap_scope: bool,
) -> Result<oauth::RefreshedTokens, String> {
    let cid = client_id.to_string();
    let rt = refresh_token.to_string();
    tokio::task::spawn_blocking(move || {
        if imap_scope {
            oauth::refresh_microsoft_imap_token(&cid, &rt)
        } else {
            oauth::refresh_microsoft_token(&cid, &rt)
        }
    })
    .await
    .map_err(|e| format!("刷新令牌任务异常: {e}"))?
}

async fn refresh_microsoft_oauth_token_with_sync(
    data_dir: Option<&Path>,
    account: &AccountConfig,
    imap_scope: bool,
) -> Result<oauth::RefreshedTokens, String> {
    let dir_owned = data_dir.map(Path::to_path_buf);
    let acc_owned = account.clone();
    let primary_rt = tokio::task::spawn_blocking(move || {
        if let Some(ref dir) = dir_owned {
            config::validate_shared_credential_endpoint(dir, &acc_owned)?;
            secrets::load_bound_oauth_token_in(dir, &acc_owned)
        } else {
            secrets::load_bound_oauth_token(&acc_owned)
        }
    })
    .await
    .map_err(|e| format!("读取 OAuth 凭据任务异常: {e}"))??;
    let refreshed =
        run_single_microsoft_refresh(&account.oauth_client_id, &primary_rt, imap_scope).await?;
    if let Some(rt) = refreshed
        .refresh_token
        .as_deref()
        .filter(|rt| !rt.trim().is_empty())
    {
        let dir_owned = data_dir.map(Path::to_path_buf);
        let acc_owned = account.clone();
        let rt_owned = rt.to_string();
        tokio::task::spawn_blocking(move || {
            secrets::rotate_bound_oauth_token_in(
                dir_owned.as_deref(),
                &acc_owned,
                &primary_rt,
                &rt_owned,
            )
        })
        .await
        .map_err(|e| format!("轮换 OAuth 凭据任务异常: {e}"))??;
    }

    Ok(refreshed)
}

async fn load_accounts_async(data_dir: &Path) -> Result<Vec<AccountConfig>, String> {
    let dir = data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || config::load_accounts_in(&dir))
        .await
        .map_err(|e| format!("读取账号配置任务异常: {e}"))?
}

async fn load_account_config_async(
    data_dir: &Path,
    account_id: u32,
) -> Result<AccountConfig, String> {
    let dir = data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || load_account_config(&dir, account_id))
        .await
        .map_err(|e| format!("读取账号配置任务异常: {e}"))?
}

async fn load_preferences_async(data_dir: &Path) -> Result<AppPreferences, String> {
    let dir = data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || config::load_preferences_in(&dir))
        .await
        .map_err(|e| format!("读取偏好配置任务异常: {e}"))?
}

async fn load_account_secrets_async(
    data_dir: &Path,
    account: &AccountConfig,
) -> Result<AccountSecrets, String> {
    let dir = data_dir.to_path_buf();
    let acc = account.clone();
    tokio::task::spawn_blocking(move || secrets::load_account_secrets_for_config_in(&dir, &acc))
        .await
        .map_err(|e| format!("读取账号凭据任务异常: {e}"))?
}

async fn pref_page_size_async(data_dir: &Path) -> usize {
    load_preferences_async(data_dir)
        .await
        .map(|p| p.page_size)
        .unwrap_or(100)
}

async fn pref_thread_newest_first_async(data_dir: &Path) -> bool {
    load_preferences_async(data_dir)
        .await
        .map(|p| p.thread_newest_first)
        .unwrap_or(true)
}

async fn unified_account_ids_async(data_dir: &Path) -> Vec<u32> {
    load_accounts_async(data_dir)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(is_unified_scope_account)
        .map(|acc| acc.id)
        .collect()
}

async fn contact_scope_prefs_async(data_dir: &Path) -> (bool, Vec<u32>) {
    load_preferences_async(data_dir)
        .await
        .map(|prefs| {
            let enabled_remote = prefs
                .contact_sources
                .iter()
                .filter(|s| s.enabled)
                .map(|s| s.id)
                .collect();
            (prefs.contacts_auto_collect_senders, enabled_remote)
        })
        .unwrap_or((true, Vec::new()))
}

async fn enabled_carddav_source_ids_async(data_dir: &Path) -> Vec<u32> {
    contact_scope_prefs_async(data_dir).await.1
}

fn find_enabled_contact_source(
    sources: &[config::ContactSourceEntry],
    source_id: u32,
) -> Result<config::ContactSourceEntry, String> {
    let Some(source) = sources.iter().find(|s| s.id == source_id) else {
        return Err(format!("未找到 CardDAV 通讯录源（ID: {source_id}）"));
    };
    if !source.enabled {
        let label = if source.name.trim().is_empty() {
            source.server_url.as_str()
        } else {
            source.name.as_str()
        };
        return Err(format!(
            "CardDAV 通讯录源「{label}」已禁用，请先在设置中启用"
        ));
    }
    Ok(source.clone())
}

async fn handle_save_remote_contact(
    ctx: &WorkerContext,
    source_id: u32,
    existing_href: Option<String>,
    existing_etag: Option<String>,
    contact: crate::UserContact,
) {
    let prefs = match load_preferences_async(&ctx.data_dir).await {
        Ok(p) => p,
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::RemoteContactWriteFailed {
                source_id,
                message: format!("读取通讯录源配置失败：{e}"),
            });
            return;
        }
    };
    let source = match find_enabled_contact_source(&prefs.contact_sources, source_id) {
        Ok(s) => s,
        Err(message) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::RemoteContactWriteFailed { source_id, message });
            return;
        }
    };
    let auto_collect = prefs.contacts_auto_collect_senders;
    let enabled_remote: Vec<u32> = prefs
        .contact_sources
        .iter()
        .filter(|s| s.enabled)
        .map(|s| s.id)
        .collect();

    let result = tokio::task::spawn_blocking(move || {
        crate::carddav::put_contact_in_source(
            &source,
            existing_href.as_deref(),
            existing_etag.as_deref(),
            &contact,
        )
    })
    .await
    .unwrap_or_else(|e| Err(format!("远端联系人同步任务异常：{e}")));

    let row = match result {
        Ok(row) => row,
        Err(message) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::RemoteContactWriteFailed { source_id, message });
            return;
        }
    };

    let saved_email = row.email.clone();
    let saved_name = row.display_name.clone();
    match ctx
        .main_cache
        .run(move |cache| {
            cache.upsert_remote_contact(source_id, &row)?;
            Ok(cache
                .list_known_contacts_scoped("", 0, 500, auto_collect, &enabled_remote)
                .unwrap_or_default())
        })
        .await
    {
        Ok(items) => {
            let _ = ctx.evt_tx.send(WorkerEvent::KnownContactsLoaded {
                request_id: 0,
                items,
            });
            let _ = ctx.evt_tx.send(WorkerEvent::RemoteContactSaved {
                source_id,
                email: saved_email,
                display_name: saved_name,
            });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::RemoteContactWriteFailed {
                source_id,
                message: format!("服务器已保存，但更新本地缓存失败：{e}"),
            });
        }
    }
}

async fn handle_delete_remote_contact(
    ctx: &WorkerContext,
    source_id: u32,
    href: String,
    etag: Option<String>,
) {
    if href.trim().is_empty() {
        let _ = ctx.evt_tx.send(WorkerEvent::RemoteContactWriteFailed {
            source_id,
            message: "缺少要删除的远端联系人地址".to_string(),
        });
        return;
    }
    let prefs = match load_preferences_async(&ctx.data_dir).await {
        Ok(p) => p,
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::RemoteContactWriteFailed {
                source_id,
                message: format!("读取通讯录源配置失败：{e}"),
            });
            return;
        }
    };
    let source = match find_enabled_contact_source(&prefs.contact_sources, source_id) {
        Ok(s) => s,
        Err(message) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::RemoteContactWriteFailed { source_id, message });
            return;
        }
    };
    let auto_collect = prefs.contacts_auto_collect_senders;
    let enabled_remote: Vec<u32> = prefs
        .contact_sources
        .iter()
        .filter(|s| s.enabled)
        .map(|s| s.id)
        .collect();

    let href_for_req = href.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::carddav::delete_contact_in_source(&source, &href_for_req, etag.as_deref())
    })
    .await
    .unwrap_or_else(|e| Err(format!("远端联系人删除任务异常：{e}")));

    if let Err(message) = result {
        let _ = ctx
            .evt_tx
            .send(WorkerEvent::RemoteContactWriteFailed { source_id, message });
        return;
    }

    let href_for_cache = href.clone();
    match ctx
        .main_cache
        .run(move |cache| {
            cache.delete_remote_contact(source_id, &href_for_cache)?;
            Ok(cache
                .list_known_contacts_scoped("", 0, 500, auto_collect, &enabled_remote)
                .unwrap_or_default())
        })
        .await
    {
        Ok(items) => {
            let _ = ctx.evt_tx.send(WorkerEvent::KnownContactsLoaded {
                request_id: 0,
                items,
            });
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::RemoteContactDeleted { source_id, href });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::RemoteContactWriteFailed {
                source_id,
                message: format!("服务器已删除，但更新本地缓存失败：{e}"),
            });
        }
    }
}

fn open_existing_or_create_cache(data_dir: &Path) -> Result<CacheStore, String> {
    if config::global_db_in(data_dir).exists() {
        if let Ok(c) = CacheStore::open_for_data_dir_existing(data_dir) {
            return Ok(c);
        }
    }
    CacheStore::open_for_data_dir(data_dir)
}

fn cached_uid_validity_for_folder_id(cache: &CacheStore, folder_id: u32) -> Option<u32> {
    cache
        .folder_meta(folder_id)
        .ok()
        .flatten()
        .map(|(_, validity)| validity)
        .filter(|&v| v != 0)
}

fn cached_folder_uid_validity(
    cache: &CacheStore,
    account_id: u32,
    folder_path: &str,
) -> Option<u32> {
    let folder_id = cache
        .list_folders(account_id)
        .ok()?
        .into_iter()
        .find(|f| f.path == folder_path)?
        .id;
    cached_uid_validity_for_folder_id(cache, folder_id)
}

fn is_sqlite_fatal_or_lock_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("database is locked")
        || lower.contains("database table is locked")
        || lower.contains("busy")
        || lower.contains("disk i/o")
        || lower.contains("i/o error")
        || lower.contains("malformed")
        || lower.contains("corrupt")
        || lower.contains("not a database")
        || lower.contains("unable to open database")
        || lower.contains("readonly database")
        || lower.contains("disk is full")
        || lower.contains("no such table")
}

fn with_shared_cache_locked<T>(
    guard: &mut Option<CacheStore>,
    data_dir: &Path,
    f: impl FnOnce(&mut CacheStore) -> Result<T, String>,
) -> Result<T, String> {
    if guard.is_none() {
        *guard = Some(open_existing_or_create_cache(data_dir)?);
    }
    let cache = guard
        .as_mut()
        .ok_or_else(|| "异步缓存初始化失败".to_string())?;
    let res = f(cache);
    if let Err(ref err) = res {
        if is_sqlite_fatal_or_lock_error(err) {
            *guard = None;
        }
    }
    res
}

#[cfg(test)]
fn with_shared_cache<T>(
    shared: &SharedAsyncCache,
    data_dir: &Path,
    f: impl FnOnce(&mut CacheStore) -> Result<T, String>,
) -> Result<T, String> {
    let mut guard = shared.lock().map_err(|_| "异步缓存锁已损坏".to_string())?;
    with_shared_cache_locked(&mut guard, data_dir, f)
}

fn critical_event_label(evt: &WorkerEvent) -> Option<&'static str> {
    match evt {
        WorkerEvent::QuitPrepared { .. } => Some("QuitPrepared"),
        WorkerEvent::MailDataDirChanged { .. } => Some("MailDataDirChanged"),
        WorkerEvent::AccountDeleted { .. } => Some("AccountDeleted"),
        WorkerEvent::BackfillHistoryBatchDone { .. } => Some("BackfillHistoryBatchDone"),
        WorkerEvent::OutboxEnqueued { .. } => Some("OutboxEnqueued"),
        WorkerEvent::OutboxEnqueueFailed { .. } => Some("OutboxEnqueueFailed"),
        WorkerEvent::OutboxUndoResult { .. } => Some("OutboxUndoResult"),
        WorkerEvent::AccountSyncFinished { .. } => Some("AccountSyncFinished"),
        WorkerEvent::AccountSaved { .. } => Some("AccountSaved"),
        WorkerEvent::OAuthReauthorized { .. } => Some("OAuthReauthorized"),
        WorkerEvent::OAuthRebindRejected { .. } => Some("OAuthRebindRejected"),
        WorkerEvent::RemoteContactSaved { .. } => Some("RemoteContactSaved"),
        WorkerEvent::RemoteContactDeleted { .. } => Some("RemoteContactDeleted"),
        WorkerEvent::RemoteContactWriteFailed { .. } => Some("RemoteContactWriteFailed"),
        _ => None,
    }
}

#[derive(Clone)]
pub(crate) struct EventSender {
    tx: tokio::sync::mpsc::Sender<WorkerEvent>,
    on_event: Option<Arc<dyn Fn() + Send + Sync>>,
    cancel_filter: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl EventSender {
    fn new(
        tx: tokio::sync::mpsc::Sender<WorkerEvent>,
        on_event: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self {
            tx,
            on_event,
            cancel_filter: None,
        }
    }

    fn noop() -> Self {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        Self {
            tx,
            on_event: None,
            cancel_filter: None,
        }
    }

    fn with_cancel_filter(mut self, cancel: Arc<std::sync::atomic::AtomicBool>) -> Self {
        self.cancel_filter = Some(cancel);
        self
    }

    fn notify_ui(&self) {
        if let Some(ref cb) = self.on_event {
            cb();
        }
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn send(
        &self,
        evt: WorkerEvent,
    ) -> Result<(), tokio::sync::mpsc::error::TrySendError<WorkerEvent>> {
        if self
            .cancel_filter
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
            && matches!(
                evt,
                WorkerEvent::AccountVerified { ok: false, .. }
                    | WorkerEvent::Error { .. }
                    | WorkerEvent::Status { .. }
            )
        {
            return Ok(());
        }
        match self.tx.try_send(evt) {
            Ok(()) => {
                self.notify_ui();
                Ok(())
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(e)) => {
                Err(tokio::sync::mpsc::error::TrySendError::Closed(e))
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(mut pending)) => {
                let Some(label) = critical_event_label(&pending) else {
                    return Err(tokio::sync::mpsc::error::TrySendError::Full(pending));
                };
                self.notify_ui();
                let is_quit = matches!(pending, WorkerEvent::QuitPrepared { .. });
                let max_attempts = if is_quit { 40 } else { 16 };
                for attempt in 0..max_attempts {
                    if attempt < 4 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    match self.tx.try_send(pending) {
                        Ok(()) => {
                            self.notify_ui();
                            return Ok(());
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(e)) => {
                            return Err(tokio::sync::mpsc::error::TrySendError::Closed(e));
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Full(e)) => {
                            pending = e;
                            if attempt % 4 == 3 {
                                self.notify_ui();
                            }
                        }
                    }
                }
                if !is_quit {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        eprintln!("[worker] 事件通道满，关键控制面事件转为异步保底投递: {label}");
                        let tx = self.tx.clone();
                        let on_event = self.on_event.clone();
                        handle.spawn(async move {
                            if tx.send(pending).await.is_ok() {
                                if let Some(cb) = on_event {
                                    cb();
                                }
                            }
                        });
                        return Ok(());
                    }
                }
                eprintln!("[worker] 事件通道满载超时，关键控制面事件投递失败: {label}");
                Err(tokio::sync::mpsc::error::TrySendError::Full(pending))
            }
        }
    }
}

struct InFlightBodyGuard {
    message_id: u32,
    set: Arc<std::sync::Mutex<HashSet<u32>>>,
}

impl Drop for InFlightBodyGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.message_id);
        }
    }
}

/// Handle owned by the UI to dispatch [`MailRequest`]s and poll [`WorkerEvent`]s.
pub struct MailWorkerHandle {
    /// External request sender owned exclusively by `MailWorkerHandle` (never cloned
    /// inside the worker runtime) so dropping the handle disconnects `req_rx`.
    req_tx: std::sync::Mutex<Option<tokio::sync::mpsc::Sender<MailRequest>>>,
    evt_rx: std::sync::Mutex<tokio::sync::mpsc::Receiver<WorkerEvent>>,
    shutdown_tx: std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    worker_thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    /// 数据目录：退出时主线程直接打开缓存库落盘，不排队等待单线程 worker。
    data_dir: PathBuf,
    /// UI 线程只读 SQLite 连接：已缓存正文直接毫秒级读取，不进 worker 队列。
    read_cache: std::sync::Mutex<Option<CacheStore>>,
    active_oauth_cancel: Arc<std::sync::Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
    pending_oauth_cancels:
        Arc<std::sync::Mutex<std::collections::VecDeque<Arc<std::sync::atomic::AtomicBool>>>>,
}

impl MailWorkerHandle {
    /// Spawn the background Tokio runtime and worker loop using `data_dir`.
    pub fn spawn(data_dir: PathBuf) -> Result<Self, String> {
        Self::spawn_with_notifier(data_dir, None)
    }

    /// Spawn the background worker with an optional callback invoked whenever a new
    /// [`WorkerEvent`] is queued for the UI.
    pub fn spawn_with_notifier(
        data_dir: PathBuf,
        on_event: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        let (req_tx, req_rx) = tokio::sync::mpsc::channel::<MailRequest>(EXTERNAL_REQ_CHANNEL_CAP);
        let (raw_evt_tx, evt_rx) =
            tokio::sync::mpsc::channel::<WorkerEvent>(WORKER_EVENT_CHANNEL_CAP);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let evt_tx = EventSender::new(raw_evt_tx, on_event);
        let worker_data_dir = data_dir.clone();
        let active_oauth_cancel = Arc::new(std::sync::Mutex::new(None));
        let pending_oauth_cancels =
            Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let worker_oauth_cancels = Arc::clone(&pending_oauth_cancels);

        let join_handle = std::thread::Builder::new()
            .name("kitemail-mail-worker".to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .worker_threads(2)
                    .build()
                    .expect("failed to start Tokio runtime");

                rt.block_on(worker_loop(
                    worker_data_dir,
                    req_rx,
                    shutdown_rx,
                    evt_tx,
                    worker_oauth_cancels,
                ));
                rt.shutdown_timeout(Duration::from_millis(250));
            })
            .map_err(|e| format!("启动邮件后台线程失败: {e}"))?;

        Ok(Self {
            req_tx: std::sync::Mutex::new(Some(req_tx)),
            evt_rx: std::sync::Mutex::new(evt_rx),
            shutdown_tx: std::sync::Mutex::new(Some(shutdown_tx)),
            worker_thread: std::sync::Mutex::new(Some(join_handle)),
            data_dir,
            read_cache: std::sync::Mutex::new(None),
            active_oauth_cancel,
            pending_oauth_cancels,
        })
    }

    /// Release the UI thread's read-only SQLite connections (e.g. before switching mail directory).
    pub fn reset_read_cache(&self) {
        if let Ok(mut guard) = self.read_cache.lock() {
            *guard = None;
        }
    }

    /// Read already-cached message details directly on the UI thread via a read-only
    /// SQLite connection, bypassing the worker channel completely.
    pub fn try_load_cached_message(
        &self,
        message_id: u32,
        newest_first: bool,
    ) -> Result<Option<(MessageDetail, bool)>, String> {
        let Ok(mut guard) = self.read_cache.lock() else {
            return Ok(None);
        };
        if guard.is_none() {
            if !config::global_db_in(&self.data_dir).exists() {
                return Ok(None);
            }
            match CacheStore::open_for_data_dir_read_only(&self.data_dir) {
                Ok(store) => *guard = Some(store),
                Err(_) => return Ok(None),
            }
        }
        let Some(store) = guard.as_ref() else {
            return Ok(None);
        };
        match store.get_message_detail_ordered(message_id, newest_first) {
            Ok(Some((detail, _uid, body_loaded))) => Ok(Some((detail, body_loaded))),
            Ok(None) => Ok(None),
            Err(_) => {
                *guard = None;
                Ok(None)
            }
        }
    }

    /// 同步准备退出：保留所有已排队邮件的 `send_at`（缓冲件与定时件均不提前清空到期时间），
    /// 仅刷盘检查点后立即返回，避免阻塞主线程关窗。
    pub fn prepare_quit_now(&self) -> Result<(), String> {
        let mut cache = open_existing_or_create_cache(&self.data_dir)?;
        cache.checkpoint_and_close_all();
        Ok(())
    }

    fn register_oauth_request_cancel(&self) -> Arc<std::sync::atomic::AtomicBool> {
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if let Ok(mut pending) = self.pending_oauth_cancels.lock() {
            pending.push_back(Arc::clone(&cancel));
        }
        if let Ok(mut active) = self.active_oauth_cancel.lock() {
            if let Some(prev) = active.replace(Arc::clone(&cancel)) {
                prev.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        cancel
    }

    fn rollback_oauth_request_cancel(&self, cancel: &Arc<std::sync::atomic::AtomicBool>) {
        if let Ok(mut pending) = self.pending_oauth_cancels.lock() {
            if let Some(pos) = pending.iter().rposition(|item| Arc::ptr_eq(item, cancel)) {
                pending.remove(pos);
            }
        }
        if let Ok(mut active) = self.active_oauth_cancel.lock() {
            if active.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, cancel)) {
                *active = None;
            }
        }
    }

    /// Cancel an in-flight or queued Microsoft OAuth2 browser login.
    pub fn cancel_microsoft_oauth(&self) -> bool {
        let mut cancelled = false;
        if let Ok(pending) = self.pending_oauth_cancels.lock() {
            for flag in pending.iter() {
                if !flag.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    cancelled = true;
                }
            }
        }
        if let Ok(mut active) = self.active_oauth_cancel.lock() {
            if let Some(flag) = active.take() {
                if !flag.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    cancelled = true;
                }
            }
        }
        cancelled
    }

    /// Send a request to the background mail worker.
    pub fn send(&self, req: MailRequest) {
        let sender = self
            .req_tx
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().cloned());
        if let Some(tx) = sender {
            let oauth_cancel = matches!(req, MailRequest::StartMicrosoftOAuth { .. })
                .then(|| self.register_oauth_request_cancel());
            if tx.try_send(req).is_err() {
                if let Some(ref cancel) = oauth_cancel {
                    self.rollback_oauth_request_cancel(cancel);
                }
            }
        }
    }

    pub fn send_checked(&self, req: MailRequest) -> Result<(), String> {
        let sender = self
            .req_tx
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().cloned())
            .ok_or_else(|| "邮件后台线程已停止".to_string())?;
        let oauth_cancel = matches!(req, MailRequest::StartMicrosoftOAuth { .. })
            .then(|| self.register_oauth_request_cancel());
        sender.try_send(req).map_err(|err| {
            if let Some(ref cancel) = oauth_cancel {
                self.rollback_oauth_request_cancel(cancel);
            }
            match err {
                tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                    "邮件后台线程已停止".to_string()
                }
                tokio::sync::mpsc::error::TrySendError::Full(_) => {
                    "邮件后台请求队列已满，请稍后重试".to_string()
                }
            }
        })
    }

    /// Non-blocking drain of all pending [`WorkerEvent`]s.
    pub fn drain_events(&self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        if let Ok(mut rx) = self.evt_rx.lock() {
            while let Ok(evt) = rx.try_recv() {
                out.push(evt);
            }
        }
        out
    }
}

impl Drop for MailWorkerHandle {
    fn drop(&mut self) {
        let _ = self.cancel_microsoft_oauth();
        if let Ok(mut guard) = self.req_tx.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.shutdown_tx.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(true);
            }
        }
        self.reset_read_cache();
        if let Ok(mut guard) = self.worker_thread.lock() {
            if let Some(jh) = guard.take() {
                let _ = jh.join();
            }
        }
    }
}

pub(super) type OutboxPgpOverrides =
    Arc<std::sync::Mutex<HashMap<u32, crate::pgp::OutboundPgpOverride>>>;
pub(super) type OutboxPgpPassphrases =
    Arc<std::sync::Mutex<HashMap<u32, crate::pgp::TransientPassphrase>>>;

#[derive(Clone)]
struct WorkerContext {
    data_dir: PathBuf,
    main_cache: CacheHandle,
    tokens: SharedTokenCache,
    imap_sessions: ShortLivedImapPool,
    in_flight_bodies: Arc<std::sync::Mutex<HashSet<u32>>>,
    retried_cid_bodies: Arc<std::sync::Mutex<HashSet<u32>>>,
    outbox_pgp_overrides: OutboxPgpOverrides,
    outbox_pgp_passphrases: OutboxPgpPassphrases,
    account_slots: SlotLocks,
    outbox_slots: SlotLocks,
    tasks: TaskRegistry,
    background: BackgroundTasks,
    internal_tx: tokio::sync::mpsc::Sender<InternalCmd>,
    local_write_tx: tokio::sync::mpsc::UnboundedSender<LocalWriteCmd>,
    evt_tx: EventSender,
}

async fn worker_loop(
    data_dir: PathBuf,
    mut req_rx: tokio::sync::mpsc::Receiver<MailRequest>,
    mut external_shutdown_rx: tokio::sync::watch::Receiver<bool>,
    evt_tx: EventSender,
    pending_oauth_cancels: Arc<
        std::sync::Mutex<std::collections::VecDeque<Arc<std::sync::atomic::AtomicBool>>>,
    >,
) {
    let init_dir = data_dir.clone();
    let init_res = tokio::task::spawn_blocking(move || {
        let cache = CacheStore::open_for_data_dir(&init_dir)?;
        cache.recover_interrupted_outbox()?;
        let _ = prune_forward_copies(&init_dir, &cache);
        config::register_known_data_dir(&init_dir);
        let prefs = config::load_preferences_in(&init_dir).ok();
        let accounts = config::load_accounts_in(&init_dir).unwrap_or_default();
        Ok::<_, String>((cache, prefs, accounts))
    })
    .await;

    let (initial_cache, initial_prefs, initial_accounts) = match init_res {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(e)) => {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: e,
            });
            return;
        }
        Err(e) => {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: format!("初始化邮件缓存任务异常: {e}"),
            });
            return;
        }
    };

    let main_cache = CacheHandle::new(data_dir.clone(), Some(initial_cache));
    let tokens = SharedTokenCache::for_data_dir(data_dir.clone());
    let in_flight_bodies: Arc<std::sync::Mutex<HashSet<u32>>> =
        Arc::new(std::sync::Mutex::new(HashSet::new()));
    let retried_cid_bodies: Arc<std::sync::Mutex<HashSet<u32>>> =
        Arc::new(std::sync::Mutex::new(HashSet::new()));
    let outbox_pgp_overrides: OutboxPgpOverrides = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let outbox_pgp_passphrases: OutboxPgpPassphrases =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let mut watchers: IdleWatchers = HashMap::new();
    let tasks = TaskRegistry::default();
    let account_slots = SlotLocks::default();
    let outbox_slots = SlotLocks::default();
    let (internal_tx, mut internal_rx) =
        tokio::sync::mpsc::channel::<InternalCmd>(INTERNAL_CMD_CHANNEL_CAP);
    let (local_write_tx, local_write_rx) = tokio::sync::mpsc::unbounded_channel::<LocalWriteCmd>();
    let (internal_shutdown_tx, internal_shutdown_rx) = tokio::sync::watch::channel(false);

    let background = BackgroundTasks::new(
        data_dir.clone(),
        tokens.clone(),
        tasks.clone(),
        internal_shutdown_rx.clone(),
        evt_tx.clone(),
    );
    let imap_sessions = ShortLivedImapPool::new(
        SHORT_LIVED_IMAP_IDLE_TTL,
        tasks.clone(),
        internal_shutdown_rx.clone(),
    );

    if let Some(prefs) = initial_prefs {
        if prefs.keep_downloads_days > 0 {
            let keep_days = prefs.keep_downloads_days;
            let cache_for_prune = main_cache.clone();
            tasks.spawn(async move {
                let now_ts = chrono::Utc::now().timestamp();
                let _ = cache_for_prune
                    .run(move |c| c.prune_expired_downloads(keep_days, now_ts))
                    .await;
            });
        }
    }

    let ctx = WorkerContext {
        data_dir: data_dir.clone(),
        main_cache: main_cache.clone(),
        tokens: tokens.clone(),
        imap_sessions: imap_sessions.clone(),
        in_flight_bodies,
        retried_cid_bodies,
        outbox_pgp_overrides: outbox_pgp_overrides.clone(),
        outbox_pgp_passphrases: outbox_pgp_passphrases.clone(),
        account_slots: account_slots.clone(),
        outbox_slots: outbox_slots.clone(),
        tasks: tasks.clone(),
        background: background.clone(),
        internal_tx: internal_tx.clone(),
        local_write_tx: local_write_tx.clone(),
        evt_tx: evt_tx.clone(),
    };

    let local_write_handle = {
        let lw_ctx = ctx.clone();
        let lw_shutdown = internal_shutdown_rx.clone();
        tokio::spawn(async move {
            local_write_loop(lw_ctx, local_write_rx, lw_shutdown).await;
        })
    };

    if !initial_accounts.is_empty() {
        let accounts_for_reg = initial_accounts.clone();
        let _ = main_cache
            .run(move |cache| {
                let _ = cache.sync_account_registry(&accounts_for_reg);
                cache.set_own_emails(accounts_for_reg.iter().map(|a| a.email.clone()).collect());
                Ok(())
            })
            .await;
        for acc in &initial_accounts {
            refresh_account_watcher(
                &mut watchers,
                &data_dir,
                &tokens,
                acc,
                &internal_tx,
                &internal_shutdown_rx,
            )
            .await;
        }
        deliver_due_outbox(
            &data_dir,
            &main_cache,
            &tokens,
            &initial_accounts,
            &outbox_slots,
            &tasks,
            Some(&background),
            Some(&outbox_pgp_overrides),
            Some(&outbox_pgp_passphrases),
            &evt_tx,
        )
        .await;
    }

    let _ = main_cache
        .run({
            let evt_tx = evt_tx.clone();
            move |cache| {
                wake_due_snoozed_messages(cache, &evt_tx);
                Ok(())
            }
        })
        .await;
    let mut last_snooze_check = Instant::now();
    let oauth_slot = Arc::new(tokio::sync::Mutex::new(()));

    loop {
        if *external_shutdown_rx.borrow() {
            break;
        }
        let wait = main_cache
            .run(|cache| Ok(next_outbox_wait(cache)))
            .await
            .unwrap_or(OUTBOX_TICK_MAX);
        let timer = tokio::time::sleep(wait);
        tokio::pin!(timer);

        enum LoopWake {
            External(Option<Box<MailRequest>>),
            Internal(Option<InternalCmd>),
            Timer,
            Shutdown,
        }

        let wake = tokio::select! {
            biased;
            res = external_shutdown_rx.changed() => {
                if res.is_err() || *external_shutdown_rx.borrow() {
                    LoopWake::Shutdown
                } else {
                    continue;
                }
            }
            req = req_rx.recv() => LoopWake::External(req.map(Box::new)),
            cmd = internal_rx.recv() => LoopWake::Internal(cmd),
            _ = &mut timer => LoopWake::Timer,
        };

        match wake {
            LoopWake::Shutdown | LoopWake::External(None) => break,
            LoopWake::Timer => {
                let _ = local_write_tx.send(LocalWriteCmd::DeliverDueOutboxTick);
                if last_snooze_check.elapsed() >= OUTBOX_TICK_MAX {
                    let cache_for_snooze = main_cache.clone();
                    let evt_for_snooze = evt_tx.clone();
                    tasks.spawn(async move {
                        let _ = cache_for_snooze
                            .run(move |c| {
                                wake_due_snoozed_messages(c, &evt_for_snooze);
                                Ok(())
                            })
                            .await;
                    });
                    last_snooze_check = Instant::now();
                }
            }
            LoopWake::Internal(Some(cmd)) => match cmd {
                InternalCmd::TriggerAutoSync { account_id } => {
                    background.dispatch_if_background(&MailRequest::SyncAccount {
                        account_id,
                        user_initiated: false,
                    });
                }
                InternalCmd::TriggerSyncAll { user_initiated } => {
                    background
                        .dispatch_if_background(&MailRequest::SyncAllAccounts { user_initiated });
                }
                InternalCmd::RefreshWatcher(acc) => {
                    refresh_account_watcher(
                        &mut watchers,
                        &data_dir,
                        &tokens,
                        &acc,
                        &internal_tx,
                        &internal_shutdown_rx,
                    )
                    .await;
                }
                InternalCmd::StopWatcher { account_id } => {
                    stop_account_idle_watcher(&mut watchers, account_id);
                }
                InternalCmd::RefreshOutboxTimer => {}
            },
            LoopWake::Internal(None) => {}
            LoopWake::External(Some(req)) => {
                let req = *req;
                if matches!(req, MailRequest::PrepareQuit) {
                    if let Ok(pending) = pending_oauth_cancels.lock() {
                        for flag in pending.iter() {
                            flag.store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                    let (fence_tx, fence_rx) = tokio::sync::oneshot::channel();
                    if local_write_tx.send(LocalWriteCmd::Fence(fence_tx)).is_ok() {
                        let _ = tokio::time::timeout(Duration::from_secs(2), fence_rx).await;
                    }
                    let _ = internal_shutdown_tx.send(true);
                    for (_, handle) in watchers.drain() {
                        handle.abort();
                    }
                    tasks.abort_all();
                    imap_sessions.close_all().await;
                    background.checkpoint_and_close_cache(true, true).await;
                    main_cache.checkpoint_and_close(true, true).await;
                    let _ = evt_tx.send(WorkerEvent::QuitPrepared { result: Ok(()) });
                    break;
                }
                if let MailRequest::ChangeMailDataDir {
                    target_dir,
                    mode,
                    import_accounts,
                } = req
                {
                    handle_change_mail_data_dir(
                        &ctx,
                        &mut watchers,
                        &internal_shutdown_rx,
                        target_dir,
                        mode,
                        import_accounts,
                    )
                    .await;
                    continue;
                }
                if let MailRequest::SetMeteredNetwork {
                    pref_enabled,
                    metered,
                } = req
                {
                    background.set_metered_state(pref_enabled, metered);
                    continue;
                }
                if let MailRequest::StartMicrosoftOAuth {
                    custom_client_id,
                    login_hint_email,
                    editing_account_id,
                } = req
                {
                    let cancel = pending_oauth_cancels
                        .lock()
                        .ok()
                        .and_then(|mut q| q.pop_front())
                        .unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
                    if !cancel.load(std::sync::atomic::Ordering::Acquire) {
                        let oauth_ctx = ctx.clone();
                        let oauth_slot = Arc::clone(&oauth_slot);
                        ctx.tasks.clone().spawn(async move {
                            let _guard = oauth_slot.lock().await;
                            if cancel.load(std::sync::atomic::Ordering::Acquire) {
                                return;
                            }
                            oauth::register_microsoft_oauth_cancel(Arc::clone(&cancel));
                            let mut filtered_ctx = oauth_ctx;
                            filtered_ctx.evt_tx =
                                filtered_ctx.evt_tx.with_cancel_filter(Arc::clone(&cancel));
                            handle_start_microsoft_oauth(
                                &filtered_ctx,
                                custom_client_id,
                                login_hint_email,
                                editing_account_id,
                            )
                            .await;
                            oauth::clear_microsoft_oauth_cancel(&cancel);
                        });
                    }
                    continue;
                }
                if background.dispatch_if_background(&req) {
                    continue;
                }
                dispatch_request(&ctx, req);
            }
        }
    }

    if let Ok(pending) = pending_oauth_cancels.lock() {
        for flag in pending.iter() {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    let _ = internal_shutdown_tx.send(true);
    for (_, handle) in watchers.drain() {
        handle.abort();
    }
    tasks.abort_all();
    local_write_handle.abort();
    imap_sessions.close_all().await;
    background.checkpoint_and_close_cache(true, true).await;
    main_cache.checkpoint_and_close(true, true).await;
}

/// 账号是否在统一视图范围内：已启用且加入统一收件箱。任务四起统一视图的
/// 列表、未读数、历史可用性与后台索引都以此为账号范围。
fn is_unified_scope_account(acc: &AccountConfig) -> bool {
    acc.enabled && acc.in_unified
}

fn dispatch_local_write(ctx: &WorkerContext, cmd: LocalWriteCmd) {
    let _ = ctx.local_write_tx.send(cmd);
}

fn spawn_in_account_slot<F, Fut>(ctx: &WorkerContext, account_id: u32, f: F)
where
    F: FnOnce(WorkerContext) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let ctx_cl = ctx.clone();
    let slot = ctx.account_slots.for_key(account_id);
    ctx.tasks.spawn(async move {
        let _guard = slot.lock().await;
        f(ctx_cl).await;
    });
}

fn dispatch_request(ctx: &WorkerContext, req: MailRequest) {
    match req {
        MailRequest::VerifyAccount {
            config,
            imap_password,
            smtp_password,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_verify_account(&ctx, config, imap_password, smtp_password).await;
            });
        }

        MailRequest::SaveAndSyncAccount {
            config,
            imap_password,
            smtp_password,
        } => {
            let account_id = config.id;
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                handle_save_and_sync_account(&ctx, config, imap_password, smtp_password).await;
            });
        }

        MailRequest::StartMicrosoftOAuth {
            custom_client_id,
            login_hint_email,
            editing_account_id,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_start_microsoft_oauth(
                    &ctx,
                    custom_client_id,
                    login_hint_email,
                    editing_account_id,
                )
                .await;
            });
        }

        MailRequest::DeleteAccount { account_id } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                handle_delete_account(&ctx, account_id).await;
            });
        }

        MailRequest::LoadAllCached => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_load_all_cached(&ctx).await;
            });
        }

        // 后台任务（历史索引 / 账号与文件夹同步）在 worker_loop 中改派到独立任务执行。
        MailRequest::BackfillHistoryBatch
        | MailRequest::SyncAllAccounts { .. }
        | MailRequest::SyncAccount { .. }
        | MailRequest::SyncFolder { .. }
        | MailRequest::SyncUnifiedView { .. }
        | MailRequest::SetMeteredNetwork { .. } => {}

        MailRequest::LoadUnifiedInbox {
            request_id,
            query,
            filter,
            quick_filters,
            sort,
            offset,
            limit,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                let effective = merge_filter_options(filter, quick_filters);
                let allowed = unified_account_ids_async(&ctx.data_dir).await;
                match ctx
                    .main_cache
                    .run(move |cache| {
                        cache.list_unified_inbox_for_accounts(
                            &allowed, &query, effective, sort, offset, limit,
                        )
                    })
                    .await
                {
                    Ok(page) => {
                        let _ = ctx
                            .evt_tx
                            .send(WorkerEvent::MessagesPageLoaded { request_id, page });
                    }
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: None,
                            message: e,
                        });
                    }
                }
            });
        }

        MailRequest::LoadMessagesPage {
            request_id,
            folder_id,
            query,
            filter,
            quick_filters,
            sort,
            offset,
            limit,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                let effective = merge_filter_options(filter, quick_filters);
                match ctx
                    .main_cache
                    .run(move |cache| {
                        cache.list_messages_page_with_options(
                            folder_id, &query, effective, sort, offset, limit,
                        )
                    })
                    .await
                {
                    Ok(page) => {
                        let _ = ctx
                            .evt_tx
                            .send(WorkerEvent::MessagesPageLoaded { request_id, page });
                    }
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: None,
                            message: e,
                        });
                    }
                }
            });
        }

        MailRequest::SearchAllFolders {
            request_id,
            query,
            account_id,
            quick_filters,
            sort,
            offset,
            limit,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                let enabled_account_ids: Vec<u32> = load_accounts_async(&ctx.data_dir)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|acc| acc.enabled)
                    .map(|acc| acc.id)
                    .collect();
                let scoped_account_ids = scope_search_account_ids(enabled_account_ids, account_id);
                match ctx
                    .main_cache
                    .run(move |cache| {
                        cache.search_all_folders(
                            &scoped_account_ids,
                            &query,
                            quick_filters,
                            sort,
                            offset,
                            limit,
                        )
                    })
                    .await
                {
                    Ok(page) => {
                        let _ = ctx
                            .evt_tx
                            .send(WorkerEvent::AllFoldersSearchLoaded { request_id, page });
                    }
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: None,
                            message: e,
                        });
                    }
                }
            });
        }

        MailRequest::SearchServer { query, account_id } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                search_server_inner(
                    &ctx.data_dir,
                    &ctx.main_cache,
                    &ctx.tokens,
                    &query,
                    account_id,
                    &ctx.evt_tx,
                )
                .await;
            });
        }

        MailRequest::LoadMessageBody {
            account_id,
            message_id,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_load_message_body(&ctx, account_id, message_id, false, None).await;
            });
        }

        MailRequest::ReloadMessageBody {
            account_id,
            message_id,
            pgp_passphrase,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_load_message_body(&ctx, account_id, message_id, true, pgp_passphrase).await;
            });
        }

        MailRequest::FetchRawMessage {
            account_id,
            message_id,
            uid,
            folder_path,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_fetch_raw_message(&ctx, account_id, message_id, uid, folder_path).await;
            });
        }

        MailRequest::AnswerReadReceipt {
            account_id,
            message_id,
            send,
            automatic,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                answer_read_receipt(
                    &ctx.data_dir,
                    &ctx.main_cache,
                    &ctx.tokens,
                    account_id,
                    message_id,
                    send,
                    automatic,
                    &ctx.evt_tx,
                )
                .await;
            });
        }

        MailRequest::SetSeen {
            account_id,
            folder_path,
            message_id,
            uid,
            seen,
        } => {
            dispatch_local_write(
                ctx,
                LocalWriteCmd::SetSeen {
                    account_id,
                    folder_path,
                    message_id,
                    uid,
                    seen,
                },
            );
        }

        MailRequest::SetFlagged {
            account_id,
            folder_path,
            message_id,
            uid,
            flagged,
        } => {
            dispatch_local_write(
                ctx,
                LocalWriteCmd::SetFlagged {
                    account_id,
                    folder_path,
                    message_id,
                    uid,
                    flagged,
                },
            );
        }

        MailRequest::MarkFolderAllRead {
            account_id,
            folder_id,
            folder_path,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                handle_mark_folder_all_read(&ctx, account_id, folder_id, folder_path).await;
            });
        }

        MailRequest::EmptyFolder {
            account_id,
            folder_id,
            folder_path,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                handle_empty_folder(&ctx, account_id, folder_id, folder_path).await;
            });
        }

        MailRequest::AutosaveLocalDraft { draft } => {
            dispatch_local_write(ctx, LocalWriteCmd::AutosaveLocalDraft(Box::new(draft)));
        }

        MailRequest::SaveUserContact { contact } => {
            dispatch_local_write(ctx, LocalWriteCmd::SaveUserContact(Box::new(contact)));
        }

        MailRequest::DeleteUserContact { contact_id } => {
            dispatch_local_write(ctx, LocalWriteCmd::DeleteUserContact { contact_id });
        }

        MailRequest::ImportUserContacts { contacts } => {
            dispatch_local_write(ctx, LocalWriteCmd::ImportUserContacts { contacts });
        }

        MailRequest::SaveRemoteContact {
            source_id,
            existing_href,
            existing_etag,
            contact,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_save_remote_contact(&ctx, source_id, existing_href, existing_etag, contact)
                    .await;
            });
        }

        MailRequest::DeleteRemoteContact {
            source_id,
            href,
            etag,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_delete_remote_contact(&ctx, source_id, href, etag).await;
            });
        }

        MailRequest::FetchAttachmentBytes { attachment_id } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_fetch_attachment_bytes(&ctx, attachment_id).await;
            });
        }

        MailRequest::UnsubscribeOneClick { url } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                let result = tokio::task::spawn_blocking(move || unsubscribe_one_click_post(&url))
                    .await
                    .unwrap_or_else(|e| Err(format!("退订任务异常: {e}")));
                match result {
                    Ok(()) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Status {
                            account_id: None,
                            text: "退订请求已发送成功".to_string(),
                        });
                    }
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: None,
                            message: format!("一键退订失败: {e}"),
                        });
                    }
                }
            });
        }

        MailRequest::ArchiveMessage {
            account_id,
            message_id,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                move_message_inner(
                    &ctx.data_dir,
                    &ctx.main_cache,
                    &ctx.tokens,
                    account_id,
                    message_id,
                    MoveTarget::Archive,
                    Some(&ctx.background),
                    Some(ImapSessionTarget::Pool(&ctx.imap_sessions)),
                    &ctx.evt_tx,
                )
                .await;
            });
        }

        MailRequest::DeleteMessage {
            account_id,
            message_id,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                move_message_inner(
                    &ctx.data_dir,
                    &ctx.main_cache,
                    &ctx.tokens,
                    account_id,
                    message_id,
                    MoveTarget::Trash,
                    Some(&ctx.background),
                    Some(ImapSessionTarget::Pool(&ctx.imap_sessions)),
                    &ctx.evt_tx,
                )
                .await;
            });
        }

        MailRequest::MoveMessage {
            account_id,
            message_id,
            target_folder_path,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                move_message_inner(
                    &ctx.data_dir,
                    &ctx.main_cache,
                    &ctx.tokens,
                    account_id,
                    message_id,
                    MoveTarget::Folder(target_folder_path),
                    Some(&ctx.background),
                    Some(ImapSessionTarget::Pool(&ctx.imap_sessions)),
                    &ctx.evt_tx,
                )
                .await;
            });
        }

        MailRequest::MarkSpam {
            account_id,
            message_id,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                move_message_inner(
                    &ctx.data_dir,
                    &ctx.main_cache,
                    &ctx.tokens,
                    account_id,
                    message_id,
                    MoveTarget::Spam,
                    Some(&ctx.background),
                    Some(ImapSessionTarget::Pool(&ctx.imap_sessions)),
                    &ctx.evt_tx,
                )
                .await;
            });
        }

        MailRequest::UndoMessageMove {
            account_id,
            message_id: _,
            rfc_message_id,
            current_folder_path,
            original_folder_path,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                handle_undo_message_move(
                    &ctx,
                    account_id,
                    rfc_message_id,
                    current_folder_path,
                    original_folder_path,
                )
                .await;
            });
        }

        MailRequest::ExportForwardAttachments { message_id } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_export_forward_attachments(&ctx, message_id).await;
            });
        }

        MailRequest::SaveAttachment {
            attachment_id,
            dest_path,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_save_attachment(&ctx, attachment_id, dest_path).await;
            });
        }

        MailRequest::SaveAllAttachments {
            attachment_ids,
            dest_dir,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_save_all_attachments(&ctx, attachment_ids, dest_dir).await;
            });
        }

        MailRequest::StripAttachment {
            account_id,
            message_id,
            attachment_id,
            attachment_name,
            size_bytes,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                handle_strip_attachment(
                    &ctx,
                    account_id,
                    message_id,
                    attachment_id,
                    attachment_name,
                    size_bytes,
                )
                .await;
            });
        }

        MailRequest::SaveLocalDraft { draft } => {
            dispatch_local_write(ctx, LocalWriteCmd::SaveLocalDraft(Box::new(draft)));
        }

        MailRequest::DeleteLocalDraft { draft_id } => {
            dispatch_local_write(ctx, LocalWriteCmd::DeleteLocalDraft { draft_id });
        }

        MailRequest::SaveTemplate { template } => {
            dispatch_local_write(ctx, LocalWriteCmd::SaveTemplate(Box::new(template)));
        }

        MailRequest::DeleteTemplate { template_id } => {
            dispatch_local_write(ctx, LocalWriteCmd::DeleteTemplate { template_id });
        }

        MailRequest::LoadTemplates => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                if let Ok(templates) = ctx.main_cache.run(|cache| cache.list_templates()).await {
                    let _ = ctx.evt_tx.send(WorkerEvent::TemplatesUpdated { templates });
                }
            });
        }

        MailRequest::SendDraft {
            account_id,
            draft,
            local_draft_id,
            undo_token,
            timing,
            pgp_override,
            pgp_passphrase,
        } => {
            dispatch_local_write(
                ctx,
                LocalWriteCmd::SendDraft {
                    account_id,
                    draft: Box::new(draft),
                    local_draft_id,
                    undo_token,
                    timing,
                    pgp_override,
                    pgp_passphrase,
                },
            );
        }

        MailRequest::RetryOutboxItem {
            account_id,
            outbox_id,
            pgp_passphrase,
        } => {
            if let Some(pw) = pgp_passphrase {
                if let Ok(mut guard) = ctx.outbox_pgp_passphrases.lock() {
                    guard.insert(outbox_id, pw);
                }
            }
            let ctx = ctx.clone();
            let slot = ctx.outbox_slots.for_key(account_id);
            ctx.tasks.spawn(async move {
                let _guard = slot.lock().await;
                retry_outbox_item(
                    &ctx.data_dir,
                    &ctx.main_cache,
                    &ctx.tokens,
                    account_id,
                    outbox_id,
                    Some(&ctx.background),
                    Some(&ctx.outbox_pgp_overrides),
                    Some(&ctx.outbox_pgp_passphrases),
                    &ctx.evt_tx,
                )
                .await;
            });
        }

        MailRequest::DeleteOutboxItem {
            account_id,
            outbox_id,
        } => {
            dispatch_local_write(
                ctx,
                LocalWriteCmd::DeleteOutboxItem {
                    account_id,
                    outbox_id,
                },
            );
        }

        MailRequest::PrepareQuit => unreachable!("退出准备由 worker_loop 处理"),

        MailRequest::UndoOutboxItem {
            account_id,
            outbox_id,
            token,
        } => {
            dispatch_local_write(
                ctx,
                LocalWriteCmd::UndoOutboxItem {
                    account_id,
                    outbox_id,
                    token,
                },
            );
        }

        MailRequest::LoadUnifiedView {
            request_id,
            view,
            query,
            filter,
            quick_filters,
            sort,
            offset,
            limit,
            retained_ids,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                let effective = merge_filter_options(filter, quick_filters);
                let allowed = unified_account_ids_async(&ctx.data_dir).await;
                let result = ctx
                    .main_cache
                    .run(move |cache| match view {
                        UnifiedView::Unread => cache
                            .list_unread_messages_with_retained_for_accounts(
                                &allowed,
                                &query,
                                effective,
                                sort,
                                offset,
                                limit,
                                &retained_ids,
                            ),
                        UnifiedView::Starred => cache.list_starred_messages_for_accounts(
                            &allowed, &query, effective, sort, offset, limit,
                        ),
                        UnifiedView::Sent => cache.list_sent_messages_for_accounts(
                            &allowed, &query, effective, sort, offset, limit,
                        ),
                        UnifiedView::Archive => cache.list_archived_messages_for_accounts(
                            &allowed, &query, effective, sort, offset, limit,
                        ),
                        UnifiedView::Junk => cache.list_junk_messages_for_accounts(
                            &allowed, &query, effective, sort, offset, limit,
                        ),
                        UnifiedView::Trash => cache.list_trash_messages_for_accounts(
                            &allowed, &query, effective, sort, offset, limit,
                        ),
                        UnifiedView::Snoozed => cache.list_snoozed_messages_for_accounts(
                            &allowed, &query, effective, sort, offset, limit,
                        ),
                    })
                    .await;
                match result {
                    Ok(page) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::UnifiedViewLoaded {
                            request_id,
                            view,
                            page,
                        });
                    }
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: None,
                            message: e,
                        });
                    }
                }
            });
        }

        MailRequest::ListCachedAttachments {
            query,
            offset,
            limit,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                match ctx
                    .main_cache
                    .run(move |cache| cache.list_cached_attachments(&query, offset, limit))
                    .await
                {
                    Ok(items) => {
                        let _ = ctx
                            .evt_tx
                            .send(WorkerEvent::CachedAttachmentsLoaded { items });
                    }
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: None,
                            message: e,
                        });
                    }
                }
            });
        }

        MailRequest::ListKnownContacts {
            request_id,
            query,
            offset,
            limit,
            auto_collect,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                let enabled_remote = enabled_carddav_source_ids_async(&ctx.data_dir).await;
                match ctx
                    .main_cache
                    .run(move |cache| {
                        cache.list_known_contacts_scoped(
                            &query,
                            offset,
                            limit,
                            auto_collect,
                            &enabled_remote,
                        )
                    })
                    .await
                {
                    Ok(items) => {
                        let _ = ctx
                            .evt_tx
                            .send(WorkerEvent::KnownContactsLoaded { request_id, items });
                    }
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: None,
                            message: e,
                        });
                    }
                }
            });
        }

        MailRequest::LoadOlderMessages { folder_id, limit } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                load_older_messages_inner(
                    &ctx.data_dir,
                    &ctx.main_cache,
                    &ctx.tokens,
                    folder_id,
                    limit,
                    &ctx.evt_tx,
                )
                .await;
            });
        }

        MailRequest::ClearBodyCaches => {
            dispatch_local_write(ctx, LocalWriteCmd::ClearBodyCaches);
        }

        MailRequest::PruneExpiredDownloads { keep_days } => {
            dispatch_local_write(ctx, LocalWriteCmd::PruneExpiredDownloads { keep_days });
        }

        MailRequest::SetPushEnabled { enabled } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                if let Ok(accounts) = load_accounts_async(&ctx.data_dir).await {
                    for acc in accounts {
                        if acc.enabled && acc.effective_push(enabled) {
                            let _ = ctx
                                .internal_tx
                                .try_send(InternalCmd::RefreshWatcher(Box::new(acc)));
                        } else {
                            let _ = ctx
                                .internal_tx
                                .try_send(InternalCmd::StopWatcher { account_id: acc.id });
                        }
                    }
                }
                let _ = ctx.evt_tx.send(WorkerEvent::Status {
                    account_id: None,
                    text: if enabled {
                        "即时推送收信已开启".to_string()
                    } else {
                        "即时推送收信已关闭（将按定时同步）".to_string()
                    },
                });
            });
        }

        MailRequest::ReorderAccounts { account_ids } => {
            dispatch_local_write(ctx, LocalWriteCmd::ReorderAccounts { account_ids });
        }

        MailRequest::SetAccountEnabled {
            account_id,
            enabled,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                handle_set_account_enabled(&ctx, account_id, enabled).await;
            });
        }

        MailRequest::LoadThreadChildren {
            account_id,
            message_id,
            subject,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                match ctx
                    .main_cache
                    .run(move |cache| cache.list_thread_summaries(account_id, message_id, &subject))
                    .await
                {
                    Ok(children) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::ThreadChildrenLoaded {
                            account_id,
                            head_message_id: message_id,
                            children,
                        });
                    }
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: Some(account_id),
                            message: e,
                        });
                    }
                }
            });
        }

        MailRequest::SetMessageTags {
            account_id,
            message_id,
            tags,
        } => {
            dispatch_local_write(
                ctx,
                LocalWriteCmd::SetMessageTags {
                    account_id,
                    message_id,
                    tags,
                },
            );
        }

        MailRequest::SnoozeMessage {
            account_id,
            message_id,
            until_ts,
        } => {
            dispatch_local_write(
                ctx,
                LocalWriteCmd::SnoozeMessage {
                    account_id,
                    message_id,
                    until_ts,
                },
            );
        }

        MailRequest::CopyMessage {
            account_id,
            message_id,
            target_account_id,
            target_folder_path,
        } => {
            dispatch_local_write(
                ctx,
                LocalWriteCmd::CopyMessage {
                    account_id,
                    message_id,
                    target_account_id,
                    target_folder_path,
                },
            );
        }

        MailRequest::ListTags => {
            let ctx = ctx.clone();
            ctx.tasks.spawn(async move {
                match ctx.main_cache.run(|cache| cache.list_tags()).await {
                    Ok(tags) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::TagsLoaded { tags });
                    }
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: None,
                            message: e,
                        });
                    }
                }
            });
        }

        MailRequest::CreateFolder {
            account_id,
            folder_path,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                handle_create_folder(&ctx, account_id, folder_path).await;
            });
        }

        MailRequest::RenameFolder {
            account_id,
            folder_id,
            old_path,
            new_name,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                handle_rename_folder(&ctx, account_id, folder_id, old_path, new_name).await;
            });
        }

        MailRequest::DeleteFolder {
            account_id,
            folder_id,
            folder_path,
        } => {
            spawn_in_account_slot(ctx, account_id, move |ctx| async move {
                handle_delete_folder(&ctx, account_id, folder_id, folder_path).await;
            });
        }

        MailRequest::SweepBlockedSenders => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_sweep_blocked_senders(&ctx).await;
            });
        }

        MailRequest::RunFilterRules { folder_ids } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_run_filter_rules(&ctx, folder_ids).await;
            });
        }

        MailRequest::ChangeMailDataDir { .. } => {
            unreachable!("邮件存储目录切换由 worker_loop 主循环处理")
        }

        MailRequest::ListLocalArchiveFolders => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_list_local_archive_folders(&ctx).await;
            });
        }

        MailRequest::ListLocalArchiveMessages {
            folder_path,
            offset,
            limit,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_list_local_archive_messages(&ctx, folder_path, offset, limit).await;
            });
        }

        MailRequest::LoadLocalArchiveMessage {
            folder_path,
            filename,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_load_local_archive_message(&ctx, folder_path, filename).await;
            });
        }

        MailRequest::CreateLocalArchiveFolder { folder_path } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_create_local_archive_folder(&ctx, folder_path).await;
            });
        }

        MailRequest::DeleteLocalArchiveMessage {
            folder_path,
            filename,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_delete_local_archive_message(&ctx, folder_path, filename).await;
            });
        }

        MailRequest::MoveLocalArchiveMessage {
            src_folder,
            filename,
            dest_folder,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_move_local_archive_message(&ctx, src_folder, filename, dest_folder).await;
            });
        }

        MailRequest::ImportMboxToLocalArchive {
            mbox_path,
            target_folder,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_import_mbox_to_local_archive(&ctx, mbox_path, target_folder).await;
            });
        }

        MailRequest::ExportArchive {
            source,
            format,
            dest_path,
        } => {
            let ctx = ctx.clone();
            ctx.tasks.clone().spawn(async move {
                handle_export_archive(&ctx, source, format, dest_path).await;
            });
        }
    }
}

async fn local_write_loop(
    ctx: WorkerContext,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<LocalWriteCmd>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let cmd = tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            cmd = rx.recv() => match cmd {
                Some(c) => c,
                None => break,
            }
        };
        handle_local_write_cmd(&ctx, cmd).await;
    }
}

async fn handle_local_write_cmd(ctx: &WorkerContext, cmd: LocalWriteCmd) {
    let evt_tx = &ctx.evt_tx;
    match cmd {
        LocalWriteCmd::Fence(done_tx) => {
            let _ = done_tx.send(());
        }
        LocalWriteCmd::AutosaveLocalDraft(mut draft) => {
            draft.updated_at = chrono::Utc::now().timestamp();
            let account_id = draft.account_id;
            let res = ctx
                .main_cache
                .run(move |cache| {
                    let draft_id = cache.upsert_draft(&draft)?;
                    let drafts = cache.list_drafts().ok();
                    Ok((draft_id, drafts))
                })
                .await;
            match res {
                Ok((draft_id, drafts)) => {
                    if let Some(drafts) = drafts {
                        let _ = evt_tx.send(WorkerEvent::DraftsUpdated { drafts });
                    }
                    let _ = evt_tx.send(WorkerEvent::DraftSaved { draft_id });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: format!("自动保存草稿失败: {e}"),
                    });
                }
            }
        }
        LocalWriteCmd::SaveLocalDraft(mut draft) => {
            draft.updated_at = chrono::Utc::now().timestamp();
            let account_id = draft.account_id;
            let res = ctx
                .main_cache
                .run(move |cache| {
                    let draft_id = cache.upsert_draft(&draft)?;
                    let drafts = cache.list_drafts().ok();
                    Ok((draft_id, drafts))
                })
                .await;
            match res {
                Ok((draft_id, drafts)) => {
                    if let Some(drafts) = drafts {
                        let _ = evt_tx.send(WorkerEvent::DraftsUpdated { drafts });
                    }
                    let _ = evt_tx.send(WorkerEvent::DraftSaved { draft_id });
                    let _ = evt_tx.send(WorkerEvent::Status {
                        account_id: Some(account_id),
                        text: "草稿已保存至本地".to_string(),
                    });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: e,
                    });
                }
            }
        }
        LocalWriteCmd::DeleteLocalDraft { draft_id } => {
            if let Ok((drafts, tags)) = ctx
                .main_cache
                .run(move |cache| {
                    let _ = cache.delete_draft(draft_id);
                    Ok((cache.list_drafts().ok(), cache.list_tags().ok()))
                })
                .await
            {
                if let Some(drafts) = drafts {
                    let _ = evt_tx.send(WorkerEvent::DraftsUpdated { drafts });
                }
                if let Some(tags) = tags {
                    let _ = evt_tx.send(WorkerEvent::TagsLoaded { tags });
                }
            }
        }
        LocalWriteCmd::SaveTemplate(template) => {
            match ctx
                .main_cache
                .run(move |cache| {
                    cache.upsert_template(&template)?;
                    Ok(cache.list_templates().ok())
                })
                .await
            {
                Ok(Some(templates)) => {
                    let _ = evt_tx.send(WorkerEvent::TemplatesUpdated { templates });
                }
                Ok(None) => {}
                Err(message) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message,
                    });
                }
            }
        }
        LocalWriteCmd::DeleteTemplate { template_id } => {
            match ctx
                .main_cache
                .run(move |cache| {
                    cache.delete_template(template_id)?;
                    Ok(cache.list_templates().ok())
                })
                .await
            {
                Ok(Some(templates)) => {
                    let _ = evt_tx.send(WorkerEvent::TemplatesUpdated { templates });
                }
                Ok(None) => {}
                Err(message) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message,
                    });
                }
            }
        }
        LocalWriteCmd::SendDraft {
            account_id,
            draft,
            local_draft_id,
            undo_token,
            timing,
            pgp_override,
            pgp_passphrase,
        } => {
            let now_dt = chrono::Utc::now();
            let now = now_dt.timestamp();
            let (due_ts, scheduled) = resolve_send_due_ts(now_dt, timing);
            let enqueue_res = ctx
                .main_cache
                .run(move |cache| {
                    match cache.enqueue_outbox_from_draft(
                        account_id,
                        &draft.to,
                        &draft.cc,
                        &draft.bcc,
                        &draft.subject,
                        &draft.body,
                        &draft.in_reply_to,
                        &draft.from_addr,
                        &draft.reply_to,
                        &draft.body_format,
                        draft.body_html.as_deref(),
                        &draft.attachment_paths,
                        now,
                        due_ts,
                        local_draft_id,
                    ) {
                        Ok(outbox_id) => {
                            let drafts = if local_draft_id.is_some() {
                                cache.list_drafts().ok()
                            } else {
                                None
                            };
                            let outbox = cache.list_outbox(account_id).ok();
                            Ok(Ok((outbox_id, drafts, outbox)))
                        }
                        Err(e) => {
                            let recovered_draft_id = cache
                                .upsert_draft(&crate::LocalDraft {
                                    id: local_draft_id.unwrap_or(0),
                                    account_id,
                                    to_addr: draft.to,
                                    cc_addr: draft.cc,
                                    bcc_addr: draft.bcc,
                                    subject: draft.subject,
                                    body_text: draft.body,
                                    in_reply_to: draft.in_reply_to,
                                    from_addr: draft.from_addr,
                                    reply_to: draft.reply_to,
                                    body_format: draft.body_format,
                                    attachment_paths: draft.attachment_paths,
                                    updated_at: now,
                                })
                                .ok();
                            let drafts = cache.list_drafts().ok();
                            Ok(Err((e, recovered_draft_id, drafts)))
                        }
                    }
                })
                .await;

            match enqueue_res {
                Ok(Ok((outbox_id, drafts, outbox))) => {
                    if pgp_override.sign.is_some() || pgp_override.encrypt.is_some() {
                        if let Ok(mut guard) = ctx.outbox_pgp_overrides.lock() {
                            guard.insert(outbox_id, pgp_override);
                        }
                    }
                    if let Some(pw) = pgp_passphrase {
                        if let Ok(mut guard) = ctx.outbox_pgp_passphrases.lock() {
                            guard.insert(outbox_id, pw);
                        }
                    }
                    if let Some(drafts) = drafts {
                        let _ = evt_tx.send(WorkerEvent::DraftsUpdated { drafts });
                    }
                    let _ = evt_tx.send(WorkerEvent::OutboxEnqueued {
                        token: undo_token,
                        account_id,
                        outbox_id,
                        send_at: due_ts,
                        scheduled,
                    });
                    if let Some(items) = outbox {
                        let _ = evt_tx.send(WorkerEvent::OutboxUpdated { account_id, items });
                    }
                    if due_ts.is_none() {
                        let ctx_cl = ctx.clone();
                        let slot = ctx.outbox_slots.for_key(account_id);
                        ctx.tasks.spawn(async move {
                            let _guard = slot.lock().await;
                            send_outbox_item(
                                &ctx_cl.data_dir,
                                &ctx_cl.main_cache,
                                &ctx_cl.tokens,
                                account_id,
                                outbox_id,
                                Some(&ctx_cl.background),
                                Some(&ctx_cl.outbox_pgp_overrides),
                                Some(&ctx_cl.outbox_pgp_passphrases),
                                &ctx_cl.evt_tx,
                            )
                            .await;
                        });
                    } else {
                        let _ = ctx.internal_tx.try_send(InternalCmd::RefreshOutboxTimer);
                    }
                }
                Ok(Err((message, recovered_draft_id, drafts))) => {
                    let _ = evt_tx.send(WorkerEvent::OutboxEnqueueFailed {
                        token: undo_token,
                        message,
                        recovered_draft_id,
                    });
                    if let Some(drafts) = drafts {
                        let _ = evt_tx.send(WorkerEvent::DraftsUpdated { drafts });
                    }
                }
                Err(message) => {
                    let _ = evt_tx.send(WorkerEvent::OutboxEnqueueFailed {
                        token: undo_token,
                        message,
                        recovered_draft_id: None,
                    });
                }
            }
        }
        LocalWriteCmd::DeleteOutboxItem {
            account_id,
            outbox_id,
        } => {
            enum DeleteOutcome {
                Updated(Vec<crate::OutboxItem>),
                BusySending,
            }
            match ctx
                .main_cache
                .run(move |cache| {
                    let deleted = cache.delete_removable_outbox(account_id, outbox_id)?;
                    if deleted {
                        Ok(DeleteOutcome::Updated(cache.list_outbox(account_id)?))
                    } else if cache.outbox_status(account_id, outbox_id)?
                        == Some(OutboxStatus::Sending)
                    {
                        Ok(DeleteOutcome::BusySending)
                    } else {
                        Ok(DeleteOutcome::Updated(cache.list_outbox(account_id)?))
                    }
                })
                .await
            {
                Ok(DeleteOutcome::Updated(items)) => {
                    if !items.iter().any(|item| item.id == outbox_id) {
                        if let Ok(mut guard) = ctx.outbox_pgp_overrides.lock() {
                            guard.remove(&outbox_id);
                        }
                        if let Ok(mut guard) = ctx.outbox_pgp_passphrases.lock() {
                            guard.remove(&outbox_id);
                        }
                    }
                    let _ = evt_tx.send(WorkerEvent::OutboxUpdated { account_id, items });
                }
                Ok(DeleteOutcome::BusySending) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: "邮件正在投递中，暂无法移除".to_string(),
                    });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: e,
                    });
                }
            }
        }
        LocalWriteCmd::UndoOutboxItem {
            account_id,
            outbox_id,
            token,
        } => {
            let evt_cl = evt_tx.clone();
            let overrides_cl = ctx.outbox_pgp_overrides.clone();
            let passphrases_cl = ctx.outbox_pgp_passphrases.clone();
            let _ = ctx
                .main_cache
                .run(move |cache| {
                    handle_undo_outbox_item(
                        cache,
                        account_id,
                        outbox_id,
                        token,
                        Some(&overrides_cl),
                        Some(&passphrases_cl),
                        &evt_cl,
                    );
                    Ok(())
                })
                .await;
        }
        LocalWriteCmd::DeliverDueOutboxTick => {
            deliver_due_outbox_tick(
                &ctx.data_dir,
                &ctx.main_cache,
                &ctx.tokens,
                &ctx.outbox_slots,
                &ctx.tasks,
                Some(&ctx.background),
                Some(&ctx.outbox_pgp_overrides),
                Some(&ctx.outbox_pgp_passphrases),
                &ctx.evt_tx,
            )
            .await;
        }
        LocalWriteCmd::SetSeen {
            account_id,
            folder_path,
            message_id,
            uid,
            seen,
        } => {
            let fp = folder_path.clone();
            let local = ctx
                .main_cache
                .run(move |cache| {
                    let _ = cache.set_message_seen(message_id, seen);
                    let folders = cache.list_folders(account_id).ok();
                    let remote_id_opt = cache.get_message_remote_id(message_id).ok().flatten();
                    let expected_uid_validity = cached_folder_uid_validity(cache, account_id, &fp);
                    Ok((folders, remote_id_opt, expected_uid_validity))
                })
                .await;
            if let Ok((folders, remote_id_opt, expected_uid_validity)) = local {
                if let Some(folders) = folders {
                    let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                        account_id,
                        folders,
                    });
                }
                if let Ok(account) = load_account_config_async(&ctx.data_dir, account_id).await {
                    if account.auth_backend != AuthBackend::Pop3Smtp {
                        let remote_id = if matches!(
                            account.auth_backend,
                            AuthBackend::MicrosoftGraphOAuth2 | AuthBackend::Jmap
                        ) {
                            remote_id_opt
                        } else {
                            None
                        };
                        let uid_validity = if account.auth_backend == AuthBackend::Password {
                            expected_uid_validity
                        } else {
                            None
                        };
                        let data_dir_cl = ctx.data_dir.clone();
                        let tokens_cl = ctx.tokens.clone();
                        let imap_sessions_cl = ctx.imap_sessions.clone();
                        let evt_tx_cl = ctx.evt_tx.clone();
                        spawn_in_account_slot(ctx, account_id, move |_ctx| async move {
                            if let Err(e) = push_message_flag_to_server(
                                &data_dir_cl,
                                &tokens_cl,
                                &account,
                                remote_id,
                                &folder_path,
                                uid,
                                MessageFlagKind::Seen,
                                seen,
                                uid_validity,
                                Some(ImapSessionTarget::Pool(&imap_sessions_cl)),
                            )
                            .await
                            {
                                let _ = evt_tx_cl.send(WorkerEvent::Error {
                                    account_id: Some(account_id),
                                    message: format!("[{}] {e}", account.email),
                                });
                            }
                        });
                    }
                }
            }
        }
        LocalWriteCmd::SetFlagged {
            account_id,
            folder_path,
            message_id,
            uid,
            flagged,
        } => {
            let newest_first = pref_thread_newest_first_async(&ctx.data_dir).await;
            let fp = folder_path.clone();
            let local = ctx
                .main_cache
                .run(move |cache| {
                    let _ = cache.set_message_flagged(message_id, flagged);
                    let updated = cache
                        .get_message_detail_ordered(message_id, newest_first)
                        .ok()
                        .flatten()
                        .map(|(detail, _, _)| detail);
                    let remote_id_opt = cache.get_message_remote_id(message_id).ok().flatten();
                    let expected_uid_validity = cached_folder_uid_validity(cache, account_id, &fp);
                    Ok((updated, remote_id_opt, expected_uid_validity))
                })
                .await;
            if let Ok((updated, remote_id_opt, expected_uid_validity)) = local {
                if let Some(updated) = updated {
                    let _ = evt_tx.send(WorkerEvent::MessageBodyLoaded(updated));
                }
                if let Ok(account) = load_account_config_async(&ctx.data_dir, account_id).await {
                    if account.auth_backend != AuthBackend::Pop3Smtp {
                        let remote_id = if matches!(
                            account.auth_backend,
                            AuthBackend::MicrosoftGraphOAuth2 | AuthBackend::Jmap
                        ) {
                            remote_id_opt
                        } else {
                            None
                        };
                        let uid_validity = if account.auth_backend == AuthBackend::Password {
                            expected_uid_validity
                        } else {
                            None
                        };
                        let data_dir_cl = ctx.data_dir.clone();
                        let tokens_cl = ctx.tokens.clone();
                        let imap_sessions_cl = ctx.imap_sessions.clone();
                        let evt_tx_cl = ctx.evt_tx.clone();
                        spawn_in_account_slot(ctx, account_id, move |_ctx| async move {
                            if let Err(e) = push_message_flag_to_server(
                                &data_dir_cl,
                                &tokens_cl,
                                &account,
                                remote_id,
                                &folder_path,
                                uid,
                                MessageFlagKind::Flagged,
                                flagged,
                                uid_validity,
                                Some(ImapSessionTarget::Pool(&imap_sessions_cl)),
                            )
                            .await
                            {
                                let _ = evt_tx_cl.send(WorkerEvent::Error {
                                    account_id: Some(account_id),
                                    message: format!("[{}] {e}", account.email),
                                });
                            }
                        });
                    }
                }
            }
        }
        LocalWriteCmd::SetMessageTags {
            account_id,
            message_id,
            tags,
        } => {
            let tags_cl = tags.clone();
            match ctx
                .main_cache
                .run(move |cache| cache.set_message_tags(message_id, &tags_cl))
                .await
            {
                Ok(()) => {
                    let _ = evt_tx.send(WorkerEvent::MessageTagsUpdated {
                        account_id,
                        message_id,
                        tags,
                    });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: e,
                    });
                }
            }
        }
        LocalWriteCmd::SnoozeMessage {
            account_id,
            message_id,
            until_ts,
        } => {
            match ctx
                .main_cache
                .run(move |cache| cache.snooze_message(message_id, until_ts))
                .await
            {
                Ok(()) => {
                    let _ = evt_tx.send(WorkerEvent::MessageSnoozed {
                        account_id,
                        message_id,
                        until_ts,
                    });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: e,
                    });
                }
            }
        }
        LocalWriteCmd::CopyMessage {
            account_id,
            message_id,
            target_account_id,
            target_folder_path,
        } => {
            let path_cl = target_folder_path.clone();
            match ctx
                .main_cache
                .run(move |cache| {
                    cache.copy_message_to_folder(message_id, target_account_id, &path_cl)
                })
                .await
            {
                Ok(()) => {
                    let _ = evt_tx.send(WorkerEvent::MessageCopied {
                        message_id,
                        target_account_id,
                        target_folder_path,
                    });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: e,
                    });
                }
            }
        }
        LocalWriteCmd::ReorderAccounts { account_ids } => {
            let dir = ctx.data_dir.clone();
            let res = tokio::task::spawn_blocking(move || {
                config::reorder_accounts_in(&dir, &account_ids)
            })
            .await
            .map_err(|e| format!("排序账号任务异常: {e}"))
            .and_then(|r| r);
            match res {
                Ok(accounts) => {
                    let _ = evt_tx.send(WorkerEvent::AccountsUpdated { accounts });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: e,
                    });
                }
            }
        }
        LocalWriteCmd::SaveUserContact(contact) => {
            let (auto_collect, enabled_remote) = contact_scope_prefs_async(&ctx.data_dir).await;
            match ctx
                .main_cache
                .run(move |cache| {
                    cache.upsert_user_contact(&contact)?;
                    Ok(cache
                        .list_known_contacts_scoped("", 0, 500, auto_collect, &enabled_remote)
                        .unwrap_or_default())
                })
                .await
            {
                Ok(items) => {
                    let _ = evt_tx.send(WorkerEvent::KnownContactsLoaded {
                        request_id: 0,
                        items,
                    });
                    let _ = evt_tx.send(WorkerEvent::Status {
                        account_id: None,
                        text: "联系人已保存".to_string(),
                    });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: e,
                    });
                }
            }
        }
        LocalWriteCmd::DeleteUserContact { contact_id } => {
            let (auto_collect, enabled_remote) = contact_scope_prefs_async(&ctx.data_dir).await;
            match ctx
                .main_cache
                .run(move |cache| {
                    cache.delete_user_contact(contact_id)?;
                    Ok(cache
                        .list_known_contacts_scoped("", 0, 500, auto_collect, &enabled_remote)
                        .unwrap_or_default())
                })
                .await
            {
                Ok(items) => {
                    let _ = evt_tx.send(WorkerEvent::KnownContactsLoaded {
                        request_id: 0,
                        items,
                    });
                    let _ = evt_tx.send(WorkerEvent::Status {
                        account_id: None,
                        text: "联系人已删除".to_string(),
                    });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: e,
                    });
                }
            }
        }
        LocalWriteCmd::ImportUserContacts { contacts } => {
            let (auto_collect, enabled_remote) = contact_scope_prefs_async(&ctx.data_dir).await;
            match ctx
                .main_cache
                .run(move |cache| {
                    let (added, skipped) = cache.import_user_contacts(&contacts)?;
                    let items = cache
                        .list_known_contacts_scoped("", 0, 500, auto_collect, &enabled_remote)
                        .unwrap_or_default();
                    Ok((added, skipped, items))
                })
                .await
            {
                Ok((added, skipped, items)) => {
                    let _ = evt_tx.send(WorkerEvent::KnownContactsLoaded {
                        request_id: 0,
                        items,
                    });
                    let _ = evt_tx.send(WorkerEvent::ContactsImported { added, skipped });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: e,
                    });
                }
            }
        }
        LocalWriteCmd::ClearBodyCaches => {
            match ctx
                .main_cache
                .run(|cache| cache.clear_message_bodies())
                .await
            {
                Ok(_) => {
                    let _ = evt_tx.send(WorkerEvent::Status {
                        account_id: None,
                        text: "正文缓存已清理".to_string(),
                    });
                }
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: e,
                    });
                }
            }
        }
        LocalWriteCmd::PruneExpiredDownloads { keep_days } => {
            let now_ts = chrono::Utc::now().timestamp();
            match ctx
                .main_cache
                .run(move |cache| cache.prune_expired_downloads(keep_days, now_ts))
                .await
            {
                Ok(pruned) if pruned > 0 => {
                    let _ = evt_tx.send(WorkerEvent::Status {
                        account_id: None,
                        text: format!("已清理 {pruned} 封过期离线正文与附件缓存"),
                    });
                }
                Ok(_) => {}
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: e,
                    });
                }
            }
        }
    }
}

async fn ensure_graph_token(
    tokens: &SharedTokenCache,
    account: &AccountConfig,
) -> Result<String, String> {
    tokens.ensure_graph_token(account).await
}

fn load_account_config(data_dir: &Path, account_id: u32) -> Result<AccountConfig, String> {
    let accounts = config::load_accounts_in(data_dir)?;
    accounts
        .into_iter()
        .find(|a| a.id == account_id)
        .ok_or_else(|| format!("找不到账号 ID {account_id}"))
}

pub(super) fn effective_smtp_account(account: &AccountConfig) -> AccountConfig {
    let mut cfg = account.clone();
    if cfg.auth_backend == AuthBackend::Pop3Smtp
        && !cfg.smtp_separate_credentials
        && cfg.imap_username.trim().is_empty()
    {
        cfg.imap_username = if cfg.pop3_username.trim().is_empty() {
            cfg.email.clone()
        } else {
            cfg.pop3_username.clone()
        };
    }
    cfg
}

type JmapSessionCacheMap = HashMap<u32, (String, String, jmap::JmapSession, Instant)>;

fn jmap_session_cache() -> &'static std::sync::Mutex<JmapSessionCacheMap> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<JmapSessionCacheMap>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub(super) fn invalidate_jmap_session(account_id: u32) {
    if let Ok(mut guard) = jmap_session_cache().lock() {
        guard.remove(&account_id);
    }
}

/// 加载 JMAP 凭据并获取（或短暂缓存）[`jmap::JmapSession`] 与 HTTP `Authorization` 头。
pub(super) async fn load_jmap_session_and_auth(
    data_dir: &Path,
    account: &AccountConfig,
    force_refresh: bool,
) -> Result<(jmap::JmapSession, String), String> {
    let sec = load_account_secrets_async(data_dir, account).await?;
    let auth = jmap::build_auth_header(&account.jmap_username, &sec.imap_password)?;
    let url_key = account.jmap_url.trim().to_string();
    let user_key = account.jmap_username.trim().to_string();

    if !force_refresh {
        if let Ok(guard) = jmap_session_cache().lock() {
            if let Some((cached_url, cached_user, sess, at)) = guard.get(&account.id) {
                if cached_url == &url_key
                    && cached_user == &user_key
                    && at.elapsed() < Duration::from_secs(120)
                {
                    return Ok((sess.clone(), auth));
                }
            }
        }
    }

    let auth_cl = auth.clone();
    let url_cl = url_key.clone();
    let session = tokio::task::spawn_blocking(move || jmap::discover_session(&url_cl, &auth_cl))
        .await
        .map_err(|e| format!("JMAP 会话发现任务异常: {e}"))??;

    if let Ok(mut guard) = jmap_session_cache().lock() {
        guard.insert(
            account.id,
            (url_key, user_key, session.clone(), Instant::now()),
        );
    }
    Ok((session, auth))
}

#[cfg(test)]
mod oauth_cancel_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn event_sender_suppresses_cancelled_oauth_errors_only_after_cancel() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sender = EventSender::new(tx, None).with_cancel_filter(Arc::clone(&cancel));

        sender
            .send(WorkerEvent::Status {
                account_id: None,
                text: "opening".into(),
            })
            .unwrap();
        assert!(matches!(rx.try_recv(), Ok(WorkerEvent::Status { .. })));

        cancel.store(true, Ordering::Release);
        sender
            .send(WorkerEvent::AccountVerified {
                ok: false,
                message: oauth::OAUTH_CANCELLED_ERROR.into(),
            })
            .unwrap();
        sender
            .send(WorkerEvent::Error {
                account_id: None,
                message: oauth::OAUTH_CANCELLED_ERROR.into(),
            })
            .unwrap();
        sender
            .send(WorkerEvent::Status {
                account_id: None,
                text: "late".into(),
            })
            .unwrap();
        assert!(rx.try_recv().is_err());

        sender
            .send(WorkerEvent::AccountSaved {
                account: AccountConfig::default(),
            })
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerEvent::AccountSaved { .. })
        ));
    }

    #[test]
    fn worker_handle_cancel_marks_pending_and_active_oauth_flags() {
        let (req_tx, _req_rx) = tokio::sync::mpsc::channel(4);
        let (_evt_tx, evt_rx) = tokio::sync::mpsc::channel(4);
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let handle = MailWorkerHandle {
            req_tx: std::sync::Mutex::new(Some(req_tx)),
            evt_rx: std::sync::Mutex::new(evt_rx),
            shutdown_tx: std::sync::Mutex::new(Some(shutdown_tx)),
            worker_thread: std::sync::Mutex::new(None),
            data_dir: PathBuf::new(),
            read_cache: std::sync::Mutex::new(None),
            active_oauth_cancel: Arc::new(std::sync::Mutex::new(None)),
            pending_oauth_cancels: Arc::new(std::sync::Mutex::new(
                std::collections::VecDeque::new(),
            )),
        };

        assert!(!handle.cancel_microsoft_oauth());

        let flag1 = handle.register_oauth_request_cancel();
        assert!(!flag1.load(Ordering::Acquire));

        assert!(handle.cancel_microsoft_oauth());
        assert!(flag1.load(Ordering::Acquire));
        assert!(!handle.cancel_microsoft_oauth());

        let flag2 = handle.register_oauth_request_cancel();
        handle.rollback_oauth_request_cancel(&flag2);
        assert!(!flag2.load(Ordering::Acquire));
        assert!(!handle.cancel_microsoft_oauth());
    }
}
