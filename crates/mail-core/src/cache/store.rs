use std::cell::{RefCell, RefMut};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

#[cfg(test)]
use rusqlite::Connection;

use super::account_db::AccountDb;
use super::coordinator::{
    open_resolved_mail_dir, StorageCoordinator, StorageLeaseGuard, StorageLeaseKind,
};
use super::global_db::GlobalDb;
use super::helpers::{is_deleted_account_dir, sweep_deleted_account_dirs, DELETED_ACCOUNT_MARKER};
use super::id_codec::decode_scoped_id;
use super::migrate;
use super::{AccountLease, CacheStore, GateBinding, StoreMode};
use crate::config::{self, AccountConfig};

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

    pub(in crate::cache) fn open_split_internal(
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

    pub(in crate::cache) fn from_parts(mode: StoreMode, global: GlobalDb) -> Result<Self, String> {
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

    pub(in crate::cache) fn is_read_only(&self) -> bool {
        matches!(
            self.mode,
            StoreMode::Disk {
                read_only: true,
                ..
            }
        )
    }

    pub(in crate::cache) fn validate_binding(&self) -> Result<(), String> {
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

    pub(in crate::cache) fn begin_mail_op(
        &self,
        kind: StorageLeaseKind,
    ) -> Result<Option<StorageLeaseGuard>, String> {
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

    pub(in crate::cache) fn begin_global_op(
        &self,
        kind: StorageLeaseKind,
    ) -> Result<Option<StorageLeaseGuard>, String> {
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
    pub(in crate::cache) fn migrate_existing_accounts(&self) {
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

    pub(in crate::cache) fn load_special_folders_map(
        &self,
    ) -> HashMap<u32, config::SpecialFoldersConfig> {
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

    pub(in crate::cache) fn special_folders_for_account(
        &self,
        account_id: u32,
    ) -> Option<config::SpecialFoldersConfig> {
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

    pub(in crate::cache) fn refresh_slots_cache(&self) {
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

    pub(in crate::cache) fn resolve_preferred_dir_for_account(
        &self,
        account_id: u32,
    ) -> Option<String> {
        match &self.mode {
            StoreMode::Disk { app_data_dir, .. } => {
                let accounts = config::load_accounts_in(app_data_dir).ok()?;
                let acc = accounts.iter().find(|a| a.id == account_id)?;
                Some(config::resolve_account_storage_dir(acc, &accounts))
            }
            StoreMode::InMemory => Some(format!("account_{account_id}")),
        }
    }

    pub(in crate::cache) fn ensure_account_registered(
        &self,
        account_id: u32,
    ) -> Result<(u8, String), String> {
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

    pub(in crate::cache) fn account_id_for_slot(&self, slot: u8) -> Option<u32> {
        if let Some(&id) = self.slot_to_account.borrow().get(&slot) {
            return Some(id);
        }
        self.refresh_slots_cache();
        self.slot_to_account.borrow().get(&slot).copied()
    }

    pub(in crate::cache) fn has_account(&self, account_id: u32) -> bool {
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

    pub(in crate::cache) fn open_or_get_account_for_write(
        &self,
        account_id: u32,
    ) -> Result<AccountLease<'_>, String> {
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

    pub(in crate::cache) fn open_existing_account_for_read(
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

    pub(in crate::cache) fn resolve_target_account_ids(&self, allowed: Option<&[u32]>) -> Vec<u32> {
        if let Some(ids) = allowed {
            let mut deduped = ids.to_vec();
            deduped.sort_unstable();
            deduped.dedup();
            return deduped;
        }
        self.all_known_account_ids()
    }

    pub(in crate::cache) fn all_known_account_ids(&self) -> Vec<u32> {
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

    pub(in crate::cache) fn disk_query_targets(
        &self,
        account_ids: &[u32],
    ) -> Option<Vec<(u32, u8, PathBuf)>> {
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

    pub(in crate::cache) fn resolve_scoped_account(
        &self,
        external_id: u32,
    ) -> Result<Option<(u32, u32)>, String> {
        let Some((slot, local_id)) = decode_scoped_id(external_id) else {
            return Ok(None);
        };
        let Some(account_id) = self.account_id_for_slot(slot) else {
            return Ok(None);
        };
        Ok(Some((account_id, local_id)))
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
