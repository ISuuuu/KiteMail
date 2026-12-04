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
    graph_client, imap_client, oauth, smtp_client, FetchedMessageBody, FilterRunReport,
    FolderSummary, MailRequest, MessageDetail, MessageFilter, MessageSort, MessageSummary,
    OutboxItem, OutboxStatus, QuickFilterSet, UnifiedView, WorkerEvent,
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

fn prune_forward_copies(data_dir: &Path, cache: &CacheStore) -> Result<(), String> {
    prune_forward_copies_at(data_dir, cache, std::time::SystemTime::now())
}

fn is_plain_directory(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    true
}

fn is_forward_batch_name(name: &str) -> bool {
    let parts: Vec<_> = name.split('-').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn prune_forward_copies_at(
    data_dir: &Path,
    cache: &CacheStore,
    now: std::time::SystemTime,
) -> Result<(), String> {
    let root = data_dir.join("forward-attachments");
    if !root.exists() {
        return Ok(());
    }
    if !is_plain_directory(&root) {
        return Err("转发目录不是普通目录".into());
    }
    let referenced = cache.referenced_attachment_paths()?;
    let mut referenced_files = HashSet::new();
    for path in referenced {
        // Canonicalize every reference so alternate spellings cannot bypass the
        // comparison. Skip stale references whose files were already removed.
        match std::fs::canonicalize(&path) {
            Ok(canonical) => {
                referenced_files.insert(canonical);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        if !is_forward_batch_name(&entry.file_name().to_string_lossy())
            || !is_plain_directory(&entry.path())
        {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > Duration::from_secs(30 * 24 * 60 * 60));
        if !old {
            continue;
        }
        for file in std::fs::read_dir(entry.path()).map_err(|e| e.to_string())? {
            let file = file.map_err(|e| e.to_string())?;
            if !file.file_type().map_err(|e| e.to_string())?.is_file() {
                continue;
            }
            let canonical = std::fs::canonicalize(file.path()).map_err(|e| e.to_string())?;
            if !referenced_files.contains(&canonical) {
                std::fs::remove_file(file.path()).map_err(|e| e.to_string())?;
            }
        }
        let _ = std::fs::remove_dir(entry.path());
    }
    Ok(())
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
        _ => None,
    }
}

#[derive(Clone)]
pub(crate) struct EventSender {
    tx: tokio::sync::mpsc::Sender<WorkerEvent>,
    on_event: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl EventSender {
    fn new(
        tx: tokio::sync::mpsc::Sender<WorkerEvent>,
        on_event: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self { tx, on_event }
    }

    fn noop() -> Self {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        Self { tx, on_event: None }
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

/// 任务四：后台历史索引每批拉取的邮件数上限。比前台滚动拉取的 100 小，
/// 批次在独立任务中执行，不占用交互请求（读信 / 搜索 / 发信）队列。
const BACKFILL_HISTORY_BATCH: usize = 25;
/// 任务四：后台索引连续失败达到该次数后放弃该文件夹本次会话（对齐 Linux
/// `BACKFILL_TRIES`，避免对总是失败的文件夹紧循环；游标保留，重启后续跑）。
const BACKFILL_HISTORY_TRIES: u32 = 3;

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

        let join_handle = std::thread::Builder::new()
            .name("kitemail-mail-worker".to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .worker_threads(2)
                    .build()
                    .expect("failed to start Tokio runtime");

                rt.block_on(worker_loop(worker_data_dir, req_rx, shutdown_rx, evt_tx));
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

    /// Send a request to the background mail worker.
    pub fn send(&self, req: MailRequest) {
        let sender = self
            .req_tx
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().cloned());
        if let Some(tx) = sender {
            let _ = tx.try_send(req);
        }
    }

    pub fn send_checked(&self, req: MailRequest) -> Result<(), String> {
        let sender = self
            .req_tx
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().cloned())
            .ok_or_else(|| "邮件后台线程已停止".to_string())?;
        sender.try_send(req).map_err(|err| match err {
            tokio::sync::mpsc::error::TrySendError::Closed(_) => "邮件后台线程已停止".to_string(),
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                "邮件后台请求队列已满，请稍后重试".to_string()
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

#[derive(Clone)]
struct WorkerContext {
    data_dir: PathBuf,
    main_cache: CacheHandle,
    tokens: SharedTokenCache,
    imap_sessions: ShortLivedImapPool,
    in_flight_bodies: Arc<std::sync::Mutex<HashSet<u32>>>,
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
                if background.dispatch_if_background(&req) {
                    continue;
                }
                dispatch_request(&ctx, req);
            }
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

async fn handle_change_mail_data_dir(
    ctx: &WorkerContext,
    watchers: &mut IdleWatchers,
    shutdown_rx: &tokio::sync::watch::Receiver<bool>,
    target_dir: Option<PathBuf>,
    mode: crate::cache::MailDirSwitchMode,
    import_accounts: Vec<AccountConfig>,
) {
    let data_dir = &ctx.data_dir;
    let evt_tx = &ctx.evt_tx;

    let dir_cl = data_dir.clone();
    let target_cl = target_dir.clone();
    let import_cl = import_accounts.clone();
    let preflight = tokio::task::spawn_blocking(move || {
        let current_dir = config::resolve_mail_data_dir_in(&dir_cl);
        let default_dir = config::default_mail_data_dir_in(&dir_cl);
        let new_dir = target_cl
            .as_ref()
            .map(|path| {
                if path.as_os_str().is_empty() || path.is_absolute() {
                    path.clone()
                } else {
                    dir_cl.join(path)
                }
            })
            .unwrap_or_else(|| default_dir.clone());
        let existing_accounts =
            config::load_accounts_in(&dir_cl).map_err(|m| (current_dir.clone(), m))?;
        let (merged_accounts, added_accounts) =
            crate::cache::merge_imported_accounts(&existing_accounts, &import_cl);
        config::validate_discovered_account_import(
            &dir_cl,
            &existing_accounts,
            &import_cl,
            &merged_accounts,
        )
        .map_err(|m| (current_dir.clone(), m))?;
        Ok::<_, (PathBuf, String)>((
            current_dir,
            default_dir,
            new_dir,
            existing_accounts,
            merged_accounts,
            added_accounts,
        ))
    })
    .await;

    let (current_dir, default_dir, new_dir, existing_accounts, merged_accounts, added_accounts) =
        match preflight {
            Ok(Ok(val)) => val,
            Ok(Err((current_dir, message))) => {
                let _ = evt_tx.send(WorkerEvent::MailDataDirChanged {
                    ok: false,
                    mail_data_dir: current_dir,
                    message,
                });
                return;
            }
            Err(e) => {
                let _ = evt_tx.send(WorkerEvent::Error {
                    account_id: None,
                    message: format!("校验邮件存储目录任务异常: {e}"),
                });
                return;
            }
        };

    // 1. 排空本地写队列并停止推送监测、中止在途远端/后台任务，关闭全部 SQLite 句柄避免共享违例。
    let (fence_tx, fence_rx) = tokio::sync::oneshot::channel();
    if ctx
        .local_write_tx
        .send(LocalWriteCmd::Fence(fence_tx))
        .is_ok()
    {
        let _ = tokio::time::timeout(Duration::from_secs(5), fence_rx).await;
    }
    for (_, handle) in watchers.drain() {
        handle.abort();
    }
    ctx.tasks.abort_all();
    ctx.imap_sessions.close_all().await;
    let _bg_permit = ctx.background.drain_and_close_cache().await;
    ctx.main_cache.checkpoint_and_close(true, true).await;

    let is_default_target = target_dir.is_none()
        || config::normalized_path_key(&new_dir) == config::normalized_path_key(&default_dir);

    let data_dir_cl = data_dir.clone();
    let current_dir_cl = current_dir.clone();
    let new_dir_cl = new_dir.clone();
    let switch_result = tokio::task::spawn_blocking(move || {
        crate::cache::validate_target_mail_dir(&current_dir_cl, &new_dir_cl)?;
        let prev_storage_cfg = config::load_storage_config_in(&data_dir_cl).unwrap_or_default();
        let new_storage_cfg = config::StorageConfig {
            mail_data_dir: if is_default_target {
                None
            } else {
                Some(new_dir_cl.to_string_lossy().into_owned())
            },
        };
        if matches!(mode, crate::cache::MailDirSwitchMode::MigrateCurrent) {
            let mut migration =
                crate::cache::migrate::MailDirMigration::copy(&current_dir_cl, &new_dir_cl)?;
            let (copied_files, copied_bytes) = migration.stats();
            config::save_storage_config_in(&data_dir_cl, &new_storage_cfg)?;
            crate::cache::StorageCoordinator::global()
                .register_active_mail_dir(&data_dir_cl, &new_dir_cl);
            migration.commit();
            let reopened = match CacheStore::open_split(&data_dir_cl, &new_dir_cl) {
                Ok(store) => store,
                Err(err) => {
                    let _ = config::save_storage_config_in(&data_dir_cl, &prev_storage_cfg);
                    crate::cache::StorageCoordinator::global()
                        .register_active_mail_dir(&data_dir_cl, &current_dir_cl);
                    migration.rollback_published();
                    return Err(format!("打开新邮件存储目录失败，已回滚原目录: {err}"));
                }
            };
            Ok::<_, String>((copied_files, copied_bytes, reopened))
        } else {
            let reuse_guards = crate::cache::StorageCoordinator::global()
                .acquire_exclusive_maintenance_pair(&current_dir_cl, &new_dir_cl)?;
            config::save_storage_config_in(&data_dir_cl, &new_storage_cfg)?;
            crate::cache::StorageCoordinator::global()
                .register_active_mail_dir(&data_dir_cl, &new_dir_cl);
            drop(reuse_guards);
            let reopened = match CacheStore::open_split(&data_dir_cl, &new_dir_cl) {
                Ok(store) => store,
                Err(err) => {
                    let _ = config::save_storage_config_in(&data_dir_cl, &prev_storage_cfg);
                    crate::cache::StorageCoordinator::global()
                        .register_active_mail_dir(&data_dir_cl, &current_dir_cl);
                    return Err(format!("打开新邮件存储目录失败，已回滚原目录: {err}"));
                }
            };
            Ok::<_, String>((0, 0, reopened))
        }
    })
    .await
    .map_err(|e| format!("邮件目录切换线程异常: {e}"))
    .and_then(|res| res);

    let (copied_files, copied_bytes, reopened) = match switch_result {
        Ok(result) => result,
        Err(err) => {
            let dir_cl = data_dir.clone();
            let restored =
                tokio::task::spawn_blocking(move || CacheStore::open_for_data_dir(&dir_cl).ok())
                    .await
                    .ok()
                    .flatten();
            ctx.main_cache.install_reopened(restored).await;
            ctx.background.allow_reopen_cache().await;
            if let Ok(accounts) = load_accounts_async(data_dir).await {
                for acc in &accounts {
                    refresh_account_watcher(
                        watchers,
                        data_dir,
                        &ctx.tokens,
                        acc,
                        &ctx.internal_tx,
                        shutdown_rx,
                    )
                    .await;
                }
            }
            let _ = evt_tx.send(WorkerEvent::MailDataDirChanged {
                ok: false,
                mail_data_dir: current_dir,
                message: err,
            });
            return;
        }
    };

    ctx.main_cache.install_reopened(Some(reopened)).await;
    ctx.background.allow_reopen_cache().await;
    *ctx.background.backfill.lock().await = BackfillIndexState::default();
    ctx.background.clear_sync_coord();
    ctx.account_slots.clear();
    ctx.outbox_slots.clear();

    let mut imported_count = 0usize;
    let mut imported_ids = HashSet::new();
    if !import_accounts.is_empty() && added_accounts > 0 {
        let prev_ids: HashSet<u32> = existing_accounts.iter().map(|a| a.id).collect();
        let dir_cl = data_dir.clone();
        let merged_cl = merged_accounts.clone();
        let save_res = tokio::task::spawn_blocking(move || {
            config::save_accounts_in(&dir_cl, &merged_cl)?;
            config::register_known_data_dir(&dir_cl);
            Ok::<_, String>(())
        })
        .await
        .map_err(|e| format!("保存导入账号任务异常: {e}"))
        .and_then(|r| r);
        if let Err(err) = save_res {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: format!("保存导入的关联账号配置失败: {err}"),
            });
        } else {
            imported_count = added_accounts;
            for acc in &merged_accounts {
                if !prev_ids.contains(&acc.id) {
                    imported_ids.insert(acc.id);
                }
            }
        }
    }

    // 先发送切换成功事件以清空前端旧目录视图，再推送新目录回填事件。
    let mut msg = match mode {
        crate::cache::MailDirSwitchMode::ReuseExisting => {
            format!("已切换并挂载邮件存储目录：{}", new_dir.display())
        }
        crate::cache::MailDirSwitchMode::MigrateCurrent => {
            if copied_files > 0 {
                format!(
                    "已将邮件数据迁移至：{}（复制 {} 个文件，共 {}）",
                    new_dir.display(),
                    copied_files,
                    config::format_bytes(copied_bytes)
                )
            } else {
                format!("已将邮件存储目录切换至：{}", new_dir.display())
            }
        }
    };
    if imported_count > 0 {
        msg.push_str(&format!(
            "（已同时导入 {imported_count} 个账号配置，并自动复用本机已保存的邮箱凭据）"
        ));
    }
    let _ = evt_tx.send(WorkerEvent::MailDataDirChanged {
        ok: true,
        mail_data_dir: new_dir,
        message: msg,
    });

    let accounts = load_accounts_async(data_dir).await.unwrap_or_default();
    if imported_count > 0 && !accounts.is_empty() {
        let _ = evt_tx.send(WorkerEvent::AccountsUpdated {
            accounts: accounts.clone(),
        });
    }
    for acc in &accounts {
        refresh_account_watcher(
            watchers,
            data_dir,
            &ctx.tokens,
            acc,
            &ctx.internal_tx,
            shutdown_rx,
        )
        .await;
    }

    let page_size = pref_page_size_async(data_dir).await;
    let allowed = unified_account_ids_async(data_dir).await;
    let accounts_for_db = accounts.clone();
    let imported_ids_cl = imported_ids.clone();
    let evt_cl = evt_tx.clone();
    let needs_sync = ctx
        .main_cache
        .run(move |cache| {
            let mut needs_sync = false;
            if !accounts_for_db.is_empty() {
                let _ = cache.sync_account_registry(&accounts_for_db);
                cache.set_own_emails(accounts_for_db.iter().map(|a| a.email.clone()).collect());
                for acc in &accounts_for_db {
                    match cache.list_folders(acc.id) {
                        Ok(folders) => {
                            if acc.enabled
                                && !imported_ids_cl.contains(&acc.id)
                                && folders.is_empty()
                            {
                                needs_sync = true;
                            }
                            let _ = evt_cl.send(WorkerEvent::FoldersLoaded {
                                account_id: acc.id,
                                folders,
                            });
                        }
                        Err(err) => {
                            if acc.enabled && !imported_ids_cl.contains(&acc.id) {
                                needs_sync = true;
                            }
                            let _ = evt_cl.send(WorkerEvent::Error {
                                account_id: Some(acc.id),
                                message: err,
                            });
                        }
                    }
                    if let Ok(items) = cache.list_outbox(acc.id) {
                        let _ = evt_cl.send(WorkerEvent::OutboxUpdated {
                            account_id: acc.id,
                            items,
                        });
                    }
                }
            }
            if let Ok(drafts) = cache.list_drafts() {
                let _ = evt_cl.send(WorkerEvent::DraftsUpdated { drafts });
            }
            if let Ok(tags) = cache.list_tags() {
                let _ = evt_cl.send(WorkerEvent::TagsLoaded { tags });
            }
            match cache.list_unified_inbox_for_accounts(
                &allowed,
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                page_size,
            ) {
                Ok(page) => {
                    let _ = evt_cl.send(WorkerEvent::MessagesPageLoaded {
                        request_id: 0,
                        page,
                    });
                }
                Err(err) => {
                    let _ = evt_cl.send(WorkerEvent::Error {
                        account_id: None,
                        message: err,
                    });
                }
            }
            Ok(needs_sync)
        })
        .await
        .unwrap_or(false);

    drop(_bg_permit);
    if needs_sync {
        let _ = evt_tx.send(WorkerEvent::Status {
            account_id: None,
            text: "已切换存储目录，正在从服务器同步邮件...".to_string(),
        });
        let _ = ctx.internal_tx.try_send(InternalCmd::TriggerSyncAll {
            user_initiated: true,
        });
    }
}

const FOLDER_SYNC_COOLDOWN: Duration = Duration::from_secs(15);
const SERVER_SAVES_SENT_SYNC_DELAY: Duration = Duration::from_millis(1500);

/// 账号级同步防重入（审计第 6 项）。
///
/// 定时轮询（每 N 分钟）与实时推送（IDLE / Graph 轮询）都会发
/// `SyncAccount { user_initiated: false }`，两者同时到达时没必要排两次队：
/// 同一账号已有排队或正在跑的同步时，后来的自动同步合并到那一次。
/// 用户手动触发的同步不合并，保证「点了就同步」。
#[derive(Default)]
struct AccountSyncDedupe {
    in_flight: HashMap<u32, usize>,
}

impl AccountSyncDedupe {
    /// 占位。`auto == true` 且已有同一账号的同步时返回 false（本轮跳过）。
    fn try_begin(&mut self, account_id: u32, auto: bool) -> bool {
        let count = self.in_flight.get(&account_id).copied().unwrap_or(0);
        if auto && count > 0 {
            return false;
        }
        self.in_flight.insert(account_id, count + 1);
        true
    }

    /// 同步结束（成功、失败、提前返回或 panic）后递减占位计数，归零时移除。
    fn finish(&mut self, account_id: u32) {
        if let Some(count) = self.in_flight.get_mut(&account_id) {
            if *count <= 1 {
                self.in_flight.remove(&account_id);
            } else {
                *count -= 1;
            }
        }
    }

    fn clear(&mut self) {
        self.in_flight.clear();
    }
}

/// 保证任意早退或 panic 路径都能递减释放账号级同步占位的 RAII 守卫。
struct AccountSyncGuard {
    dedupe: Arc<std::sync::Mutex<AccountSyncDedupe>>,
    account_id: u32,
}

impl AccountSyncGuard {
    fn try_acquire(
        dedupe: &Arc<std::sync::Mutex<AccountSyncDedupe>>,
        account_id: u32,
        auto: bool,
    ) -> Option<Self> {
        let begun = dedupe
            .lock()
            .map(|mut d| d.try_begin(account_id, auto))
            .unwrap_or(false);
        begun.then(|| Self {
            dedupe: Arc::clone(dedupe),
            account_id,
        })
    }
}

impl Drop for AccountSyncGuard {
    fn drop(&mut self) {
        if let Ok(mut d) = self.dedupe.lock() {
            d.finish(self.account_id);
        }
    }
}

/// 协调单文件夹静默同步的去重、短冷却与脏标记绕过。
#[derive(Default)]
struct FolderSyncCoordinator {
    in_flight: HashSet<u32>,
    dirty: HashSet<u32>,
    last_synced: HashMap<u32, Instant>,
}

impl FolderSyncCoordinator {
    fn mark_dirty(&mut self, folder_id: u32) {
        self.dirty.insert(folder_id);
    }

    fn try_begin_sync(&mut self, folder_id: u32, force: bool, now: Instant) -> bool {
        if self.in_flight.contains(&folder_id) {
            return false;
        }
        let is_dirty = self.dirty.contains(&folder_id);
        if !force && !is_dirty {
            if let Some(&last) = self.last_synced.get(&folder_id) {
                if now.saturating_duration_since(last) < FOLDER_SYNC_COOLDOWN {
                    return false;
                }
            }
        }
        // 提前消费脏标记，避免同步期间新产生的发信/删除脏标记在完成后被误删。
        self.dirty.remove(&folder_id);
        self.in_flight.insert(folder_id);
        true
    }

    fn finish_sync(&mut self, folder_id: u32, succeeded: bool, now: Instant) {
        self.in_flight.remove(&folder_id);
        if succeeded {
            self.last_synced.insert(folder_id, now);
        }
    }

    fn record_external_sync(&mut self, folder_id: u32, now: Instant) {
        self.dirty.remove(&folder_id);
        self.last_synced.insert(folder_id, now);
    }

    fn clear(&mut self) {
        self.in_flight.clear();
        self.dirty.clear();
        self.last_synced.clear();
    }
}

/// 保证任意早退或 panic 路径都能释放 `in_flight` 槽位的 RAII 守卫。
struct FolderSyncGuard {
    coord: Arc<std::sync::Mutex<FolderSyncCoordinator>>,
    folder_id: u32,
    finished: bool,
}

impl FolderSyncGuard {
    fn try_acquire(
        coord: &Arc<std::sync::Mutex<FolderSyncCoordinator>>,
        folder_id: u32,
        force: bool,
        now: Instant,
    ) -> Option<Self> {
        let acquired = coord
            .lock()
            .map(|mut c| c.try_begin_sync(folder_id, force, now))
            .unwrap_or(false);
        acquired.then(|| Self {
            coord: Arc::clone(coord),
            folder_id,
            finished: false,
        })
    }

    fn finish(mut self, succeeded: bool) {
        self.finished = true;
        if let Ok(mut c) = self.coord.lock() {
            c.finish_sync(self.folder_id, succeeded, Instant::now());
        }
    }
}

impl Drop for FolderSyncGuard {
    fn drop(&mut self) {
        if !self.finished {
            if let Ok(mut c) = self.coord.lock() {
                c.finish_sync(self.folder_id, false, Instant::now());
            }
        }
    }
}

fn match_special_or_fallback(
    folders: &[FolderSummary],
    configured_path: &str,
    fallback: impl Fn(&FolderSummary) -> bool,
) -> Option<(u32, String)> {
    let custom = configured_path.trim();
    if !custom.is_empty() {
        if let Some(found) = folders.iter().find(|f| f.path.eq_ignore_ascii_case(custom)) {
            return Some((found.id, found.path.clone()));
        }
    }
    folders
        .iter()
        .find(|f| fallback(f))
        .map(|f| (f.id, f.path.clone()))
}

/// 按统一视图角色与账号自定义特殊文件夹配置解析对应的本地文件夹 `(folder_id, folder_path)`。
pub(crate) fn resolve_account_role_folder(
    account: &AccountConfig,
    folders: &[FolderSummary],
    view: Option<UnifiedView>,
) -> Option<(u32, String)> {
    match view {
        None | Some(UnifiedView::Unread) => folders
            .iter()
            .find(|f| f.path.eq_ignore_ascii_case("INBOX"))
            .or_else(|| {
                folders
                    .iter()
                    .find(|f| f.name.eq_ignore_ascii_case("INBOX") || f.name == "收件箱")
            })
            .map(|f| (f.id, f.path.clone())),
        Some(UnifiedView::Sent) => {
            match_special_or_fallback(folders, &account.special_folders.sent, |f| {
                f.name == "已发送" || f.path.to_ascii_uppercase().contains("SENT")
            })
        }
        Some(UnifiedView::Trash) => {
            match_special_or_fallback(folders, &account.special_folders.trash, |f| {
                let upper = f.path.to_ascii_uppercase();
                f.name == "已删除" || upper.contains("TRASH") || upper.contains("DELETED")
            })
        }
        Some(UnifiedView::Junk) => {
            match_special_or_fallback(folders, &account.special_folders.junk, |f| {
                let upper = f.path.to_ascii_uppercase();
                f.name == "垃圾邮件" || upper.contains("JUNK") || upper.contains("SPAM")
            })
        }
        Some(UnifiedView::Archive) => {
            match_special_or_fallback(folders, &account.special_folders.archive, |f| {
                f.name == "归档" || f.path.to_ascii_uppercase().contains("ARCHIVE")
            })
        }
        Some(UnifiedView::Starred | UnifiedView::Snoozed) => None,
    }
}

/// 收集统一视图需要按需同步的账号目标列表 `(account_id, folder_id, folder_path)`。
fn resolve_unified_sync_targets(
    accounts: &[AccountConfig],
    folders_for_account: impl Fn(u32) -> Vec<FolderSummary>,
    view: Option<UnifiedView>,
) -> Vec<(u32, u32, String)> {
    if matches!(view, Some(UnifiedView::Starred | UnifiedView::Snoozed)) {
        return Vec::new();
    }
    accounts
        .iter()
        .filter(|acc| is_unified_scope_account(acc))
        .filter_map(|acc| {
            let folders = folders_for_account(acc.id);
            resolve_account_role_folder(acc, &folders, view)
                .map(|(folder_id, folder_path)| (acc.id, folder_id, folder_path))
        })
        .collect()
}

/// 解析移动/删除目标文件夹在本地缓存中的 `folder_id`（兼容 Graph well-known 名称）。
fn resolve_move_dest_folder_id(
    folders: &[FolderSummary],
    account: &AccountConfig,
    dest_path: &str,
    target_hint: Option<UnifiedView>,
) -> Option<u32> {
    let trimmed = dest_path.trim();
    if !trimmed.is_empty() {
        if let Some(found) = folders
            .iter()
            .find(|f| f.path.eq_ignore_ascii_case(trimmed))
        {
            return Some(found.id);
        }
    }
    let fallback_role = if trimmed.eq_ignore_ascii_case("deleteditems") {
        Some(UnifiedView::Trash)
    } else if trimmed.eq_ignore_ascii_case("junkemail") {
        Some(UnifiedView::Junk)
    } else {
        target_hint
    };
    fallback_role
        .and_then(|role| resolve_account_role_folder(account, folders, Some(role)))
        .map(|(id, _)| id)
}

struct SyncFolderJob {
    account_id: u32,
    folder_id: u32,
    folder_path: String,
    user_initiated: bool,
    force: bool,
}

/// 可改派到后台执行的任务：历史索引与账号 / 文件夹同步。
enum BackgroundJob {
    Backfill,
    SyncAllAccounts {
        user_initiated: bool,
    },
    SyncAccount {
        account_id: u32,
        user_initiated: bool,
    },
    SyncFolder(Box<SyncFolderJob>),
    SyncUnifiedView {
        view: Option<UnifiedView>,
    },
}

impl BackgroundJob {
    fn from_request(req: &MailRequest) -> Option<Self> {
        match req {
            MailRequest::BackfillHistoryBatch => Some(Self::Backfill),
            MailRequest::SyncAllAccounts { user_initiated } => Some(Self::SyncAllAccounts {
                user_initiated: *user_initiated,
            }),
            MailRequest::SyncAccount {
                account_id,
                user_initiated,
            } => Some(Self::SyncAccount {
                account_id: *account_id,
                user_initiated: *user_initiated,
            }),
            MailRequest::SyncFolder {
                account_id,
                folder_id,
                folder_path,
                user_initiated,
            } => Some(Self::SyncFolder(Box::new(SyncFolderJob {
                account_id: *account_id,
                folder_id: *folder_id,
                folder_path: folder_path.clone(),
                user_initiated: *user_initiated,
                force: *user_initiated,
            }))),
            MailRequest::SyncUnifiedView { view } => Some(Self::SyncUnifiedView { view: *view }),
            _ => None,
        }
    }

    async fn run(
        self,
        data_dir: &Path,
        tokens: &SharedTokenCache,
        backfill: Arc<tokio::sync::Mutex<BackfillIndexState>>,
        bg_cache: &CacheHandle,
        sync_coord: &Arc<std::sync::Mutex<FolderSyncCoordinator>>,
        evt_tx: &EventSender,
    ) {
        let accounts = load_accounts_async(data_dir).await.unwrap_or_default();
        let accounts_for_reg = accounts.clone();
        if let Err(e) = bg_cache
            .run(move |cache| {
                let _ = cache.sync_account_registry(&accounts_for_reg);
                cache.set_own_emails(accounts_for_reg.iter().map(|a| a.email.clone()).collect());
                Ok(())
            })
            .await
        {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: e,
            });
            if matches!(&self, Self::Backfill) {
                let _ = evt_tx.send(WorkerEvent::BackfillHistoryBatchDone {
                    folder_id: 0,
                    fetched_count: 0,
                    body_only: false,
                    has_more_remote: false,
                });
            }
            return;
        }
        match self {
            Self::Backfill => {
                let mut state = backfill.lock().await;
                backfill_history_batch_inner(data_dir, bg_cache, tokens, &mut state, evt_tx).await;
            }
            Self::SyncAllAccounts { user_initiated } => {
                for acc in accounts.into_iter().filter(|a| a.enabled) {
                    sync_account_inner(
                        data_dir,
                        bg_cache,
                        tokens,
                        acc.id,
                        user_initiated,
                        Some(sync_coord),
                        evt_tx,
                    )
                    .await;
                }
                let page_size = pref_page_size_async(data_dir).await;
                let allowed = unified_account_ids_async(data_dir).await;
                if let Ok(page) = bg_cache
                    .run(move |cache| {
                        cache.list_unified_inbox_for_accounts(
                            &allowed,
                            "",
                            QuickFilterSet::default(),
                            MessageSort::DateNewest,
                            0,
                            page_size,
                        )
                    })
                    .await
                {
                    let _ = evt_tx.send(WorkerEvent::MessagesPageLoaded {
                        request_id: 0,
                        page,
                    });
                }
            }
            Self::SyncAccount {
                account_id,
                user_initiated,
            } => {
                sync_account_inner(
                    data_dir,
                    bg_cache,
                    tokens,
                    account_id,
                    user_initiated,
                    Some(sync_coord),
                    evt_tx,
                )
                .await;
            }
            Self::SyncFolder(job) => {
                let SyncFolderJob {
                    account_id,
                    folder_id,
                    folder_path,
                    user_initiated,
                    force,
                } = *job;
                let Some(guard) =
                    FolderSyncGuard::try_acquire(sync_coord, folder_id, force, Instant::now())
                else {
                    return;
                };
                let Ok(account) = load_account_config_async(data_dir, account_id).await else {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: format!("账号 #{account_id} 未找到配置"),
                    });
                    return;
                };
                let page_size = pref_page_size_async(data_dir).await;
                let res = sync_folder_inner(
                    data_dir,
                    bg_cache,
                    tokens,
                    &account,
                    folder_id,
                    &folder_path,
                    page_size,
                    user_initiated,
                    evt_tx,
                )
                .await;
                guard.finish(res.is_ok());
                if res.is_ok() {
                    // 审计第 20 项：单文件夹同步成功同样触发 CardDAV 自动同步（带冷却期）。
                    spawn_carddav_auto_sync(data_dir, evt_tx);
                    let _ = evt_tx.send(WorkerEvent::AccountSyncFinished {
                        account_id,
                        user_initiated,
                        failed_folders: Vec::new(),
                    });
                }
            }
            Self::SyncUnifiedView { view } => {
                let accounts_for_targets = accounts.clone();
                let targets = bg_cache
                    .run(move |cache| {
                        Ok(resolve_unified_sync_targets(
                            &accounts_for_targets,
                            |account_id| cache.list_folders(account_id).unwrap_or_default(),
                            view,
                        ))
                    })
                    .await
                    .unwrap_or_default();
                if targets.is_empty() {
                    return;
                }
                let page_size = pref_page_size_async(data_dir).await;
                let account_map: HashMap<u32, AccountConfig> =
                    accounts.into_iter().map(|a| (a.id, a)).collect();
                for (account_id, folder_id, folder_path) in targets {
                    let Some(account) = account_map.get(&account_id) else {
                        continue;
                    };
                    let Some(guard) =
                        FolderSyncGuard::try_acquire(sync_coord, folder_id, false, Instant::now())
                    else {
                        continue;
                    };
                    let res = sync_folder_inner(
                        data_dir,
                        bg_cache,
                        tokens,
                        account,
                        folder_id,
                        &folder_path,
                        page_size,
                        false,
                        evt_tx,
                    )
                    .await;
                    guard.finish(res.is_ok());
                }
            }
        }
    }
}

/// 后台任务执行环境：以 `CacheHandle`（短锁 `spawn_blocking`）执行 SQLite 读写，
/// 绝不跨异步 `.await` 持有缓存锁，并与交互路径共享同一 Graph/IMAP 令牌缓存。
#[derive(Clone)]
struct BackgroundTasks {
    backfill_gate: Arc<tokio::sync::Semaphore>,
    sync_gate: Arc<tokio::sync::Semaphore>,
    backfill: Arc<tokio::sync::Mutex<BackfillIndexState>>,
    tokens: SharedTokenCache,
    cache: CacheHandle,
    sync_coord: Arc<std::sync::Mutex<FolderSyncCoordinator>>,
    /// 账号级同步防重入（审计第 6 项）：定时轮询与实时推送可能同时到达。
    account_syncs: Arc<std::sync::Mutex<AccountSyncDedupe>>,
    /// 审计第 8 项：按流量计费省流状态（内存标志，由 `SetMeteredNetwork` 请求更新，
    /// 避免每个后台任务都查询系统网络成本）。
    metered_state: Arc<std::sync::Mutex<MeteredNetworkState>>,
    tasks: TaskRegistry,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    data_dir: PathBuf,
    evt_tx: EventSender,
}

/// 审计第 8 项：计费省流状态的 worker 侧内存快照。
#[derive(Clone, Copy, Debug, Default)]
struct MeteredNetworkState {
    /// 偏好「按流量计费连接省流」总开关（`metered_save_data`）。
    pref_enabled: bool,
    /// 系统网络是否被判定为按流量计费（未知状态由前端归一化为 `false`）。
    network_metered: bool,
}

impl MeteredNetworkState {
    /// 后台历史索引批次当前是否允许执行（显式同步等任务不受影响）。
    fn backfill_allowed(self) -> bool {
        crate::background_task_allowed(
            self.pref_enabled,
            self.network_metered,
            crate::TaskSource::Background,
        )
    }
}

impl BackgroundTasks {
    fn new(
        data_dir: PathBuf,
        tokens: SharedTokenCache,
        tasks: TaskRegistry,
        shutdown_rx: tokio::sync::watch::Receiver<bool>,
        evt_tx: EventSender,
    ) -> Self {
        Self {
            backfill_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            sync_gate: Arc::new(tokio::sync::Semaphore::new(2)),
            backfill: Arc::new(tokio::sync::Mutex::new(BackfillIndexState::default())),
            tokens,
            cache: CacheHandle::new(data_dir.clone(), None),
            sync_coord: Arc::new(std::sync::Mutex::new(FolderSyncCoordinator::default())),
            account_syncs: Arc::new(std::sync::Mutex::new(AccountSyncDedupe::default())),
            metered_state: Arc::new(std::sync::Mutex::new(MeteredNetworkState::default())),
            tasks,
            shutdown_rx,
            data_dir,
            evt_tx,
        }
    }

    /// 审计第 8 项：更新计费省流状态（`SetMeteredNetwork` 请求入口）。
    fn set_metered_state(&self, pref_enabled: bool, network_metered: bool) {
        if let Ok(mut state) = self.metered_state.lock() {
            state.pref_enabled = pref_enabled;
            state.network_metered = network_metered;
        }
    }

    fn mark_folder_dirty(&self, folder_id: u32) {
        if let Ok(mut coord) = self.sync_coord.lock() {
            coord.mark_dirty(folder_id);
        }
    }

    fn record_folder_synced(&self, folder_id: u32) {
        if let Ok(mut coord) = self.sync_coord.lock() {
            coord.record_external_sync(folder_id, Instant::now());
        }
    }

    fn clear_sync_coord(&self) {
        if let Ok(mut coord) = self.sync_coord.lock() {
            coord.clear();
        }
        if let Ok(mut dedupe) = self.account_syncs.lock() {
            dedupe.clear();
        }
    }

    fn schedule_sent_sync(
        &self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        delay: Option<Duration>,
    ) {
        self.mark_folder_dirty(folder_id);
        let gate = Arc::clone(&self.sync_gate);
        let backfill = Arc::clone(&self.backfill);
        let tokens = self.tokens.clone();
        let bg_cache = self.cache.clone();
        let sync_coord = Arc::clone(&self.sync_coord);
        let data_dir = self.data_dir.clone();
        let evt_tx = self.evt_tx.clone();
        let mut shutdown_rx = self.shutdown_rx.clone();
        self.tasks.spawn(async move {
            if let Some(d) = delay {
                tokio::select! {
                    _ = tokio::time::sleep(d) => {}
                    _ = shutdown_rx.changed() => return,
                }
            }
            if *shutdown_rx.borrow() {
                return;
            }
            let Ok(_permit) = gate.acquire_owned().await else {
                return;
            };
            BackgroundJob::SyncFolder(Box::new(SyncFolderJob {
                account_id,
                folder_id,
                folder_path,
                user_initiated: false,
                force: true,
            }))
            .run(
                &data_dir,
                &tokens,
                backfill,
                &bg_cache,
                &sync_coord,
                &evt_tx,
            )
            .await;
        });
    }

    async fn checkpoint_and_close_cache(&self, bump_gen: bool, mark_closed: bool) {
        self.cache.checkpoint_and_close(bump_gen, mark_closed).await;
    }

    async fn allow_reopen_cache(&self) {
        self.cache.allow_reopen().await;
    }

    async fn drain_and_close_cache(&self) -> Vec<tokio::sync::SemaphorePermit<'_>> {
        let mut permits = Vec::new();
        if let Ok(p) = self.backfill_gate.acquire().await {
            permits.push(p);
        }
        if let Ok(p) = self.sync_gate.acquire_many(2).await {
            permits.push(p);
        }
        self.cache.checkpoint_and_close(true, true).await;
        self.clear_sync_coord();
        permits
    }

    /// 后台请求在此改派到独立任务并返回 true（调用方跳过交互队列）。
    fn dispatch_if_background(&self, req: &MailRequest) -> bool {
        let Some(job) = BackgroundJob::from_request(req) else {
            return false;
        };
        // 审计第 8 项：计费网络省流时屏蔽后台历史索引批次（显式同步不受影响）。
        // 被屏蔽时回发空完成事件，避免前端 in_flight 标志永久卡住；恢复非计费后由前端续排新批次。
        let is_backfill = matches!(job, BackgroundJob::Backfill);
        if is_backfill {
            let allowed = self
                .metered_state
                .lock()
                .map(|state| state.backfill_allowed())
                .unwrap_or(true);
            if !allowed {
                let _ = self.evt_tx.send(WorkerEvent::BackfillHistoryBatchDone {
                    folder_id: 0,
                    fetched_count: 0,
                    body_only: false,
                    has_more_remote: false,
                });
                return true;
            }
        }
        // 账号级防重入：自动同步（定时轮询 / 推送）在同一账号已有任务时合并掉；
        // 使用 RAII 守卫保证即使队列关闭或任务 panic 也能正确递减计数。
        let account_guard = match &job {
            BackgroundJob::SyncAccount {
                account_id,
                user_initiated,
            } => match AccountSyncGuard::try_acquire(
                &self.account_syncs,
                *account_id,
                !*user_initiated,
            ) {
                Some(guard) => Some(guard),
                None => return true,
            },
            _ => None,
        };
        let gate = if is_backfill {
            Arc::clone(&self.backfill_gate)
        } else {
            Arc::clone(&self.sync_gate)
        };
        let backfill = Arc::clone(&self.backfill);
        let tokens = self.tokens.clone();
        let bg_cache = self.cache.clone();
        let sync_coord = Arc::clone(&self.sync_coord);
        let data_dir = self.data_dir.clone();
        let evt_tx = self.evt_tx.clone();
        let shutdown_rx = self.shutdown_rx.clone();
        self.tasks.spawn(async move {
            let _account_guard = account_guard;
            if *shutdown_rx.borrow() {
                return;
            }
            let Ok(_permit) = gate.acquire_owned().await else {
                return;
            };
            if *shutdown_rx.borrow() {
                return;
            }
            job.run(
                &data_dir,
                &tokens,
                backfill,
                &bg_cache,
                &sync_coord,
                &evt_tx,
            )
            .await;
        });
        true
    }
}

fn wake_due_snoozed_messages(cache: &mut CacheStore, evt_tx: &EventSender) {
    let now_ts = chrono::Utc::now().timestamp();
    if let Ok(woken) = cache.wake_due_snoozed(now_ts) {
        for (message_id, account_id, _subject) in woken {
            let _ = evt_tx.send(WorkerEvent::MessageSnoozed {
                account_id,
                message_id,
                until_ts: 0,
            });
        }
    }
}

/// Spawn or replace a background IMAP IDLE push watcher for `account`.
/// Supports both standard Password IMAP (163, 126, QQ, Gmail, iCloud, Exmail, Aliyun, etc.)
/// and Microsoft Outlook OAuth2 accounts (via `XOAUTH2` on `outlook.office365.com:993`).
/// For Microsoft OAuth2 accounts whose older refresh token has not yet been granted
/// `IMAP.AccessAsUser.All`, automatically falls back to a lightweight 20-second Graph inbox
/// unread/total check so push-like responsiveness works immediately without re-login.
fn spawn_account_idle_watcher(
    watchers: &mut IdleWatchers,
    data_dir: PathBuf,
    tokens: SharedTokenCache,
    account: AccountConfig,
    internal_tx: tokio::sync::mpsc::Sender<InternalCmd>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    if let Some(old) = watchers.remove(&account.id) {
        old.abort();
    }
    let account_id = account.id;
    let handle = tokio::spawn(async move {
        run_account_push_watcher(data_dir, tokens, account, internal_tx, shutdown_rx).await;
    });
    watchers.insert(account_id, handle);
}

fn stop_account_idle_watcher(watchers: &mut IdleWatchers, account_id: u32) {
    if let Some(old) = watchers.remove(&account_id) {
        old.abort();
    }
}

/// 账号是否在统一视图范围内：已启用且加入统一收件箱。任务四起统一视图的
/// 列表、未读数、历史可用性与后台索引都以此为账号范围。
fn is_unified_scope_account(acc: &AccountConfig) -> bool {
    acc.enabled && acc.in_unified
}

/// Microsoft OAuth 返回身份的归属判定结果（任务二：先用邮箱核对账号身份再换绑）。
#[derive(Debug, PartialEq, Eq)]
enum OAuthAccountMatch {
    /// 返回邮箱与账号身份一致：绑定到该账号 ID，更新令牌与配置。
    Bind(u32),
    /// 返回邮箱与正在编辑的原账号不一致：保留原账号、凭据与缓存完全不动。
    Rejected,
}

/// 判定 OAuth 授权返回的邮箱应绑定到哪个账号：
/// - 重新授权（`editing_account_id` 有值）：仅当返回邮箱与原账号一致（忽略大小写）
///   时更新原账号，否则拒绝换绑（无论该邮箱是否命中其他已有账号）。
/// - 添加账号流程（`editing_account_id` 为空）：返回邮箱命中已有账号时视为重复
///   添加并报错（不静默覆盖已有账号），否则分配新账号 ID。
fn resolve_oauth_account_match(
    editing_account_id: Option<u32>,
    existing: &[AccountConfig],
    returned_email: &str,
) -> Result<OAuthAccountMatch, String> {
    match editing_account_id {
        Some(edit_id) => {
            let same_as_editing = existing
                .iter()
                .find(|a| a.id == edit_id)
                .is_some_and(|a| a.email.eq_ignore_ascii_case(returned_email));
            if same_as_editing {
                Ok(OAuthAccountMatch::Bind(edit_id))
            } else {
                Ok(OAuthAccountMatch::Rejected)
            }
        }
        None => {
            if existing
                .iter()
                .any(|a| a.email.eq_ignore_ascii_case(returned_email))
            {
                return Err(format!("Account {returned_email} already exists"));
            }
            Ok(OAuthAccountMatch::Bind(config::next_account_id(existing)))
        }
    }
}

fn needs_target_credential_check(account: &AccountConfig, existing: &[AccountConfig]) -> bool {
    existing
        .iter()
        .find(|old| old.id == account.id)
        .is_none_or(|old| {
            secrets::normalize_credential_email(&old.email)
                != secrets::normalize_credential_email(&account.email)
        })
}

fn check_new_account_credential_conflict(
    account: &AccountConfig,
    is_new: bool,
) -> Result<(), String> {
    if is_new && secrets::has_conflicting_bound_credentials(account)? {
        return Err(
            "该邮箱在本机存在已绑定其他服务器或客户端的凭据，请先清理冲突凭据后再添加".to_string(),
        );
    }
    Ok(())
}

async fn refresh_account_watcher(
    watchers: &mut IdleWatchers,
    data_dir: &std::path::Path,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    internal_tx: &tokio::sync::mpsc::Sender<InternalCmd>,
    shutdown_rx: &tokio::sync::watch::Receiver<bool>,
) {
    let global_push = load_preferences_async(data_dir)
        .await
        .map(|p| p.push_enabled)
        .unwrap_or(true);
    if account.enabled && account.effective_push(global_push) {
        spawn_account_idle_watcher(
            watchers,
            data_dir.to_path_buf(),
            tokens.clone(),
            account.clone(),
            internal_tx.clone(),
            shutdown_rx.clone(),
        );
    } else {
        stop_account_idle_watcher(watchers, account.id);
    }
}

fn is_http_auth_error(err: &str) -> bool {
    err.contains("HTTP 401") || err.to_ascii_lowercase().contains("unauthorized")
}

fn is_imap_auth_error(err: &str) -> bool {
    let upper = err.to_ascii_uppercase();
    err.contains("认证失败")
        || upper.contains("AUTHENTICATIONFAILED")
        || upper.contains("HTTP 401")
        || upper.contains("INVALID CREDENTIALS")
}

async fn sleep_or_shutdown(
    duration: Duration,
    shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    if *shutdown_rx.borrow() {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => !*shutdown_rx.borrow(),
        _ = shutdown_rx.changed() => false,
    }
}

async fn run_account_push_watcher(
    data_dir: PathBuf,
    tokens: SharedTokenCache,
    account: AccountConfig,
    internal_tx: tokio::sync::mpsc::Sender<InternalCmd>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    // Brief initial delay so startup sync finishes first without competing for connections.
    if !sleep_or_shutdown(Duration::from_secs(5), &mut shutdown_rx).await {
        return;
    }

    let mut backoff = Duration::from_secs(15);

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        match account.auth_backend {
            AuthBackend::Password => {
                let Ok(sec) = load_account_secrets_async(&data_dir, &account).await else {
                    if !sleep_or_shutdown(Duration::from_secs(60), &mut shutdown_rx).await {
                        break;
                    }
                    continue;
                };
                let conn_res = tokio::select! {
                    res = imap_client::connect_imap_password(&account, &sec.imap_password) => res,
                    _ = shutdown_rx.changed() => break,
                };
                match conn_res {
                    Ok(session) => {
                        let connected_at = Instant::now();
                        let tx = internal_tx.clone();
                        let aid = account.id;
                        tokio::select! {
                            _ = imap_client::run_idle_inbox_session(session, "INBOX", move || {
                                let _ = tx.try_send(InternalCmd::TriggerAutoSync { account_id: aid });
                            }) => {}
                            _ = shutdown_rx.changed() => break,
                        }
                        if connected_at.elapsed() >= Duration::from_secs(60) {
                            backoff = Duration::from_secs(15);
                        }
                    }
                    Err(_) => {
                        if !sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                            break;
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(300));
                        continue;
                    }
                }
            }
            AuthBackend::MicrosoftGraphOAuth2 => {
                // 1. Try to obtain an Exchange Online IMAP token from the shared token cache
                //    so we can use genuine IMAP IDLE push on outlook.office365.com:993.
                let imap_token = match tokens.ensure_imap_token(&account).await {
                    Ok(tok) => Some(tok),
                    Err(_) => {
                        let dir_cl = data_dir.clone();
                        let acc_cl = account.clone();
                        let missing_rt = tokio::task::spawn_blocking(move || {
                            secrets::load_bound_oauth_token_in(&dir_cl, &acc_cl).is_err()
                        })
                        .await
                        .unwrap_or(true);
                        if missing_rt {
                            if !sleep_or_shutdown(Duration::from_secs(60), &mut shutdown_rx).await {
                                break;
                            }
                            continue;
                        }
                        None
                    }
                };

                if let Some(token) = imap_token {
                    let conn_res = tokio::select! {
                        res = imap_client::connect_imap_xoauth2(&account, &token) => res,
                        _ = shutdown_rx.changed() => break,
                    };
                    match conn_res {
                        Ok(session) => {
                            let connected_at = Instant::now();
                            let tx = internal_tx.clone();
                            let aid = account.id;
                            tokio::select! {
                                _ = imap_client::run_idle_inbox_session(session, "INBOX", move || {
                                    let _ = tx.try_send(InternalCmd::TriggerAutoSync { account_id: aid });
                                }) => {}
                                _ = shutdown_rx.changed() => break,
                            }
                            if connected_at.elapsed() >= Duration::from_secs(60) {
                                backoff = Duration::from_secs(15);
                                if !sleep_or_shutdown(Duration::from_secs(5), &mut shutdown_rx)
                                    .await
                                {
                                    break;
                                }
                            } else {
                                if !sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                                    break;
                                }
                                backoff = (backoff * 2).min(Duration::from_secs(300));
                            }
                            continue;
                        }
                        Err(e) => {
                            if is_imap_auth_error(&e) {
                                tokens.invalidate_imap_token(account.id).await;
                            }
                        }
                    }
                }

                // 2. Fallback when an older refresh token has not yet been re-authorized with
                //    IMAP.AccessAsUser.All (or tenant blocks IMAP): lightweight 20-second Graph
                //    inbox unread/total pulse check; only triggers full sync when counts change.
                run_graph_fast_poll_fallback(&tokens, &account, &internal_tx, &mut shutdown_rx)
                    .await;
            }
        }

        if !sleep_or_shutdown(backoff, &mut shutdown_rx).await {
            break;
        }
        backoff = (backoff * 2).min(Duration::from_secs(300));
    }
}

async fn run_graph_fast_poll_fallback(
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    internal_tx: &tokio::sync::mpsc::Sender<InternalCmd>,
    shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
) {
    let mut last_inbox_sig: Option<(u32, usize)> = None;

    // Run for 10 minutes before re-checking whether the user re-authorized IMAP IDLE.
    for _ in 0..30 {
        if !sleep_or_shutdown(Duration::from_secs(20), shutdown_rx).await {
            return;
        }

        let Ok(token) = tokens.ensure_graph_token(account).await else {
            return;
        };

        let tok_for_call = token.clone();
        let sig = match tokio::task::spawn_blocking(move || {
            graph_client::fetch_inbox_counts(&tok_for_call)
        })
        .await
        {
            Ok(Ok(sig)) => sig,
            Ok(Err(e)) => {
                if is_http_auth_error(&e) {
                    tokens.invalidate_graph_token(account.id).await;
                }
                continue;
            }
            Err(_) => continue,
        };

        if let Some(prev) = last_inbox_sig {
            if sig != prev {
                let _ = internal_tx.try_send(InternalCmd::TriggerAutoSync {
                    account_id: account.id,
                });
            }
        }
        last_inbox_sig = Some(sig);
    }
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
                handle_load_message_body(&ctx, account_id, message_id).await;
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
        } => {
            dispatch_local_write(
                ctx,
                LocalWriteCmd::SendDraft {
                    account_id,
                    draft: Box::new(draft),
                    local_draft_id,
                    undo_token,
                    timing,
                },
            );
        }

        MailRequest::RetryOutboxItem {
            account_id,
            outbox_id,
        } => {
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
            match ctx
                .main_cache
                .run(move |cache| {
                    let deleted = cache.delete_queued_outbox(outbox_id)?;
                    let items = if deleted {
                        cache.list_outbox(account_id).ok()
                    } else {
                        None
                    };
                    Ok(items)
                })
                .await
            {
                Ok(Some(items)) => {
                    let _ = evt_tx.send(WorkerEvent::OutboxUpdated { account_id, items });
                }
                Ok(None) => {}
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
            let _ = ctx
                .main_cache
                .run(move |cache| {
                    handle_undo_outbox_item(cache, account_id, outbox_id, token, &evt_cl);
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
                    let remote_id = if account.auth_backend == AuthBackend::MicrosoftGraphOAuth2 {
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
                    let remote_id = if account.auth_backend == AuthBackend::MicrosoftGraphOAuth2 {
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

async fn handle_verify_account(
    ctx: &WorkerContext,
    config: AccountConfig,
    imap_password: String,
    smtp_password: Option<String>,
) {
    let dir = ctx.data_dir.clone();
    let cfg_cl = config.clone();
    let prep = tokio::task::spawn_blocking(move || {
        if let Err(message) = config::validate_shared_credential_endpoint(&dir, &cfg_cl) {
            return Ok(Err((true, message)));
        }
        if cfg_cl.auth_backend != AuthBackend::Password {
            return Ok(Err((
                false,
                "当前账号使用 OAuth2 浏览器授权，无需测试 IMAP/SMTP 密码".to_string(),
            )));
        }
        let stored = if imap_password.is_empty()
            || (cfg_cl.smtp_separate_credentials
                && smtp_password.as_deref().is_none_or(str::is_empty))
        {
            load_account_config(&dir, cfg_cl.id)
                .ok()
                .filter(|old| config::same_credential_endpoint(old, &cfg_cl))
                .and_then(|_| secrets::load_account_secrets_for_config_in(&dir, &cfg_cl).ok())
        } else {
            None
        };
        let effective_imap = if imap_password.is_empty() {
            stored
                .as_ref()
                .map(|s| s.imap_password.clone())
                .unwrap_or_default()
        } else {
            imap_password
        };
        if effective_imap.is_empty() {
            return Ok(Err((true, "请输入密码或客户端授权码".to_string())));
        }
        let effective_smtp = if cfg_cl.smtp_separate_credentials {
            let raw = smtp_password
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    stored
                        .as_ref()
                        .and_then(|s| s.smtp_password.clone())
                        .filter(|s| !s.is_empty())
                });
            let Some(pwd) = raw else {
                return Ok(Err((
                    true,
                    "启用独立 SMTP 凭据时请输入 SMTP 密码或授权码".to_string(),
                )));
            };
            pwd
        } else {
            effective_imap.clone()
        };
        Ok::<_, String>(Ok((effective_imap, effective_smtp)))
    })
    .await
    .unwrap_or_else(|e| Err(format!("账号校验准备任务异常: {e}")));

    let (effective_imap, effective_smtp) = match prep {
        Ok(Ok(pair)) => pair,
        Ok(Err((is_err, message))) => {
            let _ = ctx.evt_tx.send(WorkerEvent::AccountVerified {
                ok: !is_err,
                message,
            });
            return;
        }
        Err(message) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::AccountVerified { ok: false, message });
            return;
        }
    };

    let (imap_res, smtp_res) = tokio::join!(
        imap_client::verify_login(&config, &effective_imap),
        smtp_client::verify_login(&config, &effective_smtp),
    );
    match (imap_res, smtp_res) {
        (Ok(()), Ok(())) => {
            let _ = ctx.evt_tx.send(WorkerEvent::AccountVerified {
                ok: true,
                message: "IMAP 与 SMTP 验证均通过".to_string(),
            });
        }
        (Err(e), _) | (_, Err(e)) => {
            let _ = ctx.evt_tx.send(WorkerEvent::AccountVerified {
                ok: false,
                message: e,
            });
        }
    }
}

async fn handle_save_and_sync_account(
    ctx: &WorkerContext,
    config: AccountConfig,
    imap_password: String,
    smtp_password: Option<String>,
) {
    let dir = ctx.data_dir.clone();
    let cfg_cl = config.clone();
    let save_res = tokio::task::spawn_blocking(move || {
        config::validate_shared_credential_endpoint(&dir, &cfg_cl).map_err(|m| (false, m))?;
        let existing_accounts = config::load_accounts_in(&dir).map_err(|m| (false, m))?;
        let check_target = needs_target_credential_check(&cfg_cl, &existing_accounts);
        check_new_account_credential_conflict(&cfg_cl, check_target).map_err(|m| (false, m))?;

        if cfg_cl.auth_backend == AuthBackend::Password {
            let stored = if imap_password.is_empty()
                || (cfg_cl.smtp_separate_credentials
                    && smtp_password.as_deref().is_none_or(str::is_empty))
            {
                load_account_config(&dir, cfg_cl.id)
                    .ok()
                    .filter(|old| config::same_credential_endpoint(old, &cfg_cl))
                    .and_then(|_| secrets::load_account_secrets_for_config_in(&dir, &cfg_cl).ok())
            } else {
                None
            };
            let effective_imap = if imap_password.is_empty() {
                stored
                    .as_ref()
                    .map(|s| s.imap_password.clone())
                    .unwrap_or_default()
            } else {
                imap_password
            };
            if effective_imap.is_empty() {
                return Err((true, "请输入密码或客户端授权码".to_string()));
            }
            let effective_smtp = if cfg_cl.smtp_separate_credentials {
                let raw = smtp_password
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        stored
                            .as_ref()
                            .and_then(|s| s.smtp_password.clone())
                            .filter(|s| !s.is_empty())
                    });
                let Some(pwd) = raw else {
                    return Err((
                        true,
                        "启用独立 SMTP 凭据时请输入 SMTP 密码或授权码".to_string(),
                    ));
                };
                Some(pwd)
            } else {
                None
            };
            secrets::save_bound_account_secrets(
                &cfg_cl,
                AccountSecrets {
                    imap_password: effective_imap,
                    smtp_password: effective_smtp,
                },
            )
            .map_err(|e| (false, e))?;
        }
        config::upsert_account_in(&dir, cfg_cl.clone()).map_err(|e| (false, e))?;
        config::register_known_data_dir(&dir);
        let all_accounts = config::load_accounts_in(&dir).ok();
        Ok::<_, (bool, String)>((cfg_cl, all_accounts))
    })
    .await;

    let (saved_cfg, all_accounts) = match save_res {
        Ok(Ok(tuple)) => tuple,
        Ok(Err((emit_verified, message))) => {
            if emit_verified {
                let _ = ctx.evt_tx.send(WorkerEvent::AccountVerified {
                    ok: false,
                    message: message.clone(),
                });
            }
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(config.id),
                message,
            });
            return;
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(config.id),
                message: format!("保存账号配置任务异常: {e}"),
            });
            return;
        }
    };

    if let Some(all_accounts) = all_accounts {
        let _ = ctx
            .main_cache
            .run(move |cache| {
                let _ = cache.sync_account_registry(&all_accounts);
                cache.set_own_emails(all_accounts.iter().map(|a| a.email.clone()).collect());
                Ok(())
            })
            .await;
    }

    let account_id = saved_cfg.id;
    let account_enabled = saved_cfg.enabled;
    ctx.imap_sessions.evict_account(account_id).await;
    let _ = ctx
        .internal_tx
        .try_send(InternalCmd::RefreshWatcher(Box::new(saved_cfg.clone())));
    let _ = ctx
        .evt_tx
        .send(WorkerEvent::AccountSaved { account: saved_cfg });
    if account_enabled {
        sync_account_inner(
            &ctx.data_dir,
            &ctx.main_cache,
            &ctx.tokens,
            account_id,
            true,
            Some(&ctx.background.sync_coord),
            &ctx.evt_tx,
        )
        .await;
    }
    let page_size = pref_page_size_async(&ctx.data_dir).await;
    let allowed = unified_account_ids_async(&ctx.data_dir).await;
    if let Ok(page) = ctx
        .main_cache
        .run(move |cache| {
            cache.list_unified_inbox_for_accounts(
                &allowed,
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                page_size,
            )
        })
        .await
    {
        let _ = ctx.evt_tx.send(WorkerEvent::MessagesPageLoaded {
            request_id: 0,
            page,
        });
    }
}

async fn handle_start_microsoft_oauth(
    ctx: &WorkerContext,
    custom_client_id: String,
    login_hint_email: Option<String>,
    editing_account_id: Option<u32>,
) {
    let evt_tx = &ctx.evt_tx;
    let _ = evt_tx.send(WorkerEvent::Status {
        account_id: None,
        text: "已打开浏览器，请在微软页面完成 Outlook 授权...".to_string(),
    });

    let sign_in = tokio::task::spawn_blocking(move || {
        oauth::run_microsoft_oauth_login(&custom_client_id, login_hint_email.as_deref())
    })
    .await;

    let result = match sign_in {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => {
            let _ = evt_tx.send(WorkerEvent::AccountVerified {
                ok: false,
                message: e.clone(),
            });
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: e,
            });
            return;
        }
        Err(e) => {
            let msg = format!("OAuth2 登录任务异常: {e}");
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: msg,
            });
            return;
        }
    };

    let existing = load_accounts_async(&ctx.data_dir).await.unwrap_or_default();
    let account_id = match resolve_oauth_account_match(editing_account_id, &existing, &result.email)
    {
        Ok(OAuthAccountMatch::Bind(id)) => id,
        Ok(OAuthAccountMatch::Rejected) => {
            let _ = evt_tx.send(WorkerEvent::OAuthRebindRejected {
                account_id: editing_account_id,
                returned_email: result.email.clone(),
            });
            return;
        }
        Err(message) => {
            let _ = evt_tx.send(WorkerEvent::AccountVerified {
                ok: false,
                message: message.clone(),
            });
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message,
            });
            return;
        }
    };

    // 编辑已有账号重新授权：只把新令牌写入 Keyring 与内存令牌缓存。
    if editing_account_id.is_some() {
        let dir = ctx.data_dir.clone();
        let existing_cl = existing.clone();
        let result_email = result.email.clone();
        let result_client_id = result.client_id.clone();
        let refresh_token = result.refresh_token.clone();
        let reauth_res = tokio::task::spawn_blocking(move || {
            if let Some(account) = existing_cl.iter().find(|a| a.id == account_id) {
                config::validate_shared_credential_endpoint(&dir, account)?;
            }
            config::register_known_data_dir(&dir);
            let Some(account) = existing_cl.iter().find(|a| a.id == account_id) else {
                return Err("账号配置不存在，请重新授权".to_string());
            };
            if !account
                .email
                .trim()
                .eq_ignore_ascii_case(result_email.trim())
            {
                return Err("授权邮箱与账号不匹配".to_string());
            }
            let configured_client = if account.oauth_client_id.trim().is_empty() {
                oauth::DEFAULT_MICROSOFT_CLIENT_ID
            } else {
                account.oauth_client_id.trim()
            };
            if configured_client != result_client_id {
                return Err("授权客户端与账号配置不匹配，请保存配置后重新授权".to_string());
            }
            secrets::save_bound_oauth_token(account, refresh_token)?;
            Ok::<_, String>(account.clone())
        })
        .await
        .unwrap_or_else(|e| Err(format!("保存 OAuth 重授权凭据任务异常: {e}")));

        let account = match reauth_res {
            Ok(acc) => acc,
            Err(message) => {
                let _ = evt_tx.send(WorkerEvent::Error {
                    account_id: Some(account_id),
                    message,
                });
                return;
            }
        };
        let expires_at =
            Instant::now() + Duration::from_secs(result.expires_in_secs.saturating_sub(120));
        ctx.tokens
            .insert(&account, result.access_token, expires_at)
            .await;
        let _ = evt_tx.send(WorkerEvent::OAuthReauthorized {
            account_id,
            email: result.email,
        });
        return;
    }

    let prev = existing.iter().find(|a| a.id == account_id);
    let account = AccountConfig {
        id: account_id,
        auth_backend: AuthBackend::MicrosoftGraphOAuth2,
        oauth_client_id: result.client_id,
        display_name: prev
            .map(|p| p.display_name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(result.display_name),
        email: result.email.clone(),
        label: prev.and_then(|p| p.label.clone()),
        enabled: prev.map(|p| p.enabled).unwrap_or(true),
        color: prev.and_then(|p| p.color.clone()),
        emoji: prev.and_then(|p| p.emoji.clone()),
        avatar: prev.and_then(|p| p.avatar.clone()),
        use_brand_avatar: prev.map(|p| p.use_brand_avatar).unwrap_or(true),
        in_unified: prev.map(|p| p.in_unified).unwrap_or(true),
        push_override: prev.and_then(|p| p.push_override),
        imap_host: "outlook.office365.com".to_string(),
        imap_port: 993,
        imap_security: config::SecurityMode::Tls,
        imap_username: result.email.clone(),
        smtp_host: "smtp.office365.com".to_string(),
        smtp_port: 587,
        smtp_security: config::SecurityMode::StartTls,
        smtp_username: result.email,
        smtp_separate_credentials: false,
        signature: prev.map(|p| p.signature.clone()).unwrap_or_default(),
        quota_used_bytes: prev.and_then(|p| p.quota_used_bytes),
        quota_total_bytes: prev.and_then(|p| p.quota_total_bytes),
        aliases: prev.map(|p| p.aliases.clone()).unwrap_or_default(),
        signatures: prev.map(|p| p.signatures.clone()).unwrap_or_default(),
        default_new_signature: prev.and_then(|p| p.default_new_signature),
        default_reply_signature: prev.and_then(|p| p.default_reply_signature),
        special_folders: prev.map(|p| p.special_folders.clone()).unwrap_or_else(|| {
            config::SpecialFoldersConfig {
                server_saves_sent: true,
                ..Default::default()
            }
        }),
        sync_interval_minutes: prev.and_then(|p| p.sync_interval_minutes),
        download_window_days: prev.map(|p| p.download_window_days).unwrap_or(0),
        auto_empty_trash_days: prev.map(|p| p.auto_empty_trash_days).unwrap_or(0),
        auto_empty_junk_days: prev.map(|p| p.auto_empty_junk_days).unwrap_or(0),
        hidden_folders: prev.map(|p| p.hidden_folders.clone()).unwrap_or_default(),
        storage_dir: prev.and_then(|p| p.storage_dir.clone()),
    };
    let is_new = prev.is_none();

    let dir = ctx.data_dir.clone();
    let acc_cl = account.clone();
    let rt = result.refresh_token;
    let save_res = tokio::task::spawn_blocking(move || {
        config::validate_shared_credential_endpoint(&dir, &acc_cl)?;
        check_new_account_credential_conflict(&acc_cl, is_new)?;
        secrets::save_bound_oauth_token(&acc_cl, rt)?;
        config::upsert_account_in(&dir, acc_cl)?;
        config::register_known_data_dir(&dir);
        Ok::<_, String>(config::load_accounts_in(&dir).ok())
    })
    .await
    .unwrap_or_else(|e| Err(format!("保存 OAuth 账号任务异常: {e}")));

    let all_accounts = match save_res {
        Ok(list) => list,
        Err(message) => {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message,
            });
            return;
        }
    };

    if let Some(all_accounts) = all_accounts {
        let _ = ctx
            .main_cache
            .run(move |cache| {
                let _ = cache.sync_account_registry(&all_accounts);
                cache.set_own_emails(all_accounts.iter().map(|a| a.email.clone()).collect());
                Ok(())
            })
            .await;
    }

    let expires_at =
        Instant::now() + Duration::from_secs(result.expires_in_secs.saturating_sub(120));
    ctx.tokens
        .insert(&account, result.access_token, expires_at)
        .await;

    let _ = evt_tx.send(WorkerEvent::AccountVerified {
        ok: true,
        message: "Outlook OAuth2 授权成功，正在同步邮件...".to_string(),
    });
    let account_enabled = account.enabled;
    let _ = ctx
        .internal_tx
        .try_send(InternalCmd::RefreshWatcher(Box::new(account.clone())));
    let _ = evt_tx.send(WorkerEvent::AccountSaved { account });

    if account_enabled {
        let slot = ctx.account_slots.for_key(account_id);
        let _guard = slot.lock().await;
        sync_account_inner(
            &ctx.data_dir,
            &ctx.main_cache,
            &ctx.tokens,
            account_id,
            true,
            Some(&ctx.background.sync_coord),
            evt_tx,
        )
        .await;
    }
    let page_size = pref_page_size_async(&ctx.data_dir).await;
    let allowed = unified_account_ids_async(&ctx.data_dir).await;
    if let Ok(page) = ctx
        .main_cache
        .run(move |cache| {
            cache.list_unified_inbox_for_accounts(
                &allowed,
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                page_size,
            )
        })
        .await
    {
        let _ = evt_tx.send(WorkerEvent::MessagesPageLoaded {
            request_id: 0,
            page,
        });
    }
}

async fn handle_delete_account(ctx: &WorkerContext, account_id: u32) {
    let _ = ctx
        .internal_tx
        .try_send(InternalCmd::StopWatcher { account_id });
    ctx.tokens.remove(account_id).await;
    ctx.imap_sessions.evict_account(account_id).await;
    let dir = ctx.data_dir.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let deleted_email = config::load_accounts_in(&dir)
            .ok()
            .and_then(|accounts| accounts.into_iter().find(|a| a.id == account_id))
            .map(|a| a.email)
            .unwrap_or_default();
        let usage = config::collect_peer_secret_usage(&dir, account_id, &deleted_email);
        let _ = secrets::delete_account_secrets_selective(
            account_id,
            &deleted_email,
            !usage.email_in_use_elsewhere,
            !usage.legacy_id_in_use_by_peer,
        );
        let _ = config::delete_account_in(&dir, account_id);
    })
    .await;

    ctx.background.cache.close_account(account_id).await;
    let page_size = pref_page_size_async(&ctx.data_dir).await;
    let allowed = unified_account_ids_async(&ctx.data_dir).await;
    let res = ctx
        .main_cache
        .run(move |cache| {
            cache.delete_account_data(account_id)?;
            let drafts = cache.list_drafts().ok();
            let tags = cache.list_tags().ok();
            let page = cache
                .list_unified_inbox_for_accounts(
                    &allowed,
                    "",
                    QuickFilterSet::default(),
                    MessageSort::DateNewest,
                    0,
                    page_size,
                )
                .ok();
            Ok((drafts, tags, page))
        })
        .await;
    match res {
        Ok((drafts, tags, page)) => {
            let _ = ctx.evt_tx.send(WorkerEvent::AccountDeleted { account_id });
            if let Some(drafts) = drafts {
                let _ = ctx.evt_tx.send(WorkerEvent::DraftsUpdated { drafts });
            }
            if let Some(tags) = tags {
                let _ = ctx.evt_tx.send(WorkerEvent::TagsLoaded { tags });
            }
            if let Some(page) = page {
                let _ = ctx.evt_tx.send(WorkerEvent::MessagesPageLoaded {
                    request_id: 0,
                    page,
                });
            }
        }
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message,
            });
        }
    }
}

async fn handle_load_all_cached(ctx: &WorkerContext) {
    let accounts = load_accounts_async(&ctx.data_dir).await.unwrap_or_default();
    let page_size = pref_page_size_async(&ctx.data_dir).await;
    let allowed: Vec<u32> = accounts
        .iter()
        .filter(|a| is_unified_scope_account(a))
        .map(|a| a.id)
        .collect();
    let evt_tx = ctx.evt_tx.clone();
    let _ = ctx
        .main_cache
        .run(move |cache| {
            let _ = cache.sync_account_registry(&accounts);
            cache.set_own_emails(accounts.iter().map(|a| a.email.clone()).collect());
            for acc in &accounts {
                if let Ok(folders) = cache.list_folders(acc.id) {
                    let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                        account_id: acc.id,
                        folders,
                    });
                }
                if let Ok(items) = cache.list_outbox(acc.id) {
                    let _ = evt_tx.send(WorkerEvent::OutboxUpdated {
                        account_id: acc.id,
                        items,
                    });
                }
            }
            if let Ok(drafts) = cache.list_drafts() {
                let _ = evt_tx.send(WorkerEvent::DraftsUpdated { drafts });
            }
            if let Ok(tags) = cache.list_tags() {
                let _ = evt_tx.send(WorkerEvent::TagsLoaded { tags });
            }
            if let Ok(page) = cache.list_unified_inbox_for_accounts(
                &allowed,
                "",
                QuickFilterSet::default(),
                MessageSort::DateNewest,
                0,
                page_size,
            ) {
                let _ = evt_tx.send(WorkerEvent::MessagesPageLoaded {
                    request_id: 0,
                    page,
                });
            }
            Ok(())
        })
        .await;
}

async fn handle_load_message_body(ctx: &WorkerContext, account_id: u32, message_id: u32) {
    let newest_first = pref_thread_newest_first_async(&ctx.data_dir).await;
    let Ok(Some((detail, uid, body_loaded))) = ctx
        .main_cache
        .run(move |cache| cache.get_message_detail_ordered(message_id, newest_first))
        .await
    else {
        return;
    };
    if body_loaded {
        let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
        return;
    }
    let Ok(account) = load_account_config_async(&ctx.data_dir, account_id).await else {
        let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
        return;
    };

    let meta_res = ctx
        .main_cache
        .run(move |cache| match account.auth_backend {
            AuthBackend::MicrosoftGraphOAuth2 => Ok((
                cache.get_message_remote_id(message_id).ok().flatten(),
                None,
                None,
            )),
            AuthBackend::Password => {
                let Ok(Some((folder_path, uid_validity))) = cache.folder_meta(detail.folder_id)
                else {
                    return Err("未找到文件夹元数据".to_string());
                };
                Ok((
                    None,
                    Some(folder_path),
                    (uid_validity != 0).then_some(uid_validity),
                ))
            }
        })
        .await;

    let (remote_id_opt, folder_path_opt, expected_uid_validity) = match meta_res {
        Ok((None, None, None)) if account.auth_backend == AuthBackend::MicrosoftGraphOAuth2 => {
            let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
            return;
        }
        Ok(tuple) => tuple,
        Err(_) => return,
    };

    {
        let Ok(mut set) = ctx.in_flight_bodies.lock() else {
            return;
        };
        if !set.insert(message_id) {
            return;
        }
    }
    let _guard = InFlightBodyGuard {
        message_id,
        set: Arc::clone(&ctx.in_flight_bodies),
    };

    let _ = ctx.evt_tx.send(WorkerEvent::Status {
        account_id: Some(account_id),
        text: format!("[{}] 正在获取邮件正文...", account.email),
    });

    let trusted_receivers =
        crate::verify::trusted_receiver_domains(&crate::verify::account_receiver_domains(&account));
    let pgp_decrypt = load_preferences_async(&ctx.data_dir)
        .await
        .map(|prefs| prefs.openpgp_inbound_decrypt)
        .unwrap_or(true);

    let fetch_res = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            let remote_id = remote_id_opt.unwrap_or_default();
            let mut graph_res = match ctx.tokens.ensure_graph_token(&account).await {
                Ok(token) => tokio::task::spawn_blocking(move || {
                    graph_client::fetch_message_body(&token, &remote_id, &trusted_receivers)
                })
                .await
                .unwrap_or_else(|e| Err(format!("Graph 任务异常: {e}"))),
                Err(e) => Err(e),
            };
            if let Ok(ref mut fetched) = graph_res {
                crate::pgp::apply_inbound_with_sender_async(
                    fetched,
                    None,
                    Some(&detail.sender),
                    pgp_decrypt,
                )
                .await;
            }
            graph_res
        }
        AuthBackend::Password => {
            let folder_path = folder_path_opt.unwrap_or_default();
            match load_account_secrets_async(&ctx.data_dir, &account).await {
                Ok(sec) => {
                    imap_client::fetch_message_body(
                        &account,
                        &sec.imap_password,
                        &folder_path,
                        uid,
                        pgp_decrypt,
                        expected_uid_validity,
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
    };

    match fetch_res {
        Ok(fetched) => {
            let db_res = ctx
                .main_cache
                .run(move |c| {
                    c.store_message_body_with_html(
                        message_id,
                        &fetched.body_text,
                        fetched.body_html.as_deref(),
                        &fetched.attachments,
                        fetched.unsubscribe_url.as_deref(),
                        fetched.unsubscribe_one_click,
                        fetched.auth_results.as_deref(),
                        fetched.receipt.as_ref(),
                        fetched.sender_check.as_ref(),
                    )?;
                    if let Some(status) = fetched.pgp_status.as_ref() {
                        c.store_message_pgp_status(message_id, status)?;
                    }
                    c.get_message_detail_ordered(message_id, newest_first)
                })
                .await;

            match db_res {
                Ok(Some((updated, _, _))) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(updated));
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoadFailed {
                        account_id,
                        message_id,
                        message: e,
                    });
                }
            }
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoadFailed {
                account_id,
                message_id,
                message: format!("[{}] {e}", account.email),
            });
        }
    }
}

async fn handle_fetch_raw_message(
    ctx: &WorkerContext,
    account_id: u32,
    message_id: u32,
    uid: u32,
    folder_path: String,
) {
    let Ok(account) = load_account_config_async(&ctx.data_dir, account_id).await else {
        let _ = ctx.evt_tx.send(WorkerEvent::EmlExportFailed {
            account_id,
            message_id,
            message: format!("账号 #{account_id} 未找到配置"),
        });
        return;
    };
    let _ = ctx.evt_tx.send(WorkerEvent::Status {
        account_id: Some(account_id),
        text: format!("[{}] 正在获取邮件原文...", account.email),
    });
    let res = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            match ctx
                .main_cache
                .run(move |cache| cache.get_message_remote_id(message_id))
                .await
            {
                Ok(Some(remote_id)) => match ensure_graph_token(&ctx.tokens, &account).await {
                    Ok(token) => tokio::task::spawn_blocking(move || {
                        graph_client::fetch_raw_message(&token, &remote_id)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Graph 任务异常: {e}"))),
                    Err(e) => Err(e),
                },
                Ok(None) => Err("本地缓存中缺少该邮件的远端 ID，无法导出原文".to_string()),
                Err(e) => Err(e),
            }
        }
        AuthBackend::Password => {
            let fp_cl = folder_path.clone();
            let expected_uid_validity = ctx
                .main_cache
                .run(move |cache| Ok(cached_folder_uid_validity(cache, account_id, &fp_cl)))
                .await
                .ok()
                .flatten();
            match load_account_secrets_async(&ctx.data_dir, &account).await {
                Ok(sec) => {
                    imap_client::fetch_raw_message(
                        &account,
                        &sec.imap_password,
                        &folder_path,
                        uid,
                        expected_uid_validity,
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
    };
    match res {
        Ok(bytes) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::RawMessageFetched { message_id, bytes });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::EmlExportFailed {
                account_id,
                message_id,
                message: format!("[{}] {e}", account.email),
            });
        }
    }
}

async fn handle_mark_folder_all_read(
    ctx: &WorkerContext,
    account_id: u32,
    folder_id: u32,
    folder_path: String,
) {
    let Ok(account) = load_account_config_async(&ctx.data_dir, account_id).await else {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: format!("账号 #{account_id} 未找到配置"),
        });
        return;
    };
    let is_graph = account.auth_backend == AuthBackend::MicrosoftGraphOAuth2;
    let local_res = ctx
        .main_cache
        .run(move |cache| {
            let graph_unread = if is_graph {
                Some(cache.folder_unread_remote_ids(folder_id)?)
            } else {
                None
            };
            let _ = cache.set_folder_all_seen(folder_id);
            let folders = cache.list_folders(account_id).ok();
            Ok((graph_unread, folders))
        })
        .await;
    let (graph_unread, folders) = match local_res {
        Ok(pair) => pair,
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
            return;
        }
    };
    if let Some(folders) = folders {
        let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
            account_id,
            folders,
        });
    }
    let res = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            let unread = graph_unread.unwrap_or_default();
            match ensure_graph_token(&ctx.tokens, &account).await {
                Ok(token) => {
                    let mut last = Ok(());
                    for (_, remote_id) in unread {
                        let token = token.clone();
                        last = tokio::task::spawn_blocking(move || {
                            graph_client::set_seen(&token, &remote_id, true)
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("Graph 任务异常: {e}")));
                        if last.is_err() {
                            break;
                        }
                    }
                    last
                }
                Err(e) => Err(e),
            }
        }
        AuthBackend::Password => match load_account_secrets_async(&ctx.data_dir, &account).await {
            Ok(sec) => {
                imap_client::mark_folder_all_read(&account, &sec.imap_password, &folder_path).await
            }
            Err(e) => Err(e),
        },
    };
    match res {
        Ok(()) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Status {
                account_id: Some(account_id),
                text: format!("[{}] 已将文件夹全部标为已读", account.email),
            });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: format!("[{}] {e}", account.email),
            });
        }
    }
}

async fn handle_empty_folder(
    ctx: &WorkerContext,
    account_id: u32,
    folder_id: u32,
    folder_path: String,
) {
    let Ok(account) = load_account_config_async(&ctx.data_dir, account_id).await else {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: format!("账号 #{account_id} 未找到配置"),
        });
        return;
    };
    if account.auth_backend == AuthBackend::MicrosoftGraphOAuth2 {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: format!(
                "[{}] Graph (Outlook) 账号暂不支持清空文件夹，请在网页端操作",
                account.email
            ),
        });
        return;
    }
    let res = match load_account_secrets_async(&ctx.data_dir, &account).await {
        Ok(sec) => imap_client::empty_folder(&account, &sec.imap_password, &folder_path).await,
        Err(e) => Err(e),
    };
    match res {
        Ok(()) => {
            if let Ok(Some(folders)) = ctx
                .main_cache
                .run(move |cache| {
                    let _ = cache.clear_folder(folder_id);
                    Ok(cache.list_folders(account_id).ok())
                })
                .await
            {
                let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                    account_id,
                    folders,
                });
            }
            let _ = ctx.evt_tx.send(WorkerEvent::Status {
                account_id: Some(account_id),
                text: format!("[{}] 文件夹已清空", account.email),
            });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: format!("[{}] {e}", account.email),
            });
        }
    }
}

async fn handle_fetch_attachment_bytes(ctx: &WorkerContext, attachment_id: u32) {
    match ctx
        .main_cache
        .run(move |cache| cache.get_attachment_record(attachment_id))
        .await
    {
        Ok(Some(AttachmentRecord::Local {
            filename,
            mime_type,
            bytes,
            ..
        })) => {
            let _ = ctx.evt_tx.send(WorkerEvent::AttachmentBytesFetched {
                attachment_id,
                filename,
                mime_type,
                bytes,
            });
        }
        Ok(Some(pending @ AttachmentRecord::PendingRemote { .. })) => {
            match download_and_cache_pending_attachment(
                &ctx.data_dir,
                &ctx.tokens,
                &ctx.main_cache,
                attachment_id,
                pending,
                &ctx.evt_tx,
            )
            .await
            {
                Ok((filename, mime_type, bytes)) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::AttachmentBytesFetched {
                        attachment_id,
                        filename,
                        mime_type,
                        bytes,
                    });
                }
                Err(e) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: e,
                    });
                }
            }
        }
        Ok(None) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: "本地缓存中未找到该附件".to_string(),
            });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: e,
            });
        }
    }
}

async fn handle_undo_message_move(
    ctx: &WorkerContext,
    account_id: u32,
    rfc_message_id: String,
    current_folder_path: String,
    original_folder_path: String,
) {
    let Ok(account) = load_account_config_async(&ctx.data_dir, account_id).await else {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: format!("账号 #{account_id} 未找到配置"),
        });
        return;
    };
    let _ = ctx.evt_tx.send(WorkerEvent::Status {
        account_id: Some(account_id),
        text: format!("[{}] 正在撤销移动，移回原文件夹...", account.email),
    });
    let res = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            let cur = current_folder_path.clone();
            let rfc = rfc_message_id.clone();
            let orig = original_folder_path.clone();
            match ensure_graph_token(&ctx.tokens, &account).await {
                Ok(token) => tokio::task::spawn_blocking(move || {
                    graph_client::undo_move_by_message_id(&token, &cur, &rfc, &orig)
                })
                .await
                .unwrap_or_else(|e| Err(format!("Graph 任务异常: {e}"))),
                Err(e) => Err(e),
            }
        }
        AuthBackend::Password => match load_account_secrets_async(&ctx.data_dir, &account).await {
            Ok(sec) => {
                imap_client::undo_move_by_message_id(
                    &account,
                    &sec.imap_password,
                    &current_folder_path,
                    &rfc_message_id,
                    &original_folder_path,
                )
                .await
            }
            Err(e) => Err(e),
        },
    };
    match res {
        Ok(()) => {
            if let Ok(folders) = ctx
                .main_cache
                .run(move |cache| cache.list_folders(account_id))
                .await
            {
                let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                    account_id,
                    folders: folders.clone(),
                });
                if let Some(folder) = folders.iter().find(|f| f.path == original_folder_path) {
                    let page_size = pref_page_size_async(&ctx.data_dir).await;
                    if sync_folder_inner(
                        &ctx.data_dir,
                        &ctx.main_cache,
                        &ctx.tokens,
                        &account,
                        folder.id,
                        &folder.path.clone(),
                        page_size,
                        false,
                        &ctx.evt_tx,
                    )
                    .await
                    .is_ok()
                    {
                        ctx.background.record_folder_synced(folder.id);
                    }
                }
                if let Some(cur_folder_id) =
                    resolve_move_dest_folder_id(&folders, &account, &current_folder_path, None)
                {
                    ctx.background.mark_folder_dirty(cur_folder_id);
                }
            }
            let _ = ctx.evt_tx.send(WorkerEvent::Status {
                account_id: Some(account_id),
                text: format!("[{}] 已撤销：邮件已移回原文件夹", account.email),
            });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: format!("[{}] {e}", account.email),
            });
        }
    }
}

async fn handle_export_forward_attachments(ctx: &WorkerContext, message_id: u32) {
    let dir = ctx.data_dir.clone();
    let dest_dir_res = tokio::task::spawn_blocking(move || {
        let root = dir.join("forward-attachments");
        if std::fs::create_dir_all(&root).is_err() || !is_plain_directory(&root) {
            return Err("无法创建安全的转发附件目录".to_string());
        }
        let dest_dir = root.join(format!(
            "{}-{}-{}",
            std::process::id(),
            message_id,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        if std::fs::create_dir(&dest_dir).is_err() || !is_plain_directory(&dest_dir) {
            return Err("无法创建安全的转发附件副本目录".to_string());
        }
        Ok(dest_dir)
    })
    .await
    .unwrap_or_else(|e| Err(format!("创建转发目录任务异常: {e}")));

    let dest_dir = match dest_dir_res {
        Ok(d) => d,
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message,
            });
            return;
        }
    };

    let dest_cl = dest_dir.clone();
    let query_res = ctx
        .main_cache
        .run(move |cache| {
            let att_ids = cache
                .list_message_attachment_ids(message_id)
                .map_err(|e| format!("查询转发附件失败: {e}"))?;
            let mut pending: Vec<(u32, AttachmentRecord)> = Vec::new();
            for att_id in att_ids {
                if let Ok(Some(rec @ AttachmentRecord::PendingRemote { .. })) =
                    cache.get_attachment_record(att_id)
                {
                    pending.push((att_id, rec));
                }
            }
            if pending.is_empty() {
                let paths = cache
                    .export_message_attachments(message_id, &dest_cl)
                    .map_err(|e| format!("导出转发附件失败: {e}"))?;
                Ok(Ok(paths))
            } else {
                Ok(Err(pending))
            }
        })
        .await;

    match query_res {
        Ok(Ok(paths)) => {
            let paths = paths
                .into_iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect();
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::ForwardAttachmentsExported { message_id, paths });
        }
        Ok(Err(pending)) => {
            for (att_id, rec) in pending {
                if let Err(e) = download_and_cache_pending_attachment(
                    &ctx.data_dir,
                    &ctx.tokens,
                    &ctx.main_cache,
                    att_id,
                    rec,
                    &ctx.evt_tx,
                )
                .await
                {
                    let _ = ctx.evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: format!("下载转发附件失败: {e}"),
                    });
                    return;
                }
            }
            let exported = ctx
                .main_cache
                .run(move |c| c.export_message_attachments(message_id, &dest_dir))
                .await;
            match exported {
                Ok(paths) => {
                    let paths = paths
                        .into_iter()
                        .map(|p| p.to_string_lossy().to_string())
                        .collect();
                    let _ = ctx
                        .evt_tx
                        .send(WorkerEvent::ForwardAttachmentsExported { message_id, paths });
                }
                Err(e) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: format!("导出转发附件失败: {e}"),
                    });
                }
            }
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: e,
            });
        }
    }
}

async fn handle_save_attachment(ctx: &WorkerContext, attachment_id: u32, dest_path: PathBuf) {
    match ctx
        .main_cache
        .run(move |cache| cache.get_attachment_record(attachment_id))
        .await
    {
        Ok(Some(AttachmentRecord::Local { bytes, .. })) => {
            let dest_cl = dest_path.clone();
            let write_res =
                tokio::task::spawn_blocking(move || write_exported_attachment(&dest_cl, &bytes))
                    .await
                    .unwrap_or_else(|e| Err(std::io::Error::other(format!("写文件任务异常: {e}"))));
            match write_res {
                Ok(()) => {
                    let _ = ctx
                        .evt_tx
                        .send(WorkerEvent::AttachmentSaved { path: dest_path });
                }
                Err(e) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: format!("保存附件失败: {e}"),
                    });
                }
            }
        }
        Ok(Some(pending @ AttachmentRecord::PendingRemote { .. })) => {
            match download_and_cache_pending_attachment(
                &ctx.data_dir,
                &ctx.tokens,
                &ctx.main_cache,
                attachment_id,
                pending,
                &ctx.evt_tx,
            )
            .await
            {
                Ok((_name, _mime, bytes)) => {
                    let dest_cl = dest_path.clone();
                    let write_res = tokio::task::spawn_blocking(move || {
                        write_exported_attachment(&dest_cl, &bytes)
                    })
                    .await
                    .unwrap_or_else(|e| Err(std::io::Error::other(format!("写文件任务异常: {e}"))));
                    match write_res {
                        Ok(()) => {
                            let _ = ctx
                                .evt_tx
                                .send(WorkerEvent::AttachmentSaved { path: dest_path });
                        }
                        Err(e) => {
                            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                                account_id: None,
                                message: format!("保存附件失败: {e}"),
                            });
                        }
                    }
                }
                Err(e) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message: e,
                    });
                }
            }
        }
        Ok(None) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: "本地缓存中未找到该附件".to_string(),
            });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: e,
            });
        }
    }
}

async fn handle_save_all_attachments(
    ctx: &WorkerContext,
    attachment_ids: Vec<u32>,
    dest_dir: PathBuf,
) {
    let dir_cl = dest_dir.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || std::fs::create_dir_all(&dir_cl))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
    {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: None,
            message: format!("创建附件导出目录失败: {e}"),
        });
        return;
    }

    let evt_cl = ctx.evt_tx.clone();
    let Ok(records) = ctx
        .main_cache
        .run(move |cache| {
            let mut records = Vec::with_capacity(attachment_ids.len());
            for att_id in attachment_ids {
                match cache.get_attachment_record(att_id) {
                    Ok(Some(rec)) => records.push((att_id, rec)),
                    Ok(None) => {}
                    Err(e) => {
                        let _ = evt_cl.send(WorkerEvent::Error {
                            account_id: None,
                            message: e,
                        });
                    }
                }
            }
            Ok(records)
        })
        .await
    else {
        return;
    };

    let mut saved_count = 0usize;
    for (att_id, rec) in records {
        let resolved = match rec {
            AttachmentRecord::Local {
                filename, bytes, ..
            } => Ok((filename, bytes)),
            pending @ AttachmentRecord::PendingRemote { .. } => {
                download_and_cache_pending_attachment(
                    &ctx.data_dir,
                    &ctx.tokens,
                    &ctx.main_cache,
                    att_id,
                    pending,
                    &ctx.evt_tx,
                )
                .await
                .map(|(name, _mime, bytes)| (name, bytes))
            }
        };
        match resolved {
            Ok((name, bytes)) => {
                let dir_cl = dest_dir.clone();
                let name_cl = name.clone();
                let write_res = tokio::task::spawn_blocking(move || {
                    let dest_path = crate::cache::unique_attachment_path(&dir_cl, &name_cl);
                    write_exported_attachment(&dest_path, &bytes)
                })
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(format!("写附件任务异常: {e}"))));
                match write_res {
                    Ok(()) => saved_count += 1,
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: None,
                            message: format!("保存附件 {name} 失败: {e}"),
                        });
                    }
                }
            }
            Err(e) => {
                let _ = ctx.evt_tx.send(WorkerEvent::Error {
                    account_id: None,
                    message: e,
                });
            }
        }
    }
    let _ = ctx.evt_tx.send(WorkerEvent::AttachmentsSaved {
        count: saved_count,
        dest_dir,
    });
}

async fn handle_strip_attachment(
    ctx: &WorkerContext,
    account_id: u32,
    message_id: u32,
    attachment_id: u32,
    attachment_name: String,
    size_bytes: usize,
) {
    let Ok(account) = load_account_config_async(&ctx.data_dir, account_id).await else {
        let _ = ctx.evt_tx.send(WorkerEvent::AttachmentStripFailed {
            account_id,
            message_id,
            attachment_id,
            message: format!("账号 #{account_id} 未找到配置"),
        });
        return;
    };
    if account.auth_backend == AuthBackend::MicrosoftGraphOAuth2 {
        let _ = ctx.evt_tx.send(WorkerEvent::AttachmentStripFailed {
            account_id,
            message_id,
            attachment_id,
            message: "Microsoft Graph 账号暂不支持服务端剥离附件".to_string(),
        });
        return;
    }
    let loc_res = ctx
        .main_cache
        .run(move |cache| {
            let loc = cache.get_message_location(message_id)?;
            let Some((folder_path, uid)) = loc else {
                return Ok(None);
            };
            let expected_uid_validity = cached_folder_uid_validity(cache, account_id, &folder_path);
            Ok(Some((folder_path, uid, expected_uid_validity)))
        })
        .await;
    let (folder_path, uid, expected_uid_validity) = match loc_res {
        Ok(Some(t)) => t,
        Ok(None) => {
            let _ = ctx.evt_tx.send(WorkerEvent::AttachmentStripFailed {
                account_id,
                message_id,
                attachment_id,
                message: "本地缓存中未找到该邮件".to_string(),
            });
            return;
        }
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::AttachmentStripFailed {
                account_id,
                message_id,
                attachment_id,
                message,
            });
            return;
        }
    };
    let res = match load_account_secrets_async(&ctx.data_dir, &account).await {
        Ok(sec) => {
            imap_client::strip_imap_attachment(
                &account,
                &sec.imap_password,
                &folder_path,
                uid,
                &attachment_name,
                size_bytes as u64,
                expected_uid_validity,
            )
            .await
        }
        Err(e) => Err(e),
    };
    match res {
        Ok((new_uid, _stripped)) => {
            match ctx
                .main_cache
                .run(move |cache| {
                    cache.delete_attachment_and_update_uid(message_id, attachment_id, new_uid)
                })
                .await
            {
                Ok(attachments) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::AttachmentStripped {
                        account_id,
                        message_id,
                        attachment_id,
                        attachments,
                    });
                    let _ = ctx.evt_tx.send(WorkerEvent::Status {
                        account_id: Some(account_id),
                        text: format!("已从服务器剥离附件：{attachment_name}"),
                    });
                }
                Err(e) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::AttachmentStripFailed {
                        account_id,
                        message_id,
                        attachment_id,
                        message: e,
                    });
                }
            }
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::AttachmentStripFailed {
                account_id,
                message_id,
                attachment_id,
                message: e,
            });
        }
    }
}

async fn handle_set_account_enabled(ctx: &WorkerContext, account_id: u32, enabled: bool) {
    let dir = ctx.data_dir.clone();
    let toggle_res = tokio::task::spawn_blocking(move || {
        let updated = config::set_account_enabled_in(&dir, account_id, enabled)?;
        let accounts = if updated.is_some() {
            config::load_accounts_in(&dir).ok()
        } else {
            None
        };
        Ok::<_, String>((updated, accounts))
    })
    .await
    .unwrap_or_else(|e| Err(format!("切换账号启用状态任务异常: {e}")));

    match toggle_res {
        Ok((Some(updated), accounts)) => {
            if !enabled {
                ctx.imap_sessions.evict_account(account_id).await;
            }
            let _ = ctx
                .internal_tx
                .try_send(InternalCmd::RefreshWatcher(Box::new(updated)));
            if let Some(accounts) = accounts {
                let _ = ctx.evt_tx.send(WorkerEvent::AccountsUpdated { accounts });
            }
            let page_size = pref_page_size_async(&ctx.data_dir).await;
            let allowed = unified_account_ids_async(&ctx.data_dir).await;
            if let Ok(page) = ctx
                .main_cache
                .run(move |cache| {
                    cache.list_unified_inbox_for_accounts(
                        &allowed,
                        "",
                        QuickFilterSet::default(),
                        MessageSort::DateNewest,
                        0,
                        page_size,
                    )
                })
                .await
            {
                let _ = ctx.evt_tx.send(WorkerEvent::MessagesPageLoaded {
                    request_id: 0,
                    page,
                });
            }
            if enabled {
                let now = chrono::Utc::now().timestamp();
                let due = ctx
                    .main_cache
                    .run(move |cache| cache.list_due_queued_ids(Some(account_id), now))
                    .await
                    .unwrap_or_default();
                for (_, outbox_id) in due {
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
                            &ctx_cl.evt_tx,
                        )
                        .await;
                    });
                }
                sync_account_inner(
                    &ctx.data_dir,
                    &ctx.main_cache,
                    &ctx.tokens,
                    account_id,
                    true,
                    Some(&ctx.background.sync_coord),
                    &ctx.evt_tx,
                )
                .await;
                let allowed = unified_account_ids_async(&ctx.data_dir).await;
                if let Ok(page) = ctx
                    .main_cache
                    .run(move |cache| {
                        cache.list_unified_inbox_for_accounts(
                            &allowed,
                            "",
                            QuickFilterSet::default(),
                            MessageSort::DateNewest,
                            0,
                            page_size,
                        )
                    })
                    .await
                {
                    let _ = ctx.evt_tx.send(WorkerEvent::MessagesPageLoaded {
                        request_id: 0,
                        page,
                    });
                }
            }
        }
        Ok((None, _)) => {}
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
        }
    }
}

async fn handle_create_folder(ctx: &WorkerContext, account_id: u32, folder_path: String) {
    let trimmed = folder_path.trim().to_string();
    if trimmed.is_empty() {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: "文件夹名称不能为空".to_string(),
        });
        return;
    }
    let account = match load_account_config_async(&ctx.data_dir, account_id).await {
        Ok(acc) => acc,
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
            return;
        }
    };
    if account.auth_backend == AuthBackend::MicrosoftGraphOAuth2 {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: "Microsoft Graph 账号暂不支持远端新建文件夹".to_string(),
        });
        return;
    }
    let res = match load_account_secrets_async(&ctx.data_dir, &account).await {
        Ok(sec) => imap_client::create_folder(&account, &sec.imap_password, &trimmed).await,
        Err(e) => Err(e),
    };
    match res {
        Ok(()) => {
            if let Ok(sec) = load_account_secrets_async(&ctx.data_dir, &account).await {
                if let Ok(remote) = imap_client::fetch_folders(&account, &sec.imap_password).await {
                    if let Ok(folders) = ctx
                        .main_cache
                        .run(move |cache| cache.sync_folders(account_id, &remote))
                        .await
                    {
                        let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                            account_id,
                            folders,
                        });
                    }
                }
            }
            let _ = ctx.evt_tx.send(WorkerEvent::Status {
                account_id: Some(account_id),
                text: format!("已创建文件夹「{trimmed}」"),
            });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
        }
    }
}

async fn handle_rename_folder(
    ctx: &WorkerContext,
    account_id: u32,
    folder_id: u32,
    old_path: String,
    new_name: String,
) {
    let trimmed = new_name.trim().to_string();
    if trimmed.is_empty() {
        return;
    }
    let account = match load_account_config_async(&ctx.data_dir, account_id).await {
        Ok(acc) => acc,
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
            return;
        }
    };
    if account.auth_backend == AuthBackend::MicrosoftGraphOAuth2 {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: "Microsoft Graph 账号暂不支持远端重命名文件夹".to_string(),
        });
        return;
    }
    let res = match load_account_secrets_async(&ctx.data_dir, &account).await {
        Ok(sec) => {
            imap_client::rename_folder(&account, &sec.imap_password, &old_path, &trimmed).await
        }
        Err(e) => Err(e),
    };
    match res {
        Ok(None) => {}
        Ok(Some((new_path, delimiter))) => {
            let leaf_name = trimmed;
            let leaf_cl = leaf_name.clone();
            match ctx
                .main_cache
                .run(move |cache| {
                    cache.rename_folder_entry(
                        account_id,
                        folder_id,
                        &old_path,
                        &new_path,
                        &leaf_cl,
                        delimiter.as_deref(),
                    )
                })
                .await
            {
                Ok(folders) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                        account_id,
                        folders,
                    });
                }
                Err(e) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: format!("远端文件夹已重命名，但更新本地缓存失败: {e}"),
                    });
                    return;
                }
            }
            let _ = ctx.evt_tx.send(WorkerEvent::Status {
                account_id: Some(account_id),
                text: format!("已将文件夹重命名为「{leaf_name}」"),
            });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
        }
    }
}

async fn handle_delete_folder(
    ctx: &WorkerContext,
    account_id: u32,
    folder_id: u32,
    folder_path: String,
) {
    let account = match load_account_config_async(&ctx.data_dir, account_id).await {
        Ok(acc) => acc,
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
            return;
        }
    };
    if account.auth_backend == AuthBackend::MicrosoftGraphOAuth2 {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: "Microsoft Graph 账号暂不支持远端删除文件夹".to_string(),
        });
        return;
    }
    let res = match load_account_secrets_async(&ctx.data_dir, &account).await {
        Ok(sec) => imap_client::delete_folder(&account, &sec.imap_password, &folder_path).await,
        Err(e) => Err(e),
    };
    match res {
        Ok(()) => {
            if let Ok(folders) = ctx
                .main_cache
                .run(move |cache| cache.delete_folder_entry(account_id, folder_id))
                .await
            {
                let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                    account_id,
                    folders,
                });
            }
            let _ = ctx.evt_tx.send(WorkerEvent::Status {
                account_id: Some(account_id),
                text: format!("已删除文件夹「{folder_path}」"),
            });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
        }
    }
}

async fn handle_sweep_blocked_senders(ctx: &WorkerContext) {
    let prefs = load_preferences_async(&ctx.data_dir)
        .await
        .unwrap_or_default();
    if prefs.blocked_senders.is_empty() {
        return;
    }
    let accounts = load_accounts_async(&ctx.data_dir).await.unwrap_or_default();
    for account in accounts.into_iter().filter(|a| a.enabled) {
        let ctx_cl = ctx.clone();
        let slot = ctx.account_slots.for_key(account.id);
        ctx.tasks.spawn(async move {
            let _guard = slot.lock().await;
            let Ok(folders) = ctx_cl
                .main_cache
                .run({
                    let aid = account.id;
                    move |cache| cache.list_folders(aid)
                })
                .await
            else {
                return;
            };
            let Some((inbox_id, inbox_path)) =
                resolve_account_role_folder(&account, &folders, None)
            else {
                return;
            };
            sweep_blocked_senders_in_folder(
                &ctx_cl.data_dir,
                &ctx_cl.main_cache,
                &ctx_cl.tokens,
                &account,
                inbox_id,
                &inbox_path,
                &ctx_cl.evt_tx,
            )
            .await;
        });
    }
}

async fn handle_run_filter_rules(ctx: &WorkerContext, folder_ids: Vec<u32>) {
    let mut report = FilterRunReport {
        manual: true,
        ..Default::default()
    };
    let accounts = load_accounts_async(&ctx.data_dir).await.unwrap_or_default();
    let enabled_accounts: Vec<AccountConfig> = accounts.into_iter().filter(|a| a.enabled).collect();
    let targets = ctx
        .main_cache
        .run(move |cache| {
            let mut targets: Vec<(AccountConfig, u32, String)> = Vec::new();
            for account in enabled_accounts {
                let folders = cache.list_folders(account.id).unwrap_or_default();
                let chosen: Vec<(u32, String)> = if folder_ids.is_empty() {
                    resolve_account_role_folder(&account, &folders, None)
                        .into_iter()
                        .collect()
                } else {
                    folders
                        .iter()
                        .filter(|f| folder_ids.contains(&f.id))
                        .map(|f| (f.id, f.path.clone()))
                        .collect()
                };
                for (folder_id, folder_path) in chosen {
                    targets.push((account.clone(), folder_id, folder_path));
                }
            }
            Ok(targets)
        })
        .await
        .unwrap_or_default();

    if targets.is_empty() {
        let _ = ctx.evt_tx.send(WorkerEvent::FilterRulesFinished {
            account_id: None,
            report,
        });
        let _ = ctx.evt_tx.send(WorkerEvent::Status {
            account_id: None,
            text: "没有可运行过滤规则的文件夹".to_string(),
        });
        return;
    }
    let mut batch_session = BatchImapSession::new();
    for (account, folder_id, folder_path) in targets {
        let slot = ctx.account_slots.for_key(account.id);
        let _guard = slot.lock().await;
        run_filter_rules_in_folder_with_session(
            &ctx.data_dir,
            &ctx.main_cache,
            &ctx.tokens,
            &account,
            folder_id,
            &folder_path,
            false,
            &mut report,
            &mut batch_session,
            &ctx.evt_tx,
        )
        .await;
    }
    batch_session.close().await;
    let _ = ctx.evt_tx.send(WorkerEvent::FilterRulesFinished {
        account_id: None,
        report,
    });
    let _ = ctx.evt_tx.send(WorkerEvent::Status {
        account_id: None,
        text: report.summary(),
    });
}

/// Destination folder role or explicit path for server-side message moves.
#[derive(Clone, Debug, PartialEq, Eq)]
enum MoveTarget {
    Archive,
    Trash,
    Spam,
    Folder(String),
}

/// 文件夹名 / 路径是否即账号收件箱（与同步入口的收件箱判定保持一致）。
fn is_inbox_folder(folder_path: &str, folder_name: &str) -> bool {
    folder_path.eq_ignore_ascii_case("INBOX")
        || folder_name.eq_ignore_ascii_case("INBOX")
        || folder_name == "收件箱"
}

/// 屏蔽名单移动计划载荷（单独成结构体并用 `Box` 包装以压低 `BlockedSweepPlan` 体积）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct BlockedSweepMove {
    trash_path: String,
    message_ids: Vec<u32>,
}

/// 屏蔽名单存量扫描的处理计划（纯决策部分，便于单测）。
#[derive(Clone, Debug, PartialEq, Eq)]
enum BlockedSweepPlan {
    /// 名单为空，或本文件夹内没有命中邮件。
    Nothing,
    /// 把命中的缓存邮件移入账号有效废纸篓。
    Move(Box<BlockedSweepMove>),
    /// 有命中但取不到有效废纸篓：保留源邮件并按错误反馈。
    NoTrash { matched: usize },
}

/// 依据屏蔽名单、账号有效废纸篓角色与缓存候选，决定本文件夹要移动哪些邮件。
/// 匹配语义复用 [`AppPreferences::is_sender_blocked`]（精确邮箱 / 父域 / 子域）。
fn plan_blocked_sender_sweep(
    prefs: &AppPreferences,
    account: &AccountConfig,
    folders: &[FolderSummary],
    candidates: &[(u32, String)],
) -> BlockedSweepPlan {
    if prefs.blocked_senders.is_empty() {
        return BlockedSweepPlan::Nothing;
    }
    let message_ids: Vec<u32> = candidates
        .iter()
        .filter(|(_, sender)| prefs.is_sender_blocked(sender))
        .map(|(id, _)| *id)
        .collect();
    if message_ids.is_empty() {
        return BlockedSweepPlan::Nothing;
    }
    match resolve_account_role_folder(account, folders, Some(UnifiedView::Trash)) {
        Some((_, trash_path)) => BlockedSweepPlan::Move(Box::new(BlockedSweepMove {
            trash_path,
            message_ids,
        })),
        None => BlockedSweepPlan::NoTrash {
            matched: message_ids.len(),
        },
    }
}

/// 屏蔽名单存量清理的统计（用于状态反馈与日志）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BlockedSweepOutcome {
    scanned: usize,
    matched: usize,
    moved: usize,
    failed: usize,
}

/// 按屏蔽名单清理 `folder_id` 内已缓存的邮件：命中邮件移入账号有效废纸篓。
/// 移动复用 [`move_message_inner`]，成功后由其移除本地缓存，因此随后的未读
/// 计数与新信通知候选都不再包含被移走的邮件。缺废纸篓或移动失败时保留源
/// 邮件并明确反馈，不做静默删除。解除屏蔽只影响后续处理，不回滚已移走的邮件。
async fn sweep_blocked_senders_in_folder(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    folder_id: u32,
    folder_path: &str,
    evt_tx: &EventSender,
) -> BlockedSweepOutcome {
    let mut batch_session = BatchImapSession::new();
    let outcome = sweep_blocked_senders_in_folder_with_session(
        data_dir,
        cache,
        tokens,
        account,
        folder_id,
        folder_path,
        &mut batch_session,
        evt_tx,
    )
    .await;
    batch_session.close().await;
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn sweep_blocked_senders_in_folder_with_session(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    folder_id: u32,
    folder_path: &str,
    batch_session: &mut BatchImapSession,
    evt_tx: &EventSender,
) -> BlockedSweepOutcome {
    let mut outcome = BlockedSweepOutcome::default();
    let Ok(prefs) = load_preferences_async(data_dir).await else {
        return outcome;
    };
    if prefs.blocked_senders.is_empty() {
        return outcome;
    }
    let account_id = account.id;
    let query_res = cache
        .run(move |c| {
            let candidates = c.folder_message_senders(folder_id)?;
            let folders = c.list_folders(account_id).unwrap_or_default();
            Ok((candidates, folders))
        })
        .await;
    let (candidates, folders) = match query_res {
        Ok(pair) => pair,
        Err(e) => {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account.id),
                message: format!("[{}] {e}", account.email),
            });
            return outcome;
        }
    };
    let plan = plan_blocked_sender_sweep(&prefs, account, &folders, &candidates);
    outcome.scanned = candidates.len();
    match plan {
        BlockedSweepPlan::Nothing => {}
        BlockedSweepPlan::NoTrash { matched } => {
            outcome.matched = matched;
            outcome.failed = matched;
            // 目标文件夹不存在：保留源邮件，明确反馈而不是丢弃。
            eprintln!(
                "屏蔽名单: [{}] {folder_path} 命中 {matched} 封，但账号没有可用废纸篓，已保留源邮件",
                account.email
            );
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account.id),
                message: format!(
                    "[{}] 未找到废纸篓文件夹，{} 封屏蔽发件人的邮件仍保留在「{folder_path}」",
                    account.email, matched
                ),
            });
        }
        BlockedSweepPlan::Move(move_plan) => {
            let BlockedSweepMove {
                trash_path,
                message_ids,
            } = *move_plan;
            outcome.matched = message_ids.len();
            // 首次处理存量前先说明处理范围（迁移来的旧名单同样适用）。
            eprintln!(
                "屏蔽名单: [{}] {folder_path} 扫描 {} 封，命中 {} 封 → {trash_path}",
                account.email, outcome.scanned, outcome.matched
            );
            let _ = evt_tx.send(WorkerEvent::Status {
                account_id: Some(account.id),
                text: format!(
                    "[{}] 按屏蔽名单（{} 条）清理「{folder_path}」：扫描 {} 封，命中 {} 封，正在移入废纸篓",
                    account.email,
                    prefs.blocked_senders.len(),
                    outcome.scanned,
                    outcome.matched
                ),
            });
            for message_id in message_ids {
                move_message_inner(
                    data_dir,
                    cache,
                    tokens,
                    account.id,
                    message_id,
                    MoveTarget::Folder(trash_path.clone()),
                    None,
                    Some(ImapSessionTarget::Batch(batch_session)),
                    evt_tx,
                )
                .await;
                // 以真实移动结果为准：成功后邮件已从缓存移除。
                let still_present = cache
                    .run(move |c| Ok(c.get_message_detail(message_id).ok().flatten().is_some()))
                    .await
                    .unwrap_or(true);
                if still_present {
                    outcome.failed += 1;
                } else {
                    outcome.moved += 1;
                }
            }
            let _ = evt_tx.send(WorkerEvent::Status {
                account_id: Some(account.id),
                text: if outcome.failed == 0 {
                    format!(
                        "[{}] 屏蔽名单清理完成：{} 封邮件已移入废纸篓",
                        account.email, outcome.moved
                    )
                } else {
                    format!(
                        "[{}] 屏蔽名单清理：{} 封已移入废纸篓，{} 封失败仍保留在原文件夹",
                        account.email, outcome.moved, outcome.failed
                    )
                },
            });
        }
    }
    outcome
}

/// 已读 / 星标在服务端的推送种类（请求处理与过滤规则执行共用同一份推送逻辑）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageFlagKind {
    Seen,
    Flagged,
}

/// 把一个标记推到服务端（Graph 按远端 id，IMAP 按文件夹 + UID）。
///
/// 请求处理路径把它放进异步任务后台执行；过滤规则执行则等待结果，
/// 以便按真实结果统计成功与失败。
#[allow(clippy::too_many_arguments)]
async fn push_message_flag_to_server(
    data_dir: &Path,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    remote_id: Option<String>,
    folder_path: &str,
    uid: u32,
    kind: MessageFlagKind,
    value: bool,
    expected_uid_validity: Option<u32>,
    imap_target: Option<ImapSessionTarget<'_>>,
) -> Result<(), String> {
    match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            let Some(remote_id) = remote_id else {
                return Ok(());
            };
            let token = ensure_graph_token(tokens, account).await?;
            tokio::task::spawn_blocking(move || match kind {
                MessageFlagKind::Seen => graph_client::set_seen(&token, &remote_id, value),
                MessageFlagKind::Flagged => graph_client::set_flagged(&token, &remote_id, value),
            })
            .await
            .unwrap_or_else(|e| Err(format!("Graph 任务异常: {e}")))
        }
        AuthBackend::Password => {
            let sec = load_account_secrets_async(data_dir, account).await?;
            let keyword = match kind {
                MessageFlagKind::Seen => "\\Seen",
                MessageFlagKind::Flagged => "\\Flagged",
            };
            match imap_target {
                Some(mut target) => {
                    target
                        .set_flag(
                            account,
                            &sec.imap_password,
                            folder_path,
                            uid,
                            keyword,
                            value,
                            expected_uid_validity,
                        )
                        .await
                }
                None => {
                    imap_client::set_flag(
                        account,
                        &sec.imap_password,
                        folder_path,
                        uid,
                        keyword,
                        value,
                        expected_uid_validity,
                    )
                    .await
                }
            }
        }
    }
}

/// 过滤规则在单封邮件上的标记动作：先推服务端，成功后更新本地缓存。
///
/// 与请求路径「先改本地、再后台推送」不同：规则执行需要真实结果，服务端拒绝
/// 时不能把邮件当作已处理，因此顺序反过来。
#[allow(clippy::too_many_arguments)]
async fn apply_filter_flag(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    row: &crate::cache::FilterCandidateRow,
    kind: MessageFlagKind,
    value: bool,
    batch_session: &mut BatchImapSession,
) -> Result<(), String> {
    let is_graph = account.auth_backend == AuthBackend::MicrosoftGraphOAuth2;
    let msg_id = row.message_id;
    let account_id = account.id;
    let fp = row.folder_path.clone();
    let (remote_id, expected_uid_validity) = cache
        .run(move |c| {
            if is_graph {
                Ok((c.get_message_remote_id(msg_id).ok().flatten(), None))
            } else {
                Ok((None, cached_folder_uid_validity(c, account_id, &fp)))
            }
        })
        .await?;
    push_message_flag_to_server(
        data_dir,
        tokens,
        account,
        remote_id,
        &row.folder_path,
        row.uid,
        kind,
        value,
        expected_uid_validity,
        Some(ImapSessionTarget::Batch(batch_session)),
    )
    .await?;
    cache
        .run(move |c| match kind {
            MessageFlagKind::Seen => c.set_message_seen(msg_id, value),
            MessageFlagKind::Flagged => c.set_message_flagged(msg_id, value),
        })
        .await
}

/// 拆分缓存里的逗号标签串。
fn split_cached_tags(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

enum FilterForwardPrep {
    AlreadyDone,
    ReuseExisting(u32),
    NewEnqueued(u32),
}

fn prepare_filter_forward_outbox(
    cache: &mut CacheStore,
    account_id: u32,
    m: &filter_plan::FilterCandidate,
    job: &filter_plan::ForwardJob,
    now: i64,
) -> Result<FilterForwardPrep, String> {
    if let Some((status, existing_outbox_id)) = cache.filter_forward_entry(&job.key) {
        match status.as_str() {
            "sent" | "queued" => return Ok(FilterForwardPrep::AlreadyDone),
            "uncertain" => {
                return Err("转发投递结果待确认，已禁止自动重试".to_string());
            }
            "failed" if existing_outbox_id > 0 => {
                match cache.outbox_status(account_id, existing_outbox_id)? {
                    Some(OutboxStatus::Uncertain) => {
                        cache.update_filter_forward_status(&job.key, "uncertain", now);
                        return Err("转发投递结果待确认，已禁止自动重试".to_string());
                    }
                    Some(OutboxStatus::Sending) => {
                        return Err("转发正在投递中，暂不新建重复记录".to_string());
                    }
                    Some(OutboxStatus::Failed | OutboxStatus::Queued) => {
                        cache.update_filter_forward_status(&job.key, "queued", now);
                        return Ok(FilterForwardPrep::ReuseExisting(existing_outbox_id));
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    let detail = cache.get_message_detail(m.message_id).ok().flatten();
    let (date_display, body_text) = match detail {
        Some((detail, _, _)) => (detail.date_display, detail.body_text),
        None => (String::new(), String::new()),
    };
    let body = if body_text.trim().is_empty() {
        m.preview.clone()
    } else {
        body_text
    };
    let subject = if m.subject.to_lowercase().starts_with("fwd:") {
        m.subject.clone()
    } else {
        format!("Fwd: {}", m.subject)
    };
    let quoted = format!(
        "\n\n------------------ 转发邮件 ------------------\n发件人：{}\n时间：{}\n主题：{}\n\n{}",
        m.sender, date_display, m.subject, body
    );
    let to = job.targets.join(", ");
    let outbox_id = cache
        .enqueue_outbox(
            account_id,
            &to,
            "",
            "",
            &subject,
            &quoted,
            "",
            &[],
            now,
            None,
        )
        .map_err(|e| format!("写入发件箱失败: {e}"))?;
    cache.record_filter_forward(
        &job.key,
        account_id,
        &filter_plan::message_ref(m),
        &job.rule_key,
        &job.targets.join(","),
        "queued",
        outbox_id,
        now,
    );
    Ok(FilterForwardPrep::NewEnqueued(outbox_id))
}

fn finalize_filter_forward_from_outbox(
    cache: &mut CacheStore,
    account_id: u32,
    outbox_id: u32,
    job_key: &str,
    now: i64,
) -> Result<(), String> {
    match cache.outbox_status(account_id, outbox_id) {
        Ok(None) => {
            cache.update_filter_forward_status(job_key, "sent", now);
            Ok(())
        }
        Ok(Some(OutboxStatus::Uncertain)) => {
            cache.update_filter_forward_status(job_key, "uncertain", now);
            Err("转发投递结果待确认，已记录并禁止自动重试".to_string())
        }
        Ok(Some(_)) => {
            cache.update_filter_forward_status(job_key, "failed", now);
            Err("转发尚未被服务器受理，记录已保留以便重试".to_string())
        }
        Err(e) => {
            cache.update_filter_forward_status(job_key, "failed", now);
            Err(e)
        }
    }
}

/// 发起一次自动转发：写发件箱 → 投递 → 按发件箱的真实状态记入去重表。
///
/// 转发走独立发件箱，不阻塞收件同步的其它动作；去重键「账号 + 稳定邮件标识 +
/// 规则 + 目标」在任何一次投递前都会查一次，重复同步不会二次投递。
/// 若上次失败且既有发件箱记录仍为 `Failed`，则直接复用原记录重试，避免无限新建重复项；
/// 若结果落为 `Uncertain`，则记录 `"uncertain"` 并禁止自动重试。
#[allow(clippy::too_many_arguments)]
async fn start_filter_forward(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    m: &filter_plan::FilterCandidate,
    job: &filter_plan::ForwardJob,
    now: i64,
    evt_tx: &EventSender,
) -> Result<(), String> {
    let account_id = account.id;
    let m_cl = m.clone();
    let job_cl = job.clone();
    let prep = cache
        .run(move |c| prepare_filter_forward_outbox(c, account_id, &m_cl, &job_cl, now))
        .await?;
    let outbox_id = match prep {
        FilterForwardPrep::AlreadyDone => return Ok(()),
        FilterForwardPrep::ReuseExisting(id) => {
            retry_outbox_item(data_dir, cache, tokens, account_id, id, None, evt_tx).await;
            id
        }
        FilterForwardPrep::NewEnqueued(id) => {
            send_outbox_item(data_dir, cache, tokens, account_id, id, None, evt_tx).await;
            id
        }
    };
    let job_key = job.key.clone();
    cache
        .run(move |c| finalize_filter_forward_from_outbox(c, account_id, outbox_id, &job_key, now))
        .await
}

/// 过滤规则在单个文件夹上的一次执行。
///
/// 收件箱同步只把新到邮件与待重试项交给规划器（`only_new`），手动运行则扫描
/// 文件夹内全部缓存邮件。正文条件只对已缓存的正文求值，缺正文的项进入待处理，
/// 不为求值去拉取正文。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_filter_rules_in_folder(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    folder_id: u32,
    folder_path: &str,
    only_new: bool,
    report: &mut FilterRunReport,
    evt_tx: &EventSender,
) {
    let mut batch_session = BatchImapSession::new();
    run_filter_rules_in_folder_with_session(
        data_dir,
        cache,
        tokens,
        account,
        folder_id,
        folder_path,
        only_new,
        report,
        &mut batch_session,
        evt_tx,
    )
    .await;
    batch_session.close().await;
}

#[allow(clippy::too_many_arguments)]
async fn run_filter_rules_in_folder_with_session(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    folder_id: u32,
    folder_path: &str,
    only_new: bool,
    report: &mut FilterRunReport,
    batch_session: &mut BatchImapSession,
    evt_tx: &EventSender,
) {
    use filter_plan::{
        action_steps, parse_forward_targets, plan_filter_actions, rule_needs_body, FilterCandidate,
        FilterOutcome, FilterPlanContext, FilterStep,
    };

    let Ok(prefs) = load_preferences_async(data_dir).await else {
        return;
    };
    let rules: Vec<config::FilterRule> = prefs
        .filter_rules
        .iter()
        .filter(|r| r.enabled && !r.value.trim().is_empty())
        .filter(|r| {
            r.account_email.trim().is_empty()
                || r.account_email.trim().eq_ignore_ascii_case(&account.email)
        })
        .cloned()
        .collect();
    let monotonic_uid = account.auth_backend != AuthBackend::MicrosoftGraphOAuth2;
    let account_id = account.id;
    let account_email = account.email.clone();
    let now = chrono::Utc::now().timestamp();
    let needs_body = rules.iter().any(rule_needs_body);

    let forward_rule_keys: Vec<(String, i64)> = rules
        .iter()
        .filter_map(|rule| {
            let targets = parse_forward_targets(&rule.forward_to);
            if targets.is_empty() {
                None
            } else {
                Some((
                    filter_plan::forward_rule_key(&account_email, rule.id, &targets),
                    now,
                ))
            }
        })
        .collect();

    let rules_empty = rules.is_empty();
    let prep = cache
        .run(move |c| {
            if rules_empty {
                if only_new {
                    if let Ok(candidates) = c.folder_filter_candidates(folder_id) {
                        if c.filter_folder_state_opt(account_id, folder_id).is_none() {
                            let baseline = next_filter_folder_state_with_mode(
                                &candidates,
                                &crate::cache::FilterFolderState::default(),
                                &HashSet::new(),
                                monotonic_uid,
                            );
                            c.save_filter_folder_state(account_id, folder_id, &baseline);
                        }
                    }
                }
                return Ok(None);
            }
            let Ok(candidates) = c.folder_filter_candidates(folder_id) else {
                return Ok(None);
            };
            let state_opt = c.filter_folder_state_opt(account_id, folder_id);
            if only_new && state_opt.is_none() {
                let baseline = next_filter_folder_state_with_mode(
                    &candidates,
                    &crate::cache::FilterFolderState::default(),
                    &HashSet::new(),
                    monotonic_uid,
                );
                c.save_filter_folder_state(account_id, folder_id, &baseline);
                return Ok(None);
            }
            if candidates.is_empty() {
                return Ok(None);
            }
            let folders = c.list_folders(account_id).unwrap_or_default();
            let mut forward_starts = c.filter_forward_starts();
            for (key, ts) in forward_rule_keys {
                if let std::collections::hash_map::Entry::Vacant(entry) = forward_starts.entry(key)
                {
                    let started = c.ensure_filter_forward_start(entry.key(), ts);
                    entry.insert(started);
                }
            }
            let forward_taken = c.filter_forward_taken();
            let state = state_opt.unwrap_or_default();
            let selected: Vec<crate::cache::FilterCandidateRow> =
                select_filter_candidates_with_mode(&candidates, &state, only_new, monotonic_uid)
                    .into_iter()
                    .cloned()
                    .collect();
            if selected.is_empty() {
                // Even if nothing matched, persist migrated Graph monotonic state if needed.
                if !monotonic_uid {
                    let next = next_filter_folder_state_with_mode(
                        &candidates,
                        &state,
                        &state.pending.iter().copied().collect(),
                        false,
                    );
                    if next != state {
                        c.save_filter_folder_state(account_id, folder_id, &next);
                    }
                }
                return Ok(None);
            }
            let bodies = if needs_body {
                let ids: Vec<u32> = selected.iter().map(|r| r.message_id).collect();
                c.message_body_texts(&ids).unwrap_or_default()
            } else {
                HashMap::new()
            };
            Ok(Some((
                candidates,
                folders,
                forward_starts,
                forward_taken,
                state,
                selected,
                bodies,
            )))
        })
        .await;

    let Ok(Some((candidates, folders, forward_starts, mut forward_taken, state, selected, bodies))) =
        prep
    else {
        return;
    };

    let archive_path =
        resolve_account_role_folder(account, &folders, Some(UnifiedView::Archive)).map(|(_, p)| p);
    let folder_paths: Vec<String> = folders.iter().map(|f| f.path.clone()).collect();
    let forward_enabled = prefs.filter_forward_delivery_confirmed;
    let own_addresses = own_addresses_for_filter(account);
    let rule_refs: Vec<&config::FilterRule> = rules.iter().collect();

    report.scanned += selected.len();
    let mut still_pending: HashSet<u32> = HashSet::new();
    let mut forward_blocked = 0usize;
    for row in &selected {
        let pending_key = if monotonic_uid {
            row.uid
        } else {
            row.message_id
        };
        let mut candidate = FilterCandidate {
            message_id: row.message_id,
            uid: row.uid,
            sender: row.sender.clone(),
            recipients: row.recipients.clone(),
            cc: row.cc.clone(),
            subject: row.subject.clone(),
            preview: row.preview.clone(),
            body: bodies.get(&row.message_id).cloned(),
            unread: row.unread,
            flagged: row.flagged,
            tags: split_cached_tags(&row.tags),
            rfc_message_id: row.rfc_message_id.clone(),
            date_ts: row.date_ts,
            folder_path: row.folder_path.clone(),
        };
        let actions = {
            let cx = FilterPlanContext {
                account_email: &account.email,
                folder_path: &row.folder_path,
                archive_path: archive_path.as_deref(),
                folder_paths: &folder_paths,
                own_addresses: &own_addresses,
                now,
                forward_starts: &forward_starts,
                forward_taken: &forward_taken,
                forward_enabled,
            };
            match plan_filter_actions(&rule_refs, &candidate, &cx) {
                FilterOutcome::Nothing => continue,
                FilterOutcome::Deferred => {
                    report.deferred += 1;
                    still_pending.insert(pending_key);
                    continue;
                }
                FilterOutcome::Matched(actions) => actions,
            }
        };
        report.matched += 1;
        if actions.forward_blocked {
            forward_blocked += 1;
        }
        let mut failed = false;
        let mut acted = false;
        if let Some(err) = &actions.move_error {
            failed = true;
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account.id),
                message: format!(
                    "[{}] 过滤规则未执行移动：{err}，邮件保留在「{folder_path}」",
                    account.email
                ),
            });
        }
        for step in action_steps(&actions) {
            match step {
                FilterStep::Tag(tag) => {
                    if !candidate.tags.iter().any(|t| t.eq_ignore_ascii_case(&tag)) {
                        candidate.tags.push(tag);
                    }
                    let msg_id = row.message_id;
                    let tags_cl = candidate.tags.clone();
                    match cache
                        .run(move |c| c.set_message_tags(msg_id, &tags_cl))
                        .await
                    {
                        Ok(()) => {
                            acted = true;
                            let _ = evt_tx.send(WorkerEvent::MessageTagsUpdated {
                                account_id: account.id,
                                message_id: row.message_id,
                                tags: candidate.tags.clone(),
                            });
                        }
                        Err(e) => {
                            failed = true;
                            let _ = evt_tx.send(WorkerEvent::Error {
                                account_id: Some(account.id),
                                message: format!("[{}] {e}", account.email),
                            });
                        }
                    }
                }
                FilterStep::Star => {
                    match apply_filter_flag(
                        data_dir,
                        cache,
                        tokens,
                        account,
                        row,
                        MessageFlagKind::Flagged,
                        true,
                        batch_session,
                    )
                    .await
                    {
                        Ok(()) => acted = true,
                        Err(e) => {
                            failed = true;
                            let _ = evt_tx.send(WorkerEvent::Error {
                                account_id: Some(account.id),
                                message: format!("[{}] 标星失败: {e}", account.email),
                            });
                        }
                    }
                }
                FilterStep::MarkRead => {
                    match apply_filter_flag(
                        data_dir,
                        cache,
                        tokens,
                        account,
                        row,
                        MessageFlagKind::Seen,
                        true,
                        batch_session,
                    )
                    .await
                    {
                        Ok(()) => acted = true,
                        Err(e) => {
                            failed = true;
                            let _ = evt_tx.send(WorkerEvent::Error {
                                account_id: Some(account.id),
                                message: format!("[{}] 标为已读失败: {e}", account.email),
                            });
                        }
                    }
                }
                FilterStep::Move(dest) => {
                    move_message_inner(
                        data_dir,
                        cache,
                        tokens,
                        account.id,
                        row.message_id,
                        MoveTarget::Folder(dest.clone()),
                        None,
                        Some(ImapSessionTarget::Batch(batch_session)),
                        evt_tx,
                    )
                    .await;
                    let msg_id = row.message_id;
                    let still_there = cache
                        .run(move |c| Ok(c.get_message_detail(msg_id).ok().flatten().is_some()))
                        .await
                        .unwrap_or(true);
                    if !still_there {
                        acted = true;
                    } else {
                        failed = true;
                    }
                }
                FilterStep::Forward(job) => {
                    match start_filter_forward(
                        data_dir, cache, tokens, account, &candidate, &job, now, evt_tx,
                    )
                    .await
                    {
                        Ok(()) => {
                            report.forwarded += 1;
                            acted = true;
                            forward_taken.insert(job.key.clone());
                        }
                        Err(e) => {
                            failed = true;
                            if let Ok(taken) = cache.run(|c| Ok(c.filter_forward_taken())).await {
                                if taken.contains(&job.key) {
                                    forward_taken.insert(job.key.clone());
                                }
                            }
                            let _ = evt_tx.send(WorkerEvent::Error {
                                account_id: Some(account.id),
                                message: format!("[{}] 自动转发失败: {e}", account.email),
                            });
                        }
                    }
                }
            }
        }
        if failed {
            report.failed += 1;
            still_pending.insert(pending_key);
        } else if acted {
            report.succeeded += 1;
        }
    }
    if report.matched > 0 || report.deferred > 0 || report.failed > 0 {
        eprintln!(
            "过滤规则: [{}] {folder_path} {}",
            account.email,
            report.summary()
        );
        if forward_blocked > 0 {
            let _ = evt_tx.send(WorkerEvent::Status {
                account_id: Some(account.id),
                text: format!(
                    "[{}] 有 {forward_blocked} 封邮件命中带转发的规则，但自动转发尚未确认，已跳过投递",
                    account.email
                ),
            });
        }
    }

    let next =
        next_filter_folder_state_with_mode(&candidates, &state, &still_pending, monotonic_uid);
    let _ = cache
        .run(move |c| {
            c.save_filter_folder_state(account_id, folder_id, &next);
            Ok(())
        })
        .await;
}

/// 过滤规则本轮要处理的邮件：新到达（水位越过）与待重试项。
///
/// - `monotonic_uid == true`（IMAP）：同一 `UIDVALIDITY` 纪元内 `uid` 单调递增，取 `uid > max_uid || date_ts > max_date_ts`；
///   若 `UIDVALIDITY` 变更，同步入口会将状态水位重置为 `0` 以重新扫描新纪元邮件。
/// - `monotonic_uid == false`（Graph）：远端 UID 是 `remote_id_uid` 32 位哈希（非单调且可能碰撞），
///   改为以单调自增的本地 `message_id` 作为水位线（存入 `max_uid`，`pending` 同时兼容旧 `uid` 与 `message_id`）。
fn select_filter_candidates_with_mode<'a>(
    candidates: &'a [crate::cache::FilterCandidateRow],
    state: &crate::cache::FilterFolderState,
    only_new: bool,
    monotonic_uid: bool,
) -> Vec<&'a crate::cache::FilterCandidateRow> {
    if !only_new {
        return candidates.iter().collect();
    }
    let pending: HashSet<u32> = state.pending.iter().copied().collect();
    if monotonic_uid {
        return candidates
            .iter()
            .filter(|c| {
                pending.contains(&c.uid) || c.uid > state.max_uid || c.date_ts > state.max_date_ts
            })
            .collect();
    }

    // Graph 模式：检测 `state.max_uid` 是否仍是旧版遗留的随机 32 位哈希（与账号 slot 不匹配或远大于当前最大 message_id）。
    let max_msg_id = candidates.iter().map(|c| c.message_id).max().unwrap_or(0);
    let slot_matches = candidates
        .first()
        .is_some_and(|first| (state.max_uid >> 24) == (first.message_id >> 24));
    let is_valid_msg_watermark =
        state.max_uid == 0 || (slot_matches && state.max_uid <= max_msg_id.saturating_add(100_000));

    candidates
        .iter()
        .filter(|c| {
            pending.contains(&c.message_id)
                || pending.contains(&c.uid)
                || (is_valid_msg_watermark && c.message_id > state.max_uid)
                || c.date_ts > state.max_date_ts
        })
        .collect()
}

#[cfg(test)]
fn select_filter_candidates<'a>(
    candidates: &'a [crate::cache::FilterCandidateRow],
    state: &crate::cache::FilterFolderState,
    only_new: bool,
) -> Vec<&'a crate::cache::FilterCandidateRow> {
    select_filter_candidates_with_mode(candidates, state, only_new, true)
}

/// 下一轮的水位与待重试项（水位单调不减，待重试项只保留仍在文件夹里的键）。
fn next_filter_folder_state_with_mode(
    candidates: &[crate::cache::FilterCandidateRow],
    previous: &crate::cache::FilterFolderState,
    pending: &HashSet<u32>,
    monotonic_uid: bool,
) -> crate::cache::FilterFolderState {
    if monotonic_uid {
        let mut next = crate::cache::FilterFolderState {
            max_uid: previous.max_uid,
            max_date_ts: previous.max_date_ts,
            pending: Vec::new(),
        };
        for c in candidates {
            next.max_uid = next.max_uid.max(c.uid);
            next.max_date_ts = next.max_date_ts.max(c.date_ts);
        }
        let live: HashSet<u32> = candidates.iter().map(|c| c.uid).collect();
        next.pending = pending
            .iter()
            .copied()
            .filter(|uid| live.contains(uid))
            .collect();
        next.pending.sort_unstable();
        return next;
    }

    let max_msg_id = candidates.iter().map(|c| c.message_id).max().unwrap_or(0);
    let slot_matches = candidates
        .first()
        .is_some_and(|first| (previous.max_uid >> 24) == (first.message_id >> 24));
    let base_msg_id = if previous.max_uid != 0
        && slot_matches
        && previous.max_uid <= max_msg_id.saturating_add(100_000)
    {
        previous.max_uid
    } else {
        0
    };
    let mut next = crate::cache::FilterFolderState {
        max_uid: base_msg_id.max(max_msg_id),
        max_date_ts: previous.max_date_ts,
        pending: Vec::new(),
    };
    for c in candidates {
        next.max_date_ts = next.max_date_ts.max(c.date_ts);
    }
    let live: HashSet<u32> = candidates.iter().map(|c| c.message_id).collect();
    next.pending = pending
        .iter()
        .copied()
        .filter(|id| live.contains(id))
        .collect();
    next.pending.sort_unstable();
    next
}

#[cfg(test)]
fn next_filter_folder_state(
    candidates: &[crate::cache::FilterCandidateRow],
    previous: &crate::cache::FilterFolderState,
    pending: &HashSet<u32>,
) -> crate::cache::FilterFolderState {
    next_filter_folder_state_with_mode(candidates, previous, pending, true)
}

/// 账号自己的地址（转发回环保护）：主邮箱与各发信身份的地址 / 回复地址。
fn own_addresses_for_filter(account: &AccountConfig) -> Vec<String> {
    let mut out = vec![account.email.clone()];
    for alias in &account.aliases {
        if !alias.email.trim().is_empty() {
            out.push(alias.email.clone());
        }
        if !alias.reply_to.trim().is_empty() {
            out.push(alias.reply_to.clone());
        }
    }
    out
}

fn reset_filter_state_on_uid_validity_change(
    cache: &mut CacheStore,
    account_id: u32,
    folder_id: u32,
    cached_validity: u32,
    new_validity: u32,
) {
    if cached_validity != 0
        && new_validity != 0
        && cached_validity != new_validity
        && cache
            .filter_folder_state_opt(account_id, folder_id)
            .is_some()
    {
        cache.save_filter_folder_state(
            account_id,
            folder_id,
            &crate::cache::FilterFolderState::default(),
        );
    }
}

/// Move a message to the account's archive, trash, spam, or explicit target
/// folder on the server, then drop it from the local cache and emit a
/// completion event. Failures (missing account config, missing remote ID,
/// no target folder, remote error) are reported through the regular error
/// event channel.
#[allow(clippy::too_many_arguments)]
async fn move_message_inner(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account_id: u32,
    message_id: u32,
    target: MoveTarget,
    background: Option<&BackgroundTasks>,
    imap_target: Option<ImapSessionTarget<'_>>,
    evt_tx: &EventSender,
) {
    let Some((detail, uid, _)) = cache
        .run(move |c| Ok(c.get_message_detail(message_id).ok().flatten()))
        .await
        .ok()
        .flatten()
    else {
        let _ = evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: "本地缓存中未找到该邮件，无法移动或删除".to_string(),
        });
        return;
    };
    let Ok(account) = load_account_config_async(data_dir, account_id).await else {
        let _ = evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: format!("账号 #{account_id} 未找到配置"),
        });
        return;
    };

    if let MoveTarget::Folder(ref target_path) = target {
        if target_path.trim().is_empty() {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: "目标文件夹路径不能为空".to_string(),
            });
            return;
        }
        if detail.folder_path == *target_path {
            let _ = evt_tx.send(WorkerEvent::Status {
                account_id: Some(account_id),
                text: "邮件已在目标文件夹中".to_string(),
            });
            return;
        }
    }

    let op_name = match target {
        MoveTarget::Archive => "归档",
        MoveTarget::Trash => "删除",
        MoveTarget::Spam => "标记为垃圾邮件",
        MoveTarget::Folder(_) => "移动",
    };

    // F-3：记录移动目标（撤销时按 Message-ID 在该文件夹检索）；IMAP 无回收站的
    // 永久删除（\Deleted + EXPUNGE）不可撤销，保持 None。
    let mut dest_for_undo: Option<String> = None;
    let res = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            let target_cl = target.clone();
            let prep = cache
                .run(move |c| {
                    let remote_id = c.get_message_remote_id(message_id)?;
                    let Some(remote_id) = remote_id else {
                        return Ok(Err(None));
                    };
                    let dest_folder = match &target_cl {
                        // Graph accepts well-known folder names directly.
                        MoveTarget::Trash => Ok("deleteditems".to_string()),
                        MoveTarget::Spam => match c.find_spam_folder(account_id) {
                            Ok(Some((_, path))) => Ok(path),
                            Ok(None) => Ok("junkemail".to_string()),
                            Err(e) => Err(e),
                        },
                        MoveTarget::Archive => match c.find_archive_folder(account_id) {
                            Ok(Some((_, path))) => Ok(path),
                            Ok(None) => Err("该账号没有归档文件夹，无法归档邮件".to_string()),
                            Err(e) => Err(e),
                        },
                        MoveTarget::Folder(path) => Ok(path.clone()),
                    };
                    match dest_folder {
                        Ok(dest) => Ok(Ok((remote_id, dest))),
                        Err(e) => Ok(Err(Some(e))),
                    }
                })
                .await;
            match prep {
                Ok(Ok((remote_id, dest))) => {
                    dest_for_undo = Some(dest.clone());
                    match ensure_graph_token(tokens, &account).await {
                        Ok(token) => tokio::task::spawn_blocking(move || {
                            graph_client::move_message(&token, &remote_id, &dest)
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("Graph 任务异常: {e}"))),
                        Err(e) => Err(e),
                    }
                }
                Ok(Err(None)) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: format!("[{}] 缺少远端 ID，无法{}该邮件", account.email, op_name),
                    });
                    return;
                }
                Ok(Err(Some(e))) | Err(e) => Err(e),
            }
        }
        AuthBackend::Password => {
            let folder_id = detail.folder_id;
            let target_cl = target.clone();
            let prep = cache
                .run(move |c| {
                    let expected_uid_validity = cached_uid_validity_for_folder_id(c, folder_id);
                    let dest_folder = match &target_cl {
                        MoveTarget::Archive => match c.find_archive_folder(account_id) {
                            Ok(Some((_, path))) => Ok(Some(path)),
                            Ok(None) => Err("该账号没有归档文件夹，无法归档邮件".to_string()),
                            Err(e) => Err(e),
                        },
                        MoveTarget::Trash => c
                            .find_trash_folder(account_id)
                            .map(|folder| folder.map(|(_, path)| path)),
                        MoveTarget::Spam => match c.find_spam_folder(account_id) {
                            Ok(Some((_, path))) => Ok(Some(path)),
                            Ok(None) => {
                                Err("该账号没有垃圾邮件文件夹，无法标记为垃圾邮件".to_string())
                            }
                            Err(e) => Err(e),
                        },
                        MoveTarget::Folder(path) => Ok(Some(path.clone())),
                    }?;
                    Ok((expected_uid_validity, dest_folder))
                })
                .await;
            match prep {
                Ok((expected_uid_validity, Some(dest))) => {
                    dest_for_undo = Some(dest.clone());
                    match load_account_secrets_async(data_dir, &account).await {
                        Ok(sec) => match imap_target {
                            Some(mut target) => {
                                target
                                    .move_message(
                                        &account,
                                        &sec.imap_password,
                                        &detail.folder_path,
                                        uid,
                                        &dest,
                                        expected_uid_validity,
                                    )
                                    .await
                            }
                            None => {
                                imap_client::move_message(
                                    &account,
                                    &sec.imap_password,
                                    &detail.folder_path,
                                    uid,
                                    &dest,
                                    expected_uid_validity,
                                )
                                .await
                            }
                        },
                        Err(e) => Err(e),
                    }
                }
                Ok((expected_uid_validity, None)) => {
                    match load_account_secrets_async(data_dir, &account).await {
                        Ok(sec) => match imap_target {
                            Some(mut target) => {
                                target
                                    .delete_message(
                                        &account,
                                        &sec.imap_password,
                                        &detail.folder_path,
                                        uid,
                                        expected_uid_validity,
                                    )
                                    .await
                            }
                            None => {
                                imap_client::delete_message(
                                    &account,
                                    &sec.imap_password,
                                    &detail.folder_path,
                                    uid,
                                    expected_uid_validity,
                                )
                                .await
                            }
                        },
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            }
        }
    };

    match res {
        Ok(()) => {
            // Drop the message from the old folder's cache; the UI refreshes
            // its lists when it receives the completion event.
            if let Ok(folders) = cache
                .run(move |c| {
                    let _ = c.remove_message(message_id);
                    c.list_folders(account_id)
                })
                .await
            {
                if let (Some(bg), Some(dest)) = (background, dest_for_undo.as_deref()) {
                    let target_hint = match &target {
                        MoveTarget::Trash => Some(UnifiedView::Trash),
                        MoveTarget::Spam => Some(UnifiedView::Junk),
                        MoveTarget::Archive => Some(UnifiedView::Archive),
                        MoveTarget::Folder(_) => None,
                    };
                    if let Some(dest_folder_id) =
                        resolve_move_dest_folder_id(&folders, &account, dest, target_hint)
                    {
                        bg.mark_folder_dirty(dest_folder_id);
                    }
                }
                let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                    account_id,
                    folders,
                });
            }
            let dest_folder_path = dest_for_undo.unwrap_or_default();
            let rfc_message_id = detail.rfc_message_id.clone();
            let _ = evt_tx.send(match target {
                MoveTarget::Archive => WorkerEvent::MessageArchived {
                    account_id,
                    message_id,
                    dest_folder_path,
                    rfc_message_id,
                },
                MoveTarget::Trash => WorkerEvent::MessageDeleted {
                    account_id,
                    message_id,
                    dest_folder_path,
                    rfc_message_id,
                },
                MoveTarget::Spam => WorkerEvent::MessageMarkedSpam {
                    account_id,
                    message_id,
                    dest_folder_path,
                    rfc_message_id,
                },
                MoveTarget::Folder(target_folder_path) => WorkerEvent::MessageMoved {
                    account_id,
                    message_id,
                    target_folder_path,
                    rfc_message_id,
                },
            });
            let _ = evt_tx.send(WorkerEvent::Status {
                account_id: Some(account_id),
                text: format!("[{}] 邮件{}完成", account.email, op_name),
            });
        }
        Err(e) => {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: format!("[{}] {e}", account.email),
            });
        }
    }
}

async fn ensure_graph_token(
    tokens: &SharedTokenCache,
    account: &AccountConfig,
) -> Result<String, String> {
    tokens.ensure_graph_token(account).await
}

async fn download_and_cache_pending_attachment(
    data_dir: &Path,
    tokens: &SharedTokenCache,
    cache: &CacheHandle,
    attachment_id: u32,
    record: AttachmentRecord,
    evt_tx: &EventSender,
) -> Result<(String, String, Vec<u8>), String> {
    let AttachmentRecord::PendingRemote {
        message_id,
        account_id,
        folder_path,
        uid,
        remote_msg_id,
        filename,
        mime_type,
        remote_part,
        transfer_encoding,
        ..
    } = record
    else {
        return Err("附件状态异常".to_string());
    };

    let account = load_account_config_async(data_dir, account_id).await?;
    let _ = evt_tx.send(WorkerEvent::Status {
        account_id: Some(account_id),
        text: format!("正在下载附件 {filename}..."),
    });

    let bytes = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            if remote_msg_id.is_empty() || remote_part.is_empty() {
                return Err(format!("缺少远端附件定位信息 ({filename})"));
            }
            let token = tokens.ensure_graph_token(&account).await?;
            tokio::task::spawn_blocking(move || {
                graph_client::fetch_attachment_content(&token, &remote_msg_id, &remote_part)
            })
            .await
            .map_err(|e| format!("下载 Graph 附件任务异常: {e}"))??
        }
        AuthBackend::Password => {
            let folder_path_cl = folder_path.clone();
            let expected_uid_validity = cache
                .run(move |c| Ok(cached_folder_uid_validity(c, account_id, &folder_path_cl)))
                .await
                .ok()
                .flatten();
            let sec = load_account_secrets_async(data_dir, &account).await?;
            imap_client::fetch_attachment_section(
                &account,
                &sec.imap_password,
                &folder_path,
                uid,
                &remote_part,
                &transfer_encoding,
                &filename,
                expected_uid_validity,
            )
            .await?
        }
    };

    let bytes_for_db = bytes.clone();
    let stored_size = cache
        .run(move |c| c.store_downloaded_attachment_bytes(attachment_id, &bytes_for_db))
        .await?;

    let _ = evt_tx.send(WorkerEvent::AttachmentDownloaded {
        message_id,
        attachment_id,
        size_bytes: stored_size,
    });
    Ok((filename, mime_type, bytes))
}

/// 自动清空单轮最多处理的 Graph 邮件数：每封一次 `permanentDelete`，留给下一轮。
const AUTO_EMPTY_GRAPH_BATCH: usize = 100;

/// Graph 侧单轮删除的时间预算：这是没人等着的后台杂务，不能把一次同步拖太久，
/// 超预算的邮件留给下一轮。
const AUTO_EMPTY_GRAPH_BUDGET: Duration = Duration::from_secs(60);

/// IMAP 侧单轮自动清空的总超时（含登录、SEARCH 与逐批 EXPUNGE）。
const AUTO_EMPTY_IMAP_TIMEOUT: Duration = Duration::from_secs(120);

/// 账号同步成功后的自动清空（审计第 5 项）：把账号有效角色的废纸篓 / 垃圾邮件里
/// 移入超过设置天数的邮件永久删除（按邮件首次进入废纸篓 / 垃圾邮件的本地记录时间判定，
/// 避免把旧邮件移进废纸篓后被按原收信时间立刻误删）。
///
/// - 用户没在设置页确认过（[`AppPreferences::auto_empty_confirmed`]）就什么都不做：
///   历史账号配置里可能有非零天数却从未生效，不能因为一次同步就开始永久删除；
/// - 按「账号 + 角色」节流，同一轮同步内每个角色只跑一次（仅完整执行且无错误时记
///   [`auto_empty::AUTO_EMPTY_MIN_INTERVAL`]，失败/部分失败进入短冷却，天数变更立即失效），
///   天数 `0` 直接跳过；
/// - 判定前先静默增量同步目标文件夹头：新移入该夹的邮件会在本地记下入夹时间，
///   在其它端被移出该夹的邮件也会先从本地记录剔除；服务端确认删除后再移除本地记录。
///
/// 失败只记录日志、保留未确认的本地记录，下一轮再试：这是没人等着的后台杂务，不该弹错。
async fn sync_folder_headers_quietly(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    folder_id: u32,
    folder_path: &str,
) -> Result<(), String> {
    let account_id = account.id;
    match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            let token = ensure_graph_token(tokens, account).await?;
            let fp = folder_path.to_string();
            let (items, _) = tokio::task::spawn_blocking(move || {
                graph_client::fetch_folder_headers(&token, &fp, None)
            })
            .await
            .map_err(|e| format!("Graph 同步目标文件夹任务异常: {e}"))??;
            cache
                .run(move |c| {
                    c.commit_folder_headers_with_remote(account_id, folder_id, 1, &items, None)
                })
                .await
        }
        AuthBackend::Password => {
            let sec = load_account_secrets_async(data_dir, account).await?;
            let (cached_validity, cached_uids) = cache
                .run(move |c| {
                    let v = c
                        .folder_meta(folder_id)
                        .ok()
                        .flatten()
                        .map(|(_, v)| v)
                        .unwrap_or(0);
                    let uids = c.folder_cached_uids(folder_id).unwrap_or_default();
                    Ok((v, uids))
                })
                .await?;
            let (uid_validity, headers, live_uids, flag_snapshot) = tokio::time::timeout(
                Duration::from_secs(60),
                imap_client::fetch_folder_headers_incremental(
                    account,
                    &sec.imap_password,
                    folder_path,
                    Some((cached_validity, &cached_uids)),
                    None,
                ),
            )
            .await
            .map_err(|_| format!("静默同步 {folder_path} 超时"))??;
            cache
                .run(move |c| {
                    c.commit_folder_headers(
                        account_id,
                        folder_id,
                        uid_validity,
                        &headers,
                        Some(&live_uids),
                    )?;
                    reset_filter_state_on_uid_validity_change(
                        c,
                        account_id,
                        folder_id,
                        cached_validity,
                        uid_validity,
                    );
                    if let Some(flags) = flag_snapshot {
                        let _ = c.reconcile_folder_flags(
                            folder_id,
                            &flags.flagged_uids,
                            &flags.unseen_uids,
                        );
                    }
                    let has_more = c
                        .folder_cached_uids(folder_id)
                        .map(|known| live_uids.iter().any(|uid| !known.contains(uid)))
                        .unwrap_or(true);
                    let _ = c.set_folder_remote_cursor(folder_id, has_more, "");
                    Ok(())
                })
                .await
        }
    }
}

async fn auto_empty_after_sync(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    evt_tx: &EventSender,
) {
    let Ok(prefs) = load_preferences_async(data_dir).await else {
        return;
    };
    if !prefs.auto_empty_confirmed {
        return;
    }
    let roles = auto_empty::configured_roles(account);
    if roles.is_empty() {
        return;
    }
    let account_id = account.id;
    let folders = cache
        .run(move |c| Ok(c.list_folders(account_id).unwrap_or_default()))
        .await
        .unwrap_or_default();
    let now_ts = chrono::Utc::now().timestamp();
    for (role, days) in roles {
        let Some((folder_id, folder_path)) = auto_empty::target_folder(account, &folders, role)
        else {
            // 账号没有这个角色的文件夹（例如纯 IMAP 账号没有垃圾邮件箱）：跳过。
            continue;
        };
        if !auto_empty::throttle_begin(account.id, role, days) {
            continue;
        }
        if let Err(e) =
            sync_folder_headers_quietly(data_dir, cache, tokens, account, folder_id, &folder_path)
                .await
        {
            auto_empty::throttle_finish(account.id, role, days, false);
            eprintln!(
                "[auto-empty] 账号 {} 同步{}失败，跳过本轮自动清空: {e}",
                account.email,
                role.label()
            );
            continue;
        }
        let (expected_uid_validity, candidates) = cache
            .run(move |c| {
                let ev = c
                    .folder_meta(folder_id)
                    .ok()
                    .flatten()
                    .map(|(_, v)| v)
                    .unwrap_or(0);
                let cand = c
                    .folder_auto_empty_candidates(folder_id)
                    .unwrap_or_default();
                Ok((ev, cand))
            })
            .await
            .unwrap_or((0, Vec::new()));
        let Some(plan) = auto_empty::plan_deletions(account, role, &folders, &candidates, now_ts)
        else {
            auto_empty::throttle_finish(account.id, role, days, false);
            continue;
        };
        if plan.is_empty() {
            auto_empty::throttle_finish(account.id, role, days, true);
            continue;
        }
        let (uids, err) = match account.auth_backend {
            AuthBackend::MicrosoftGraphOAuth2 => match ensure_graph_token(tokens, account).await {
                Ok(token) => graph_auto_empty(&token, &plan).await,
                Err(e) => (Vec::new(), Some(e)),
            },
            AuthBackend::Password => match load_account_secrets_async(data_dir, account).await {
                Ok(sec) => {
                    let target_uids = plan.uids();
                    match tokio::time::timeout(
                        AUTO_EMPTY_IMAP_TIMEOUT,
                        imap_client::delete_uids_in_folder(
                            account,
                            &sec.imap_password,
                            &plan.folder_path,
                            expected_uid_validity,
                            &target_uids,
                        ),
                    )
                    .await
                    {
                        Ok(res) => res,
                        // 超时按失败处理：未确认的本地记录保留，下一轮再试。
                        Err(_) => (Vec::new(), Some("自动清空连接超时，已取消本轮".to_string())),
                    }
                }
                Err(e) => (Vec::new(), Some(e)),
            },
        };
        auto_empty::throttle_finish(account.id, role, days, err.is_none());
        if !uids.is_empty() {
            let plan_days = plan.days;
            let plan_cl = plan;
            let uids_cl = uids.clone();
            let (removed, updated_folders) = cache
                .run(move |c| {
                    let removed = apply_auto_empty_removals(c, &plan_cl, &uids_cl);
                    let list = if removed > 0 {
                        c.list_folders(account_id).ok()
                    } else {
                        None
                    };
                    Ok((removed, list))
                })
                .await
                .unwrap_or((0, None));
            let _ = evt_tx.send(WorkerEvent::Status {
                account_id: Some(account.id),
                text: format!(
                    "[{}] 已自动清空 {} 封移入{}超过 {} 天的邮件",
                    account.email,
                    uids.len(),
                    role.label(),
                    plan_days
                ),
            });
            if removed > 0 {
                if let Some(list) = updated_folders {
                    let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                        account_id: account.id,
                        folders: list,
                    });
                }
            }
        }
        if let Some(e) = err {
            eprintln!(
                "[auto-empty] 账号 {} 自动清空{}失败（已确认 {} 封已清理，其余本地记录保留）: {e}",
                account.email,
                role.label(),
                uids.len()
            );
        }
    }
}

/// Graph 侧的自动清空：对 `plan.due` 中已超期且带 `remote_id` 的邮件逐封执行
/// `permanentDelete`（`Mail.ReadWrite` 授权已在 OAuth 作用域里申请），只有收到
/// `204 No Content` 的邮件才算确认删除。返回 `(已确认本地 UID, 首个错误或预算未尽提示)`。
async fn graph_auto_empty(
    token: &str,
    plan: &auto_empty::AutoEmptyPlan,
) -> (Vec<u32>, Option<String>) {
    let mut confirmed = Vec::new();
    let mut first_err: Option<String> = None;
    let started = Instant::now();
    for cand in plan.due.iter().take(AUTO_EMPTY_GRAPH_BATCH) {
        if cand.remote_id.trim().is_empty() {
            continue;
        }
        if started.elapsed() >= AUTO_EMPTY_GRAPH_BUDGET {
            eprintln!("[auto-empty] Graph 删除超时预算用完，剩余邮件下一轮再试");
            first_err.get_or_insert_with(|| {
                "Graph 删除超时预算用完，剩余超期邮件下一轮再试".to_string()
            });
            break;
        }
        let token_for_delete = token.to_string();
        let folder = plan.folder_path.clone();
        let id_for_delete = cand.remote_id.clone();
        let res = tokio::task::spawn_blocking(move || {
            graph_client::permanent_delete_in_folder(&token_for_delete, &folder, &id_for_delete)
        })
        .await;
        match res {
            Ok(Ok(())) => confirmed.push(cand.uid),
            Ok(Err(e)) => {
                eprintln!(
                    "[auto-empty] Graph 永久删除 {} 失败，下一轮再试: {e}",
                    cand.remote_id
                );
                first_err.get_or_insert(e);
            }
            Err(e) => {
                eprintln!("[auto-empty] Graph 永久删除任务异常: {e}");
                first_err.get_or_insert_with(|| format!("Graph 永久删除任务异常: {e}"));
            }
        }
    }
    if plan.due.len() > AUTO_EMPTY_GRAPH_BATCH {
        first_err.get_or_insert_with(|| {
            format!("本轮已处理 Graph 上限 {AUTO_EMPTY_GRAPH_BATCH} 封，剩余超期邮件下一轮再试")
        });
    }
    (confirmed, first_err)
}

/// 服务端确认之后才动本地缓存：只移除确认过、且此刻仍在目标文件夹里的邮件，
/// `remove_message` 会顺带重算所在文件夹的未读与总数。返回实际移除的条数。
///
/// 复核用的是清理前重新读取的目标文件夹邮件表：计划与清理之间若发生过移动 /
/// 手动删除，那些记录已经不在列表里，不会再被当成清理对象。
fn apply_auto_empty_removals(
    cache: &mut CacheStore,
    plan: &auto_empty::AutoEmptyPlan,
    confirmed_uids: &[u32],
) -> usize {
    let current = cache
        .folder_auto_empty_candidates(plan.folder_id)
        .unwrap_or_default();
    let mut removed = 0;
    for message_id in auto_empty::removals_still_in_folder(plan, &current, confirmed_uids) {
        match cache.remove_message(message_id) {
            // 本地已经没有这条记录（例如上一轮清过）时不算移除。
            Ok(Some(_)) => removed += 1,
            Ok(None) => {}
            Err(e) => eprintln!("[auto-empty] 移除本地记录 {message_id} 失败: {e}"),
        }
    }
    removed
}

async fn sync_account_inner(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account_id: u32,
    user_initiated: bool,
    sync_coord: Option<&Arc<std::sync::Mutex<FolderSyncCoordinator>>>,
    evt_tx: &EventSender,
) {
    let Ok(account) = load_account_config_async(data_dir, account_id).await else {
        let _ = evt_tx.send(WorkerEvent::Error {
            account_id: Some(account_id),
            message: format!("账号 #{account_id} 未找到配置"),
        });
        return;
    };
    if !account.enabled {
        return;
    }

    let _ = evt_tx.send(WorkerEvent::Status {
        account_id: Some(account_id),
        text: format!("[{}] 正在同步文件夹与邮件头...", account.email),
    });

    let folders = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            let token = match ensure_graph_token(tokens, &account).await {
                Ok(t) => t,
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: format!("[{}] {e}", account.email),
                    });
                    return;
                }
            };
            let remote = tokio::task::spawn_blocking(move || graph_client::fetch_folders(&token))
                .await
                .unwrap_or_else(|e| Err(format!("Graph 文件夹任务异常: {e}")));
            match remote {
                Ok(list) => match cache
                    .run(move |c| c.sync_folders_with_flags(account_id, &list))
                    .await
                {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = evt_tx.send(WorkerEvent::Error {
                            account_id: Some(account_id),
                            message: format!("[{}] {e}", account.email),
                        });
                        return;
                    }
                },
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: format!("[{}] {e}", account.email),
                    });
                    return;
                }
            }
        }
        AuthBackend::Password => {
            let Ok(sec) = load_account_secrets_async(data_dir, &account).await else {
                let _ = evt_tx.send(WorkerEvent::Error {
                    account_id: Some(account_id),
                    message: format!("[{}] 缺少系统凭据", account.email),
                });
                return;
            };
            let remote_folders =
                match imap_client::fetch_folders(&account, &sec.imap_password).await {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = evt_tx.send(WorkerEvent::Error {
                            account_id: Some(account_id),
                            message: format!("[{}] {e}", account.email),
                        });
                        return;
                    }
                };
            match cache
                .run(move |c| c.sync_folders(account_id, &remote_folders))
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: format!("[{}] {e}", account.email),
                    });
                    return;
                }
            }
        }
    };

    let mut failed_folders = Vec::new();
    let mut inbox_folders_emitted = false;
    if let Some(inbox) = folders
        .iter()
        .find(|f| f.path.eq_ignore_ascii_case("INBOX") || f.name == "收件箱")
        .or_else(|| folders.first())
    {
        let page_size = pref_page_size_async(data_dir).await;
        let folder_guard = sync_coord
            .and_then(|coord| FolderSyncGuard::try_acquire(coord, inbox.id, true, Instant::now()));
        if sync_coord.is_some() && folder_guard.is_none() {
            // 已有同文件夹的同步任务正在执行（例如 SyncFolder / SyncUnifiedView），避免重叠拉取
            // 收件箱，由正在执行的同步负责提交最新邮件头并推送 FoldersLoaded。
        } else {
            let res = sync_folder_inner(
                data_dir,
                cache,
                tokens,
                &account,
                inbox.id,
                &inbox.path,
                page_size,
                user_initiated,
                evt_tx,
            )
            .await;
            if let Some(guard) = folder_guard {
                guard.finish(res.is_ok());
            }
            match res {
                Ok(()) => {
                    inbox_folders_emitted = true;
                }
                Err(err) => {
                    failed_folders.push((inbox.name.clone(), err));
                }
            }
        }
    }

    // 同步成功后调度自动清空（废纸篓 / 垃圾邮件）：按账号 + 角色节流，失败不影响同步结果。
    // 收件箱都没同步下来时先不清理，避免半途状态下按不完整的账号角色判断。
    if failed_folders.is_empty() {
        auto_empty_after_sync(data_dir, cache, tokens, &account, evt_tx).await;
    }

    // 审计第 20 项：账号同步成功后自动触发一次启用的 CardDAV 来源同步
    //（冷却期内不重复拉取；失败进入短冷却期）。
    if failed_folders.is_empty() {
        spawn_carddav_auto_sync(data_dir, evt_tx);
    }

    // `sync_folder_inner` 成功时已在末尾推送最新 `FoldersLoaded`，仅在未走成功分支
    //（例如无收件箱、同文件夹同步已在途跳过或收件箱同步失败）时兜底同步文件夹结构变化。
    if !inbox_folders_emitted {
        if let Ok(updated_folders) = cache.run(move |c| c.list_folders(account_id)).await {
            let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                account_id,
                folders: updated_folders,
            });
        }
    }
    let _ = evt_tx.send(WorkerEvent::AccountSyncFinished {
        account_id,
        user_initiated,
        failed_folders,
    });
}

/// 审计第 20 项：账号同步成功后触发一次启用的 CardDAV 来源自动同步。
/// 独立线程执行（配置读取与网络往返均不阻塞 Tokio 异步线程），带原子占位防重复启动线程，
/// 以及成功 / 失败冷却期；结果经 `Status` 事件回报到状态栏。
fn spawn_carddav_auto_sync(data_dir: &Path, evt_tx: &EventSender) {
    use std::sync::atomic::{AtomicBool, Ordering};

    static CARDDAV_AUTO_SYNC_RUNNING: AtomicBool = AtomicBool::new(false);

    if CARDDAV_AUTO_SYNC_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    struct CardDavSyncGuard;
    impl Drop for CardDavSyncGuard {
        fn drop(&mut self) {
            CARDDAV_AUTO_SYNC_RUNNING.store(false, Ordering::Release);
        }
    }
    let guard = CardDavSyncGuard;
    let data_dir = data_dir.to_path_buf();
    let evt_tx = evt_tx.clone();
    let spawned = std::thread::Builder::new()
        .name("kitemail-carddav-sync".to_string())
        .spawn(move || {
            let _guard = guard;
            let sources = config::load_preferences_in(&data_dir)
                .map(|prefs| prefs.contact_sources)
                .unwrap_or_default();
            if !sources.iter().any(|s| s.enabled) {
                return;
            }
            crate::carddav::sync_enabled_sources_auto(&sources, &data_dir, &|msg| {
                let _ = evt_tx.send(WorkerEvent::Status {
                    account_id: None,
                    text: msg,
                });
            });
        });
    let _ = spawned;
}

fn is_graph_not_found_error(err: &str) -> bool {
    err.contains("HTTP 404")
}

fn is_imap_nonexistent_mailbox_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("[nonexistent]")
        || lower.contains("unknown mailbox")
        || lower.contains("mailbox doesn't exist")
        || lower.contains("mailbox does not exist")
}

#[allow(clippy::too_many_arguments)]
async fn sync_folder_inner(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    folder_id: u32,
    folder_path: &str,
    page_size: usize,
    user_initiated: bool,
    evt_tx: &EventSender,
) -> Result<(), String> {
    let account_id = account.id;
    let folder_name = cache
        .run(move |c| {
            Ok(c.list_folders(account_id)
                .ok()
                .and_then(|list| list.into_iter().find(|f| f.id == folder_id).map(|f| f.name)))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| folder_path.to_string());
    // 历史下载窗口（审计第 6 项）：自动同步（启动、定时轮询、推送、后台索引）
    // 只按账号的 `download_window_days` 拉取邮件头，`0` 表示全部历史。用户显式
    // 同步与主动查看更早邮件不传下限，因此既有缓存与旧信分页都不受影响。
    let window_days = if user_initiated {
        0
    } else {
        account.download_window_days
    };
    let window_today = chrono::Utc::now().date_naive();
    let imap_window = crate::download_window::imap_since(window_days, window_today);
    let graph_window = crate::download_window::graph_since(window_days, window_today);
    let sync_res: Result<(), String> = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            let token = match ensure_graph_token(tokens, account).await {
                Ok(t) => t,
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::FolderSyncFailed {
                        account_id: account.id,
                        folder_id,
                        folder_path: folder_path.to_string(),
                        folder_name,
                        user_initiated,
                        removed_from_server: false,
                        message: format!("[{}] {e}", account.email),
                    });
                    return Err(e);
                }
            };
            let prev_cursor = cache
                .run(move |c| Ok(c.folder_remote_cursor(folder_id).ok().flatten()))
                .await
                .ok()
                .flatten();
            let prev_cached = prev_cursor
                .as_ref()
                .map(|(_, _, _, _, _, cnt)| *cnt)
                .unwrap_or(0);
            let prev_has_more = prev_cursor
                .as_ref()
                .is_some_and(|(_, _, more, _, _, _)| *more);
            let prev_next_link = prev_cursor
                .map(|(_, _, _, link, _, _)| link)
                .unwrap_or_default();
            let token_for_headers = token.clone();
            let fp = folder_path.to_string();
            let graph_window_for_fetch = graph_window.clone();
            let fetched = tokio::task::spawn_blocking(move || {
                graph_client::fetch_folder_headers(
                    &token_for_headers,
                    &fp,
                    graph_window_for_fetch.as_deref(),
                )
            })
            .await
            .unwrap_or_else(|e| Err(format!("Graph 拉取邮件头任务异常: {e}")));
            match fetched {
                Ok((items, next_link)) => {
                    let has_graph_window = graph_window.is_some();
                    // 传入 None 避免误删用户此前已预加载到本地的更早历史邮件。
                    cache
                        .run(move |c| {
                            let commit_res = c.commit_folder_headers_with_remote(
                                account_id, folder_id, 1, &items, None,
                            );
                            if commit_res.is_ok() {
                                let total_count = c
                                    .list_folders(account_id)
                                    .ok()
                                    .and_then(|list| {
                                        list.into_iter()
                                            .find(|f| f.id == folder_id)
                                            .map(|f| f.total_count)
                                    })
                                    .unwrap_or(0);
                                let cached_count = c
                                    .folder_remote_cursor(folder_id)
                                    .ok()
                                    .flatten()
                                    .map(|(_, _, _, _, _, cnt)| cnt)
                                    .unwrap_or(prev_cached);
                                let more_outside_window = has_graph_window
                                    && next_link.is_none()
                                    && total_count > cached_count;
                                if prev_cached <= 100 {
                                    let has_more = next_link.is_some() || more_outside_window;
                                    let _ = c.set_folder_remote_cursor(
                                        folder_id,
                                        has_more,
                                        next_link.as_deref().unwrap_or(""),
                                    );
                                } else if more_outside_window
                                    && (!prev_has_more || prev_next_link.is_empty())
                                {
                                    let _ = c.set_folder_remote_cursor(folder_id, true, "");
                                }
                            }
                            commit_res
                        })
                        .await
                }
                Err(e) if is_graph_not_found_error(&e) => {
                    if let Ok(Ok(remote_list)) =
                        tokio::task::spawn_blocking(move || graph_client::fetch_folders(&token))
                            .await
                    {
                        if !remote_list.is_empty()
                            && !remote_list.iter().any(|(f, _)| f.path == folder_path)
                        {
                            if let Ok(updated_folders) = cache
                                .run(move |c| c.sync_folders_with_flags(account_id, &remote_list))
                                .await
                            {
                                let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                                    account_id: account.id,
                                    folders: updated_folders,
                                });
                                let _ = evt_tx.send(WorkerEvent::FolderSyncFailed {
                                    account_id: account.id,
                                    folder_id,
                                    folder_path: folder_path.to_string(),
                                    folder_name,
                                    user_initiated,
                                    removed_from_server: true,
                                    message: e,
                                });
                                return Ok(());
                            }
                        }
                    }
                    Err(e)
                }
                Err(e) => Err(e),
            }
        }
        AuthBackend::Password => match load_account_secrets_async(data_dir, account).await {
            Ok(sec) => {
                let (cached_validity, cached_uids) = cache
                    .run(move |c| {
                        let v = c
                            .folder_meta(folder_id)
                            .ok()
                            .flatten()
                            .map(|(_, v)| v)
                            .unwrap_or(0);
                        let uids = c.folder_cached_uids(folder_id).unwrap_or_default();
                        Ok((v, uids))
                    })
                    .await
                    .unwrap_or_default();
                match tokio::time::timeout(
                    Duration::from_secs(60),
                    imap_client::fetch_folder_headers_incremental(
                        account,
                        &sec.imap_password,
                        folder_path,
                        Some((cached_validity, &cached_uids)),
                        imap_window.as_deref(),
                    ),
                )
                .await
                .unwrap_or_else(|_| Err("同步文件夹超时".to_string()))
                {
                    Ok((uid_validity, headers, live_uids, flag_snapshot)) => {
                        cache
                            .run(move |c| {
                                let commit_res = c.commit_folder_headers(
                                    account_id,
                                    folder_id,
                                    uid_validity,
                                    &headers,
                                    Some(&live_uids),
                                );
                                if commit_res.is_ok() {
                                    reset_filter_state_on_uid_validity_change(
                                        c,
                                        account_id,
                                        folder_id,
                                        cached_validity,
                                        uid_validity,
                                    );
                                    if let Some(flags) = flag_snapshot {
                                        let _ = c.reconcile_folder_flags(
                                            folder_id,
                                            &flags.flagged_uids,
                                            &flags.unseen_uids,
                                        );
                                    }
                                    let has_more = c
                                        .folder_cached_uids(folder_id)
                                        .map(|known| {
                                            live_uids.iter().any(|uid| !known.contains(uid))
                                        })
                                        .unwrap_or(true);
                                    let _ = c.set_folder_remote_cursor(folder_id, has_more, "");
                                }
                                commit_res
                            })
                            .await
                    }
                    Err(e) if is_imap_nonexistent_mailbox_error(&e) => {
                        if let Ok(remote_list) =
                            imap_client::fetch_folders(account, &sec.imap_password).await
                        {
                            if !remote_list.is_empty()
                                && !remote_list.iter().any(|f| f.path == folder_path)
                            {
                                if let Ok(updated_folders) = cache
                                    .run(move |c| c.sync_folders(account_id, &remote_list))
                                    .await
                                {
                                    let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                                        account_id: account.id,
                                        folders: updated_folders,
                                    });
                                    let _ = evt_tx.send(WorkerEvent::FolderSyncFailed {
                                        account_id: account.id,
                                        folder_id,
                                        folder_path: folder_path.to_string(),
                                        folder_name,
                                        user_initiated,
                                        removed_from_server: true,
                                        message: e,
                                    });
                                    return Ok(());
                                }
                            }
                        }
                        Err(e)
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
    };

    match sync_res {
        Ok(()) => {
            // 屏蔽发件人：同步成功的收件箱在推送列表与未读计数前先按名单把命中
            // 邮件移入废纸篓，移动结果（缓存已移除）决定随后的事件与新信通知。
            if is_inbox_folder(folder_path, &folder_name) {
                let mut batch_session = BatchImapSession::new();
                sweep_blocked_senders_in_folder_with_session(
                    data_dir,
                    cache,
                    tokens,
                    account,
                    folder_id,
                    folder_path,
                    &mut batch_session,
                    evt_tx,
                )
                .await;
                // 过滤规则排在屏蔽名单之后：已被移入废纸篓的邮件不再参与规则，
                // 只把新到邮件与待重试项交给规划器。
                let mut report = FilterRunReport::default();
                run_filter_rules_in_folder_with_session(
                    data_dir,
                    cache,
                    tokens,
                    account,
                    folder_id,
                    folder_path,
                    true,
                    &mut report,
                    &mut batch_session,
                    evt_tx,
                )
                .await;
                batch_session.close().await;
                if report.has_news() {
                    let _ = evt_tx.send(WorkerEvent::FilterRulesFinished {
                        account_id: Some(account.id),
                        report,
                    });
                }
            }
            if let Ok((page, folders)) = cache
                .run(move |c| {
                    Ok((
                        c.list_messages_page(folder_id, "", 0, page_size).ok(),
                        c.list_folders(account_id).ok(),
                    ))
                })
                .await
            {
                if let Some(page) = page {
                    let _ = evt_tx.send(WorkerEvent::MessagesPageLoaded {
                        request_id: 0,
                        page,
                    });
                }
                if let Some(folders) = folders {
                    let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                        account_id: account.id,
                        folders,
                    });
                }
            }
            let _ = evt_tx.send(WorkerEvent::FolderSynced {
                account_id: account.id,
                folder_id,
                folder_path: folder_path.to_string(),
                folder_name,
            });
            Ok(())
        }
        Err(e) => {
            let _ = evt_tx.send(WorkerEvent::FolderSyncFailed {
                account_id: account.id,
                folder_id,
                folder_path: folder_path.to_string(),
                folder_name,
                user_initiated,
                removed_from_server: false,
                message: format!("[{}] {e}", account.email),
            });
            Err(e)
        }
    }
}

/// 任务四：单文件夹历史批次失败信息（游标未推进，错误呈现由调用方决定）。
struct FolderBatchError {
    account_id: u32,
    account_email: String,
    message: String,
}

/// 任务四：单文件夹单批历史拉取（双协议共用，前台分页与后台索引都走这里）。
/// 读游标 → 载账号 → 拉取 → 提交缓存与游标 → 发 `FoldersLoaded` 刷新侧栏。
/// 返回 `Ok(None)` = 无需拉取（游标缺失 / 已无更早 / 账号不在允许范围）；
/// `Ok(Some((条数, 是否仍有更早)))` = 批次已提交；`Err` = 失败且游标未推进。
#[allow(clippy::too_many_arguments)]
async fn fetch_older_batch_for_folder(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    fid: u32,
    batch: usize,
    enforce_unified_scope: bool,
    uid_snapshot: &mut Option<(u32, Vec<u32>)>,
    evt_tx: &EventSender,
) -> Result<Option<(usize, bool)>, FolderBatchError> {
    let Some((account_id, folder_path, has_more_flag, next_link, min_cached_uid, _)) = cache
        .run(move |c| Ok(c.folder_remote_cursor(fid).ok().flatten()))
        .await
        .ok()
        .flatten()
    else {
        return Ok(None);
    };
    if !has_more_flag {
        return Ok(None);
    }
    let Ok(account) = load_account_config_async(data_dir, account_id).await else {
        return Ok(None);
    };
    // folder_id = 0 的统一视图路径与后台索引只覆盖 `enabled && in_unified` 的账号；
    // 指定 folder_id 的独立文件夹浏览不受限（退出统一视图的账号继续独立同步）。
    if enforce_unified_scope && !is_unified_scope_account(&account) {
        return Ok(None);
    }

    let res: Result<(usize, bool), String> = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => match ensure_graph_token(tokens, &account).await {
            Ok(token) => {
                let fetched = if !next_link.is_empty() {
                    let url = next_link.clone();
                    tokio::task::spawn_blocking(move || {
                        graph_client::fetch_folder_headers_next(&token, &url)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Graph 拉取历史邮件任务异常: {e}")))
                } else {
                    let fp = folder_path.clone();
                    let oldest_ts = cache
                        .run(move |c| Ok(c.folder_oldest_received_ts(fid).ok().flatten()))
                        .await
                        .ok()
                        .flatten();
                    tokio::task::spawn_blocking(move || match oldest_ts {
                        Some(ts) => {
                            let before = auto_empty::rfc3339(ts);
                            graph_client::fetch_folder_headers_before(&token, &fp, &before, batch)
                        }
                        None => graph_client::fetch_folder_headers(&token, &fp, None),
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Graph 拉取历史邮件任务异常: {e}")))
                };
                match fetched {
                    Ok((items, new_next)) => {
                        let count = items.len();
                        let more = new_next.is_some();
                        let acc_id = account.id;
                        cache
                            .run(move |c| {
                                c.commit_folder_headers_with_remote(acc_id, fid, 1, &items, None)?;
                                let _ = c.set_folder_remote_cursor(
                                    fid,
                                    more,
                                    new_next.as_deref().unwrap_or(""),
                                );
                                Ok((count, more))
                            })
                            .await
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        AuthBackend::Password => match min_cached_uid {
            None => {
                let _ = cache
                    .run(move |c| {
                        let _ = c.set_folder_remote_cursor(fid, false, "");
                        Ok(())
                    })
                    .await;
                // 游标已收口（无更早历史），与 Graph 空游标分支同样视为完成。
                Ok((0, false))
            }
            Some(before_uid) => match load_account_secrets_async(data_dir, &account).await {
                Ok(sec) => {
                    match cache
                        .run(move |c| {
                            let known = c.folder_cached_uids(fid)?;
                            let cached_validity = c
                                .folder_meta(fid)
                                .ok()
                                .flatten()
                                .map(|(_, validity)| validity)
                                .unwrap_or(0);
                            Ok((known, cached_validity))
                        })
                        .await
                    {
                        Err(e) => Err(e),
                        Ok((known, cached_validity)) => {
                            match imap_client::fetch_older_folder_headers_with_known(
                                &account,
                                &sec.imap_password,
                                &folder_path,
                                before_uid,
                                cached_validity,
                                batch,
                                uid_snapshot,
                                Some(&known),
                            )
                            .await
                            {
                                Ok((uid_validity, headers, has_more)) => {
                                    let count = headers.len();
                                    let acc_id = account.id;
                                    cache
                                        .run(move |c| {
                                            c.commit_folder_headers(
                                                acc_id,
                                                fid,
                                                uid_validity,
                                                &headers,
                                                None,
                                            )?;
                                            reset_filter_state_on_uid_validity_change(
                                                c,
                                                acc_id,
                                                fid,
                                                cached_validity,
                                                uid_validity,
                                            );
                                            let _ = c.set_folder_remote_cursor(fid, has_more, "");
                                            Ok((count, has_more))
                                        })
                                        .await
                                }
                                Err(e) if e == "UIDVALIDITY_CHANGED" => {
                                    let background_events = EventSender::noop();
                                    let _ = sync_folder_inner(
                                        data_dir,
                                        cache,
                                        tokens,
                                        &account,
                                        fid,
                                        &folder_path,
                                        batch,
                                        false,
                                        &background_events,
                                    )
                                    .await;
                                    Ok((0, true))
                                }
                                Err(e) => Err(e),
                            }
                        }
                    }
                }
                Err(e) => Err(e),
            },
        },
    };

    match res {
        Ok((count, more)) => {
            let acc_id = account.id;
            if let Ok(folders) = cache.run(move |c| c.list_folders(acc_id)).await {
                let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                    account_id: account.id,
                    folders,
                });
            }
            Ok(Some((count, more)))
        }
        Err(e) => Err(FolderBatchError {
            account_id: account.id,
            account_email: account.email.clone(),
            message: e,
        }),
    }
}

/// Fetch the next older batch (up to `limit`, default 100) from the remote server for `folder_id`
/// (`0` = all unified-scope inbox folders that still have older remote messages).
async fn load_older_messages_inner(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    folder_id: u32,
    limit: usize,
    evt_tx: &EventSender,
) {
    let batch = if limit == 0 { 100 } else { limit };
    let targets: Vec<u32> = if folder_id == 0 {
        cache
            .run(|c| Ok(c.list_inbox_folders_with_more_remote().unwrap_or_default()))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(fid, _, _)| fid)
            .collect()
    } else {
        vec![folder_id]
    };

    let mut total_fetched = 0usize;
    let mut any_more_remote = false;

    for fid in targets {
        match fetch_older_batch_for_folder(
            data_dir,
            cache,
            tokens,
            fid,
            batch,
            // 任务四：folder_id = 0 的统一分页只覆盖 `enabled && in_unified` 账号。
            folder_id == 0,
            &mut None,
            evt_tx,
        )
        .await
        {
            Ok(Some((count, more))) => {
                total_fetched += count;
                if more {
                    any_more_remote = true;
                }
            }
            Ok(None) => {}
            Err(err) => {
                let _ = evt_tx.send(WorkerEvent::Error {
                    account_id: Some(err.account_id),
                    message: format!("[{}] 加载更早邮件失败: {}", err.account_email, err.message),
                });
            }
        }
    }

    let _ = evt_tx.send(WorkerEvent::OlderMessagesLoaded {
        folder_id,
        fetched_count: total_fetched,
        has_more_remote: any_more_remote,
    });
}

/// 任务四：后台历史索引的会话内状态（worker 进程生命周期；重启自动清零，
/// 持久化游标续跑，对齐 Linux 本会话放弃语义）。
#[derive(Default)]
struct BackfillIndexState {
    /// folder_id -> 连续失败次数（成功一批即清零）。
    failures: HashMap<u32, u32>,
    /// 连续失败达 [`BACKFILL_HISTORY_TRIES`] 的文件夹：本次会话不再索引。
    abandoned: std::collections::HashSet<u32>,
    /// 上一批处理的文件夹：候选轮转的起点，避免大文件夹饿死其他账号。
    last_folder: Option<u32>,
    /// 已到历史下载窗口下限（审计第 6 项）的文件夹：本次会话不再向更早分页。
    /// 账号窗口天数变化后由 [`BackfillIndexState::sync_window_days`] 清空。
    window_hold: std::collections::HashSet<u32>,
    /// 生成 `window_hold` 时的账号窗口天数快照，用于识别「用户改大了窗口」。
    window_days: Vec<(u32, u32)>,
    uid_snapshots: HashMap<u32, Option<(u32, Vec<u32>)>>,
}

impl BackfillIndexState {
    /// 账号的历史下载窗口（天数）变化后，清空「已到窗口下限」的标记，让被停下的
    /// 文件夹重新进入后台索引；扩大窗口因此不必重启客户端即可续跑。
    fn sync_window_days(&mut self, days: Vec<(u32, u32)>) {
        if self.window_days != days {
            self.window_days = days;
            self.window_hold.clear();
        }
    }

    /// 登记一次批次失败；连续失败达 [`BACKFILL_HISTORY_TRIES`] 时放弃该文件夹
    /// 本次会话（游标保留），返回是否刚刚被放弃。
    fn record_failure(&mut self, folder_id: u32) -> bool {
        let count = self
            .failures
            .entry(folder_id)
            .and_modify(|c| *c += 1)
            .or_insert(1);
        if *count >= BACKFILL_HISTORY_TRIES {
            self.abandoned.insert(folder_id);
            self.failures.remove(&folder_id);
            return true;
        }
        false
    }

    /// 登记一次批次成功：清零该文件夹的连续失败计数。
    fn record_success(&mut self, folder_id: u32) {
        self.failures.remove(&folder_id);
    }
}

/// 任务四：从缓存候选中选出下一个后台索引批次目标。过滤账号不在统一视图
/// 范围（停用 / 退出统一视图）与本会话已放弃的文件夹；候选按文件夹 ID 升序，
/// 从 `last_folder` 之后轮转，避免大文件夹饿死其他账号。
fn select_backfill_target(
    candidates: &[(u32, u32, String)],
    allowed: &std::collections::HashSet<u32>,
    state: &BackfillIndexState,
) -> Option<u32> {
    let in_scope: Vec<u32> = candidates
        .iter()
        .filter(|(_, account_id, _)| allowed.contains(account_id))
        .filter(|(fid, _, _)| !state.abandoned.contains(fid))
        .filter(|(fid, _, _)| !state.window_hold.contains(fid))
        .map(|(fid, _, _)| *fid)
        .collect();
    match state.last_folder {
        Some(last) => in_scope
            .iter()
            .copied()
            .find(|fid| *fid > last)
            .or_else(|| in_scope.first().copied()),
        None => in_scope.first().copied(),
    }
}

/// 历史下载窗口（审计第 6 项）：该文件夹是否已经走到账号窗口的下限。
///
/// `download_window_days == 0`（全部历史）永不停止；否则以「该文件夹最老的
/// 缓存邮件」与窗口下限比较：已经缓存了比下限更早的邮件，就说明后台自动缓存
/// 已经越过边界，不必再向更早分页。没有缓存邮件时不下结论（交给正常同步）。
fn window_stops_older_paging(
    cache: &CacheStore,
    account: &AccountConfig,
    folder_id: u32,
    today: chrono::NaiveDate,
) -> bool {
    let days = account.download_window_days;
    if days == 0 {
        return false;
    }
    let Some(oldest) = cache.folder_oldest_received_ts(folder_id).ok().flatten() else {
        return false;
    };
    !crate::download_window::within(days, oldest, today)
}

/// 任务四：后台历史索引批次。每批只处理一个收件箱文件夹的
/// [`BACKFILL_HISTORY_BATCH`] 条；由 worker_loop 放到独立任务里执行（经由
/// `CacheHandle` 在 `spawn_blocking` 中短锁读写），不阻塞交互请求队列。完成后发
/// `BackfillHistoryBatchDone`，由 app 端决定是否续排下一批。失败时游标保留，
/// 连续失败 3 次放弃该文件夹本次会话并日志说明（不打扰界面）。
async fn backfill_history_batch_inner(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    state: &mut BackfillIndexState,
    evt_tx: &EventSender,
) {
    let accounts = load_accounts_async(data_dir).await.unwrap_or_default();
    let allowed: std::collections::HashSet<u32> = accounts
        .iter()
        .filter(|a| a.enabled)
        .map(|a| a.id)
        .collect();
    // 账号窗口天数变化（用户改大 / 改小历史下载范围）时重新评估窗口下限。
    state.sync_window_days(
        accounts
            .iter()
            .map(|a| (a.id, a.download_window_days))
            .collect(),
    );
    let folders = cache
        .run(|c| Ok(c.list_backfill_folders().unwrap_or_default()))
        .await
        .unwrap_or_default();
    let candidates: Vec<_> = folders
        .iter()
        .map(|(id, account, path, _)| (*id, *account, path.clone()))
        .collect();
    let Some(fid) = select_backfill_target(&candidates, &allowed, state) else {
        // 已无待索引目标（全部拉完 / 放弃 / 范围外）：通知 app 端停止续排。
        let _ = evt_tx.send(WorkerEvent::BackfillHistoryBatchDone {
            folder_id: 0,
            fetched_count: 0,
            body_only: false,
            has_more_remote: false,
        });
        return;
    };
    state.last_folder = Some(fid);

    if let Some((_, account_id, path, true)) = folders.iter().find(|(id, _, _, _)| *id == fid) {
        let matched_account = accounts
            .iter()
            .find(|a| a.id == *account_id && a.enabled)
            .cloned();
        if let Some(ref account) = matched_account {
            let background_events = EventSender::noop();
            let _ = sync_folder_inner(
                data_dir,
                cache,
                tokens,
                account,
                fid,
                path,
                BACKFILL_HISTORY_BATCH,
                false,
                &background_events,
            )
            .await;
        }
        let acc_id_opt = matched_account.as_ref().map(|a| a.id);
        let (acc_folders, remaining) = cache
            .run(move |c| {
                let acc_folders = acc_id_opt.and_then(|aid| c.list_folders(aid).ok());
                let remaining = c.list_backfill_folders().unwrap_or_default();
                Ok((acc_folders, remaining))
            })
            .await
            .unwrap_or((None, Vec::new()));
        if let (Some(aid), Some(list)) = (acc_id_opt, acc_folders) {
            let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                account_id: aid,
                folders: list,
            });
        }
        let still_uninitialized = remaining
            .iter()
            .any(|(id, _, _, uninitialized)| *id == fid && *uninitialized);
        if still_uninitialized {
            state.record_failure(fid);
        } else {
            state.record_success(fid);
        }
        let candidates: Vec<_> = remaining
            .into_iter()
            .map(|(id, account, path, _)| (id, account, path))
            .collect();
        let _ = evt_tx.send(WorkerEvent::BackfillHistoryBatchDone {
            folder_id: fid,
            fetched_count: 1,
            body_only: false,
            has_more_remote: select_backfill_target(&candidates, &allowed, state).is_some(),
        });
        return;
    }

    // 历史下载窗口（审计第 6 项）：该文件夹已缓存邮件比窗口下限还早时，后台
    // 不再向更早历史分页。游标保持不动，扩大窗口或用户主动查看更早邮件时照常继续。
    let folder_account = folders
        .iter()
        .find(|(id, _, _, _)| *id == fid)
        .and_then(|(_, account_id, _, _)| {
            accounts.iter().find(|a| a.id == *account_id && a.enabled)
        })
        .cloned();
    let today = chrono::Utc::now().date_naive();
    let folder_account_cl = folder_account.clone();
    let (window_hold, missing, validity) = cache
        .run(move |c| {
            let window_hold = folder_account_cl
                .as_ref()
                .is_some_and(|acc| window_stops_older_paging(c, acc, fid, today));
            let has_older = !window_hold
                && c.folder_remote_cursor(fid)
                    .ok()
                    .flatten()
                    .is_some_and(|(_, _, more, _, _, _)| more);
            let missing = if has_older {
                Vec::new()
            } else {
                let body_since = folder_account_cl.as_ref().and_then(|account| {
                    crate::download_window::floor_timestamp(account.download_window_days, today)
                });
                c.list_unindexed_messages(fid, 10, body_since)
                    .unwrap_or_default()
            };
            let validity = c
                .folder_meta(fid)
                .ok()
                .flatten()
                .map(|(_, validity)| validity)
                .unwrap_or(0);
            Ok((window_hold, missing, validity))
        })
        .await
        .unwrap_or((false, Vec::new(), 0));
    if window_hold {
        state.window_hold.insert(fid);
    }

    if !missing.is_empty() {
        let Some((_, account_id, path, _)) = folders.iter().find(|(id, _, _, _)| *id == fid) else {
            return;
        };
        let Some(account) = accounts.iter().find(|a| a.id == *account_id && a.enabled) else {
            return;
        };
        let trusted_receivers = crate::verify::trusted_receiver_domains(
            &crate::verify::account_receiver_domains(account),
        );
        type IndexFetchResult = (u32, Result<(String, Option<FetchedMessageBody>), String>);
        let results: Vec<IndexFetchResult> = match account.auth_backend {
            AuthBackend::Password => match load_account_secrets_async(data_dir, account).await {
                Ok(sec) => {
                    let uids: Vec<u32> = missing.iter().map(|(_, uid, _)| *uid).collect();
                    match imap_client::fetch_index_texts_batch(
                        account,
                        &sec.imap_password,
                        path,
                        &uids,
                        validity,
                    )
                    .await
                    {
                        Ok(batch) => {
                            let mut by_uid: std::collections::HashMap<
                                u32,
                                (String, Option<FetchedMessageBody>),
                            > = batch
                                .into_iter()
                                .map(|(uid, text, full)| (uid, (text, full)))
                                .collect();
                            missing
                                .into_iter()
                                .map(|(message_id, uid, _)| {
                                    let result = match by_uid.remove(&uid) {
                                        Some(pair) => Ok(pair),
                                        None => Err("服务器未返回索引正文".to_string()),
                                    };
                                    (message_id, result)
                                })
                                .collect()
                        }
                        Err(e) => missing
                            .into_iter()
                            .map(|(message_id, _, _)| (message_id, Err(e.clone())))
                            .collect(),
                    }
                }
                Err(e) => missing
                    .into_iter()
                    .map(|(message_id, _, _)| (message_id, Err(e.clone())))
                    .collect(),
            },
            AuthBackend::MicrosoftGraphOAuth2 => match ensure_graph_token(tokens, account).await {
                Ok(token) => {
                    let mut out = Vec::new();
                    for (message_id, _uid, remote_id) in missing {
                        if remote_id.is_empty() {
                            out.push((message_id, Err("缺少 Graph 邮件标识".to_string())));
                            continue;
                        }
                        let token = token.clone();
                        let trusted = trusted_receivers.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            graph_client::fetch_index_text(&token, &remote_id, &trusted)
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("Graph 索引任务异常: {e}")));
                        out.push((message_id, result));
                    }
                    out
                }
                Err(e) => missing
                    .into_iter()
                    .map(|(message_id, _, _)| (message_id, Err(e.clone())))
                    .collect(),
            },
        };
        let (stored_count, needs_resync) = cache
            .run(move |c| {
                let mut stored_count = 0usize;
                let mut needs_resync = false;
                for (message_id, result) in &results {
                    match result {
                        Ok((_text, Some(full))) => {
                            if c.store_message_body_with_html(
                                *message_id,
                                &full.body_text,
                                full.body_html.as_deref(),
                                &full.attachments,
                                full.unsubscribe_url.as_deref(),
                                full.unsubscribe_one_click,
                                full.auth_results.as_deref(),
                                full.receipt.as_ref(),
                                full.sender_check.as_ref(),
                            )
                            .is_ok()
                            {
                                stored_count += 1;
                            }
                        }
                        Ok((text, None)) => {
                            if c.store_index_text(*message_id, text).is_ok() {
                                stored_count += 1;
                            }
                        }
                        Err(e) if e == "UIDVALIDITY_CHANGED" || e == "服务器未返回索引正文" =>
                        {
                            needs_resync = true;
                        }
                        Err(e) => {
                            eprintln!("后台正文索引失败（文件夹 {fid}）: {e}");
                        }
                    }
                }
                Ok((stored_count, needs_resync))
            })
            .await
            .unwrap_or((0, false));
        if needs_resync {
            state.uid_snapshots.remove(&fid);
            let background_events = EventSender::noop();
            let _ = sync_folder_inner(
                data_dir,
                cache,
                tokens,
                account,
                fid,
                path,
                BACKFILL_HISTORY_BATCH,
                false,
                &background_events,
            )
            .await;
        }
        if stored_count > 0 {
            state.record_success(fid);
        } else {
            state.record_failure(fid);
        }
        let remaining: Vec<_> = cache
            .run(|c| Ok(c.list_backfill_folders().unwrap_or_default()))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(id, account, path, _)| (id, account, path))
            .collect();
        let _ = evt_tx.send(WorkerEvent::BackfillHistoryBatchDone {
            folder_id: fid,
            fetched_count: stored_count,
            body_only: true,
            has_more_remote: select_backfill_target(&remaining, &allowed, state).is_some(),
        });
        return;
    }

    if window_hold {
        // 已到历史下载窗口下限：本轮不请求更早历史，游标保持不动（界面仍可显式
        // 加载更早邮件，扩大窗口后下一轮自动续跑）。这里排除当前文件夹，避免
        // 后台在一批批空转。
        let remaining: Vec<_> = cache
            .run(|c| Ok(c.list_backfill_folders().unwrap_or_default()))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(id, account, path, _)| (id, account, path))
            .collect();
        let _ = evt_tx.send(WorkerEvent::BackfillHistoryBatchDone {
            folder_id: fid,
            fetched_count: 0,
            body_only: false,
            has_more_remote: select_backfill_target(&remaining, &allowed, state)
                .is_some_and(|next| next != fid),
        });
        return;
    }

    let outcome = fetch_older_batch_for_folder(
        data_dir,
        cache,
        tokens,
        fid,
        BACKFILL_HISTORY_BATCH,
        false,
        state.uid_snapshots.entry(fid).or_default(),
        evt_tx,
    )
    .await;

    let exclude_current = matches!(outcome, Ok(None));
    let mut fetched_count = 0usize;
    match outcome {
        Ok(Some((0, true))) => {
            // 空批次但服务端仍声称有更早历史：无实质进展，按失败计数防止紧循环空转。
            if state.record_failure(fid) {
                eprintln!(
                    "后台历史索引: 文件夹 {fid} 连续 {} 次空批次，本次会话放弃（游标保留，重启后自动续跑）",
                    BACKFILL_HISTORY_TRIES
                );
            }
        }
        Ok(Some((count, _more))) => {
            state.record_success(fid);
            fetched_count = count;
            if count > 0 {
                eprintln!("后台历史索引: 文件夹 {fid} 本批入库 {count} 封");
            }
        }
        Ok(None) => {
            // 游标缺失 / 账号已停用或退出统一视图：无工作量，游标保持不动。
        }
        Err(err) => {
            if state.record_failure(fid) {
                eprintln!(
                    "后台历史索引: 文件夹 {fid} 连续失败 {} 次，本次会话放弃（游标保留，重启后自动续跑）: {}",
                    BACKFILL_HISTORY_TRIES, err.message
                );
            } else {
                eprintln!(
                    "后台历史索引: 文件夹 {fid} 本批失败，游标保留待重试: {}",
                    err.message
                );
            }
        }
    }

    // 批次后是否仍有待索引目标（已过滤范围外与放弃的文件夹）。本批无实质进展
    // （游标缺失 / 账号停用或退出统一视图）时把该文件夹从回信中排除，避免 app
    // 与 worker 对同一候选空转；下一次触发（如账号重新启用）会重新纳入。
    let remaining: Vec<_> = cache
        .run(|c| Ok(c.list_backfill_folders().unwrap_or_default()))
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(id, account, path, _)| (id, account, path))
        .collect();
    let has_more_remote = select_backfill_target(&remaining, &allowed, state)
        .is_some_and(|next| !exclude_current || next != fid);
    let _ = evt_tx.send(WorkerEvent::BackfillHistoryBatchDone {
        folder_id: fid,
        fetched_count,
        body_only: false,
        has_more_remote,
    });
}

/// 启动恢复（对齐 Linux 退出落盘语义）：扫描发件箱中已到期的 Queued 记录直接进入
/// 投递；Sending / Uncertain / Failed 保持不动，避免重复投递或让用户误以为已投递。
/// 停用账号的记录保持 Queued 排队，等重新启用后由 `SetAccountEnabled` 触发续发。
/// 定时发送巡检的最长间隔：没有待发记录时，主循环仍每 30 秒醒一次。
const OUTBOX_TICK_MAX: Duration = Duration::from_secs(30);
/// 巡检的最短间隔：到期却没能投递（账号停用等）的记录会把「下次到期时间」压在
/// 过去，给个下限避免主循环空转。
const OUTBOX_TICK_MIN: Duration = Duration::from_secs(1);

/// WP-10-5：主循环本次该等多久——等到下一条定时记录到期，最多
/// [`OUTBOX_TICK_MAX`]。
fn next_outbox_wait(cache: &CacheStore) -> Duration {
    let now = chrono::Utc::now().timestamp();
    let wait = match cache.next_queued_send_at(now) {
        // 等到那一刻；已过期却没发出去的记录（例如账号被停用）不会出现在这里，
        // 于是自然退回固定间隔，避免空转查库。
        Ok(Some(at)) => Duration::from_secs((at - now).max(1) as u64),
        _ => OUTBOX_TICK_MAX,
    };
    wait.clamp(OUTBOX_TICK_MIN, OUTBOX_TICK_MAX)
}

/// WP-10-5：主循环每次醒来做一次到期巡检。只有确实存在到期记录时才读账号配置
/// 并异步派发投递，避免每 30 秒白读一次磁盘或阻塞写入通道。
async fn deliver_due_outbox_tick(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    outbox_slots: &SlotLocks,
    tasks: &TaskRegistry,
    background: Option<&BackgroundTasks>,
    evt_tx: &EventSender,
) {
    let now = chrono::Utc::now().timestamp();
    let has_due = cache
        .run(move |c| {
            Ok(c.list_due_queued_ids(None, now)
                .map(|ids| !ids.is_empty())
                .unwrap_or(false))
        })
        .await
        .unwrap_or(false);
    if !has_due {
        return;
    }
    let accounts = load_accounts_async(data_dir).await.unwrap_or_default();
    deliver_due_outbox(
        data_dir,
        cache,
        tokens,
        &accounts,
        outbox_slots,
        tasks,
        background,
        evt_tx,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn deliver_due_outbox(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    accounts: &[AccountConfig],
    outbox_slots: &SlotLocks,
    tasks: &TaskRegistry,
    background: Option<&BackgroundTasks>,
    evt_tx: &EventSender,
) {
    let now = chrono::Utc::now().timestamp();
    let enabled: std::collections::HashSet<u32> = accounts
        .iter()
        .filter(|a| a.enabled)
        .map(|a| a.id)
        .collect();
    let due = cache
        .run(move |c| Ok(c.list_due_queued_ids(None, now).unwrap_or_default()))
        .await
        .unwrap_or_default();
    for (account_id, outbox_id) in due {
        if !enabled.contains(&account_id) {
            continue;
        }
        let slot = outbox_slots.for_key(account_id);
        let data_dir = data_dir.to_path_buf();
        let cache = cache.clone();
        let tokens = tokens.clone();
        let bg = background.cloned();
        let evt_tx = evt_tx.clone();
        tasks.spawn(async move {
            let _guard = slot.lock().await;
            send_outbox_item(
                &data_dir,
                &cache,
                &tokens,
                account_id,
                outbox_id,
                bg.as_ref(),
                &evt_tx,
            )
            .await;
        });
    }
}

/// 已读回执（RFC 8098）：记录答复，并在需要时构造 MDN 投递。
///
/// 状态机：`Pending`（已发起投递、未确认）→ `Sent`（服务端确认受理）/
/// 保留 `Pending`（失败可重试）；拒绝直接写 `Refused`，此后不再询问。
#[allow(clippy::too_many_arguments)]
async fn answer_read_receipt(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account_id: u32,
    message_id: u32,
    send: bool,
    automatic: bool,
    evt_tx: &EventSender,
) {
    let emit = |answer: Option<crate::receipt::ReceiptAnswer>, result: Result<(), String>| {
        let _ = evt_tx.send(WorkerEvent::ReceiptAnswered {
            account_id,
            message_id,
            answer,
            result,
        });
    };

    let newest_first = pref_thread_newest_first_async(data_dir).await;
    // 每条退出路径都要回一个事件：界面靠它解除「在途」标记，否则卡片永久消失。
    let detail = match cache
        .run(move |c| c.get_message_detail_ordered(message_id, newest_first))
        .await
    {
        Ok(Some((detail, _, _))) => detail,
        Ok(None) => {
            eprintln!("已读回执: 本地缓存找不到邮件 {message_id}，跳过");
            emit(None, Ok(()));
            return;
        }
        Err(e) => {
            eprintln!("已读回执: 读取邮件详情失败: {e}");
            emit(None, Ok(()));
            return;
        }
    };
    let Some(mut request) = detail.receipt.clone() else {
        eprintln!("已读回执: 邮件 {message_id} 没有回执请求，跳过");
        emit(None, Ok(()));
        return;
    };
    // 回执里的 Original-Message-ID 以信头为准，缺失时退回本地缓存的 RFC Message-ID。
    if request.message_id.trim().is_empty() {
        request.message_id = detail
            .rfc_message_id
            .trim()
            .trim_matches(|c| c == '<' || c == '>')
            .to_string();
    }
    let key_mid = request.message_id.clone();

    if !send {
        let key_mid_cl = key_mid.clone();
        match cache
            .run(move |c| {
                c.set_receipt_answer(
                    message_id,
                    &key_mid_cl,
                    crate::receipt::ReceiptAnswer::Refused,
                )
            })
            .await
        {
            Ok(_) => emit(Some(crate::receipt::ReceiptAnswer::Refused), Ok(())),
            Err(e) => emit(None, Err(e)),
        }
        return;
    }

    // `never` 一律拦截发送；已发出或已拒绝的不再重复投递（幂等）。
    let policy = load_preferences_async(data_dir)
        .await
        .map(|p| crate::receipt::ReceiptPolicy::parse(&p.read_receipt_policy))
        .unwrap_or(crate::receipt::ReceiptPolicy::Ask);
    if policy == crate::receipt::ReceiptPolicy::Never {
        emit(None, Err("已读回执策略为 never，已拦截发送".to_string()));
        return;
    }
    if matches!(
        detail.receipt_answer,
        Some(crate::receipt::ReceiptAnswer::Sent | crate::receipt::ReceiptAnswer::Refused)
    ) {
        // 已经处理过：回报现有状态，界面按它重绘即可。
        emit(detail.receipt_answer, Ok(()));
        return;
    }

    let Ok(account) = load_account_config_async(data_dir, account_id).await else {
        emit(None, Err("缺少账号配置，无法发送已读回执".to_string()));
        return;
    };

    // 先落「待投递」：重启后仍可重试，且不会被误当成已发。
    let key_mid_pending = key_mid.clone();
    if let Err(e) = cache
        .run(move |c| {
            c.set_receipt_answer(
                message_id,
                &key_mid_pending,
                crate::receipt::ReceiptAnswer::Pending,
            )
        })
        .await
    {
        emit(None, Err(e));
        return;
    }

    // 回执从「来信实际投递到的本人身份」发出（To/Cc 中的账号地址或别名）。
    let identities = crate::receipt::account_identities(&account);
    let from = crate::receipt::address_list(&format!("{}, {}", detail.recipients, detail.cc))
        .into_iter()
        .find(|addr| identities.iter().any(|own| own.eq_ignore_ascii_case(addr)))
        .unwrap_or_else(|| account.email.clone());
    let subject = if detail.subject.trim().is_empty() {
        "已读回执".to_string()
    } else {
        format!("已读: {}", detail.subject.trim())
    };
    let mdn = crate::receipt::build_mdn_raw(&from, &subject, &request, automatic);
    let raw = mdn.into_bytes();

    let outcome = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => match ensure_graph_token(tokens, &account).await {
            Ok(token) => {
                let raw_cl = raw.clone();
                tokio::task::spawn_blocking(move || graph_client::send_raw_mime(&token, &raw_cl))
                    .await
                    .unwrap_or_else(|e| {
                        SendOutcome::Uncertain(format!("Graph 回执发送任务异常: {e}"))
                    })
            }
            Err(e) => SendOutcome::Failed(e),
        },
        AuthBackend::Password => match load_account_secrets_async(data_dir, &account).await {
            Ok(secrets) => {
                let smtp_pwd = if account.smtp_separate_credentials {
                    secrets
                        .smtp_password
                        .as_deref()
                        .filter(|password| !password.is_empty())
                        .unwrap_or("")
                } else {
                    secrets.imap_password.as_str()
                };
                smtp_client::send_raw_message(&account, smtp_pwd, &from, &request.to, &raw).await
            }
            Err(e) => SendOutcome::Failed(e),
        },
    };

    match outcome {
        SendOutcome::Accepted => {
            let key_mid_sent = key_mid.clone();
            match cache
                .run(move |c| {
                    c.set_receipt_answer(
                        message_id,
                        &key_mid_sent,
                        crate::receipt::ReceiptAnswer::Sent,
                    )
                })
                .await
            {
                Ok(_) => emit(Some(crate::receipt::ReceiptAnswer::Sent), Ok(())),
                Err(e) => emit(Some(crate::receipt::ReceiptAnswer::Pending), Err(e)),
            }
        }
        // 失败留在「待投递」：不标成功，用户可以再次发送。
        SendOutcome::Failed(e) | SendOutcome::Uncertain(e) => {
            emit(Some(crate::receipt::ReceiptAnswer::Pending), Err(e))
        }
    }
}

/// 自动投递路径（SendDraft 立即发送 / 启动恢复 / 重新启用账号续发）：
/// 仅领取仍处于 Queued 且已到期的记录，已被领取或未到期则静默跳过。
async fn send_outbox_item(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account_id: u32,
    outbox_id: u32,
    background: Option<&BackgroundTasks>,
    evt_tx: &EventSender,
) {
    let now = chrono::Utc::now().timestamp();
    let item = match cache
        .run(move |c| c.claim_outbox_for_delivery(outbox_id, now))
        .await
    {
        Ok(Some(item)) => item,
        Ok(None) => return,
        Err(e) => {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
            return;
        }
    };
    deliver_outbox_item(
        data_dir, cache, tokens, account_id, outbox_id, item, background, evt_tx,
    )
    .await;
}

/// 用户显式触发路径（手动重发 / 撤销倒计时到期的立即发送）：
/// Queued / Failed 均可领取，绕过到期检查。
async fn retry_outbox_item(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account_id: u32,
    outbox_id: u32,
    background: Option<&BackgroundTasks>,
    evt_tx: &EventSender,
) {
    match load_account_config_async(data_dir, account_id).await {
        Ok(account) if account.enabled => {}
        Ok(_) => {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: "账号已停用，无法重试发送".to_string(),
            });
            return;
        }
        Err(e) => {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
            return;
        }
    }
    let item = match cache
        .run(move |c| c.claim_outbox_for_retry(outbox_id))
        .await
    {
        Ok(Some(item)) => item,
        Ok(None) => return,
        Err(e) => {
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
            return;
        }
    };
    deliver_outbox_item(
        data_dir, cache, tokens, account_id, outbox_id, item, background, evt_tx,
    )
    .await;
}

fn resolve_send_due_ts(
    now_dt: chrono::DateTime<chrono::Utc>,
    timing: crate::SendTiming,
) -> (Option<i64>, bool) {
    match timing {
        crate::SendTiming::Immediate | crate::SendTiming::DelaySecs(0) => (None, false),
        crate::SendTiming::DelaySecs(secs) => {
            // 正数缓冲按 ceil(当前 UTC + 缓冲) 取整秒，避免截断导致后台提前 1 秒领取。
            let now = now_dt.timestamp();
            let ceil_now = now + i64::from(now_dt.timestamp_subsec_nanos() > 0);
            (Some(ceil_now + i64::from(secs)), false)
        }
        crate::SendTiming::ScheduledAt(ts) => (Some(ts), true),
    }
}

fn handle_undo_outbox_item(
    cache: &mut CacheStore,
    account_id: u32,
    outbox_id: u32,
    token: u64,
    evt_tx: &EventSender,
) {
    let result = match cache.undo_queued_outbox(account_id, outbox_id) {
        Ok(Some(draft_id)) => match cache.load_draft(draft_id) {
            Ok(Some(draft)) => Ok(crate::UndoOutboxOutcome::Restored { draft_id, draft }),
            Ok(None) => Err("已撤销发送，但读取恢复草稿失败".to_string()),
            Err(e) => Err(e),
        },
        Ok(None) => match cache.outbox_status(account_id, outbox_id) {
            Ok(Some(OutboxStatus::Sending)) => Ok(crate::UndoOutboxOutcome::AlreadySending),
            Ok(_) => Ok(crate::UndoOutboxOutcome::NotFound),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    };
    let success = matches!(result, Ok(crate::UndoOutboxOutcome::Restored { .. }));
    let _ = evt_tx.send(WorkerEvent::OutboxUndoResult {
        token,
        account_id,
        outbox_id,
        result,
    });
    if success {
        if let Ok(drafts) = cache.list_drafts() {
            let _ = evt_tx.send(WorkerEvent::DraftsUpdated { drafts });
        }
        if let Ok(items) = cache.list_outbox(account_id) {
            let _ = evt_tx.send(WorkerEvent::OutboxUpdated { account_id, items });
        }
    }
}

/// Determine whether an SMTP-sent message needs an explicit IMAP `APPEND (\Seen)`
/// to the Sent folder and resolve its target path.
fn resolve_imap_sent_append_target(
    account: &AccountConfig,
    discovered_sent: Option<String>,
) -> Option<String> {
    if account.auth_backend != AuthBackend::Password || account.special_folders.server_saves_sent {
        return None;
    }
    let configured = account.special_folders.sent.trim();
    if !configured.is_empty() {
        return Some(configured.to_string());
    }
    discovered_sent.filter(|p| !p.trim().is_empty())
}

/// 投递一条已领取（Sending）的发件箱记录。
#[allow(clippy::too_many_arguments)]
async fn deliver_outbox_item(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account_id: u32,
    outbox_id: u32,
    item: OutboxItem,
    background: Option<&BackgroundTasks>,
    evt_tx: &EventSender,
) {
    let Ok(account) = load_account_config_async(data_dir, account_id).await else {
        let _ = cache
            .run(move |c| c.update_outbox_status(outbox_id, OutboxStatus::Failed, "缺少账号配置"))
            .await;
        return;
    };

    // 停用账号：恢复 Queued 保持不动（不标 Failed），保留发件身份与正文，
    // 等重新启用账号后自动续发。
    if !account.enabled {
        if let Ok(outbox) = cache
            .run(move |c| {
                let _ =
                    c.update_outbox_status(outbox_id, OutboxStatus::Queued, "账号已停用，暂缓投递");
                c.list_outbox(account_id)
            })
            .await
        {
            let _ = evt_tx.send(WorkerEvent::OutboxUpdated {
                account_id,
                items: outbox,
            });
        }
        return;
    }

    if let Ok(outbox) = cache.run(move |c| c.list_outbox(account_id)).await {
        let _ = evt_tx.send(WorkerEvent::OutboxUpdated {
            account_id,
            items: outbox,
        });
    }

    // OpenPGP 发信前置准备（审计第 17 项）：按发件身份 + 全部收件人核对真实密钥，
    // 生成加密/签名计划。Err 表示必须拦截发送（缺密钥 / 引擎失败），保留可编辑草稿。
    let pgp_preparation = {
        let data_dir_pgp = data_dir.to_path_buf();
        let from_email = crate::pgp::extract_email_address(&item.from_addr)
            .unwrap_or_else(|| account.email.trim().to_string());
        let mut recipients: Vec<String> = Vec::new();
        for raw in [&item.to_addr, &item.cc_addr, &item.bcc_addr] {
            for part in raw.split([',', ';']) {
                if let Some(addr) = crate::pgp::extract_email_address(part) {
                    if !recipients.contains(&addr) {
                        recipients.push(addr);
                    }
                }
            }
        }
        tokio::task::spawn_blocking(move || {
            let prefs = config::load_preferences_in(&data_dir_pgp).unwrap_or_default();
            crate::pgp::plan_outbound(&prefs, &from_email, &recipients)
        })
        .await
        .unwrap_or_else(|e| Err(format!("OpenPGP 准备任务异常: {e}")))
    };

    let (outcome, sent_raw_rfc822, imap_password_for_sent) = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            // Graph 通道走 JSON 投递而非原始 MIME，暂不支持 OpenPGP 封装：
            // 有加密/签名计划时明确报错，绝不把明文误发出去。
            match pgp_preparation.as_ref() {
                Err(e) => (SendOutcome::Failed(e.clone()), None, None),
                Ok(prep) if prep.plan.is_some() => (
                    SendOutcome::Failed(
                        "Graph 发信通道暂不支持 OpenPGP 加密/签名，请改用 SMTP 账号或调整 OpenPGP 发件策略".to_string(),
                    ),
                    None,
                    None,
                ),
                _ => match ensure_graph_token(tokens, &account).await {
                    Ok(token) => {
                        let to_addr = item.to_addr.clone();
                        let cc_addrs = item.cc_addr.clone();
                        let bcc_addrs = item.bcc_addr.clone();
                        let reply_to = item.reply_to.clone();
                        let subject = item.subject.clone();
                        let body = item.body_text.clone();
                        let body_html = item.body_html.clone();
                        let atts = item.attachment_paths.clone();
                        let out = tokio::task::spawn_blocking(move || {
                            graph_client::send_message(
                                &token,
                                &to_addr,
                                &cc_addrs,
                                &bcc_addrs,
                                (!reply_to.trim().is_empty()).then_some(reply_to.as_str()),
                                &subject,
                                &body,
                                body_html.as_deref(),
                                &atts,
                            )
                        })
                        .await
                        .unwrap_or_else(|e| SendOutcome::Uncertain(format!("Graph 发信任务异常: {e}")));
                        (out, None, None)
                    }
                    Err(e) => (SendOutcome::Failed(e), None, None),
                },
            }
        }
        AuthBackend::Password => match pgp_preparation {
            Err(e) => (SendOutcome::Failed(e), None, None),
            Ok(prep) => match load_account_secrets_async(data_dir, &account).await {
                Ok(secrets) => {
                    let smtp_pwd = if account.smtp_separate_credentials {
                        secrets
                            .smtp_password
                            .as_deref()
                            .filter(|password| !password.is_empty())
                            .unwrap_or("")
                    } else {
                        secrets.imap_password.as_str()
                    };
                    let (out, raw) = smtp_client::send_message_with_raw(
                        &account,
                        smtp_pwd,
                        &item.to_addr,
                        &item.cc_addr,
                        &item.bcc_addr,
                        &item.subject,
                        &item.body_text,
                        &item.in_reply_to,
                        &item.from_addr,
                        &item.reply_to,
                        item.body_html.as_deref(),
                        &item.attachment_paths,
                        prep.plan,
                    )
                    .await;
                    (out, raw, Some(secrets.imap_password.clone()))
                }
                Err(e) => (SendOutcome::Failed(e), None, None),
            },
        },
    };

    match outcome {
        SendOutcome::Accepted => {
            let (discovered_sent, folders) = cache
                .run(move |c| {
                    let _ = c.delete_outbox(outbox_id);
                    let discovered_sent = c
                        .find_sent_folder(account_id)
                        .ok()
                        .flatten()
                        .map(|(_, path)| path);
                    let folders = c.list_folders(account_id).ok();
                    Ok((discovered_sent, folders))
                })
                .await
                .unwrap_or((None, None));
            let _ = evt_tx.send(WorkerEvent::DraftSent {
                account_id,
                outbox_id,
                subject: item.subject.clone(),
            });
            // 移植方案阶段 2：服务器确认接收后，保存已发副本属于独立操作；
            // 若 `server_saves_sent` 为 true（Gmail/Outlook/iCloud 等）则跳过 APPEND 避免重复；
            // 若 APPEND 失败发独立的副本失败事件，绝不将已发邮件标记为失败或重发。
            let mut appended_path: Option<String> = None;
            let mut append_failed = false;
            if let (Some(raw), Some(imap_pwd)) = (sent_raw_rfc822, imap_password_for_sent) {
                if let Some(sent_path) = resolve_imap_sent_append_target(&account, discovered_sent)
                {
                    if let Err(e) =
                        imap_client::append_sent_message(&account, &imap_pwd, &sent_path, &raw)
                            .await
                    {
                        append_failed = true;
                        let _ = evt_tx.send(WorkerEvent::SentCopySaveFailed {
                            account_id,
                            outbox_id,
                            subject: item.subject,
                            message: e,
                        });
                    } else {
                        appended_path = Some(sent_path);
                    }
                }
            }
            if !append_failed {
                if let (Some(bg), Some(folders)) = (background, folders) {
                    let sent_target = appended_path
                        .as_deref()
                        .and_then(|p| {
                            folders
                                .iter()
                                .find(|f| f.path.eq_ignore_ascii_case(p))
                                .map(|f| (f.id, f.path.clone()))
                        })
                        .or_else(|| {
                            resolve_account_role_folder(&account, &folders, Some(UnifiedView::Sent))
                        });
                    if let Some((sent_fid, sent_path)) = sent_target {
                        let delay = if appended_path.is_some() {
                            None
                        } else {
                            Some(SERVER_SAVES_SENT_SYNC_DELAY)
                        };
                        bg.schedule_sent_sync(account_id, sent_fid, sent_path, delay);
                    }
                }
            }
        }
        SendOutcome::Failed(err) => {
            let err_cl = err.clone();
            let _ = cache
                .run(move |c| c.update_outbox_status(outbox_id, OutboxStatus::Failed, &err_cl))
                .await;
            let _ = evt_tx.send(WorkerEvent::OutboxDeliveryFailed {
                account_id,
                outbox_id,
                status: OutboxStatus::Failed,
                subject: item.subject,
                message: err,
            });
        }
        SendOutcome::Uncertain(err) => {
            let err_cl = err.clone();
            let _ = cache
                .run(move |c| c.update_outbox_status(outbox_id, OutboxStatus::Uncertain, &err_cl))
                .await;
            let _ = evt_tx.send(WorkerEvent::OutboxDeliveryFailed {
                account_id,
                outbox_id,
                status: OutboxStatus::Uncertain,
                subject: item.subject,
                message: err,
            });
        }
    }

    if let Ok(outbox) = cache.run(move |c| c.list_outbox(account_id)).await {
        let _ = evt_tx.send(WorkerEvent::OutboxUpdated {
            account_id,
            items: outbox,
        });
    }
}

/// 按智能文件夹绑定的账号收窄跨文件夹搜索的账号作用域。
///
/// - 绑定为 `None`（全部账号）时保持启用账号列表不变；
/// - 绑定为 `Some(id)` 且该账号仍处于启用列表时，只保留该账号；
/// - 绑定账号已被停用或不存在时返回空列表（调用方以空结果兜底，
///   上层 UI 已通过 toast 提示用户重新绑定，不会回退为全部账号）。
fn scope_search_account_ids(enabled: Vec<u32>, account_id: Option<u32>) -> Vec<u32> {
    match account_id {
        None => enabled,
        Some(id) => {
            if enabled.contains(&id) {
                vec![id]
            } else {
                Vec::new()
            }
        }
    }
}

fn merge_filter_options(
    filter: MessageFilter,
    mut quick_filters: QuickFilterSet,
) -> QuickFilterSet {
    match filter {
        MessageFilter::All => quick_filters,
        MessageFilter::Unread => {
            quick_filters.unread = true;
            quick_filters
        }
        MessageFilter::Starred => {
            quick_filters.starred = true;
            quick_filters
        }
    }
}

/// F-7 RFC 8058 一键退订 POST（阻塞，须在后台线程执行）：
/// 以 `application/x-www-form-urlencoded` 提交 `List-Unsubscribe=One-Click`，
/// 仅 2xx 视为退订成功（对齐原版 `unsubscribe::action::one_click_post`）。
fn unsubscribe_one_click_post(url: &str) -> Result<(), String> {
    if !url
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("https://")
    {
        return Err("退订句柄不是 https 地址，无法执行一键退订".to_string());
    }
    let (builder, _) = crate::proxy::agent_builder(url);
    let agent = builder.redirects(0).build();
    let status = match agent
        .post(url)
        .set("User-Agent", "KiteMail/0.1")
        .timeout(std::time::Duration::from_secs(20))
        .send_form(&[("List-Unsubscribe", "One-Click")])
    {
        Ok(resp) => resp.status(),
        Err(ureq::Error::Status(code, _)) => code,
        Err(e) => return Err(e.to_string()),
    };
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(format!("退订服务器返回 HTTP {status}"))
    }
}

/// 将 Graph 服务端搜索命中的批处理邮件头写入缓存并按实际落库 UID 取回摘要，
/// 避免 32 位 UID 哈希碰撞触发线性探测后误返回碰撞的旧邮件。
fn commit_and_collect_remote_search_summaries(
    cache: &mut CacheStore,
    account_id: u32,
    folder_id: u32,
    batch: &[(crate::cache::CachedHeaderInput, String)],
) -> Vec<MessageSummary> {
    if batch.is_empty() {
        return Vec::new();
    }
    let before_uids = cache.folder_cached_uids(folder_id).unwrap_or_default();
    if cache
        .commit_folder_headers_with_remote(account_id, folder_id, 1, batch, None)
        .is_err()
    {
        return Vec::new();
    }
    let after_uids = cache.folder_cached_uids(folder_id).unwrap_or_default();

    let mut plain_uids: HashSet<u32> = HashSet::new();
    let mut wanted_remotes: HashSet<&str> = HashSet::new();
    for (h, rid) in batch {
        if rid.is_empty() {
            plain_uids.insert(h.uid);
        } else {
            wanted_remotes.insert(rid.as_str());
        }
    }

    let mut checked_uids: HashSet<u32> = HashSet::new();
    let mut matched_by_id: HashMap<u32, MessageSummary> = HashMap::new();
    let mut remaining_remotes: HashSet<&str> = wanted_remotes;

    #[allow(clippy::too_many_arguments)]
    fn inspect_uids(
        cache: &CacheStore,
        folder_id: u32,
        after_uids: &HashSet<u32>,
        plain_uids: &HashSet<u32>,
        uids: &[u32],
        checked_uids: &mut HashSet<u32>,
        remaining_remotes: &mut HashSet<&str>,
        matched_by_id: &mut HashMap<u32, MessageSummary>,
    ) {
        let query_uids: Vec<u32> = uids
            .iter()
            .copied()
            .filter(|uid| after_uids.contains(uid) && checked_uids.insert(*uid))
            .collect();
        if query_uids.is_empty() {
            return;
        }
        let Ok(summaries) = cache.list_summaries_by_uids(folder_id, &query_uids) else {
            return;
        };
        for summary in summaries {
            if plain_uids.contains(&summary.uid) {
                matched_by_id.insert(summary.id, summary);
            } else if !remaining_remotes.is_empty() {
                if let Ok(Some(rid)) = cache.get_message_remote_id(summary.id) {
                    if remaining_remotes.remove(rid.as_str()) {
                        matched_by_id.insert(summary.id, summary);
                    }
                }
            }
        }
    }

    // 1. 先检查名义 UID 与本次新落库 UID（覆盖无碰撞与首次碰撞线性探测场景）。
    let mut initial_candidates: Vec<u32> = batch
        .iter()
        .map(|(h, rid)| if rid.is_empty() { h.uid } else { h.uid.max(1) })
        .collect();
    initial_candidates.extend(after_uids.difference(&before_uids).copied());
    inspect_uids(
        cache,
        folder_id,
        &after_uids,
        &plain_uids,
        &initial_candidates,
        &mut checked_uids,
        &mut remaining_remotes,
        &mut matched_by_id,
    );

    // 2. 若某条记录此前已因碰撞落库在其他探测 UID（在 before_uids 中），沿线性探测链查找。
    if !remaining_remotes.is_empty() {
        let mut probe_candidates: Vec<u32> = Vec::new();
        for (h, rid) in batch {
            if rid.is_empty() || !remaining_remotes.contains(rid.as_str()) {
                continue;
            }
            let start = h.uid.max(1);
            let mut candidate = start.wrapping_add(1).max(1);
            let mut steps = 0usize;
            while candidate != start && after_uids.contains(&candidate) && steps < 256 {
                probe_candidates.push(candidate);
                candidate = candidate.wrapping_add(1).max(1);
                steps += 1;
            }
        }
        inspect_uids(
            cache,
            folder_id,
            &after_uids,
            &plain_uids,
            &probe_candidates,
            &mut checked_uids,
            &mut remaining_remotes,
            &mut matched_by_id,
        );
    }

    // 3. 极少数兜底：若探测链中间曾经删过邮件导致出现空洞，分片扫描其余 UID 直至全部匹配。
    if !remaining_remotes.is_empty() {
        let mut leftover: Vec<u32> = after_uids
            .iter()
            .copied()
            .filter(|uid| !checked_uids.contains(uid))
            .collect();
        leftover.sort_unstable();
        for chunk in leftover.chunks(200) {
            inspect_uids(
                cache,
                folder_id,
                &after_uids,
                &plain_uids,
                chunk,
                &mut checked_uids,
                &mut remaining_remotes,
                &mut matched_by_id,
            );
            if remaining_remotes.is_empty() {
                break;
            }
        }
    }

    let mut out: Vec<MessageSummary> = matched_by_id.into_values().collect();
    out.sort_by(|a, b| b.date_ts.cmp(&a.date_ts).then_with(|| b.uid.cmp(&a.uid)));
    out
}

/// Search remote IMAP / Graph servers for `query` concurrently across enabled accounts,
/// committing matched headers to the local cache so the user can open any hit immediately.
async fn search_server_inner(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    raw_query: &str,
    target_account_id: Option<u32>,
    evt_tx: &EventSender,
) {
    let parsed = SearchQuery::parse(raw_query);
    let search_text = {
        let s = parsed.server_search_text();
        if s.is_empty() {
            raw_query.trim().to_string()
        } else {
            s
        }
    };
    if search_text.chars().count() < 2 {
        let _ = evt_tx.send(WorkerEvent::ServerSearchResults {
            query: raw_query.to_string(),
            items: Vec::new(),
        });
        return;
    }

    let accounts: Vec<AccountConfig> = load_accounts_async(data_dir)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.enabled && target_account_id.is_none_or(|id| a.id == id))
        .collect();

    if accounts.is_empty() {
        let _ = evt_tx.send(WorkerEvent::ServerSearchResults {
            query: raw_query.to_string(),
            items: Vec::new(),
        });
        return;
    }

    let _ = evt_tx.send(WorkerEvent::Status {
        account_id: target_account_id,
        text: format!("正在服务端在线搜索「{search_text}」..."),
    });

    let futs = accounts.into_iter().map(|account| {
        let search_text = search_text.clone();
        async move {
            let account_id = account.id;
            let inbox = cache
                .run(move |c| Ok(c.find_inbox_folder(account_id).ok().flatten()))
                .await
                .ok()
                .flatten();
            let Some((inbox_id, inbox_path)) = inbox else {
                return Vec::new();
            };

            match account.auth_backend {
                AuthBackend::MicrosoftGraphOAuth2 => {
                    let Ok(token) = ensure_graph_token(tokens, &account).await else {
                        return Vec::new();
                    };
                    let q = search_text;
                    let res = tokio::task::spawn_blocking(move || {
                        graph_client::search_messages(&token, &q, 50)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Graph 搜索任务异常: {e}")));

                    let Ok(hits) = res else {
                        return Vec::new();
                    };
                    cache
                        .run(move |c| {
                            let folders = c.list_folders(account_id).unwrap_or_default();
                            let folder_id_by_graph_id: HashMap<&str, u32> =
                                folders.iter().map(|f| (f.path.as_str(), f.id)).collect();
                            let mut by_folder: HashMap<
                                u32,
                                Vec<(crate::cache::CachedHeaderInput, String)>,
                            > = HashMap::new();
                            for hit in hits {
                                if let Some(&local_fid) =
                                    folder_id_by_graph_id.get(hit.parent_folder_id.as_str())
                                {
                                    by_folder
                                        .entry(local_fid)
                                        .or_default()
                                        .push((hit.header, hit.remote_id));
                                }
                            }
                            let mut out = Vec::new();
                            for (local_fid, batch) in by_folder {
                                out.extend(commit_and_collect_remote_search_summaries(
                                    c, account_id, local_fid, &batch,
                                ));
                            }
                            Ok(out)
                        })
                        .await
                        .unwrap_or_default()
                }
                AuthBackend::Password => {
                    let Ok(sec) = load_account_secrets_async(data_dir, &account).await else {
                        return Vec::new();
                    };
                    let Ok(headers) = imap_client::search_folder_messages(
                        &account,
                        &sec.imap_password,
                        &inbox_path,
                        &search_text,
                        50,
                    )
                    .await
                    else {
                        return Vec::new();
                    };
                    let uids: Vec<u32> = headers.iter().map(|h| h.uid).collect();
                    cache
                        .run(move |c| {
                            let uid_validity = c
                                .folder_meta(inbox_id)
                                .ok()
                                .flatten()
                                .map(|(_, v)| v)
                                .unwrap_or(1)
                                .max(1);
                            let _ = c.commit_folder_headers(
                                account_id,
                                inbox_id,
                                uid_validity,
                                &headers,
                                None,
                            );
                            Ok(c.list_summaries_by_uids(inbox_id, &uids)
                                .unwrap_or_default())
                        })
                        .await
                        .unwrap_or_default()
                }
            }
        }
    });

    let per_account_hits = futures::future::join_all(futs).await;
    let mut all_hits: Vec<MessageSummary> = Vec::new();
    let mut seen_keys: std::collections::HashSet<(u32, u32)> = std::collections::HashSet::new();
    for hits in per_account_hits {
        for item in hits {
            if seen_keys.insert((item.account_id, item.uid)) {
                all_hits.push(item);
            }
        }
    }

    all_hits.sort_by(|a, b| b.date_ts.cmp(&a.date_ts).then_with(|| b.uid.cmp(&a.uid)));
    let count = all_hits.len();
    let _ = evt_tx.send(WorkerEvent::ServerSearchResults {
        query: raw_query.to_string(),
        items: all_hits,
    });
    let _ = evt_tx.send(WorkerEvent::Status {
        account_id: target_account_id,
        text: format!("服务端搜索完成，命中 {count} 封邮件"),
    });
}

fn load_account_config(data_dir: &Path, account_id: u32) -> Result<AccountConfig, String> {
    let accounts = config::load_accounts_in(data_dir)?;
    accounts
        .into_iter()
        .find(|a| a.id == account_id)
        .ok_or_else(|| format!("找不到账号 ID {account_id}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn scope_search_account_ids_keeps_all_when_unbound() {
        assert_eq!(
            super::scope_search_account_ids(vec![1, 2, 3], None),
            vec![1, 2, 3]
        );
        assert_eq!(
            super::scope_search_account_ids(Vec::new(), None),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn scope_search_account_ids_narrows_to_bound_account() {
        assert_eq!(
            super::scope_search_account_ids(vec![1, 2, 3], Some(2)),
            vec![2]
        );
    }

    #[test]
    fn scope_search_account_ids_empty_for_disabled_or_missing_account() {
        // 绑定账号已停用：不在启用列表内，返回空（不回退成全部账号）。
        assert_eq!(
            super::scope_search_account_ids(vec![1, 3], Some(2)),
            Vec::<u32>::new()
        );
        // 绑定账号不存在。
        assert_eq!(
            super::scope_search_account_ids(vec![], Some(1)),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn credential_check_tracks_target_email_for_manual_edits() {
        let old = super::AccountConfig {
            id: 42,
            email: "alice@example.com".into(),
            ..Default::default()
        };
        let mut edited = old.clone();
        assert!(!super::needs_target_credential_check(
            &edited,
            std::slice::from_ref(&old)
        ));
        edited.email = " ALICE@EXAMPLE.COM ".into();
        edited.imap_host = "different.example.com".into();
        assert!(!super::needs_target_credential_check(
            &edited,
            std::slice::from_ref(&old)
        ));
        edited.email = "bob@example.com".into();
        assert!(super::needs_target_credential_check(
            &edited,
            std::slice::from_ref(&old)
        ));
        edited.id = 43;
        assert!(super::needs_target_credential_check(&edited, &[old]));
    }
    use super::*;

    /// 审计第 6 项：定时轮询与实时推送同时到达时，同一账号只排一次同步；
    /// 用户手动同步不合并。
    #[test]
    fn account_sync_dedupe_merges_concurrent_auto_sync() {
        let mut dedupe = AccountSyncDedupe::default();
        // 定时轮询先到，占位成功。
        assert!(dedupe.try_begin(7, true));
        // 推送紧接着到达：合并到已经排队的同步，不再重复排队。
        assert!(!dedupe.try_begin(7, true));
        // 其他账号互不影响。
        assert!(dedupe.try_begin(8, true));
        // 用户手动同步即使在同一账号也不被吞掉（引用计数增至 2）。
        assert!(dedupe.try_begin(7, false));
        // 仅完成其中一次同步时计数降至 1，另一路仍在途，自动同步仍需合并。
        dedupe.finish(7);
        assert!(!dedupe.try_begin(7, true));
        // 两次都完成后计数归零，下一次自动同步照常放行。
        dedupe.finish(7);
        dedupe.finish(8);
        assert!(dedupe.try_begin(7, true));
        dedupe.clear();
        assert!(dedupe.try_begin(7, true));
    }

    /// 审计第 6 项：到窗口下限的文件夹退出后台候选；账号窗口天数变化后
    /// （用户在界面改大范围）重新回到候选，不必重启客户端。
    #[test]
    fn backfill_window_hold_follows_account_window_days() {
        let mut state = BackfillIndexState::default();
        state.sync_window_days(vec![(1, 30)]);
        state.window_hold.insert(11);
        let candidates = [(11, 1, "INBOX".to_string()), (12, 1, "Archive".to_string())];
        let allowed: std::collections::HashSet<u32> = [1].into_iter().collect();
        assert_eq!(
            select_backfill_target(&candidates, &allowed, &state),
            Some(12)
        );

        // 窗口天数没变：保持停下。
        state.sync_window_days(vec![(1, 30)]);
        assert_eq!(
            select_backfill_target(&candidates, &allowed, &state),
            Some(12)
        );

        // 用户把窗口改大（30 → 365）：清空停下的标记，11 重新进入轮转。
        state.sync_window_days(vec![(1, 365)]);
        assert!(state.window_hold.is_empty());
        state.last_folder = None;
        assert_eq!(
            select_backfill_target(&candidates, &allowed, &state),
            Some(11)
        );
    }

    #[cfg(windows)]
    #[test]
    fn forward_cleanup_rejects_junction_directory() {
        let root =
            std::env::temp_dir().join(format!("kitemail-junction-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("target");
        let junction = root.join("junction");
        std::fs::create_dir(&target).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!is_plain_directory(&junction));
        std::fs::remove_dir(&junction).unwrap();
        std::fs::remove_dir(target).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn forward_cleanup_preserves_references_and_recent_files() {
        let root = std::env::temp_dir().join(format!(
            "kitemail-forward-cleanup-test-{}",
            std::process::id()
        ));
        let cache = CacheStore::open_for_data_dir(&root).unwrap();
        let dir = root.join("forward-attachments").join("1-2-3");
        std::fs::create_dir_all(&dir).unwrap();
        let kept = dir.join("kept.txt");
        let unused = dir.join("unused.txt");
        let unrelated_dir = root.join("forward-attachments").join("other");
        std::fs::create_dir_all(&unrelated_dir).unwrap();
        let unrelated = unrelated_dir.join("other.txt");
        std::fs::write(&unrelated, b"synthetic").unwrap();
        std::fs::write(&kept, b"synthetic").unwrap();
        std::fs::write(&unused, b"synthetic").unwrap();
        let template = crate::MailTemplate {
            attachment_paths: vec![kept.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let mut cache = cache;
        cache.upsert_template(&template).unwrap();
        prune_forward_copies(&root, &cache).unwrap();
        assert!(unused.exists());
        let missing = crate::MailTemplate {
            attachment_paths: vec![dir.join("missing.txt").to_string_lossy().into_owned()],
            ..Default::default()
        };
        let missing_id = cache.upsert_template(&missing).unwrap();
        prune_forward_copies_at(
            &root,
            &cache,
            std::time::SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60),
        )
        .unwrap();
        assert!(kept.exists());
        assert!(!unused.exists());
        assert!(unrelated.exists());
        cache.delete_template(missing_id).unwrap();
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exported_attachment_has_internet_origin_on_windows() {
        let dir = std::env::temp_dir().join(format!("kitemail-export-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("附件.txt");
        write_exported_attachment(&path, b"synthetic attachment").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"synthetic attachment");
        write_exported_attachment(&path, b"replacement").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        #[cfg(windows)]
        {
            let mut stream = path.as_os_str().to_os_string();
            stream.push(":Zone.Identifier");
            assert_eq!(
                std::fs::read(stream).unwrap(),
                b"[ZoneTransfer]\r\nZoneId=3\r\n"
            );
        }
        assert!(write_exported_attachment(&dir.join("missing").join("file"), b"x").is_err());
        let existing_dir = dir.join("existing");
        std::fs::create_dir(&existing_dir).unwrap();
        assert!(write_exported_attachment(&existing_dir, b"x").is_err());
        assert!(existing_dir.is_dir());
        std::fs::remove_dir(existing_dir).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn token_cache_does_not_cross_account_or_client_identity() {
        let cache = SharedTokenCache::default();
        let account = AccountConfig {
            id: 17,
            email: "alice@example.invalid".into(),
            oauth_client_id: "client-a".into(),
            ..Default::default()
        };
        cache
            .insert(
                &account,
                "synthetic-token".into(),
                Instant::now() + Duration::from_secs(60),
            )
            .await;
        assert_eq!(
            cache.cached_valid_token(&account).await.as_deref(),
            Some("synthetic-token")
        );
        let mut changed = account.clone();
        changed.email = "bob@example.invalid".into();
        assert!(cache.cached_valid_token(&changed).await.is_none());
        changed = account.clone();
        changed.oauth_client_id = "client-b".into();
        assert!(cache.cached_valid_token(&changed).await.is_none());
        changed = account.clone();
        changed.imap_host = "attacker.invalid".into();
        assert!(cache.cached_valid_token(&changed).await.is_none());
    }

    fn account(id: u32, email: &str) -> AccountConfig {
        AccountConfig {
            id,
            email: email.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn resolve_send_due_ts_uses_ceil_for_positive_delay_and_preserves_schedule() {
        use chrono::TimeZone;
        let exact = chrono::Utc
            .timestamp_opt(1_700_000_000, 0)
            .single()
            .unwrap();
        assert_eq!(
            resolve_send_due_ts(exact, crate::SendTiming::Immediate),
            (None, false)
        );
        assert_eq!(
            resolve_send_due_ts(exact, crate::SendTiming::DelaySecs(0)),
            (None, false)
        );
        assert_eq!(
            resolve_send_due_ts(exact, crate::SendTiming::DelaySecs(5)),
            (Some(1_700_000_005), false)
        );
        let subsec = chrono::Utc
            .timestamp_opt(1_700_000_000, 250_000_000)
            .single()
            .unwrap();
        assert_eq!(
            resolve_send_due_ts(subsec, crate::SendTiming::DelaySecs(5)),
            (Some(1_700_000_006), false)
        );
        assert_eq!(
            resolve_send_due_ts(subsec, crate::SendTiming::ScheduledAt(1_700_003_600)),
            (Some(1_700_003_600), true)
        );
    }

    #[test]
    fn undo_outbox_is_prioritized_over_due_delivery_tick() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("hylki-undo-prio-{}-{unique}", std::process::id()));
        let mut cache = CacheStore::open_for_data_dir(&dir).unwrap();
        let past_due = chrono::Utc::now().timestamp() - 10;
        let outbox_id = cache
            .enqueue_outbox_from_draft(
                1,
                "to@example.com",
                "",
                "",
                "临界撤销",
                "正文",
                "",
                "",
                "",
                "markdown",
                None,
                &[],
                past_due - 5,
                Some(past_due),
                None,
            )
            .unwrap();
        drop(cache);

        let worker = MailWorkerHandle::spawn(dir.clone()).unwrap();
        worker
            .send_checked(MailRequest::UndoOutboxItem {
                account_id: 1,
                outbox_id,
                token: 42,
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut outcome = None;
        while Instant::now() < deadline && outcome.is_none() {
            for evt in worker.drain_events() {
                if let WorkerEvent::OutboxUndoResult {
                    token: 42, result, ..
                } = evt
                {
                    outcome = Some(result);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(
            outcome,
            Some(Ok(crate::UndoOutboxOutcome::Restored { ref draft, .. })) if draft.body_format == "markdown"
        ));
        drop(worker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn graceful_quit_preserves_queued_send_at_and_stops_processing_requests() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("hylki-quit-{}-{unique}", std::process::id()));
        let mut cache = CacheStore::open_for_data_dir(&dir).unwrap();
        let future_ts = chrono::Utc::now().timestamp() + 3600;
        let id = cache
            .enqueue_outbox(
                1,
                "to@example.com",
                "",
                "",
                "待发",
                "正文",
                "",
                &[],
                1,
                Some(future_ts),
            )
            .unwrap();
        drop(cache);

        let worker = MailWorkerHandle::spawn(dir.clone()).unwrap();
        worker.send_checked(MailRequest::PrepareQuit).unwrap();
        worker.send(MailRequest::DeleteOutboxItem {
            account_id: 1,
            outbox_id: id,
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut prepared = false;
        loop {
            prepared |= worker
                .drain_events()
                .into_iter()
                .any(|event| matches!(event, WorkerEvent::QuitPrepared { result: Ok(()) }));
            if prepared && worker.send_checked(MailRequest::LoadAllCached).is_err() {
                break;
            }
            assert!(Instant::now() < deadline, "后台线程应在完成退出准备后停止");
            std::thread::sleep(Duration::from_millis(10));
        }

        let cache = CacheStore::open_for_data_dir_existing(&dir).unwrap();
        assert!(cache.list_due_queued_ids(None, 1).unwrap().is_empty());
        assert_eq!(
            cache
                .list_outbox(1)
                .unwrap()
                .first()
                .and_then(|i| i.send_at),
            Some(future_ts)
        );
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oauth_reauthorize_same_email_binds_editing_account() {
        // 任务二：同邮箱重授权 -> 更新原账号（忽略大小写）。
        let existing = vec![account(3, "User@Outlook.com")];
        let resolved = resolve_oauth_account_match(Some(3), &existing, "user@outlook.com");
        assert_eq!(resolved, Ok(OAuthAccountMatch::Bind(3)));
    }

    #[test]
    fn oauth_reauthorize_different_email_is_rejected() {
        // 任务二：异邮箱重授权（无论是否命中其他账号）-> 保留原账号不动。
        let existing = vec![account(3, "a@outlook.com"), account(7, "b@outlook.com")];
        // 返回邮箱命中了另一个已有账号：仍拒绝换绑，避免把 A 的身份改成 B。
        assert_eq!(
            resolve_oauth_account_match(Some(3), &existing, "b@outlook.com"),
            Ok(OAuthAccountMatch::Rejected)
        );
        // 返回邮箱是本地没有的新邮箱：同样拒绝换绑。
        assert_eq!(
            resolve_oauth_account_match(Some(3), &existing, "new@gmail.com"),
            Ok(OAuthAccountMatch::Rejected)
        );
    }

    #[test]
    fn oauth_add_flow_rejects_existing_email_or_allocates_new_id() {
        // 添加账号流程：返回邮箱命中已有账号时报“已存在”（不静默覆盖），
        // 全新邮箱则分配新账号 ID。
        let existing = vec![account(3, "a@outlook.com")];
        assert_eq!(
            resolve_oauth_account_match(None, &existing, "A@OUTLOOK.COM"),
            Err("Account A@OUTLOOK.COM already exists".to_string())
        );
        assert_eq!(
            resolve_oauth_account_match(None, &existing, "fresh@outlook.com"),
            Ok(OAuthAccountMatch::Bind(4))
        );
    }

    /// 任务四：统一视图账号范围 = 已启用且加入统一收件箱。
    #[test]
    fn unified_scope_requires_enabled_and_in_unified() {
        let mut acc = account(1, "a@qq.com");
        assert!(is_unified_scope_account(&acc));
        acc.enabled = false;
        assert!(!is_unified_scope_account(&acc), "停用账号不在统一视图范围");
        acc.enabled = true;
        acc.in_unified = false;
        assert!(
            !is_unified_scope_account(&acc),
            "退出统一视图的账号不在范围"
        );
    }

    /// 任务四：连续失败达 BACKFILL_HISTORY_TRIES 次放弃文件夹本次会话；
    /// 成功一批即清零计数，不会误伤偶发失败的文件夹。
    #[test]
    fn backfill_gives_up_folder_after_consecutive_failures() {
        let mut state = BackfillIndexState::default();
        assert!(!state.record_failure(7), "第 1 次失败不放弃");
        assert!(!state.record_failure(7), "第 2 次失败不放弃");
        assert!(state.record_failure(7), "第 3 次连续失败放弃该文件夹");
        assert!(state.abandoned.contains(&7));

        // 放弃后不再计数；成功清零的文件夹重新从头计数。
        assert!(!state.record_failure(7), "已放弃的文件夹重新计数");
        state.record_success(7);
        assert!(!state.record_failure(7), "成功后计数从零开始");
        assert!(!state.record_failure(7));
        assert!(state.record_failure(7));
    }

    /// 任务四：批次目标在候选间轮转，跳过范围外账号与本会话放弃的文件夹。
    #[test]
    fn backfill_target_rotates_and_skips_out_of_scope_folders() {
        let mut state = BackfillIndexState::default();
        let candidates = vec![
            (1u32, 10u32, "INBOX".to_string()),
            (2, 11, "INBOX".to_string()),
            (3, 10, "INBOX".to_string()),
        ];
        // 账号 11 停用 / 退出统一视图：只有账号 10 的文件夹（1、3）在范围。
        let allowed: std::collections::HashSet<u32> = [10u32].into_iter().collect();

        assert_eq!(
            select_backfill_target(&candidates, &allowed, &state),
            Some(1)
        );
        state.last_folder = Some(1);
        assert_eq!(
            select_backfill_target(&candidates, &allowed, &state),
            Some(3)
        );
        state.last_folder = Some(3);
        // 轮转到末尾后回到队首（避免大文件夹独占后台索引）。
        assert_eq!(
            select_backfill_target(&candidates, &allowed, &state),
            Some(1)
        );

        // 放弃文件夹 1 后只剩 3；全部放弃 / 范围外时无目标。
        state.abandoned.insert(1);
        state.last_folder = Some(3);
        assert_eq!(
            select_backfill_target(&candidates, &allowed, &state),
            Some(3)
        );
        state.abandoned.insert(3);
        assert_eq!(select_backfill_target(&candidates, &allowed, &state), None);
    }

    #[test]
    fn resolve_imap_sent_append_target_respects_server_saves_sent_and_override() {
        let mut account = AccountConfig {
            auth_backend: AuthBackend::Password,
            ..Default::default()
        };
        account.special_folders.server_saves_sent = true;
        assert_eq!(
            resolve_imap_sent_append_target(&account, Some("Sent".to_string())),
            None
        );

        account.special_folders.server_saves_sent = false;
        assert_eq!(
            resolve_imap_sent_append_target(&account, Some("Sent".to_string())),
            Some("Sent".to_string())
        );

        account.special_folders.sent = "Custom/Sent".to_string();
        assert_eq!(
            resolve_imap_sent_append_target(&account, Some("Sent".to_string())),
            Some("Custom/Sent".to_string())
        );

        account.auth_backend = AuthBackend::MicrosoftGraphOAuth2;
        assert_eq!(
            resolve_imap_sent_append_target(&account, Some("Sent".to_string())),
            None
        );
    }

    #[test]
    fn shared_token_cache_inserts_reads_removes_and_isolates_refresh_locks() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let tokens = SharedTokenCache::default();
            let first = account(1, "a@example.invalid");
            let second = account(2, "b@example.invalid");
            tokens
                .insert(
                    &first,
                    "valid-tok".to_string(),
                    Instant::now() + Duration::from_secs(300),
                )
                .await;
            tokens
                .insert(
                    &second,
                    "expired-tok".to_string(),
                    Instant::now() - Duration::from_secs(1),
                )
                .await;

            assert_eq!(
                tokens.cached_valid_token(&first).await.as_deref(),
                Some("valid-tok")
            );
            assert_eq!(tokens.cached_valid_token(&second).await, None);

            let lock_1a = tokens.account_refresh_lock(1);
            let lock_1b = tokens.account_refresh_lock(1);
            let lock_2 = tokens.account_refresh_lock(2);
            assert!(Arc::ptr_eq(&lock_1a, &lock_1b));
            assert!(!Arc::ptr_eq(&lock_1a, &lock_2));

            tokens.remove(1).await;
            assert_eq!(tokens.cached_valid_token(&first).await, None);
        });
    }

    #[test]
    fn change_mail_data_dir_migrates_and_triggers_sync_on_empty_reuse() {
        use crate::cache::{CachedHeaderInput, MailDirSwitchMode, RemoteFolder};

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "hylki-worker-dir-switch-{}-{unique}",
            std::process::id()
        ));
        let app_dir = base.join("app");
        let migrated_dir = base.join("migrated-mail");
        let empty_dir = base.join("empty-mail");
        std::fs::create_dir_all(&app_dir).unwrap();

        let mut acc = account(99_001, "switch-test@example.invalid");
        acc.imap_host = String::new();
        acc.enabled = true;
        acc.in_unified = true;
        config::save_accounts_in(&app_dir, &[acc.clone()]).unwrap();

        let mut cache = CacheStore::open_for_data_dir(&app_dir).unwrap();
        let folders = cache
            .sync_folders(
                acc.id,
                &[RemoteFolder {
                    name: "收件箱".to_string(),
                    path: "INBOX".to_string(),
                    unread_count: 1,
                    total_count: 1,
                }],
            )
            .unwrap();
        cache
            .commit_folder_headers(
                acc.id,
                folders[0].id,
                1,
                &[CachedHeaderInput {
                    uid: 1,
                    message_id: "<switch-msg-1@example.invalid>".to_string(),
                    in_reply_to: String::new(),
                    references_header: String::new(),
                    sender: "Alice <alice@example.invalid>".to_string(),
                    recipients: acc.email.clone(),
                    cc: String::new(),
                    subject: "目录切换验证邮件".to_string(),
                    preview: "正文摘要".to_string(),
                    date_ts: 1_700_000_001,
                    date_display: "12:00".to_string(),
                    unread: true,
                    flagged: false,
                    has_attachment: false,
                }],
                None,
            )
            .unwrap();
        cache.checkpoint_and_close_all();
        drop(cache);

        let worker = MailWorkerHandle::spawn(app_dir.clone()).unwrap();

        // 配置写入失败时，已发布的账号目录必须回滚，原邮件库仍可读取。
        config::save_storage_config_in(&app_dir, &config::StorageConfig::default()).unwrap();
        let original_config = std::fs::read(config::storage_config_file_in(&app_dir)).unwrap();
        let blocked_temp = app_dir.join(format!(".storage.toml.{}.tmp", std::process::id()));
        std::fs::create_dir(&blocked_temp).unwrap();
        worker
            .send_checked(MailRequest::ChangeMailDataDir {
                target_dir: Some(migrated_dir.clone()),
                mode: MailDirSwitchMode::MigrateCurrent,
                import_accounts: Vec::new(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "等待配置保存失败事件超时");
            if worker
                .drain_events()
                .into_iter()
                .any(|evt| matches!(evt, WorkerEvent::MailDataDirChanged { ok: false, .. }))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(
            config::resolve_mail_data_dir_in(&app_dir),
            config::default_mail_data_dir_in(&app_dir)
        );
        assert_eq!(std::fs::read_dir(&migrated_dir).unwrap().count(), 0);
        assert_eq!(
            std::fs::read(config::storage_config_file_in(&app_dir)).unwrap(),
            original_config
        );
        let old_cache = CacheStore::open_for_data_dir(&app_dir).unwrap();
        assert_eq!(old_cache.list_unified_inbox("", 0, 10).unwrap().total, 1);
        drop(old_cache);
        std::fs::remove_dir(blocked_temp).unwrap();

        // 1) 迁移模式：切换到 migrated_dir，应收到切换成功 + 文件夹 + 邮件页回填，且 storage.toml 更新。
        worker
            .send_checked(MailRequest::ChangeMailDataDir {
                target_dir: Some(migrated_dir.clone()),
                mode: MailDirSwitchMode::MigrateCurrent,
                import_accounts: Vec::new(),
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut got_dir_changed = false;
        let mut got_folders = false;
        let mut got_page = false;
        while !(got_dir_changed && got_folders && got_page) {
            assert!(Instant::now() < deadline, "等待 MigrateCurrent 回填超时");
            for evt in worker.drain_events() {
                match evt {
                    WorkerEvent::MailDataDirChanged {
                        ok: true,
                        mail_data_dir,
                        ..
                    } if mail_data_dir == migrated_dir => {
                        got_dir_changed = true;
                    }
                    WorkerEvent::FoldersLoaded {
                        account_id,
                        folders,
                    } if account_id == acc.id => {
                        assert_eq!(folders.len(), 1);
                        assert_eq!(folders[0].path, "INBOX");
                        got_folders = true;
                    }
                    WorkerEvent::MessagesPageLoaded {
                        request_id: 0,
                        page,
                    } => {
                        assert_eq!(page.total, 1);
                        assert_eq!(page.items[0].subject, "目录切换验证邮件");
                        got_page = true;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(
            config::resolve_mail_data_dir_in(&app_dir),
            migrated_dir,
            "storage.toml 应已更新为 migrated_dir"
        );

        // 2) 空目录复用模式：切换到 empty_dir，应返回空文件夹/空列表并自动触发同步状态通知。
        worker
            .send_checked(MailRequest::ChangeMailDataDir {
                target_dir: Some(empty_dir.clone()),
                mode: MailDirSwitchMode::ReuseExisting,
                import_accounts: Vec::new(),
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut empty_dir_changed = false;
        let mut empty_folders = false;
        let mut empty_page = false;
        let mut sync_triggered_status = false;
        while !(empty_dir_changed && empty_folders && empty_page && sync_triggered_status) {
            assert!(
                Instant::now() < deadline,
                "等待空目录 ReuseExisting 回填超时"
            );
            for evt in worker.drain_events() {
                match evt {
                    WorkerEvent::MailDataDirChanged {
                        ok: true,
                        mail_data_dir,
                        ..
                    } if mail_data_dir == empty_dir => {
                        empty_dir_changed = true;
                    }
                    WorkerEvent::FoldersLoaded {
                        account_id,
                        folders,
                    } if account_id == acc.id => {
                        assert!(folders.is_empty());
                        empty_folders = true;
                    }
                    WorkerEvent::MessagesPageLoaded {
                        request_id: 0,
                        page,
                    } => {
                        assert_eq!(page.total, 0);
                        assert!(page.items.is_empty());
                        empty_page = true;
                    }
                    WorkerEvent::Status { text, .. }
                        if text == "已切换存储目录，正在从服务器同步邮件..." =>
                    {
                        sync_triggered_status = true;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        // 先优雅停掉 worker 释放文件句柄后再清理临时目录。
        worker.send_checked(MailRequest::PrepareQuit).unwrap();
        let quit_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut prepared = false;
            for evt in worker.drain_events() {
                if matches!(evt, WorkerEvent::QuitPrepared { result: Ok(()) }) {
                    prepared = true;
                }
            }
            if prepared || worker.send_checked(MailRequest::LoadAllCached).is_err() {
                break;
            }
            assert!(Instant::now() < quit_deadline, "worker 未按预期停止");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(worker);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn change_mail_data_dir_imports_discovered_accounts_and_loads_offline_mail() {
        use crate::cache::{
            inspect_mail_data_dir_with_app_dir, CachedHeaderInput, MailDirSwitchMode, RemoteFolder,
        };

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "hylki-worker-import-switch-{}-{unique}",
            std::process::id()
        ));
        let installed_app = base.join("installed");
        let installed_mail = installed_app.join("mail");
        let portable_app = base.join("portable");
        std::fs::create_dir_all(&installed_app).unwrap();
        std::fs::create_dir_all(&portable_app).unwrap();

        let mut src_acc = account(3, "offline-user@example.invalid");
        src_acc.imap_host = String::new();
        src_acc.enabled = true;
        src_acc.in_unified = true;
        config::save_accounts_in(&installed_app, &[src_acc.clone()]).unwrap();

        let mut inst_cache = CacheStore::open_for_data_dir(&installed_app).unwrap();
        let folders = inst_cache
            .sync_folders(
                src_acc.id,
                &[RemoteFolder {
                    name: "收件箱".to_string(),
                    path: "INBOX".to_string(),
                    unread_count: 1,
                    total_count: 1,
                }],
            )
            .unwrap();
        inst_cache
            .commit_folder_headers(
                src_acc.id,
                folders[0].id,
                1,
                &[CachedHeaderInput {
                    uid: 10,
                    message_id: "<offline-10@example.invalid>".to_string(),
                    in_reply_to: String::new(),
                    references_header: String::new(),
                    sender: "Sender <sender@example.invalid>".to_string(),
                    recipients: src_acc.email.clone(),
                    cc: String::new(),
                    subject: "关联导入的离线邮件".to_string(),
                    preview: "离线摘要".to_string(),
                    date_ts: 1_700_000_010,
                    date_display: "13:00".to_string(),
                    unread: true,
                    flagged: false,
                    has_attachment: false,
                }],
                None,
            )
            .unwrap();
        inst_cache.checkpoint_and_close_all();
        drop(inst_cache);

        let inspection = inspect_mail_data_dir_with_app_dir(&portable_app, &installed_mail, &[]);
        assert_eq!(inspection.importable_accounts.len(), 1);

        let worker = MailWorkerHandle::spawn(portable_app.clone()).unwrap();
        worker
            .send_checked(MailRequest::ChangeMailDataDir {
                target_dir: Some(installed_mail.clone()),
                mode: MailDirSwitchMode::ReuseExisting,
                import_accounts: inspection.importable_accounts,
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut got_dir_changed = false;
        let mut got_accounts = false;
        let mut got_folders = false;
        let mut got_page = false;
        let mut got_unexpected_sync_status = false;
        while !(got_dir_changed && got_accounts && got_folders && got_page) {
            assert!(Instant::now() < deadline, "等待关联导入目录切换回填超时");
            for evt in worker.drain_events() {
                match evt {
                    WorkerEvent::MailDataDirChanged {
                        ok: true,
                        mail_data_dir,
                        ..
                    } if mail_data_dir == installed_mail => {
                        got_dir_changed = true;
                    }
                    WorkerEvent::AccountsUpdated { accounts } => {
                        assert_eq!(accounts.len(), 1);
                        assert_eq!(accounts[0].email, "offline-user@example.invalid");
                        got_accounts = true;
                    }
                    WorkerEvent::FoldersLoaded { folders, .. } => {
                        assert_eq!(folders.len(), 1);
                        assert_eq!(folders[0].path, "INBOX");
                        got_folders = true;
                    }
                    WorkerEvent::MessagesPageLoaded {
                        request_id: 0,
                        page,
                    } => {
                        assert_eq!(page.total, 1);
                        assert_eq!(page.items[0].subject, "关联导入的离线邮件");
                        got_page = true;
                    }
                    WorkerEvent::Status { text, .. }
                        if text == "已切换存储目录，正在从服务器同步邮件..." =>
                    {
                        got_unexpected_sync_status = true;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            !got_unexpected_sync_status,
            "已有离线邮件或刚导入账号不应误触发 SyncAllAccounts"
        );
        assert_eq!(
            config::load_accounts_in(&portable_app).unwrap().len(),
            1,
            "accounts.toml 应已落盘导入账号"
        );

        worker.send_checked(MailRequest::PrepareQuit).unwrap();
        let quit_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut prepared = false;
            for evt in worker.drain_events() {
                if matches!(evt, WorkerEvent::QuitPrepared { result: Ok(()) }) {
                    prepared = true;
                }
            }
            if prepared || worker.send_checked(MailRequest::LoadAllCached).is_err() {
                break;
            }
            assert!(Instant::now() < quit_deadline, "worker 未按预期停止");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(worker);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn graph_not_found_error_detector_matches_only_http_404() {
        assert!(is_graph_not_found_error(
            "Graph API 错误 (HTTP 404): {\"error\":{\"code\":\"ErrorItemNotFound\"}}"
        ));
        assert!(!is_graph_not_found_error("Graph API 错误 (HTTP 500): ..."));
        assert!(!is_graph_not_found_error("Graph API 错误 (HTTP 401): ..."));
        assert!(!is_graph_not_found_error("Graph API 网络错误: timeout"));
    }

    #[test]
    fn imap_nonexistent_mailbox_detector_matches_only_missing_mailbox() {
        assert!(is_imap_nonexistent_mailbox_error(
            "打开文件夹 [Gmail] 失败: no response: code: None, info: Some(\"[NONEXISTENT] Unknown Mailbox: [Gmail] (Failure)\")"
        ));
        assert!(is_imap_nonexistent_mailbox_error(
            "打开文件夹 Archive 失败: Mailbox doesn't exist: Archive"
        ));
        assert!(is_imap_nonexistent_mailbox_error(
            "打开文件夹 Old 失败: Mailbox does not exist"
        ));
        assert!(!is_imap_nonexistent_mailbox_error("同步文件夹超时"));
        assert!(!is_imap_nonexistent_mailbox_error(
            "IMAP 登录失败（请检查用户名或授权码）: Invalid credentials"
        ));
    }

    #[test]
    fn folder_sync_coordinator_dedup_cooldown_and_dirty_bypass() {
        let mut coord = FolderSyncCoordinator::default();
        let t0 = Instant::now();

        // 首次同步正常放行；在途期间同文件夹去重（即使 force=true 也不重叠同步）。
        assert!(coord.try_begin_sync(10, false, t0));
        assert!(!coord.try_begin_sync(10, false, t0));
        assert!(!coord.try_begin_sync(10, true, t0));

        // 同步期间新产生的脏标记不能丢失，但也不能突破 in_flight。
        coord.mark_dirty(10);
        assert!(!coord.try_begin_sync(10, false, t0));

        // 成功后进入冷却，但因为同步中曾被标脏，下一次仍能绕过冷却。
        coord.finish_sync(10, true, t0);
        assert!(coord.try_begin_sync(10, false, t0 + Duration::from_secs(1)));
        coord.finish_sync(10, true, t0 + Duration::from_secs(1));

        // 冷却期（15s）内无脏标记且非 force 时跳过；force=true 可绕过冷却。
        assert!(!coord.try_begin_sync(10, false, t0 + Duration::from_secs(10)));
        assert!(coord.try_begin_sync(10, true, t0 + Duration::from_secs(10)));
        coord.finish_sync(10, true, t0 + Duration::from_secs(10));

        // 超过冷却期自动放行；若失败（succeeded=false）则不更新冷却，允许立即重试。
        assert!(coord.try_begin_sync(10, false, t0 + Duration::from_secs(26)));
        coord.finish_sync(10, false, t0 + Duration::from_secs(26));
        assert!(coord.try_begin_sync(10, false, t0 + Duration::from_secs(26)));
        coord.finish_sync(10, true, t0 + Duration::from_secs(26));

        // FolderSyncGuard 提前 Drop 时自动按失败释放 in_flight，不卡死后续同步。
        let shared = Arc::new(std::sync::Mutex::new(FolderSyncCoordinator::default()));
        {
            let guard = FolderSyncGuard::try_acquire(&shared, 99, false, t0);
            assert!(guard.is_some());
            assert!(FolderSyncGuard::try_acquire(&shared, 99, false, t0).is_none());
        }
        assert!(FolderSyncGuard::try_acquire(&shared, 99, false, t0).is_some());
    }

    #[test]
    fn resolve_unified_sync_targets_respects_scope_and_special_folders() {
        let mk_folder = |id: u32, account_id: u32, name: &str, path: &str| FolderSummary {
            id,
            account_id,
            name: name.to_string(),
            path: path.to_string(),
            unread_count: 0,
            total_count: 0,
            has_more_remote: false,
        };

        let mut acc1 = AccountConfig {
            id: 1,
            enabled: true,
            in_unified: true,
            ..Default::default()
        };
        acc1.special_folders.sent = "Custom/OutboxCopy".to_string();

        let acc2 = AccountConfig {
            id: 2,
            enabled: true,
            in_unified: false,
            ..Default::default()
        };
        let acc3 = AccountConfig {
            id: 3,
            enabled: false,
            in_unified: true,
            ..Default::default()
        };
        let acc4 = AccountConfig {
            id: 4,
            enabled: true,
            in_unified: true,
            ..Default::default()
        };

        let accounts = vec![acc1, acc2, acc3, acc4];
        let folders = |acc_id: u32| match acc_id {
            1 => vec![
                mk_folder(101, 1, "收件箱", "INBOX"),
                mk_folder(102, 1, "Custom/OutboxCopy", "Custom/OutboxCopy"),
                mk_folder(103, 1, "已发送", "Sent"),
                mk_folder(104, 1, "已删除", "Trash"),
            ],
            2 => vec![mk_folder(201, 2, "已发送", "Sent")],
            3 => vec![mk_folder(301, 3, "已发送", "Sent")],
            4 => vec![
                mk_folder(401, 4, "Inbox", "INBOX"),
                mk_folder(402, 4, "Sent Items", "Sent Items"),
                mk_folder(403, 4, "垃圾邮件", "Junk"),
            ],
            _ => Vec::new(),
        };

        // 仅纳入 enabled && in_unified 的账号，且优先使用自定义 special_folders.sent。
        assert_eq!(
            resolve_unified_sync_targets(&accounts, folders, Some(UnifiedView::Sent)),
            vec![
                (1, 102, "Custom/OutboxCopy".to_string()),
                (4, 402, "Sent Items".to_string()),
            ]
        );
        // 统一 Trash 只命中拥有 Trash 的账号 1（账号 4 缺失则跳过）。
        assert_eq!(
            resolve_unified_sync_targets(&accounts, folders, Some(UnifiedView::Trash)),
            vec![(1, 104, "Trash".to_string())]
        );
        // 统一收件箱与未读均指向收件箱。
        assert_eq!(
            resolve_unified_sync_targets(&accounts, folders, None),
            vec![(1, 101, "INBOX".to_string()), (4, 401, "INBOX".to_string())]
        );
        assert_eq!(
            resolve_unified_sync_targets(&accounts, folders, Some(UnifiedView::Unread)),
            vec![(1, 101, "INBOX".to_string()), (4, 401, "INBOX".to_string())]
        );
        // Starred / Snoozed 不发起网络同步。
        assert!(
            resolve_unified_sync_targets(&accounts, folders, Some(UnifiedView::Starred)).is_empty()
        );
        assert!(
            resolve_unified_sync_targets(&accounts, folders, Some(UnifiedView::Snoozed)).is_empty()
        );
    }

    #[test]
    fn resolve_move_dest_folder_id_handles_exact_and_graph_well_known() {
        let mk_folder = |id: u32, name: &str, path: &str| FolderSummary {
            id,
            account_id: 1,
            name: name.to_string(),
            path: path.to_string(),
            unread_count: 0,
            total_count: 0,
            has_more_remote: false,
        };
        let account = AccountConfig {
            id: 1,
            ..Default::default()
        };
        let folders = vec![
            mk_folder(11, "已删除", "AAMkGraphTrashId=="),
            mk_folder(12, "垃圾邮件", "AAMkGraphJunkId=="),
            mk_folder(13, "Archive", "Archive"),
        ];

        // 精确路径（忽略大小写）优先命中。
        assert_eq!(
            resolve_move_dest_folder_id(&folders, &account, "archive", None),
            Some(13)
        );
        // Graph well-known 名称回退到本地对应角色文件夹 ID。
        assert_eq!(
            resolve_move_dest_folder_id(
                &folders,
                &account,
                "deleteditems",
                Some(UnifiedView::Trash)
            ),
            Some(11)
        );
        assert_eq!(
            resolve_move_dest_folder_id(&folders, &account, "junkemail", Some(UnifiedView::Junk)),
            Some(12)
        );
        // 无匹配文件夹时返回 None。
        assert_eq!(
            resolve_move_dest_folder_id(&folders, &account, "NonExistent", None),
            None
        );
    }

    #[test]
    fn blocked_sender_sweep_matches_address_domain_and_subdomain() {
        let mk_folder = |id: u32, name: &str, path: &str| FolderSummary {
            id,
            account_id: 1,
            name: name.to_string(),
            path: path.to_string(),
            unread_count: 0,
            total_count: 0,
            has_more_remote: false,
        };
        let mut prefs = AppPreferences::default();
        prefs.block_sender("news@spam.example.com");
        prefs.block_sender("spam.example.com");
        prefs.block_sender("example.org");
        let account = AccountConfig {
            id: 1,
            ..Default::default()
        };
        let folders = vec![
            mk_folder(11, "收件箱", "INBOX"),
            mk_folder(12, "已删除", "Trash"),
        ];
        let candidates = vec![
            // 精确邮箱命中。
            (101u32, "News <News@Spam.example.com>".to_string()),
            // 裸域名命中其自身域。
            (102, "bob@spam.example.com".to_string()),
            // 裸域名命中子域。
            (103, "alice@sub.spam.example.com".to_string()),
            (104, "dan@example.ORG".to_string()),
            // 相似域名不命中。
            (105, "eve@notspam.example.com".to_string()),
            (106, "bad@example.org.evil.com".to_string()),
            (107, "carol@other.example".to_string()),
        ];
        assert!(is_inbox_folder("INBOX", "收件箱"));
        assert_eq!(
            plan_blocked_sender_sweep(&prefs, &account, &folders, &candidates),
            BlockedSweepPlan::Move(Box::new(BlockedSweepMove {
                trash_path: "Trash".to_string(),
                message_ids: vec![101, 102, 103, 104],
            }))
        );
    }

    #[test]
    fn blocked_sender_sweep_keeps_mail_when_account_has_no_trash() {
        let account = AccountConfig {
            id: 1,
            ..Default::default()
        };
        let folders = vec![FolderSummary {
            id: 11,
            account_id: 1,
            name: "收件箱".to_string(),
            path: "INBOX".to_string(),
            unread_count: 0,
            total_count: 0,
            has_more_remote: false,
        }];
        let mut prefs = AppPreferences::default();
        // 名单为空时不做任何处理。
        assert_eq!(
            plan_blocked_sender_sweep(
                &prefs,
                &account,
                &folders,
                &[(201, "bob@spam.example.com".to_string())]
            ),
            BlockedSweepPlan::Nothing
        );
        prefs.block_sender("spam.example.com");
        // 无命中同样不处理。
        assert_eq!(
            plan_blocked_sender_sweep(
                &prefs,
                &account,
                &folders,
                &[(202, "eve@other.example".to_string())]
            ),
            BlockedSweepPlan::Nothing
        );
        // 有命中但账号没有废纸篓：保留源邮件并由调用方反馈错误。
        assert_eq!(
            plan_blocked_sender_sweep(
                &prefs,
                &account,
                &folders,
                &[(201, "bob@spam.example.com".to_string())]
            ),
            BlockedSweepPlan::NoTrash { matched: 1 }
        );
    }

    /// 屏蔽名单存量扫描依赖的缓存查询：按文件夹列出 `(邮件 ID, 发件人)`，
    /// 移动成功后缓存不再返回该邮件（避免再次触发新信通知）。
    #[test]
    fn folder_message_senders_lists_cached_senders_only() {
        let root = std::env::temp_dir().join(format!(
            "kitemail-blocked-senders-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut cache = CacheStore::open_for_data_dir(&root).unwrap();
        cache
            .sync_account_registry(&[AccountConfig {
                id: 1,
                email: "me@example.com".into(),
                ..Default::default()
            }])
            .unwrap();
        let folders = cache
            .sync_folders(
                1,
                &[crate::cache::RemoteFolder {
                    name: "收件箱".into(),
                    path: "INBOX".into(),
                    unread_count: 0,
                    total_count: 0,
                }],
            )
            .unwrap();
        let inbox_id = folders[0].id;
        let headers = vec![crate::cache::CachedHeaderInput {
            uid: 7,
            message_id: "<blocked-7@example.com>".into(),
            in_reply_to: String::new(),
            references_header: String::new(),
            sender: "Spam <bob@spam.example.com>".into(),
            recipients: "me@example.com".into(),
            cc: String::new(),
            subject: "广告".into(),
            preview: String::new(),
            date_ts: 1,
            date_display: String::new(),
            unread: true,
            flagged: false,
            has_attachment: false,
        }];
        cache
            .commit_folder_headers(1, inbox_id, 1, &headers, None)
            .unwrap();
        let senders = cache.folder_message_senders(inbox_id).unwrap();
        assert_eq!(senders.len(), 1);
        assert_eq!(senders[0].1, "Spam <bob@spam.example.com>");
        // 命中后按真实移动结果判定：缓存移除后不再出现在候选里。
        cache.remove_message(senders[0].0).unwrap();
        assert!(cache.folder_message_senders(inbox_id).unwrap().is_empty());
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn filter_row(uid: u32, date_ts: i64, body_loaded: bool) -> crate::cache::FilterCandidateRow {
        crate::cache::FilterCandidateRow {
            message_id: uid,
            uid,
            sender: "Billing <billing@shop.example>".into(),
            recipients: "me@example.com".into(),
            cc: String::new(),
            subject: "Invoice".into(),
            preview: "preview".into(),
            tags: String::new(),
            rfc_message_id: format!("<m{uid}@shop.example>"),
            date_ts,
            unread: true,
            flagged: false,
            body_loaded,
            folder_path: "INBOX".into(),
        }
    }

    #[test]
    fn filter_selection_hands_only_new_arrivals_and_pending_items_to_the_planner() {
        let rows = vec![
            filter_row(1, 100, false),
            filter_row(2, 200, true),
            filter_row(7, 300, false),
        ];
        // 全新同步：水位为 0，全部都是新到。
        assert_eq!(
            select_filter_candidates(&rows, &crate::cache::FilterFolderState::default(), true)
                .len(),
            3
        );
        // 处理过 UID 1、2 后，只剩 UID 7；待重试项即使低于水位也会被再次交给规划器。
        let state = crate::cache::FilterFolderState {
            max_uid: 2,
            max_date_ts: 200,
            pending: Vec::new(),
        };
        let picked = select_filter_candidates(&rows, &state, true);
        assert_eq!(picked.iter().map(|r| r.uid).collect::<Vec<_>>(), vec![7]);

        let state = crate::cache::FilterFolderState {
            max_uid: 7,
            max_date_ts: 300,
            pending: vec![2],
        };
        let picked = select_filter_candidates(&rows, &state, true);
        assert_eq!(picked.iter().map(|r| r.uid).collect::<Vec<_>>(), vec![2]);

        // Graph 的 UID 是哈希，时间越过水位同样算新到。
        let hash_row = filter_row(3, 400, false);
        let picked = select_filter_candidates(
            std::slice::from_ref(&hash_row),
            &crate::cache::FilterFolderState {
                max_uid: 9,
                max_date_ts: 300,
                pending: Vec::new(),
            },
            true,
        );
        assert_eq!(picked.len(), 1);

        // 手动运行不看水位，扫描整个文件夹。
        assert_eq!(
            select_filter_candidates(&rows, &crate::cache::FilterFolderState::default(), false)
                .len(),
            3
        );
    }

    #[test]
    fn next_filter_state_advances_the_watermark_and_keeps_pending_uids() {
        let rows = vec![filter_row(1, 100, false), filter_row(9, 500, true)];
        let previous = crate::cache::FilterFolderState {
            max_uid: 5,
            max_date_ts: 200,
            pending: vec![1, 42],
        };
        let pending: HashSet<u32> = [1u32, 42].into_iter().collect();
        let next = next_filter_folder_state(&rows, &previous, &pending);
        assert_eq!(next.max_uid, 9);
        assert_eq!(next.max_date_ts, 500);
        // 42 已不在文件夹里：丢掉；1 缺正文待求值：保留。
        assert_eq!(next.pending, vec![1]);

        // 没有候选邮件时水位不倒退。
        let next = next_filter_folder_state(&[], &previous, &HashSet::new());
        assert_eq!((next.max_uid, next.max_date_ts), (5, 200));
        assert!(next.pending.is_empty());
    }

    #[test]
    fn filter_forward_start_is_fixed_on_first_sight() {
        let root = std::env::temp_dir().join(format!(
            "kitemail-filter-forward-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut cache = CacheStore::open_for_data_dir(&root).unwrap();
        let first = cache.ensure_filter_forward_start("me@x.org|1|admin@corp.example", 1_000);
        assert_eq!(first, 1_000);
        // 后续同步不改写起算时间，旧邮件不会被重新纳入转发范围。
        let again = cache.ensure_filter_forward_start("me@x.org|1|admin@corp.example", 5_000);
        assert_eq!(again, 1_000);
        assert_eq!(
            cache
                .filter_forward_starts()
                .get("me@x.org|1|admin@corp.example")
                .copied(),
            Some(1_000)
        );
        // 去重键落库后即可被跳过；失败状态允许下次重试。
        cache.record_filter_forward(
            "me@x.org|1|admin@corp.example|<m1@shop.example>|1000",
            1,
            "<m1@shop.example>|1000",
            "me@x.org|1|admin@corp.example",
            "admin@corp.example",
            "queued",
            7,
            1_000,
        );
        assert!(cache
            .filter_forward_taken()
            .contains("me@x.org|1|admin@corp.example|<m1@shop.example>|1000"));
        cache.update_filter_forward_status(
            "me@x.org|1|admin@corp.example|<m1@shop.example>|1000",
            "failed",
            1_100,
        );
        assert!(cache.filter_forward_taken().is_empty());
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// 审计第 5 项：只有服务端确认删除的邮件才从本地缓存移除并重算计数；
    /// 未确认（部分失败 / 全部失败）的邮件必须留在本地，下一轮再试。
    #[test]
    fn auto_empty_removes_local_records_only_after_server_confirmation() {
        use crate::auto_empty::{self, AutoEmptyRole};
        use crate::cache::{CachedHeaderInput, RemoteFolder};

        let now_ts = 1_800_000_000;
        let header = |uid: u32, unread: bool, date_ts: i64| CachedHeaderInput {
            uid,
            message_id: format!("<m{uid}@example.com>"),
            in_reply_to: String::new(),
            references_header: String::new(),
            sender: "junk@shop.example".to_string(),
            recipients: "alice@example.com".to_string(),
            cc: String::new(),
            subject: format!("超期邮件 {uid}"),
            preview: String::new(),
            date_ts,
            date_display: String::new(),
            unread,
            flagged: false,
            has_attachment: false,
        };

        let mut cache = CacheStore::open_in_memory().unwrap();
        let folders = cache
            .sync_folders(
                1,
                &[RemoteFolder {
                    name: "已删除".to_string(),
                    path: "Trash".to_string(),
                    unread_count: 0,
                    total_count: 0,
                }],
            )
            .unwrap();
        let trash = folders[0].id;
        // 即使三封邮件原收信时间都很早（30 天前），也只按各自进入废纸篓的时间决定是否超期：
        // UID 5/6 在 30 天与 10 天前移入（超期），UID 7 仅在 1 天前移入（仍在保护期内，必须保留）。
        cache
            .commit_folder_headers_with_entered_at(
                1,
                trash,
                1,
                &[(header(5, true, now_ts - 30 * 86_400), String::new())],
                None,
                now_ts - 30 * 86_400,
            )
            .unwrap();
        cache
            .commit_folder_headers_with_entered_at(
                1,
                trash,
                1,
                &[(header(6, false, now_ts - 30 * 86_400), String::new())],
                None,
                now_ts - 10 * 86_400,
            )
            .unwrap();
        cache
            .commit_folder_headers_with_entered_at(
                1,
                trash,
                1,
                &[(header(7, false, now_ts - 30 * 86_400), String::new())],
                None,
                now_ts - 86_400,
            )
            .unwrap();
        assert_eq!(cache.list_folders(1).unwrap()[0].total_count, 3);

        let account = AccountConfig {
            id: 1,
            email: "alice@example.com".to_string(),
            auto_empty_trash_days: 7,
            ..Default::default()
        };
        let candidates = cache.folder_auto_empty_candidates(trash).unwrap();
        let plan = auto_empty::plan_deletions(
            &account,
            AutoEmptyRole::Trash,
            &folders,
            &candidates,
            now_ts,
        )
        .unwrap();
        // 30 天前与 10 天前的邮件超期，1 天前的那封保留。
        let mut uids = plan.uids();
        uids.sort_unstable();
        assert_eq!(uids, vec![5, 6]);

        // 服务端只确认了 UID 5：UID 6 的本地记录必须保留。
        assert_eq!(apply_auto_empty_removals(&mut cache, &plan, &[5]), 1);
        let after = cache.list_folders(1).unwrap();
        assert_eq!(after[0].total_count, 2);
        assert_eq!(after[0].unread_count, 0);

        // 一封都没确认时不动本地记录。
        assert_eq!(apply_auto_empty_removals(&mut cache, &plan, &[]), 0);
        assert_eq!(cache.list_folders(1).unwrap()[0].total_count, 2);

        // 确认之后才清掉剩下这封，最终只剩期限内的新邮件。
        assert_eq!(apply_auto_empty_removals(&mut cache, &plan, &[5, 6]), 1);
        assert_eq!(cache.list_folders(1).unwrap()[0].total_count, 1);
    }

    /// 造一封「发件人请求回执」的缓存邮件，并把 `policy` 写进同一数据目录的偏好。
    fn receipt_fixture(root: &std::path::Path, policy: &str) -> (CacheStore, u32) {
        use crate::cache::{CachedHeaderInput, RemoteFolder};
        let mut cache = CacheStore::open_for_data_dir(root).unwrap();
        cache
            .sync_account_registry(&[AccountConfig {
                id: 1,
                email: "bob@example.com".into(),
                ..Default::default()
            }])
            .unwrap();
        let folders = cache
            .sync_folders(
                1,
                &[RemoteFolder {
                    name: "收件箱".into(),
                    path: "INBOX".into(),
                    unread_count: 0,
                    total_count: 0,
                }],
            )
            .unwrap();
        let inbox_id = folders[0].id;
        let headers = vec![CachedHeaderInput {
            uid: 7,
            message_id: "<mdn-7@example.com>".into(),
            in_reply_to: String::new(),
            references_header: String::new(),
            sender: "Alice <alice@example.com>".into(),
            recipients: "bob@example.com".into(),
            cc: String::new(),
            subject: "周报".into(),
            preview: String::new(),
            date_ts: 1,
            date_display: String::new(),
            unread: true,
            flagged: false,
            has_attachment: false,
        }];
        cache
            .commit_folder_headers(1, inbox_id, 8, &headers, None)
            .unwrap();
        let msg_id = cache.list_messages_page(inbox_id, "", 0, 10).unwrap().items[0].id;
        let request = crate::receipt::ReceiptRequest {
            to: "alice@example.com".into(),
            matches_return_path: true,
            original_recipient: "rfc822;bob@example.com".into(),
            message_id: "mdn-7@example.com".into(),
        };
        cache
            .store_message_body_with_html(
                msg_id,
                "正文",
                None,
                &[],
                None,
                false,
                None,
                Some(&request),
                None,
            )
            .unwrap();
        config::save_preferences_in(
            root,
            &crate::config::AppPreferences {
                read_receipt_policy: policy.to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        (cache, msg_id)
    }

    fn receipt_temp_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("kitemail-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn receipt_event(mut rx: tokio::sync::mpsc::Receiver<WorkerEvent>) -> WorkerEvent {
        rx.try_recv().expect("每条路径都必须回一个事件解除在途标记")
    }

    #[tokio::test]
    async fn receipt_policy_never_blocks_the_send_and_records_no_answer() {
        let root = receipt_temp_dir("receipt-never");
        let (cache, msg_id) = receipt_fixture(&root, "never");
        let cache_handle = CacheHandle::new(root.clone(), Some(cache));
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let evt = EventSender::new(tx, None);
        answer_read_receipt(
            &root,
            &cache_handle,
            &SharedTokenCache::default(),
            1,
            msg_id,
            true,
            true,
            &evt,
        )
        .await;
        match receipt_event(rx) {
            WorkerEvent::ReceiptAnswered { answer, result, .. } => {
                assert_eq!(answer, None, "被拦截时不落任何处理状态");
                assert!(result.is_err(), "拦截要回显原因");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let (detail, _, _) = cache_handle
            .run(move |c| c.get_message_detail(msg_id))
            .await
            .unwrap()
            .unwrap();
        assert!(detail.receipt.is_some());
        assert_eq!(detail.receipt_answer, None, "never 下不能标已发");
        cache_handle.checkpoint_and_close(true, true).await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn receipt_send_failure_stays_pending_and_never_reports_success() {
        let root = receipt_temp_dir("receipt-fail");
        let (cache, msg_id) = receipt_fixture(&root, "always");
        let cache_handle = CacheHandle::new(root.clone(), Some(cache));
        // 没有可用的 SMTP 主机：投递必然失败，用来验证「失败不标成功」。
        config::save_accounts_in(
            &root,
            &[AccountConfig {
                id: 1,
                email: "bob@example.com".into(),
                smtp_host: String::new(),
                ..Default::default()
            }],
        )
        .unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let evt = EventSender::new(tx, None);
        answer_read_receipt(
            &root,
            &cache_handle,
            &SharedTokenCache::default(),
            1,
            msg_id,
            true,
            true,
            &evt,
        )
        .await;
        match receipt_event(rx) {
            WorkerEvent::ReceiptAnswered { answer, result, .. } => {
                assert_eq!(answer, Some(crate::receipt::ReceiptAnswer::Pending));
                assert!(result.is_err(), "失败必须回显原因");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let (detail, _, _) = cache_handle
            .run(move |c| c.get_message_detail(msg_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            detail.receipt_answer,
            Some(crate::receipt::ReceiptAnswer::Pending),
            "发送失败只留在「待投递」，重启后可重试"
        );
        assert_ne!(
            detail.receipt_answer,
            Some(crate::receipt::ReceiptAnswer::Sent)
        );
        cache_handle.checkpoint_and_close(true, true).await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn receipt_refusal_is_persisted_so_reopening_never_asks_again() {
        let root = receipt_temp_dir("receipt-refuse");
        let (cache, msg_id) = receipt_fixture(&root, "ask");
        let cache_handle = CacheHandle::new(root.clone(), Some(cache));
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let evt = EventSender::new(tx, None);
        answer_read_receipt(
            &root,
            &cache_handle,
            &SharedTokenCache::default(),
            1,
            msg_id,
            false,
            false,
            &evt,
        )
        .await;
        match receipt_event(rx) {
            WorkerEvent::ReceiptAnswered { answer, result, .. } => {
                assert_eq!(answer, Some(crate::receipt::ReceiptAnswer::Refused));
                assert!(result.is_ok());
            }
            other => panic!("unexpected event: {other:?}"),
        }
        cache_handle.checkpoint_and_close(true, true).await;
        // 重新打开数据目录（模拟重启与再次打开邮件）：拒绝状态仍在，判定为不再询问。
        let cache = CacheStore::open_for_data_dir_existing(&root).unwrap();
        let (detail, _, _) = cache.get_message_detail(msg_id).unwrap().unwrap();
        assert_eq!(
            detail.receipt_answer,
            Some(crate::receipt::ReceiptAnswer::Refused)
        );
        let request = detail.receipt.clone().unwrap();
        let action = crate::receipt::decide(
            Some(&request),
            crate::receipt::ReceiptFacts {
                policy: crate::receipt::ReceiptPolicy::Always,
                answered: detail.receipt_answer.is_some(),
                card_visible: true,
                self_addressed: true,
                ..Default::default()
            },
        );
        assert_eq!(action, crate::receipt::ReceiptAction::Suppress);
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// H-12：AccountSyncDedupe 使用引用计数 + RAII 守卫，并发自动与手动同步不会提前释放占位。
    #[test]
    fn account_sync_dedupe_refcounts_concurrent_manual_and_auto_sync_with_raii_guard() {
        let dedupe = Arc::new(std::sync::Mutex::new(AccountSyncDedupe::default()));
        let g1 = AccountSyncGuard::try_acquire(&dedupe, 7, true).expect("首次自动同步占位");
        assert!(
            AccountSyncGuard::try_acquire(&dedupe, 7, true).is_none(),
            "已有进行中同步时自动同步合并"
        );
        let g2 = AccountSyncGuard::try_acquire(&dedupe, 7, false).expect("手动同步不被合并");
        drop(g1);
        assert!(
            AccountSyncGuard::try_acquire(&dedupe, 7, true).is_none(),
            "g2 仍未结束时计数应保持为 1，自动同步继续合并"
        );
        drop(g2);
        assert!(
            AccountSyncGuard::try_acquire(&dedupe, 7, true).is_some(),
            "所有守卫 Drop 归零后重新放行"
        );
    }

    /// H-6：Uncertain 发件箱状态记入 "uncertain" 并禁止自动重试；Failed 复用既有发件箱记录不重复入队。
    #[test]
    fn filter_forward_uncertain_blocks_retry_and_failed_reuses_outbox() {
        let mut cache = CacheStore::open_in_memory().unwrap();
        let candidate = filter_plan::FilterCandidate {
            message_id: 1,
            uid: 1,
            sender: "Billing <billing@shop.example>".into(),
            recipients: "me@example.com".into(),
            subject: "Invoice".into(),
            preview: "preview".into(),
            rfc_message_id: "<m1@shop.example>".into(),
            date_ts: 1_000,
            folder_path: "INBOX".into(),
            ..Default::default()
        };

        // 1. Failed 场景：第一次入队后失败，第二次准备时复用已有 outbox_id，不新建重复记录。
        let job_fail = filter_plan::ForwardJob {
            key: "a@x.org|1|dst@x.org|<m1@shop.example>|1000".into(),
            rule_key: "a@x.org|1|dst@x.org".into(),
            targets: vec!["dst@x.org".into()],
            rule: "r1".into(),
        };
        let id1 = match prepare_filter_forward_outbox(&mut cache, 1, &candidate, &job_fail, 1_000)
            .unwrap()
        {
            FilterForwardPrep::NewEnqueued(id) => id,
            _ => panic!("首次应新建发件箱记录"),
        };
        cache
            .update_outbox_status(id1, OutboxStatus::Failed, "临时故障")
            .unwrap();
        assert!(
            finalize_filter_forward_from_outbox(&mut cache, 1, id1, &job_fail.key, 1_050).is_err()
        );
        assert_eq!(
            cache.filter_forward_entry(&job_fail.key),
            Some(("failed".to_string(), id1))
        );
        match prepare_filter_forward_outbox(&mut cache, 1, &candidate, &job_fail, 1_100).unwrap() {
            FilterForwardPrep::ReuseExisting(id2) => assert_eq!(id2, id1),
            _ => panic!("失败重试应复用原 outbox 记录"),
        }
        assert_eq!(cache.list_outbox(1).unwrap().len(), 1);

        // 2. Uncertain 场景：记入 "uncertain"，计入 filter_forward_taken() 且禁止自动重发。
        let job_uncertain = filter_plan::ForwardJob {
            key: "a@x.org|2|dst@x.org|<m1@shop.example>|1000".into(),
            rule_key: "a@x.org|2|dst@x.org".into(),
            targets: vec!["dst@x.org".into()],
            rule: "r2".into(),
        };
        let id_u =
            match prepare_filter_forward_outbox(&mut cache, 1, &candidate, &job_uncertain, 1_000)
                .unwrap()
            {
                FilterForwardPrep::NewEnqueued(id) => id,
                _ => panic!("首次应新建发件箱记录"),
            };
        cache
            .update_outbox_status(id_u, OutboxStatus::Uncertain, "网络中断")
            .unwrap();
        assert!(finalize_filter_forward_from_outbox(
            &mut cache,
            1,
            id_u,
            &job_uncertain.key,
            1_050
        )
        .is_err());
        assert_eq!(
            cache.filter_forward_entry(&job_uncertain.key),
            Some(("uncertain".to_string(), id_u))
        );
        assert!(cache.filter_forward_taken().contains(&job_uncertain.key));
        assert!(
            prepare_filter_forward_outbox(&mut cache, 1, &candidate, &job_uncertain, 1_100)
                .is_err()
        );
        assert_eq!(cache.list_outbox(1).unwrap().len(), 2);
    }

    /// H-6：无 filter_state 的存量收件箱首次自动同步（only_new = true）先建立水位基线而不扫荡存量。
    #[tokio::test]
    async fn run_filter_rules_first_auto_sync_establishes_baseline_without_sweeping_backlog() {
        let root = receipt_temp_dir("filter-baseline");
        let mut cache = CacheStore::open_for_data_dir(&root).unwrap();
        let acc = AccountConfig {
            id: 1,
            email: "alice@example.com".into(),
            ..Default::default()
        };
        cache
            .sync_account_registry(std::slice::from_ref(&acc))
            .unwrap();
        let inbox = cache
            .sync_folders(
                1,
                &[crate::cache::RemoteFolder {
                    name: "收件箱".into(),
                    path: "INBOX".into(),
                    unread_count: 0,
                    total_count: 0,
                }],
            )
            .unwrap()[0]
            .id;
        let old_hdr = |uid: u32, ts: i64| crate::cache::CachedHeaderInput {
            uid,
            message_id: format!("<old-{uid}@shop.example>"),
            in_reply_to: String::new(),
            references_header: String::new(),
            sender: "Billing <billing@shop.example>".into(),
            recipients: "alice@example.com".into(),
            cc: String::new(),
            subject: "Invoice".into(),
            preview: String::new(),
            date_ts: ts,
            date_display: String::new(),
            unread: true,
            flagged: false,
            has_attachment: false,
        };
        cache
            .commit_folder_headers(1, inbox, 1, &[old_hdr(1, 100), old_hdr(2, 200)], None)
            .unwrap();
        config::save_preferences_in(
            &root,
            &crate::config::AppPreferences {
                filter_rules: vec![config::FilterRule {
                    id: 1,
                    name: "tag".into(),
                    enabled: true,
                    account_email: String::new(),
                    match_all: true,
                    field: config::FilterField::From,
                    matcher: config::FilterMatch::Contains,
                    value: "billing@".into(),
                    apply_tag: "账单".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .unwrap();

        let cache_handle = CacheHandle::new(root.clone(), Some(cache));
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let evt = EventSender::new(tx, None);
        let tokens = SharedTokenCache::default();
        let mut report1 = FilterRunReport::default();
        run_filter_rules_in_folder(
            &root,
            &cache_handle,
            &tokens,
            &acc,
            inbox,
            "INBOX",
            true,
            &mut report1,
            &evt,
        )
        .await;
        assert_eq!(report1.scanned, 0);
        assert_eq!(report1.matched, 0);
        let state = cache_handle
            .run(move |c| Ok(c.filter_folder_state_opt(1, inbox)))
            .await
            .unwrap()
            .expect("应建立水位基线");
        assert_eq!(state.max_uid, 2);
        assert_eq!(state.max_date_ts, 200);

        // 之后新到达的邮件会被正常处理，历史存量不会重扫。
        cache_handle
            .run(move |c| c.commit_folder_headers(1, inbox, 1, &[old_hdr(3, 300)], None))
            .await
            .unwrap();
        let mut report2 = FilterRunReport::default();
        run_filter_rules_in_folder(
            &root,
            &cache_handle,
            &tokens,
            &acc,
            inbox,
            "INBOX",
            true,
            &mut report2,
            &evt,
        )
        .await;
        assert_eq!(report2.scanned, 1);
        assert_eq!(report2.matched, 1);

        cache_handle.checkpoint_and_close(true, true).await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn with_shared_cache_only_resets_on_sqlite_io_lock_or_corruption_errors() {
        let root =
            std::env::temp_dir().join(format!("kitemail-shared-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let shared: SharedAsyncCache = Arc::new(std::sync::Mutex::new(Some(
            open_existing_or_create_cache(&root).unwrap(),
        )));

        // Logical error must keep the cached connection intact.
        let logical =
            with_shared_cache(&shared, &root, |_| Err::<(), String>("附件状态异常".into()));
        assert!(logical.is_err());
        assert!(shared.lock().unwrap().is_some());

        // SQLite lock/IO/corruption error must clear `*guard = None` so the next call reopens.
        let io_err = with_shared_cache(&shared, &root, |_| {
            Err::<(), String>("SQLite error: database is locked".into())
        });
        assert!(io_err.is_err());
        assert!(shared.lock().unwrap().is_none());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn graph_mark_folder_all_read_fetches_unread_remote_ids_before_clearing_local() {
        let root = std::env::temp_dir().join(format!(
            "kitemail-mark-all-read-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut cache = CacheStore::open_for_data_dir(&root).unwrap();
        let acc = AccountConfig {
            id: 1,
            email: "outlook@example.com".into(),
            auth_backend: AuthBackend::MicrosoftGraphOAuth2,
            ..Default::default()
        };
        cache.sync_account_registry(&[acc]).unwrap();
        cache
            .sync_folders(
                1,
                &[crate::cache::RemoteFolder {
                    name: "收件箱".into(),
                    path: "inbox-graph-id".into(),
                    unread_count: 1,
                    total_count: 1,
                }],
            )
            .unwrap();
        let fid = cache.list_folders(1).unwrap()[0].id;
        cache
            .commit_folder_headers_with_remote(
                1,
                fid,
                1,
                &[(
                    crate::cache::CachedHeaderInput {
                        uid: 101,
                        message_id: "<m1@example.com>".into(),
                        in_reply_to: String::new(),
                        references_header: String::new(),
                        sender: "a@example.com".into(),
                        recipients: "outlook@example.com".into(),
                        cc: String::new(),
                        subject: "Unread".into(),
                        preview: "hi".into(),
                        date_ts: 100,
                        date_display: "01-01 00:01".into(),
                        unread: true,
                        flagged: false,
                        has_attachment: false,
                    },
                    "remote-msg-101".into(),
                )],
                None,
            )
            .unwrap();

        // Query before clearing local seen state: must see remote-msg-101.
        let unread_before = cache.folder_unread_remote_ids(fid).unwrap();
        assert_eq!(unread_before.len(), 1);
        assert_eq!(unread_before[0].1, "remote-msg-101");

        cache.set_folder_all_seen(fid).unwrap();
        assert!(cache.folder_unread_remote_ids(fid).unwrap().is_empty());

        drop(cache);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn internal_enums_stay_compact_via_boxing() {
        assert!(
            std::mem::size_of::<BackgroundJob>() <= 64,
            "BackgroundJob size {} > 64",
            std::mem::size_of::<BackgroundJob>()
        );
        assert!(
            std::mem::size_of::<BlockedSweepPlan>() <= 64,
            "BlockedSweepPlan size {} > 64",
            std::mem::size_of::<BlockedSweepPlan>()
        );
        assert!(
            std::mem::size_of::<InternalCmd>() <= 64,
            "InternalCmd size {} > 64",
            std::mem::size_of::<InternalCmd>()
        );
        assert!(
            std::mem::size_of::<LocalWriteCmd>() <= 80,
            "LocalWriteCmd size {} > 80",
            std::mem::size_of::<LocalWriteCmd>()
        );
    }

    #[test]
    fn worker_handle_drop_stops_background_thread_promptly() {
        let root = receipt_temp_dir("worker-drop");
        let acc = AccountConfig {
            id: 1,
            email: "alice@example.com".into(),
            enabled: true,
            ..Default::default()
        };
        config::save_accounts_in(&root, &[acc]).unwrap();

        let worker = MailWorkerHandle::spawn(root.clone()).unwrap();
        worker.send(MailRequest::LoadAllCached);
        std::thread::sleep(Duration::from_millis(120));

        let started = Instant::now();
        drop(worker);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "dropping MailWorkerHandle took {:?}, expected prompt shutdown",
            started.elapsed()
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn worker_loop_does_not_block_local_writes_behind_stalled_network_request() {
        let root = receipt_temp_dir("worker-nonblocking");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Hold accepted TCP connections open without sending an IMAP greeting so VerifyAccount stalls.
        let _accept_guard = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(5));
                drop(stream);
            }
        });

        let worker = MailWorkerHandle::spawn(root.clone()).unwrap();
        worker.send(MailRequest::VerifyAccount {
            config: AccountConfig {
                id: 99,
                email: "stall@example.com".into(),
                imap_host: "127.0.0.1".into(),
                imap_port: port,
                ..Default::default()
            },
            imap_password: "secret".into(),
            smtp_password: None,
        });

        let draft = crate::LocalDraft {
            id: 0,
            account_id: 1,
            to_addr: "bob@example.com".into(),
            cc_addr: String::new(),
            bcc_addr: String::new(),
            subject: "Fast nonblocking draft".into(),
            body_text: "hello".into(),
            in_reply_to: String::new(),
            from_addr: String::new(),
            reply_to: String::new(),
            body_format: String::new(),
            attachment_paths: Vec::new(),
            updated_at: 1_700_000_000,
        };
        worker.send(MailRequest::SaveLocalDraft { draft });

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_drafts = false;
        while Instant::now() < deadline {
            for evt in worker.drain_events() {
                if let WorkerEvent::DraftsUpdated { drafts } = evt {
                    if drafts.iter().any(|d| d.subject == "Fast nonblocking draft") {
                        saw_drafts = true;
                    }
                }
            }
            if saw_drafts {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            saw_drafts,
            "SaveLocalDraft should complete promptly without waiting behind stalled VerifyAccount"
        );

        let drop_started = Instant::now();
        drop(worker);
        assert!(
            drop_started.elapsed() < Duration::from_secs(3),
            "dropping MailWorkerHandle with in-flight network task should exit promptly, took {:?}",
            drop_started.elapsed()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn graph_filter_watermark_tracks_monotonic_message_id_and_migrates_legacy_hash() {
        let mk_row = |message_id: u32, uid: u32, date_ts: i64| crate::cache::FilterCandidateRow {
            message_id,
            uid,
            sender: "sender@example.com".into(),
            recipients: "me@example.com".into(),
            cc: String::new(),
            subject: format!("msg {message_id}"),
            preview: String::new(),
            tags: String::new(),
            rfc_message_id: format!("<{message_id}@example.com>"),
            date_ts,
            unread: true,
            flagged: false,
            body_loaded: false,
            folder_path: "Inbox".into(),
        };

        let slot1 = 1u32 << 24;
        // 即使新邮件的 32 位哈希 uid 比旧邮件更小（或发生冲突），单调递增的 message_id 仍会命中规则。
        let candidates = vec![mk_row(slot1 + 1, 900_000, 100), mk_row(slot1 + 2, 42, 100)];
        let state = crate::cache::FilterFolderState {
            max_uid: slot1 + 1,
            max_date_ts: 100,
            pending: Vec::new(),
        };
        let picked = select_filter_candidates_with_mode(&candidates, &state, true, false);
        assert_eq!(
            picked.iter().map(|c| c.message_id).collect::<Vec<_>>(),
            vec![slot1 + 2]
        );

        // 旧版 32 位哈希水位（与账号 slot 不匹配）在下一轮会迁移为实际 max_message_id。
        let legacy_state = crate::cache::FilterFolderState {
            max_uid: 0xDEAD_BEEF,
            max_date_ts: 100,
            pending: Vec::new(),
        };
        let migrated =
            next_filter_folder_state_with_mode(&candidates, &legacy_state, &HashSet::new(), false);
        assert_eq!(migrated.max_uid, slot1 + 2);
    }

    #[test]
    fn reset_filter_state_on_uid_validity_change_clears_watermark_for_new_epoch() {
        let root = receipt_temp_dir("filter-uidvalidity-reset");
        let mut cache = CacheStore::open_for_data_dir(&root).unwrap();
        let acc = AccountConfig {
            id: 1,
            email: "imap@example.com".into(),
            ..Default::default()
        };
        cache.sync_account_registry(&[acc]).unwrap();
        let fid = cache
            .sync_folders(
                1,
                &[crate::cache::RemoteFolder {
                    name: "收件箱".into(),
                    path: "INBOX".into(),
                    unread_count: 0,
                    total_count: 0,
                }],
            )
            .unwrap()[0]
            .id;
        cache.save_filter_folder_state(
            1,
            fid,
            &crate::cache::FilterFolderState {
                max_uid: 500,
                max_date_ts: 999_999,
                pending: vec![42],
            },
        );

        // 同一 UIDVALIDITY 纪元不清空水位。
        reset_filter_state_on_uid_validity_change(&mut cache, 1, fid, 100, 100);
        let unchanged = cache.filter_folder_state_opt(1, fid).unwrap();
        assert_eq!(unchanged.max_uid, 500);
        assert_eq!(unchanged.pending, vec![42]);

        // UIDVALIDITY 变更后，水位重置为默认值以便重新评估新纪元中从 1 开始的 UID。
        reset_filter_state_on_uid_validity_change(&mut cache, 1, fid, 100, 200);
        let reset = cache.filter_folder_state_opt(1, fid).unwrap();
        assert_eq!(reset, crate::cache::FilterFolderState::default());

        drop(cache);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unsubscribe_one_click_post_rejects_non_https_urls() {
        assert!(unsubscribe_one_click_post("http://example.com/unsub").is_err());
        assert!(unsubscribe_one_click_post("").is_err());
        assert!(unsubscribe_one_click_post("mailto:unsub@example.com").is_err());
    }

    #[tokio::test]
    async fn batch_imap_session_reuses_and_replaces_on_credential_change() {
        let mut batch = BatchImapSession::new();
        let acc1 = AccountConfig {
            id: 1,
            email: "alice@example.com".into(),
            imap_host: "imap.example.com".into(),
            imap_port: 993,
            ..Default::default()
        };
        assert!(batch
            .get_or_init(&acc1, "secret-1")
            .await
            .matches_credentials(&acc1, "secret-1"));
        assert!(batch.session.is_some());

        // 同账号与凭据不变时直接复用原条目。
        let first_ptr: *const imap_client::ReusableImapSession =
            batch.get_or_init(&acc1, "secret-1").await;
        let second_ptr: *const imap_client::ReusableImapSession =
            batch.get_or_init(&acc1, "secret-1").await;
        assert_eq!(first_ptr, second_ptr);

        // 密码或服务器变更时自动替换成新凭据会话。
        let mut acc2 = acc1.clone();
        acc2.imap_host = "imap2.example.com".into();
        let replaced = batch.get_or_init(&acc2, "secret-2").await;
        assert!(replaced.matches_credentials(&acc2, "secret-2"));
        assert!(!replaced.matches_credentials(&acc1, "secret-1"));

        batch.close().await;
    }

    #[tokio::test]
    async fn short_lived_imap_pool_leases_replaces_and_evicts_slots() {
        let tasks = TaskRegistry::default();
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let pool = ShortLivedImapPool::new(Duration::from_secs(15), tasks.clone(), shutdown_rx);
        let acc = AccountConfig {
            id: 9,
            email: "bob@example.com".into(),
            imap_host: "imap.example.com".into(),
            imap_port: 993,
            ..Default::default()
        };

        {
            let mut lease = pool.lease(&acc, "pw-a").await;
            assert!(lease.session_mut().matches_credentials(&acc, "pw-a"));
        }
        // 未曾实际连接（is_connected == false）的惰性占位会话在归还时自动清理；
        // 再次租约、凭据变更与驱逐/全清都能安全完成不卡锁。
        {
            let mut lease = pool.lease(&acc, "pw-b").await;
            assert!(lease.session_mut().matches_credentials(&acc, "pw-b"));
        }
        pool.evict_account(acc.id).await;
        pool.close_all().await;
        tasks.abort_all();
    }

    #[tokio::test]
    async fn task_registry_spawn_does_not_leak_fast_completing_tasks() {
        let registry = TaskRegistry::default();
        for _ in 0..200 {
            registry.spawn(async {});
        }
        tokio::task::yield_now().await;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let len = registry.tasks.lock().unwrap().len();
            if len == 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "TaskRegistry 残留未清理句柄: {len}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn cache_handle_run_if_gen_rejects_after_checkpoint_and_close() {
        let dir = std::env::temp_dir().join(format!(
            "hylki-cache-handle-gen-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let initial = CacheStore::open_for_data_dir(&dir).unwrap();
        let handle = CacheHandle::new(dir.clone(), Some(initial));
        let gen0 = handle.current_gen();

        handle.checkpoint_and_close(true, true).await;
        let stale = handle.run_if_gen(gen0, |_| Ok(())).await;
        assert!(stale.is_err());
        assert!(handle.inner.lock().unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_propagates_request_id_on_query_responses() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hylki-worker-reqid-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let worker = MailWorkerHandle::spawn(dir.clone()).unwrap();
        worker
            .send_checked(MailRequest::LoadUnifiedInbox {
                request_id: 42,
                query: String::new(),
                filter: MessageFilter::All,
                quick_filters: QuickFilterSet::default(),
                sort: MessageSort::DateNewest,
                offset: 0,
                limit: 10,
            })
            .unwrap();
        worker
            .send_checked(MailRequest::ListKnownContacts {
                request_id: 77,
                query: String::new(),
                offset: 0,
                limit: 50,
                auto_collect: true,
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_page = false;
        let mut got_contacts = false;
        while !(got_page && got_contacts) {
            assert!(Instant::now() < deadline, "等待 request_id 响应超时");
            for evt in worker.drain_events() {
                match evt {
                    WorkerEvent::MessagesPageLoaded { request_id: 42, .. } => got_page = true,
                    WorkerEvent::KnownContactsLoaded { request_id: 77, .. } => got_contacts = true,
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        worker.send_checked(MailRequest::PrepareQuit).unwrap();
        let quit_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < quit_deadline {
            if worker
                .drain_events()
                .into_iter()
                .any(|e| matches!(e, WorkerEvent::QuitPrepared { .. }))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(worker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn event_sender_guarantees_critical_events_under_backpressure() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sender = EventSender::new(tx, None);

        // 先填满通道，非关键状态事件应立即返回 Full。
        sender
            .send(WorkerEvent::Status {
                account_id: None,
                text: "fill".into(),
            })
            .unwrap();
        assert!(matches!(
            sender.send(WorkerEvent::Status {
                account_id: None,
                text: "drop".into(),
            }),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_))
        ));

        // 关键控制面事件在通道满时：
        // 1) 在异步保底或短暂重试后不会丢弃；消费端排空后必须收到该事件。
        sender
            .send(WorkerEvent::AccountSyncFinished {
                account_id: 7,
                user_initiated: false,
                failed_folders: Vec::new(),
            })
            .unwrap();
        assert!(matches!(rx.recv().await, Some(WorkerEvent::Status { .. })));
        assert!(matches!(
            rx.recv().await,
            Some(WorkerEvent::AccountSyncFinished { account_id: 7, .. })
        ));

        // 2) 消费者并发排空时，QuitPrepared 通过重试立即投递成功。
        sender
            .send(WorkerEvent::Status {
                account_id: None,
                text: "fill-2".into(),
            })
            .unwrap();
        let (tx_drain, rx_drain) = std::sync::mpsc::channel();
        let drain_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let first = rx.recv().await;
            let second = rx.recv().await;
            let _ = tx_drain.send((first, second));
        });
        sender
            .send(WorkerEvent::QuitPrepared { result: Ok(()) })
            .unwrap();
        drain_task.await.unwrap();
        let (first, second) = rx_drain.recv().unwrap();
        assert!(matches!(first, Some(WorkerEvent::Status { .. })));
        assert!(matches!(
            second,
            Some(WorkerEvent::QuitPrepared { result: Ok(()) })
        ));
    }

    #[tokio::test]
    async fn imap_pool_deduplicates_idle_evict_and_skips_after_abort_or_shutdown() {
        let tasks = TaskRegistry::default();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let pool = ShortLivedImapPool::new(Duration::from_secs(30), tasks.clone(), shutdown_rx);
        let slot1 = pool.slot_for(101);
        let slot2 = pool.slot_for(102);
        let epoch = tasks.current_epoch();

        // 同一账号连续调度多次空闲驱逐，只保留一个在途定时器。
        for g in 1..=5 {
            pool.schedule_idle_evict(101, Arc::clone(&slot1), g, epoch);
        }
        pool.schedule_idle_evict(102, Arc::clone(&slot2), 1, epoch);
        assert_eq!(pool.evict_timers.lock().unwrap().len(), 2);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if tasks.tasks.lock().unwrap().len() == 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "被去重的旧定时器未按预期清理: {:?}",
                tasks.tasks.lock().unwrap().len()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // abort_all() 推进 epoch 后，持有旧 epoch 的租约归还不得再往 TaskRegistry 派发任务。
        tasks.abort_all();
        tokio::task::yield_now().await;
        assert_eq!(tasks.tasks.lock().unwrap().len(), 0);
        pool.schedule_idle_evict(101, Arc::clone(&slot1), 6, epoch);
        tokio::task::yield_now().await;
        assert_eq!(tasks.tasks.lock().unwrap().len(), 0);

        // 停机标志生效后，即使是新 epoch 也不得再派发驱逐任务。
        let new_epoch = tasks.current_epoch();
        let _ = shutdown_tx.send(true);
        pool.schedule_idle_evict(101, Arc::clone(&slot1), 7, new_epoch);
        tokio::task::yield_now().await;
        assert_eq!(tasks.tasks.lock().unwrap().len(), 0);

        pool.close_all().await;
    }

    #[test]
    fn remote_search_collects_actual_probed_uid_after_hash_collision() {
        let root = std::env::temp_dir().join(format!(
            "hylki-remote-search-collision-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mut cache = CacheStore::open_for_data_dir(&root).unwrap();
        let acc = AccountConfig {
            id: 1,
            email: "graph@example.com".into(),
            auth_backend: AuthBackend::MicrosoftGraphOAuth2,
            ..Default::default()
        };
        cache.sync_account_registry(&[acc]).unwrap();
        cache
            .sync_folders(
                1,
                &[crate::cache::RemoteFolder {
                    name: "收件箱".into(),
                    path: "inbox-graph".into(),
                    unread_count: 1,
                    total_count: 1,
                }],
            )
            .unwrap();
        let fid = cache.list_folders(1).unwrap()[0].id;

        let make_header = |uid: u32, subject: &str, ts: i64| crate::cache::CachedHeaderInput {
            uid,
            message_id: format!("<{subject}@example.com>"),
            in_reply_to: String::new(),
            references_header: String::new(),
            sender: "sender@example.com".into(),
            recipients: "graph@example.com".into(),
            cc: String::new(),
            subject: subject.into(),
            preview: subject.into(),
            date_ts: ts,
            date_display: "01-01 00:01".into(),
            unread: false,
            flagged: false,
            has_attachment: false,
        };

        // 先写入一封占用名义 UID 5000 的旧邮件。
        cache
            .commit_folder_headers_with_remote(
                1,
                fid,
                1,
                &[(
                    make_header(5000, "OldCollidingMail", 100),
                    "remote-old".into(),
                )],
                None,
            )
            .unwrap();

        // 1. 首次搜索命中与旧邮件 32 位哈希碰撞的“新邮件”（名义 UID 同为 5000），
        // 线性探测应落库为 UID 5001，且仅返回 NewHitMail 而非 OldCollidingMail。
        let batch = vec![(make_header(5000, "NewHitMail", 200), "remote-new".into())];
        let first_hits = commit_and_collect_remote_search_summaries(&mut cache, 1, fid, &batch);
        assert_eq!(first_hits.len(), 1);
        assert_eq!(first_hits[0].subject, "NewHitMail");
        assert_eq!(first_hits[0].uid, 5001);

        // 2. 再次搜索同一批结果（此时 remote-new 已缓存于探测 UID 5001），仍只返回 NewHitMail。
        let second_hits = commit_and_collect_remote_search_summaries(&mut cache, 1, fid, &batch);
        assert_eq!(second_hits.len(), 1);
        assert_eq!(second_hits[0].subject, "NewHitMail");
        assert_eq!(second_hits[0].uid, 5001);

        // 3. 若碰撞占位旧邮件 UID 5000 随后被删除，再次搜索仍能通过 remote_id 找回 UID 5001。
        let old_summary = cache.list_summaries_by_uids(fid, &[5000]).unwrap();
        assert_eq!(old_summary.len(), 1);
        cache.remove_message(old_summary[0].id).unwrap();
        let third_hits = commit_and_collect_remote_search_summaries(&mut cache, 1, fid, &batch);
        assert_eq!(third_hits.len(), 1);
        assert_eq!(third_hits[0].subject, "NewHitMail");
        assert_eq!(third_hits[0].uid, 5001);

        drop(cache);
        let _ = std::fs::remove_dir_all(root);
    }
}
