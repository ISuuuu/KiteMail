//! Cross-account scatter-gather query merge, deduplication, and parallel search.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::account_db::{AccountDb, MergedMessageCandidate};
use super::{split_address, StorageCoordinator};
use crate::{MessageSort, MessageSummary};

/// Total order matching SQLite's [`MessageSort`] ORDER BY clauses across accounts.
pub(crate) fn compare_message_summaries(
    sort: MessageSort,
    a: &MessageSummary,
    b: &MessageSummary,
) -> Ordering {
    let newest = || b.date_ts.cmp(&a.date_ts).then_with(|| b.uid.cmp(&a.uid));
    let oldest = || a.date_ts.cmp(&b.date_ts).then_with(|| a.uid.cmp(&b.uid));
    match sort {
        MessageSort::DateNewest => newest(),
        MessageSort::DateOldest => oldest(),
        MessageSort::SenderAsc => a
            .sender
            .to_lowercase()
            .cmp(&b.sender.to_lowercase())
            .then_with(newest),
        MessageSort::SenderDesc => b
            .sender
            .to_lowercase()
            .cmp(&a.sender.to_lowercase())
            .then_with(newest),
        MessageSort::SubjectAsc => a
            .subject
            .to_lowercase()
            .cmp(&b.subject.to_lowercase())
            .then_with(newest),
        MessageSort::SubjectDesc => b
            .subject
            .to_lowercase()
            .cmp(&a.subject.to_lowercase())
            .then_with(newest),
        MessageSort::UnreadFirst => b.unread.cmp(&a.unread).then_with(newest),
        MessageSort::StarredFirst => b.flagged.cmp(&a.flagged).then_with(newest),
        MessageSort::AccountAsc => a.account_id.cmp(&b.account_id).then_with(newest),
        MessageSort::AccountDesc => b.account_id.cmp(&a.account_id).then_with(newest),
        MessageSort::AttachmentFirst => b.has_attachment.cmp(&a.has_attachment).then_with(newest),
        MessageSort::ImportanceFirst => b.importance.cmp(&a.importance).then_with(newest),
        MessageSort::TagsAsc => a
            .tags
            .join(",")
            .to_lowercase()
            .cmp(&b.tags.join(",").to_lowercase())
            .then_with(newest),
        MessageSort::DueAsc => {
            let a_none = a.snoozed_until_ts <= 0;
            let b_none = b.snoozed_until_ts <= 0;
            a_none
                .cmp(&b_none)
                .then_with(|| a.snoozed_until_ts.cmp(&b.snoozed_until_ts))
                .then_with(newest)
        }
        MessageSort::DueDesc => b
            .snoozed_until_ts
            .cmp(&a.snoozed_until_ts)
            .then_with(newest),
        MessageSort::RecipientsAsc => a
            .recipients
            .to_lowercase()
            .cmp(&b.recipients.to_lowercase())
            .then_with(newest),
        MessageSort::RecipientsDesc => b
            .recipients
            .to_lowercase()
            .cmp(&a.recipients.to_lowercase())
            .then_with(newest),
        MessageSort::RepliedFirst => b
            .answered
            .cmp(&a.answered)
            .then_with(|| b.forwarded.cmp(&a.forwarded))
            .then_with(newest),
    }
}

/// Deduplicate cross-account search hits by non-empty RFC `message_id`,
/// preserving the highest folder priority (`Inbox > normal > Archive > Trash/Junk`)
/// and breaking ties by smaller external `id`.
pub(crate) fn dedup_search_candidates(
    candidates: Vec<MergedMessageCandidate>,
) -> Vec<MessageSummary> {
    let mut out: Vec<MergedMessageCandidate> = Vec::with_capacity(candidates.len());
    let mut by_msg_id: HashMap<String, usize> = HashMap::new();

    for cand in candidates {
        if cand.rfc_message_id.is_empty() {
            out.push(cand);
            continue;
        }
        if let Some(&idx) = by_msg_id.get(&cand.rfc_message_id) {
            let existing = &out[idx];
            let replace = (cand.folder_priority, cand.summary.id)
                < (existing.folder_priority, existing.summary.id);
            if replace {
                out[idx] = cand;
            }
        } else {
            let idx = out.len();
            by_msg_id.insert(cand.rfc_message_id.clone(), idx);
            out.push(cand);
        }
    }

    out.into_iter().map(|c| c.summary).collect()
}

/// Pre-aggregated per-account contact statistics (`counts`, `sent_counts`, `names`, `emails`).
#[derive(Default)]
pub(crate) struct ContactAgg {
    pub(crate) counts: HashMap<String, usize>,
    pub(crate) sent_counts: HashMap<String, usize>,
    pub(crate) names: HashMap<String, String>,
    pub(crate) emails: HashMap<String, String>,
}

impl ContactAgg {
    pub(crate) fn add_message_group(
        &mut self,
        sender: &str,
        recipients: &str,
        is_sent: bool,
        count: usize,
    ) {
        if count == 0 {
            return;
        }
        let mut seen_in_message: HashSet<String> = HashSet::new();
        for part in std::iter::once(sender).chain(recipients.split(',')) {
            let (name, email) = split_address(part);
            if !email.contains('@') {
                continue;
            }
            let key = email.to_lowercase();
            if !seen_in_message.insert(key.clone()) {
                continue;
            }
            self.emails.entry(key.clone()).or_insert(email);
            let name_slot = self.names.entry(key.clone()).or_default();
            if name_slot.is_empty() && !name.is_empty() {
                *name_slot = name;
            }
            *self.counts.entry(key.clone()).or_insert(0) += count;
            if is_sent {
                *self.sent_counts.entry(key).or_insert(0) += count;
            }
        }
    }

    pub(crate) fn merge_into(
        &self,
        counts: &mut HashMap<String, usize>,
        sent_counts: &mut HashMap<String, usize>,
        names: &mut HashMap<String, String>,
        emails: &mut HashMap<String, String>,
    ) {
        for (key, &cnt) in &self.counts {
            *counts.entry(key.clone()).or_insert(0) += cnt;
        }
        for (key, &cnt) in &self.sent_counts {
            *sent_counts.entry(key.clone()).or_insert(0) += cnt;
        }
        for (key, email) in &self.emails {
            emails.entry(key.clone()).or_insert_with(|| email.clone());
        }
        for (key, name) in &self.names {
            if !name.is_empty() {
                let slot = names.entry(key.clone()).or_default();
                if slot.is_empty() {
                    *slot = name.clone();
                }
            }
        }
    }
}

/// Execute parallel per-account disk work across `(account_id, slot, account_dir)` tuples
/// using short-lived read-only connections on SQLite WAL mode.
pub(crate) fn parallel_account_disk_query<T: Send>(
    targets: &[(u32, u8, &Path)],
    worker_fn: &(dyn Fn(&AccountDb) -> Result<T, String> + Sync),
) -> Result<Vec<(u32, T)>, String> {
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(targets.len());
        for &(account_id, slot, dir) in targets {
            handles.push(scope.spawn(move || -> Result<(u32, T), String> {
                let _lease = StorageCoordinator::global().acquire_nested_read(dir)?;
                let Some(ro_db) = AccountDb::open_read_only_in_dir(account_id, slot, dir)? else {
                    // Caller ensures mail.db exists or handles missing gracefully via Option;
                    // fallback open in-memory empty schema would hide errors, so use Err only on real DB error.
                    let empty = AccountDb::open_in_memory(account_id, slot)?;
                    return Ok((account_id, worker_fn(&empty)?));
                };
                Ok((account_id, worker_fn(&ro_db)?))
            }));
        }
        let mut results = Vec::with_capacity(handles.len());
        for handle in handles {
            let res = handle
                .join()
                .map_err(|_| "并行跨账号查询线程异常中止".to_string())??;
            results.push(res);
        }
        Ok(results)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_summary(
        id: u32,
        recipients: &str,
        snoozed_until_ts: i64,
        answered: bool,
        forwarded: bool,
        date_ts: i64,
    ) -> MessageSummary {
        MessageSummary {
            id,
            account_id: 1,
            folder_id: 1,
            folder_path: "INBOX".to_string(),
            uid: id,
            sender: "sender@example.com".to_string(),
            subject: "Subj".to_string(),
            preview: String::new(),
            date_ts,
            date_display: String::new(),
            unread: false,
            flagged: false,
            has_attachment: false,
            recipients: recipients.to_string(),
            thread_count: 1,
            importance: 0,
            tags: Vec::new(),
            answered,
            forwarded,
            snoozed_until_ts,
        }
    }

    #[test]
    fn compare_message_summaries_matches_due_recipients_and_replied_orders() {
        let mut items = [
            mk_summary(1, "zoe@x.com", 2_000, false, false, 100),
            mk_summary(2, "alice@x.com", 0, true, false, 200),
            mk_summary(3, "bob@x.com", 1_500, false, true, 300),
        ];

        items.sort_by(|a, b| compare_message_summaries(MessageSort::DueAsc, a, b));
        assert_eq!(
            items.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![3, 1, 2]
        );

        items.sort_by(|a, b| compare_message_summaries(MessageSort::DueDesc, a, b));
        assert_eq!(
            items.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![1, 3, 2]
        );

        items.sort_by(|a, b| compare_message_summaries(MessageSort::RecipientsAsc, a, b));
        assert_eq!(
            items.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![2, 3, 1]
        );

        items.sort_by(|a, b| compare_message_summaries(MessageSort::RecipientsDesc, a, b));
        assert_eq!(
            items.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![1, 3, 2]
        );

        items.sort_by(|a, b| compare_message_summaries(MessageSort::RepliedFirst, a, b));
        assert_eq!(
            items.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![2, 3, 1]
        );
    }
}
