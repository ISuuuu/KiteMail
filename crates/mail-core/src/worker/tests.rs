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
use super::actions::*;
use super::filters::*;
use super::send::*;
use super::sync::*;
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
    let root = std::env::temp_dir().join(format!("kitemail-junction-test-{}", std::process::id()));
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
    let dir = std::env::temp_dir().join(format!("hylki-undo-prio-{}-{unique}", std::process::id()));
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
fn worker_delete_and_undo_handle_failed_and_uncertain_outbox_items() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "hylki-outbox-failed-{}-{unique}",
        std::process::id()
    ));
    let mut cache = CacheStore::open_for_data_dir(&dir).unwrap();
    let failed_del_id = cache
        .enqueue_outbox(1, "bad", "", "", "删掉我", "正文", "", &[], 1, None)
        .unwrap();
    cache
        .update_outbox_status(failed_del_id, OutboxStatus::Failed, "收件人地址格式无效")
        .unwrap();
    let uncertain_del_id = cache
        .enqueue_outbox(1, "u@x.com", "", "", "已核对", "正文", "", &[], 1, None)
        .unwrap();
    cache
        .update_outbox_status(uncertain_del_id, OutboxStatus::Uncertain, "连接中断")
        .unwrap();
    let failed_edit_id = cache
        .enqueue_outbox(1, "随便写", "", "", "改好重发", "正文", "", &[], 1, None)
        .unwrap();
    cache
        .update_outbox_status(failed_edit_id, OutboxStatus::Failed, "收件人地址格式无效")
        .unwrap();
    drop(cache);

    let worker = MailWorkerHandle::spawn(dir.clone()).unwrap();
    worker.send(MailRequest::DeleteOutboxItem {
        account_id: 1,
        outbox_id: failed_del_id,
    });
    worker.send(MailRequest::DeleteOutboxItem {
        account_id: 1,
        outbox_id: uncertain_del_id,
    });
    worker.send(MailRequest::UndoOutboxItem {
        account_id: 1,
        outbox_id: failed_edit_id,
        token: 42,
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut restored_ok = false;
    let mut drafts_ok = false;
    let mut outbox_empty = false;
    loop {
        for ev in worker.drain_events() {
            match ev {
                WorkerEvent::OutboxUndoResult {
                    token: 42,
                    result: Ok(crate::UndoOutboxOutcome::Restored { draft, .. }),
                    ..
                } => {
                    assert_eq!(draft.subject, "改好重发");
                    restored_ok = true;
                }
                WorkerEvent::DraftsUpdated { drafts }
                    if drafts.iter().any(|d| d.subject == "改好重发") =>
                {
                    drafts_ok = true;
                }
                WorkerEvent::OutboxUpdated {
                    account_id: 1,
                    items,
                } if items.is_empty() => {
                    outbox_empty = true;
                }
                _ => {}
            }
        }
        if restored_ok && drafts_ok && outbox_empty {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker 应删除 failed/uncertain 记录并将 failed 记录恢复到草稿箱"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    drop(worker);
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
        resolve_move_dest_folder_id(&folders, &account, "deleteditems", Some(UnifiedView::Trash)),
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
        select_filter_candidates(&rows, &crate::cache::FilterFolderState::default(), true).len(),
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
        select_filter_candidates(&rows, &crate::cache::FilterFolderState::default(), false).len(),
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
    let id1 =
        match prepare_filter_forward_outbox(&mut cache, 1, &candidate, &job_fail, 1_000).unwrap() {
            FilterForwardPrep::NewEnqueued(id) => id,
            _ => panic!("首次应新建发件箱记录"),
        };
    cache
        .update_outbox_status(id1, OutboxStatus::Failed, "临时故障")
        .unwrap();
    assert!(finalize_filter_forward_from_outbox(&mut cache, 1, id1, &job_fail.key, 1_050).is_err());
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
    let id_u = match prepare_filter_forward_outbox(&mut cache, 1, &candidate, &job_uncertain, 1_000)
        .unwrap()
    {
        FilterForwardPrep::NewEnqueued(id) => id,
        _ => panic!("首次应新建发件箱记录"),
    };
    cache
        .update_outbox_status(id_u, OutboxStatus::Uncertain, "网络中断")
        .unwrap();
    assert!(
        finalize_filter_forward_from_outbox(&mut cache, 1, id_u, &job_uncertain.key, 1_050)
            .is_err()
    );
    assert_eq!(
        cache.filter_forward_entry(&job_uncertain.key),
        Some(("uncertain".to_string(), id_u))
    );
    assert!(cache.filter_forward_taken().contains(&job_uncertain.key));
    assert!(
        prepare_filter_forward_outbox(&mut cache, 1, &candidate, &job_uncertain, 1_100).is_err()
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
    let logical = with_shared_cache(&shared, &root, |_| Err::<(), String>("附件状态异常".into()));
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

#[test]
fn find_enabled_contact_source_validates_existence_and_enabled_state() {
    let sources = vec![
        config::ContactSourceEntry {
            id: 1,
            name: "工作地址簿".to_string(),
            server_url: "https://dav.example.com/work".to_string(),
            enabled: true,
            ..config::ContactSourceEntry::default()
        },
        config::ContactSourceEntry {
            id: 2,
            name: "停用源".to_string(),
            server_url: "https://dav.example.com/old".to_string(),
            enabled: false,
            ..config::ContactSourceEntry::default()
        },
        config::ContactSourceEntry {
            id: 3,
            name: "   ".to_string(),
            server_url: "https://dav.example.com/unnamed".to_string(),
            enabled: false,
            ..config::ContactSourceEntry::default()
        },
    ];

    let found = find_enabled_contact_source(&sources, 1).expect("enabled source");
    assert_eq!(found.name, "工作地址簿");

    let missing = find_enabled_contact_source(&sources, 99).unwrap_err();
    assert!(missing.contains("99"));

    let disabled = find_enabled_contact_source(&sources, 2).unwrap_err();
    assert!(disabled.contains("停用源"));
    assert!(disabled.contains("已禁用"));

    let disabled_unnamed = find_enabled_contact_source(&sources, 3).unwrap_err();
    assert!(disabled_unnamed.contains("https://dav.example.com/unnamed"));
}

#[test]
fn worker_rejects_remote_contact_writes_for_missing_disabled_or_empty_href() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "hylki-worker-carddav-write-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let mut prefs = config::AppPreferences::default();
    prefs.contact_sources.push(config::ContactSourceEntry {
        id: 2,
        name: "已停用测试源".to_string(),
        server_url: "https://dav.example.com".to_string(),
        enabled: false,
        ..config::ContactSourceEntry::default()
    });
    config::save_preferences_in(&dir, &prefs).unwrap();

    let worker = MailWorkerHandle::spawn(dir.clone()).unwrap();
    worker
        .send_checked(MailRequest::SaveRemoteContact {
            source_id: 999,
            existing_href: None,
            existing_etag: None,
            contact: crate::UserContact {
                email: "alice@example.com".to_string(),
                display_name: "Alice".to_string(),
                ..crate::UserContact::default()
            },
        })
        .unwrap();
    worker
        .send_checked(MailRequest::SaveRemoteContact {
            source_id: 2,
            existing_href: None,
            existing_etag: None,
            contact: crate::UserContact {
                email: "bob@example.com".to_string(),
                display_name: "Bob".to_string(),
                ..crate::UserContact::default()
            },
        })
        .unwrap();
    worker
        .send_checked(MailRequest::DeleteRemoteContact {
            source_id: 2,
            href: "   ".to_string(),
            etag: None,
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut failures = Vec::new();
    while failures.len() < 3 {
        assert!(Instant::now() < deadline, "等待远端联系人校验失败事件超时");
        for evt in worker.drain_events() {
            if let WorkerEvent::RemoteContactWriteFailed { source_id, message } = evt {
                failures.push((source_id, message));
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(failures
        .iter()
        .any(|(id, m)| *id == 999 && m.contains("未找到")));
    assert!(failures
        .iter()
        .any(|(id, m)| *id == 2 && m.contains("已禁用")));
    assert!(failures
        .iter()
        .any(|(id, m)| *id == 2 && m.contains("缺少要删除的远端联系人地址")));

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

#[test]
fn list_known_contacts_scoped_populates_remote_metadata_and_extended_fields() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("hylki-remote-meta-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let mut cache = CacheStore::open_for_data_dir(&dir).unwrap();
    cache
        .upsert_remote_contact(
            7,
            &crate::cache::global_db::RemoteContactRow {
                remote_uid: "uid-1".to_string(),
                href: "https://dav.example.com/books/alice.vcf".to_string(),
                etag: "\"etag-v1\"".to_string(),
                display_name: "Alice Remote".to_string(),
                email: "alice@example.com".to_string(),
                phone: "13800001111".to_string(),
                notes: "远端备注".to_string(),
                organization: "Acme Corp".to_string(),
                job_title: "Lead Engineer".to_string(),
                birthday: "1992-05-06".to_string(),
            },
        )
        .unwrap();
    cache
        .upsert_user_contact(&crate::UserContact {
            id: 0,
            email: "local@example.com".to_string(),
            display_name: "Local User".to_string(),
            notes: "本地备注".to_string(),
            ..crate::UserContact::default()
        })
        .unwrap();

    let items = cache
        .list_known_contacts_scoped("", 0, 50, false, &[7])
        .unwrap();
    let alice = items
        .iter()
        .find(|c| c.email == "alice@example.com")
        .expect("remote contact should be present");
    assert!(alice.remote_synced);
    assert_eq!(alice.remote_source_id, Some(7));
    assert_eq!(alice.remote_href, "https://dav.example.com/books/alice.vcf");
    assert_eq!(alice.remote_etag, "\"etag-v1\"");
    assert_eq!(alice.notes, "远端备注");
    assert_eq!(alice.organization, "Acme Corp");
    assert_eq!(alice.job_title, "Lead Engineer");
    assert_eq!(alice.birthday, "1992-05-06");

    let local = items
        .iter()
        .find(|c| c.email == "local@example.com")
        .expect("local contact should be present");
    assert!(!local.remote_synced);
    assert_eq!(local.remote_source_id, None);
    assert!(local.remote_href.is_empty());
    assert!(local.remote_etag.is_empty());

    drop(cache);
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

fn pgp_load_test_dir(tag: &str) -> PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "hylki-worker-{tag}-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct PgpLoadTestHarness {
    root: PathBuf,
    ctx: WorkerContext,
    rx: tokio::sync::mpsc::Receiver<WorkerEvent>,
    _internal_rx: tokio::sync::mpsc::Receiver<InternalCmd>,
    _local_write_rx: tokio::sync::mpsc::UnboundedReceiver<LocalWriteCmd>,
    _shutdown_tx: tokio::sync::watch::Sender<bool>,
    msg_id: u32,
}

impl PgpLoadTestHarness {
    fn new(tag: &str, body_text: &str, pgp_status: Option<&crate::pgp::PgpInboundStatus>) -> Self {
        let root = pgp_load_test_dir(tag);
        let acc = AccountConfig {
            id: 1,
            email: format!("pgp-test-{}@invalid.example", std::process::id()),
            imap_host: String::new(),
            ..Default::default()
        };
        config::save_accounts_in(&root, std::slice::from_ref(&acc)).unwrap();
        let mut cache = CacheStore::open_for_data_dir(&root).unwrap();
        cache.sync_account_registry(&[acc]).unwrap();
        let folders = cache
            .sync_folders(
                1,
                &[crate::cache::RemoteFolder {
                    name: "收件箱".into(),
                    path: "INBOX".into(),
                    unread_count: 1,
                    total_count: 1,
                }],
            )
            .unwrap();
        let inbox_id = folders[0].id;
        cache
            .commit_folder_headers(
                1,
                inbox_id,
                1,
                &[crate::cache::CachedHeaderInput {
                    uid: 10,
                    message_id: "<pgp-r03@example.com>".into(),
                    in_reply_to: String::new(),
                    references_header: String::new(),
                    sender: "sender@example.com".into(),
                    recipients: "pgp-test@invalid.example".into(),
                    cc: String::new(),
                    subject: "PGP test".into(),
                    preview: String::new(),
                    date_ts: 100,
                    date_display: "01-01 00:01".into(),
                    unread: false,
                    flagged: false,
                    has_attachment: false,
                }],
                None,
            )
            .unwrap();
        let msg_id = cache.list_summaries_by_uids(inbox_id, &[10]).unwrap()[0].id;
        cache
            .store_message_body_with_pgp_status(
                msg_id,
                body_text,
                None,
                &[],
                None,
                false,
                None,
                None,
                None,
                pgp_status,
            )
            .unwrap();

        let main_cache = CacheHandle::new(root.clone(), Some(cache));
        let tokens = SharedTokenCache::for_data_dir(root.clone());
        let tasks = TaskRegistry::default();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let evt_tx = EventSender::new(tx, None);
        let (internal_tx, internal_rx) = tokio::sync::mpsc::channel(4);
        let (local_write_tx, local_write_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let background = BackgroundTasks::new(
            root.clone(),
            tokens.clone(),
            tasks.clone(),
            shutdown_rx.clone(),
            evt_tx.clone(),
        );
        let imap_sessions =
            ShortLivedImapPool::new(Duration::from_secs(15), tasks.clone(), shutdown_rx);
        let ctx = WorkerContext {
            data_dir: root.clone(),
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
        Self {
            root,
            ctx,
            rx,
            _internal_rx: internal_rx,
            _local_write_rx: local_write_rx,
            _shutdown_tx: shutdown_tx,
            msg_id,
        }
    }

    fn drain_events(&mut self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Ok(evt) = self.rx.try_recv() {
            out.push(evt);
        }
        out
    }

    async fn cleanup(self) {
        self.ctx.imap_sessions.close_all().await;
        self.ctx.tasks.abort_all();
        self.ctx.main_cache.checkpoint_and_close(true, true).await;
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn pgp_cached_permanent_failure_does_not_retry_on_normal_load() {
    use crate::pgp::{PgpInboundStatus, PgpSignatureState};

    let permanent_cases = [
        PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Unknown,
            summary: "OpenPGP 内容未能处理：未找到可用的 GnuPG 引擎".to_string(),
            ok: false,
            error_kind: None,
        },
        PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Unknown,
            summary: "OpenPGP 内容未能处理：gpg: decryption failed: No secret key".to_string(),
            ok: false,
            error_kind: None,
        },
        PgpInboundStatus {
            encrypted: true,
            signature: PgpSignatureState::Unknown,
            summary: "OpenPGP 内容未能处理：gpg: decryption failed: Operation cancelled"
                .to_string(),
            ok: false,
            error_kind: None,
        },
        PgpInboundStatus {
            encrypted: false,
            signature: PgpSignatureState::Invalid,
            summary: "签名无效（内容可能被篡改）".to_string(),
            ok: false,
            error_kind: None,
        },
    ];

    for (idx, status) in permanent_cases.iter().enumerate() {
        let mut harness = PgpLoadTestHarness::new(
            &format!("pgp-no-retry-{idx}"),
            "cached cipher placeholder",
            Some(status),
        );
        handle_load_message_body(&harness.ctx, 1, harness.msg_id, false, None).await;
        let events = harness.drain_events();
        assert_eq!(
            events.len(),
            1,
            "永久性失败在 force_reload=false 时不应触发网络重拉，只应返回缓存正文"
        );
        match &events[0] {
            WorkerEvent::MessageBodyLoaded(detail) => {
                assert_eq!(detail.id, harness.msg_id);
                assert_eq!(detail.body_text, "cached cipher placeholder");
                assert_eq!(detail.pgp_status.as_ref(), Some(status));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        harness.cleanup().await;
    }
}

#[tokio::test]
async fn pgp_force_reload_attempts_fetch_and_falls_back_to_cached_detail_on_failure() {
    use crate::pgp::{PgpInboundStatus, PgpSignatureState};

    let failed_status = PgpInboundStatus {
        encrypted: true,
        signature: PgpSignatureState::Unknown,
        summary: "OpenPGP 内容未能处理：未找到可用的 GnuPG 引擎".to_string(),
        ok: false,
        error_kind: None,
    };
    let mut harness =
        PgpLoadTestHarness::new("pgp-force-fallback", "cached body", Some(&failed_status));

    handle_load_message_body(&harness.ctx, 1, harness.msg_id, true, None).await;
    let events = harness.drain_events();
    assert_eq!(
        events.len(),
        3,
        "force_reload=true 应尝试重拉，并在失败时先回落发送缓存 detail 再发送失败提示: {events:?}"
    );
    assert!(matches!(
        events[0],
        WorkerEvent::Status {
            account_id: Some(1),
            ..
        }
    ));
    match &events[1] {
        WorkerEvent::MessageBodyLoaded(detail) => {
            assert_eq!(detail.id, harness.msg_id);
            assert_eq!(detail.body_text, "cached body");
            assert_eq!(detail.pgp_status.as_ref(), Some(&failed_status));
        }
        other => panic!("expected cached MessageBodyLoaded fallback, got {other:?}"),
    }
    assert!(matches!(
        &events[2],
        WorkerEvent::MessageBodyLoadFailed { account_id: 1, message_id, .. } if *message_id == harness.msg_id
    ));

    harness.cleanup().await;
}

#[tokio::test]
async fn cached_cid_retry_is_graph_only_and_rolls_back_on_failure() {
    // 1. 非 Graph 账号缓存含 cid: 时不应触发远端补拉。
    let mut non_graph = PgpLoadTestHarness::new("cid-non-graph", "cid body", None);
    {
        let msg_id = non_graph.msg_id;
        non_graph
            .ctx
            .main_cache
            .run(move |cache| {
                cache
                    .store_message_body_with_pgp_status(
                        msg_id,
                        "cid body",
                        Some(r#"<img src="cid:abc@inline">"#),
                        &[],
                        None,
                        false,
                        None,
                        None,
                        None,
                        None,
                    )
                    .map_err(|e| e.to_string())
            })
            .await
            .unwrap();
    }
    handle_load_message_body(&non_graph.ctx, 1, non_graph.msg_id, false, None).await;
    let ng_events = non_graph.drain_events();
    assert_eq!(ng_events.len(), 1);
    assert!(matches!(ng_events[0], WorkerEvent::MessageBodyLoaded(_)));
    assert!(non_graph.ctx.retried_cid_bodies.lock().unwrap().is_empty());
    non_graph.cleanup().await;

    // 2. Graph 账号缓存含 cid: 失败时应回滚 retried_cid_bodies 且不发出 LoadFailed；
    //    若已标记成功（集合中已存在），则不再重复触发补拉。
    let mut graph = PgpLoadTestHarness::new("cid-graph-rollback", "cid body", None);
    let graph_acc = AccountConfig {
        id: 1,
        email: "graph-cid@invalid.example".into(),
        auth_backend: AuthBackend::MicrosoftGraphOAuth2,
        ..Default::default()
    };
    config::save_accounts_in(&graph.root, std::slice::from_ref(&graph_acc)).unwrap();
    let remote_msg_id = {
        let existing_msg_id = graph.msg_id;
        graph
            .ctx
            .main_cache
            .run(move |cache| {
                let folder_id = cache
                    .get_message_detail(existing_msg_id)
                    .unwrap()
                    .unwrap()
                    .0
                    .folder_id;
                cache
                    .commit_folder_headers_with_remote(
                        1,
                        folder_id,
                        1,
                        &[(
                            crate::cache::CachedHeaderInput {
                                uid: 20,
                                message_id: "<graph-cid-test@example.com>".into(),
                                in_reply_to: String::new(),
                                references_header: String::new(),
                                sender: "sender@example.com".into(),
                                recipients: "graph-cid@invalid.example".into(),
                                cc: String::new(),
                                subject: "CID retry test".into(),
                                preview: String::new(),
                                date_ts: 200,
                                date_display: "01-01 00:02".into(),
                                unread: false,
                                flagged: false,
                                has_attachment: false,
                            },
                            "remote-cid-1".to_string(),
                        )],
                        None,
                    )
                    .unwrap();
                let mid = cache.list_summaries_by_uids(folder_id, &[20]).unwrap()[0].id;
                cache
                    .store_message_body_with_pgp_status(
                        mid,
                        "cid body",
                        Some(r#"<img src="cid:abc@inline">"#),
                        &[],
                        None,
                        false,
                        None,
                        None,
                        None,
                        None,
                    )
                    .map_err(|e| e.to_string())?;
                Ok::<u32, String>(mid)
            })
            .await
            .unwrap()
    };
    handle_load_message_body(&graph.ctx, 1, remote_msg_id, false, None).await;
    let g_events = graph.drain_events();
    assert!(
        g_events
            .iter()
            .any(|e| matches!(e, WorkerEvent::MessageBodyLoaded(_))),
        "失败应回退发送缓存正文: {g_events:?}"
    );
    assert!(
        !g_events
            .iter()
            .any(|e| matches!(e, WorkerEvent::MessageBodyLoadFailed { .. })),
        "后台 cid 自愈重拉失败不应弹出失败错误: {g_events:?}"
    );
    assert!(
        !graph
            .ctx
            .retried_cid_bodies
            .lock()
            .unwrap()
            .contains(&remote_msg_id),
        "失败后必须回滚 retried_cid_bodies 以便网络恢复后重试"
    );

    // 模拟已重试成功记录后，再次打开仅直接返回缓存。
    graph
        .ctx
        .retried_cid_bodies
        .lock()
        .unwrap()
        .insert(remote_msg_id);
    handle_load_message_body(&graph.ctx, 1, remote_msg_id, false, None).await;
    let second_events = graph.drain_events();
    assert_eq!(second_events.len(), 1);
    assert!(matches!(
        second_events[0],
        WorkerEvent::MessageBodyLoaded(_)
    ));
    graph.cleanup().await;
}

#[tokio::test]
async fn persist_fetched_message_body_replaces_old_pgp_status_with_none() {
    use crate::pgp::{PgpInboundStatus, PgpSignatureState};

    let failed_status = PgpInboundStatus {
        encrypted: true,
        signature: PgpSignatureState::Unknown,
        summary: "OpenPGP 内容未能处理：gpg: decryption failed: No secret key".to_string(),
        ok: false,
        error_kind: None,
    };
    let harness =
        PgpLoadTestHarness::new("pgp-replace-none", "old cached body", Some(&failed_status));

    let fetched = FetchedMessageBody {
        body_text: "plain body after reload".to_string(),
        body_html: Some("<p>plain body after reload</p>".to_string()),
        attachments: Vec::new(),
        unsubscribe_url: None,
        unsubscribe_one_click: false,
        auth_results: None,
        receipt: None,
        sender_check: None,
        pgp_status: None,
    };
    let persisted =
        persist_fetched_message_body(&harness.ctx.main_cache, harness.msg_id, fetched, true)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(persisted.0.body_text, "plain body after reload");
    assert_eq!(persisted.0.pgp_status, None);

    let msg_id = harness.msg_id;
    let reloaded = harness
        .ctx
        .main_cache
        .run(move |c| c.get_message_detail_ordered(msg_id, true))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.0.body_text, "plain body after reload");
    assert_eq!(reloaded.0.pgp_status, None);

    harness.cleanup().await;
}

mod pop3_worker_tests {
    use super::*;
    use crate::config::SecurityMode;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    #[derive(Clone)]
    struct MockPop3Mail {
        uid: String,
        raw: Vec<u8>,
    }

    #[derive(Default)]
    struct MockPop3State {
        mails: Vec<MockPop3Mail>,
        commands: Vec<String>,
        deleted_uids_committed: Vec<String>,
    }

    async fn spawn_mock_pop3_server(
        state: Arc<std::sync::Mutex<MockPop3State>>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state_conn = Arc::clone(&state);
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let _ = w.write_all(b"+OK mock POP3 ready\r\n").await;
                    let mut pending_dele_indices: Vec<usize> = Vec::new();
                    let mut line = String::new();
                    loop {
                        line.clear();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        let cmd = line.trim_end_matches(['\r', '\n']).to_string();
                        state_conn.lock().unwrap().commands.push(cmd.clone());
                        let upper = cmd.to_ascii_uppercase();
                        if upper.starts_with("USER ") || upper.starts_with("PASS ") {
                            let _ = w.write_all(b"+OK\r\n").await;
                        } else if upper == "STAT" {
                            let resp = {
                                let st = state_conn.lock().unwrap();
                                let total_bytes: usize = st.mails.iter().map(|m| m.raw.len()).sum();
                                format!("+OK {} {}\r\n", st.mails.len(), total_bytes)
                            };
                            let _ = w.write_all(resp.as_bytes()).await;
                        } else if upper == "UIDL" {
                            let body = {
                                let st = state_conn.lock().unwrap();
                                let mut s = String::from("+OK\r\n");
                                for (idx, mail) in st.mails.iter().enumerate() {
                                    s.push_str(&format!("{} {}\r\n", idx + 1, mail.uid));
                                }
                                s.push_str(".\r\n");
                                s
                            };
                            let _ = w.write_all(body.as_bytes()).await;
                        } else if let Some(seq_str) = upper.strip_prefix("RETR ") {
                            let seq = seq_str.trim().parse::<usize>().unwrap_or(0);
                            let raw_opt = {
                                let st = state_conn.lock().unwrap();
                                seq.checked_sub(1)
                                    .and_then(|i| st.mails.get(i))
                                    .map(|m| m.raw.clone())
                            };
                            if let Some(raw) = raw_opt {
                                let _ = w.write_all(b"+OK message follows\r\n").await;
                                let text = String::from_utf8_lossy(&raw);
                                for raw_line in text.split('\n') {
                                    let trimmed = raw_line.trim_end_matches('\r');
                                    if trimmed.starts_with('.') {
                                        let _ = w.write_all(b".").await;
                                    }
                                    let _ = w.write_all(trimmed.as_bytes()).await;
                                    let _ = w.write_all(b"\r\n").await;
                                }
                                let _ = w.write_all(b".\r\n").await;
                            } else {
                                let _ = w.write_all(b"-ERR no such message\r\n").await;
                            }
                        } else if let Some(seq_str) = upper.strip_prefix("DELE ") {
                            let seq = seq_str.trim().parse::<usize>().unwrap_or(0);
                            let valid = {
                                let st = state_conn.lock().unwrap();
                                seq >= 1 && seq <= st.mails.len()
                            };
                            if valid {
                                pending_dele_indices.push(seq - 1);
                                let _ = w.write_all(b"+OK marked deleted\r\n").await;
                            } else {
                                let _ = w.write_all(b"-ERR invalid seq\r\n").await;
                            }
                        } else if upper == "QUIT" {
                            {
                                let mut st = state_conn.lock().unwrap();
                                pending_dele_indices.sort_unstable();
                                pending_dele_indices.dedup();
                                for idx in pending_dele_indices.drain(..).rev() {
                                    if idx < st.mails.len() {
                                        let removed = st.mails.remove(idx);
                                        st.deleted_uids_committed.push(removed.uid);
                                    }
                                }
                            }
                            let _ = w.write_all(b"+OK bye\r\n").await;
                            break;
                        } else {
                            let _ = w.write_all(b"-ERR unknown command\r\n").await;
                        }
                    }
                });
            }
        });
        (port, handle)
    }

    struct PlainTcpPop3Client {
        reader: BufReader<TcpStream>,
    }

    impl PlainTcpPop3Client {
        async fn connect(port: u16, user: &str, pass: &str) -> Result<Self, String> {
            let stream = TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|e| format!("connect failed: {e}"))?;
            let mut client = Self {
                reader: BufReader::new(stream),
            };
            let greeting = client.read_line_trimmed().await?;
            if !greeting.starts_with("+OK") {
                return Err(format!("bad greeting: {greeting}"));
            }
            client.cmd(&format!("USER {user}")).await?;
            client.cmd(&format!("PASS {pass}")).await?;
            Ok(client)
        }

        async fn read_line_trimmed(&mut self) -> Result<String, String> {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .await
                .map_err(|e| format!("read error: {e}"))?;
            if n == 0 {
                return Err("eof".to_string());
            }
            Ok(line.trim_end_matches(['\r', '\n']).to_string())
        }

        async fn cmd(&mut self, command: &str) -> Result<String, String> {
            self.reader
                .get_mut()
                .write_all(format!("{command}\r\n").as_bytes())
                .await
                .map_err(|e| format!("write error: {e}"))?;
            self.reader
                .get_mut()
                .flush()
                .await
                .map_err(|e| format!("flush error: {e}"))?;
            let line = self.read_line_trimmed().await?;
            if !line.starts_with("+OK") {
                return Err(format!("ERR {command}: {line}"));
            }
            Ok(line)
        }

        async fn read_multiline(&mut self) -> Result<Vec<u8>, String> {
            let mut out = Vec::new();
            loop {
                let mut buf = Vec::new();
                let n = self
                    .reader
                    .read_until(b'\n', &mut buf)
                    .await
                    .map_err(|e| format!("multiline read error: {e}"))?;
                if n == 0 {
                    return Err("multiline eof".to_string());
                }
                let trimmed = buf
                    .strip_suffix(b"\n")
                    .unwrap_or(&buf)
                    .strip_suffix(b"\r")
                    .unwrap_or(buf.strip_suffix(b"\n").unwrap_or(&buf));
                if trimmed == b"." {
                    break;
                }
                let unstuffed = trimmed.strip_prefix(b".").unwrap_or(trimmed);
                out.extend_from_slice(unstuffed);
                out.extend_from_slice(b"\r\n");
            }
            Ok(out)
        }
    }

    impl Pop3SessionOps for PlainTcpPop3Client {
        async fn uidl(&mut self) -> Result<Vec<crate::pop3::Pop3Uidl>, String> {
            self.cmd("UIDL").await?;
            let raw = self.read_multiline().await?;
            let text = String::from_utf8_lossy(&raw);
            let mut out = Vec::new();
            for line in text.lines() {
                let mut parts = line.split_whitespace();
                if let (Some(seq_s), Some(uid)) = (parts.next(), parts.next()) {
                    if let Ok(seq) = seq_s.parse::<usize>() {
                        out.push(crate::pop3::Pop3Uidl {
                            seq,
                            uid: uid.to_string(),
                        });
                    }
                }
            }
            Ok(out)
        }

        async fn retr(&mut self, seq: usize) -> Result<Vec<u8>, String> {
            self.cmd(&format!("RETR {seq}")).await?;
            self.read_multiline().await
        }

        async fn dele(&mut self, seq: usize) -> Result<(), String> {
            self.cmd(&format!("DELE {seq}")).await?;
            Ok(())
        }

        async fn quit(&mut self) -> Result<(), String> {
            self.cmd("QUIT").await?;
            Ok(())
        }
    }

    fn make_pop3_account(
        id: u32,
        port: u16,
        leave: bool,
        delete_days: Option<u32>,
    ) -> AccountConfig {
        AccountConfig {
            id,
            auth_backend: AuthBackend::Pop3Smtp,
            display_name: "POP3 Test".to_string(),
            email: "pop@example.com".to_string(),
            pop3_host: "127.0.0.1".to_string(),
            pop3_port: port,
            pop3_security: SecurityMode::StartTls,
            pop3_username: "popuser".to_string(),
            pop3_leave_on_server: leave,
            pop3_delete_after_days: delete_days,
            smtp_host: "127.0.0.1".to_string(),
            smtp_port: 587,
            smtp_security: SecurityMode::StartTls,
            ..Default::default()
        }
    }

    fn setup_pop3_ctx(
        tag: &str,
    ) -> (
        PathBuf,
        WorkerContext,
        tokio::sync::mpsc::Receiver<WorkerEvent>,
    ) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("hylki-{tag}-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let cache = CacheStore::open_for_data_dir(&root).unwrap();
        let main_cache = CacheHandle::new(root.clone(), Some(cache));
        let tokens = SharedTokenCache::for_data_dir(root.clone());
        let tasks = TaskRegistry::default();
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let evt_tx = EventSender::new(tx, None);
        let (internal_tx, _internal_rx) = tokio::sync::mpsc::channel(16);
        let (local_write_tx, _local_write_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let background = BackgroundTasks::new(
            root.clone(),
            tokens.clone(),
            tasks.clone(),
            shutdown_rx.clone(),
            evt_tx.clone(),
        );
        let imap_sessions =
            ShortLivedImapPool::new(Duration::from_secs(5), tasks.clone(), shutdown_rx);
        let ctx = WorkerContext {
            data_dir: root.clone(),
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
        (root, ctx, rx)
    }

    #[tokio::test]
    async fn pop3_sync_downloads_dedups_and_deletes_only_after_persist() {
        let raw_with_att = concat!(
            "From: Alice <alice@example.com>\r\n",
            "To: pop@example.com\r\n",
            "Subject: POP3 Attachment Mail\r\n",
            "Message-ID: <pop3-1@example.com>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"B1\"\r\n\r\n",
            "--B1\r\n",
            "Content-Type: text/plain; charset=\"utf-8\"\r\n\r\n",
            "Hello from POP3!\r\n",
            "--B1\r\n",
            "Content-Type: text/plain; name=\"hello.txt\"\r\n",
            "Content-Disposition: attachment; filename=\"hello.txt\"\r\n\r\n",
            "att-payload\r\n",
            "--B1--\r\n"
        )
        .as_bytes()
        .to_vec();
        let raw_two = b"From: Bob <bob@example.com>\r\nTo: pop@example.com\r\nSubject: Second\r\nMessage-ID: <pop3-2@example.com>\r\n\r\nBody two\r\n".to_vec();

        let srv_state = Arc::new(std::sync::Mutex::new(MockPop3State {
            mails: vec![
                MockPop3Mail {
                    uid: "uid-1".to_string(),
                    raw: raw_with_att,
                },
                MockPop3Mail {
                    uid: "uid-2".to_string(),
                    raw: raw_two,
                },
            ],
            ..Default::default()
        }));
        let (port, srv_handle) = spawn_mock_pop3_server(Arc::clone(&srv_state)).await;
        let (root, ctx, _rx) = setup_pop3_ctx("pop3-sync-dedup");

        let mut account = make_pop3_account(1, port, true, None);
        config::save_accounts_in(&root, std::slice::from_ref(&account)).unwrap();
        let acc_cl = account.clone();
        let folders = ctx
            .main_cache
            .run(move |c| {
                c.sync_account_registry(&[acc_cl])?;
                c.ensure_pop3_standard_folders(1)
            })
            .await
            .unwrap();
        let inbox_id = folders.iter().find(|f| f.path == "INBOX").unwrap().id;
        assert!(folders.iter().any(|f| f.path == "Sent"));
        assert!(folders.iter().any(|f| f.path == "Drafts"));
        assert!(folders.iter().any(|f| f.path == "Trash"));
        assert!(folders.iter().any(|f| f.path == "Junk"));
        assert!(folders.iter().any(|f| f.path == "Archive"));

        // 1. 首次同步：leave_on_server = true，下载 2 封、入库正文与附件、不发 DELE。
        let mut client1 = PlainTcpPop3Client::connect(port, "popuser", "pw")
            .await
            .unwrap();
        let count1 = sync_pop3_inbox_with_session(
            &root,
            &ctx.main_cache,
            &account,
            inbox_id,
            1_700_000_000,
            &mut client1,
        )
        .await
        .unwrap();
        assert_eq!(count1, 2);
        assert!(srv_state.lock().unwrap().deleted_uids_committed.is_empty());

        let page1 = ctx
            .main_cache
            .run(move |c| c.list_messages_page(inbox_id, "", 0, 20))
            .await
            .unwrap();
        assert_eq!(page1.total, 2);
        let att_msg_id = page1
            .items
            .iter()
            .find(|m| m.subject == "POP3 Attachment Mail")
            .unwrap()
            .id;
        let (detail, _, body_loaded) = ctx
            .main_cache
            .run(move |c| c.get_message_detail_ordered(att_msg_id, true))
            .await
            .unwrap()
            .unwrap();
        assert!(body_loaded);
        assert!(detail.body_text.contains("Hello from POP3!"));
        assert_eq!(detail.attachments.len(), 1);
        assert_eq!(detail.attachments[0].filename, "hello.txt");

        // 2. 服务端新增第 3 封，重复同步不得重复入库 uid-1 / uid-2。
        srv_state.lock().unwrap().mails.push(MockPop3Mail {
            uid: "uid-3".to_string(),
            raw: b"From: Carol <carol@example.com>\r\nSubject: Third\r\nMessage-ID: <pop3-3@example.com>\r\n\r\nBody three\r\n".to_vec(),
        });
        srv_state.lock().unwrap().commands.clear();
        let mut client2 = PlainTcpPop3Client::connect(port, "popuser", "pw")
            .await
            .unwrap();
        let count2 = sync_pop3_inbox_with_session(
            &root,
            &ctx.main_cache,
            &account,
            inbox_id,
            1_700_000_100,
            &mut client2,
        )
        .await
        .unwrap();
        assert_eq!(count2, 1);
        let retr_cmds: Vec<String> = srv_state
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|c| c.starts_with("RETR"))
            .cloned()
            .collect();
        assert_eq!(retr_cmds, vec!["RETR 3".to_string()]);
        let page2 = ctx
            .main_cache
            .run(move |c| c.list_messages_page(inbox_id, "", 0, 20))
            .await
            .unwrap();
        assert_eq!(page2.total, 3);

        // 3. 若本地落盘失败（例如传入不存在的 folder_id），绝不发送 DELE。
        srv_state.lock().unwrap().mails.push(MockPop3Mail {
            uid: "uid-4-fail".to_string(),
            raw: b"From: Dave <dave@example.com>\r\nSubject: Fail\r\n\r\nBody\r\n".to_vec(),
        });
        account.pop3_leave_on_server = false;
        let mut client_fail = PlainTcpPop3Client::connect(port, "popuser", "pw")
            .await
            .unwrap();
        let fail_res = sync_pop3_inbox_with_session(
            &root,
            &ctx.main_cache,
            &account,
            999_999,
            1_700_000_200,
            &mut client_fail,
        )
        .await;
        assert!(fail_res.is_err());
        assert!(srv_state.lock().unwrap().deleted_uids_committed.is_empty());

        // 4. 正常同步且 pop3_leave_on_server = false：落盘后再 DELE + QUIT，本地缓存全部保留。
        let mut client3 = PlainTcpPop3Client::connect(port, "popuser", "pw")
            .await
            .unwrap();
        let count3 = sync_pop3_inbox_with_session(
            &root,
            &ctx.main_cache,
            &account,
            inbox_id,
            1_700_000_300,
            &mut client3,
        )
        .await
        .unwrap();
        assert_eq!(count3, 1);
        {
            let st = srv_state.lock().unwrap();
            assert!(
                st.mails.is_empty(),
                "server mails should be deleted on QUIT"
            );
            assert_eq!(st.deleted_uids_committed.len(), 4);
        }

        let page3 = ctx
            .main_cache
            .run(move |c| c.list_messages_page(inbox_id, "", 0, 20))
            .await
            .unwrap();
        assert_eq!(page3.total, 4);

        srv_handle.abort();
        ctx.main_cache.checkpoint_and_close(true, true).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pop3_delete_after_days_cleans_only_expired_uidls() {
        let srv_state = Arc::new(std::sync::Mutex::new(MockPop3State {
            mails: vec![
                MockPop3Mail {
                    uid: "uid-old".to_string(),
                    raw: b"From: a@example.com\r\nSubject: Old\r\n\r\nold\r\n".to_vec(),
                },
                MockPop3Mail {
                    uid: "uid-fresh".to_string(),
                    raw: b"From: b@example.com\r\nSubject: Fresh\r\n\r\nfresh\r\n".to_vec(),
                },
            ],
            ..Default::default()
        }));
        let (port, srv_handle) = spawn_mock_pop3_server(Arc::clone(&srv_state)).await;
        let (root, ctx, _rx) = setup_pop3_ctx("pop3-expire");

        let account = make_pop3_account(1, port, true, Some(7));
        let acc_cl = account.clone();
        let folders = ctx
            .main_cache
            .run(move |c| {
                c.sync_account_registry(&[acc_cl])?;
                c.ensure_pop3_standard_folders(1)
            })
            .await
            .unwrap();
        let inbox_id = folders.iter().find(|f| f.path == "INBOX").unwrap().id;

        // 预先将 uid-old 记在 10 天前、uid-fresh 记在 2 天前。
        let now_ts = 1_700_000_000i64;
        ctx.main_cache
            .run(move |c| {
                c.record_pop3_uidls(1, &["uid-old"], now_ts - 10 * 86_400, false)?;
                c.record_pop3_uidls(1, &["uid-fresh"], now_ts - 2 * 86_400, false)
            })
            .await
            .unwrap();

        let mut client = PlainTcpPop3Client::connect(port, "popuser", "pw")
            .await
            .unwrap();
        let imported = sync_pop3_inbox_with_session(
            &root,
            &ctx.main_cache,
            &account,
            inbox_id,
            now_ts,
            &mut client,
        )
        .await
        .unwrap();
        assert_eq!(imported, 0);

        {
            let st = srv_state.lock().unwrap();
            assert_eq!(st.deleted_uids_committed, vec!["uid-old".to_string()]);
            assert_eq!(st.mails.len(), 1);
            assert_eq!(st.mails[0].uid, "uid-fresh");
        }
        let pending_del = ctx
            .main_cache
            .run(|c| c.list_pending_delete_pop3_uidls(1))
            .await
            .unwrap();
        assert!(!pending_del.contains("uid-old"));
        assert!(pending_del.contains("uid-fresh"));

        srv_handle.abort();
        ctx.main_cache.checkpoint_and_close(true, true).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pop3_local_interactions_sent_save_and_watcher_disabled() {
        let (root, ctx, mut rx) = setup_pop3_ctx("pop3-local-ops");
        let account = make_pop3_account(1, 995, true, None);
        config::save_accounts_in(&root, std::slice::from_ref(&account)).unwrap();
        let acc_cl = account.clone();
        let folders = ctx
            .main_cache
            .run(move |c| {
                c.sync_account_registry(&[acc_cl])?;
                c.ensure_pop3_standard_folders(1)
            })
            .await
            .unwrap();
        let inbox_id = folders.iter().find(|f| f.path == "INBOX").unwrap().id;
        let sent_id = folders.iter().find(|f| f.path == "Sent").unwrap().id;

        // 1. 不启用 POP3 IDLE watcher。
        let mut watchers = HashMap::new();
        let (_sh_tx, sh_rx) = tokio::sync::watch::channel(false);
        refresh_account_watcher(
            &mut watchers,
            &root,
            &ctx.tokens,
            &account,
            &ctx.internal_tx,
            &sh_rx,
        )
        .await;
        assert!(
            watchers.is_empty(),
            "POP3 account must not spawn IDLE watcher"
        );

        // 2. 跳过 IMAP Sent APPEND，并直接保存发件到本地 Sent 文件夹。
        assert_eq!(
            resolve_imap_sent_append_target(&account, Some("Sent".to_string())),
            None
        );
        let sent_raw = b"From: pop@example.com\r\nTo: peer@example.com\r\nSubject: Outgoing POP3\r\nMessage-ID: <sent-pop3@example.com>\r\n\r\nSent body\r\n";
        let (sent_hdr, sent_body) =
            parse_rfc822_for_local_cache(sent_raw, &[], false, 1_700_000_050, false)
                .await
                .unwrap();
        ctx.main_cache
            .run(move |c| {
                c.save_local_sent_message(1, sent_id, sent_hdr, &sent_body, 1_700_000_050)
            })
            .await
            .unwrap();
        let sent_page = ctx
            .main_cache
            .run(move |c| c.list_messages_page(sent_id, "", 0, 20))
            .await
            .unwrap();
        assert_eq!(sent_page.total, 1);
        assert!(!sent_page.items[0].unread);

        // 3. 入库一封收件箱邮件，测试本地标记已读/星标、移动/归档/删除、撤销移动、清空文件夹均不报错。
        let in_raw = b"From: sender@example.com\r\nTo: pop@example.com\r\nSubject: Local Ops\r\nMessage-ID: <local-ops@example.com>\r\n\r\nLocal body\r\n";
        let (in_hdr, in_body) =
            parse_rfc822_for_local_cache(in_raw, &[], true, 1_700_000_060, false)
                .await
                .unwrap();
        let msg_id = ctx
            .main_cache
            .run(move |c| {
                c.commit_pop3_message(1, inbox_id, in_hdr, &in_body, "uid-local", 1_700_000_060)
            })
            .await
            .unwrap();

        handle_local_write_cmd(
            &ctx,
            LocalWriteCmd::SetSeen {
                account_id: 1,
                folder_path: "INBOX".to_string(),
                message_id: msg_id,
                uid: 1,
                seen: true,
            },
        )
        .await;
        handle_local_write_cmd(
            &ctx,
            LocalWriteCmd::SetFlagged {
                account_id: 1,
                folder_path: "INBOX".to_string(),
                message_id: msg_id,
                uid: 1,
                flagged: true,
            },
        )
        .await;
        let (detail, _, _) = ctx
            .main_cache
            .run(move |c| c.get_message_detail_ordered(msg_id, true))
            .await
            .unwrap()
            .unwrap();
        assert!(detail.flagged);

        move_message_inner(
            &ctx.data_dir,
            &ctx.main_cache,
            &ctx.tokens,
            1,
            msg_id,
            MoveTarget::Archive,
            Some(&ctx.background),
            None,
            &ctx.evt_tx,
        )
        .await;
        let (detail_arch, _, _) = ctx
            .main_cache
            .run(move |c| c.get_message_detail_ordered(msg_id, true))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(detail_arch.folder_path, "Archive");

        handle_undo_message_move(
            &ctx,
            1,
            "<local-ops@example.com>".to_string(),
            "Archive".to_string(),
            "INBOX".to_string(),
        )
        .await;
        let (detail_undo, _, _) = ctx
            .main_cache
            .run(move |c| c.get_message_detail_ordered(msg_id, true))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(detail_undo.folder_path, "INBOX");

        // 移入 Trash，再次删除则永久清理。
        move_message_inner(
            &ctx.data_dir,
            &ctx.main_cache,
            &ctx.tokens,
            1,
            msg_id,
            MoveTarget::Trash,
            Some(&ctx.background),
            None,
            &ctx.evt_tx,
        )
        .await;
        move_message_inner(
            &ctx.data_dir,
            &ctx.main_cache,
            &ctx.tokens,
            1,
            msg_id,
            MoveTarget::Trash,
            Some(&ctx.background),
            None,
            &ctx.evt_tx,
        )
        .await;
        let gone = ctx
            .main_cache
            .run(move |c| c.get_message_detail_ordered(msg_id, true))
            .await
            .unwrap();
        assert!(gone.is_none());

        handle_mark_folder_all_read(&ctx, 1, sent_id, "Sent".to_string()).await;
        handle_empty_folder(&ctx, 1, sent_id, "Sent".to_string()).await;
        let sent_after_empty = ctx
            .main_cache
            .run(move |c| c.list_messages_page(sent_id, "", 0, 20))
            .await
            .unwrap();
        assert_eq!(sent_after_empty.total, 0);

        let mut errs = Vec::new();
        while let Ok(evt) = rx.try_recv() {
            if let WorkerEvent::Error { message, .. } = evt {
                errs.push(message);
            }
        }
        assert!(errs.is_empty(), "POP3 local ops produced errors: {errs:?}");

        ctx.imap_sessions.close_all().await;
        ctx.tasks.abort_all();
        ctx.main_cache.checkpoint_and_close(true, true).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn inbox_sync_events_emit_new_mail_once_and_ignore_flag_flip_silent_and_non_inbox() {
        use crate::cache::{CachedHeaderInput, RemoteFolder};
        use crate::worker::sync::{
            capture_inbox_notify_baseline, emit_post_sync_folder_events, InboxNotifyMode,
        };

        let (root, ctx, mut rx) = setup_pop3_ctx("inbox-notify-events");
        let today = chrono::Utc::now().date_naive();

        let mk_hdr = |uid: u32, subject: &str, unread: bool, date_ts: i64| CachedHeaderInput {
            uid,
            message_id: format!("<w-{uid}@example.com>"),
            in_reply_to: String::new(),
            references_header: String::new(),
            sender: "Alice <alice@example.com>".to_string(),
            recipients: "me@example.com".to_string(),
            cc: String::new(),
            subject: subject.to_string(),
            preview: "preview".to_string(),
            date_ts,
            date_display: "10:00".to_string(),
            unread,
            flagged: false,
            has_attachment: false,
        };

        let drain = |rx: &mut tokio::sync::mpsc::Receiver<WorkerEvent>| {
            let mut out = Vec::new();
            while let Ok(evt) = rx.try_recv() {
                out.push(evt);
            }
            out
        };

        // 账号 1：IMAP，验证首次建库、增量新信、翻回未读竞态、静默模式。
        let imap_acc = AccountConfig {
            id: 1,
            auth_backend: AuthBackend::Password,
            email: "imap@example.com".to_string(),
            ..Default::default()
        };
        let imap_acc_cl = imap_acc.clone();
        let imap_folders = ctx
            .main_cache
            .run(move |c| {
                c.sync_account_registry(&[imap_acc_cl])?;
                c.sync_folders(
                    1,
                    &[RemoteFolder {
                        name: "收件箱".to_string(),
                        path: "INBOX".to_string(),
                        unread_count: 0,
                        total_count: 0,
                    }],
                )
            })
            .await
            .unwrap();
        let imap_inbox_id = imap_folders[0].id;

        // 1. 首次建库（uid_validity == 0）：不发 NewInboxMessages。
        let base_initial = capture_inbox_notify_baseline(
            &ctx.main_cache,
            &imap_acc,
            imap_inbox_id,
            InboxNotifyMode::Notify {
                previously_synced: false,
            },
        )
        .await;
        assert!(base_initial.is_none());
        let h1 = mk_hdr(10, "Initial", true, 1_000);
        ctx.main_cache
            .run(move |c| c.commit_folder_headers(1, imap_inbox_id, 50, &[h1], None))
            .await
            .unwrap();
        emit_post_sync_folder_events(
            &ctx.main_cache,
            &imap_acc,
            imap_inbox_id,
            50,
            false,
            today,
            base_initial,
            &ctx.evt_tx,
        )
        .await;
        let evts = drain(&mut rx);
        assert!(evts
            .iter()
            .any(|e| matches!(e, WorkerEvent::MessagesPageLoaded { .. })));
        assert!(evts
            .iter()
            .any(|e| matches!(e, WorkerEvent::FoldersLoaded { .. })));
        assert!(!evts
            .iter()
            .any(|e| matches!(e, WorkerEvent::NewInboxMessages { .. })));

        // 2. 增量新信到达：精确发出 1 条 NewInboxMessages。
        let base_inc = capture_inbox_notify_baseline(
            &ctx.main_cache,
            &imap_acc,
            imap_inbox_id,
            InboxNotifyMode::Notify {
                previously_synced: true,
            },
        )
        .await;
        assert!(base_inc.is_some());
        let h2 = mk_hdr(11, "Fresh Mail", true, 2_000);
        ctx.main_cache
            .run(move |c| c.commit_folder_headers(1, imap_inbox_id, 50, &[h2], None))
            .await
            .unwrap();
        emit_post_sync_folder_events(
            &ctx.main_cache,
            &imap_acc,
            imap_inbox_id,
            50,
            false,
            today,
            base_inc,
            &ctx.evt_tx,
        )
        .await;
        let evts = drain(&mut rx);
        let new_batches: Vec<_> = evts
            .iter()
            .filter_map(|e| match e {
                WorkerEvent::NewInboxMessages {
                    account_id,
                    folder_id,
                    messages,
                } => Some((*account_id, *folder_id, messages)),
                _ => None,
            })
            .collect();
        assert_eq!(new_batches.len(), 1);
        assert_eq!(new_batches[0].0, 1);
        assert_eq!(new_batches[0].1, imap_inbox_id);
        assert_eq!(new_batches[0].2.len(), 1);
        assert_eq!(new_batches[0].2[0].uid, 11);
        assert_eq!(new_batches[0].2[0].subject, "Fresh Mail");
        let fresh_msg_id = new_batches[0].2[0].message_id;

        // 3. 本地标已读 + 服务端对账翻回未读竞态：FoldersLoaded 未读回升但 0 条 NewInboxMessages。
        ctx.main_cache
            .run(move |c| c.set_message_seen(fresh_msg_id, true))
            .await
            .unwrap();
        let base_race = capture_inbox_notify_baseline(
            &ctx.main_cache,
            &imap_acc,
            imap_inbox_id,
            InboxNotifyMode::Notify {
                previously_synced: true,
            },
        )
        .await;
        assert!(base_race.is_some());
        ctx.main_cache
            .run(move |c| {
                let unseen: HashSet<u32> = [10, 11].into_iter().collect();
                c.reconcile_folder_flags(imap_inbox_id, &HashSet::new(), &unseen)
            })
            .await
            .unwrap();
        emit_post_sync_folder_events(
            &ctx.main_cache,
            &imap_acc,
            imap_inbox_id,
            50,
            false,
            today,
            base_race,
            &ctx.evt_tx,
        )
        .await;
        let evts = drain(&mut rx);
        let unread_after_flip = evts.iter().find_map(|e| match e {
            WorkerEvent::FoldersLoaded { folders, .. } => folders
                .iter()
                .find(|f| f.id == imap_inbox_id)
                .map(|f| f.unread_count),
            _ => None,
        });
        assert_eq!(unread_after_flip, Some(2));
        assert!(!evts
            .iter()
            .any(|e| matches!(e, WorkerEvent::NewInboxMessages { .. })));

        // 4. 静默模式（如撤销移动）：即使有新 UID 未读，也不发 NewInboxMessages。
        let base_silent = capture_inbox_notify_baseline(
            &ctx.main_cache,
            &imap_acc,
            imap_inbox_id,
            InboxNotifyMode::Silent,
        )
        .await;
        assert!(base_silent.is_none());
        let h3 = mk_hdr(12, "Silent Undo", true, 3_000);
        ctx.main_cache
            .run(move |c| c.commit_folder_headers(1, imap_inbox_id, 50, &[h3], None))
            .await
            .unwrap();
        emit_post_sync_folder_events(
            &ctx.main_cache,
            &imap_acc,
            imap_inbox_id,
            50,
            false,
            today,
            base_silent,
            &ctx.evt_tx,
        )
        .await;
        let evts = drain(&mut rx);
        assert!(!evts
            .iter()
            .any(|e| matches!(e, WorkerEvent::NewInboxMessages { .. })));

        // 5. Graph 本地化收件箱（is_inbox = 1, name = "Posteingang"）与非收件箱区分。
        let graph_acc = AccountConfig {
            id: 2,
            auth_backend: AuthBackend::MicrosoftGraphOAuth2,
            email: "graph@example.com".to_string(),
            ..Default::default()
        };
        let graph_acc_cl = graph_acc.clone();
        let graph_folders = ctx
            .main_cache
            .run(move |c| {
                c.sync_account_registry(&[graph_acc_cl])?;
                c.sync_folders_with_flags(
                    2,
                    &[
                        (
                            RemoteFolder {
                                name: "Posteingang".to_string(),
                                path: "graph-inbox-id".to_string(),
                                unread_count: 0,
                                total_count: 0,
                            },
                            true,
                        ),
                        (
                            RemoteFolder {
                                name: "Archive".to_string(),
                                path: "graph-archive-id".to_string(),
                                unread_count: 0,
                                total_count: 0,
                            },
                            false,
                        ),
                    ],
                )
            })
            .await
            .unwrap();
        let g_inbox_id = graph_folders
            .iter()
            .find(|f| f.path == "graph-inbox-id")
            .unwrap()
            .id;
        let g_archive_id = graph_folders
            .iter()
            .find(|f| f.path == "graph-archive-id")
            .unwrap()
            .id;

        // 种子数据使 uid_validity != 0。
        let g_seed_in = mk_hdr(1, "Graph Seed", false, 1_000);
        let g_seed_ar = mk_hdr(1, "Archive Seed", false, 1_000);
        ctx.main_cache
            .run(move |c| {
                c.commit_folder_headers(2, g_inbox_id, 1, &[g_seed_in], None)?;
                c.commit_folder_headers(2, g_archive_id, 1, &[g_seed_ar], None)
            })
            .await
            .unwrap();

        // 非收件箱：capture 返回 None，0 条 NewInboxMessages。
        let ar_base = capture_inbox_notify_baseline(
            &ctx.main_cache,
            &graph_acc,
            g_archive_id,
            InboxNotifyMode::Notify {
                previously_synced: true,
            },
        )
        .await;
        assert!(ar_base.is_none());
        let g_ar_new = mk_hdr(2, "Archive New", true, 2_000);
        ctx.main_cache
            .run(move |c| c.commit_folder_headers(2, g_archive_id, 1, &[g_ar_new], None))
            .await
            .unwrap();
        emit_post_sync_folder_events(
            &ctx.main_cache,
            &graph_acc,
            g_archive_id,
            50,
            false,
            today,
            ar_base,
            &ctx.evt_tx,
        )
        .await;
        assert!(!drain(&mut rx)
            .iter()
            .any(|e| matches!(e, WorkerEvent::NewInboxMessages { .. })));

        // 本地化名称收件箱（is_inbox = 1）：精确发出 1 条 NewInboxMessages。
        let in_base = capture_inbox_notify_baseline(
            &ctx.main_cache,
            &graph_acc,
            g_inbox_id,
            InboxNotifyMode::Notify {
                previously_synced: true,
            },
        )
        .await;
        assert!(in_base.is_some());
        let g_in_new = mk_hdr(2, "Posteingang Neu", true, 2_000);
        ctx.main_cache
            .run(move |c| c.commit_folder_headers(2, g_inbox_id, 1, &[g_in_new], None))
            .await
            .unwrap();
        emit_post_sync_folder_events(
            &ctx.main_cache,
            &graph_acc,
            g_inbox_id,
            50,
            false,
            today,
            in_base,
            &ctx.evt_tx,
        )
        .await;
        let g_evts = drain(&mut rx);
        let g_new: Vec<_> = g_evts
            .iter()
            .filter_map(|e| match e {
                WorkerEvent::NewInboxMessages { messages, .. } => Some(messages),
                _ => None,
            })
            .collect();
        assert_eq!(g_new.len(), 1);
        assert_eq!(g_new[0][0].subject, "Posteingang Neu");

        // 6. POP3 空收件箱首轮（previously_synced = false）vs 次轮（previously_synced = true）。
        let pop3_acc = make_pop3_account(3, 995, true, None);
        let pop3_acc_cl = pop3_acc.clone();
        let pop3_folders = ctx
            .main_cache
            .run(move |c| {
                c.sync_account_registry(&[pop3_acc_cl])?;
                c.ensure_pop3_standard_folders(3)
            })
            .await
            .unwrap();
        let pop3_inbox_id = pop3_folders.iter().find(|f| f.path == "INBOX").unwrap().id;
        let pop3_first = capture_inbox_notify_baseline(
            &ctx.main_cache,
            &pop3_acc,
            pop3_inbox_id,
            InboxNotifyMode::Notify {
                previously_synced: false,
            },
        )
        .await;
        assert!(pop3_first.is_none());

        let pop3_second = capture_inbox_notify_baseline(
            &ctx.main_cache,
            &pop3_acc,
            pop3_inbox_id,
            InboxNotifyMode::Notify {
                previously_synced: true,
            },
        )
        .await;
        assert!(pop3_second.is_some());
        let raw = b"From: bob@example.com\r\nTo: pop@example.com\r\nSubject: POP3 Fresh\r\nMessage-ID: <pop3-fresh@example.com>\r\n\r\nBody\r\n";
        let (p_hdr, p_body) = parse_rfc822_for_local_cache(raw, &[], true, 1_700_000_100, false)
            .await
            .unwrap();
        ctx.main_cache
            .run(move |c| {
                c.commit_pop3_message(3, pop3_inbox_id, p_hdr, &p_body, "uid-1", 1_700_000_100)
            })
            .await
            .unwrap();
        emit_post_sync_folder_events(
            &ctx.main_cache,
            &pop3_acc,
            pop3_inbox_id,
            50,
            false,
            today,
            pop3_second,
            &ctx.evt_tx,
        )
        .await;
        let p_evts = drain(&mut rx);
        let p_new: Vec<_> = p_evts
            .iter()
            .filter_map(|e| match e {
                WorkerEvent::NewInboxMessages { messages, .. } => Some(messages),
                _ => None,
            })
            .collect();
        assert_eq!(p_new.len(), 1);
        assert_eq!(p_new[0][0].subject, "POP3 Fresh");

        ctx.imap_sessions.close_all().await;
        ctx.tasks.abort_all();
        ctx.main_cache.checkpoint_and_close(true, true).await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
