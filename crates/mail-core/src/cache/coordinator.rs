use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::config;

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

pub(in crate::cache) fn open_resolved_mail_dir(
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
