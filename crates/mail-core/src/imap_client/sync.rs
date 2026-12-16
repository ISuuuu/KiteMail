use std::collections::HashSet;
use std::time::Duration;

use futures::StreamExt;
use mail_parser::{MessageParser, MimeHeaders};

use super::connect::{connect_imap, imap_timeout};
use super::fetch::parse_rfc822_message;
use super::{html_to_readable_text, ImapSession, IO_TIMEOUT, MAX_INITIAL_FETCH};
use crate::cache::CachedHeaderInput;
use crate::config::AccountConfig;
use crate::FetchedMessageBody;

async fn fetch_headers_for_uids(
    session: &mut ImapSession,
    target_uids: &[u32],
) -> Result<Vec<CachedHeaderInput>, String> {
    if target_uids.is_empty() {
        return Ok(Vec::new());
    }
    let uid_list = target_uids
        .iter()
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join(",");

    let headers = imap_timeout("拉取邮件头", async {
        // 完整头部用于解析字段；单独保留有限全文前缀以生成预览。
        // PEEK 不改变服务器端的已读标记。
        let mut fetches = session
            .uid_fetch(
                &uid_list,
                "(UID FLAGS BODY.PEEK[HEADER] BODY.PEEK[]<0.4096>)",
            )
            .await
            .map_err(|e| format!("拉取邮件头失败: {e}"))?;

        let parser = MessageParser::default();
        let mut headers = Vec::with_capacity(target_uids.len());

        while let Some(fetch_res) = fetches.next().await {
            let fetch = fetch_res.map_err(|e| format!("读取邮件头失败: {e}"))?;
            if fetch.header().is_none() && fetch.body().is_none() {
                continue;
            }
            let Some(uid) = fetch.uid else {
                return Err("服务器返回的邮件头缺少 UID".to_string());
            };
            let mut unread = true;
            let mut flagged = false;
            for flag in fetch.flags() {
                match flag {
                    async_imap::types::Flag::Seen => unread = false,
                    async_imap::types::Flag::Flagged => flagged = true,
                    _ => {}
                }
            }
            let raw = fetch
                .header()
                .ok_or_else(|| format!("服务器返回的邮件 {uid} 缺少头部"))?;
            let mut header = parse_header_bytes(&parser, uid, unread, flagged, raw);
            let prefix = fetch
                .body()
                .ok_or_else(|| format!("服务器返回的邮件 {uid} 缺少正文前缀"))?;
            header.preview = parse_header_bytes(&parser, uid, unread, flagged, prefix).preview;
            headers.push(header);
        }
        Ok::<Vec<CachedHeaderInput>, String>(headers)
    })
    .await?;
    validate_fetched_uids(target_uids, headers.iter().map(|h| h.uid))?;
    Ok(headers)
}

pub(super) fn validate_fetched_uids(
    target: &[u32],
    received: impl Iterator<Item = u32>,
) -> Result<(), String> {
    let target_set: HashSet<u32> = target.iter().copied().collect();
    let mut seen: HashSet<u32> = HashSet::new();
    for uid in received {
        if !target_set.contains(&uid) || !seen.insert(uid) {
            return Err("邮件 UID 已变化，稍后重新读取".to_string());
        }
    }
    Ok(())
}

/// Fetch recent message headers and flags for `folder_path`.
/// Returns `(uid_validity, headers, live_uids)`.
/// Server-side `FLAGGED` and `UNSEEN` UID sets returned alongside a folder sync
/// so older cached messages outside the header fetch window stay in sync.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderFlagSnapshot {
    pub flagged_uids: HashSet<u32>,
    pub unseen_uids: HashSet<u32>,
}

/// Fetch folder UIDVALIDITY, newest `MAX_INITIAL_FETCH` headers, and full live UID list.
pub async fn fetch_folder_headers(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
) -> Result<(u32, Vec<CachedHeaderInput>, Vec<u32>), String> {
    let (uid_validity, headers, live_uids, _) =
        fetch_folder_headers_with_flags(account, password, folder_path, None).await?;
    Ok((uid_validity, headers, live_uids))
}

/// Fetch folder UIDVALIDITY, newest `MAX_INITIAL_FETCH` headers, full live UID list,
/// and lightweight `UID SEARCH FLAGGED` / `UID SEARCH UNSEEN` snapshots.
/// `since` 为 `SINCE` 搜索的日期下限（历史下载窗口，审计第 6 项），`None` = 全部历史。
pub async fn fetch_folder_headers_with_flags(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    since: Option<&str>,
) -> Result<
    (
        u32,
        Vec<CachedHeaderInput>,
        Vec<u32>,
        Option<FolderFlagSnapshot>,
    ),
    String,
> {
    fetch_folder_headers_incremental(account, password, folder_path, None, since).await
}

/// `since` 为 IMAP `SINCE <日期>` 的时间下限（历史下载窗口，审计第 6 项）：
/// 只拉取下限当天的邮件头，`None` 表示不限（全部历史）。
///
/// 注意：`live_uids` 始终是全量 UID 列表（用于缓存对账，窗口外的老邮件不会被
/// 当成服务器已删除），窗口只收窄本次要拉取邮件头的 UID 集合。
pub(crate) async fn fetch_folder_headers_incremental(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    cached: Option<(u32, &HashSet<u32>)>,
    since: Option<&str>,
) -> Result<
    (
        u32,
        Vec<CachedHeaderInput>,
        Vec<u32>,
        Option<FolderFlagSnapshot>,
    ),
    String,
> {
    let mut session = connect_imap(account, password).await?;
    let mailbox = imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;

    let uid_validity = mailbox.uid_validity.unwrap_or(1);
    let uids_set = imap_timeout("搜索邮件 UID", session.uid_search("ALL")).await?;

    let mut live_uids: Vec<u32> = uids_set.into_iter().collect();
    live_uids.sort_unstable();

    if live_uids.is_empty() {
        let _ = imap_timeout("IMAP 登出", session.logout()).await;
        return Ok((
            uid_validity,
            Vec::new(),
            Vec::new(),
            Some(FolderFlagSnapshot::default()),
        ));
    }

    let flag_snapshot = match (
        tokio::time::timeout(IO_TIMEOUT, session.uid_search("FLAGGED")).await,
        tokio::time::timeout(IO_TIMEOUT, session.uid_search("UNSEEN")).await,
    ) {
        (Ok(Ok(flagged_uids)), Ok(Ok(unseen_uids))) => Some(FolderFlagSnapshot {
            flagged_uids,
            unseen_uids,
        }),
        _ => None,
    };

    // 历史下载窗口：`SINCE` 只用来收窄本次拉取的邮件头，`live_uids` 保持全量。
    // 搜索失败时退回不减窗口（宁可多拉，不因窗口丢同步）。
    let window_uids = match since {
        Some(date) => {
            match tokio::time::timeout(IO_TIMEOUT, session.uid_search(&format!("SINCE {date}")))
                .await
            {
                Ok(Ok(found)) => Some(found),
                _ => None,
            }
        }
        None => None,
    };

    let mut target_uids =
        select_sync_uids(&live_uids, uid_validity, cached, flag_snapshot.is_some());
    if let Some(ref window) = window_uids {
        target_uids.retain(|uid| window.contains(uid));
    }
    let headers = fetch_headers_for_uids(&mut session, &target_uids).await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;

    Ok((uid_validity, headers, live_uids, flag_snapshot))
}

pub(super) fn select_sync_uids(
    live: &[u32],
    validity: u32,
    cached: Option<(u32, &HashSet<u32>)>,
    flags_available: bool,
) -> Vec<u32> {
    let start = live.len().saturating_sub(MAX_INITIAL_FETCH);
    let Some((_, known)) =
        cached.filter(|(v, known)| *v == validity && *v != 0 && !known.is_empty())
    else {
        return live[start..].to_vec();
    };
    let min_known = known.iter().copied().min().unwrap_or(0);
    let mut selected: Vec<u32> = live
        .iter()
        .copied()
        .filter(|uid| *uid >= min_known && !known.contains(uid))
        .take(MAX_INITIAL_FETCH)
        .collect();
    for &uid in &live[start..] {
        if (!known.contains(&uid) || !flags_available) && !selected.contains(&uid) {
            selected.push(uid);
        }
    }
    selected
}

pub(super) fn select_history_uids(
    live: &[u32],
    known: &HashSet<u32>,
    limit: usize,
) -> (Vec<u32>, bool) {
    let mut missing = live
        .iter()
        .rev()
        .copied()
        .filter(|uid| !known.contains(uid));
    let mut selected: Vec<u32> = missing.by_ref().take(limit.max(1)).collect();
    let more = missing.next().is_some();
    selected.reverse();
    (selected, more)
}

/// Fetch up to `limit` older message headers with `uid < before_uid` for `folder_path`.
/// Returns `(uid_validity, headers, live_uids, has_more_older)`.
pub async fn fetch_older_folder_headers(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    before_uid: u32,
    expected_validity: u32,
    limit: usize,
    uid_snapshot: &mut Option<(u32, Vec<u32>)>,
) -> Result<(u32, Vec<CachedHeaderInput>, bool), String> {
    fetch_older_folder_headers_with_known(
        account,
        password,
        folder_path,
        before_uid,
        expected_validity,
        limit,
        uid_snapshot,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_older_folder_headers_with_known(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    before_uid: u32,
    expected_validity: u32,
    limit: usize,
    uid_snapshot: &mut Option<(u32, Vec<u32>)>,
    known: Option<&HashSet<u32>>,
) -> Result<(u32, Vec<CachedHeaderInput>, bool), String> {
    let mut session = connect_imap(account, password).await?;
    // 任务四：历史批次跑在后台，每一步网络调用都必须有限超时，
    // 避免一次卡住的服务器响应占住单队列。
    let mailbox = tokio::time::timeout(IO_TIMEOUT, session.select(folder_path))
        .await
        .map_err(|_| format!("打开文件夹 {folder_path} 超时"))?
        .map_err(|e| format!("打开文件夹 {folder_path} 失败: {e}"))?;

    let uid_validity = mailbox.uid_validity.unwrap_or(1);
    if expected_validity != 0 && uid_validity != expected_validity {
        *uid_snapshot = None;
        return Err("UIDVALIDITY_CHANGED".to_string());
    }
    if uid_snapshot
        .as_ref()
        .is_none_or(|(validity, _)| *validity != uid_validity)
    {
        let uids_set = tokio::time::timeout(IO_TIMEOUT, session.uid_search("ALL"))
            .await
            .map_err(|_| "搜索邮件 UID 超时".to_string())?
            .map_err(|e| format!("搜索邮件 UID 失败: {e}"))?;
        let mut uids: Vec<u32> = uids_set.into_iter().collect();
        uids.sort_unstable();
        *uid_snapshot = Some((uid_validity, uids));
    }
    let live_uids = &uid_snapshot.as_ref().unwrap().1;

    let (target_uids, has_more) = if let Some(known) = known {
        select_history_uids(live_uids, known, limit)
    } else {
        let end_idx = live_uids.partition_point(|uid| *uid < before_uid);
        let start_idx = end_idx.saturating_sub(limit.max(1));
        (live_uids[start_idx..end_idx].to_vec(), start_idx > 0)
    };
    if target_uids.is_empty() {
        let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;
        return Ok((uid_validity, Vec::new(), false));
    }
    let headers = match tokio::time::timeout(
        IO_TIMEOUT,
        fetch_headers_for_uids(&mut session, &target_uids),
    )
    .await
    {
        Ok(Ok(headers)) => headers,
        result => {
            *uid_snapshot = None;
            return Err(match result {
                Ok(Err(e)) => e,
                Err(_) => format!("拉取历史邮件头超时 ({folder_path})"),
                Ok(Ok(_)) => unreachable!(),
            });
        }
    };
    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;

    Ok((uid_validity, headers, has_more))
}

/// 批量读取有体积上限的 MIME 内容用于本地搜索：在同一个 IMAP 会话内抓取
/// `uids` 一批（最多 10 封）邮件正文并统一提取文本后登出，避免逐封重建
/// TCP+TLS 连接触发服务器频控。返回 `(uid, 索引文本, 纯文本正文, HTML 正文)`，
/// 超过体积上限的邮件文本为空，供服务器搜索覆盖。
pub async fn fetch_index_texts_batch(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uids: &[u32],
    expected_validity: u32,
) -> Result<Vec<(u32, String, Option<FetchedMessageBody>)>, String> {
    const MAX_BYTES: usize = 262_144;
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let mut session = connect_imap(account, password).await?;
    let mailbox = tokio::time::timeout(IO_TIMEOUT, session.select(folder_path))
        .await
        .map_err(|_| "打开索引文件夹超时".to_string())?
        .map_err(|e| format!("打开索引文件夹失败: {e}"))?;
    if expected_validity != 0 && mailbox.uid_validity.unwrap_or(1) != expected_validity {
        return Err("UIDVALIDITY_CHANGED".to_string());
    }
    let uid_set = uids
        .iter()
        .map(|uid| uid.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let fetched = tokio::time::timeout(IO_TIMEOUT, async {
        let mut stream = session
            .uid_fetch(uid_set, "(BODY.PEEK[]<0.262145>)")
            .await
            .map_err(|e| format!("拉取索引正文失败: {e}"))?;
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            let fetch = item.map_err(|e| format!("读取索引正文失败: {e}"))?;
            let Some(uid) = fetch.uid else { continue };
            let Some(body) = fetch.body() else { continue };
            out.push((uid, body.to_vec()));
        }
        Ok::<Vec<(u32, Vec<u8>)>, String>(out)
    })
    .await
    .map_err(|_| "拉取索引正文超时".to_string())??;
    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;

    let trusted_receivers =
        crate::verify::trusted_receiver_domains(&crate::verify::account_receiver_domains(account));
    Ok(fetched
        .into_iter()
        .map(|(uid, bytes)| {
            index_batch_entry_from_bytes(uid, &bytes, MAX_BYTES, &trusted_receivers)
        })
        .collect())
}

pub(super) fn index_batch_entry_from_bytes(
    uid: u32,
    bytes: &[u8],
    max_bytes: usize,
    trusted_receivers: &[String],
) -> (u32, String, Option<FetchedMessageBody>) {
    if bytes.len() <= max_bytes {
        if crate::pgp::is_pgp_protected_candidate("", Some(bytes)) {
            return (uid, String::new(), None);
        }
        if let Ok(full) = parse_rfc822_message(bytes, trusted_receivers) {
            if crate::pgp::is_pgp_protected_candidate(&full.body_text, Some(bytes)) {
                return (uid, String::new(), None);
            }
            let index_text = if !full.body_text.is_empty() && full.body_text != "(此邮件无可读正文)"
            {
                full.body_text.clone()
            } else if let Some(ref html) = full.body_html {
                html_to_readable_text(html)
            } else {
                String::new()
            };
            return (uid, index_text, Some(full));
        }
    }
    (uid, String::new(), None)
}

/// 将单封邮件的 MIME 字节转换为 `(索引文本, 纯文本正文, HTML 正文)`。
/// 超过 `max_bytes` 或无法解析时全部返回空，供服务器搜索覆盖。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn index_parts_from_mime(
    bytes: &[u8],
    max_bytes: usize,
) -> (String, Option<String>, Option<String>) {
    if bytes.len() > max_bytes {
        return (String::new(), None, None);
    }
    let Some(parsed) = MessageParser::default().parse(bytes) else {
        return (String::new(), None, None);
    };
    let text = parsed.body_text(0).map(|t| t.into_owned());
    let html = parsed.body_html(0).map(|h| h.into_owned());
    let index_text = match (&text, &html) {
        (Some(t), _) => t.clone(),
        (None, Some(h)) => html_to_readable_text(h),
        (None, None) => String::new(),
    };
    (index_text, text, html)
}

/// Escape a string for an IMAP quoted search argument.
pub(crate) fn escape_imap_search_arg(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], " ")
}

/// Build an IMAP `UID SEARCH` query string matching `query` in subject or message text.
pub(crate) fn build_imap_search_query(query: &str) -> String {
    let escaped = escape_imap_search_arg(query.trim());
    if query.is_ascii() {
        format!("OR SUBJECT \"{escaped}\" TEXT \"{escaped}\"")
    } else {
        format!("CHARSET UTF-8 OR SUBJECT \"{escaped}\" TEXT \"{escaped}\"")
    }
}

/// Search messages on the IMAP server in `folder_path` using `UID SEARCH`,
/// returning headers for up to `limit` newest matching UIDs.
pub async fn search_folder_messages(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<CachedHeaderInput>, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let search_timeout = Duration::from_secs(15);
    let mut session = tokio::time::timeout(search_timeout, connect_imap(account, password))
        .await
        .map_err(|_| "IMAP 服务器搜索连接超时".to_string())??;

    tokio::time::timeout(search_timeout, session.select(folder_path))
        .await
        .map_err(|_| format!("打开文件夹 {folder_path} 超时"))?
        .map_err(|e| format!("打开文件夹 {folder_path} 失败: {e}"))?;

    let imap_query = build_imap_search_query(trimmed);
    let uids_res = tokio::time::timeout(search_timeout, session.uid_search(&imap_query))
        .await
        .map_err(|_| "IMAP 服务器搜索超时".to_string())?;

    let uids_set = match uids_res {
        Ok(set) => set,
        Err(_) if !trimmed.is_ascii() => {
            // Fallback for servers that reject CHARSET UTF-8 with OR: try simpler TEXT query.
            let fallback = format!("CHARSET UTF-8 TEXT \"{}\"", escape_imap_search_arg(trimmed));
            tokio::time::timeout(search_timeout, session.uid_search(&fallback))
                .await
                .map_err(|_| "IMAP 服务器搜索超时".to_string())?
                .map_err(|e| format!("IMAP 服务端搜索失败: {e}"))?
        }
        Err(e) => {
            let _ = session.logout().await;
            return Err(format!("IMAP 服务端搜索失败: {e}"));
        }
    };

    let mut uids: Vec<u32> = uids_set.into_iter().collect();
    uids.sort_unstable();
    if uids.is_empty() {
        let _ = session.logout().await;
        return Ok(Vec::new());
    }

    let cap = limit.max(1);
    let start = uids.len().saturating_sub(cap);
    let target_uids = &uids[start..];
    let headers = tokio::time::timeout(
        search_timeout,
        fetch_headers_for_uids(&mut session, target_uids),
    )
    .await
    .map_err(|_| "拉取服务端搜索结果邮件头超时".to_string())??;
    let _ = session.logout().await;
    Ok(headers)
}

/// 解析 FETCH 拉回的邮件前缀字节（含完整邮件头与正文开头）为缓存条目。
/// 任务四：正文开头经 mail_parser 解码后截取为真实预览，历史邮件无需打开
/// 正文即可按预览检索；解码失败或正文不可见时回退占位文案。
fn parse_header_bytes(
    parser: &MessageParser,
    uid: u32,
    unread: bool,
    flagged: bool,
    raw: &[u8],
) -> CachedHeaderInput {
    let Some(msg) = parser.parse(raw) else {
        return CachedHeaderInput {
            uid,
            message_id: String::new(),
            in_reply_to: String::new(),
            references_header: String::new(),
            sender: "(未知发件人)".to_string(),
            recipients: String::new(),
            cc: String::new(),
            subject: "(无法解析标题)".to_string(),
            preview: String::new(),
            date_ts: uid as i64,
            date_display: String::new(),
            unread,
            flagged,
            has_attachment: false,
        };
    };

    let sender = msg
        .from()
        .and_then(|addr| addr.first())
        .map(format_address)
        .unwrap_or_else(|| "(未知发件人)".to_string());

    let recipients = msg
        .to()
        .map(|list| {
            list.iter()
                .map(format_address)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    let cc = msg
        .cc()
        .map(|list| {
            list.iter()
                .map(format_address)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    let subject = msg
        .subject()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(无主题)")
        .to_string();

    let message_id = msg.message_id().unwrap_or_default().to_string();
    let in_reply_to = header_value_to_ids(msg.in_reply_to());
    let references_header = header_value_to_ids(msg.references());

    let (date_ts, date_display) = match msg.date() {
        Some(dt) => {
            let ts = dt.to_timestamp();
            let display = chrono::DateTime::from_timestamp(ts, 0)
                .map(|utc| {
                    utc.with_timezone(&chrono::Local)
                        .format("%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            (ts, display)
        }
        None => (uid as i64, String::new()),
    };

    let has_attachment = msg.content_type().is_some_and(|ct| {
        ct.ctype().eq_ignore_ascii_case("multipart") && ct.subtype() == Some("mixed")
    });

    // 任务四：正文开头作为真实预览（preview 级即可，不引入大批正文下载）；
    // 截断导致解码失败或纯 HTML 邮件转文本为空时回退占位文案。
    const PREVIEW_MAX_CHARS: usize = 200;
    let preview_from = |text: String| -> String {
        let compact = text
            .trim()
            .chars()
            .take(PREVIEW_MAX_CHARS)
            .collect::<String>();
        if compact.is_empty() {
            "点击加载邮件正文...".to_string()
        } else {
            compact
        }
    };
    let preview = if let Some(text) = msg.body_text(0) {
        preview_from(text.into_owned())
    } else if let Some(html) = msg.body_html(0) {
        preview_from(html_to_readable_text(&html))
    } else {
        "点击加载邮件正文...".to_string()
    };

    CachedHeaderInput {
        uid,
        message_id,
        in_reply_to,
        references_header,
        sender,
        recipients,
        cc,
        subject,
        preview,
        date_ts,
        date_display,
        unread,
        flagged,
        has_attachment,
    }
}

fn header_value_to_ids(val: &mail_parser::HeaderValue<'_>) -> String {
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

fn format_address(addr: &mail_parser::Addr<'_>) -> String {
    match (addr.name(), addr.address()) {
        (Some(name), Some(email)) if !name.trim().is_empty() => {
            format!("{} <{}>", name.trim(), email)
        }
        (_, Some(email)) => email.to_string(),
        (Some(name), None) => name.to_string(),
        _ => "(未知)".to_string(),
    }
}
