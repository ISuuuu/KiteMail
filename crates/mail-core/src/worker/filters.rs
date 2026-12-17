use super::*;

use super::actions::{move_message_inner, MoveTarget};
use super::send::start_filter_forward;
use super::sync::resolve_account_role_folder;

pub(super) async fn handle_sweep_blocked_senders(ctx: &WorkerContext) {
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

pub(super) async fn handle_run_filter_rules(ctx: &WorkerContext, folder_ids: Vec<u32>) {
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

/// 文件夹名 / 路径是否即账号收件箱（与同步入口的收件箱判定保持一致）。
pub(super) fn is_inbox_folder(folder_path: &str, folder_name: &str) -> bool {
    folder_path.eq_ignore_ascii_case("INBOX")
        || folder_name.eq_ignore_ascii_case("INBOX")
        || folder_name == "收件箱"
}

/// 屏蔽名单移动计划载荷（单独成结构体并用 `Box` 包装以压低 `BlockedSweepPlan` 体积）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BlockedSweepMove {
    pub(super) trash_path: String,
    pub(super) message_ids: Vec<u32>,
}

/// 屏蔽名单存量扫描的处理计划（纯决策部分，便于单测）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BlockedSweepPlan {
    /// 名单为空，或本文件夹内没有命中邮件。
    Nothing,
    /// 把命中的缓存邮件移入账号有效废纸篓。
    Move(Box<BlockedSweepMove>),
    /// 有命中但取不到有效废纸篓：保留源邮件并按错误反馈。
    NoTrash { matched: usize },
}

/// 依据屏蔽名单、账号有效废纸篓角色与缓存候选，决定本文件夹要移动哪些邮件。
/// 匹配语义复用 [`AppPreferences::is_sender_blocked`]（精确邮箱 / 父域 / 子域）。
pub(super) fn plan_blocked_sender_sweep(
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
pub(super) struct BlockedSweepOutcome {
    pub(super) scanned: usize,
    pub(super) matched: usize,
    pub(super) moved: usize,
    pub(super) failed: usize,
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
pub(super) async fn sweep_blocked_senders_in_folder_with_session(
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
pub(super) enum MessageFlagKind {
    Seen,
    Flagged,
}

/// 把一个标记推到服务端（Graph 按远端 id，IMAP 按文件夹 + UID）。
///
/// 请求处理路径把它放进异步任务后台执行；过滤规则执行则等待结果，
/// 以便按真实结果统计成功与失败。
#[allow(clippy::too_many_arguments)]
pub(super) async fn push_message_flag_to_server(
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
        AuthBackend::Jmap => {
            let Some(remote_id) = remote_id else {
                return Ok(());
            };
            let (session, auth) = load_jmap_session_and_auth(data_dir, account, false).await?;
            let update = match kind {
                MessageFlagKind::Seen => jmap::JmapEmailUpdate {
                    seen: Some(value),
                    ..Default::default()
                },
                MessageFlagKind::Flagged => jmap::JmapEmailUpdate {
                    flagged: Some(value),
                    ..Default::default()
                },
            };
            tokio::task::spawn_blocking(move || {
                let updates = HashMap::from([(remote_id, update)]);
                jmap::set_emails(&session, &auth, None, &updates, &[])
                    .and_then(|res| res.ensure_all_succeeded())
            })
            .await
            .unwrap_or_else(|e| Err(format!("JMAP 状态更新任务异常: {e}")))
        }
        AuthBackend::Pop3Smtp => Ok(()),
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
    let uses_remote_id = matches!(
        account.auth_backend,
        AuthBackend::MicrosoftGraphOAuth2 | AuthBackend::Jmap
    );
    let msg_id = row.message_id;
    let account_id = account.id;
    let fp = row.folder_path.clone();
    let (remote_id, expected_uid_validity) = cache
        .run(move |c| {
            if uses_remote_id {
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

/// 过滤规则在单个文件夹上的一次执行。
///
/// 收件箱同步只把新到邮件与待重试项交给规划器（`only_new`），手动运行则扫描
/// 文件夹内全部缓存邮件。正文条件只对已缓存的正文求值，缺正文的项进入待处理，
/// 不为求值去拉取正文。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_filter_rules_in_folder(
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
pub(super) async fn run_filter_rules_in_folder_with_session(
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
        action_steps, parse_forward_targets, plan_filter_actions_with_deferred, rule_needs_body,
        FilterCandidate, FilterOutcome, FilterPlanContext, FilterStep,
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
    let monotonic_uid = !matches!(
        account.auth_backend,
        AuthBackend::MicrosoftGraphOAuth2 | AuthBackend::Jmap
    );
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
            let planned = plan_filter_actions_with_deferred(&rule_refs, &candidate, &cx);
            if planned.has_deferred_body_rules {
                report.deferred += 1;
                still_pending.insert(pending_key);
            }
            match planned.outcome {
                FilterOutcome::Nothing | FilterOutcome::Deferred => continue,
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
pub(super) fn select_filter_candidates_with_mode<'a>(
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
pub(super) fn select_filter_candidates<'a>(
    candidates: &'a [crate::cache::FilterCandidateRow],
    state: &crate::cache::FilterFolderState,
    only_new: bool,
) -> Vec<&'a crate::cache::FilterCandidateRow> {
    select_filter_candidates_with_mode(candidates, state, only_new, true)
}

/// 下一轮的水位与待重试项（水位单调不减，待重试项只保留仍在文件夹里的键）。
pub(super) fn next_filter_folder_state_with_mode(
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
pub(super) fn next_filter_folder_state(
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

pub(super) fn reset_filter_state_on_uid_validity_change(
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
