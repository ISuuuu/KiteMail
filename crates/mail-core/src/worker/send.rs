use super::*;

use super::sync::{
    parse_rfc822_for_local_cache, resolve_account_role_folder, SERVER_SAVES_SENT_SYNC_DELAY,
};

pub(super) fn prune_forward_copies(data_dir: &Path, cache: &CacheStore) -> Result<(), String> {
    prune_forward_copies_at(data_dir, cache, std::time::SystemTime::now())
}

pub(super) fn is_plain_directory(path: &Path) -> bool {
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

pub(super) fn prune_forward_copies_at(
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

pub(super) enum FilterForwardPrep {
    AlreadyDone,
    ReuseExisting(u32),
    NewEnqueued(u32),
}

pub(super) fn prepare_filter_forward_outbox(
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

pub(super) fn finalize_filter_forward_from_outbox(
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
pub(super) async fn start_filter_forward(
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
            retry_outbox_item(
                data_dir, cache, tokens, account_id, id, None, None, None, evt_tx,
            )
            .await;
            id
        }
        FilterForwardPrep::NewEnqueued(id) => {
            send_outbox_item(
                data_dir, cache, tokens, account_id, id, None, None, None, evt_tx,
            )
            .await;
            id
        }
    };
    let job_key = job.key.clone();
    cache
        .run(move |c| finalize_filter_forward_from_outbox(c, account_id, outbox_id, &job_key, now))
        .await
}

/// 启动恢复（对齐 Linux 退出落盘语义）：扫描发件箱中已到期的 Queued 记录直接进入
/// 投递；Sending / Uncertain / Failed 保持不动，避免重复投递或让用户误以为已投递。
/// 停用账号的记录保持 Queued 排队，等重新启用后由 `SetAccountEnabled` 触发续发。
/// 定时发送巡检的最长间隔：没有待发记录时，主循环仍每 30 秒醒一次。
pub(super) const OUTBOX_TICK_MAX: Duration = Duration::from_secs(30);

/// 巡检的最短间隔：到期却没能投递（账号停用等）的记录会把「下次到期时间」压在
/// 过去，给个下限避免主循环空转。
const OUTBOX_TICK_MIN: Duration = Duration::from_secs(1);

/// WP-10-5：主循环本次该等多久——等到下一条定时记录到期，最多
/// [`OUTBOX_TICK_MAX`]。
pub(super) fn next_outbox_wait(cache: &CacheStore) -> Duration {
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
#[allow(clippy::too_many_arguments)]
pub(super) async fn deliver_due_outbox_tick(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    outbox_slots: &SlotLocks,
    tasks: &TaskRegistry,
    background: Option<&BackgroundTasks>,
    outbox_pgp_overrides: Option<&OutboxPgpOverrides>,
    outbox_pgp_passphrases: Option<&OutboxPgpPassphrases>,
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
        outbox_pgp_overrides,
        outbox_pgp_passphrases,
        evt_tx,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn deliver_due_outbox(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    accounts: &[AccountConfig],
    outbox_slots: &SlotLocks,
    tasks: &TaskRegistry,
    background: Option<&BackgroundTasks>,
    outbox_pgp_overrides: Option<&OutboxPgpOverrides>,
    outbox_pgp_passphrases: Option<&OutboxPgpPassphrases>,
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
        let overrides = outbox_pgp_overrides.cloned();
        let passphrases = outbox_pgp_passphrases.cloned();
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
                overrides.as_ref(),
                passphrases.as_ref(),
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
pub(super) async fn answer_read_receipt(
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
    let mdn = build_receipt_mdn_raw(&from, &detail.subject, &request, automatic);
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
        AuthBackend::Jmap => match load_jmap_session_and_auth(data_dir, &account, false).await {
            Ok((session, auth)) => {
                let subject = format!("已读回执：{}", detail.subject);
                let to = request.to.clone();
                let from_cl = from.clone();
                let body = format!("收件人 {from_cl} 已阅读邮件「{}」。", detail.subject);
                tokio::task::spawn_blocking(move || {
                    submit_jmap_message_blocking(
                        &session,
                        &auth,
                        &from_cl,
                        &to,
                        "",
                        "",
                        "",
                        &subject,
                        &body,
                        None,
                        &[],
                        &[],
                    )
                })
                .await
                .unwrap_or_else(|e| SendOutcome::Uncertain(format!("JMAP 回执发送任务异常: {e}")))
            }
            Err(e) => SendOutcome::Failed(e),
        },
        AuthBackend::Password | AuthBackend::Pop3Smtp => {
            match load_account_secrets_async(data_dir, &account).await {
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
                    let smtp_acc = effective_smtp_account(&account);
                    smtp_client::send_raw_message(&smtp_acc, smtp_pwd, &from, &request.to, &raw)
                        .await
                }
                Err(e) => SendOutcome::Failed(e),
            }
        }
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

fn take_outbox_passphrase(
    outbox_pgp_passphrases: Option<&OutboxPgpPassphrases>,
    outbox_id: u32,
) -> Option<crate::pgp::TransientPassphrase> {
    outbox_pgp_passphrases.and_then(|map| map.lock().ok().and_then(|mut g| g.remove(&outbox_id)))
}

/// 自动投递路径（SendDraft 立即发送 / 启动恢复 / 重新启用账号续发）：
/// 仅领取仍处于 Queued 且已到期的记录，已被领取或未到期则静默跳过。
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_outbox_item(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account_id: u32,
    outbox_id: u32,
    background: Option<&BackgroundTasks>,
    outbox_pgp_overrides: Option<&OutboxPgpOverrides>,
    outbox_pgp_passphrases: Option<&OutboxPgpPassphrases>,
    evt_tx: &EventSender,
) {
    let now = chrono::Utc::now().timestamp();
    let item = match cache
        .run(move |c| c.claim_outbox_for_delivery(outbox_id, now))
        .await
    {
        Ok(Some(item)) => item,
        Ok(None) => {
            let _ = take_outbox_passphrase(outbox_pgp_passphrases, outbox_id);
            return;
        }
        Err(e) => {
            let _ = take_outbox_passphrase(outbox_pgp_passphrases, outbox_id);
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
            return;
        }
    };
    deliver_outbox_item(
        data_dir,
        cache,
        tokens,
        account_id,
        outbox_id,
        item,
        background,
        outbox_pgp_overrides,
        outbox_pgp_passphrases,
        evt_tx,
    )
    .await;
}

/// 用户显式触发路径（手动重发 / 撤销倒计时到期的立即发送）：
/// Queued / Failed 均可领取，绕过到期检查。
#[allow(clippy::too_many_arguments)]
pub(super) async fn retry_outbox_item(
    data_dir: &Path,
    cache: &CacheHandle,
    tokens: &SharedTokenCache,
    account_id: u32,
    outbox_id: u32,
    background: Option<&BackgroundTasks>,
    outbox_pgp_overrides: Option<&OutboxPgpOverrides>,
    outbox_pgp_passphrases: Option<&OutboxPgpPassphrases>,
    evt_tx: &EventSender,
) {
    match load_account_config_async(data_dir, account_id).await {
        Ok(account) if account.enabled => {}
        Ok(_) => {
            let _ = take_outbox_passphrase(outbox_pgp_passphrases, outbox_id);
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: "账号已停用，无法重试发送".to_string(),
            });
            return;
        }
        Err(e) => {
            let _ = take_outbox_passphrase(outbox_pgp_passphrases, outbox_id);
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
        Ok(None) => {
            let _ = take_outbox_passphrase(outbox_pgp_passphrases, outbox_id);
            return;
        }
        Err(e) => {
            let _ = take_outbox_passphrase(outbox_pgp_passphrases, outbox_id);
            let _ = evt_tx.send(WorkerEvent::Error {
                account_id: Some(account_id),
                message: e,
            });
            return;
        }
    };
    deliver_outbox_item(
        data_dir,
        cache,
        tokens,
        account_id,
        outbox_id,
        item,
        background,
        outbox_pgp_overrides,
        outbox_pgp_passphrases,
        evt_tx,
    )
    .await;
}

pub(super) fn resolve_send_due_ts(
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

pub(super) fn handle_undo_outbox_item(
    cache: &mut CacheStore,
    account_id: u32,
    outbox_id: u32,
    token: u64,
    outbox_pgp_overrides: Option<&OutboxPgpOverrides>,
    outbox_pgp_passphrases: Option<&OutboxPgpPassphrases>,
    evt_tx: &EventSender,
) {
    let result = match cache.restore_outbox_to_draft(account_id, outbox_id) {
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
    if success {
        if let Some(map) = outbox_pgp_overrides {
            if let Ok(mut g) = map.lock() {
                g.remove(&outbox_id);
            }
        }
        let _ = take_outbox_passphrase(outbox_pgp_passphrases, outbox_id);
    }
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
pub(super) fn resolve_imap_sent_append_target(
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
    outbox_pgp_overrides: Option<&OutboxPgpOverrides>,
    outbox_pgp_passphrases: Option<&OutboxPgpPassphrases>,
    evt_tx: &EventSender,
) {
    // 一次性取出瞬时口令（随本函数结束自然 Drop 擦零，绝不落盘或留存）。
    let pgp_passphrase = take_outbox_passphrase(outbox_pgp_passphrases, outbox_id);
    let pgp_override = outbox_pgp_overrides
        .and_then(|map| map.lock().ok().and_then(|g| g.get(&outbox_id).copied()))
        .unwrap_or_default();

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
            crate::pgp::plan_outbound_with_override(&prefs, &from_email, &recipients, pgp_override)
        })
        .await
        .unwrap_or_else(|e| Err(format!("OpenPGP 准备任务异常: {e}")))
    };

    let pgp_warning = pgp_preparation
        .as_ref()
        .ok()
        .filter(|prep| prep.downgraded)
        .and_then(|prep| prep.note.clone());

    let (outcome, sent_raw_rfc822, imap_password_for_sent) = match account.auth_backend {
        AuthBackend::MicrosoftGraphOAuth2 => {
            // Exchange Online 会在投递前把 Graph Raw MIME 的 `multipart/encrypted` 改写为
            // `multipart/mixed` 空正文加两个附件；因此触发 OpenPGP 计划时改用纯文本内联 PGP
            // 通过 Graph JSON 接口发送（加密时附件同步加密为 `.pgp` 后作为普通附件发送）。
            match pgp_preparation {
                Err(e) => (SendOutcome::Failed(e), None, None),
                Ok(prep)
                    if !item.from_addr.trim().is_empty()
                        && crate::pgp::extract_email_address(&item.from_addr).is_none_or(
                            |addr| !addr.eq_ignore_ascii_case(account.email.trim()),
                        ) =>
                {
                    let _ = prep;
                    (
                        SendOutcome::Failed(
                            "Microsoft Graph 账号暂不支持切换发信别名（将由主账号发信）"
                                .to_string(),
                        ),
                        None,
                        None,
                    )
                }
                Ok(prep) => match prep.plan {
                    Some(plan) => {
                        let body = crate::markup::resolve_delivery_plain_text(
                            &item.body_text,
                            item.body_html.as_deref(),
                        );
                        let atts = item.attachment_paths.clone();
                        let is_encrypt = !plan.encrypt_to.is_empty();
                        let pw_for_graph = pgp_passphrase.clone();
                        let sealed_res = tokio::task::spawn_blocking(move || {
                            let pw_ref = pw_for_graph
                                .as_ref()
                                .map(crate::pgp::TransientPassphrase::as_str);
                            let inline_body =
                                crate::pgp::seal_inline_text_with_passphrase(&body, &plan, pw_ref)?;
                            let mut raw_attachments = Vec::new();
                            if is_encrypt {
                                for path_str in &atts {
                                    let path = Path::new(path_str);
                                    let name = path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("attachment.bin");
                                    let bytes = std::fs::read(path).map_err(|e| {
                                        format!("读取附件失败 ({}): {e}", path.display())
                                    })?;
                                    let encrypted =
                                        crate::pgp::encrypt_bytes_for_plan_with_passphrase(
                                            &bytes, &plan, pw_ref,
                                        )?;
                                    raw_attachments.push(graph_client::GraphRawAttachment {
                                        filename: format!("{name}.pgp"),
                                        bytes: encrypted,
                                    });
                                }
                            }
                            Ok::<_, String>((inline_body, raw_attachments))
                        })
                        .await
                        .unwrap_or_else(|e| Err(format!("OpenPGP 任务异常: {e}")));
                        match sealed_res {
                            Err(e) => (SendOutcome::Failed(e), None, None),
                            Ok((inline_body, raw_attachments)) => {
                                match ensure_graph_token(tokens, &account).await {
                                    Ok(token) => {
                                        let to_addr = item.to_addr.clone();
                                        let cc_addrs = item.cc_addr.clone();
                                        let bcc_addrs = item.bcc_addr.clone();
                                        let reply_to = item.reply_to.clone();
                                        let subject = item.subject.clone();
                                        let plain_atts = if is_encrypt {
                                            Vec::new()
                                        } else {
                                            item.attachment_paths.clone()
                                        };
                                        let out = tokio::task::spawn_blocking(move || {
                                            graph_client::send_message_with_raw_attachments(
                                                &token,
                                                &to_addr,
                                                &cc_addrs,
                                                &bcc_addrs,
                                                (!reply_to.trim().is_empty())
                                                    .then_some(reply_to.as_str()),
                                                &subject,
                                                &inline_body,
                                                None,
                                                &plain_atts,
                                                &raw_attachments,
                                            )
                                        })
                                        .await
                                        .unwrap_or_else(|e| {
                                            SendOutcome::Uncertain(format!(
                                                "Graph 发信任务异常: {e}"
                                            ))
                                        });
                                        (out, None, None)
                                    }
                                    Err(e) => (SendOutcome::Failed(e), None, None),
                                }
                            }
                        }
                    }
                    None => match ensure_graph_token(tokens, &account).await {
                        Ok(token) => {
                            let to_addr = item.to_addr.clone();
                            let cc_addrs = item.cc_addr.clone();
                            let bcc_addrs = item.bcc_addr.clone();
                            let reply_to = item.reply_to.clone();
                            let subject = item.subject.clone();
                            let body = crate::markup::resolve_delivery_plain_text(
                                &item.body_text,
                                item.body_html.as_deref(),
                            );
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
                            .unwrap_or_else(|e| {
                                SendOutcome::Uncertain(format!("Graph 发信任务异常: {e}"))
                            });
                            (out, None, None)
                        }
                        Err(e) => (SendOutcome::Failed(e), None, None),
                    },
                },
            }
        }
        AuthBackend::Jmap => match pgp_preparation {
            Err(e) => (SendOutcome::Failed(e), None, None),
            Ok(prep) => match load_jmap_session_and_auth(data_dir, &account, false).await {
                Ok((session, auth)) => {
                    let from_raw = if item.from_addr.trim().is_empty() {
                        if account.display_name.trim().is_empty() {
                            account.email.clone()
                        } else {
                            format!("{} <{}>", account.display_name.trim(), account.email.trim())
                        }
                    } else {
                        item.from_addr.clone()
                    };
                    let out = match prep.plan {
                        Some(plan) => {
                            let body = crate::markup::resolve_delivery_plain_text(
                                &item.body_text,
                                item.body_html.as_deref(),
                            );
                            let atts = item.attachment_paths.clone();
                            let is_encrypt = !plan.encrypt_to.is_empty();
                            let pw_for_jmap = pgp_passphrase.clone();
                            let sealed_res = tokio::task::spawn_blocking(move || {
                                let pw_ref = pw_for_jmap
                                    .as_ref()
                                    .map(crate::pgp::TransientPassphrase::as_str);
                                let inline_body = crate::pgp::seal_inline_text_with_passphrase(
                                    &body, &plan, pw_ref,
                                )?;
                                let mut raw_attachments: Vec<(String, String, Vec<u8>)> =
                                    Vec::new();
                                if is_encrypt {
                                    for path_str in &atts {
                                        let path = Path::new(path_str);
                                        let name = path
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("attachment.bin");
                                        let bytes = std::fs::read(path).map_err(|e| {
                                            format!("读取附件失败 ({}): {e}", path.display())
                                        })?;
                                        let encrypted =
                                            crate::pgp::encrypt_bytes_for_plan_with_passphrase(
                                                &bytes, &plan, pw_ref,
                                            )?;
                                        raw_attachments.push((
                                            format!("{name}.pgp"),
                                            "application/pgp-encrypted".to_string(),
                                            encrypted,
                                        ));
                                    }
                                }
                                Ok::<_, String>((inline_body, raw_attachments))
                            })
                            .await
                            .unwrap_or_else(|e| Err(format!("OpenPGP 任务异常: {e}")));
                            match sealed_res {
                                Err(e) => SendOutcome::Failed(e),
                                Ok((inline_body, raw_attachments)) => {
                                    let to_addr = item.to_addr.clone();
                                    let cc_addr = item.cc_addr.clone();
                                    let bcc_addr = item.bcc_addr.clone();
                                    let reply_to = item.reply_to.clone();
                                    let subject = item.subject.clone();
                                    let plain_atts = if is_encrypt {
                                        Vec::new()
                                    } else {
                                        item.attachment_paths.clone()
                                    };
                                    tokio::task::spawn_blocking(move || {
                                        submit_jmap_message_blocking(
                                            &session,
                                            &auth,
                                            &from_raw,
                                            &to_addr,
                                            &cc_addr,
                                            &bcc_addr,
                                            &reply_to,
                                            &subject,
                                            &inline_body,
                                            None,
                                            &plain_atts,
                                            &raw_attachments,
                                        )
                                    })
                                    .await
                                    .unwrap_or_else(|e| {
                                        SendOutcome::Uncertain(format!("JMAP 发信任务异常: {e}"))
                                    })
                                }
                            }
                        }
                        None => {
                            let to_addr = item.to_addr.clone();
                            let cc_addr = item.cc_addr.clone();
                            let bcc_addr = item.bcc_addr.clone();
                            let reply_to = item.reply_to.clone();
                            let subject = item.subject.clone();
                            let body = crate::markup::resolve_delivery_plain_text(
                                &item.body_text,
                                item.body_html.as_deref(),
                            );
                            let body_html = item.body_html.clone();
                            let atts = item.attachment_paths.clone();
                            tokio::task::spawn_blocking(move || {
                                submit_jmap_message_blocking(
                                    &session,
                                    &auth,
                                    &from_raw,
                                    &to_addr,
                                    &cc_addr,
                                    &bcc_addr,
                                    &reply_to,
                                    &subject,
                                    &body,
                                    body_html.as_deref(),
                                    &atts,
                                    &[],
                                )
                            })
                            .await
                            .unwrap_or_else(|e| {
                                SendOutcome::Uncertain(format!("JMAP 发信任务异常: {e}"))
                            })
                        }
                    };
                    (out, None, None)
                }
                Err(e) => (SendOutcome::Failed(e), None, None),
            },
        },
        AuthBackend::Password | AuthBackend::Pop3Smtp => match pgp_preparation {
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
                    let smtp_acc = effective_smtp_account(&account);
                    let plain_body = crate::markup::resolve_delivery_plain_text(
                        &item.body_text,
                        item.body_html.as_deref(),
                    );
                    let (out, raw) = smtp_client::send_message_with_raw_and_passphrase(
                        &smtp_acc,
                        smtp_pwd,
                        &item.to_addr,
                        &item.cc_addr,
                        &item.bcc_addr,
                        &item.subject,
                        &plain_body,
                        &item.in_reply_to,
                        &item.from_addr,
                        &item.reply_to,
                        item.body_html.as_deref(),
                        &item.attachment_paths,
                        prep.plan,
                        pgp_passphrase
                            .as_ref()
                            .map(crate::pgp::TransientPassphrase::as_str),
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
            if let Some(map) = outbox_pgp_overrides {
                if let Ok(mut g) = map.lock() {
                    g.remove(&outbox_id);
                }
            }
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
                pgp_warning,
            });
            // 移植方案阶段 2：服务器确认接收后，保存已发副本属于独立操作；
            // 若 `server_saves_sent` 为 true（Gmail/Outlook/iCloud 等）则跳过 APPEND 避免重复；
            // 若 APPEND 失败发独立的副本失败事件，绝不将已发邮件标记为失败或重发。
            let mut appended_path: Option<String> = None;
            let mut append_failed = false;
            if account.auth_backend == AuthBackend::Pop3Smtp {
                if !account.special_folders.server_saves_sent {
                    if let Some(raw) = sent_raw_rfc822.as_deref() {
                        let now_ts = chrono::Utc::now().timestamp().max(1);
                        let save_res = match parse_rfc822_for_local_cache(
                            raw,
                            &[],
                            false,
                            now_ts,
                            false,
                        )
                        .await
                        {
                            Ok((header, body)) => {
                                let acc_cl = account.clone();
                                cache
                                    .run(move |c| {
                                        let current_folders =
                                            c.ensure_pop3_standard_folders(account_id)?;
                                        let (sent_fid, _) = resolve_account_role_folder(
                                            &acc_cl,
                                            &current_folders,
                                            Some(UnifiedView::Sent),
                                        )
                                        .ok_or_else(|| "未找到本地已发送文件夹".to_string())?;
                                        c.save_local_sent_message(
                                            account_id, sent_fid, header, &body, now_ts,
                                        )?;
                                        c.list_folders(account_id)
                                    })
                                    .await
                            }
                            Err(e) => Err(e),
                        };
                        match save_res {
                            Ok(updated_folders) => {
                                let _ = evt_tx.send(WorkerEvent::FoldersLoaded {
                                    account_id,
                                    folders: updated_folders,
                                });
                            }
                            Err(e) => {
                                let _ = evt_tx.send(WorkerEvent::SentCopySaveFailed {
                                    account_id,
                                    outbox_id,
                                    subject: item.subject,
                                    message: e,
                                });
                            }
                        }
                    }
                }
            } else {
                if let (Some(raw), Some(imap_pwd)) = (sent_raw_rfc822, imap_password_for_sent) {
                    if let Some(sent_path) =
                        resolve_imap_sent_append_target(&account, discovered_sent)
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
                                resolve_account_role_folder(
                                    &account,
                                    &folders,
                                    Some(UnifiedView::Sent),
                                )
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

fn build_receipt_mdn_raw(
    from: &str,
    original_subject: &str,
    request: &crate::receipt::ReceiptRequest,
    automatic: bool,
) -> String {
    let trimmed = original_subject.trim();
    let subject = if trimmed.is_empty() {
        "已读回执"
    } else {
        trimmed
    };
    crate::receipt::build_mdn_raw(from, subject, request, automatic)
}

fn parse_jmap_addresses(raw: &str, label: &str) -> Result<Vec<jmap::JmapEmailAddress>, String> {
    let mut out = Vec::new();
    for part in smtp_client::split_address_list(raw) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mailbox: lettre::message::Mailbox = trimmed
            .parse()
            .map_err(|e| format!("{label}地址格式无效 ({trimmed}): {e}"))?;
        out.push(jmap::JmapEmailAddress {
            name: mailbox.name,
            email: mailbox.email.to_string(),
        });
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn submit_jmap_message_blocking(
    session: &jmap::JmapSession,
    auth: &str,
    from_raw: &str,
    to_raw: &str,
    cc_raw: &str,
    bcc_raw: &str,
    reply_to_raw: &str,
    subject: &str,
    text_body: &str,
    html_body: Option<&str>,
    attachment_paths: &[String],
    raw_attachments: &[(String, String, Vec<u8>)],
) -> SendOutcome {
    let from = match parse_jmap_addresses(from_raw, "发件人") {
        Ok(list) if !list.is_empty() => list,
        Ok(_) => return SendOutcome::Failed("发件人地址不能为空".to_string()),
        Err(e) => return SendOutcome::Failed(e),
    };
    let to = match parse_jmap_addresses(to_raw, "收件人") {
        Ok(list) => list,
        Err(e) => return SendOutcome::Failed(e),
    };
    let cc = match parse_jmap_addresses(cc_raw, "抄送") {
        Ok(list) => list,
        Err(e) => return SendOutcome::Failed(e),
    };
    let bcc = match parse_jmap_addresses(bcc_raw, "密送") {
        Ok(list) => list,
        Err(e) => return SendOutcome::Failed(e),
    };
    let reply_to = match parse_jmap_addresses(reply_to_raw, "回复") {
        Ok(list) => list,
        Err(e) => return SendOutcome::Failed(e),
    };
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return SendOutcome::Failed("收件人不能为空".to_string());
    }

    let mailboxes = match jmap::get_mailboxes(session, auth) {
        Ok(mbs) => mbs,
        Err(e) => return SendOutcome::Failed(e),
    };
    let find_role = |role_name: &str| -> Option<String> {
        mailboxes
            .iter()
            .find(|m| {
                m.role
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case(role_name))
            })
            .map(|m| m.id.clone())
    };
    let sent_mailbox_id = find_role("sent");
    let drafts_mailbox_id = find_role("drafts");
    let Some(mailbox_id) = drafts_mailbox_id
        .or_else(|| sent_mailbox_id.clone())
        .or_else(|| mailboxes.first().map(|m| m.id.clone()))
    else {
        return SendOutcome::Failed("JMAP 账号未发现可用邮箱文件夹".to_string());
    };

    let identity_id = jmap::get_identities(session, auth).ok().and_then(|ids| {
        let sender_email = &from[0].email;
        ids.iter()
            .find(|id| id.email.eq_ignore_ascii_case(sender_email))
            .or_else(|| ids.first())
            .map(|id| id.id.clone())
    });

    let mut uploaded = Vec::with_capacity(attachment_paths.len() + raw_attachments.len());
    for path_str in attachment_paths {
        let path = Path::new(path_str);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment.bin")
            .to_string();
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                return SendOutcome::Failed(format!("读取附件失败 ({}): {e}", path.display()))
            }
        };
        let mime = jmap::guess_mime_type(path).to_string();
        let res = match jmap::upload_blob(session, auth, &mime, &bytes) {
            Ok(r) => r,
            Err(e) => return SendOutcome::Failed(e),
        };
        uploaded.push(jmap::JmapOutgoingAttachment {
            blob_id: res.blob_id,
            mime_type: mime,
            name,
            disposition: Some("attachment".to_string()),
        });
    }
    for (name, mime, bytes) in raw_attachments {
        let res = match jmap::upload_blob(session, auth, mime, bytes) {
            Ok(r) => r,
            Err(e) => return SendOutcome::Failed(e),
        };
        uploaded.push(jmap::JmapOutgoingAttachment {
            blob_id: res.blob_id,
            mime_type: mime.clone(),
            name: name.clone(),
            disposition: Some("attachment".to_string()),
        });
    }

    let req = jmap::JmapSubmitEmailRequest {
        mailbox_id,
        sent_mailbox_id,
        identity_id,
        from,
        to,
        cc,
        bcc,
        reply_to,
        subject: subject.to_string(),
        text_body: text_body.to_string(),
        html_body: html_body.map(str::to_string),
        attachments: uploaded,
    };
    match jmap::submit_email(session, auth, &req) {
        Ok(_) => SendOutcome::Accepted,
        Err(e) => SendOutcome::Failed(e),
    }
}

#[cfg(test)]
mod tests {
    use super::build_receipt_mdn_raw;
    use crate::receipt::ReceiptRequest;
    use mail_parser::MessageParser;

    #[test]
    fn receipt_mdn_subject_has_single_read_prefix() {
        let req = ReceiptRequest {
            to: "ann@example.org".to_string(),
            matches_return_path: true,
            original_recipient: String::new(),
            message_id: "msg-1@example.org".to_string(),
        };

        let mdn = build_receipt_mdn_raw("bob@example.com", "测试主题", &req, false);
        let parsed = MessageParser::default()
            .parse(mdn.as_bytes())
            .expect("mdn parses");
        assert_eq!(parsed.subject(), Some("Read: 测试主题"));

        let empty_mdn = build_receipt_mdn_raw("bob@example.com", "   ", &req, true);
        let empty_parsed = MessageParser::default()
            .parse(empty_mdn.as_bytes())
            .expect("empty subject mdn parses");
        assert_eq!(empty_parsed.subject(), Some("Read: 已读回执"));
    }
}
