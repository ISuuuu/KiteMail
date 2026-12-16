use futures::StreamExt;

use super::connect::{connect_imap, imap_timeout, imap_timeout_with, verify_uid_validity};
use super::session::{imap_session_timeout, ReusableImapSession, SessionOpError};
use super::sync::escape_imap_search_arg;
use super::{BODY_FETCH_TIMEOUT, IO_TIMEOUT};
use crate::config::AccountConfig;

/// Add or remove `\Seen` or `\Flagged` on the server for `uid`.
pub async fn set_flag(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    flag: &str,
    add: bool,
    expected_uid_validity: Option<u32>,
) -> Result<(), String> {
    let mut session = ReusableImapSession::new(account.clone(), password.to_string());
    let res = session
        .set_flag(folder_path, uid, flag, add, expected_uid_validity)
        .await;
    session.close().await;
    res
}

/// Batch-mark every message in `folder_path` as `\Seen` on the server:
/// `UID SEARCH ALL` gathers the full uid set, then chunked
/// `UID STORE +FLAGS.SILENT (\Seen)` keeps each command line short.
pub async fn mark_folder_all_read(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    let uids_set = imap_timeout("搜索邮件 UID", session.uid_search("ALL")).await?;
    let mut uids: Vec<u32> = uids_set.into_iter().collect();
    uids.sort_unstable();
    for chunk in uids.chunks(500) {
        let set = chunk
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",");
        imap_timeout("批量标记已读", async {
            let mut stores = session
                .uid_store(&set, "+FLAGS.SILENT (\\Seen)")
                .await
                .map_err(|e| format!("{e}"))?;
            while stores.next().await.is_some() {}
            Ok::<(), String>(())
        })
        .await?;
    }
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

/// Empty `folder_path` on the server (Trash / Junk): every message is marked
/// `\Deleted` via chunked `UID STORE`, then one `EXPUNGE` removes them all.
pub async fn empty_folder(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    let uids_set = imap_timeout("搜索邮件 UID", session.uid_search("ALL")).await?;
    let mut uids: Vec<u32> = uids_set.into_iter().collect();
    uids.sort_unstable();
    for chunk in uids.chunks(500) {
        let set = chunk
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",");
        imap_timeout("批量标记删除", async {
            let mut stores = session
                .uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
                .await
                .map_err(|e| format!("{e}"))?;
            while stores.next().await.is_some() {}
            Ok::<(), String>(())
        })
        .await?;
    }
    if !uids.is_empty() {
        imap_timeout("执行 EXPUNGE", async {
            let mut expunged =
                std::pin::pin!(session.expunge().await.map_err(|e| format!("{e}"))?);
            while expunged.as_mut().next().await.is_some() {}
            Ok::<(), String>(())
        })
        .await?;
    }
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

pub(super) fn supports_imap_move<'a>(atoms: impl Iterator<Item = &'a str>) -> bool {
    atoms
        .into_iter()
        .any(|s| s.eq_ignore_ascii_case("MOVE") || s.eq_ignore_ascii_case("IMAP4rev2"))
}

pub(super) fn quote_imap_mailbox(name: &str) -> Result<String, String> {
    if name.contains(['\r', '\n']) {
        return Err("目标文件夹路径包含非法换行符".to_string());
    }
    Ok(format!(
        "\"{}\"",
        name.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

pub(super) async fn move_selected_uid<T>(
    session: &mut async_imap::Session<T>,
    uid: u32,
    dest_folder: &str,
) -> Result<(), String>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let caps = imap_timeout("读取 IMAP 能力", session.capabilities()).await?;
    let has_move = supports_imap_move(caps.iter().filter_map(|cap| match cap {
        async_imap::types::Capability::Atom(atom) => Some(atom.as_str()),
        _ => None,
    }));
    if has_move {
        imap_timeout(
            &format!("移动邮件到 {dest_folder}"),
            session.uid_mv(uid.to_string(), dest_folder),
        )
        .await
    } else {
        let has_targeted_expunge =
            supports_targeted_expunge(caps.iter().filter_map(|cap| match cap {
                async_imap::types::Capability::Atom(atom) => Some(atom.as_str()),
                _ => None,
            }));
        if !has_targeted_expunge {
            return Err("服务器不支持 MOVE 或 UIDPLUS，无法安全移动邮件".to_string());
        }
        let quoted_dest = quote_imap_mailbox(dest_folder)?;
        imap_timeout(
            &format!("复制邮件到 {dest_folder}"),
            session.uid_copy(uid.to_string(), &quoted_dest),
        )
        .await?;
        expunge_selected_uid(session, uid).await
    }
}

/// Move a message to another mailbox via `UID MOVE` (RFC 6851), falling back to
/// `UID COPY` + `UID STORE +FLAGS (\Deleted)` + `UID EXPUNGE` when `MOVE` is absent.
pub async fn move_message(
    account: &AccountConfig,
    password: &str,
    src_folder: &str,
    uid: u32,
    dest_folder: &str,
    expected_uid_validity: Option<u32>,
) -> Result<(), String> {
    let mut session = ReusableImapSession::new(account.clone(), password.to_string());
    let res = session
        .move_message(src_folder, uid, dest_folder, expected_uid_validity)
        .await;
    session.close().await;
    res
}

/// F-3 撤销：在 `current_folder` 中按 RFC Message-ID 头检索邮件并移回
/// `original_folder`（移动 / 删除后的邮件已不在本地缓存，需服务端检索定位）。
pub async fn undo_move_by_message_id(
    account: &AccountConfig,
    password: &str,
    current_folder: &str,
    rfc_message_id: &str,
    original_folder: &str,
) -> Result<(), String> {
    let id = rfc_message_id.trim();
    if id.is_empty() {
        return Err("缺少 Message-ID，无法撤销移动".to_string());
    }
    let mut session = connect_imap(account, password).await?;
    imap_timeout(
        &format!("打开文件夹 {current_folder}"),
        session.select(current_folder),
    )
    .await?;
    let query = format!("HEADER Message-ID \"{}\"", escape_imap_search_arg(id));
    let uids = imap_timeout("检索邮件 Message-ID", session.uid_search(&query)).await?;
    // 多个命中时取最新（最大 UID），避免旧副本干扰。
    let uid = uids
        .into_iter()
        .max()
        .ok_or_else(|| "在当前文件夹中未找到该邮件，无法撤销移动".to_string())?;
    move_selected_uid(&mut session, uid, original_folder).await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

pub(super) fn supports_targeted_expunge<'a>(atoms: impl Iterator<Item = &'a str>) -> bool {
    atoms
        .into_iter()
        .any(|s| s.eq_ignore_ascii_case("UIDPLUS") || s.eq_ignore_ascii_case("IMAP4rev2"))
}

async fn require_targeted_expunge<T>(session: &mut async_imap::Session<T>) -> Result<(), String>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let caps = imap_timeout("读取 IMAP 能力", session.capabilities()).await?;
    let atoms = caps.iter().filter_map(|cap| match cap {
        async_imap::types::Capability::Atom(atom) => Some(atom.as_str()),
        _ => None,
    });
    if supports_targeted_expunge(atoms) {
        Ok(())
    } else {
        Err("服务器不支持按 UID 清除单封邮件，操作已取消".to_string())
    }
}

pub(super) async fn expunge_selected_uid_set<T>(
    session: &mut async_imap::Session<T>,
    uid_set: &str,
) -> Result<(), SessionOpError>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    imap_session_timeout(
        "标记邮件删除",
        session.run_command_and_check_ok(format!("UID STORE {uid_set} +FLAGS.SILENT (\\Deleted)")),
    )
    .await?;
    imap_session_timeout(
        "清除指定邮件",
        session.run_command_and_check_ok(format!("UID EXPUNGE {uid_set}")),
    )
    .await
}

pub(super) async fn expunge_selected_uid<T>(
    session: &mut async_imap::Session<T>,
    uid: u32,
) -> Result<(), String>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    expunge_selected_uid_set(session, &uid.to_string())
        .await
        .map_err(SessionOpError::into_string)
}

/// Permanently delete one message when the server has no dedicated trash folder.
pub async fn delete_message(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    expected_uid_validity: Option<u32>,
) -> Result<(), String> {
    let mut session = ReusableImapSession::new(account.clone(), password.to_string());
    let res = session
        .delete_message(folder_path, uid, expected_uid_validity)
        .await;
    session.close().await;
    res
}

/// 自动清空（审计第 5 项）用的精确 UID 清除。
///
/// 只在 `folder_path` 里按本地基于「移入文件夹时间」算出的超期 UID 动手：
/// 1. 核对目标文件夹的 `UIDVALIDITY` 与本地缓存一致（若已变更则中止本轮，防止 UID 纪元错位误删）；
/// 2. 对目标 UID 分批打 `\Deleted`，再用 `UID EXPUNGE <集合>` 只清除这一批。
///
/// 因此本文件夹里早已带 `\Deleted` 的无关邮件、以及别的文件夹里的邮件都不会被顺带
/// 清掉；服务器不支持 UIDPLUS / IMAP4rev2 时直接返回错误（调用方保留本地记录），
/// 绝不退化成整箱 `EXPUNGE`。返回值是 `(服务端确认清除的 UID, 中途或前置步骤失败信息)`，
/// 即使后续批次失败，前面已确认清除的 UID 仍会返回给调用方清理本地缓存。
pub async fn delete_uids_in_folder(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    expected_uid_validity: u32,
    uids: &[u32],
) -> (Vec<u32>, Option<String>) {
    if uids.is_empty() {
        return (Vec::new(), None);
    }
    let mut session = match connect_imap(account, password).await {
        Ok(s) => s,
        Err(e) => return (Vec::new(), Some(e)),
    };
    let res = delete_uids_in_session(
        &mut session,
        folder_path,
        expected_uid_validity,
        uids,
        AUTO_EMPTY_UID_BATCH,
    )
    .await;
    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;
    res
}

pub(super) async fn delete_uids_in_session<T>(
    session: &mut async_imap::Session<T>,
    folder_path: &str,
    expected_uid_validity: u32,
    uids: &[u32],
    batch_size: usize,
) -> (Vec<u32>, Option<String>)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let mut target_uids: Vec<u32> = uids.iter().copied().filter(|&u| u > 0).collect();
    target_uids.sort_unstable();
    target_uids.dedup();
    if target_uids.is_empty() {
        return (Vec::new(), None);
    }
    let mailbox = match tokio::time::timeout(IO_TIMEOUT, session.select(folder_path))
        .await
        .map_err(|_| format!("打开文件夹 {folder_path} 超时"))
        .and_then(|r| r.map_err(|e| format!("打开文件夹 {folder_path} 失败: {e}")))
    {
        Ok(m) => m,
        Err(e) => return (Vec::new(), Some(e)),
    };
    let remote_validity = mailbox.uid_validity.unwrap_or(1);
    if expected_uid_validity != 0 && remote_validity != expected_uid_validity {
        return (
            Vec::new(),
            Some(format!(
                "文件夹 {folder_path} UIDVALIDITY 已变化（本地 {expected_uid_validity}，远端 {remote_validity}），本轮取消自动清空"
            )),
        );
    }
    if let Err(e) = require_targeted_expunge(session).await {
        return (Vec::new(), Some(e));
    }
    // 一轮最多清 AUTO_EMPTY_IMAP_LIMIT 封，剩下的留给下一轮：一次账号同步不该因为它
    // 在后台占用连接太久（UID EXPUNGE 会重排整个邮箱的序号）。
    target_uids.truncate(AUTO_EMPTY_IMAP_LIMIT);
    let mut confirmed: Vec<u32> = Vec::new();
    for chunk in target_uids.chunks(batch_size.max(1)) {
        if let Err(e) = auto_empty_expunge_uids(session, chunk).await {
            return (confirmed, Some(e));
        }
        confirmed.extend_from_slice(chunk);
    }
    (confirmed, None)
}

/// [`delete_uids_in_folder`] 的单批实现：只对 `uids` 里这些 UID 打删除标志并
/// `UID EXPUNGE`，别的带 `\Deleted` 的邮件不受影响。
pub(super) async fn auto_empty_expunge_uids<T>(
    session: &mut async_imap::Session<T>,
    uids: &[u32],
) -> Result<(), String>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    if uids.is_empty() {
        return Ok(());
    }
    let set = uid_set(uids);
    tokio::time::timeout(
        IO_TIMEOUT,
        session.run_command_and_check_ok(format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)")),
    )
    .await
    .map_err(|_| "标记超期邮件删除超时".to_string())?
    .map_err(|e| format!("标记超期邮件删除失败: {e}"))?;
    tokio::time::timeout(
        IO_TIMEOUT,
        session.run_command_and_check_ok(format!("UID EXPUNGE {set}")),
    )
    .await
    .map_err(|_| "清除超期邮件超时".to_string())?
    .map_err(|e| format!("清除超期邮件失败: {e}"))
}

/// 自动清空单批 UID 的条数上限：一条 `UID STORE` / `UID EXPUNGE` 命令行不会过长。
const AUTO_EMPTY_UID_BATCH: usize = 200;

/// 一轮自动清空最多删除的邮件数（其余留给下一轮）。
const AUTO_EMPTY_IMAP_LIMIT: usize = 1000;

/// 把 UID 列表拼成 IMAP 集合（`1,2,3`）。
pub(super) fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(|uid| uid.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Append a sent RFC 822 message copy to `sent_folder_path` as an independent post-send step.
pub async fn append_sent_message(
    account: &AccountConfig,
    password: &str,
    sent_folder_path: &str,
    raw_rfc822: &[u8],
) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    tokio::time::timeout(
        IO_TIMEOUT,
        session.append(sent_folder_path, Some("(\\Seen)"), None, raw_rfc822),
    )
    .await
    .map_err(|_| format!("保存已发副本到 {sent_folder_path} 超时"))?
    .map_err(|e| format!("保存已发副本到 {sent_folder_path} 失败: {e}"))?;
    let _ = session.logout().await;
    Ok(())
}

/// Strip an attachment from message `uid` in `folder_path` on the IMAP server
/// (#289): fetches raw RFC822 + flags/internaldate, rewrites the MIME part to
/// `text/x-moz-deleted`, appends the rewritten copy, finds its new UID, and
/// expunges the original message.
pub async fn strip_imap_attachment(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    name: &str,
    size: u64,
    expected_uid_validity: Option<u32>,
) -> Result<(Option<u32>, Vec<u8>), String> {
    let mut session = connect_imap(account, password).await?;
    let mailbox = imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    verify_uid_validity(&mailbox, expected_uid_validity)?;
    let uid_next = mailbox
        .uid_next
        .ok_or_else(|| "服务器未提供 UIDNEXT，已取消剥离附件".to_string())?;
    require_targeted_expunge(&mut session).await?;

    let (raw_body, flags_str, date_str) = imap_timeout_with(
        BODY_FETCH_TIMEOUT,
        &format!("拉取原邮件 (UID {uid})"),
        async {
            let mut fetches = session
                .uid_fetch(uid.to_string(), "(UID FLAGS INTERNALDATE BODY.PEEK[])")
                .await
                .map_err(|e| format!("{e}"))?;

            let mut raw_body: Option<Vec<u8>> = None;
            let mut flags_str: Option<String> = None;
            let mut date_str: Option<String> = None;

            while let Some(fetch_res) = fetches.next().await {
                if let Ok(fetch) = fetch_res {
                    if fetch.uid == Some(uid) {
                        if let Some(body) = fetch.body() {
                            raw_body = Some(body.to_vec());
                        }
                        let kept: Vec<String> = fetch
                            .flags()
                            .filter_map(|f| match f {
                                async_imap::types::Flag::Seen => Some("\\Seen".to_string()),
                                async_imap::types::Flag::Answered => Some("\\Answered".to_string()),
                                async_imap::types::Flag::Flagged => Some("\\Flagged".to_string()),
                                async_imap::types::Flag::Draft => Some("\\Draft".to_string()),
                                async_imap::types::Flag::Custom(c) => Some(c.to_string()),
                                _ => None,
                            })
                            .collect();
                        if !kept.is_empty() {
                            flags_str = Some(format!("({})", kept.join(" ")));
                        }
                        date_str = fetch
                            .internal_date()
                            .map(|d| format!("\"{}\"", d.format("%d-%b-%Y %H:%M:%S %z")));
                    }
                }
            }
            Ok::<(Option<Vec<u8>>, Option<String>, Option<String>), String>((
                raw_body, flags_str, date_str,
            ))
        },
    )
    .await?;

    let raw = raw_body.ok_or_else(|| format!("服务器未返回 UID {uid} 的邮件内容"))?;
    let stripped = crate::strip::without_attachment(&raw, name, size, &crate::strip::note_date())
        .map_err(|e| e.text().to_string())?;

    tokio::time::timeout(
        IO_TIMEOUT,
        session.append(
            folder_path,
            flags_str.as_deref(),
            date_str.as_deref(),
            &stripped,
        ),
    )
    .await
    .map_err(|_| "上传剥离附件后的邮件副本超时".to_string())?
    .map_err(|e| format!("上传剥离附件后的邮件副本失败: {e}"))?;

    // APPEND succeeded. Only replace the local UID after identifying the exact
    // rewritten bytes among messages created since SELECT.
    let uncertain = "服务器已接收新副本，但无法确认其 UID。已保留原邮件，请刷新后检查副本。";
    let candidates = imap_timeout("查询新副本 UID", async {
        let mut sizes = session
            .uid_fetch(format!("{uid_next}:*"), "(UID RFC822.SIZE)")
            .await
            .map_err(|e| format!("{e}"))?;
        let mut candidates = Vec::new();
        while let Some(item) = sizes.next().await {
            let fetch = item.map_err(|e| format!("{e}"))?;
            if let Some(candidate) = fetch.uid.filter(|&u| u >= uid_next && u != uid) {
                if fetch.size.map(u64::from) == Some(stripped.len() as u64) {
                    candidates.push(candidate);
                }
            }
        }
        Ok::<Vec<u32>, String>(candidates)
    })
    .await
    .map_err(|_| uncertain.to_string())?;

    let mut new_uid = None;
    for candidate in candidates {
        let matched = imap_timeout_with(BODY_FETCH_TIMEOUT, "校验新副本内容", async {
            let mut bodies = session
                .uid_fetch(candidate.to_string(), "(UID BODY.PEEK[])")
                .await
                .map_err(|e| format!("{e}"))?;
            let mut found = false;
            while let Some(item) = bodies.next().await {
                let fetch = item.map_err(|e| format!("{e}"))?;
                if fetch.uid == Some(candidate) && fetch.body() == Some(stripped.as_slice()) {
                    if found {
                        return Err("duplicate".to_string());
                    }
                    found = true;
                }
            }
            Ok::<bool, String>(found)
        })
        .await
        .map_err(|_| uncertain.to_string())?;
        if matched && new_uid.replace(candidate).is_some() {
            return Err(uncertain.to_string());
        }
    }
    if new_uid.is_none() {
        return Err(uncertain.to_string());
    }
    expunge_selected_uid(&mut session, uid).await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok((new_uid, stripped))
}
