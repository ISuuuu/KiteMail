use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};

use super::tags_rules::parse_tags_csv;
use super::{decode_pgp_status, decode_receipt_request, AccountDb, ReadTxGuard};
use crate::cache::{
    decode_scoped_id, extract_rfc_message_ids, is_junk_folder, is_trash_folder,
    normalize_thread_subject,
};
use crate::config::SpecialFoldersConfig;
use crate::{MessageSummary, ThreadMessage};

const MAX_THREAD_BFS_HOPS: usize = 8;
const MAX_THREAD_BFS_ROWS: usize = 200;
const MAX_THREAD_SUBJECT_ROWS: usize = 60;
const MAX_THREAD_MESSAGES: usize = 40;

struct AnchorThreadMeta {
    id: u32,
    folder_id: u32,
    rfc_message_id: String,
    in_reply_to: String,
    references_header: String,
    sender: String,
    date_ts: i64,
    thread_subject: String,
}

#[derive(Clone)]
struct ThreadCountRow {
    id: u32,
    folder_id: u32,
    rfc_message_id: String,
    sender: String,
    date_ts: i64,
}

fn collect_anchor_rfc_seeds(
    rfc_message_id: &str,
    in_reply_to: &str,
    references_header: &str,
) -> (HashSet<String>, bool) {
    let mut seed_ids: HashSet<String> = HashSet::new();
    for tok in extract_rfc_message_ids(rfc_message_id) {
        seed_ids.insert(tok);
    }
    let irt_ids = extract_rfc_message_ids(in_reply_to);
    let ref_ids = extract_rfc_message_ids(references_header);
    let anchor_has_reply_headers = !irt_ids.is_empty() || !ref_ids.is_empty();
    for tok in irt_ids.into_iter().chain(ref_ids) {
        seed_ids.insert(tok);
    }
    (seed_ids, anchor_has_reply_headers)
}

fn count_distinct_thread_rows(
    rows: &[ThreadCountRow],
    extra_anchor: Option<&ThreadCountRow>,
    local_anchor_id: u32,
    anchor_in_trash_or_junk: bool,
    trash_or_junk_folders: &HashMap<u32, bool>,
) -> u32 {
    let mut distinct: u32 = 0;
    let mut seen_keys: HashSet<(String, String, i64)> = HashSet::new();
    for row in rows.iter().chain(extra_anchor) {
        if !anchor_in_trash_or_junk
            && !(local_anchor_id != 0 && row.id == local_anchor_id)
            && trash_or_junk_folders
                .get(&row.folder_id)
                .copied()
                .unwrap_or(false)
        {
            continue;
        }
        let norm_mid = extract_rfc_message_ids(&row.rfc_message_id)
            .into_iter()
            .next()
            .unwrap_or_default();
        if !norm_mid.is_empty() && !seen_keys.insert((norm_mid, row.sender.clone(), row.date_ts)) {
            continue;
        }
        distinct += 1;
        if distinct as usize >= MAX_THREAD_MESSAGES {
            return MAX_THREAD_MESSAGES as u32;
        }
    }
    distinct.max(1)
}

/// 账号内全库 `message_rfc_refs` 连通分量并查集：把共享任意 RFC token
/// （`Message-ID` / `In-Reply-To` / `References` / Graph `conversationId`）
/// 的邮件行归入同一连通分量（包含通过 Sent 等其它文件夹桥接的收件箱邮件）。
struct RfcThreadDsu {
    parent: HashMap<u32, u32>,
}

impl RfcThreadDsu {
    fn load(conn: &Connection) -> Result<Self, String> {
        let mut dsu = Self {
            parent: HashMap::new(),
        };
        let mut stmt = conn
            .prepare("SELECT token, message_row_id FROM message_rfc_refs ORDER BY token")
            .map_err(|e| format!("查询 RFC 会话引用索引失败: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("读取 RFC 会话引用索引失败: {e}"))?;
        let mut prev_token = String::new();
        let mut prev_row_id: Option<u32> = None;
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("遍历 RFC 会话引用索引失败: {e}"))?
        {
            let token = row
                .get_ref(0)
                .map_err(|e| format!("读取 RFC token 失败: {e}"))?
                .as_str()
                .map_err(|e| format!("解析 RFC token 失败: {e}"))?;
            let row_id: u32 = row
                .get(1)
                .map_err(|e| format!("读取 RFC message_row_id 失败: {e}"))?;
            if let Some(first) = prev_row_id.filter(|_| token == prev_token) {
                if first != row_id {
                    dsu.union(first, row_id);
                }
            } else {
                prev_token.clear();
                prev_token.push_str(token);
                prev_row_id = Some(row_id);
            }
        }
        Ok(dsu)
    }

    fn find(&mut self, id: u32) -> Option<u32> {
        if !self.parent.contains_key(&id) {
            return None;
        }
        let mut cur = id;
        while let Some(&p) = self.parent.get(&cur) {
            if p == cur {
                break;
            }
            cur = p;
        }
        let root = cur;
        let mut node = id;
        while let Some(&p) = self.parent.get(&node) {
            if p == root {
                break;
            }
            self.parent.insert(node, root);
            node = p;
        }
        Some(root)
    }

    fn union(&mut self, a: u32, b: u32) {
        self.parent.entry(a).or_insert(a);
        self.parent.entry(b).or_insert(b);
        let ra = self.find(a).unwrap_or(a);
        let rb = self.find(b).unwrap_or(b);
        if ra != rb {
            if ra < rb {
                self.parent.insert(rb, ra);
            } else {
                self.parent.insert(ra, rb);
            }
        }
    }
}

#[derive(Hash, PartialEq, Eq)]
enum ListThreadKey {
    Rfc(u32),
    Subject(String),
    Singleton(u32),
}

#[derive(Clone)]
struct CollapsedThreadEntry {
    rep_local_id: u32,
    unread: bool,
    flagged: bool,
    has_attachment: bool,
    importance: i8,
    tags: Vec<String>,
}

const COLLAPSED_CACHE_CAPACITY: usize = 8;

struct CollapsedCacheEntry {
    where_sql: String,
    args: Vec<rusqlite::types::Value>,
    order_sql: String,
    entries: Arc<Vec<CollapsedThreadEntry>>,
}

#[derive(Default)]
pub(super) struct CollapsedLruCache {
    version: i64,
    changes: u64,
    items: VecDeque<CollapsedCacheEntry>,
}

impl CollapsedLruCache {
    fn sync_epoch(&mut self, version: i64, changes: u64) {
        if self.version != version || self.changes != changes {
            self.items.clear();
            self.version = version;
            self.changes = changes;
        }
    }

    fn get(
        &mut self,
        version: i64,
        changes: u64,
        where_sql: &str,
        args: &[rusqlite::types::Value],
        order_sql: &str,
    ) -> Option<Arc<Vec<CollapsedThreadEntry>>> {
        self.sync_epoch(version, changes);
        let pos = self
            .items
            .iter()
            .position(|c| c.where_sql == where_sql && c.args == args && c.order_sql == order_sql)?;
        let entry = self.items.remove(pos)?;
        let result = entry.entries.clone();
        self.items.push_back(entry);
        Some(result)
    }

    fn insert(
        &mut self,
        version: i64,
        changes: u64,
        where_sql: &str,
        args: &[rusqlite::types::Value],
        order_sql: &str,
        entries: Arc<Vec<CollapsedThreadEntry>>,
    ) {
        self.sync_epoch(version, changes);
        if let Some(pos) = self
            .items
            .iter()
            .position(|c| c.where_sql == where_sql && c.args == args && c.order_sql == order_sql)
        {
            self.items.remove(pos);
        } else if self.items.len() >= COLLAPSED_CACHE_CAPACITY {
            self.items.pop_front();
        }
        self.items.push_back(CollapsedCacheEntry {
            where_sql: where_sql.to_string(),
            args: args.to_vec(),
            order_sql: order_sql.to_string(),
            entries,
        });
    }
}

impl AccountDb {
    pub(super) fn folder_is_inbox(&self, local_folder_id: u32) -> Result<bool, String> {
        self.mail_conn
            .query_row(
                "SELECT (UPPER(path) = 'INBOX' OR is_inbox = 1) FROM folders WHERE id = ?1",
                params![local_folder_id],
                |row| Ok(row.get::<_, i64>(0)? != 0),
            )
            .optional()
            .map_err(|e| format!("查询文件夹收件箱属性失败: {e}"))
            .map(|opt| opt.unwrap_or(false))
    }

    pub(super) fn query_collapsed_thread_page(
        &self,
        where_sql: &str,
        args: &[rusqlite::types::Value],
        order_sql: &str,
        label: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(usize, Vec<MessageSummary>), String> {
        let read_tx = ReadTxGuard::begin(&self.mail_conn)?;
        let version: i64 = self
            .mail_conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .map_err(|e| format!("读取缓存版本失败: {e}"))?;
        let changes = self.mail_conn.total_changes();
        let cached = self
            .collapsed_cache
            .borrow_mut()
            .get(version, changes, where_sql, args, order_sql);
        let entries = if let Some(entries) = cached {
            entries
        } else {
            let mut dsu = RfcThreadDsu::load(&self.mail_conn)?;
            let mut stmt = self
                .mail_conn
                .prepare(&format!(
                    "
                SELECT m.id, m.in_reply_to, m.references_header, m.thread_subject, m.subject,
                       m.unread, m.flagged, m.has_attachment, m.importance, m.tags
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE {where_sql}
                ORDER BY {order_sql}
                "
                ))
                .map_err(|e| format!("准备{label}会话折叠查询失败: {e}"))?;

            let mut entries: Vec<CollapsedThreadEntry> = Vec::new();
            let mut index_by_key: HashMap<ListThreadKey, usize> = HashMap::new();
            let mut rows = stmt
                .query(rusqlite::params_from_iter(args.iter()))
                .map_err(|e| format!("执行{label}会话折叠查询失败: {e}"))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| format!("遍历{label}会话折叠行失败: {e}"))?
            {
                let local_id: u32 = row
                    .get(0)
                    .map_err(|e| format!("读取{label}邮件 ID 失败: {e}"))?;
                let in_reply_to: String = row
                    .get(1)
                    .map_err(|e| format!("读取{label}回复头失败: {e}"))?;
                let references_header: String = row
                    .get(2)
                    .map_err(|e| format!("读取{label}引用头失败: {e}"))?;
                let thread_subject: String = row
                    .get(3)
                    .map_err(|e| format!("读取{label}归并主题失败: {e}"))?;
                let subject: String = row
                    .get(4)
                    .map_err(|e| format!("读取{label}主题失败: {e}"))?;
                let unread = row
                    .get::<_, i32>(5)
                    .map_err(|e| format!("读取{label}未读态失败: {e}"))?
                    != 0;
                let flagged = row
                    .get::<_, i32>(6)
                    .map_err(|e| format!("读取{label}星标态失败: {e}"))?
                    != 0;
                let has_attachment = row
                    .get::<_, i32>(7)
                    .map_err(|e| format!("读取{label}附件态失败: {e}"))?
                    != 0;
                let importance = row
                    .get::<_, i32>(8)
                    .map_err(|e| format!("读取{label}重要性失败: {e}"))?
                    .clamp(-1, 1) as i8;
                let tags_raw: String = row
                    .get(9)
                    .map_err(|e| format!("读取{label}标签失败: {e}"))?;

                let key = if let Some(root) = dsu.find(local_id) {
                    ListThreadKey::Rfc(root)
                } else {
                    let has_reply_headers = (!in_reply_to.trim().is_empty()
                        && !extract_rfc_message_ids(&in_reply_to).is_empty())
                        || (!references_header.trim().is_empty()
                            && !extract_rfc_message_ids(&references_header).is_empty());
                    if has_reply_headers {
                        ListThreadKey::Singleton(local_id)
                    } else {
                        let norm = if !thread_subject.is_empty() {
                            thread_subject
                        } else {
                            normalize_thread_subject(&subject)
                        };
                        if norm.is_empty() {
                            ListThreadKey::Singleton(local_id)
                        } else {
                            ListThreadKey::Subject(norm)
                        }
                    }
                };

                if let Some(&idx) = index_by_key.get(&key) {
                    let entry = &mut entries[idx];
                    entry.unread |= unread;
                    entry.flagged |= flagged;
                    entry.has_attachment |= has_attachment;
                    entry.importance = entry.importance.max(importance);
                    for tag in parse_tags_csv(&tags_raw) {
                        if !entry.tags.contains(&tag) {
                            entry.tags.push(tag);
                        }
                    }
                } else {
                    let idx = entries.len();
                    index_by_key.insert(key, idx);
                    entries.push(CollapsedThreadEntry {
                        rep_local_id: local_id,
                        unread,
                        flagged,
                        has_attachment,
                        importance,
                        tags: parse_tags_csv(&tags_raw),
                    });
                }
            }
            drop(rows);
            drop(stmt);
            let end_version: i64 = self
                .mail_conn
                .query_row("PRAGMA data_version", [], |row| row.get(0))
                .map_err(|e| format!("读取缓存版本失败: {e}"))?;
            let entries = std::sync::Arc::new(entries);
            if end_version == version && self.mail_conn.total_changes() == changes {
                self.collapsed_cache.borrow_mut().insert(
                    version,
                    changes,
                    where_sql,
                    args,
                    order_sql,
                    entries.clone(),
                );
            }
            entries
        };

        let total = entries.len();
        let start = offset.min(total);
        let end = offset.saturating_add(limit).min(total);
        let page_entries = &entries[start..end];
        if page_entries.is_empty() {
            read_tx.commit()?;
            return Ok((total, Vec::new()));
        }

        let mut summary_by_local_id: HashMap<u32, MessageSummary> =
            HashMap::with_capacity(page_entries.len());
        let rep_ids: Vec<u32> = page_entries.iter().map(|e| e.rep_local_id).collect();
        for chunk in rep_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "
                SELECT m.id, m.folder_id, f.path, m.uid, m.sender, m.subject,
                       m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                       m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE m.id IN ({placeholders})
                "
            );
            let id_args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|&id| i64::from(id).into()).collect();
            let mut detail_stmt = self
                .mail_conn
                .prepare(&sql)
                .map_err(|e| format!("准备{label}折叠会话详情查询失败: {e}"))?;
            let rows = detail_stmt
                .query_map(rusqlite::params_from_iter(id_args.iter()), |row| {
                    let local_id: u32 = row.get(0)?;
                    let summary = self.map_local_summary_row(row)?;
                    Ok((local_id, summary))
                })
                .map_err(|e| format!("执行{label}折叠会话详情查询失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析{label}折叠会话详情失败: {e}"))?;
            for (local_id, summary) in rows {
                summary_by_local_id.insert(local_id, summary);
            }
        }

        let mut items = Vec::with_capacity(page_entries.len());
        for entry in page_entries {
            if let Some(mut summary) = summary_by_local_id.remove(&entry.rep_local_id) {
                summary.unread = entry.unread;
                summary.flagged = entry.flagged;
                summary.has_attachment = entry.has_attachment;
                summary.importance = entry.importance;
                summary.tags = entry.tags.clone();
                items.push(summary);
            }
        }
        read_tx.commit()?;
        Ok((total, items))
    }

    fn load_trash_or_junk_folders(
        &self,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<HashMap<u32, bool>, String> {
        let trash_override = special
            .map(|s| s.trash.trim())
            .filter(|s| !s.is_empty())
            .and_then(|p| self.resolve_folder_path_ci(p).ok().flatten());
        let junk_override = special
            .map(|s| s.junk.trim())
            .filter(|s| !s.is_empty())
            .and_then(|p| self.resolve_folder_path_ci(p).ok().flatten());
        let mut stmt = self
            .mail_conn
            .prepare("SELECT id, name, path FROM folders")
            .map_err(|e| format!("查询文件夹属性失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let id: u32 = row.get(0)?;
                let name: String = row.get(1)?;
                let path: String = row.get(2)?;
                let is_trash = match trash_override.as_deref() {
                    Some(custom) => path == custom,
                    None => is_trash_folder(&name, &path),
                };
                let is_junk = match junk_override.as_deref() {
                    Some(custom) => path == custom,
                    None => is_junk_folder(&name, &path),
                };
                Ok((id, is_trash || is_junk))
            })
            .map_err(|e| format!("读取文件夹属性失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析文件夹属性失败: {e}"))?;
        Ok(rows.into_iter().collect())
    }

    fn load_thread_count_rows(&self, local_ids: &[u32]) -> Result<Vec<ThreadCountRow>, String> {
        let mut out = Vec::new();
        for chunk in local_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT id, folder_id, message_id, sender, date_ts
                 FROM messages
                 WHERE id IN ({placeholders})"
            );
            let args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|&id| i64::from(id).into()).collect();
            let mut stmt = self
                .mail_conn
                .prepare(&sql)
                .map_err(|e| format!("准备会话计数行查询失败: {e}"))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    Ok(ThreadCountRow {
                        id: row.get(0)?,
                        folder_id: row.get(1)?,
                        rfc_message_id: row.get(2)?,
                        sender: row.get(3)?,
                        date_ts: row.get(4)?,
                    })
                })
                .map_err(|e| format!("读取会话计数行失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析会话计数行失败: {e}"))?;
            out.extend(rows);
        }
        Ok(out)
    }

    fn bfs_rfc_thread_ids(
        &self,
        local_anchor_id: u32,
        anchor_exists: bool,
        seed_ids: HashSet<String>,
    ) -> Result<(HashSet<u32>, bool), String> {
        let mut matched_ids: HashSet<u32> = HashSet::new();
        let mut complete = true;
        if !seed_ids.is_empty() {
            let mut frontier: Vec<String> = seed_ids.iter().cloned().collect();
            let mut seen_tokens: HashSet<String> = seed_ids;

            for hop in 0..MAX_THREAD_BFS_HOPS {
                if frontier.is_empty() || matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                    if matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                        complete = false;
                    }
                    break;
                }
                let mut new_rows: Vec<u32> = Vec::new();
                for chunk in frontier.chunks(200) {
                    let placeholders = vec!["?"; chunk.len()].join(", ");
                    let sql = format!(
                        "SELECT DISTINCT message_row_id
                         FROM message_rfc_refs
                         WHERE token IN ({placeholders})"
                    );
                    let args: Vec<rusqlite::types::Value> =
                        chunk.iter().map(|tok| tok.clone().into()).collect();
                    let mut stmt = self
                        .mail_conn
                        .prepare(&sql)
                        .map_err(|e| format!("准备 RFC 会话索引查询失败: {e}"))?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                            row.get::<_, u32>(0)
                        })
                        .map_err(|e| format!("执行 RFC 会话索引查询失败: {e}"))?;
                    for row_res in rows {
                        let rid = row_res.map_err(|e| format!("解析 RFC 会话索引失败: {e}"))?;
                        if matched_ids.insert(rid) {
                            new_rows.push(rid);
                            if matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                                complete = false;
                                break;
                            }
                        }
                    }
                    if matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                        complete = false;
                        break;
                    }
                }
                if new_rows.is_empty() || matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                    if matched_ids.len() >= MAX_THREAD_BFS_ROWS {
                        complete = false;
                    }
                    break;
                }
                let mut next_frontier: Vec<String> = Vec::new();
                for chunk in new_rows.chunks(200) {
                    let placeholders = vec!["?"; chunk.len()].join(", ");
                    let sql = format!(
                        "SELECT token FROM message_rfc_refs WHERE message_row_id IN ({placeholders})"
                    );
                    let args: Vec<rusqlite::types::Value> =
                        chunk.iter().map(|&id| i64::from(id).into()).collect();
                    let mut stmt = self
                        .mail_conn
                        .prepare(&sql)
                        .map_err(|e| format!("准备 RFC 会话关联查询失败: {e}"))?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                            row.get::<_, String>(0)
                        })
                        .map_err(|e| format!("执行 RFC 会话关联查询失败: {e}"))?;
                    for tok_res in rows {
                        let tok = tok_res.map_err(|e| format!("解析 RFC 会话关联失败: {e}"))?;
                        if seen_tokens.insert(tok.clone()) {
                            next_frontier.push(tok);
                        }
                    }
                }
                frontier = next_frontier;
                if hop + 1 == MAX_THREAD_BFS_HOPS && !frontier.is_empty() {
                    complete = false;
                }
            }
            if local_anchor_id != 0 && anchor_exists {
                matched_ids.insert(local_anchor_id);
            }
        }
        Ok((matched_ids, complete))
    }

    pub(crate) fn fill_thread_counts(&self, items: &mut [MessageSummary]) {
        self.fill_thread_counts_with_special(items, None);
    }

    pub(crate) fn fill_thread_counts_with_special(
        &self,
        items: &mut [MessageSummary],
        special: Option<&SpecialFoldersConfig>,
    ) {
        if items.is_empty() {
            return;
        }
        for m in items.iter_mut() {
            m.thread_count = 1;
        }

        let item_local_ids: Vec<Option<u32>> = items
            .iter()
            .map(|m| decode_scoped_id(m.id).map(|(_, lid)| lid))
            .collect();
        let mut local_ids: Vec<u32> = item_local_ids.iter().flatten().copied().collect();
        if local_ids.is_empty() {
            return;
        }
        local_ids.sort_unstable();
        local_ids.dedup();

        let Ok(trash_or_junk_folders) = self.load_trash_or_junk_folders(special) else {
            return;
        };

        let mut anchors: HashMap<u32, AnchorThreadMeta> = HashMap::with_capacity(local_ids.len());
        for chunk in local_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT id, folder_id, message_id, in_reply_to, references_header, sender, date_ts, thread_subject
                 FROM messages
                 WHERE id IN ({placeholders})"
            );
            let args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|&id| i64::from(id).into()).collect();
            let Ok(mut stmt) = self.mail_conn.prepare(&sql) else {
                continue;
            };
            let Ok(rows) = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    Ok(AnchorThreadMeta {
                        id: row.get(0)?,
                        folder_id: row.get(1)?,
                        rfc_message_id: row.get(2)?,
                        in_reply_to: row.get(3)?,
                        references_header: row.get(4)?,
                        sender: row.get(5)?,
                        date_ts: row.get(6)?,
                        thread_subject: row.get(7)?,
                    })
                })
                .map(|iter| iter.collect::<Result<Vec<_>, _>>())
            else {
                continue;
            };
            if let Ok(rows) = rows {
                for meta in rows {
                    anchors.insert(meta.id, meta);
                }
            }
        }
        if anchors.is_empty() {
            return;
        }

        let mut anchor_seeds: HashMap<u32, (HashSet<String>, bool)> =
            HashMap::with_capacity(anchors.len());
        let mut all_tokens_set: HashSet<String> = HashSet::new();
        for (&local_id, meta) in &anchors {
            let (seeds, has_reply) = collect_anchor_rfc_seeds(
                &meta.rfc_message_id,
                &meta.in_reply_to,
                &meta.references_header,
            );
            for tok in &seeds {
                all_tokens_set.insert(tok.clone());
            }
            anchor_seeds.insert(local_id, (seeds, has_reply));
        }

        let mut token_to_rows: HashMap<String, Vec<u32>> = HashMap::new();
        if !all_tokens_set.is_empty() {
            let all_tokens: Vec<String> = all_tokens_set.into_iter().collect();
            for chunk in all_tokens.chunks(200) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT token, message_row_id
                     FROM message_rfc_refs
                     WHERE token IN ({placeholders})"
                );
                let args: Vec<rusqlite::types::Value> =
                    chunk.iter().map(|tok| tok.clone().into()).collect();
                let Ok(mut stmt) = self.mail_conn.prepare(&sql) else {
                    continue;
                };
                let Ok(rows) = stmt
                    .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
                    })
                    .map(|iter| iter.collect::<Result<Vec<_>, _>>())
                else {
                    continue;
                };
                if let Ok(rows) = rows {
                    for (tok, rid) in rows {
                        token_to_rows.entry(tok).or_default().push(rid);
                    }
                }
            }
        }

        let mut rfc_count_cache: HashMap<(u32, bool), u32> = HashMap::new();
        let mut subject_fallback_items: HashMap<String, Vec<(usize, u32, bool)>> = HashMap::new();

        for (idx, item) in items.iter_mut().enumerate() {
            let Some(local_id) = item_local_ids[idx] else {
                continue;
            };
            let Some(meta) = anchors.get(&local_id) else {
                continue;
            };
            let anchor_in_trash_or_junk = trash_or_junk_folders
                .get(&meta.folder_id)
                .copied()
                .unwrap_or(false);
            let Some((seeds, anchor_has_reply_headers)) = anchor_seeds.get(&local_id) else {
                continue;
            };
            let has_rfc_peer = seeds.iter().any(|tok| {
                token_to_rows
                    .get(tok)
                    .is_some_and(|rows| rows.iter().any(|&rid| rid != local_id))
            });

            if has_rfc_peer {
                if let Some(&cached) = rfc_count_cache.get(&(local_id, anchor_in_trash_or_junk)) {
                    item.thread_count = cached;
                    continue;
                }
                if let Ok((matched_ids, complete)) =
                    self.bfs_rfc_thread_ids(local_id, true, seeds.clone())
                {
                    let ids_vec: Vec<u32> = matched_ids.into_iter().collect();
                    if let Ok(rows) = self.load_thread_count_rows(&ids_vec) {
                        let count = count_distinct_thread_rows(
                            &rows,
                            None,
                            local_id,
                            anchor_in_trash_or_junk,
                            &trash_or_junk_folders,
                        );
                        item.thread_count = count;
                        rfc_count_cache.insert((local_id, anchor_in_trash_or_junk), count);
                        if complete {
                            for r in &rows {
                                let r_in_trash_or_junk = trash_or_junk_folders
                                    .get(&r.folder_id)
                                    .copied()
                                    .unwrap_or(false);
                                if r_in_trash_or_junk == anchor_in_trash_or_junk {
                                    rfc_count_cache.insert((r.id, anchor_in_trash_or_junk), count);
                                }
                            }
                        }
                    }
                }
            } else if *anchor_has_reply_headers {
                item.thread_count = 1;
            } else {
                let key = normalize_thread_subject(&item.subject);
                if key.is_empty() {
                    continue;
                }
                subject_fallback_items.entry(key).or_default().push((
                    idx,
                    local_id,
                    anchor_in_trash_or_junk,
                ));
            }
        }

        if subject_fallback_items.is_empty() {
            return;
        }

        let keys: Vec<String> = subject_fallback_items.keys().cloned().collect();
        let mut multi_keys: HashSet<String> = HashSet::new();
        for chunk in keys.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT thread_subject, COUNT(*)
                 FROM messages
                 WHERE thread_subject IN ({placeholders})
                 GROUP BY thread_subject"
            );
            let args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|k| k.clone().into()).collect();
            let Ok(mut stmt) = self.mail_conn.prepare(&sql) else {
                continue;
            };
            let Ok(rows) = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map(|iter| iter.collect::<Result<Vec<_>, _>>())
            else {
                continue;
            };
            if let Ok(rows) = rows {
                for (key, count) in rows {
                    if count > 1 {
                        multi_keys.insert(key);
                    }
                }
            }
        }

        let Ok(mut subj_stmt) = self.mail_conn.prepare(&format!(
            "SELECT id, folder_id, message_id, sender, date_ts
             FROM messages
             WHERE thread_subject = ?1
             ORDER BY date_ts DESC, uid DESC
             LIMIT {MAX_THREAD_SUBJECT_ROWS}"
        )) else {
            return;
        };

        for (key, entries) in subject_fallback_items {
            if !multi_keys.contains(&key) {
                continue;
            }
            let Ok(rows) = subj_stmt
                .query_map(params![&key], |row| {
                    Ok(ThreadCountRow {
                        id: row.get(0)?,
                        folder_id: row.get(1)?,
                        rfc_message_id: row.get(2)?,
                        sender: row.get(3)?,
                        date_ts: row.get(4)?,
                    })
                })
                .map(|iter| iter.collect::<Result<Vec<_>, _>>())
            else {
                continue;
            };
            let Ok(rows) = rows else {
                continue;
            };
            let mut key_cache: [Option<u32>; 2] = [None, None];
            for (idx, local_id, anchor_in_trash_or_junk) in entries {
                let anchor_in_rows = rows.iter().any(|r| r.id == local_id);
                if anchor_in_rows {
                    let cache_slot = anchor_in_trash_or_junk as usize;
                    let count = match key_cache[cache_slot] {
                        Some(c) => c,
                        None => {
                            let c = count_distinct_thread_rows(
                                &rows,
                                None,
                                local_id,
                                anchor_in_trash_or_junk,
                                &trash_or_junk_folders,
                            );
                            key_cache[cache_slot] = Some(c);
                            c
                        }
                    };
                    items[idx].thread_count = count;
                } else {
                    let extra_anchor = anchors.get(&local_id).and_then(|meta| {
                        (meta.thread_subject == key).then(|| ThreadCountRow {
                            id: meta.id,
                            folder_id: meta.folder_id,
                            rfc_message_id: meta.rfc_message_id.clone(),
                            sender: meta.sender.clone(),
                            date_ts: meta.date_ts,
                        })
                    });
                    items[idx].thread_count = count_distinct_thread_rows(
                        &rows,
                        extra_anchor.as_ref(),
                        local_id,
                        anchor_in_trash_or_junk,
                        &trash_or_junk_folders,
                    );
                }
            }
        }
    }

    pub(crate) fn list_thread_messages(
        &self,
        local_anchor_id: u32,
        subject: &str,
        newest_first: bool,
    ) -> Result<Vec<ThreadMessage>, String> {
        struct RawRow {
            id: u32,
            folder_id: u32,
            folder_name: String,
            folder_path: String,
            uid: u32,
            rfc_message_id: String,
            in_reply_to: String,
            references_header: String,
            sender: String,
            recipients: String,
            cc: String,
            subject: String,
            date_ts: i64,
            date_display: String,
            body_loaded: bool,
            preview: String,
            unread: bool,
            flagged: bool,
            receipt_request: String,
            pgp_status: String,
        }

        let anchor_info: Option<(u32, String, String, String)> = if local_anchor_id != 0 {
            self.mail_conn
                .query_row(
                    "
                    SELECT folder_id, message_id, in_reply_to, references_header
                    FROM messages
                    WHERE id = ?1
                    ",
                    params![local_anchor_id],
                    |row| {
                        Ok((
                            row.get::<_, u32>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| format!("查询会话锚点邮件失败: {e}"))?
        } else {
            None
        };

        let anchor_folder_id = anchor_info.as_ref().map(|(fid, _, _, _)| *fid);
        let (seed_ids, anchor_has_reply_headers) = match anchor_info {
            Some((_, ref mid, ref irt, ref refs)) => collect_anchor_rfc_seeds(mid, irt, refs),
            None => (HashSet::new(), false),
        };

        let map_raw_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<RawRow> {
            Ok(RawRow {
                id: row.get(0)?,
                folder_id: row.get(1)?,
                folder_name: row.get(2)?,
                folder_path: row.get(3)?,
                uid: row.get(4)?,
                rfc_message_id: row.get(5)?,
                in_reply_to: row.get(6)?,
                references_header: row.get(7)?,
                sender: row.get(8)?,
                recipients: row.get(9)?,
                subject: row.get(10)?,
                date_ts: row.get(11)?,
                date_display: row.get(12)?,
                body_loaded: row.get::<_, i32>(13)? != 0,
                preview: row.get(14)?,
                unread: row.get::<_, i32>(15)? != 0,
                flagged: row.get::<_, i32>(16)? != 0,
                cc: row.get(17)?,
                receipt_request: row.get(18)?,
                pgp_status: row.get(19)?,
            })
        };

        let (matched_ids, _) =
            self.bfs_rfc_thread_ids(local_anchor_id, anchor_info.is_some(), seed_ids)?;

        let use_rfc =
            matched_ids.len() >= 2 || (anchor_has_reply_headers && !matched_ids.is_empty());

        let mut raw_rows: Vec<RawRow> = Vec::new();
        if use_rfc {
            let ids_vec: Vec<u32> = matched_ids.into_iter().collect();
            for chunk in ids_vec.chunks(200) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "
                    SELECT m.id, m.folder_id, f.name, f.path, m.uid, m.message_id,
                           m.in_reply_to, m.references_header, m.sender, m.recipients,
                           m.subject, m.date_ts, m.date_display, m.body_loaded,
                           m.preview, m.unread, m.flagged, m.cc, m.receipt_request, m.pgp_status
                    FROM messages m
                    JOIN folders f ON f.id = m.folder_id
                    WHERE m.id IN ({placeholders})
                    "
                );
                let args: Vec<rusqlite::types::Value> =
                    chunk.iter().map(|&id| i64::from(id).into()).collect();
                let mut stmt = self
                    .mail_conn
                    .prepare(&sql)
                    .map_err(|e| format!("准备 RFC 会话详情查询失败: {e}"))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(args.iter()), map_raw_row)
                    .map_err(|e| format!("读取 RFC 会话行失败: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("解析 RFC 会话行失败: {e}"))?;
                for row in rows {
                    let _ = (&row.in_reply_to, &row.references_header);
                    raw_rows.push(row);
                }
            }
        } else {
            let key = normalize_thread_subject(subject);
            if key.is_empty() {
                return Ok(Vec::new());
            }
            let order_sql = if newest_first {
                "m.date_ts DESC, m.uid DESC"
            } else {
                "m.date_ts ASC, m.uid ASC"
            };
            let mut stmt = self
                .mail_conn
                .prepare(&format!(
                    "
                    SELECT m.id, m.folder_id, f.name, f.path, m.uid, m.message_id,
                           m.in_reply_to, m.references_header, m.sender, m.recipients,
                           m.subject, m.date_ts, m.date_display, m.body_loaded,
                           m.preview, m.unread, m.flagged, m.cc, m.receipt_request, m.pgp_status
                    FROM messages m
                    JOIN folders f ON f.id = m.folder_id
                    WHERE m.thread_subject = ?1
                    ORDER BY {order_sql}
                    LIMIT {MAX_THREAD_SUBJECT_ROWS}
                    "
                ))
                .map_err(|e| format!("准备会话查询失败: {e}"))?;

            let rows = stmt
                .query_map(params![key], map_raw_row)
                .map_err(|e| format!("执行会话查询失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析会话结果失败: {e}"))?;

            for row in rows {
                let _ = (&row.in_reply_to, &row.references_header);
                raw_rows.push(row);
            }
            if local_anchor_id != 0 && !raw_rows.iter().any(|r| r.id == local_anchor_id) {
                if let Some(anchor_row) = self
                    .mail_conn
                    .query_row(
                        "
                        SELECT m.id, m.folder_id, f.name, f.path, m.uid, m.message_id,
                               m.in_reply_to, m.references_header, m.sender, m.recipients,
                               m.subject, m.date_ts, m.date_display, m.body_loaded,
                               m.preview, m.unread, m.flagged, m.cc, m.receipt_request, m.pgp_status
                        FROM messages m
                        JOIN folders f ON f.id = m.folder_id
                        WHERE m.id = ?1 AND m.thread_subject = ?2
                        ",
                        params![local_anchor_id, key],
                        map_raw_row,
                    )
                    .optional()
                    .map_err(|e| format!("补查会话锚点邮件失败: {e}"))?
                {
                    let _ = (&anchor_row.in_reply_to, &anchor_row.references_header);
                    raw_rows.push(anchor_row);
                }
            }
        }

        let anchor_in_trash_or_junk = anchor_folder_id
            .and_then(|fid| {
                raw_rows.iter().find(|r| r.folder_id == fid).map(|r| {
                    is_trash_folder(&r.folder_name, &r.folder_path)
                        || is_junk_folder(&r.folder_name, &r.folder_path)
                })
            })
            .unwrap_or(false);

        if !anchor_in_trash_or_junk {
            raw_rows.retain(|r| {
                (local_anchor_id != 0 && r.id == local_anchor_id)
                    || (!is_trash_folder(&r.folder_name, &r.folder_path)
                        && !is_junk_folder(&r.folder_name, &r.folder_path))
            });
        }

        let copy_priority = |r: &RawRow| -> u8 {
            if local_anchor_id != 0 && r.id == local_anchor_id {
                3
            } else if anchor_folder_id == Some(r.folder_id) {
                2
            } else if !is_trash_folder(&r.folder_name, &r.folder_path)
                && !is_junk_folder(&r.folder_name, &r.folder_path)
            {
                1
            } else {
                0
            }
        };

        let mut deduped: Vec<RawRow> = Vec::with_capacity(raw_rows.len());
        let mut by_key: HashMap<(String, String, i64), usize> = HashMap::new();
        for row in raw_rows {
            let norm_mid = extract_rfc_message_ids(&row.rfc_message_id)
                .into_iter()
                .next()
                .unwrap_or_default();
            if norm_mid.is_empty() {
                deduped.push(row);
                continue;
            }
            let key = (norm_mid, row.sender.clone(), row.date_ts);
            if let Some(&existing_idx) = by_key.get(&key) {
                if copy_priority(&row) > copy_priority(&deduped[existing_idx]) {
                    deduped[existing_idx] = row;
                }
            } else {
                let idx = deduped.len();
                deduped.push(row);
                by_key.insert(key, idx);
            }
        }

        if newest_first {
            deduped.sort_by(|a, b| {
                b.date_ts
                    .cmp(&a.date_ts)
                    .then_with(|| b.uid.cmp(&a.uid))
                    .then_with(|| b.id.cmp(&a.id))
            });
        } else {
            deduped.sort_by(|a, b| {
                a.date_ts
                    .cmp(&b.date_ts)
                    .then_with(|| a.uid.cmp(&b.uid))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        if deduped.len() > MAX_THREAD_MESSAGES {
            if local_anchor_id != 0 {
                if let Some(anchor_pos) = deduped.iter().position(|r| r.id == local_anchor_id) {
                    if anchor_pos >= MAX_THREAD_MESSAGES {
                        let anchor = deduped.remove(anchor_pos);
                        deduped.truncate(MAX_THREAD_MESSAGES - 1);
                        deduped.push(anchor);
                    } else {
                        deduped.truncate(MAX_THREAD_MESSAGES);
                    }
                } else {
                    deduped.truncate(MAX_THREAD_MESSAGES);
                }
            } else {
                deduped.truncate(MAX_THREAD_MESSAGES);
            }
        }

        let body_ids: Vec<u32> = deduped
            .iter()
            .filter(|r| r.body_loaded)
            .map(|r| r.id)
            .collect();
        let bodies_map = self.load_content_bodies_map(&body_ids)?;
        let msg_ids: Vec<u32> = deduped.iter().map(|r| r.id).collect();
        let mut attachments_map = self.list_attachments_for_messages(&msg_ids)?;
        let receipt_answers = if deduped.iter().any(|r| !r.receipt_request.trim().is_empty()) {
            self.receipt_answers()
        } else {
            HashMap::new()
        };

        let mut out = Vec::with_capacity(deduped.len());
        for row in deduped {
            let (body_text, body_html) = if row.body_loaded {
                bodies_map
                    .get(&row.id)
                    .cloned()
                    .unwrap_or_else(|| (row.preview.clone(), None))
            } else {
                (row.preview, None)
            };
            let attachments = attachments_map.remove(&row.id).unwrap_or_default();
            let invite = self.detect_invite(&body_text, &attachments);
            let receipt = decode_receipt_request(&row.receipt_request);
            let receipt_answer = receipt.as_ref().and_then(|r| {
                let key_mid = if r.message_id.trim().is_empty() {
                    row.rfc_message_id.as_str()
                } else {
                    r.message_id.as_str()
                };
                receipt_answers
                    .get(&crate::receipt::answer_key(key_mid, row.id))
                    .copied()
            });
            out.push(ThreadMessage {
                id: self.encode(row.id)?,
                rfc_message_id: row.rfc_message_id,
                subject: row.subject,
                sender: row.sender,
                recipients: row.recipients,
                cc: row.cc,
                date_ts: row.date_ts,
                date_display: row.date_display,
                body_text,
                body_html,
                body_loaded: row.body_loaded,
                unread: row.unread,
                flagged: row.flagged,
                attachments,
                uid: row.uid,
                folder_path: row.folder_path,
                receipt,
                receipt_answer,
                pgp_status: decode_pgp_status(&row.pgp_status),
                invite,
            });
        }
        Ok(out)
    }

    pub(crate) fn list_thread_summaries(
        &self,
        local_head_id: u32,
        subject: &str,
    ) -> Result<Vec<MessageSummary>, String> {
        let thread = self.list_thread_messages(local_head_id, subject, true)?;
        let mut local_ids: Vec<u32> = Vec::new();
        for m in thread {
            if let Some((_, lid)) = decode_scoped_id(m.id) {
                if lid != local_head_id {
                    local_ids.push(lid);
                }
            }
        }
        if local_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; local_ids.len()].join(", ");
        let args: Vec<rusqlite::types::Value> =
            local_ids.iter().map(|&id| i64::from(id).into()).collect();
        let mut stmt = self
            .mail_conn
            .prepare(&format!(
                "
                SELECT m.id, m.folder_id, f.path, m.uid, m.sender, m.subject,
                       m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                       m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE m.id IN ({placeholders})
                ORDER BY m.date_ts DESC, m.uid DESC, m.id DESC
                "
            ))
            .map_err(|e| format!("准备会话子邮件查询失败: {e}"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                self.map_local_summary_row(row)
            })
            .map_err(|e| format!("执行会话子邮件查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析会话子邮件失败: {e}"))?;
        Ok(rows)
    }
}
