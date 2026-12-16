use rusqlite::{params, Connection};

use super::{
    escape_like, is_sqlite_corruption_error, AccountDb, FolderPageRequest, FolderRoleKind,
    MergedMessageCandidate, SearchFilterInput, SqliteOpError,
};
use crate::config::SpecialFoldersConfig;
use crate::search_query::SearchQuery;
use crate::{start_of_today_ts, MailPage, MessageSort, MessageSummary, QuickFilterSet};

impl AccountDb {
    pub(crate) fn list_unindexed_messages(
        &self,
        local_folder_id: u32,
        limit: usize,
        since_ts: Option<i64>,
    ) -> Result<Vec<(u32, u32, String)>, String> {
        let mut stmt = self
            .mail_conn
            .prepare(
                // `since_ts` 是历史下载窗口（审计第 6 项）的下限：只预取窗口内的正文，
                // `None` 时不加限制（全部缓存）。
                "SELECT id, uid, remote_id FROM messages
                 WHERE folder_id = ?1 AND body_loaded = 0 AND index_text IS NULL
                   AND date_ts >= COALESCE(?3, date_ts)
                 ORDER BY id LIMIT ?2",
            )
            .map_err(|e| format!("查询待索引邮件失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_folder_id, limit as i64, since_ts], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| format!("读取待索引邮件失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析待索引邮件失败: {e}"))?;
        let mut out = Vec::with_capacity(rows.len());
        for (local_msg_id, uid, remote_id) in rows {
            out.push((self.encode(local_msg_id)?, uid, remote_id));
        }
        Ok(out)
    }

    pub(crate) fn store_index_text(&mut self, local_msg_id: u32, text: &str) -> Result<(), String> {
        if self.read_only {
            return Err("只读缓存连接不允许写入搜索正文".to_string());
        }
        let err = match store_index_text_step(&mut self.mail_conn, local_msg_id, text) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        if !err.corrupt {
            return Err(err.message);
        }
        eprintln!(
            "[account_db] 写入搜索正文时 FTS 索引损坏，尝试自动修复重建 (msg={}): {}",
            local_msg_id, err.message
        );
        self.repair_mail_index_fts()?;
        store_index_text_step(&mut self.mail_conn, local_msg_id, text).map_err(|retry_err| {
            format!(
                "更新 FTS 搜索正文失败（自动修复后仍失败）: {}",
                retry_err.message
            )
        })
    }

    pub(crate) fn fts5_term(term: &str) -> Option<String> {
        if !term.is_ascii() || !term.chars().any(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        if !term
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c.is_whitespace())
        {
            return None;
        }
        let escaped = term.replace('"', "\"\"");
        if term.contains(char::is_whitespace) {
            Some(format!("\"{escaped}\""))
        } else {
            Some(format!("\"{escaped}\"*"))
        }
    }

    pub(crate) fn sort_sql_prefixed(sort: MessageSort) -> &'static str {
        match sort {
            MessageSort::DateNewest => "m.date_ts DESC, m.uid DESC",
            MessageSort::DateOldest => "m.date_ts ASC, m.uid ASC",
            MessageSort::SenderAsc => "LOWER(m.sender) ASC, m.date_ts DESC, m.uid DESC",
            MessageSort::SenderDesc => "LOWER(m.sender) DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::SubjectAsc => "LOWER(m.subject) ASC, m.date_ts DESC, m.uid DESC",
            MessageSort::SubjectDesc => "LOWER(m.subject) DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::UnreadFirst => "m.unread DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::StarredFirst => "m.flagged DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::AccountAsc | MessageSort::AccountDesc => "m.date_ts DESC, m.uid DESC",
            MessageSort::AttachmentFirst => "m.has_attachment DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::ImportanceFirst => "m.importance DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::TagsAsc => "LOWER(m.tags) ASC, m.date_ts DESC, m.uid DESC",
            MessageSort::DueAsc => {
                "CASE WHEN m.snoozed_until_ts > 0 THEN 0 ELSE 1 END ASC, m.snoozed_until_ts ASC, m.date_ts DESC, m.uid DESC"
            }
            MessageSort::DueDesc => "m.snoozed_until_ts DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::RecipientsAsc => "LOWER(m.recipients) ASC, m.date_ts DESC, m.uid DESC",
            MessageSort::RecipientsDesc => "LOWER(m.recipients) DESC, m.date_ts DESC, m.uid DESC",
            MessageSort::RepliedFirst => {
                "m.answered DESC, m.forwarded DESC, m.date_ts DESC, m.uid DESC"
            }
        }
    }

    pub(crate) fn sort_sql_bare(sort: MessageSort) -> &'static str {
        match sort {
            MessageSort::DateNewest => "date_ts DESC, uid DESC",
            MessageSort::DateOldest => "date_ts ASC, uid ASC",
            MessageSort::SenderAsc => "LOWER(sender) ASC, date_ts DESC, uid DESC",
            MessageSort::SenderDesc => "LOWER(sender) DESC, date_ts DESC, uid DESC",
            MessageSort::SubjectAsc => "LOWER(subject) ASC, date_ts DESC, uid DESC",
            MessageSort::SubjectDesc => "LOWER(subject) DESC, date_ts DESC, uid DESC",
            MessageSort::UnreadFirst => "unread DESC, date_ts DESC, uid DESC",
            MessageSort::StarredFirst => "flagged DESC, date_ts DESC, uid DESC",
            MessageSort::AccountAsc | MessageSort::AccountDesc => "date_ts DESC, uid DESC",
            MessageSort::AttachmentFirst => "has_attachment DESC, date_ts DESC, uid DESC",
            MessageSort::ImportanceFirst => "importance DESC, date_ts DESC, uid DESC",
            MessageSort::TagsAsc => "LOWER(tags) ASC, date_ts DESC, uid DESC",
            MessageSort::DueAsc => {
                "CASE WHEN snoozed_until_ts > 0 THEN 0 ELSE 1 END ASC, snoozed_until_ts ASC, date_ts DESC, uid DESC"
            }
            MessageSort::DueDesc => "snoozed_until_ts DESC, date_ts DESC, uid DESC",
            MessageSort::RecipientsAsc => "LOWER(recipients) ASC, date_ts DESC, uid DESC",
            MessageSort::RecipientsDesc => "LOWER(recipients) DESC, date_ts DESC, uid DESC",
            MessageSort::RepliedFirst => "answered DESC, forwarded DESC, date_ts DESC, uid DESC",
        }
    }

    /// Find local `message_id`s in `content.db` matching `LOWER(body_text) LIKE %term%`
    /// (only invoked for non-ASCII / punctuation LIKE search terms).
    fn find_content_body_hits(&self, term_lower: &str) -> Result<Vec<u32>, String> {
        let Some(conn) = self.open_existing_content_conn()? else {
            return Ok(Vec::new());
        };
        let pattern = format!("%{}%", escape_like(term_lower));
        let mut stmt = conn
            .prepare(
                "SELECT message_id FROM message_bodies WHERE LOWER(body_text) LIKE ?1 ESCAPE '\\'",
            )
            .map_err(|e| format!("查询正文检索条件失败: {e}"))?;
        let rows = stmt
            .query_map(params![pattern], |row| row.get::<_, u32>(0))
            .map_err(|e| format!("遍历正文检索结果失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("收集正文检索结果失败: {e}"))?;
        Ok(rows)
    }

    pub(crate) fn append_search_and_filter_clauses(
        &self,
        input: &SearchFilterInput<'_>,
        clauses: &mut Vec<String>,
        args: &mut Vec<rusqlite::types::Value>,
    ) -> Result<(), String> {
        let SearchFilterInput {
            parsed,
            quick_filters,
            today_start_ts,
            own_emails,
            contact_emails_lower,
        } = *input;
        if quick_filters.unread {
            clauses.push("m.unread = 1".to_string());
        }
        if quick_filters.starred {
            clauses.push("m.flagged = 1".to_string());
        }
        if quick_filters.has_attachment {
            clauses.push("m.has_attachment = 1".to_string());
        }
        if quick_filters.today {
            clauses.push("m.date_ts >= ?".to_string());
            args.push(today_start_ts.into());
        }
        if quick_filters.to_me {
            if own_emails.is_empty() {
                clauses.push("1 = 0".to_string());
            } else {
                let patterns: Vec<String> = own_emails
                    .iter()
                    .map(|email| format!("%{}%", escape_like(email)))
                    .collect();
                let json = serde_json::to_string(&patterns)
                    .map_err(|e| format!("序列化本机邮箱过滤条件失败: {e}"))?;
                clauses.push(
                    "EXISTS (SELECT 1 FROM json_each(?) AS e WHERE LOWER(m.recipients) LIKE e.value ESCAPE '\\')"
                        .to_string(),
                );
                args.push(json.into());
            }
        }
        if quick_filters.from_contacts {
            if contact_emails_lower.is_empty() {
                clauses.push("1 = 0".to_string());
            } else {
                let patterns: Vec<String> = contact_emails_lower
                    .iter()
                    .map(|email| format!("%{}%", escape_like(email)))
                    .collect();
                let json = serde_json::to_string(&patterns)
                    .map_err(|e| format!("序列化联系人过滤条件失败: {e}"))?;
                clauses.push(
                    "EXISTS (SELECT 1 FROM json_each(?) AS c WHERE LOWER(m.sender) LIKE c.value ESCAPE '\\')"
                        .to_string(),
                );
                args.push(json.into());
            }
        }
        if quick_filters.high_importance {
            clauses.push("m.importance > 0".to_string());
        }
        if quick_filters.tagged {
            clauses.push("TRIM(COALESCE(m.tags, '')) != ''".to_string());
        }
        if let Some(from_ts) = quick_filters.date_from_ts {
            clauses.push("m.date_ts >= ?".to_string());
            args.push(from_ts.into());
        }
        if let Some(to_ts) = quick_filters.date_to_ts {
            clauses.push("m.date_ts < ?".to_string());
            args.push(to_ts.into());
        }

        if parsed.attachment {
            clauses.push("m.has_attachment = 1".to_string());
        }
        if let Some(want_unread) = parsed.unread {
            clauses.push("m.unread = ?".to_string());
            args.push(i64::from(want_unread).into());
        }
        if parsed.starred {
            clauses.push("m.flagged = 1".to_string());
        }
        for val in &parsed.from {
            clauses.push("LOWER(m.sender) LIKE ? ESCAPE '\\'".to_string());
            args.push(format!("%{}%", escape_like(val)).into());
        }
        for val in &parsed.to {
            clauses.push(
                "(LOWER(m.recipients) LIKE ? ESCAPE '\\' OR LOWER(m.cc) LIKE ? ESCAPE '\\')"
                    .to_string(),
            );
            let pat = format!("%{}%", escape_like(val));
            args.push(pat.clone().into());
            args.push(pat.into());
        }
        for val in &parsed.subject {
            clauses.push("LOWER(m.subject) LIKE ? ESCAPE '\\'".to_string());
            args.push(format!("%{}%", escape_like(val)).into());
        }
        for val in &parsed.folder {
            clauses.push(
                "(LOWER(f.name) LIKE ? ESCAPE '\\' OR LOWER(f.path) LIKE ? ESCAPE '\\')"
                    .to_string(),
            );
            let pat = format!("%{}%", escape_like(val));
            args.push(pat.clone().into());
            args.push(pat.into());
        }
        for val in &parsed.tags {
            clauses.push(
                "(',' || REPLACE(LOWER(COALESCE(m.tags, '')), ', ', ',') || ',') LIKE ? ESCAPE '\\'"
                    .to_string(),
            );
            args.push(format!("%,{},%", escape_like(val)).into());
        }
        for term in &parsed.terms {
            if let Some(fts_q) = Self::fts5_term(term) {
                clauses.push(
                    "m.id IN (
                        SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?
                        UNION ALL
                        SELECT rowid FROM messages_index_fts WHERE messages_index_fts MATCH ?
                    )"
                    .to_string(),
                );
                args.push(fts_q.clone().into());
                args.push(fts_q.into());
            } else {
                let term_lower = term.to_lowercase();
                let body_hits = self.find_content_body_hits(&term_lower)?;
                let pat = format!("%{}%", escape_like(&term_lower));
                if body_hits.is_empty() {
                    clauses.push(
                        "(LOWER(m.subject) LIKE ? ESCAPE '\\' OR LOWER(m.sender) LIKE ? ESCAPE '\\' OR LOWER(m.recipients) LIKE ? ESCAPE '\\' OR LOWER(m.preview) LIKE ? ESCAPE '\\' OR LOWER(COALESCE(m.index_text, '')) LIKE ? ESCAPE '\\')"
                            .to_string(),
                    );
                    for _ in 0..5 {
                        args.push(pat.clone().into());
                    }
                } else {
                    let body_hits_json = serde_json::to_string(&body_hits)
                        .map_err(|e| format!("序列化正文命中列表失败: {e}"))?;
                    clauses.push(
                        "(LOWER(m.subject) LIKE ? ESCAPE '\\' OR LOWER(m.sender) LIKE ? ESCAPE '\\' OR LOWER(m.recipients) LIKE ? ESCAPE '\\' OR LOWER(m.preview) LIKE ? ESCAPE '\\' OR LOWER(COALESCE(m.index_text, '')) LIKE ? ESCAPE '\\' OR m.id IN (SELECT value FROM json_each(?)))"
                            .to_string(),
                    );
                    for _ in 0..5 {
                        args.push(pat.clone().into());
                    }
                    args.push(body_hits_json.into());
                }
            }
        }
        Ok(())
    }

    pub(crate) fn list_messages_page_with_options(
        &self,
        local_folder_id: u32,
        external_folder_id: u32,
        req: &FolderPageRequest<'_>,
    ) -> Result<MailPage, String> {
        let parsed = SearchQuery::parse(req.query);
        let mut clauses = vec!["m.folder_id = ?".to_string()];
        let mut args: Vec<rusqlite::types::Value> = vec![i64::from(local_folder_id).into()];
        let filter_input = SearchFilterInput {
            parsed: &parsed,
            quick_filters: req.quick_filters,
            today_start_ts: start_of_today_ts(),
            own_emails: req.own_emails,
            contact_emails_lower: req.contact_emails_lower,
        };
        self.append_search_and_filter_clauses(&filter_input, &mut clauses, &mut args)?;
        let where_sql = clauses.join(" AND ");
        let order_sql = Self::sort_sql_prefixed(req.sort);

        if self.folder_is_inbox(local_folder_id)? {
            let (total, mut items) = self.query_collapsed_thread_page(
                &where_sql,
                &args,
                order_sql,
                "收件箱",
                req.offset,
                req.limit,
            )?;
            self.fill_thread_counts(&mut items);
            return Ok(MailPage {
                folder_id: external_folder_id,
                offset: req.offset,
                total,
                items,
            });
        }

        let total: i64 = self
            .mail_conn
            .query_row(
                &format!(
                    "
                    SELECT COUNT(*)
                    FROM messages m
                    JOIN folders f ON f.id = m.folder_id
                    WHERE {where_sql}
                    "
                ),
                rusqlite::params_from_iter(args.iter()),
                |row| row.get(0),
            )
            .map_err(|e| format!("统计邮件分页总数失败: {e}"))?;

        let mut page_args = args;
        page_args.push((req.limit as i64).into());
        page_args.push((req.offset as i64).into());

        let mut stmt = self
            .mail_conn
            .prepare(&format!(
                "
                SELECT m.id, m.folder_id, f.path, m.uid, m.sender, m.subject,
                       m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                       m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE {where_sql}
                ORDER BY {order_sql}
                LIMIT ? OFFSET ?
                "
            ))
            .map_err(|e| format!("准备分页查询失败: {e}"))?;

        let mut items = stmt
            .query_map(rusqlite::params_from_iter(page_args.iter()), |row| {
                self.map_local_summary_row(row)
            })
            .map_err(|e| format!("执行分页查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析分页结果失败: {e}"))?;
        self.fill_thread_counts(&mut items);

        Ok(MailPage {
            folder_id: external_folder_id,
            offset: req.offset,
            total: total.max(0) as usize,
            items,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn query_role_candidates(
        &self,
        predicate: &str,
        predicate_args: &[rusqlite::types::Value],
        label: &str,
        query: &str,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        own_emails: &[String],
        contact_emails_lower: &[String],
        fetch_limit: usize,
        collapse_threads: bool,
    ) -> Result<(usize, Vec<MessageSummary>), String> {
        let parsed = SearchQuery::parse(query);
        let mut clauses = vec![predicate.to_string()];
        let mut args: Vec<rusqlite::types::Value> = predicate_args.to_vec();
        let filter_input = SearchFilterInput {
            parsed: &parsed,
            quick_filters,
            today_start_ts: start_of_today_ts(),
            own_emails,
            contact_emails_lower,
        };
        self.append_search_and_filter_clauses(&filter_input, &mut clauses, &mut args)?;
        let where_sql = clauses.join(" AND ");
        let order_sql = Self::sort_sql_prefixed(sort);

        if collapse_threads {
            return self.query_collapsed_thread_page(
                &where_sql,
                &args,
                order_sql,
                label,
                0,
                fetch_limit,
            );
        }

        let total: i64 = self
            .mail_conn
            .query_row(
                &format!(
                    "
                    SELECT COUNT(*)
                    FROM messages m
                    JOIN folders f ON f.id = m.folder_id
                    WHERE {where_sql}
                    "
                ),
                rusqlite::params_from_iter(args.iter()),
                |row| row.get(0),
            )
            .map_err(|e| format!("统计{label}总数失败: {e}"))?;

        if fetch_limit == 0 || total <= 0 {
            return Ok((total.max(0) as usize, Vec::new()));
        }

        let mut page_args = args;
        page_args.push((fetch_limit as i64).into());

        let mut stmt = self
            .mail_conn
            .prepare(&format!(
                "
                SELECT m.id, m.folder_id, f.path, m.uid, m.sender, m.subject,
                       m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                       m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                WHERE {where_sql}
                ORDER BY {order_sql}
                LIMIT ?
                "
            ))
            .map_err(|e| format!("准备{label}分页查询失败: {e}"))?;

        let items = stmt
            .query_map(rusqlite::params_from_iter(page_args.iter()), |row| {
                self.map_local_summary_row(row)
            })
            .map_err(|e| format!("执行{label}分页查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析{label}结果失败: {e}"))?;

        Ok((total.max(0) as usize, items))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn query_search_candidates(
        &self,
        parsed: &SearchQuery,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        own_emails: &[String],
        contact_emails_lower: &[String],
        fetch_limit: usize,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<(usize, Vec<MergedMessageCandidate>), String> {
        let (trash_sql, trash_args) =
            self.resolve_role_predicate(FolderRoleKind::Trash, special)?;
        let (junk_sql, junk_args) = self.resolve_role_predicate(FolderRoleKind::Junk, special)?;
        let (archive_sql, archive_args) =
            self.resolve_role_predicate(FolderRoleKind::Archive, special)?;

        let mut clauses: Vec<String> = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if parsed.folder.is_empty() {
            clauses.push(format!("NOT ({trash_sql} OR {junk_sql})"));
            args.extend(trash_args.clone());
            args.extend(junk_args.clone());
        }
        let filter_input = SearchFilterInput {
            parsed,
            quick_filters,
            today_start_ts: start_of_today_ts(),
            own_emails,
            contact_emails_lower,
        };
        self.append_search_and_filter_clauses(&filter_input, &mut clauses, &mut args)?;
        let where_sql = if clauses.is_empty() {
            "1 = 1".to_string()
        } else {
            clauses.join(" AND ")
        };
        let count_sql = format!(
            "
            SELECT COUNT(DISTINCT CASE
                WHEN m.message_id != '' THEN m.message_id
                ELSE 'id:' || CAST(m.id AS TEXT)
            END)
            FROM messages m
            JOIN folders f ON f.id = m.folder_id
            WHERE {where_sql}
            "
        );
        let acc_total: usize = self
            .mail_conn
            .query_row(&count_sql, rusqlite::params_from_iter(args.iter()), |row| {
                row.get::<_, i64>(0)
            })
            .map(|n| n.max(0) as usize)
            .map_err(|e| format!("统计跨文件夹搜索总数失败: {e}"))?;

        if acc_total == 0 || fetch_limit == 0 {
            return Ok((acc_total, Vec::new()));
        }

        let order_sql = Self::sort_sql_bare(sort);
        let sql_limit = i64::try_from(fetch_limit).unwrap_or(i64::MAX);
        let mut query_args = Vec::with_capacity(
            trash_args.len() + junk_args.len() + archive_args.len() + args.len() + 1,
        );
        query_args.extend(trash_args);
        query_args.extend(junk_args);
        query_args.extend(archive_args);
        query_args.extend(args);
        query_args.push(sql_limit.into());
        let sql = format!(
            "
            WITH folder_prio_map AS (
                SELECT f.id,
                       CASE
                           WHEN UPPER(f.path) = 'INBOX' OR f.is_inbox = 1 THEN 0
                           WHEN {trash_sql} OR {junk_sql} THEN 3
                           WHEN {archive_sql} THEN 2
                           ELSE 1
                       END AS prio
                FROM folders f
            ),
            ranked AS (
                SELECT m.id, m.folder_id, f.path AS folder_path, m.uid, m.sender, m.subject,
                       m.preview, m.date_ts, m.date_display, m.unread, m.flagged, m.has_attachment,
                       m.recipients, m.importance, m.tags, m.answered, m.forwarded, m.snoozed_until_ts,
                       m.message_id,
                       fp.prio AS folder_prio,
                       ROW_NUMBER() OVER (
                           PARTITION BY CASE
                               WHEN m.message_id != '' THEN m.message_id
                               ELSE 'id:' || CAST(m.id AS TEXT)
                           END
                           ORDER BY fp.prio ASC, m.id ASC
                       ) AS rn
                FROM messages m
                JOIN folders f ON f.id = m.folder_id
                JOIN folder_prio_map fp ON fp.id = f.id
                WHERE {where_sql}
            )
            SELECT id, folder_id, folder_path, uid, sender, subject,
                   preview, date_ts, date_display, unread, flagged, has_attachment,
                   recipients, importance, tags, answered, forwarded, snoozed_until_ts,
                   message_id, folder_prio
            FROM ranked
            WHERE rn = 1
            ORDER BY {order_sql}
            LIMIT ?
            "
        );
        let mut stmt = self
            .mail_conn
            .prepare(&sql)
            .map_err(|e| format!("准备跨文件夹搜索查询失败: {e}"))?;

        let rows = stmt
            .query_map(rusqlite::params_from_iter(query_args.iter()), |row| {
                let summary = self.map_local_summary_row(row)?;
                let rfc_message_id: String = row.get(18)?;
                let folder_prio: i64 = row.get(19)?;
                Ok(MergedMessageCandidate {
                    summary,
                    rfc_message_id,
                    folder_priority: folder_prio.clamp(0, 3) as u8,
                })
            })
            .map_err(|e| format!("执行跨文件夹搜索查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析跨文件夹搜索结果失败: {e}"))?;
        Ok((acc_total, rows))
    }

    /// Rebuild `messages_index_fts` (and repair B-tree indexes / `messages_fts` if needed)
    /// when SQLite reports FTS5 or index corruption on `mail.db`.
    pub(super) fn repair_mail_index_fts(&mut self) -> Result<(), String> {
        // `messages_index_fts` uses `content=''` (contentless), so FTS5 `'rebuild'` is rejected
        // by SQLite; drop and recreate the virtual table and its delete trigger inside a
        // single transaction so a partial failure cannot leave triggers or tables missing.
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启重建 FTS 索引事务失败: {e}"))?;
        tx.execute_batch(
            "
            DROP TRIGGER IF EXISTS messages_index_ad;
            DROP TABLE IF EXISTS messages_index_fts;
            CREATE VIRTUAL TABLE IF NOT EXISTS messages_index_fts USING fts5(
                index_text,
                content='',
                contentless_delete=1,
                tokenize='unicode61 remove_diacritics 2'
            );
            CREATE TRIGGER IF NOT EXISTS messages_index_ad AFTER DELETE ON messages BEGIN
                DELETE FROM messages_index_fts WHERE rowid = old.id;
            END;
            ",
        )
        .map_err(|e| format!("重建正文 FTS5 表失败: {e}"))?;

        if let Err(err) = tx.execute_batch("REINDEX;") {
            if !is_sqlite_corruption_error(&err) {
                return Err(format!("整理账号索引库失败: {err}"));
            }
            // If `messages_fts` (header FTS) was also corrupted and blocked REINDEX, drop and rebuild it too.
            tx.execute_batch(
                "
                DROP TRIGGER IF EXISTS messages_ai;
                DROP TRIGGER IF EXISTS messages_ad;
                DROP TRIGGER IF EXISTS messages_au;
                DROP TABLE IF EXISTS messages_fts;
                CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                    subject,
                    sender,
                    recipients,
                    preview,
                    content='messages',
                    content_rowid='id',
                    tokenize='unicode61 remove_diacritics 2'
                );
                CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_fts(rowid, subject, sender, recipients, preview)
                    VALUES (new.id, new.subject, new.sender, new.recipients, new.preview);
                END;
                CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, subject, sender, recipients, preview)
                    VALUES ('delete', old.id, old.subject, old.sender, old.recipients, old.preview);
                END;
                CREATE TRIGGER IF NOT EXISTS messages_au
                AFTER UPDATE OF subject, sender, recipients, preview ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, subject, sender, recipients, preview)
                    VALUES ('delete', old.id, old.subject, old.sender, old.recipients, old.preview);
                    INSERT INTO messages_fts(rowid, subject, sender, recipients, preview)
                    VALUES (new.id, new.subject, new.sender, new.recipients, new.preview);
                END;
                REINDEX;
                INSERT INTO messages_fts(messages_fts) VALUES('rebuild');
                ",
            )
            .map_err(|e| format!("重建邮件头 FTS5 索引失败: {e}"))?;
        }

        // Repopulate `messages_index_fts` from header-indexed rows (`messages.index_text`,
        // restricted to `body_loaded = 0` so dirty rows cannot collide on `rowid`)
        // and stream cached cold bodies from `content.db` in batches by `message_id`.
        tx.execute(
            "INSERT INTO messages_index_fts(rowid, index_text)
             SELECT id, index_text FROM messages
             WHERE body_loaded = 0 AND index_text IS NOT NULL AND index_text != ''",
            [],
        )
        .map_err(|e| format!("回填搜索摘要索引失败: {e}"))?;
        if let Some(content_conn) = Self::open_existing_content_conn_from(
            self.dir.as_deref(),
            self.read_only,
            &self.content_conn,
        )? {
            let mut select_stmt = content_conn
                .prepare(
                    "SELECT message_id, body_text FROM message_bodies
                     WHERE message_id > ?1 AND body_text != ''
                     ORDER BY message_id ASC
                     LIMIT ?2",
                )
                .map_err(|e| format!("读取正文缓存以重建索引失败: {e}"))?;
            let mut ins = tx
                .prepare(
                    "INSERT INTO messages_index_fts(rowid, index_text)
                     SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM messages WHERE id = ?1 AND body_loaded = 1)",
                )
                .map_err(|e| format!("准备回填正文索引失败: {e}"))?;
            let mut last_msg_id: i64 = 0;
            const BODY_BACKFILL_BATCH: i64 = 200;
            loop {
                let batch: Vec<(i64, String)> = select_stmt
                    .query_map(params![last_msg_id, BODY_BACKFILL_BATCH], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| format!("遍历正文缓存以重建索引失败: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("解析正文缓存行失败: {e}"))?;
                if batch.is_empty() {
                    break;
                }
                last_msg_id = batch.last().expect("non-empty batch").0;
                for (msg_id, text) in batch {
                    ins.execute(params![msg_id, text])
                        .map_err(|e| format!("回填正文 FTS5 索引失败: {e}"))?;
                }
            }
        }
        tx.commit()
            .map_err(|e| format!("提交重建 FTS 索引事务失败: {e}"))?;
        Ok(())
    }
}

fn store_index_text_step(
    mail_conn: &mut Connection,
    local_msg_id: u32,
    text: &str,
) -> Result<(), SqliteOpError> {
    let tx = mail_conn
        .transaction()
        .map_err(|e| SqliteOpError::from_sqlite("开启搜索正文事务失败", e))?;
    let updated = tx
        .execute(
            "UPDATE messages SET index_text = ?1
             WHERE id = ?2 AND body_loaded = 0 AND index_text IS NULL",
            params![text, local_msg_id],
        )
        .map_err(|e| SqliteOpError::from_sqlite("写入邮件搜索正文失败", e))?;
    if updated > 0 && !text.is_empty() {
        tx.execute(
            "DELETE FROM messages_index_fts WHERE rowid = ?1",
            params![local_msg_id],
        )
        .map_err(|e| SqliteOpError::from_sqlite("清理旧搜索正文 FTS 失败", e))?;
        tx.execute(
            "INSERT INTO messages_index_fts(rowid, index_text) VALUES (?1, ?2)",
            params![local_msg_id, text],
        )
        .map_err(|e| SqliteOpError::from_sqlite("更新 FTS 搜索正文失败", e))?;
    }
    tx.commit()
        .map_err(|e| SqliteOpError::from_sqlite("提交搜索正文事务失败", e))?;
    Ok(())
}
