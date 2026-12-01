//! 账号级「自动清空废纸篓 / 垃圾邮件」（审计第 5 项）。
//!
//! 账号表单里的 [`AccountConfig::auto_empty_trash_days`] /
//! [`AccountConfig::auto_empty_junk_days`] 过去只被保存、从未被执行。这里补上执行者：
//! 账号同步成功后按「账号 + 角色」节流，把**账号有效角色**的废纸篓 / 垃圾邮件里
//! 超过设定天数的邮件永久删除（对齐原 Linux 版 `src/worker/chores.rs` 与
//! `src/worker/imap/sweep.rs`）。
//!
//! 本模块只做纯决策：挑哪些邮件归它管、是否该在这一轮跑、服务端确认后该移除哪几条
//! 本地记录，都能用普通单测验证；真正发请求的部分在 `worker.rs` / `imap_client.rs` /
//! `graph_client.rs`。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::config::AccountConfig;
use crate::{FolderSummary, UnifiedView};

/// 同一账号同一角色完整执行且无错误后，两次自动清空的最小间隔（6 小时）。
///
/// 与原 Linux 版一致：一次账号同步会带动多个文件夹的拉取，没有这道闸门
/// 时同一份「超期邮件」搜索会在一轮同步里被重复请求好几次。它同时满足
/// 「同一账号同一角色一轮同步内只跑一次」的去重要求。
pub const AUTO_EMPTY_MIN_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// 失败或部分失败后进入的短冷却（10 分钟），避免卡死连续重试，也不阻塞下一轮恢复。
pub const AUTO_EMPTY_FAILURE_COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// 自动清空涉及的角色：只有废纸篓与垃圾邮件，其他文件夹一概不碰。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AutoEmptyRole {
    Trash,
    Junk,
}

impl AutoEmptyRole {
    pub const ALL: [Self; 2] = [Self::Trash, Self::Junk];

    /// 中文名，用于日志与状态行。
    pub fn label(self) -> &'static str {
        match self {
            Self::Trash => "废纸篓",
            Self::Junk => "垃圾邮件",
        }
    }

    /// 对应的统一视图角色，用来解析账号的有效特殊文件夹。
    pub fn view(self) -> UnifiedView {
        match self {
            Self::Trash => UnifiedView::Trash,
            Self::Junk => UnifiedView::Junk,
        }
    }

    /// 该角色的保留天数；`0` 表示关闭（历史默认值）。
    pub fn days(self, account: &AccountConfig) -> u32 {
        match self {
            Self::Trash => account.auto_empty_trash_days,
            Self::Junk => account.auto_empty_junk_days,
        }
    }
}

/// 账号配置了非零天数的角色，附带天数。空列表表示这个账号不需要自动清空。
pub fn configured_roles(account: &AccountConfig) -> Vec<(AutoEmptyRole, u32)> {
    AutoEmptyRole::ALL
        .iter()
        .copied()
        .map(|role| (role, role.days(account)))
        .filter(|(_, days)| *days > 0)
        .collect()
}

/// 该角色在本账号对应的文件夹 `(folder_id, folder_path)`：手工指定优先，其次自动检测。
pub fn target_folder(
    account: &AccountConfig,
    folders: &[FolderSummary],
    role: AutoEmptyRole,
) -> Option<(u32, String)> {
    crate::worker::resolve_account_role_folder(account, folders, Some(role.view()))
}

/// 本地缓存里的一条候选邮件（`entered_folder_at` 为该邮件首次进入目标文件夹的时间戳）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoEmptyCandidate {
    pub message_id: u32,
    pub uid: u32,
    pub remote_id: String,
    pub folder_path: String,
    pub entered_folder_at: i64,
}

/// 一轮自动清空的决定：目标文件夹、期限与要删的邮件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoEmptyPlan {
    pub role: AutoEmptyRole,
    pub folder_id: u32,
    pub folder_path: String,
    pub days: u32,
    /// 期限时间戳：早于它的邮件才算超期。
    pub cutoff_ts: i64,
    pub due: Vec<AutoEmptyCandidate>,
}

impl AutoEmptyPlan {
    /// 要删的远端 UID（IMAP 精确删除用）。
    pub fn uids(&self) -> Vec<u32> {
        self.due.iter().map(|c| c.uid).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.due.is_empty()
    }
}

/// `days` 天前的期限时间戳。
pub fn cutoff_ts(days: u32, now_ts: i64) -> i64 {
    now_ts - i64::from(days) * 86_400
}

/// 把时间戳格式化成 Graph `$filter` 要的 RFC 3339（UTC，秒精度）。
pub fn rfc3339(ts: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
        .unwrap_or_else(|| chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap())
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// 纯决策：给定账号、角色、文件夹与候选邮件，算出这一轮要删哪些 UID。
///
/// - `0` 天表示关闭，直接返回 `None`；
/// - 只认目标文件夹里的邮件（其他文件夹、其他角色的废纸篓 / 垃圾邮件都不算）；
/// - 只认移入时间早于期限的邮件，且要求有可信的入夹时间（`entered_folder_at > 0`）。
pub fn plan_deletions(
    account: &AccountConfig,
    role: AutoEmptyRole,
    folders: &[FolderSummary],
    candidates: &[AutoEmptyCandidate],
    now_ts: i64,
) -> Option<AutoEmptyPlan> {
    let days = role.days(account);
    if days == 0 {
        return None;
    }
    let (folder_id, folder_path) = target_folder(account, folders, role)?;
    let cutoff_ts = cutoff_ts(days, now_ts);
    Some(AutoEmptyPlan {
        role,
        folder_id,
        folder_path: folder_path.clone(),
        days,
        cutoff_ts,
        due: select_due(&folder_path, cutoff_ts, candidates),
    })
}

/// 从候选里挑出「就在 `folder_path` 里、且移入该文件夹的时间早于期限」的邮件（按 UID 去重）。
pub fn select_due(
    folder_path: &str,
    cutoff_ts: i64,
    candidates: &[AutoEmptyCandidate],
) -> Vec<AutoEmptyCandidate> {
    let mut seen = HashSet::new();
    candidates
        .iter()
        .filter(|c| c.folder_path == folder_path)
        .filter(|c| c.entered_folder_at > 0 && c.entered_folder_at < cutoff_ts)
        .filter(|c| seen.insert(c.uid))
        .cloned()
        .collect()
}

/// 服务端确认之后的本地清理名单：只返回确认成功的那些邮件的本地 ID。
///
/// 没被确认（失败、超时、被撤回）的邮件必须留在缓存里，下一轮再试；
/// 调用方据此移除本地记录并重算计数。
pub fn confirmed_removals(candidates: &[AutoEmptyCandidate], confirmed_uids: &[u32]) -> Vec<u32> {
    let confirmed: HashSet<u32> = confirmed_uids.iter().copied().collect();
    candidates
        .iter()
        .filter(|c| confirmed.contains(&c.uid))
        .map(|c| c.message_id)
        .collect()
}

/// 删除前复核：在 [`confirmed_removals`] 之上再要求「此刻仍在目标文件夹」。
///
/// 复核用的是清理前重新读取的目标文件夹邮件表：计划与清理之间若发生过移动 /
/// 手动删除，那些记录已经不在列表里，不会再被当成清理对象——否则会误清别的
/// 文件夹里恰好同 UID 的本地记录。
pub fn removals_still_in_folder(
    plan: &AutoEmptyPlan,
    current: &[AutoEmptyCandidate],
    confirmed_uids: &[u32],
) -> Vec<u32> {
    let in_target: Vec<AutoEmptyCandidate> = current
        .iter()
        .filter(|c| c.folder_path == plan.folder_path)
        .cloned()
        .collect();
    confirmed_removals(&in_target, confirmed_uids)
}

#[derive(Clone, Copy, Debug)]
struct ThrottleEntry {
    at: Instant,
    interval: Duration,
    days: u32,
}

/// 按「账号 + 角色」记录的最近运行时刻、冷却时长与配置天数。
#[derive(Default)]
pub struct AutoEmptyThrottle {
    last: HashMap<(u32, AutoEmptyRole), ThrottleEntry>,
}

impl AutoEmptyThrottle {
    /// 这一轮是否该跑。返回 `true` 时先按 [`AUTO_EMPTY_FAILURE_COOLDOWN`] 占位，
    /// 只有完整执行且无错误后才在 [`Self::finish`] 记入 6 小时节流。
    /// 若账号配置天数 `days` 发生变更，原有节流立即失效。
    pub fn begin(&mut self, account_id: u32, role: AutoEmptyRole, days: u32, now: Instant) -> bool {
        if days == 0 {
            self.last.remove(&(account_id, role));
            return false;
        }
        if let Some(entry) = self.last.get(&(account_id, role)) {
            if entry.days == days {
                let fresh = now
                    .checked_duration_since(entry.at)
                    .is_some_and(|elapsed| elapsed < entry.interval);
                if fresh {
                    return false;
                }
            }
        }
        self.last.insert(
            (account_id, role),
            ThrottleEntry {
                at: now,
                interval: AUTO_EMPTY_FAILURE_COOLDOWN,
                days,
            },
        );
        true
    }

    /// 执行完成后更新节流状态：完整执行且无错误时记 [`AUTO_EMPTY_MIN_INTERVAL`]（6 小时），
    /// 失败或部分失败时进入 [`AUTO_EMPTY_FAILURE_COOLDOWN`]（10 分钟）。
    pub fn finish(
        &mut self,
        account_id: u32,
        role: AutoEmptyRole,
        days: u32,
        ok: bool,
        now: Instant,
    ) {
        if days == 0 {
            self.last.remove(&(account_id, role));
            return;
        }
        let interval = if ok {
            AUTO_EMPTY_MIN_INTERVAL
        } else {
            AUTO_EMPTY_FAILURE_COOLDOWN
        };
        self.last.insert(
            (account_id, role),
            ThrottleEntry {
                at: now,
                interval,
                days,
            },
        );
    }
}

fn shared_throttle() -> &'static Mutex<AutoEmptyThrottle> {
    static THROTTLE: OnceLock<Mutex<AutoEmptyThrottle>> = OnceLock::new();
    THROTTLE.get_or_init(|| Mutex::new(AutoEmptyThrottle::default()))
}

/// worker 进程内共享的节流器：同步任务、IDLE 推送与手动刷新可能同时触发清理。
pub fn throttle_begin(account_id: u32, role: AutoEmptyRole, days: u32) -> bool {
    match shared_throttle().lock() {
        Ok(mut guard) => guard.begin(account_id, role, days, Instant::now()),
        // 锁中毒说明另一条线程 panic 了，宁可跳过这一轮也不要静默删除。
        Err(_) => false,
    }
}

/// 通知共享节流器本轮自动清空的最终结果（完整成功记 6 小时，失败/部分失败记 10 分钟）。
pub fn throttle_finish(account_id: u32, role: AutoEmptyRole, days: u32, ok: bool) {
    if let Ok(mut guard) = shared_throttle().lock() {
        guard.finish(account_id, role, days, ok, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::AccountConfig;

    const NOW: i64 = 1_800_000_000;

    fn folder(id: u32, name: &str, path: &str) -> FolderSummary {
        FolderSummary {
            id,
            account_id: 1,
            name: name.to_string(),
            path: path.to_string(),
            unread_count: 0,
            total_count: 0,
            has_more_remote: false,
        }
    }

    fn account() -> AccountConfig {
        AccountConfig {
            id: 1,
            email: "alice@example.com".into(),
            ..Default::default()
        }
    }

    fn folders() -> Vec<FolderSummary> {
        vec![
            folder(1, "收件箱", "INBOX"),
            folder(2, "已删除", "Trash"),
            folder(3, "垃圾邮件", "Junk"),
        ]
    }

    fn candidate(
        message_id: u32,
        uid: u32,
        path: &str,
        entered_folder_at: i64,
    ) -> AutoEmptyCandidate {
        AutoEmptyCandidate {
            message_id,
            uid,
            remote_id: format!("graph-{uid}"),
            folder_path: path.to_string(),
            entered_folder_at,
        }
    }

    #[test]
    fn zero_days_never_runs() {
        let acc = account();
        assert!(configured_roles(&acc).is_empty());
        let deep_past = NOW - 3650 * 86_400;
        let candidates = vec![candidate(10, 10, "Trash", deep_past)];
        assert!(plan_deletions(&acc, AutoEmptyRole::Trash, &folders(), &candidates, NOW).is_none());
        assert!(plan_deletions(&acc, AutoEmptyRole::Junk, &folders(), &candidates, NOW).is_none());
    }

    #[test]
    fn just_past_the_cutoff_is_due_and_fresh_mail_is_kept() {
        let mut acc = account();
        acc.auto_empty_trash_days = 14;
        let cutoff = cutoff_ts(14, NOW);
        let candidates = vec![
            // 刚过期限一秒：要删。
            candidate(1, 101, "Trash", cutoff - 1),
            // 正好到期限：不算超期，保留。
            candidate(2, 102, "Trash", cutoff),
            // 仍在期限内的新邮件：保留。
            candidate(3, 103, "Trash", cutoff + 86_400),
            // 缺少可信接收时间：不动。
            candidate(4, 104, "Trash", 0),
        ];
        let plan =
            plan_deletions(&acc, AutoEmptyRole::Trash, &folders(), &candidates, NOW).unwrap();
        assert_eq!(plan.days, 14);
        assert_eq!(plan.folder_path, "Trash");
        assert_eq!(plan.uids(), vec![101]);
        // 只配了废纸篓，垃圾邮件角色没有配置。
        assert!(plan_deletions(&acc, AutoEmptyRole::Junk, &folders(), &candidates, NOW).is_none());
    }

    #[test]
    fn only_the_target_folder_is_touched() {
        let mut acc = account();
        acc.auto_empty_trash_days = 7;
        acc.auto_empty_junk_days = 7;
        let old = NOW - 60 * 86_400;
        let candidates = vec![
            candidate(1, 1, "INBOX", old),
            candidate(2, 2, "Archive", old),
            candidate(3, 3, "Trash", old),
            candidate(4, 4, "Junk", old),
        ];
        let trash =
            plan_deletions(&acc, AutoEmptyRole::Trash, &folders(), &candidates, NOW).unwrap();
        assert_eq!(trash.uids(), vec![3]);
        let junk = plan_deletions(&acc, AutoEmptyRole::Junk, &folders(), &candidates, NOW).unwrap();
        assert_eq!(junk.uids(), vec![4]);
    }

    #[test]
    fn manual_role_assignment_wins_over_detected_folder() {
        let mut acc = account();
        acc.auto_empty_trash_days = 3;
        acc.special_folders.trash = "INBOX.Bin".into();
        let mut list = folders();
        list.push(folder(9, "Bin", "INBOX.Bin"));
        let old = NOW - 10 * 86_400;
        let candidates = vec![
            candidate(1, 1, "Trash", old),
            candidate(2, 2, "INBOX.Bin", old),
        ];
        let plan = plan_deletions(&acc, AutoEmptyRole::Trash, &list, &candidates, NOW).unwrap();
        assert_eq!(plan.folder_id, 9);
        assert_eq!(plan.uids(), vec![2]);
    }

    #[test]
    fn a_missing_role_folder_skips_the_round() {
        let mut acc = account();
        acc.auto_empty_junk_days = 4;
        // 账号只有废纸篓，没有垃圾邮件文件夹。
        let list = vec![folder(2, "已删除", "Trash")];
        let candidates = vec![candidate(1, 1, "Trash", NOW - 90 * 86_400)];
        assert!(plan_deletions(&acc, AutoEmptyRole::Junk, &list, &candidates, NOW).is_none());
    }

    #[test]
    fn throttle_runs_once_per_round_per_role() {
        let mut throttle = AutoEmptyThrottle::default();
        let start = Instant::now();
        assert!(throttle.begin(1, AutoEmptyRole::Trash, 7, start));
        throttle.finish(1, AutoEmptyRole::Trash, 7, true, start);
        // 同一轮同步里重复触发（同一时刻、以及几秒后）都只跑一次。
        assert!(!throttle.begin(1, AutoEmptyRole::Trash, 7, start));
        assert!(!throttle.begin(1, AutoEmptyRole::Trash, 7, start + Duration::from_secs(30)));
        // 另一个角色、另一个账号各有一份独立的闸门。
        assert!(throttle.begin(1, AutoEmptyRole::Junk, 7, start));
        assert!(throttle.begin(2, AutoEmptyRole::Trash, 7, start));
        // 完整成功后间隔 6 小时才允许再跑。
        assert!(throttle.begin(1, AutoEmptyRole::Trash, 7, start + AUTO_EMPTY_MIN_INTERVAL));
        throttle.finish(
            1,
            AutoEmptyRole::Trash,
            7,
            true,
            start + AUTO_EMPTY_MIN_INTERVAL,
        );
        assert!(!throttle.begin(
            1,
            AutoEmptyRole::Trash,
            7,
            start + AUTO_EMPTY_MIN_INTERVAL + Duration::from_secs(1)
        ));
    }

    #[test]
    fn throttle_enters_short_cooldown_on_failure_and_invalidates_on_days_change() {
        let mut throttle = AutoEmptyThrottle::default();
        let start = Instant::now();
        assert!(throttle.begin(1, AutoEmptyRole::Trash, 30, start));
        // 失败或部分失败时仅进入 10 分钟短冷却，不封锁 6 小时。
        throttle.finish(1, AutoEmptyRole::Trash, 30, false, start);
        assert!(!throttle.begin(1, AutoEmptyRole::Trash, 30, start + Duration::from_secs(60)));
        assert!(throttle.begin(
            1,
            AutoEmptyRole::Trash,
            30,
            start + AUTO_EMPTY_FAILURE_COOLDOWN
        ));
        // 完整成功后记 6 小时节流。
        throttle.finish(
            1,
            AutoEmptyRole::Trash,
            30,
            true,
            start + AUTO_EMPTY_FAILURE_COOLDOWN,
        );
        assert!(!throttle.begin(
            1,
            AutoEmptyRole::Trash,
            30,
            start + AUTO_EMPTY_FAILURE_COOLDOWN + Duration::from_secs(300)
        ));
        // 账号保留天数配置变更时立即使既有节流失效。
        assert!(throttle.begin(
            1,
            AutoEmptyRole::Trash,
            7,
            start + AUTO_EMPTY_FAILURE_COOLDOWN + Duration::from_secs(300)
        ));
    }

    #[test]
    fn partial_failure_keeps_unconfirmed_local_records() {
        let candidates = vec![
            candidate(11, 1, "Trash", 0),
            candidate(12, 2, "Trash", 0),
            candidate(13, 3, "Trash", 0),
        ];
        // 服务端只确认了 1、3：2 的本地记录必须保留。
        assert_eq!(confirmed_removals(&candidates, &[1, 3]), vec![11, 13]);
        // 一封都没确认（全部失败）时不得清任何本地记录。
        assert!(confirmed_removals(&candidates, &[]).is_empty());
    }

    #[test]
    fn removal_rechecks_the_folder_and_keeps_unrelated_mail() {
        let mut acc = account();
        acc.auto_empty_trash_days = 5;
        let old = NOW - 30 * 86_400;
        let due = vec![
            candidate(21, 201, "Trash", old),
            candidate(22, 202, "Trash", old),
        ];
        let plan = plan_deletions(&acc, AutoEmptyRole::Trash, &folders(), &due, NOW).unwrap();
        assert_eq!(plan.uids(), vec![201, 202]);

        // 服务端确认了两封，但清理前 202 已被移动到收件箱（不再在目标文件夹），
        // 因此只清 201；同一份缓存里收件箱的老邮件完全不受影响。
        let current = vec![
            candidate(21, 201, "Trash", old),
            candidate(22, 202, "INBOX", old),
            candidate(31, 301, "INBOX", old),
            candidate(32, 302, "Trash", NOW - 86_400),
        ];
        assert_eq!(
            removals_still_in_folder(&plan, &current, &[201, 202]),
            vec![21]
        );
        // 没在服务端确认名单里的邮件同样不动。
        assert!(removals_still_in_folder(&plan, &current, &[202]).is_empty());
        assert!(removals_still_in_folder(&plan, &current, &[]).is_empty());
    }

    #[test]
    fn only_the_configured_roles_are_scheduled() {
        let mut acc = account();
        acc.auto_empty_junk_days = 0;
        acc.auto_empty_trash_days = 30;
        assert_eq!(configured_roles(&acc), vec![(AutoEmptyRole::Trash, 30)]);
        acc.auto_empty_trash_days = 0;
        assert!(configured_roles(&acc).is_empty());
    }

    #[test]
    fn cutoff_and_filter_timestamps_are_well_formed() {
        assert_eq!(cutoff_ts(7, NOW), NOW - 7 * 86_400);
        let stamp = rfc3339(cutoff_ts(30, NOW));
        assert!(stamp.ends_with('Z'), "{stamp}");
        assert!(
            chrono::DateTime::parse_from_rfc3339(&stamp).is_ok(),
            "{stamp}"
        );
    }
}
