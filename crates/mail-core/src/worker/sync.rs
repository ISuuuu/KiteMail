use super::*;

use super::filters::{
    is_inbox_folder, reset_filter_state_on_uid_validity_change,
    run_filter_rules_in_folder_with_session, sweep_blocked_senders_in_folder_with_session,
};

/// 任务四：后台历史索引每批拉取的邮件数上限。比前台滚动拉取的 100 小，
/// 批次在独立任务中执行，不占用交互请求（读信 / 搜索 / 发信）队列。
const BACKFILL_HISTORY_BATCH: usize = 25;

/// 任务四：后台索引连续失败达到该次数后放弃该文件夹本次会话（对齐 Linux
/// `BACKFILL_TRIES`，避免对总是失败的文件夹紧循环；游标保留，重启后续跑）。
pub(super) const BACKFILL_HISTORY_TRIES: u32 = 3;

const FOLDER_SYNC_COOLDOWN: Duration = Duration::from_secs(15);

pub(super) const SERVER_SAVES_SENT_SYNC_DELAY: Duration = Duration::from_millis(1500);

/// 账号级同步防重入（审计第 6 项）。
///
/// 定时轮询（每 N 分钟）与实时推送（IDLE / Graph 轮询）都会发
/// `SyncAccount { user_initiated: false }`，两者同时到达时没必要排两次队：
/// 同一账号已有排队或正在跑的同步时，后来的自动同步合并到那一次。
/// 用户手动触发的同步不合并，保证「点了就同步」。
#[derive(Default)]
pub(super) struct AccountSyncDedupe {
    in_flight: HashMap<u32, usize>,
}

impl AccountSyncDedupe {
    /// 占位。`auto == true` 且已有同一账号的同步时返回 false（本轮跳过）。
    pub(super) fn try_begin(&mut self, account_id: u32, auto: bool) -> bool {
        let count = self.in_flight.get(&account_id).copied().unwrap_or(0);
        if auto && count > 0 {
            return false;
        }
        self.in_flight.insert(account_id, count + 1);
        true
    }

    /// 同步结束（成功、失败、提前返回或 panic）后递减占位计数，归零时移除。
    pub(super) fn finish(&mut self, account_id: u32) {
        if let Some(count) = self.in_flight.get_mut(&account_id) {
            if *count <= 1 {
                self.in_flight.remove(&account_id);
            } else {
                *count -= 1;
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.in_flight.clear();
    }
}

/// 保证任意早退或 panic 路径都能递减释放账号级同步占位的 RAII 守卫。
pub(super) struct AccountSyncGuard {
    dedupe: Arc<std::sync::Mutex<AccountSyncDedupe>>,
    account_id: u32,
}

impl AccountSyncGuard {
    pub(super) fn try_acquire(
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
pub(super) struct FolderSyncCoordinator {
    in_flight: HashSet<u32>,
    dirty: HashSet<u32>,
    last_synced: HashMap<u32, Instant>,
}

impl FolderSyncCoordinator {
    pub(super) fn mark_dirty(&mut self, folder_id: u32) {
        self.dirty.insert(folder_id);
    }

    pub(super) fn has_synced(&self, folder_id: u32) -> bool {
        self.last_synced.contains_key(&folder_id)
    }

    pub(super) fn try_begin_sync(&mut self, folder_id: u32, force: bool, now: Instant) -> bool {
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

    pub(super) fn finish_sync(&mut self, folder_id: u32, succeeded: bool, now: Instant) {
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
pub(super) struct FolderSyncGuard {
    coord: Arc<std::sync::Mutex<FolderSyncCoordinator>>,
    folder_id: u32,
    finished: bool,
}

impl FolderSyncGuard {
    pub(super) fn try_acquire(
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
pub(super) fn resolve_unified_sync_targets(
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
pub(super) fn resolve_move_dest_folder_id(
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

pub(super) struct SyncFolderJob {
    account_id: u32,
    folder_id: u32,
    folder_path: String,
    user_initiated: bool,
    force: bool,
}

/// 可改派到后台执行的任务：历史索引与账号 / 文件夹同步。
pub(super) enum BackgroundJob {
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
                let previously_synced = sync_coord
                    .lock()
                    .map(|c| c.has_synced(folder_id))
                    .unwrap_or(false);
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
                    InboxNotifyMode::Notify { previously_synced },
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
                    let previously_synced = sync_coord
                        .lock()
                        .map(|c| c.has_synced(folder_id))
                        .unwrap_or(false);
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
                        InboxNotifyMode::Notify { previously_synced },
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
pub(super) struct BackgroundTasks {
    backfill_gate: Arc<tokio::sync::Semaphore>,
    sync_gate: Arc<tokio::sync::Semaphore>,
    pub(super) backfill: Arc<tokio::sync::Mutex<BackfillIndexState>>,
    tokens: SharedTokenCache,
    pub(super) cache: CacheHandle,
    pub(super) sync_coord: Arc<std::sync::Mutex<FolderSyncCoordinator>>,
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
    pub(super) fn new(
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
    pub(super) fn set_metered_state(&self, pref_enabled: bool, network_metered: bool) {
        if let Ok(mut state) = self.metered_state.lock() {
            state.pref_enabled = pref_enabled;
            state.network_metered = network_metered;
        }
    }

    pub(super) fn mark_folder_dirty(&self, folder_id: u32) {
        if let Ok(mut coord) = self.sync_coord.lock() {
            coord.mark_dirty(folder_id);
        }
    }

    pub(super) fn record_folder_synced(&self, folder_id: u32) {
        if let Ok(mut coord) = self.sync_coord.lock() {
            coord.record_external_sync(folder_id, Instant::now());
        }
    }

    pub(super) fn clear_sync_coord(&self) {
        if let Ok(mut coord) = self.sync_coord.lock() {
            coord.clear();
        }
        if let Ok(mut dedupe) = self.account_syncs.lock() {
            dedupe.clear();
        }
    }

    pub(super) fn schedule_sent_sync(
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

    pub(super) async fn checkpoint_and_close_cache(&self, bump_gen: bool, mark_closed: bool) {
        self.cache.checkpoint_and_close(bump_gen, mark_closed).await;
    }

    pub(super) async fn allow_reopen_cache(&self) {
        self.cache.allow_reopen().await;
    }

    pub(super) async fn drain_and_close_cache(&self) -> Vec<tokio::sync::SemaphorePermit<'_>> {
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
    pub(super) fn dispatch_if_background(&self, req: &MailRequest) -> bool {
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

pub(super) fn wake_due_snoozed_messages(cache: &mut CacheStore, evt_tx: &EventSender) {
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

pub(super) fn stop_account_idle_watcher(watchers: &mut IdleWatchers, account_id: u32) {
    if let Some(old) = watchers.remove(&account_id) {
        old.abort();
    }
}

pub(super) async fn refresh_account_watcher(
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
    if account.enabled
        && account.auth_backend != AuthBackend::Pop3Smtp
        && account.effective_push(global_push)
    {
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
            AuthBackend::Jmap => {
                run_jmap_fast_poll(&data_dir, &account, &internal_tx, &mut shutdown_rx).await;
            }
            AuthBackend::Pop3Smtp => break,
        }

        if !sleep_or_shutdown(backoff, &mut shutdown_rx).await {
            break;
        }
        backoff = (backoff * 2).min(Duration::from_secs(300));
    }
}

async fn run_jmap_fast_poll(
    data_dir: &Path,
    account: &AccountConfig,
    internal_tx: &tokio::sync::mpsc::Sender<InternalCmd>,
    shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
) {
    let mut last_sig: Option<Vec<(String, u64, u64)>> = None;

    for _ in 0..30 {
        if !sleep_or_shutdown(Duration::from_secs(20), shutdown_rx).await {
            return;
        }
        let Ok((session, auth)) = load_jmap_session_and_auth(data_dir, account, false).await else {
            return;
        };
        let sig_res = tokio::task::spawn_blocking(move || {
            jmap::get_mailboxes(&session, &auth).map(|mbs| {
                let mut sig: Vec<(String, u64, u64)> = mbs
                    .into_iter()
                    .map(|m| (m.id, m.unread_emails, m.total_emails))
                    .collect();
                sig.sort_by(|a, b| a.0.cmp(&b.0));
                sig
            })
        })
        .await;

        let sig = match sig_res {
            Ok(Ok(sig)) => sig,
            Ok(Err(e)) => {
                if is_http_auth_error(&e) {
                    invalidate_jmap_session(account.id);
                    return;
                }
                continue;
            }
            Err(_) => continue,
        };

        if let Some(prev) = &last_sig {
            if &sig != prev {
                let _ = internal_tx.try_send(InternalCmd::TriggerAutoSync {
                    account_id: account.id,
                });
            }
        }
        last_sig = Some(sig);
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
        AuthBackend::Jmap => {
            let (session, auth) = load_jmap_session_and_auth(data_dir, account, false).await?;
            let fp = folder_path.to_string();
            let (items, _) = tokio::task::spawn_blocking(move || {
                jmap::fetch_folder_headers(&session, &auth, &fp, None, None, 0, 100)
            })
            .await
            .map_err(|e| format!("JMAP 同步目标文件夹任务异常: {e}"))??;
            cache
                .run(move |c| {
                    c.commit_folder_headers_with_remote(account_id, folder_id, 1, &items, None)
                })
                .await
        }
        AuthBackend::Pop3Smtp => Ok(()),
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
            AuthBackend::Jmap => match load_jmap_session_and_auth(data_dir, account, false).await {
                Ok((session, auth)) => jmap_auto_empty(&session, &auth, &plan).await,
                Err(e) => (Vec::new(), Some(e)),
            },
            AuthBackend::Pop3Smtp => (plan.uids(), None),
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

async fn jmap_auto_empty(
    session: &jmap::JmapSession,
    auth: &str,
    plan: &auto_empty::AutoEmptyPlan,
) -> (Vec<u32>, Option<String>) {
    let mut confirmed = Vec::new();
    let mut first_err: Option<String> = None;
    let items: Vec<(u32, String)> = plan
        .due
        .iter()
        .take(AUTO_EMPTY_GRAPH_BATCH)
        .filter(|c| !c.remote_id.trim().is_empty())
        .map(|c| (c.uid, c.remote_id.clone()))
        .collect();
    for chunk in items.chunks(50) {
        let ids: Vec<String> = chunk.iter().map(|(_, rid)| rid.clone()).collect();
        let sess_cl = session.clone();
        let auth_cl = auth.to_string();
        let res = tokio::task::spawn_blocking(move || {
            jmap::set_emails(&sess_cl, &auth_cl, None, &HashMap::new(), &ids)
        })
        .await;
        match res {
            Ok(Ok(set_res)) => {
                let destroyed: std::collections::HashSet<&str> =
                    set_res.destroyed.iter().map(String::as_str).collect();
                for (uid, rid) in chunk {
                    if destroyed.contains(rid.as_str()) {
                        confirmed.push(*uid);
                    }
                }
                if let Err(e) = set_res.ensure_all_succeeded() {
                    first_err.get_or_insert(e);
                }
            }
            Ok(Err(e)) => {
                first_err.get_or_insert(e);
            }
            Err(e) => {
                first_err.get_or_insert_with(|| format!("JMAP 自动清空任务异常: {e}"));
            }
        }
    }
    (confirmed, first_err)
}

/// 服务端确认之后才动本地缓存：只移除确认过、且此刻仍在目标文件夹里的邮件，
/// `remove_message` 会顺带重算所在文件夹的未读与总数。返回实际移除的条数。
///
/// 复核用的是清理前重新读取的目标文件夹邮件表：计划与清理之间若发生过移动 /
/// 手动删除，那些记录已经不在列表里，不会再被当成清理对象。
pub(super) fn apply_auto_empty_removals(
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

pub(super) async fn sync_account_inner(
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
        AuthBackend::Jmap => {
            let (session, auth) = match load_jmap_session_and_auth(data_dir, &account, true).await {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message: format!("[{}] {e}", account.email),
                    });
                    return;
                }
            };
            let remote = tokio::task::spawn_blocking(move || {
                let mbs = jmap::get_mailboxes(&session, &auth)?;
                Ok::<_, String>(jmap::mailboxes_to_remote_folders(&mbs))
            })
            .await
            .unwrap_or_else(|e| Err(format!("JMAP 文件夹任务异常: {e}")));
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
        AuthBackend::Pop3Smtp => {
            match cache
                .run(move |c| c.ensure_pop3_standard_folders(account_id))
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
        let previously_synced = sync_coord
            .and_then(|c| c.lock().ok().map(|g| g.has_synced(inbox.id)))
            .unwrap_or(false);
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
                InboxNotifyMode::Notify { previously_synced },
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

pub(super) fn is_graph_not_found_error(err: &str) -> bool {
    err.contains("HTTP 404")
}

pub(super) fn is_imap_nonexistent_mailbox_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("[nonexistent]")
        || lower.contains("unknown mailbox")
        || lower.contains("mailbox doesn't exist")
        || lower.contains("mailbox does not exist")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InboxNotifyMode {
    /// 静默同步，不发新邮件通知（撤销移动、历史回溯重同步等）。
    Silent,
    /// 正常收件箱同步：仅对基线之后新到达的未读邮件发 `NewInboxMessages`。
    /// `previously_synced` 供 POP3 空收件箱首次同步完成后识别后续新信。
    Notify { previously_synced: bool },
}

pub(super) async fn capture_inbox_notify_baseline(
    cache: &CacheHandle,
    account: &AccountConfig,
    folder_id: u32,
    notify_mode: InboxNotifyMode,
) -> Option<crate::cache::InboxNotifyBaseline> {
    let InboxNotifyMode::Notify { previously_synced } = notify_mode else {
        return None;
    };
    let account_id = account.id;
    let is_pop3 = account.auth_backend == AuthBackend::Pop3Smtp;
    cache
        .run(move |c| {
            let baseline = c.inbox_notify_baseline(folder_id).ok().flatten();
            let seen_pop3_count = if is_pop3 && baseline.is_some() {
                c.list_seen_pop3_uidls(account_id)
                    .map(|s| s.len())
                    .unwrap_or(0)
            } else {
                0
            };
            Ok((baseline, seen_pop3_count))
        })
        .await
        .ok()
        .and_then(|(baseline, seen_pop3_count)| {
            if is_pop3 {
                (seen_pop3_count > 0 || previously_synced)
                    .then_some(baseline)
                    .flatten()
            } else {
                baseline.filter(|b| b.uid_validity != 0)
            }
        })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn emit_post_sync_folder_events(
    cache: &CacheHandle,
    account: &AccountConfig,
    folder_id: u32,
    page_size: usize,
    user_initiated: bool,
    window_today: chrono::NaiveDate,
    notify_baseline: Option<crate::cache::InboxNotifyBaseline>,
    evt_tx: &EventSender,
) {
    let account_id = account.id;
    let require_uid_gt_max = account.auth_backend == AuthBackend::Password;
    let min_allowed_date_ts = if matches!(
        account.auth_backend,
        AuthBackend::MicrosoftGraphOAuth2 | AuthBackend::Jmap
    ) {
        notify_baseline.as_ref().and_then(|baseline| {
            let existing_floor = (baseline.min_date_ts > 0).then_some(baseline.min_date_ts);
            let window_floor = (user_initiated && account.download_window_days > 0)
                .then(|| {
                    crate::download_window::floor_timestamp(
                        account.download_window_days,
                        window_today,
                    )
                })
                .flatten();
            match (existing_floor, window_floor) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            }
        })
    } else {
        None
    };
    if let Ok((page, folders, new_mails)) = cache
        .run(move |c| {
            let page = c.list_messages_page(folder_id, "", 0, page_size).ok();
            let folders = c.list_folders(account_id).ok();
            let new_mails = notify_baseline
                .as_ref()
                .and_then(|baseline| {
                    c.list_new_unread_inbox_mails(
                        folder_id,
                        baseline,
                        require_uid_gt_max,
                        min_allowed_date_ts,
                    )
                    .ok()
                })
                .unwrap_or_default();
            Ok((page, folders, new_mails))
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
        if !new_mails.is_empty() {
            let _ = evt_tx.send(WorkerEvent::NewInboxMessages {
                account_id: account.id,
                folder_id,
                messages: new_mails,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_folder_inner(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    folder_id: u32,
    folder_path: &str,
    page_size: usize,
    user_initiated: bool,
    notify_mode: InboxNotifyMode,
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
    let notify_baseline =
        capture_inbox_notify_baseline(cache, account, folder_id, notify_mode).await;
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
        AuthBackend::Jmap => {
            let (session, auth) = match load_jmap_session_and_auth(data_dir, account, false).await {
                Ok(pair) => pair,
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
            let fp = folder_path.to_string();
            let jmap_window = graph_window.clone();
            let limit = page_size.clamp(50, 100) as u64;
            let fetched = tokio::task::spawn_blocking(move || {
                jmap::fetch_folder_headers(
                    &session,
                    &auth,
                    &fp,
                    jmap_window.as_deref(),
                    None,
                    0,
                    limit,
                )
            })
            .await
            .unwrap_or_else(|e| Err(format!("JMAP 拉取邮件头任务异常: {e}")));
            match fetched {
                Ok((items, next_pos)) => {
                    let has_jmap_window = graph_window.is_some();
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
                                let more_outside_window = has_jmap_window
                                    && next_pos.is_none()
                                    && total_count > cached_count;
                                if prev_cached <= 100 {
                                    let has_more = next_pos.is_some() || more_outside_window;
                                    let cursor_str =
                                        next_pos.map(|pos| pos.to_string()).unwrap_or_default();
                                    let _ = c.set_folder_remote_cursor(
                                        folder_id,
                                        has_more,
                                        &cursor_str,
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
                Err(e) => Err(e),
            }
        }
        AuthBackend::Pop3Smtp => {
            if !is_inbox_folder(folder_path, &folder_name) {
                Ok(())
            } else {
                sync_pop3_inbox(data_dir, cache, account, folder_id).await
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
            emit_post_sync_folder_events(
                cache,
                account,
                folder_id,
                page_size,
                user_initiated,
                window_today,
                notify_baseline,
                evt_tx,
            )
            .await;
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
        AuthBackend::Jmap => match load_jmap_session_and_auth(data_dir, &account, false).await {
            Ok((session, auth)) => {
                let fp = folder_path.clone();
                let limit = batch.clamp(1, 100) as u64;
                let parsed_pos = next_link.trim().parse::<u64>().ok();
                let fetched = if let Some(pos) = parsed_pos {
                    tokio::task::spawn_blocking(move || {
                        jmap::fetch_folder_headers(&session, &auth, &fp, None, None, pos, limit)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("JMAP 拉取历史邮件任务异常: {e}")))
                } else {
                    let oldest_ts = cache
                        .run(move |c| Ok(c.folder_oldest_received_ts(fid).ok().flatten()))
                        .await
                        .ok()
                        .flatten();
                    tokio::task::spawn_blocking(move || match oldest_ts {
                        Some(ts) => {
                            let before = auto_empty::rfc3339(ts);
                            jmap::fetch_folder_headers(
                                &session,
                                &auth,
                                &fp,
                                None,
                                Some(&before),
                                0,
                                limit,
                            )
                        }
                        None => {
                            jmap::fetch_folder_headers(&session, &auth, &fp, None, None, 0, limit)
                        }
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("JMAP 拉取历史邮件任务异常: {e}")))
                };
                match fetched {
                    Ok((items, next_pos)) => {
                        let count = items.len();
                        let more = next_pos.is_some();
                        let next_cursor = next_pos.map(|p| p.to_string()).unwrap_or_default();
                        let acc_id = account.id;
                        cache
                            .run(move |c| {
                                c.commit_folder_headers_with_remote(acc_id, fid, 1, &items, None)?;
                                let _ = c.set_folder_remote_cursor(fid, more, &next_cursor);
                                Ok((count, more))
                            })
                            .await
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        AuthBackend::Pop3Smtp => {
            let _ = cache
                .run(move |c| {
                    let _ = c.set_folder_remote_cursor(fid, false, "");
                    Ok(())
                })
                .await;
            Ok((0, false))
        }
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
                                        InboxNotifyMode::Silent,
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
pub(super) async fn load_older_messages_inner(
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
pub(super) struct BackfillIndexState {
    /// folder_id -> 连续失败次数（成功一批即清零）。
    failures: HashMap<u32, u32>,
    /// 连续失败达 [`BACKFILL_HISTORY_TRIES`] 的文件夹：本次会话不再索引。
    pub(super) abandoned: std::collections::HashSet<u32>,
    /// 上一批处理的文件夹：候选轮转的起点，避免大文件夹饿死其他账号。
    pub(super) last_folder: Option<u32>,
    /// 已到历史下载窗口下限（审计第 6 项）的文件夹：本次会话不再向更早分页。
    /// 账号窗口天数变化后由 [`BackfillIndexState::sync_window_days`] 清空。
    pub(super) window_hold: std::collections::HashSet<u32>,
    /// 生成 `window_hold` 时的账号窗口天数快照，用于识别「用户改大了窗口」。
    window_days: Vec<(u32, u32)>,
    uid_snapshots: HashMap<u32, Option<(u32, Vec<u32>)>>,
}

impl BackfillIndexState {
    /// 账号的历史下载窗口（天数）变化后，清空「已到窗口下限」的标记，让被停下的
    /// 文件夹重新进入后台索引；扩大窗口因此不必重启客户端即可续跑。
    pub(super) fn sync_window_days(&mut self, days: Vec<(u32, u32)>) {
        if self.window_days != days {
            self.window_days = days;
            self.window_hold.clear();
        }
    }

    /// 登记一次批次失败；连续失败达 [`BACKFILL_HISTORY_TRIES`] 时放弃该文件夹
    /// 本次会话（游标保留），返回是否刚刚被放弃。
    pub(super) fn record_failure(&mut self, folder_id: u32) -> bool {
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
    pub(super) fn record_success(&mut self, folder_id: u32) {
        self.failures.remove(&folder_id);
    }
}

/// 任务四：从缓存候选中选出下一个后台索引批次目标。过滤账号不在统一视图
/// 范围（停用 / 退出统一视图）与本会话已放弃的文件夹；候选按文件夹 ID 升序，
/// 从 `last_folder` 之后轮转，避免大文件夹饿死其他账号。
pub(super) fn select_backfill_target(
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
                InboxNotifyMode::Silent,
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
            AuthBackend::Jmap => match load_jmap_session_and_auth(data_dir, account, false).await {
                Ok((session, auth)) => {
                    let mut out = Vec::new();
                    for (message_id, _uid, remote_id) in missing {
                        if remote_id.is_empty() {
                            out.push((message_id, Err("缺少 JMAP 邮件标识".to_string())));
                            continue;
                        }
                        let sess = session.clone();
                        let auth_cl = auth.clone();
                        let trusted = trusted_receivers.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            jmap::fetch_index_text(&sess, &auth_cl, &remote_id, &trusted)
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("JMAP 索引任务异常: {e}")));
                        out.push((message_id, result));
                    }
                    out
                }
                Err(e) => missing
                    .into_iter()
                    .map(|(message_id, _, _)| (message_id, Err(e.clone())))
                    .collect(),
            },
            AuthBackend::Pop3Smtp => missing
                .into_iter()
                .map(|(message_id, _, _)| (message_id, Ok((String::new(), None))))
                .collect(),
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
                        Ok((_text, Some(full)))
                            if !crate::pgp::is_pgp_protected_candidate(&full.body_text, None) =>
                        {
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
                        Ok((_text, Some(_full))) => {
                            // PGP 受保护邮件不写入 body_loaded = 1，留待打开邮件走 LoadMessageBody 完整解密/验签。
                            if c.store_index_text(*message_id, "").is_ok() {
                                stored_count += 1;
                            }
                        }
                        Ok((text, None)) => {
                            let safe_text = if crate::pgp::is_pgp_protected_candidate(text, None) {
                                ""
                            } else {
                                text.as_str()
                            };
                            if c.store_index_text(*message_id, safe_text).is_ok() {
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
                InboxNotifyMode::Silent,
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

pub(super) trait Pop3SessionOps {
    fn uidl(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Vec<crate::pop3::Pop3Uidl>, String>> + Send;
    fn retr(
        &mut self,
        seq: usize,
    ) -> impl std::future::Future<Output = Result<Vec<u8>, String>> + Send;
    fn dele(&mut self, seq: usize) -> impl std::future::Future<Output = Result<(), String>> + Send;
    fn quit(&mut self) -> impl std::future::Future<Output = Result<(), String>> + Send;
}

impl Pop3SessionOps for crate::pop3::Pop3Client {
    async fn uidl(&mut self) -> Result<Vec<crate::pop3::Pop3Uidl>, String> {
        crate::pop3::Pop3Client::uidl(self).await
    }

    async fn retr(&mut self, seq: usize) -> Result<Vec<u8>, String> {
        crate::pop3::Pop3Client::retr(self, seq).await
    }

    async fn dele(&mut self, seq: usize) -> Result<(), String> {
        crate::pop3::Pop3Client::dele(self, seq).await
    }

    async fn quit(&mut self) -> Result<(), String> {
        crate::pop3::Pop3Client::quit(self).await
    }
}

pub(super) fn build_pop3_client_config(
    account: &AccountConfig,
    password: String,
) -> crate::pop3::Pop3Config {
    let username = if account.pop3_username.trim().is_empty() {
        account.email.trim().to_string()
    } else {
        account.pop3_username.trim().to_string()
    };
    let port = if account.pop3_port == 0 {
        crate::pop3::Pop3Config::default_port(account.pop3_security)
    } else {
        account.pop3_port
    };
    crate::pop3::Pop3Config::new(
        account.pop3_host.trim(),
        port,
        account.pop3_security,
        username,
        password,
    )
}

fn format_pop3_address(addr: &mail_parser::Addr<'_>) -> String {
    match (addr.name(), addr.address()) {
        (Some(name), Some(email)) if !name.trim().is_empty() => {
            format!("{} <{}>", name.trim(), email)
        }
        (_, Some(email)) => email.to_string(),
        (Some(name), None) => name.to_string(),
        _ => "(未知)".to_string(),
    }
}

fn header_value_to_ids_pop3(val: &mail_parser::HeaderValue<'_>) -> String {
    match val {
        mail_parser::HeaderValue::Text(s) => s.trim().to_string(),
        mail_parser::HeaderValue::TextList(list) => list
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn raw_header_value_pop3(raw: &str) -> Option<&str> {
    let idx = raw.find(':')?;
    Some(raw[idx + 1..].trim())
}

pub(super) async fn parse_rfc822_for_local_cache(
    raw: &[u8],
    trusted_receivers: &[String],
    unread: bool,
    fallback_ts: i64,
    pgp_decrypt: bool,
) -> Result<(crate::cache::CachedHeaderInput, FetchedMessageBody), String> {
    use mail_parser::{MessageParser, MimeHeaders};

    let parsed = MessageParser::default()
        .parse(raw)
        .ok_or_else(|| "解析邮件 MIME 内容失败".to_string())?;

    let body_html = parsed
        .body_html(0)
        .map(|h| crate::mime::resolve_cid_inline_images(&parsed, h.into_owned()));
    let body_text = if let Some(text) = parsed.body_text(0) {
        text.into_owned()
    } else if let Some(ref html) = body_html {
        imap_client::html_to_readable_text(html)
    } else {
        "(此邮件无可读正文)".to_string()
    };

    let mut attachments = Vec::new();
    for att in parsed.attachments() {
        let filename = att
            .attachment_name()
            .unwrap_or("attachment.bin")
            .to_string();
        let mime_type = att
            .content_type()
            .map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());
        attachments.push(crate::cache::CachedAttachmentInput::downloaded(
            filename,
            mime_type,
            att.contents().to_vec(),
        ));
    }

    let unsubscribe_url =
        raw_header_value_pop3(parsed.header_raw("List-Unsubscribe").unwrap_or_default())
            .and_then(crate::cache::extract_unsubscribe_url);
    let unsubscribe_one_click = raw_header_value_pop3(
        parsed
            .header_raw("List-Unsubscribe-Post")
            .unwrap_or_default(),
    )
    .map(crate::cache::is_one_click_post)
    .unwrap_or(false);
    let auth_results = raw_header_value_pop3(
        parsed
            .header_raw("Authentication-Results")
            .unwrap_or_default(),
    )
    .map(str::to_string)
    .filter(|v| !v.is_empty());
    let receipt = crate::receipt::detect(&parsed);
    let sender_check = Some(crate::verify::check_headers(
        &crate::verify::headers_from_message(&parsed),
        trusted_receivers,
    ));

    let sender = parsed
        .from()
        .and_then(|addr| addr.first())
        .map(format_pop3_address)
        .unwrap_or_else(|| "(未知发件人)".to_string());
    let recipients = parsed
        .to()
        .map(|list| {
            list.iter()
                .map(format_pop3_address)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let cc = parsed
        .cc()
        .map(|list| {
            list.iter()
                .map(format_pop3_address)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let subject = parsed
        .subject()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(无主题)")
        .to_string();
    let message_id = parsed.message_id().unwrap_or_default().to_string();
    let in_reply_to = header_value_to_ids_pop3(parsed.in_reply_to());
    let references_header = header_value_to_ids_pop3(parsed.references());
    let ts = parsed
        .date()
        .map(|dt| dt.to_timestamp())
        .unwrap_or(fallback_ts);
    let date_display = chrono::DateTime::from_timestamp(ts, 0)
        .map(|utc| {
            utc.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default();

    let mut body = FetchedMessageBody {
        body_text,
        body_html,
        attachments,
        unsubscribe_url,
        unsubscribe_one_click,
        auth_results,
        receipt,
        sender_check,
        pgp_status: None,
    };
    if pgp_decrypt {
        crate::pgp::apply_inbound_with_sender_and_passphrase_async(
            &mut body,
            Some(raw),
            None,
            true,
            None,
        )
        .await;
    }

    const PREVIEW_MAX_CHARS: usize = 200;
    let preview_source =
        if !body.body_text.trim().is_empty() && body.body_text != "(此邮件无可读正文)" {
            body.body_text.trim().to_string()
        } else if let Some(ref html) = body.body_html {
            imap_client::html_to_readable_text(html)
        } else {
            String::new()
        };
    let preview = preview_source
        .trim()
        .chars()
        .take(PREVIEW_MAX_CHARS)
        .collect::<String>();

    let header = crate::cache::CachedHeaderInput {
        uid: 0,
        message_id,
        in_reply_to,
        references_header,
        sender,
        recipients,
        cc,
        subject,
        preview,
        date_ts: ts,
        date_display,
        unread,
        flagged: false,
        has_attachment: !body.attachments.is_empty(),
    };
    Ok((header, body))
}

pub(super) async fn sync_pop3_inbox_with_session<S: Pop3SessionOps>(
    data_dir: &Path,
    cache: &CacheHandle,
    account: &AccountConfig,
    folder_id: u32,
    now_ts: i64,
    session: &mut S,
) -> Result<usize, String> {
    let account_id = account.id;
    let pgp_decrypt = load_preferences_async(data_dir)
        .await
        .map(|p| p.openpgp_inbound_decrypt)
        .unwrap_or(true);
    let (seen_uidls, pending_delete_uidls) = cache
        .run(move |c| {
            let seen = c.list_seen_pop3_uidls(account_id)?;
            let pending_del = c.list_pending_delete_pop3_uidls(account_id)?;
            Ok((seen, pending_del))
        })
        .await?;

    let server_uidls = session.uidl().await?;
    let pending = crate::pop3::select_pending_uidls(&server_uidls, &seen_uidls);
    let trusted_receivers =
        crate::verify::trusted_receiver_domains(&crate::verify::account_receiver_domains(account));

    let mut persisted_uids: HashSet<String> = HashSet::new();
    let mut imported_count = 0usize;
    for item in &pending {
        let raw = session.retr(item.seq).await?;
        let (header, body) =
            parse_rfc822_for_local_cache(&raw, &trusted_receivers, true, now_ts, pgp_decrypt)
                .await?;
        let uidl = item.uid.clone();
        cache
            .run(move |c| {
                c.commit_pop3_message(account_id, folder_id, header, &body, &uidl, now_ts)?;
                let _ = c.set_folder_remote_cursor(folder_id, false, "");
                Ok(())
            })
            .await?;
        persisted_uids.insert(item.uid.clone());
        imported_count += 1;
    }

    let due_uid_set: HashSet<String> = if !account.pop3_leave_on_server {
        let mut set = pending_delete_uidls;
        set.extend(persisted_uids);
        set
    } else if let Some(days) = account.pop3_delete_after_days {
        let cutoff_ts = now_ts.saturating_sub(i64::from(days) * 86_400);
        cache
            .run(move |c| c.list_pop3_uidls_due_for_delete(account_id, cutoff_ts))
            .await?
            .into_iter()
            .collect()
    } else {
        HashSet::new()
    };

    let mut deleted_uids = Vec::new();
    if !due_uid_set.is_empty() {
        for item in &server_uidls {
            if !item.uid.is_empty() && due_uid_set.contains(&item.uid) {
                session.dele(item.seq).await?;
                deleted_uids.push(item.uid.clone());
            }
        }
    }

    if !deleted_uids.is_empty() {
        session.quit().await?;
        cache
            .run(move |c| c.mark_pop3_uidls_deleted_on_server(account_id, &deleted_uids))
            .await?;
    } else {
        let _ = session.quit().await;
    }

    Ok(imported_count)
}

async fn sync_pop3_inbox(
    data_dir: &Path,
    cache: &CacheHandle,
    account: &AccountConfig,
    folder_id: u32,
) -> Result<(), String> {
    let sec = load_account_secrets_async(data_dir, account).await?;
    let pop3_cfg = build_pop3_client_config(account, sec.imap_password.clone());
    let mut client = crate::pop3::Pop3Client::connect(&pop3_cfg).await?;
    let now_ts = chrono::Utc::now().timestamp().max(1);
    sync_pop3_inbox_with_session(data_dir, cache, account, folder_id, now_ts, &mut client)
        .await
        .map(|_| ())
}
