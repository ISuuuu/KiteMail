use super::*;

use super::send::{is_plain_directory, send_outbox_item};
use super::sync::{
    build_pop3_client_config, refresh_account_watcher, resolve_move_dest_folder_id,
    sync_account_inner, sync_folder_inner, BackfillIndexState, InboxNotifyMode,
};

pub(super) async fn handle_change_mail_data_dir(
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

/// Microsoft OAuth 返回身份的归属判定结果（任务二：先用邮箱核对账号身份再换绑）。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum OAuthAccountMatch {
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
pub(super) fn resolve_oauth_account_match(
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

pub(super) fn needs_target_credential_check(
    account: &AccountConfig,
    existing: &[AccountConfig],
) -> bool {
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

async fn verify_pop3_login(config: &AccountConfig, password: &str) -> Result<(), String> {
    let pop3_cfg = build_pop3_client_config(config, password.to_string());
    let mut client = crate::pop3::Pop3Client::connect(&pop3_cfg).await?;
    let _ = client.stat().await?;
    let _ = client.quit().await;
    Ok(())
}

pub(super) async fn handle_verify_account(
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
        if cfg_cl.auth_backend == AuthBackend::MicrosoftGraphOAuth2 {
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

    if config.auth_backend == AuthBackend::Jmap {
        let jmap_url = config.jmap_url.clone();
        let jmap_user = config.jmap_username.clone();
        let jmap_secret = effective_imap.clone();
        let res = tokio::task::spawn_blocking(move || {
            jmap::verify_connection(&jmap_url, &jmap_user, &jmap_secret)
        })
        .await
        .unwrap_or_else(|e| Err(format!("JMAP 连接验证任务异常: {e}")));
        match res {
            Ok(_) => {
                let _ = ctx.evt_tx.send(WorkerEvent::AccountVerified {
                    ok: true,
                    message: "JMAP 会话发现与邮箱验证通过".to_string(),
                });
            }
            Err(e) => {
                let _ = ctx.evt_tx.send(WorkerEvent::AccountVerified {
                    ok: false,
                    message: e,
                });
            }
        }
        return;
    }

    let smtp_cfg = effective_smtp_account(&config);
    let is_pop3 = config.auth_backend == AuthBackend::Pop3Smtp;
    let (inbound_res, smtp_res) = if is_pop3 {
        tokio::join!(
            verify_pop3_login(&config, &effective_imap),
            smtp_client::verify_login(&smtp_cfg, &effective_smtp),
        )
    } else {
        tokio::join!(
            imap_client::verify_login(&config, &effective_imap),
            smtp_client::verify_login(&smtp_cfg, &effective_smtp),
        )
    };
    match (inbound_res, smtp_res) {
        (Ok(()), Ok(())) => {
            let _ = ctx.evt_tx.send(WorkerEvent::AccountVerified {
                ok: true,
                message: if is_pop3 {
                    "POP3 与 SMTP 验证均通过".to_string()
                } else {
                    "IMAP 与 SMTP 验证均通过".to_string()
                },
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

pub(super) async fn handle_save_and_sync_account(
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

        if matches!(
            cfg_cl.auth_backend,
            AuthBackend::Password | AuthBackend::Pop3Smtp | AuthBackend::Jmap
        ) {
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
    invalidate_jmap_session(account_id);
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

pub(super) async fn handle_start_microsoft_oauth(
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
        ..Default::default()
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

pub(super) async fn handle_delete_account(ctx: &WorkerContext, account_id: u32) {
    let _ = ctx
        .internal_tx
        .try_send(InternalCmd::StopWatcher { account_id });
    ctx.tokens.remove(account_id).await;
    ctx.imap_sessions.evict_account(account_id).await;
    invalidate_jmap_session(account_id);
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

pub(super) async fn handle_load_all_cached(ctx: &WorkerContext) {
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

pub(super) fn should_retry_cached_pgp_body(
    pgp_status: Option<&crate::pgp::PgpInboundStatus>,
    pgp_decrypt: bool,
    force_reload: bool,
) -> bool {
    let _ = (pgp_status, pgp_decrypt);
    // 已完成正文缓存且带 pgp_status（包括缺少 gpg、缺少私钥、口令不可用、签名无效等
    // 本地/永久性失败态）的邮件不再自动联网重拉，仅用户显式触发「重新解密 / 验签」
    // （force_reload = true）时强制重拉。
    force_reload
}

pub(super) async fn persist_fetched_message_body(
    main_cache: &CacheHandle,
    message_id: u32,
    fetched: FetchedMessageBody,
    newest_first: bool,
) -> Result<Option<(MessageDetail, u32, bool)>, String> {
    main_cache
        .run(move |c| {
            c.store_message_body_with_pgp_status(
                message_id,
                &fetched.body_text,
                fetched.body_html.as_deref(),
                &fetched.attachments,
                fetched.unsubscribe_url.as_deref(),
                fetched.unsubscribe_one_click,
                fetched.auth_results.as_deref(),
                fetched.receipt.as_ref(),
                fetched.sender_check.as_ref(),
                fetched.pgp_status.as_ref(),
            )?;
            c.get_message_detail_ordered(message_id, newest_first)
        })
        .await
}

pub(super) fn should_retry_cached_exchange_pgp_body(
    body_text: &str,
    attachments: &[crate::AttachmentMeta],
    pgp_status: Option<&crate::pgp::PgpInboundStatus>,
    pgp_decrypt: bool,
) -> bool {
    if !pgp_decrypt || pgp_status.is_some() {
        return false;
    }
    let body_trimmed = body_text.trim();
    if !body_trimmed.is_empty() && body_trimmed != "(此邮件无可读正文)" {
        return false;
    }
    attachments.len() == 2
        && attachments.iter().any(|a| {
            a.mime_type
                .trim()
                .eq_ignore_ascii_case("application/pgp-encrypted")
        })
}

pub(super) async fn handle_load_message_body(
    ctx: &WorkerContext,
    account_id: u32,
    message_id: u32,
    force_reload: bool,
    pgp_passphrase: Option<crate::pgp::TransientPassphrase>,
) {
    let newest_first = pref_thread_newest_first_async(&ctx.data_dir).await;
    let Ok(Some((detail, uid, body_loaded))) = ctx
        .main_cache
        .run(move |cache| cache.get_message_detail_ordered(message_id, newest_first))
        .await
    else {
        return;
    };
    let pgp_decrypt = load_preferences_async(&ctx.data_dir)
        .await
        .map(|prefs| prefs.openpgp_inbound_decrypt)
        .unwrap_or(true)
        || pgp_passphrase.is_some();
    let retry_cached_pgp = body_loaded
        && (should_retry_cached_pgp_body(detail.pgp_status.as_ref(), pgp_decrypt, force_reload)
            || should_retry_cached_exchange_pgp_body(
                &detail.body_text,
                &detail.attachments,
                detail.pgp_status.as_ref(),
                pgp_decrypt,
            ));
    let has_unresolved_cached_cid = body_loaded
        && detail
            .body_html
            .as_deref()
            .is_some_and(crate::mime::html_has_cid_ref)
        && ctx
            .retried_cid_bodies
            .lock()
            .map(|set| !set.contains(&message_id))
            .unwrap_or(false);
    if body_loaded && !retry_cached_pgp && !has_unresolved_cached_cid {
        let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
        return;
    }
    let Ok(account) = load_account_config_async(&ctx.data_dir, account_id).await else {
        let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
        return;
    };
    let mut marked_cid_retry = false;
    if body_loaded && !retry_cached_pgp {
        if account.auth_backend != AuthBackend::MicrosoftGraphOAuth2 {
            let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
            return;
        }
        if let Ok(mut set) = ctx.retried_cid_bodies.lock() {
            if !set.insert(message_id) {
                let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
                return;
            }
            marked_cid_retry = true;
        }
    }

    if account.auth_backend == AuthBackend::Pop3Smtp {
        if body_loaded {
            let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
        } else {
            let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoadFailed {
                account_id,
                message_id,
                message: "POP3 邮件正文未缓存在本地".to_string(),
            });
        }
        return;
    }

    let meta_res = ctx
        .main_cache
        .run(move |cache| match account.auth_backend {
            AuthBackend::MicrosoftGraphOAuth2 | AuthBackend::Pop3Smtp | AuthBackend::Jmap => Ok((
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
        Ok((None, None, None))
            if matches!(
                account.auth_backend,
                AuthBackend::MicrosoftGraphOAuth2 | AuthBackend::Jmap
            ) =>
        {
            let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
            return;
        }
        Ok(tuple) => tuple,
        Err(e) => {
            if marked_cid_retry {
                if let Ok(mut set) = ctx.retried_cid_bodies.lock() {
                    set.remove(&message_id);
                }
            }
            if body_loaded {
                let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
            }
            if !marked_cid_retry {
                let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoadFailed {
                    account_id,
                    message_id,
                    message: e,
                });
            }
            return;
        }
    };

    {
        let Ok(mut set) = ctx.in_flight_bodies.lock() else {
            if marked_cid_retry {
                if let Ok(mut rset) = ctx.retried_cid_bodies.lock() {
                    rset.remove(&message_id);
                }
            }
            return;
        };
        if !set.insert(message_id) {
            if marked_cid_retry {
                if let Ok(mut rset) = ctx.retried_cid_bodies.lock() {
                    rset.remove(&message_id);
                }
            }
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

    let fetch_res = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            let remote_id = remote_id_opt.unwrap_or_default();
            let graph_res = match ctx.tokens.ensure_graph_token(&account).await {
                Ok(token) => tokio::task::spawn_blocking(move || {
                    graph_client::fetch_message_body_with_pgp_raw(
                        &token,
                        &remote_id,
                        &trusted_receivers,
                    )
                })
                .await
                .unwrap_or_else(|e| Err(format!("Graph 任务异常: {e}"))),
                Err(e) => Err(e),
            };
            match graph_res {
                Ok((mut fetched, raw_mime)) => {
                    crate::pgp::apply_inbound_with_sender_and_passphrase_async(
                        &mut fetched,
                        raw_mime.as_deref(),
                        Some(&detail.sender),
                        pgp_decrypt,
                        pgp_passphrase
                            .as_ref()
                            .map(crate::pgp::TransientPassphrase::as_str),
                    )
                    .await;
                    Ok(fetched)
                }
                Err(e) => Err(e),
            }
        }
        AuthBackend::Jmap => {
            let remote_id = remote_id_opt.unwrap_or_default();
            let jmap_res = match load_jmap_session_and_auth(&ctx.data_dir, &account, false).await {
                Ok((session, auth)) => {
                    let trusted = trusted_receivers.clone();
                    tokio::task::spawn_blocking(move || {
                        jmap::fetch_message_body_with_pgp_raw(
                            &session, &auth, &remote_id, &trusted, true,
                        )
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("JMAP 正文任务异常: {e}")))
                }
                Err(e) => Err(e),
            };
            match jmap_res {
                Ok((mut fetched, raw_mime)) => {
                    crate::pgp::apply_inbound_with_sender_and_passphrase_async(
                        &mut fetched,
                        raw_mime.as_deref(),
                        Some(&detail.sender),
                        pgp_decrypt,
                        pgp_passphrase
                            .as_ref()
                            .map(crate::pgp::TransientPassphrase::as_str),
                    )
                    .await;
                    Ok(fetched)
                }
                Err(e) => Err(e),
            }
        }
        AuthBackend::Password => {
            let folder_path = folder_path_opt.unwrap_or_default();
            match load_account_secrets_async(&ctx.data_dir, &account).await {
                Ok(sec) => {
                    imap_client::fetch_message_body_with_passphrase(
                        &account,
                        &sec.imap_password,
                        &folder_path,
                        uid,
                        pgp_decrypt,
                        expected_uid_validity,
                        pgp_passphrase
                            .as_ref()
                            .map(crate::pgp::TransientPassphrase::as_str),
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
        AuthBackend::Pop3Smtp => Err("POP3 邮件正文未缓存在本地".to_string()),
    };

    match fetch_res {
        Ok(fetched) => {
            let db_res =
                persist_fetched_message_body(&ctx.main_cache, message_id, fetched, newest_first)
                    .await;

            match db_res {
                Ok(Some((updated, _, _))) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(updated));
                }
                Ok(None) => {}
                Err(e) => {
                    if marked_cid_retry {
                        if let Ok(mut set) = ctx.retried_cid_bodies.lock() {
                            set.remove(&message_id);
                        }
                    }
                    if body_loaded {
                        let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
                    }
                    if !marked_cid_retry {
                        let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoadFailed {
                            account_id,
                            message_id,
                            message: e,
                        });
                    }
                }
            }
        }
        Err(e) => {
            if marked_cid_retry {
                if let Ok(mut set) = ctx.retried_cid_bodies.lock() {
                    set.remove(&message_id);
                }
            }
            if body_loaded {
                let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoaded(detail));
            }
            if !marked_cid_retry {
                let _ = ctx.evt_tx.send(WorkerEvent::MessageBodyLoadFailed {
                    account_id,
                    message_id,
                    message: format!("[{}] {e}", account.email),
                });
            }
        }
    }
}

pub(super) async fn fetch_raw_message_bytes(
    data_dir: &Path,
    main_cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account: &AccountConfig,
    message_id: u32,
    uid: u32,
    folder_path: &str,
) -> Result<Vec<u8>, String> {
    match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            match main_cache
                .run(move |cache| cache.get_message_remote_id(message_id))
                .await
            {
                Ok(Some(remote_id)) => match ensure_graph_token(tokens, account).await {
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
        AuthBackend::Jmap => {
            match main_cache
                .run(move |cache| cache.get_message_remote_id(message_id))
                .await
            {
                Ok(Some(remote_id)) => {
                    let (session, auth) =
                        load_jmap_session_and_auth(data_dir, account, false).await?;
                    tokio::task::spawn_blocking(move || {
                        jmap::fetch_raw_message(&session, &auth, &remote_id)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("JMAP 原文任务异常: {e}")))
                }
                Ok(None) => Err("本地缓存中缺少该邮件的远端 ID，无法导出原文".to_string()),
                Err(e) => Err(e),
            }
        }
        AuthBackend::Pop3Smtp => Err("POP3 账号暂不支持导出原始邮件报文（.eml）".to_string()),
        AuthBackend::Password => {
            let fp_cl = folder_path.to_string();
            let account_id = account.id;
            let expected_uid_validity = main_cache
                .run(move |cache| Ok(cached_folder_uid_validity(cache, account_id, &fp_cl)))
                .await
                .ok()
                .flatten();
            let sec = load_account_secrets_async(data_dir, account).await?;
            imap_client::fetch_raw_message(
                account,
                &sec.imap_password,
                folder_path,
                uid,
                expected_uid_validity,
            )
            .await
        }
    }
}

pub(super) async fn handle_fetch_raw_message(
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
    let res = fetch_raw_message_bytes(
        &ctx.data_dir,
        &ctx.main_cache,
        &ctx.tokens,
        &account,
        message_id,
        uid,
        &folder_path,
    )
    .await;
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

pub(super) async fn handle_mark_folder_all_read(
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
    let uses_remote_id = matches!(
        account.auth_backend,
        AuthBackend::MicrosoftGraphOAuth2 | AuthBackend::Jmap
    );
    let local_res = ctx
        .main_cache
        .run(move |cache| {
            let remote_unread = if uses_remote_id {
                Some(cache.folder_unread_remote_ids(folder_id)?)
            } else {
                None
            };
            let _ = cache.set_folder_all_seen(folder_id);
            let folders = cache.list_folders(account_id).ok();
            Ok((remote_unread, folders))
        })
        .await;
    let (remote_unread, folders) = match local_res {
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
            let unread = remote_unread.unwrap_or_default();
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
        AuthBackend::Jmap => {
            let unread: Vec<String> = remote_unread
                .unwrap_or_default()
                .into_iter()
                .map(|(_, rid)| rid)
                .filter(|rid| !rid.trim().is_empty())
                .collect();
            if unread.is_empty() {
                Ok(())
            } else {
                match load_jmap_session_and_auth(&ctx.data_dir, &account, false).await {
                    Ok((session, auth)) => tokio::task::spawn_blocking(move || {
                        for chunk in unread.chunks(50) {
                            let updates: HashMap<String, jmap::JmapEmailUpdate> = chunk
                                .iter()
                                .map(|id| {
                                    (
                                        id.clone(),
                                        jmap::JmapEmailUpdate {
                                            seen: Some(true),
                                            ..Default::default()
                                        },
                                    )
                                })
                                .collect();
                            jmap::set_emails(&session, &auth, None, &updates, &[])
                                .and_then(|r| r.ensure_all_succeeded())?;
                        }
                        Ok(())
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("JMAP 全部已读任务异常: {e}"))),
                    Err(e) => Err(e),
                }
            }
        }
        AuthBackend::Pop3Smtp => Ok(()),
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

pub(super) async fn handle_empty_folder(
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
    let res = if account.auth_backend == AuthBackend::Pop3Smtp {
        Ok(())
    } else if account.auth_backend == AuthBackend::Jmap {
        match load_jmap_session_and_auth(&ctx.data_dir, &account, false).await {
            Ok((session, auth)) => {
                let fp = folder_path.clone();
                tokio::task::spawn_blocking(move || {
                    loop {
                        let q = jmap::query_emails(&session, &auth, Some(&fp), 0, 100)?;
                        if q.ids.is_empty() {
                            break;
                        }
                        for chunk in q.ids.chunks(50) {
                            jmap::set_emails(&session, &auth, None, &HashMap::new(), chunk)
                                .and_then(|r| r.ensure_all_succeeded())?;
                        }
                        if q.ids.len() < 100 {
                            break;
                        }
                    }
                    Ok(())
                })
                .await
                .unwrap_or_else(|e| Err(format!("JMAP 清空文件夹任务异常: {e}")))
            }
            Err(e) => Err(e),
        }
    } else {
        match load_account_secrets_async(&ctx.data_dir, &account).await {
            Ok(sec) => imap_client::empty_folder(&account, &sec.imap_password, &folder_path).await,
            Err(e) => Err(e),
        }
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

pub(super) async fn handle_fetch_attachment_bytes(ctx: &WorkerContext, attachment_id: u32) {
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

pub(super) async fn handle_undo_message_move(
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
        AuthBackend::Jmap => {
            let cur = current_folder_path.clone();
            let rfc = rfc_message_id.clone();
            let orig = original_folder_path.clone();
            match load_jmap_session_and_auth(&ctx.data_dir, &account, false).await {
                Ok((session, auth)) => tokio::task::spawn_blocking(move || {
                    let Some(eid) =
                        jmap::find_email_id_by_rfc_message_id(&session, &auth, &cur, &rfc)?
                    else {
                        return Err("远端邮箱中未找到待撤销移动的邮件".to_string());
                    };
                    let updates = HashMap::from([(
                        eid,
                        jmap::JmapEmailUpdate {
                            move_to_mailboxes: Some(vec![orig]),
                            ..Default::default()
                        },
                    )]);
                    jmap::set_emails(&session, &auth, None, &updates, &[])
                        .and_then(|r| r.ensure_all_succeeded())
                })
                .await
                .unwrap_or_else(|e| Err(format!("JMAP 撤销移动任务异常: {e}"))),
                Err(e) => Err(e),
            }
        }
        AuthBackend::Pop3Smtp => {
            let cur = current_folder_path.clone();
            let rfc = rfc_message_id.clone();
            let orig = original_folder_path.clone();
            ctx.main_cache
                .run(move |c| {
                    let Some(msg_id) =
                        c.find_message_by_rfc_id_in_folder(account_id, &cur, &rfc)?
                    else {
                        return Err("本地缓存中未找到待撤销移动的邮件".to_string());
                    };
                    c.move_message_within_account(msg_id, &orig)
                })
                .await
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
                if account.auth_backend != AuthBackend::Pop3Smtp {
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
                            InboxNotifyMode::Silent,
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

pub(super) async fn handle_export_forward_attachments(ctx: &WorkerContext, message_id: u32) {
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

pub(super) async fn handle_save_attachment(
    ctx: &WorkerContext,
    attachment_id: u32,
    dest_path: PathBuf,
) {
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

pub(super) async fn handle_save_all_attachments(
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

pub(super) async fn handle_strip_attachment(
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
    if matches!(
        account.auth_backend,
        AuthBackend::MicrosoftGraphOAuth2 | AuthBackend::Jmap
    ) {
        let label = if account.auth_backend == AuthBackend::Jmap {
            "JMAP"
        } else {
            "Microsoft Graph"
        };
        let _ = ctx.evt_tx.send(WorkerEvent::AttachmentStripFailed {
            account_id,
            message_id,
            attachment_id,
            message: format!("{label} 账号暂不支持服务端剥离附件"),
        });
        return;
    }
    if account.auth_backend == AuthBackend::Pop3Smtp {
        match ctx
            .main_cache
            .run(move |cache| {
                cache.delete_attachment_and_update_uid(message_id, attachment_id, None)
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
                    text: format!("已从本地缓存剥离附件：{attachment_name}"),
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

pub(super) async fn handle_set_account_enabled(
    ctx: &WorkerContext,
    account_id: u32,
    enabled: bool,
) {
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
                            Some(&ctx_cl.outbox_pgp_overrides),
                            Some(&ctx_cl.outbox_pgp_passphrases),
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

pub(super) async fn handle_create_folder(
    ctx: &WorkerContext,
    account_id: u32,
    folder_path: String,
) {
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
    if account.auth_backend == AuthBackend::Jmap {
        let leaf = trimmed
            .rsplit(['/', '.'])
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&trimmed)
            .to_string();
        let res = match load_jmap_session_and_auth(&ctx.data_dir, &account, false).await {
            Ok((session, auth)) => tokio::task::spawn_blocking(move || {
                jmap::create_mailbox(&session, &auth, &leaf, None)?;
                let mbs = jmap::get_mailboxes(&session, &auth)?;
                Ok::<_, String>(jmap::mailboxes_to_remote_folders(&mbs))
            })
            .await
            .unwrap_or_else(|e| Err(format!("JMAP 新建文件夹任务异常: {e}"))),
            Err(e) => Err(e),
        };
        match res {
            Ok(list) => {
                if let Ok(folders) = ctx
                    .main_cache
                    .run(move |cache| cache.sync_folders_with_flags(account_id, &list))
                    .await
                {
                    let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                        account_id,
                        folders,
                    });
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
        return;
    }
    if account.auth_backend == AuthBackend::Pop3Smtp {
        let path_cl = trimmed.clone();
        match ctx
            .main_cache
            .run(move |cache| cache.create_local_folder(account_id, &path_cl))
            .await
        {
            Ok(folders) => {
                let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                    account_id,
                    folders,
                });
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

pub(super) async fn handle_rename_folder(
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
    if account.auth_backend == AuthBackend::Jmap {
        let old_cl = old_path.clone();
        let new_cl = trimmed.clone();
        let res = match load_jmap_session_and_auth(&ctx.data_dir, &account, false).await {
            Ok((session, auth)) => tokio::task::spawn_blocking(move || {
                jmap::rename_mailbox(&session, &auth, &old_cl, &new_cl)
            })
            .await
            .unwrap_or_else(|e| Err(format!("JMAP 重命名文件夹任务异常: {e}"))),
            Err(e) => Err(e),
        };
        match res {
            Ok(()) => {
                let leaf_cl = trimmed.clone();
                match ctx
                    .main_cache
                    .run(move |cache| {
                        cache.rename_folder_entry(
                            account_id, folder_id, &old_path, &old_path, &leaf_cl, None,
                        )
                    })
                    .await
                {
                    Ok(folders) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                            account_id,
                            folders,
                        });
                        let _ = ctx.evt_tx.send(WorkerEvent::Status {
                            account_id: Some(account_id),
                            text: format!("已将文件夹重命名为「{trimmed}」"),
                        });
                    }
                    Err(e) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::Error {
                            account_id: Some(account_id),
                            message: format!("远端文件夹已重命名，但更新本地缓存失败: {e}"),
                        });
                    }
                }
            }
            Err(e) => {
                let _ = ctx.evt_tx.send(WorkerEvent::Error {
                    account_id: Some(account_id),
                    message: e,
                });
            }
        }
        return;
    }
    if account.auth_backend == AuthBackend::Pop3Smtp {
        if old_path.eq_ignore_ascii_case("INBOX") {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: "收件箱不支持重命名".to_string(),
            });
            return;
        }
        let delim = if old_path.contains('/') {
            Some("/")
        } else if old_path.contains('.') {
            Some(".")
        } else {
            None
        };
        let new_path = match delim.and_then(|d| old_path.rfind(d).map(|idx| (d, idx))) {
            Some((d, idx)) => format!("{}{}{}", &old_path[..idx], d, trimmed),
            None => trimmed.clone(),
        };
        if new_path == old_path {
            return;
        }
        let leaf_cl = trimmed.clone();
        let delim_owned = delim.map(str::to_string);
        match ctx
            .main_cache
            .run(move |cache| {
                cache.rename_folder_entry(
                    account_id,
                    folder_id,
                    &old_path,
                    &new_path,
                    &leaf_cl,
                    delim_owned.as_deref(),
                )
            })
            .await
        {
            Ok(folders) => {
                let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                    account_id,
                    folders,
                });
                let _ = ctx.evt_tx.send(WorkerEvent::Status {
                    account_id: Some(account_id),
                    text: format!("已将文件夹重命名为「{trimmed}」"),
                });
            }
            Err(e) => {
                let _ = ctx.evt_tx.send(WorkerEvent::Error {
                    account_id: Some(account_id),
                    message: e,
                });
            }
        }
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

pub(super) async fn handle_delete_folder(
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
    if account.auth_backend == AuthBackend::Jmap {
        let fp_cl = folder_path.clone();
        let res = match load_jmap_session_and_auth(&ctx.data_dir, &account, false).await {
            Ok((session, auth)) => {
                tokio::task::spawn_blocking(move || jmap::delete_mailbox(&session, &auth, &fp_cl))
                    .await
                    .unwrap_or_else(|e| Err(format!("JMAP 删除文件夹任务异常: {e}")))
            }
            Err(e) => Err(e),
        };
        match res {
            Ok(()) => {
                match ctx
                    .main_cache
                    .run(move |cache| cache.delete_folder_entry(account_id, folder_id))
                    .await
                {
                    Ok(folders) => {
                        let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                            account_id,
                            folders,
                        });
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
            Err(e) => {
                let _ = ctx.evt_tx.send(WorkerEvent::Error {
                    account_id: Some(account_id),
                    message: e,
                });
            }
        }
        return;
    }
    if account.auth_backend == AuthBackend::Pop3Smtp {
        if folder_path.eq_ignore_ascii_case("INBOX") {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: "收件箱不支持删除".to_string(),
            });
            return;
        }
        match ctx
            .main_cache
            .run(move |cache| cache.delete_folder_entry(account_id, folder_id))
            .await
        {
            Ok(folders) => {
                let _ = ctx.evt_tx.send(WorkerEvent::FoldersLoaded {
                    account_id,
                    folders,
                });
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

/// Destination folder role or explicit path for server-side message moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum MoveTarget {
    Archive,
    Trash,
    Spam,
    Folder(String),
}

fn resolve_move_target_path(
    cache: &CacheStore,
    account_id: u32,
    special: &config::SpecialFoldersConfig,
    target: &MoveTarget,
    is_graph: bool,
) -> Result<Option<String>, String> {
    let configured = match target {
        MoveTarget::Archive => special.archive.trim(),
        MoveTarget::Trash => special.trash.trim(),
        MoveTarget::Spam => special.junk.trim(),
        MoveTarget::Folder(path) => return Ok(Some(path.clone())),
    };
    if !configured.is_empty() {
        let folders = cache.list_folders(account_id)?;
        if let Some(found) = folders.iter().find(|f| f.path == configured).or_else(|| {
            folders
                .iter()
                .find(|f| f.path.eq_ignore_ascii_case(configured))
        }) {
            return Ok(Some(found.path.clone()));
        }
    }
    match target {
        MoveTarget::Archive => match cache.find_archive_folder(account_id)? {
            Some((_, path)) => Ok(Some(path)),
            None => Err("该账号没有归档文件夹，无法归档邮件".to_string()),
        },
        MoveTarget::Trash => {
            if is_graph {
                match cache.find_trash_folder(account_id)? {
                    Some((_, path)) => Ok(Some(path)),
                    None => Ok(Some("deleteditems".to_string())),
                }
            } else {
                Ok(cache.find_trash_folder(account_id)?.map(|(_, path)| path))
            }
        }
        MoveTarget::Spam => match cache.find_spam_folder(account_id)? {
            Some((_, path)) => Ok(Some(path)),
            None if is_graph => Ok(Some("junkemail".to_string())),
            None => Err("该账号没有垃圾邮件文件夹，无法标记为垃圾邮件".to_string()),
        },
        MoveTarget::Folder(path) => Ok(Some(path.clone())),
    }
}

/// Move a message to the account's archive, trash, spam, or explicit target
/// folder on the server, then drop it from the local cache and emit a
/// completion event. Failures (missing account config, missing remote ID,
/// no target folder, remote error) are reported through the regular error
/// event channel.
#[allow(clippy::too_many_arguments)]
pub(super) async fn move_message_inner(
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
            let special_cl = account.special_folders.clone();
            let prep = cache
                .run(move |c| {
                    let remote_id = c.get_message_remote_id(message_id)?;
                    let Some(remote_id) = remote_id else {
                        return Ok(Err(None));
                    };
                    let dest_folder =
                        resolve_move_target_path(c, account_id, &special_cl, &target_cl, true)
                            .and_then(|opt| opt.ok_or_else(|| "未找到目标文件夹".to_string()));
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
        AuthBackend::Jmap => {
            let target_cl = target.clone();
            let special_cl = account.special_folders.clone();
            let prep = cache
                .run(move |c| {
                    let remote_id = c.get_message_remote_id(message_id)?;
                    let Some(remote_id) = remote_id else {
                        return Ok(Err(None));
                    };
                    let dest_opt =
                        resolve_move_target_path(c, account_id, &special_cl, &target_cl, false)?;
                    match (dest_opt, &target_cl) {
                        (Some(dest), _) => Ok(Ok((remote_id, Some(dest)))),
                        (None, MoveTarget::Trash) => Ok(Ok((remote_id, None))),
                        (None, _) => Ok(Err(Some("未找到目标文件夹".to_string()))),
                    }
                })
                .await;
            match prep {
                Ok(Ok((remote_id, dest_opt))) => {
                    dest_for_undo = dest_opt.clone();
                    match load_jmap_session_and_auth(data_dir, &account, false).await {
                        Ok((session, auth)) => {
                            tokio::task::spawn_blocking(move || match dest_opt {
                                Some(dest) => {
                                    let updates = HashMap::from([(
                                        remote_id,
                                        jmap::JmapEmailUpdate {
                                            move_to_mailboxes: Some(vec![dest]),
                                            ..Default::default()
                                        },
                                    )]);
                                    jmap::set_emails(&session, &auth, None, &updates, &[])
                                        .and_then(|r| r.ensure_all_succeeded())
                                }
                                None => jmap::set_emails(
                                    &session,
                                    &auth,
                                    None,
                                    &HashMap::new(),
                                    &[remote_id],
                                )
                                .and_then(|r| r.ensure_all_succeeded()),
                            })
                            .await
                            .unwrap_or_else(|e| Err(format!("JMAP 移动任务异常: {e}")))
                        }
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
        AuthBackend::Pop3Smtp => {
            let target_cl = target.clone();
            let special_cl = account.special_folders.clone();
            let cur_path = detail.folder_path.clone();
            match cache
                .run(move |c| {
                    let dest_opt =
                        resolve_move_target_path(c, account_id, &special_cl, &target_cl, false)?;
                    match dest_opt {
                        Some(dest) => {
                            if target_cl == MoveTarget::Trash
                                && cur_path.eq_ignore_ascii_case(&dest)
                            {
                                let _ = c.remove_message(message_id)?;
                                Ok(Ok(None))
                            } else if cur_path.eq_ignore_ascii_case(&dest) {
                                Ok(Err(true))
                            } else {
                                c.move_message_within_account(message_id, &dest)?;
                                Ok(Ok(Some(dest)))
                            }
                        }
                        None if target_cl == MoveTarget::Trash => {
                            let _ = c.remove_message(message_id)?;
                            Ok(Ok(None))
                        }
                        None => Err("未找到目标文件夹".to_string()),
                    }
                })
                .await
            {
                Ok(Ok(dest_opt)) => {
                    dest_for_undo = dest_opt;
                    Ok(())
                }
                Ok(Err(_already_in_dest)) => {
                    let _ = evt_tx.send(WorkerEvent::Status {
                        account_id: Some(account_id),
                        text: "邮件已在目标文件夹中".to_string(),
                    });
                    return;
                }
                Err(e) => Err(e),
            }
        }
        AuthBackend::Password => {
            let folder_id = detail.folder_id;
            let target_cl = target.clone();
            let special_cl = account.special_folders.clone();
            let prep = cache
                .run(move |c| {
                    let expected_uid_validity = cached_uid_validity_for_folder_id(c, folder_id);
                    let dest_folder =
                        resolve_move_target_path(c, account_id, &special_cl, &target_cl, false)?;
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
            let target_hint = match &target {
                MoveTarget::Trash => Some(UnifiedView::Trash),
                MoveTarget::Spam => Some(UnifiedView::Junk),
                MoveTarget::Archive => Some(UnifiedView::Archive),
                MoveTarget::Folder(_) => None,
            };
            let dest_for_tags = dest_for_undo.clone();
            let account_for_tags = account.clone();
            // Drop the message from the old folder's cache; the UI refreshes
            // its lists when it receives the completion event.
            if let Ok(folders) = cache
                .run(move |c| {
                    if account_for_tags.auth_backend != AuthBackend::Pop3Smtp {
                        if let Some(dest) = dest_for_tags.as_deref() {
                            let resolved_dest = c
                                .list_folders(account_id)
                                .ok()
                                .and_then(|folders| {
                                    resolve_move_dest_folder_id(
                                        &folders,
                                        &account_for_tags,
                                        dest,
                                        target_hint,
                                    )
                                    .and_then(|fid| {
                                        folders.into_iter().find(|f| f.id == fid).map(|f| f.path)
                                    })
                                })
                                .unwrap_or_else(|| dest.to_string());
                            let _ = c.preserve_message_tags_for_move(message_id, &resolved_dest);
                        }
                        let _ = c.remove_message(message_id);
                    }
                    c.list_folders(account_id)
                })
                .await
            {
                if account.auth_backend != AuthBackend::Pop3Smtp {
                    if let (Some(bg), Some(dest)) = (background, dest_for_undo.as_deref()) {
                        if let Some(dest_folder_id) =
                            resolve_move_dest_folder_id(&folders, &account, dest, target_hint)
                        {
                            bg.mark_folder_dirty(dest_folder_id);
                        }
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
        AuthBackend::Jmap => {
            if remote_part.is_empty() {
                return Err(format!("缺少远端附件 Blob 定位信息 ({filename})"));
            }
            let (session, auth) = load_jmap_session_and_auth(data_dir, &account, false).await?;
            let fn_cl = filename.clone();
            let mime_cl = mime_type.clone();
            tokio::task::spawn_blocking(move || {
                jmap::download_blob(&session, &auth, &remote_part, &fn_cl, &mime_cl)
            })
            .await
            .map_err(|e| format!("下载 JMAP 附件任务异常: {e}"))??
        }
        AuthBackend::Pop3Smtp => {
            return Err(format!("POP3 附件 ({filename}) 仅支持从本地缓存读取"));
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

/// 按智能文件夹绑定的账号收窄跨文件夹搜索的账号作用域。
///
/// - 绑定为 `None`（全部账号）时保持启用账号列表不变；
/// - 绑定为 `Some(id)` 且该账号仍处于启用列表时，只保留该账号；
/// - 绑定账号已被停用或不存在时返回空列表（调用方以空结果兜底，
///   上层 UI 已通过 toast 提示用户重新绑定，不会回退为全部账号）。
pub(super) fn scope_search_account_ids(enabled: Vec<u32>, account_id: Option<u32>) -> Vec<u32> {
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

pub(super) fn merge_filter_options(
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
pub(super) fn unsubscribe_one_click_post(url: &str) -> Result<(), String> {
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
pub(super) fn commit_and_collect_remote_search_summaries(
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
pub(super) async fn search_server_inner(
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
                AuthBackend::Jmap => {
                    let Ok((session, auth)) =
                        load_jmap_session_and_auth(data_dir, &account, false).await
                    else {
                        return Vec::new();
                    };
                    let q = search_text;
                    let res = tokio::task::spawn_blocking(move || {
                        jmap::search_emails(&session, &auth, &q, 50)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("JMAP 搜索任务异常: {e}")));
                    let Ok(hits) = res else {
                        return Vec::new();
                    };
                    cache
                        .run(move |c| {
                            let folders = c.list_folders(account_id).unwrap_or_default();
                            let folder_id_by_mailbox: HashMap<&str, u32> =
                                folders.iter().map(|f| (f.path.as_str(), f.id)).collect();
                            let mut by_folder: HashMap<
                                u32,
                                Vec<(crate::cache::CachedHeaderInput, String)>,
                            > = HashMap::new();
                            for hit in hits {
                                let target_fid = hit
                                    .mailbox_ids
                                    .iter()
                                    .filter(|(_, present)| **present)
                                    .find_map(|(mb_id, _)| folder_id_by_mailbox.get(mb_id.as_str()))
                                    .copied();
                                if let Some(local_fid) = target_fid {
                                    by_folder
                                        .entry(local_fid)
                                        .or_default()
                                        .push(jmap::email_to_cached_header(&hit));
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
                AuthBackend::Pop3Smtp => Vec::new(),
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

#[cfg(test)]
mod s06_move_target_tests {
    use super::{resolve_move_target_path, MoveTarget};
    use crate::cache::{CacheStore, RemoteFolder};
    use crate::config::SpecialFoldersConfig;

    fn rf(name: &str, path: &str) -> RemoteFolder {
        RemoteFolder {
            name: name.to_string(),
            path: path.to_string(),
            unread_count: 0,
            total_count: 0,
        }
    }

    #[test]
    fn move_target_prefers_configured_existing_special_folders_and_falls_back() {
        let mut cache = CacheStore::open_in_memory().unwrap();
        cache
            .sync_folders(
                1,
                &[
                    rf("收件箱", "INBOX"),
                    rf("Vault", "Custom/Vault"),
                    rf("Archive", "Archive"),
                    rf("Bin", "Custom/Bin"),
                    rf("Quarantine", "Custom/Quarantine"),
                ],
            )
            .unwrap();

        let special = SpecialFoldersConfig {
            archive: "Custom/Vault".to_string(),
            trash: "Custom/Bin".to_string(),
            junk: "Custom/Quarantine".to_string(),
            ..Default::default()
        };

        assert_eq!(
            resolve_move_target_path(&cache, 1, &special, &MoveTarget::Archive, false).unwrap(),
            Some("Custom/Vault".to_string())
        );
        assert_eq!(
            resolve_move_target_path(&cache, 1, &special, &MoveTarget::Trash, false).unwrap(),
            Some("Custom/Bin".to_string())
        );
        assert_eq!(
            resolve_move_target_path(&cache, 1, &special, &MoveTarget::Spam, false).unwrap(),
            Some("Custom/Quarantine".to_string())
        );
        assert_eq!(
            resolve_move_target_path(&cache, 1, &special, &MoveTarget::Trash, true).unwrap(),
            Some("Custom/Bin".to_string())
        );

        // 配置的路径不存在于本地文件夹列表时回落启发式或 Graph well-known。
        let stale = SpecialFoldersConfig {
            archive: "Missing/Archive".to_string(),
            trash: "Missing/Trash".to_string(),
            junk: "Missing/Junk".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_move_target_path(&cache, 1, &stale, &MoveTarget::Archive, false).unwrap(),
            Some("Archive".to_string())
        );
        assert_eq!(
            resolve_move_target_path(&cache, 1, &stale, &MoveTarget::Trash, true).unwrap(),
            Some("deleteditems".to_string())
        );
        assert_eq!(
            resolve_move_target_path(&cache, 1, &stale, &MoveTarget::Trash, false).unwrap(),
            None
        );
        assert_eq!(
            resolve_move_target_path(&cache, 1, &stale, &MoveTarget::Spam, true).unwrap(),
            Some("junkemail".to_string())
        );
    }
}

#[cfg(test)]
mod pgp_retry_tests {
    use super::should_retry_cached_pgp_body;

    #[test]
    fn cached_pgp_retry_predicate_only_retries_on_force_reload() {
        use crate::pgp::{PgpInboundStatus, PgpSignatureState};

        let missing_gpg = PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Unknown,
            summary: "OpenPGP 内容未能处理：未找到可用的 GnuPG 引擎".to_string(),
            ok: false,
            error_kind: None,
        };
        let missing_secret_key = PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Unknown,
            summary: "OpenPGP 内容未能处理：gpg: decryption failed: No secret key".to_string(),
            ok: false,
            error_kind: None,
        };
        let passphrase_required = PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Unknown,
            summary: "OpenPGP 内容未能处理：gpg: decryption failed: Operation cancelled"
                .to_string(),
            ok: false,
            error_kind: None,
        };
        let missing_pubkey = PgpInboundStatus {
            encrypted: false,
            signature: PgpSignatureState::MissingKey,
            summary: "缺少发件人公钥，无法验签".to_string(),
            ok: false,
            error_kind: None,
        };
        let untrusted = PgpInboundStatus {
            encrypted: false,
            signature: PgpSignatureState::Untrusted,
            summary: "签名来自未验证公钥（OpenPGP 信任度未知）".to_string(),
            ok: false,
            error_kind: None,
        };
        let invalid = PgpInboundStatus {
            encrypted: false,
            signature: PgpSignatureState::Invalid,
            summary: "签名无效（内容可能被篡改）".to_string(),
            ok: false,
            error_kind: None,
        };
        let ok = PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Valid,
            summary: "已解密 · 签名有效".to_string(),
            ok: true,
            error_kind: None,
        };

        assert!(!should_retry_cached_pgp_body(None, true, false));
        assert!(should_retry_cached_pgp_body(None, true, true));

        for status in [
            &missing_gpg,
            &missing_secret_key,
            &passphrase_required,
            &missing_pubkey,
            &untrusted,
            &invalid,
            &ok,
        ] {
            assert!(!should_retry_cached_pgp_body(Some(status), true, false));
            assert!(!should_retry_cached_pgp_body(Some(status), false, false));
            assert!(should_retry_cached_pgp_body(Some(status), true, true));
            assert!(should_retry_cached_pgp_body(Some(status), false, true));
        }
    }

    #[test]
    fn cached_exchange_pgp_retry_only_triggers_for_empty_body_with_two_pgp_attachments() {
        use super::should_retry_cached_exchange_pgp_body;
        use crate::AttachmentMeta;

        let pgp_att = AttachmentMeta {
            id: 1,
            filename: "Version".to_string(),
            mime_type: "application/pgp-encrypted".to_string(),
            size_bytes: 11,
            downloaded: true,
        };
        let cipher_att = AttachmentMeta {
            id: 2,
            filename: "encrypted.asc".to_string(),
            mime_type: "application/octet-stream".to_string(),
            size_bytes: 512,
            downloaded: true,
        };

        let both = vec![pgp_att, cipher_att.clone()];
        assert!(should_retry_cached_exchange_pgp_body("", &both, None, true));
        assert!(!should_retry_cached_exchange_pgp_body(
            "", &both, None, false
        ));
        assert!(should_retry_cached_exchange_pgp_body(
            "(此邮件无可读正文)",
            &both,
            None,
            true
        ));
        assert!(!should_retry_cached_exchange_pgp_body(
            "普通邮件正文",
            &both,
            None,
            true
        ));
        assert!(!should_retry_cached_exchange_pgp_body(
            "",
            &[cipher_att],
            None,
            true
        ));
    }
}

const EXPORT_REMOTE_FETCH_DELAY: Duration = Duration::from_millis(30);
const MAX_RECORDED_EXPORT_ERRORS: usize = 20;

fn local_archive_lock_for(data_dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let root = crate::local::local_archive_root_in(data_dir);
    let map = LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(root)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn local_archive_folder_display_name(path: &str) -> String {
    if path.eq_ignore_ascii_case("INBOX") {
        "收件箱".to_string()
    } else {
        path.rsplit('/').next().unwrap_or(path).to_string()
    }
}

fn collect_local_archive_folders(
    maildir: &crate::local::Maildir,
) -> Result<Vec<crate::LocalArchiveFolder>, String> {
    let paths = maildir
        .list_folders()
        .map_err(|e| format!("读取本机归档文件夹列表失败: {e}"))?;
    let mut folders = Vec::with_capacity(paths.len());
    for path in paths {
        let stats = maildir
            .folder_stats(&path)
            .map_err(|e| format!("统计本机归档文件夹「{path}」失败: {e}"))?;
        folders.push(crate::LocalArchiveFolder {
            name: local_archive_folder_display_name(&path),
            path,
            unread_count: stats.unread_count,
            total_count: stats.total_count,
        });
    }
    Ok(folders)
}

pub(super) async fn handle_list_local_archive_folders(ctx: &WorkerContext) {
    let data_dir = ctx.data_dir.clone();
    let res = tokio::task::spawn_blocking(move || {
        let root = crate::local::local_archive_root_in(&data_dir);
        let maildir = crate::local::Maildir::open(&root)
            .map_err(|e| format!("打开本机归档目录失败 ({}): {e}", root.display()))?;
        collect_local_archive_folders(&maildir)
    })
    .await
    .unwrap_or_else(|e| Err(format!("读取本机归档文件夹任务异常: {e}")));

    match res {
        Ok(folders) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::LocalArchiveFoldersLoaded { folders });
        }
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message,
            });
        }
    }
}

pub(super) async fn handle_list_local_archive_messages(
    ctx: &WorkerContext,
    folder_path: String,
    offset: usize,
    limit: usize,
) {
    let data_dir = ctx.data_dir.clone();
    let res = tokio::task::spawn_blocking(move || {
        let root = crate::local::local_archive_root_in(&data_dir);
        let maildir = crate::local::Maildir::open(&root)
            .map_err(|e| format!("打开本机归档目录失败 ({}): {e}", root.display()))?;
        let mut entries = maildir
            .list_entries(&folder_path)
            .map_err(|e| format!("列出本机归档文件夹「{folder_path}」邮件失败: {e}"))?;

        // Sort newest-first using file modification time (fallback filename descending)
        // before slicing so only the requested page needs full RFC 822 parsing.
        let mut keyed: Vec<(u128, crate::local::MaildirEntry, u64)> = entries
            .drain(..)
            .map(|entry| {
                let meta = std::fs::metadata(&entry.path).ok();
                let mtime_nanos = meta
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                (mtime_nanos, entry, size_bytes)
            })
            .collect();
        keyed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.filename.cmp(&a.1.filename)));

        let total = keyed.len();
        let effective_limit = if limit == 0 { total } else { limit };
        let mut items = Vec::new();
        for (_, entry, size_bytes) in keyed.into_iter().skip(offset).take(effective_limit) {
            let raw = maildir
                .read_entry(&folder_path, &entry.filename)
                .map_err(|e| format!("读取本机归档邮件 {} 失败: {e}", entry.filename))?;
            items.push(crate::local::parse_local_message_summary(
                &folder_path,
                &entry,
                &raw,
                size_bytes,
            ));
        }

        Ok::<_, String>(crate::LocalArchivePage {
            folder_path,
            offset,
            total,
            items,
        })
    })
    .await
    .unwrap_or_else(|e| Err(format!("读取本机归档邮件列表任务异常: {e}")));

    match res {
        Ok(page) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::LocalArchiveMessagesLoaded { page });
        }
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message,
            });
        }
    }
}

pub(super) async fn handle_load_local_archive_message(
    ctx: &WorkerContext,
    folder_path: String,
    filename: String,
) {
    let data_dir = ctx.data_dir.clone();
    let res = tokio::task::spawn_blocking(move || {
        let root = crate::local::local_archive_root_in(&data_dir);
        let maildir = crate::local::Maildir::open(&root)
            .map_err(|e| format!("打开本机归档目录失败 ({}): {e}", root.display()))?;
        let entry = maildir
            .find_entry(&folder_path, &filename)
            .map_err(|e| format!("定位本机归档邮件失败: {e}"))?
            .ok_or_else(|| format!("本机归档邮件不存在：{folder_path}/{filename}"))?;
        let raw = maildir
            .read_entry(&folder_path, &filename)
            .map_err(|e| format!("读取本机归档邮件失败: {e}"))?;
        crate::local::parse_local_message_detail(&folder_path, &entry, &raw)
    })
    .await
    .unwrap_or_else(|e| Err(format!("读取本机归档邮件详情任务异常: {e}")));

    match res {
        Ok(detail) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::LocalArchiveMessageLoaded { detail });
        }
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message,
            });
        }
    }
}

pub(super) async fn handle_create_local_archive_folder(ctx: &WorkerContext, folder_path: String) {
    let trimmed = folder_path.trim().to_string();
    if trimmed.is_empty() {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: None,
            message: "本机归档文件夹名称不能为空".to_string(),
        });
        return;
    }
    let archive_lock = local_archive_lock_for(&ctx.data_dir);
    let _guard = archive_lock.lock().await;
    let data_dir = ctx.data_dir.clone();
    let folder_cl = trimmed.clone();
    let res = tokio::task::spawn_blocking(move || {
        let root = crate::local::local_archive_root_in(&data_dir);
        let maildir = crate::local::Maildir::open(&root)
            .map_err(|e| format!("打开本机归档目录失败 ({}): {e}", root.display()))?;
        maildir
            .ensure_folder(&folder_cl)
            .map_err(|e| format!("创建本机归档文件夹「{folder_cl}」失败: {e}"))?;
        collect_local_archive_folders(&maildir)
    })
    .await
    .unwrap_or_else(|e| Err(format!("创建本机归档文件夹任务异常: {e}")));

    match res {
        Ok(folders) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::LocalArchiveFoldersLoaded { folders });
            let _ = ctx.evt_tx.send(WorkerEvent::Status {
                account_id: None,
                text: format!("已创建本机归档文件夹「{trimmed}」"),
            });
        }
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message,
            });
        }
    }
}

pub(super) async fn handle_delete_local_archive_message(
    ctx: &WorkerContext,
    folder_path: String,
    filename: String,
) {
    let archive_lock = local_archive_lock_for(&ctx.data_dir);
    let _guard = archive_lock.lock().await;
    let data_dir = ctx.data_dir.clone();
    let fp_cl = folder_path.clone();
    let fn_cl = filename.clone();
    let res = tokio::task::spawn_blocking(move || {
        let root = crate::local::local_archive_root_in(&data_dir);
        let maildir = crate::local::Maildir::open(&root)
            .map_err(|e| format!("打开本机归档目录失败 ({}): {e}", root.display()))?;
        let removed = maildir
            .delete_entry(&fp_cl, &fn_cl)
            .map_err(|e| format!("删除本机归档邮件失败: {e}"))?;
        if !removed {
            return Err(format!("本机归档邮件不存在：{fp_cl}/{fn_cl}"));
        }
        collect_local_archive_folders(&maildir)
    })
    .await
    .unwrap_or_else(|e| Err(format!("删除本机归档邮件任务异常: {e}")));

    match res {
        Ok(folders) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::LocalArchiveFoldersLoaded { folders });
            let _ = ctx.evt_tx.send(WorkerEvent::LocalArchiveMessageDeleted {
                folder_path,
                filename,
            });
        }
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message,
            });
        }
    }
}

pub(super) async fn handle_move_local_archive_message(
    ctx: &WorkerContext,
    src_folder: String,
    filename: String,
    dest_folder: String,
) {
    if dest_folder.trim().is_empty() {
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: None,
            message: "目标本机归档文件夹不能为空".to_string(),
        });
        return;
    }
    let archive_lock = local_archive_lock_for(&ctx.data_dir);
    let _guard = archive_lock.lock().await;
    let data_dir = ctx.data_dir.clone();
    let src_cl = src_folder.clone();
    let fn_cl = filename.clone();
    let dst_cl = dest_folder.clone();
    let res = tokio::task::spawn_blocking(move || {
        let root = crate::local::local_archive_root_in(&data_dir);
        let maildir = crate::local::Maildir::open(&root)
            .map_err(|e| format!("打开本机归档目录失败 ({}): {e}", root.display()))?;
        maildir
            .move_entry(&src_cl, &fn_cl, &dst_cl)
            .map_err(|e| format!("移动本机归档邮件失败: {e}"))?;
        collect_local_archive_folders(&maildir)
    })
    .await
    .unwrap_or_else(|e| Err(format!("移动本机归档邮件任务异常: {e}")));

    match res {
        Ok(folders) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::LocalArchiveFoldersLoaded { folders });
            let _ = ctx.evt_tx.send(WorkerEvent::LocalArchiveMessageMoved {
                src_folder,
                filename,
                dest_folder,
            });
        }
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message,
            });
        }
    }
}

pub(super) async fn handle_import_mbox_to_local_archive(
    ctx: &WorkerContext,
    mbox_path: PathBuf,
    target_folder: String,
) {
    let target = if target_folder.trim().is_empty() {
        "INBOX".to_string()
    } else {
        target_folder.trim().to_string()
    };
    let _ = ctx.evt_tx.send(WorkerEvent::Status {
        account_id: None,
        text: format!("正在导入 Mbox 到本机归档「{target}」..."),
    });
    let archive_lock = local_archive_lock_for(&ctx.data_dir);
    let _guard = archive_lock.lock().await;
    let data_dir = ctx.data_dir.clone();
    let target_cl = target.clone();
    let res = tokio::task::spawn_blocking(move || {
        let root = crate::local::local_archive_root_in(&data_dir);
        let maildir = crate::local::Maildir::open(&root)
            .map_err(|e| format!("打开本机归档目录失败 ({}): {e}", root.display()))?;
        let report = crate::local::import_mbox_to_maildir(
            &maildir,
            &target_cl,
            &mbox_path,
            crate::local::MboxLimits::default(),
        )?;
        let folders = collect_local_archive_folders(&maildir)?;
        Ok::<_, String>((report, folders))
    })
    .await
    .unwrap_or_else(|e| Err(format!("导入 Mbox 任务异常: {e}")));

    match res {
        Ok((report, folders)) => {
            let _ = ctx
                .evt_tx
                .send(WorkerEvent::LocalArchiveFoldersLoaded { folders });
            let _ = ctx.evt_tx.send(WorkerEvent::MboxImported {
                target_folder: target,
                imported: report.imported,
                skipped: report.skipped,
            });
        }
        Err(e) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message: format!("导入 Mbox 失败：{e}"),
            });
        }
    }
}

#[derive(Clone, Debug)]
struct ExportCacheTarget {
    message_id: u32,
    account_id: u32,
    folder_path: String,
    uid: u32,
    seen: bool,
}

enum ExportWriterSink {
    Mbox {
        tmp_path: PathBuf,
        dest_path: PathBuf,
        writer: std::io::BufWriter<std::fs::File>,
    },
    Maildir {
        maildir: crate::local::Maildir,
        folder: String,
    },
}

impl ExportWriterSink {
    fn open(
        format: crate::ArchiveExportFormat,
        dest_path: &Path,
        maildir_folder: &str,
    ) -> Result<Self, String> {
        match format {
            crate::ArchiveExportFormat::Mbox => {
                if dest_path.is_dir() {
                    return Err(format!(
                        "目标路径是目录而非 .mbox 文件 ({})",
                        dest_path.display()
                    ));
                }
                let parent = dest_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("创建导出目录失败 ({}): {e}", parent.display()))?;
                let (tmp_path, file) =
                    crate::local::create_sibling_temp_file(parent, "archive-export")?;
                Ok(Self::Mbox {
                    tmp_path,
                    dest_path: dest_path.to_path_buf(),
                    writer: std::io::BufWriter::new(file),
                })
            }
            crate::ArchiveExportFormat::Maildir => {
                if dest_path.is_file() {
                    return Err(format!(
                        "目标路径是文件而非 Maildir 目录 ({})",
                        dest_path.display()
                    ));
                }
                let maildir = crate::local::Maildir::open(dest_path)
                    .map_err(|e| format!("初始化导出 Maildir 目录失败: {e}"))?;
                let folder = if maildir_folder.trim().is_empty() {
                    "INBOX".to_string()
                } else {
                    maildir_folder.trim().to_string()
                };
                maildir
                    .ensure_folder(&folder)
                    .map_err(|e| format!("创建导出 Maildir 文件夹「{folder}」失败: {e}"))?;
                Ok(Self::Maildir { maildir, folder })
            }
        }
    }

    fn write_message(&mut self, raw: &[u8], seen: bool) -> Result<(), String> {
        match self {
            Self::Mbox { writer, .. } => crate::local::export_mbox_message_to_writer(writer, raw)
                .map_err(|e| format!("写入 .mbox 导出文件失败: {e}")),
            Self::Maildir { maildir, folder } => maildir
                .deliver(folder, raw, seen)
                .map(|_| ())
                .map_err(|e| format!("写入 Maildir 导出文件失败: {e}")),
        }
    }

    fn commit(self) -> Result<(), String> {
        match self {
            Self::Mbox {
                tmp_path,
                dest_path,
                mut writer,
            } => {
                use std::io::Write;
                if let Err(e) = writer.flush() {
                    drop(writer);
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(format!("刷新导出缓冲失败: {e}"));
                }
                let file = match writer.into_inner() {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        return Err(format!("完成导出缓冲失败: {e}"));
                    }
                };
                if let Err(e) = file.sync_all() {
                    drop(file);
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(format!("同步导出文件到磁盘失败: {e}"));
                }
                drop(file);
                crate::local::atomic_replace_file(&tmp_path, &dest_path)
                    .map_err(|e| format!("写入导出文件失败 ({}): {e}", dest_path.display()))
            }
            Self::Maildir { .. } => Ok(()),
        }
    }

    fn abort(self) {
        if let Self::Mbox {
            tmp_path, writer, ..
        } = self
        {
            drop(writer);
            let _ = std::fs::remove_file(&tmp_path);
        }
    }
}

struct ExportBatchOptions<'a> {
    format: crate::ArchiveExportFormat,
    dest_path: &'a Path,
    maildir_folder: &'a str,
    limits: crate::local::MboxLimits,
    throttle_delay: Duration,
}

async fn export_cached_messages_with_fetcher<F, Fut>(
    targets: Vec<ExportCacheTarget>,
    opts: ExportBatchOptions<'_>,
    mut initial_errors: Vec<String>,
    mut fetch_raw: F,
) -> Result<(usize, usize, Vec<String>), String>
where
    F: FnMut(ExportCacheTarget) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, String>>,
{
    let ExportBatchOptions {
        format,
        dest_path,
        maildir_folder,
        limits,
        throttle_delay,
    } = opts;
    if targets.len() > limits.max_messages {
        return Err(format!(
            "待导出邮件数（{} 封）超过单次导出上限（{} 封）",
            targets.len(),
            limits.max_messages
        ));
    }

    let mut sink = ExportWriterSink::open(format, dest_path, maildir_folder)?;
    let mut exported = 0usize;
    let mut failed = initial_errors.len();
    let mut errors: Vec<String> = initial_errors
        .drain(..)
        .take(MAX_RECORDED_EXPORT_ERRORS)
        .collect();
    let mut total_bytes = 0u64;

    for (idx, target) in targets.into_iter().enumerate() {
        if idx > 0 && !throttle_delay.is_zero() {
            tokio::time::sleep(throttle_delay).await;
        }
        let msg_id = target.message_id;
        let seen = target.seen;
        let raw = match fetch_raw(target).await {
            Ok(bytes) => bytes,
            Err(e) => {
                failed += 1;
                if errors.len() < MAX_RECORDED_EXPORT_ERRORS {
                    errors.push(format!("邮件 #{msg_id}: {e}"));
                }
                continue;
            }
        };
        if raw.len() > limits.max_message_bytes {
            failed += 1;
            if errors.len() < MAX_RECORDED_EXPORT_ERRORS {
                errors.push(format!(
                    "邮件 #{msg_id} 体积（{} 字节）超过单封导出上限（{} 字节）",
                    raw.len(),
                    limits.max_message_bytes
                ));
            }
            continue;
        }
        let next_total = total_bytes.saturating_add(raw.len() as u64);
        if next_total > limits.max_total_bytes {
            sink.abort();
            return Err(format!(
                "导出总大小超过上限（{} 字节），已中止导出",
                limits.max_total_bytes
            ));
        }
        if let Err(e) = sink.write_message(&raw, seen) {
            sink.abort();
            return Err(e);
        }
        total_bytes = next_total;
        exported += 1;
    }

    if exported == 0 {
        sink.abort();
        let detail = errors
            .first()
            .cloned()
            .unwrap_or_else(|| "未能成功获取任何可导出的邮件原文".to_string());
        return Err(format!("导出失败：{detail}"));
    }

    sink.commit()?;
    Ok((exported, failed, errors))
}

fn export_local_archive_folder_blocking(
    data_dir: &Path,
    folder_path: &str,
    format: crate::ArchiveExportFormat,
    dest_path: &Path,
    limits: crate::local::MboxLimits,
) -> Result<usize, String> {
    let root = crate::local::local_archive_root_in(data_dir);
    let src_md = crate::local::Maildir::open(&root)
        .map_err(|e| format!("打开本机归档目录失败 ({}): {e}", root.display()))?;
    match format {
        crate::ArchiveExportFormat::Mbox => src_md.export_folder_to_mbox(folder_path, dest_path),
        crate::ArchiveExportFormat::Maildir => {
            let entries = src_md
                .list_entries(folder_path)
                .map_err(|e| format!("列出归档文件夹「{folder_path}」邮件失败: {e}"))?;
            if entries.is_empty() {
                return Err(format!("归档文件夹「{folder_path}」中没有可导出的邮件"));
            }
            if entries.len() > limits.max_messages {
                return Err(format!(
                    "待导出邮件数（{} 封）超过单次导出上限（{} 封）",
                    entries.len(),
                    limits.max_messages
                ));
            }
            if dest_path.is_file() {
                return Err(format!(
                    "目标路径是文件而非 Maildir 目录 ({})",
                    dest_path.display()
                ));
            }
            let dst_md = crate::local::Maildir::open(dest_path)
                .map_err(|e| format!("初始化导出 Maildir 目录失败: {e}"))?;
            dst_md
                .ensure_folder(folder_path)
                .map_err(|e| format!("创建目标 Maildir 文件夹「{folder_path}」失败: {e}"))?;
            let mut total_bytes = 0u64;
            let mut exported = 0usize;
            for entry in entries {
                let raw = src_md
                    .read_entry(folder_path, &entry.filename)
                    .map_err(|e| format!("读取归档邮件 {} 失败: {e}", entry.filename))?;
                if raw.len() > limits.max_message_bytes {
                    return Err(format!(
                        "邮件 {} 体积（{} 字节）超过单封导出上限（{} 字节）",
                        entry.filename,
                        raw.len(),
                        limits.max_message_bytes
                    ));
                }
                total_bytes = total_bytes.saturating_add(raw.len() as u64);
                if total_bytes > limits.max_total_bytes {
                    return Err(format!(
                        "导出总大小超过上限（{} 字节），已中止导出",
                        limits.max_total_bytes
                    ));
                }
                dst_md
                    .deliver(folder_path, &raw, !entry.unread)
                    .map_err(|e| format!("写入 Maildir 导出条目失败: {e}"))?;
                exported += 1;
            }
            Ok(exported)
        }
    }
}

pub(super) async fn handle_export_archive(
    ctx: &WorkerContext,
    source: crate::ArchiveExportSource,
    format: crate::ArchiveExportFormat,
    dest_path: PathBuf,
) {
    let _ = ctx.evt_tx.send(WorkerEvent::Status {
        account_id: None,
        text: "正在准备导出邮件归档...".to_string(),
    });

    if let crate::ArchiveExportSource::LocalArchiveFolder { folder_path } = source {
        let data_dir = ctx.data_dir.clone();
        let dest_cl = dest_path.clone();
        let res = tokio::task::spawn_blocking(move || {
            export_local_archive_folder_blocking(
                &data_dir,
                &folder_path,
                format,
                &dest_cl,
                crate::local::MboxLimits::default(),
            )
        })
        .await
        .unwrap_or_else(|e| Err(format!("导出本机归档任务异常: {e}")));
        match res {
            Ok(exported) => {
                let _ = ctx.evt_tx.send(WorkerEvent::ArchiveExported {
                    format,
                    dest_path,
                    exported,
                    failed: 0,
                    errors: Vec::new(),
                });
            }
            Err(message) => {
                let _ = ctx.evt_tx.send(WorkerEvent::Error {
                    account_id: None,
                    message,
                });
            }
        }
        return;
    }

    let (targets, target_folder_name, initial_errors) = match source {
        crate::ArchiveExportSource::AccountFolder {
            account_id,
            folder_id,
        } => {
            let res = ctx
                .main_cache
                .run(move |cache| {
                    let folders = cache.list_folders(account_id)?;
                    let Some(folder) = folders.into_iter().find(|f| f.id == folder_id) else {
                        return Err(format!("未找到账号 #{account_id} 下的文件夹 #{folder_id}"));
                    };
                    let rows = cache.folder_filter_candidates(folder_id)?;
                    let targets: Vec<ExportCacheTarget> = rows
                        .into_iter()
                        .map(|r| ExportCacheTarget {
                            message_id: r.message_id,
                            account_id,
                            folder_path: r.folder_path,
                            uid: r.uid,
                            seen: !r.unread,
                        })
                        .collect();
                    Ok((targets, folder.path, Vec::<String>::new()))
                })
                .await;
            match res {
                Ok(tuple) => tuple,
                Err(message) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::Error {
                        account_id: Some(account_id),
                        message,
                    });
                    return;
                }
            }
        }
        crate::ArchiveExportSource::Messages { message_ids } => {
            let mut deduped = Vec::new();
            let mut seen_ids = HashSet::new();
            for id in message_ids {
                if seen_ids.insert(id) {
                    deduped.push(id);
                }
            }
            if deduped.is_empty() {
                let _ = ctx.evt_tx.send(WorkerEvent::Error {
                    account_id: None,
                    message: "请先选择要导出的邮件".to_string(),
                });
                return;
            }
            let res = ctx
                .main_cache
                .run(move |cache| {
                    let mut targets = Vec::new();
                    let mut missing = Vec::new();
                    for msg_id in deduped {
                        match cache.get_message_detail(msg_id)? {
                            Some((detail, uid, _)) => {
                                targets.push(ExportCacheTarget {
                                    message_id: msg_id,
                                    account_id: detail.account_id,
                                    folder_path: detail.folder_path,
                                    uid,
                                    seen: true,
                                });
                            }
                            None => missing.push(format!("邮件 #{msg_id}: 本地缓存中不存在")),
                        }
                    }
                    Ok((targets, "INBOX".to_string(), missing))
                })
                .await;
            match res {
                Ok(tuple) => tuple,
                Err(message) => {
                    let _ = ctx.evt_tx.send(WorkerEvent::Error {
                        account_id: None,
                        message,
                    });
                    return;
                }
            }
        }
        crate::ArchiveExportSource::LocalArchiveFolder { .. } => unreachable!(),
    };

    if targets.is_empty() {
        let message = initial_errors
            .into_iter()
            .next()
            .unwrap_or_else(|| "所选文件夹或邮件列表中没有可导出的已缓存邮件".to_string());
        let _ = ctx.evt_tx.send(WorkerEvent::Error {
            account_id: None,
            message,
        });
        return;
    }

    let accounts = match load_accounts_async(&ctx.data_dir).await {
        Ok(list) => list,
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message,
            });
            return;
        }
    };
    let account_map: HashMap<u32, AccountConfig> =
        accounts.into_iter().map(|a| (a.id, a)).collect();

    let data_dir = ctx.data_dir.clone();
    let main_cache = ctx.main_cache.clone();
    let tokens = ctx.tokens.clone();
    let res = export_cached_messages_with_fetcher(
        targets,
        ExportBatchOptions {
            format,
            dest_path: &dest_path,
            maildir_folder: &target_folder_name,
            limits: crate::local::MboxLimits::default(),
            throttle_delay: EXPORT_REMOTE_FETCH_DELAY,
        },
        initial_errors,
        move |target| {
            let account_opt = account_map.get(&target.account_id).cloned();
            let data_dir = data_dir.clone();
            let main_cache = main_cache.clone();
            let tokens = tokens.clone();
            async move {
                let Some(account) = account_opt else {
                    return Err(format!("账号 #{} 未找到配置", target.account_id));
                };
                fetch_raw_message_bytes(
                    &data_dir,
                    &main_cache,
                    &tokens,
                    &account,
                    target.message_id,
                    target.uid,
                    &target.folder_path,
                )
                .await
            }
        },
    )
    .await;

    match res {
        Ok((exported, failed, errors)) => {
            let _ = ctx.evt_tx.send(WorkerEvent::ArchiveExported {
                format,
                dest_path,
                exported,
                failed,
                errors,
            });
        }
        Err(message) => {
            let _ = ctx.evt_tx.send(WorkerEvent::Error {
                account_id: None,
                message,
            });
        }
    }
}

#[cfg(test)]
mod local_archive_tests {
    use super::*;
    use crate::cache::{CacheStore, CachedHeaderInput, RemoteFolder};
    use crate::{ArchiveExportFormat, ArchiveExportSource};

    fn test_worker_ctx(
        data_dir: &Path,
    ) -> (WorkerContext, tokio::sync::mpsc::Receiver<WorkerEvent>) {
        std::fs::create_dir_all(data_dir).unwrap();
        let cache = CacheStore::open_for_data_dir(data_dir).unwrap();
        let main_cache = CacheHandle::new(data_dir.to_path_buf(), Some(cache));
        let tokens = SharedTokenCache::for_data_dir(data_dir.to_path_buf());
        let tasks = TaskRegistry::default();
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let (raw_evt_tx, evt_rx) = tokio::sync::mpsc::channel(64);
        let evt_tx = EventSender::new(raw_evt_tx, None);
        let (internal_tx, _internal_rx) = tokio::sync::mpsc::channel(16);
        let (local_write_tx, _local_write_rx) = tokio::sync::mpsc::unbounded_channel();
        let background = BackgroundTasks::new(
            data_dir.to_path_buf(),
            tokens.clone(),
            tasks.clone(),
            shutdown_rx.clone(),
            evt_tx.clone(),
        );
        let imap_sessions =
            ShortLivedImapPool::new(Duration::from_secs(5), tasks.clone(), shutdown_rx);
        let ctx = WorkerContext {
            data_dir: data_dir.to_path_buf(),
            main_cache,
            tokens,
            imap_sessions,
            in_flight_bodies: Arc::new(std::sync::Mutex::new(HashSet::new())),
            retried_cid_bodies: Arc::new(std::sync::Mutex::new(HashSet::new())),
            outbox_pgp_overrides: Arc::new(std::sync::Mutex::new(HashMap::new())),
            outbox_pgp_passphrases: Arc::new(std::sync::Mutex::new(HashMap::new())),
            account_slots: SlotLocks::default(),
            outbox_slots: SlotLocks::default(),
            tasks,
            background,
            internal_tx,
            local_write_tx,
            evt_tx,
        };
        (ctx, evt_rx)
    }

    fn drain_events(rx: &mut tokio::sync::mpsc::Receiver<WorkerEvent>) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    #[tokio::test]
    async fn worker_local_archive_import_list_read_move_delete_and_export_roundtrip() {
        let temp_root =
            std::env::temp_dir().join(format!("hylki-worker-local-archive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_root);
        let (ctx, mut evt_rx) = test_worker_ctx(&temp_root);

        let raw1 = b"From: Alice <alice@example.com>\r\nTo: Bob <bob@example.com>\r\nSubject: Worker Roundtrip 1\r\nMessage-ID: <w1@example.com>\r\n\r\nHello local archive!\r\n";
        let raw2 = b"From: Carol <carol@example.com>\r\nSubject: Worker Roundtrip 2\r\n\r\nFrom body line\r\n";
        let mbox_src = temp_root.join("input.mbox");
        std::fs::write(&mbox_src, crate::local::export_mbox(&[raw1, raw2])).unwrap();

        handle_import_mbox_to_local_archive(&ctx, mbox_src, "Imported/2026".to_string()).await;
        let events = drain_events(&mut evt_rx);
        assert!(events.iter().any(|e| matches!(
            e,
            WorkerEvent::MboxImported {
                target_folder,
                imported: 2,
                skipped: 0
            } if target_folder == "Imported/2026"
        )));

        handle_list_local_archive_folders(&ctx).await;
        let events = drain_events(&mut evt_rx);
        let folders = events
            .iter()
            .find_map(|e| match e {
                WorkerEvent::LocalArchiveFoldersLoaded { folders } => Some(folders.clone()),
                _ => None,
            })
            .unwrap();
        let imported_folder = folders
            .iter()
            .find(|f| f.path == "Imported/2026")
            .expect("Imported/2026 folder present");
        assert_eq!(imported_folder.total_count, 2);

        handle_list_local_archive_messages(&ctx, "Imported/2026".to_string(), 0, 50).await;
        let events = drain_events(&mut evt_rx);
        let page = events
            .iter()
            .find_map(|e| match e {
                WorkerEvent::LocalArchiveMessagesLoaded { page } => Some(page.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(page.total, 2);
        let target_entry = page
            .items
            .iter()
            .find(|m| m.subject == "Worker Roundtrip 1")
            .unwrap()
            .clone();

        handle_load_local_archive_message(
            &ctx,
            "Imported/2026".to_string(),
            target_entry.filename.clone(),
        )
        .await;
        let events = drain_events(&mut evt_rx);
        let detail = events
            .iter()
            .find_map(|e| match e {
                WorkerEvent::LocalArchiveMessageLoaded { detail } => Some(detail.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(detail.rfc_message_id, "w1@example.com");
        assert!(detail.body_text.contains("Hello local archive!"));

        // Export local archive folder -> .mbox, then re-import into AnotherFolder.
        let mbox_out = temp_root.join("exported.mbox");
        handle_export_archive(
            &ctx,
            ArchiveExportSource::LocalArchiveFolder {
                folder_path: "Imported/2026".to_string(),
            },
            ArchiveExportFormat::Mbox,
            mbox_out.clone(),
        )
        .await;
        let events = drain_events(&mut evt_rx);
        assert!(events.iter().any(|e| matches!(
            e,
            WorkerEvent::ArchiveExported {
                format: ArchiveExportFormat::Mbox,
                exported: 2,
                failed: 0,
                ..
            }
        )));

        handle_import_mbox_to_local_archive(&ctx, mbox_out, "Reimported".to_string()).await;
        let events = drain_events(&mut evt_rx);
        assert!(events.iter().any(|e| matches!(
            e,
            WorkerEvent::MboxImported {
                target_folder,
                imported: 2,
                skipped: 0
            } if target_folder == "Reimported"
        )));

        // Move one entry and delete it from destination.
        handle_move_local_archive_message(
            &ctx,
            "Imported/2026".to_string(),
            target_entry.filename.clone(),
            "MovedBox".to_string(),
        )
        .await;
        let events = drain_events(&mut evt_rx);
        assert!(events.iter().any(|e| matches!(
            e,
            WorkerEvent::LocalArchiveMessageMoved { dest_folder, .. } if dest_folder == "MovedBox"
        )));

        handle_delete_local_archive_message(&ctx, "MovedBox".to_string(), target_entry.filename)
            .await;
        let events = drain_events(&mut evt_rx);
        assert!(events
            .iter()
            .any(|e| matches!(e, WorkerEvent::LocalArchiveMessageDeleted { .. })));

        ctx.main_cache.checkpoint_and_close(true, true).await;
        let _ = std::fs::remove_dir_all(&temp_root);
    }

    #[tokio::test]
    async fn cached_export_with_fetcher_handles_mbox_maildir_partial_failures_and_limits() {
        let temp_root =
            std::env::temp_dir().join(format!("hylki-worker-cache-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_root);
        std::fs::create_dir_all(&temp_root).unwrap();

        let mut cache = CacheStore::open_in_memory().unwrap();
        let folders = cache
            .sync_folders(
                1,
                &[RemoteFolder {
                    name: "收件箱".to_string(),
                    path: "INBOX".to_string(),
                    unread_count: 1,
                    total_count: 2,
                }],
            )
            .unwrap();
        let inbox_id = folders[0].id;
        cache
            .commit_folder_headers(
                1,
                inbox_id,
                1,
                &[
                    CachedHeaderInput {
                        uid: 101,
                        message_id: "<c1@example.com>".into(),
                        in_reply_to: String::new(),
                        references_header: String::new(),
                        sender: "a@example.com".into(),
                        recipients: "u@example.com".into(),
                        cc: String::new(),
                        subject: "Cached One".into(),
                        preview: "one".into(),
                        date_ts: 1_700_000_001,
                        date_display: "11-14 00:00".into(),
                        unread: false,
                        flagged: false,
                        has_attachment: false,
                    },
                    CachedHeaderInput {
                        uid: 102,
                        message_id: "<c2@example.com>".into(),
                        in_reply_to: String::new(),
                        references_header: String::new(),
                        sender: "b@example.com".into(),
                        recipients: "u@example.com".into(),
                        cc: String::new(),
                        subject: "Cached Two".into(),
                        preview: "two".into(),
                        date_ts: 1_700_000_002,
                        date_display: "11-14 00:01".into(),
                        unread: true,
                        flagged: false,
                        has_attachment: false,
                    },
                ],
                None,
            )
            .unwrap();

        let rows = cache.folder_filter_candidates(inbox_id).unwrap();
        let targets: Vec<ExportCacheTarget> = rows
            .into_iter()
            .map(|r| ExportCacheTarget {
                message_id: r.message_id,
                account_id: 1,
                folder_path: r.folder_path,
                uid: r.uid,
                seen: !r.unread,
            })
            .collect();
        assert_eq!(targets.len(), 2);

        // 1) Partial failure is explicitly reported (never swallowed) while valid item exports to .mbox.
        let mbox_out = temp_root.join("partial.mbox");
        let (exported, failed, errors) = export_cached_messages_with_fetcher(
            targets.clone(),
            ExportBatchOptions {
                format: ArchiveExportFormat::Mbox,
                dest_path: &mbox_out,
                maildir_folder: "INBOX",
                limits: crate::local::MboxLimits::default(),
                throttle_delay: Duration::ZERO,
            },
            Vec::new(),
            |t| async move {
                if t.uid == 101 {
                    Ok(b"From: a@example.com\r\nSubject: Cached One\r\n\r\nPayload 1\r\n".to_vec())
                } else {
                    Err("模拟网络中断".to_string())
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(exported, 1);
        assert_eq!(failed, 1);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("模拟网络中断"));

        // Re-import the exported .mbox to verify roundtrip.
        let verify_md = crate::local::Maildir::open(temp_root.join("verify_md")).unwrap();
        let imp = crate::local::import_mbox_to_maildir(
            &verify_md,
            "INBOX",
            &mbox_out,
            crate::local::MboxLimits::default(),
        )
        .unwrap();
        assert_eq!(imp.imported, 1);

        // 2) Full Maildir export preserves both messages.
        let maildir_out = temp_root.join("exported_maildir");
        let (exported, failed, errors) = export_cached_messages_with_fetcher(
            targets.clone(),
            ExportBatchOptions {
                format: ArchiveExportFormat::Maildir,
                dest_path: &maildir_out,
                maildir_folder: "INBOX",
                limits: crate::local::MboxLimits::default(),
                throttle_delay: Duration::ZERO,
            },
            Vec::new(),
            |t| async move {
                Ok(format!("Subject: UID {}\r\n\r\nBody {}\r\n", t.uid, t.uid).into_bytes())
            },
        )
        .await
        .unwrap();
        assert_eq!(exported, 2);
        assert_eq!(failed, 0);
        assert!(errors.is_empty());
        let exported_md = crate::local::Maildir::open(&maildir_out).unwrap();
        let stats = exported_md.folder_stats("INBOX").unwrap();
        assert_eq!(stats.total_count, 2);
        assert_eq!(stats.unread_count, 1);

        // 3) Total size limit aborts cleanly without creating target .mbox file.
        let blocked_out = temp_root.join("blocked.mbox");
        let err = export_cached_messages_with_fetcher(
            targets,
            ExportBatchOptions {
                format: ArchiveExportFormat::Mbox,
                dest_path: &blocked_out,
                maildir_folder: "INBOX",
                limits: crate::local::MboxLimits {
                    max_total_bytes: 10,
                    max_message_bytes: 1024,
                    max_messages: 10,
                },
                throttle_delay: Duration::ZERO,
            },
            Vec::new(),
            |t| async move {
                Ok(format!("Subject: UID {}\r\n\r\n0123456789abcdef\r\n", t.uid).into_bytes())
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("超过上限"), "{err}");
        assert!(!blocked_out.exists());

        let _ = std::fs::remove_dir_all(&temp_root);
    }
}
