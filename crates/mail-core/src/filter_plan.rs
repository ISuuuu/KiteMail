//! 过滤规则的纯匹配与动作规划。
//!
//! 这一层只做决策，不碰 SQLite 和邮件协议：给定规则与一封邮件的快照，得出
//! 「先执行的不改位置动作（打标签、星标、已读）」和「第一个有效移动」。
//! worker 负责按 [`action_steps`] 的顺序落库与同步服务端，因此顺序规则可以单测。
//!
//! 表单目前每条规则只有一个条件，`FilterRule::match_all` 因此恒为 `true`：
//! 这里按「单条件即全满足」读取，不伪造多条件语义。

use std::collections::{HashMap, HashSet};

use crate::config::{FilterField, FilterMatch, FilterRule};

/// 自动转发的回溯窗口（秒）：超过这个跨度的邮件不再触发新的转发，
/// 避免去重记录无限增长（对齐 Linux 的 `FORWARD_WINDOW_SECS`）。
pub const FORWARD_WINDOW_SECS: i64 = 30 * 24 * 60 * 60;

/// 规划器看到的邮件快照（正文可缺失）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterCandidate {
    /// 作用域邮件 id（可直接用于 `MailRequest`）。
    pub message_id: u32,
    /// 文件夹内 UID（IMAP 递增；Graph 为远端 id 的稳定哈希）。
    pub uid: u32,
    /// 发件人（可能是 `Name <addr>` 形式）。
    pub sender: String,
    /// 收件人（逗号分隔）。
    pub recipients: String,
    /// 抄送人（逗号分隔）。
    pub cc: String,
    pub subject: String,
    /// 列表预览，正文未下载时只用于展示，不参与正文条件求值。
    pub preview: String,
    /// 已缓存的正文纯文本；`None` = 正文尚未下载。
    pub body: Option<String>,
    pub unread: bool,
    pub flagged: bool,
    /// 已有标签。
    pub tags: Vec<String>,
    /// RFC `Message-ID`（转发去重的稳定标识之一）。
    pub rfc_message_id: String,
    /// 邮件时间（Unix 秒，`0` 表示未知）。
    pub date_ts: i64,
    /// 邮件当前所在文件夹路径。
    pub folder_path: String,
}

/// 单条件匹配的求值结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConditionOutcome {
    Matched,
    NotMatched,
    /// 条件需要正文，但正文尚未下载：本轮进入待处理。
    NeedsBody,
}

/// 规则是否依赖正文。
pub fn rule_needs_body(rule: &FilterRule) -> bool {
    matches!(rule.field, FilterField::Body)
}

/// 求值一条规则携带的单条件。
///
/// 表单目前只保存一个条件，`match_all` 因此恒为 `true`；这里按「单条件即
/// 全满足」读取，不伪造多条件语义。比较沿用缓存层的既有语义：统一转小写后
/// 判断，`从` / `收件人` / `主题` 取整段字符串，`正文` 取已缓存的正文纯文本。
pub fn evaluate_condition(rule: &FilterRule, m: &FilterCandidate) -> ConditionOutcome {
    let needle = rule.value.trim().to_lowercase();
    if needle.is_empty() {
        return ConditionOutcome::NotMatched;
    }
    match rule.field {
        FilterField::From => verdict(rule.matcher, &m.sender, &needle),
        // 收件人条件同时看 To 和 Cc，与 Linux 的收件人字段一致。
        FilterField::To => verdict(rule.matcher, &recipients_with_cc(m), &needle),
        FilterField::Subject => verdict(rule.matcher, &m.subject, &needle),
        FilterField::Body => match m.body.as_deref() {
            Some(body) => verdict(rule.matcher, body, &needle),
            None => ConditionOutcome::NeedsBody,
        },
    }
}

fn verdict(matcher: FilterMatch, haystack: &str, needle: &str) -> ConditionOutcome {
    if text_matches(matcher, haystack, needle) {
        ConditionOutcome::Matched
    } else {
        ConditionOutcome::NotMatched
    }
}

/// 收件人 + 抄送，去掉空项后以逗号连接。
fn recipients_with_cc(m: &FilterCandidate) -> String {
    [m.recipients.trim(), m.cc.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// 按匹配方式判断 `haystack` 是否命中已归一化的小写 `needle`。
pub fn text_matches(matcher: FilterMatch, haystack: &str, needle: &str) -> bool {
    let lower = haystack.to_lowercase();
    match matcher {
        FilterMatch::Contains => lower.contains(needle),
        FilterMatch::Equals => lower.trim() == needle,
        FilterMatch::StartsWith => lower.trim_start().starts_with(needle),
        FilterMatch::EndsWith => lower.trim_end().ends_with(needle),
    }
}

/// 一次转发任务：一条规则对一封邮件的一次投递。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardJob {
    /// 去重键：账号 + 稳定邮件标识 + 规则 + 目标。
    pub key: String,
    /// 规则级键（账号 + 规则 + 目标），用于转发起算时间。
    pub rule_key: String,
    /// 目标地址（已归一化为小写、去重、排序）。
    pub targets: Vec<String>,
    /// 规则名，用于日志与反馈。
    pub rule: String,
}

/// 规划出的动作集合。执行顺序见 [`action_steps`]。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterActions {
    /// 要补上的标签（已有标签不再重复）。
    pub tags: Vec<String>,
    /// 标星（已标星则不再处理）。
    pub star: bool,
    /// 标为已读（已读则不再处理）。
    pub mark_read: bool,
    /// 第一个有效移动的目标文件夹路径。
    pub move_to: Option<String>,
    /// 移动目标不可用（文件夹不存在 / 账号没有归档角色）：保留邮件并计失败。
    pub move_error: Option<String>,
    /// 本次应发起的转发（已按去重键过滤）。
    pub forward: Option<ForwardJob>,
    /// 命中的规则要求转发，但用户尚未确认开启真实投递。
    pub forward_blocked: bool,
}

impl FilterActions {
    /// 是否完全没有任何动作（命中但无事可做）。
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty()
            && !self.star
            && !self.mark_read
            && self.move_to.is_none()
            && self.move_error.is_none()
            && self.forward.is_none()
    }
}

/// 规划结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterOutcome {
    /// 没有规则命中。
    Nothing,
    /// 需要正文才能求值：本轮进入待处理，不做任何动作。
    Deferred,
    /// 命中；`actions` 为空表示命中的规则不需要做任何事。
    Matched(FilterActions),
}

/// 拆分正文延后求值后的完整规划结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterPlanResult {
    /// 可立即执行的规划结果（不会因存在缺正文的 `Body` 规则而阻塞其他规则）。
    pub outcome: FilterOutcome,
    /// 是否存在因缺少正文而未能求值的 `Body` 规则，需要保留到待处理集合。
    pub has_deferred_body_rules: bool,
}

/// 规划所需的外部事实。
///
/// 全部是只读数据而不是回调，既能单测，也能安全地跨 `await` 传递。
pub struct FilterPlanContext<'a> {
    /// 当前执行规则的账号邮箱（用于隔离全局规则的转发去重与起算水位）。
    pub account_email: &'a str,
    /// 邮件当前所在文件夹路径。
    pub folder_path: &'a str,
    /// 账号有效归档文件夹路径（`archive` 动作按角色解析的结果）。
    pub archive_path: Option<&'a str>,
    /// 该账号已有的文件夹路径（判断移动目标是否存在）。
    pub folder_paths: &'a [String],
    /// 账号自己的地址（转发回环保护）。
    pub own_addresses: &'a [String],
    /// 当前时间（Unix 秒）。
    pub now: i64,
    /// 转发规则的起算时间（规则键 → Unix 秒）。
    pub forward_starts: &'a HashMap<String, i64>,
    /// 已经转发过的去重键（含仍在发件箱的）。
    pub forward_taken: &'a HashSet<String>,
    /// 用户是否已确认开启自动转发投递。
    pub forward_enabled: bool,
}

impl FilterPlanContext<'_> {
    /// 目标文件夹是否存在于该账号。
    fn folder_exists(&self, path: &str) -> bool {
        let wanted = path.trim();
        self.folder_paths
            .iter()
            .any(|p| p.eq_ignore_ascii_case(wanted))
    }

    fn forward_start(&self, rule_key: &str) -> Option<i64> {
        self.forward_starts.get(rule_key).copied()
    }

    fn forward_taken(&self, key: &str) -> bool {
        self.forward_taken.contains(key)
    }
}

/// 执行顺序：先做不改位置的动作（标签、星标、已读），再转发，最后移动。
///
/// 打标签和标记先于移动，移动后才能带着标签走；转发在移动之前，正文与发件人
/// 仍可从本地缓存取到；移动放在最后，一封邮件在一次执行里只移动一次。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterStep {
    Tag(String),
    Star,
    MarkRead,
    Forward(ForwardJob),
    Move(String),
}

/// 把动作集合展开成有序执行步骤。
pub fn action_steps(actions: &FilterActions) -> Vec<FilterStep> {
    let mut steps = Vec::new();
    for tag in &actions.tags {
        steps.push(FilterStep::Tag(tag.clone()));
    }
    if actions.star {
        steps.push(FilterStep::Star);
    }
    if actions.mark_read {
        steps.push(FilterStep::MarkRead);
    }
    if let Some(job) = &actions.forward {
        steps.push(FilterStep::Forward(job.clone()));
    }
    if let Some(dest) = &actions.move_to {
        steps.push(FilterStep::Move(dest.clone()));
    }
    steps
}

/// 邮件的稳定标识：优先 RFC `Message-ID` + 时间；没有 `Message-ID` 时退回
/// 发件人 + 时间 + 主题（换文件夹后仍保持不变，且同一 `Message-ID` 的不同
/// 邮件按时间区分）。
pub fn message_ref(m: &FilterCandidate) -> String {
    let id = m.rfc_message_id.trim();
    if id.is_empty() {
        format!(
            "noid:{}|{}|{}",
            bare_address(&m.sender),
            m.date_ts,
            m.subject.trim()
        )
    } else {
        format!("{}|{}", id, m.date_ts)
    }
}

/// 规则级的转发键（不含具体邮件）：账号 + 规则 + 目标。
pub fn forward_rule_key(account_email: &str, rule_id: u32, targets: &[String]) -> String {
    format!(
        "{}|{}|{}",
        account_email.trim().to_lowercase(),
        rule_id,
        targets.join(",")
    )
}

/// 单封邮件的转发去重键：账号 + 稳定邮件标识 + 规则 + 目标。
pub fn forward_key(rule_key: &str, reference: &str) -> String {
    format!("{rule_key}|{reference}")
}

/// 取 `Name <addr>` 里的裸地址并转小写。
pub fn bare_address(sender: &str) -> String {
    let trimmed = sender.trim();
    if let (Some(open), Some(close)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if open < close {
            return trimmed[open + 1..close].trim().to_lowercase();
        }
    }
    trimmed.to_lowercase()
}

/// 解析规则里的转发目标：逗号 / 分号分隔，小写、去重、排序。
pub fn parse_forward_targets(raw: &str) -> Vec<String> {
    let mut targets: Vec<String> = raw
        .split([',', ';'])
        .map(|s| bare_address(s.trim()))
        .filter(|s| !s.is_empty())
        .collect();
    targets.sort();
    targets.dedup();
    targets
}

/// 规划一条规则集合对一封邮件的动作（保持旧返回形态，单条缺正文规则不阻塞其他规则）。
///
/// `rules` 已由调用方筛过（启用、账号匹配、匹配值非空），保持配置顺序。
pub fn plan_filter_actions(
    rules: &[&FilterRule],
    m: &FilterCandidate,
    cx: &FilterPlanContext<'_>,
) -> FilterOutcome {
    plan_filter_actions_with_deferred(rules, m, cx).outcome
}

/// 规划一条规则集合对一封邮件的动作，并返回是否仍有缺正文的规则需要延后重试。
pub fn plan_filter_actions_with_deferred(
    rules: &[&FilterRule],
    m: &FilterCandidate,
    cx: &FilterPlanContext<'_>,
) -> FilterPlanResult {
    let mut has_deferred_body_rules = false;
    let mut matching: Vec<&FilterRule> = Vec::new();
    for &rule in rules {
        match evaluate_condition(rule, m) {
            ConditionOutcome::Matched => matching.push(rule),
            ConditionOutcome::NotMatched => {}
            ConditionOutcome::NeedsBody => has_deferred_body_rules = true,
        }
    }
    if matching.is_empty() {
        return FilterPlanResult {
            outcome: if has_deferred_body_rules {
                FilterOutcome::Deferred
            } else {
                FilterOutcome::Nothing
            },
            has_deferred_body_rules,
        };
    }

    let mut actions = FilterActions::default();

    // 标签：多规则命中的标签求和，已有标签不重复添加。
    for rule in &matching {
        let tag = rule.apply_tag.trim();
        if tag.is_empty() {
            continue;
        }
        if m.tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
            || actions.tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
        {
            continue;
        }
        actions.tags.push(tag.to_string());
    }
    actions.star = !m.flagged && matching.iter().any(|r| r.star);
    actions.mark_read = m.unread && matching.iter().any(|r| r.mark_read);

    // 移动：按配置顺序取第一个有效目标，后面的移动不再执行；本封邮件因此
    // 只会移动一次。目标不存在时保留邮件并记录失败，但允许后续规则接管。
    for rule in &matching {
        let Some(dest) = move_destination(rule, cx) else {
            continue;
        };
        if dest.eq_ignore_ascii_case(cx.folder_path.trim()) {
            continue; // 已在目标文件夹
        }
        if !cx.folder_exists(&dest) {
            if actions.move_error.is_none() {
                actions.move_error = Some(format!("目标文件夹「{dest}」不存在"));
            }
            continue;
        }
        actions.move_to = Some(dest);
        break;
    }
    // 声明了归档但账号没有归档角色：同样保留邮件并计失败。
    if actions.move_to.is_none()
        && actions.move_error.is_none()
        && matching
            .iter()
            .any(|r| r.archive && r.move_to_folder.trim().is_empty())
        && cx.archive_path.is_none()
    {
        actions.move_error = Some("账号没有归档文件夹".to_string());
    }

    // 转发：独立于移动，按去重与回环保护挑一条规则。
    for rule in &matching {
        let targets = parse_forward_targets(&rule.forward_to);
        if targets.is_empty() {
            continue;
        }
        if !cx.forward_enabled {
            actions.forward_blocked = true;
            continue;
        }
        if !may_forward(m, cx.own_addresses, &targets) {
            continue;
        }
        // 时间未知的邮件不自动转发；转发从规则起算时间之后到达的信开始。
        if m.date_ts <= 0 || m.date_ts < cx.now - FORWARD_WINDOW_SECS {
            continue;
        }
        let rule_scope_email = if cx.account_email.trim().is_empty() {
            rule.account_email.as_str()
        } else {
            cx.account_email
        };
        let rule_key = forward_rule_key(rule_scope_email, rule.id, &targets);
        if let Some(started) = cx.forward_start(&rule_key) {
            if m.date_ts < started {
                continue;
            }
        }
        let key = forward_key(&rule_key, &message_ref(m));
        if cx.forward_taken(&key) {
            continue;
        }
        actions.forward = Some(ForwardJob {
            key,
            rule_key,
            targets,
            rule: rule_label(rule),
        });
        break;
    }

    FilterPlanResult {
        outcome: FilterOutcome::Matched(actions),
        has_deferred_body_rules,
    }
}

/// 规则的移动目标：显式文件夹优先，其次按账号有效归档角色。
fn move_destination(rule: &FilterRule, cx: &FilterPlanContext<'_>) -> Option<String> {
    let explicit = rule.move_to_folder.trim();
    if !explicit.is_empty() {
        return Some(explicit.to_string());
    }
    if rule.archive {
        return cx.archive_path.map(|p| p.to_string());
    }
    None
}

/// 回环保护：自己的邮件、以及发给自己转发目标的邮件都不再转发。
fn may_forward(m: &FilterCandidate, own: &[String], targets: &[String]) -> bool {
    let from = bare_address(&m.sender);
    if from.is_empty() {
        return false;
    }
    !own.iter().any(|a| bare_address(a) == from) && !targets.contains(&from)
}

/// 规则在日志 / 反馈里的名字。
pub fn rule_label(rule: &FilterRule) -> String {
    let name = rule.name.trim();
    if name.is_empty() {
        format!(
            "{} {} \"{}\"",
            field_label(rule.field),
            match_label(rule.matcher),
            rule.value.trim()
        )
    } else {
        name.to_string()
    }
}

fn field_label(field: FilterField) -> &'static str {
    match field {
        FilterField::From => "发件人",
        FilterField::To => "收件人",
        FilterField::Subject => "主题",
        FilterField::Body => "正文",
    }
}

fn match_label(matcher: FilterMatch) -> &'static str {
    match matcher {
        FilterMatch::Contains => "包含",
        FilterMatch::Equals => "等于",
        FilterMatch::StartsWith => "开头是",
        FilterMatch::EndsWith => "结尾是",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FilterField, FilterMatch};

    fn rule(id: u32, field: FilterField, matcher: FilterMatch, value: &str) -> FilterRule {
        FilterRule {
            id,
            name: format!("规则{id}"),
            account_email: "me@x.org".into(),
            enabled: true,
            match_all: true,
            field,
            matcher,
            value: value.into(),
            ..Default::default()
        }
    }

    fn candidate() -> FilterCandidate {
        FilterCandidate {
            message_id: 11,
            uid: 42,
            sender: "Billing Bot <billing@shop.example>".into(),
            recipients: "Me <ME@x.org>".into(),
            subject: "Monthly Invoice".into(),
            preview: "Your invoice is ready".into(),
            body: Some("Your invoice is attached".into()),
            unread: true,
            flagged: false,
            rfc_message_id: "<m1@shop.example>".into(),
            date_ts: 1_000,
            folder_path: "INBOX".into(),
            ..Default::default()
        }
    }

    /// 规划用的默认外部事实：目标都存在、有归档、无转发起点与去重记录。
    fn ctx<'a>(
        folders: &'a [String],
        starts: &'a HashMap<String, i64>,
        taken: &'a HashSet<String>,
        own: &'a [String],
        archive: Option<&'a str>,
        now: i64,
        forward_enabled: bool,
    ) -> FilterPlanContext<'a> {
        FilterPlanContext {
            account_email: own.first().map(String::as_str).unwrap_or(""),
            folder_path: "INBOX",
            archive_path: archive,
            folder_paths: folders,
            own_addresses: own,
            now,
            forward_starts: starts,
            forward_taken: taken,
            forward_enabled,
        }
    }

    fn plan_with(
        rules: &[FilterRule],
        m: &FilterCandidate,
        cx: &FilterPlanContext<'_>,
    ) -> FilterOutcome {
        let refs: Vec<&FilterRule> = rules.iter().collect();
        plan_filter_actions(&refs, m, cx)
    }

    fn plan(rules: &[FilterRule], m: &FilterCandidate, forward_enabled: bool) -> FilterOutcome {
        let folders = vec![
            "INBOX".to_string(),
            "Archive".to_string(),
            "Receipts".to_string(),
            "Bills".to_string(),
        ];
        let starts = HashMap::new();
        let taken = HashSet::new();
        let own = vec!["me@x.org".to_string()];
        let cx = ctx(
            &folders,
            &starts,
            &taken,
            &own,
            Some("Archive"),
            2_000,
            forward_enabled,
        );
        plan_with(rules, m, &cx)
    }

    fn actions(rules: &[FilterRule], m: &FilterCandidate) -> FilterActions {
        match plan(rules, m, true) {
            FilterOutcome::Matched(a) => a,
            other => panic!("应命中动作，实际 {other:?}"),
        }
    }

    #[test]
    fn four_matchers_read_exact_contains_prefix_and_suffix() {
        let m = candidate();
        let cases = [
            (FilterMatch::Equals, "Monthly Invoice", true),
            (FilterMatch::Equals, "monthly invoice ", true),
            (FilterMatch::Equals, "Monthly", false),
            (FilterMatch::Contains, "invoice", true),
            (FilterMatch::Contains, "receipt", false),
            (FilterMatch::StartsWith, "monthly", true),
            (FilterMatch::StartsWith, "invoice", false),
            (FilterMatch::EndsWith, "INVOICE", true),
            (FilterMatch::EndsWith, "month", false),
        ];
        for (matcher, value, expected) in cases {
            let r = rule(1, FilterField::Subject, matcher, value);
            let got = plan(&[r], &m, true);
            if expected {
                assert!(
                    matches!(got, FilterOutcome::Matched(_)),
                    "{matcher:?} \"{value}\" 应命中"
                );
            } else {
                assert_eq!(
                    got,
                    FilterOutcome::Nothing,
                    "{matcher:?} \"{value}\" 不应命中"
                );
            }
        }
    }

    #[test]
    fn from_and_recipients_conditions_read_the_header_text() {
        let m = candidate();
        let from = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        let to = rule(2, FilterField::To, FilterMatch::Contains, "me@x.org");
        assert!(matches!(
            plan(std::slice::from_ref(&from), &m, true),
            FilterOutcome::Matched(_)
        ));
        assert!(matches!(plan(&[to], &m, true), FilterOutcome::Matched(_)));
        let mut cc = m.clone();
        cc.recipients = String::new();
        cc.cc = "carol@x.org".into();
        let to_cc = rule(3, FilterField::To, FilterMatch::Contains, "carol");
        assert!(matches!(
            plan(&[to_cc], &cc, true),
            FilterOutcome::Matched(_)
        ));
        let missed = rule(4, FilterField::From, FilterMatch::Contains, "nobody");
        assert_eq!(plan(&[missed], &m, true), FilterOutcome::Nothing);
    }

    #[test]
    fn tags_and_flags_come_before_the_last_move() {
        let mut r1 = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        r1.apply_tag = "账单".into();
        r1.star = true;
        r1.mark_read = true;
        r1.move_to_folder = "Receipts".into();
        let mut r2 = rule(2, FilterField::From, FilterMatch::Contains, "billing@");
        r2.apply_tag = "重要".into();
        r2.move_to_folder = "Archive".into();
        let m = candidate();
        let a = actions(&[r1, r2], &m);
        assert_eq!(a.tags, vec!["账单".to_string(), "重要".to_string()]);
        assert!(a.star && a.mark_read);
        assert_eq!(a.move_to.as_deref(), Some("Receipts"));
        assert_eq!(
            action_steps(&a),
            vec![
                FilterStep::Tag("账单".into()),
                FilterStep::Tag("重要".into()),
                FilterStep::Star,
                FilterStep::MarkRead,
                FilterStep::Move("Receipts".into()),
            ]
        );
    }

    #[test]
    fn several_rules_matching_one_message_move_it_once() {
        let mut first = rule(1, FilterField::Subject, FilterMatch::Contains, "invoice");
        first.move_to_folder = "Receipts".into();
        let mut second = rule(2, FilterField::From, FilterMatch::Contains, "billing");
        second.move_to_folder = "Bills".into();
        let mut third = rule(3, FilterField::Body, FilterMatch::Contains, "attached");
        third.move_to_folder = "Bills".into();
        let a = actions(&[first, second, third], &candidate());
        let moves = action_steps(&a)
            .into_iter()
            .filter(|s| matches!(s, FilterStep::Move(_)))
            .count();
        assert_eq!(moves, 1);
        assert_eq!(a.move_to.as_deref(), Some("Receipts"));
    }

    #[test]
    fn a_message_without_a_body_is_deferred() {
        let mut body_rule = rule(1, FilterField::Body, FilterMatch::Contains, "invoice");
        body_rule.mark_read = true;
        let mut m = candidate();
        m.body = None;
        assert_eq!(
            plan(&[body_rule.clone()], &m, true),
            FilterOutcome::Deferred
        );
        // 正文到手后再求值。
        m.body = Some("Your invoice is attached".into());
        assert!(matches!(
            plan(&[body_rule], &m, true),
            FilterOutcome::Matched(_)
        ));
    }

    #[test]
    fn a_missing_target_folder_keeps_the_message_and_counts_a_failure() {
        let mut r = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        r.move_to_folder = "Gone".into();
        r.star = true;
        let folders = vec!["INBOX".to_string(), "Archive".to_string()];
        let starts = HashMap::new();
        let taken = HashSet::new();
        let own = vec!["me@x.org".to_string()];
        let cx = ctx(
            &folders,
            &starts,
            &taken,
            &own,
            Some("Archive"),
            2_000,
            false,
        );
        let FilterOutcome::Matched(a) = plan_with(&[r], &candidate(), &cx) else {
            panic!("应命中");
        };
        assert!(a.move_to.is_none());
        assert!(a.move_error.unwrap().contains("Gone"));
        // 星标不受移动失败影响，仍然执行。
        assert!(a.star);
    }

    #[test]
    fn archive_uses_the_account_archive_role() {
        let mut r = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        r.archive = true;
        assert_eq!(
            actions(&[r.clone()], &candidate()).move_to.as_deref(),
            Some("Archive")
        );
        // 账号没有归档角色：保留邮件并计失败。
        let folders = vec!["INBOX".to_string()];
        let starts = HashMap::new();
        let taken = HashSet::new();
        let own = vec!["me@x.org".to_string()];
        let cx = ctx(&folders, &starts, &taken, &own, None, 2_000, false);
        let FilterOutcome::Matched(a) = plan_with(&[r], &candidate(), &cx) else {
            panic!("应命中");
        };
        assert!(a.move_to.is_none());
        assert!(a.move_error.unwrap().contains("归档"));
    }

    #[test]
    fn a_move_to_the_folder_the_mail_is_already_in_is_skipped() {
        let mut r = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        r.move_to_folder = "inbox".into();
        let a = actions(&[r], &candidate());
        assert!(a.move_to.is_none() && a.move_error.is_none());
    }

    #[test]
    fn forwarding_uses_a_stable_dedup_key() {
        let mut r = rule(7, FilterField::From, FilterMatch::Contains, "billing@");
        r.forward_to = "admin@corp.example, Ops@corp.example".into();
        let m = candidate();
        let a = actions(&[r.clone()], &m);
        let job = a.forward.clone().expect("应规划转发");
        assert_eq!(
            job.targets,
            vec![
                "admin@corp.example".to_string(),
                "ops@corp.example".to_string()
            ]
        );
        assert_eq!(
            job.key,
            forward_key(
                &forward_rule_key("me@x.org", 7, &job.targets),
                &message_ref(&m)
            )
        );
        // 同一封邮件换文件夹后去重键不变；换个时间则是另一封。
        let mut moved = m.clone();
        moved.folder_path = "Other".into();
        assert_eq!(message_ref(&moved), message_ref(&m));
        let mut other = m.clone();
        other.date_ts += 1;
        assert_ne!(message_ref(&other), message_ref(&m));
    }

    #[test]
    fn a_recorded_forward_is_not_repeated() {
        let mut r = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        r.forward_to = "admin@corp.example".into();
        let m = candidate();
        let folders = vec!["INBOX".to_string()];
        let starts = HashMap::new();
        let taken: HashSet<String> = [forward_key(
            &forward_rule_key("me@x.org", 1, &["admin@corp.example".to_string()]),
            &message_ref(&m),
        )]
        .into_iter()
        .collect();
        let own = vec!["me@x.org".to_string()];
        let cx = ctx(&folders, &starts, &taken, &own, None, 2_000, true);
        let FilterOutcome::Matched(a) = plan_with(&[r], &m, &cx) else {
            panic!("应命中");
        };
        assert!(a.forward.is_none());
    }

    #[test]
    fn own_mail_and_mail_from_a_target_are_not_forwarded() {
        // 自己的邮件：命中规则但回环保护拦下转发。
        let mut own_rule = rule(1, FilterField::From, FilterMatch::Contains, "x.org");
        own_rule.forward_to = "admin@corp.example".into();
        let mut own = candidate();
        own.sender = "Me <ME@x.org>".into();
        assert!(actions(&[own_rule], &own).forward.is_none());
        // 来自转发目标的邮件：同样不转发，避免两条规则互转。
        let mut loop_rule = rule(2, FilterField::From, FilterMatch::Contains, "corp.example");
        loop_rule.forward_to = "admin@corp.example".into();
        let mut looped = candidate();
        looped.sender = "Admin <admin@corp.example>".into();
        assert!(actions(&[loop_rule], &looped).forward.is_none());
    }

    #[test]
    fn forwarding_starts_after_the_recorded_start_time() {
        let mut r = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        r.forward_to = "admin@corp.example".into();
        let m = candidate();
        let folders = vec!["INBOX".to_string()];
        let starts: HashMap<String, i64> = [(
            forward_rule_key("me@x.org", 1, &["admin@corp.example".to_string()]),
            1_500,
        )]
        .into_iter()
        .collect();
        let taken = HashSet::new();
        let own = vec!["me@x.org".to_string()];
        let cx = ctx(&folders, &starts, &taken, &own, None, 2_000, true);
        // 起算时间之前的旧邮件不转发。
        assert!(matches!(
            plan_with(&[r.clone()], &m, &cx),
            FilterOutcome::Matched(a) if a.forward.is_none()
        ));
        let mut fresh = m.clone();
        fresh.date_ts = 1_900;
        assert!(matches!(
            plan_with(&[r], &fresh, &cx),
            FilterOutcome::Matched(a) if a.forward.is_some()
        ));
    }

    #[test]
    fn forwarding_stays_off_until_the_user_confirms() {
        let mut r = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        r.forward_to = "admin@corp.example".into();
        let FilterOutcome::Matched(a) = plan(&[r], &candidate(), false) else {
            panic!("应命中");
        };
        assert!(a.forward.is_none() && a.forward_blocked);
    }

    #[test]
    fn mail_older_than_the_forward_window_is_not_forwarded() {
        let mut r = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        r.forward_to = "admin@corp.example".into();
        let folders = vec!["INBOX".to_string()];
        let starts = HashMap::new();
        let taken = HashSet::new();
        let own = vec!["me@x.org".to_string()];
        let m = candidate();
        let cx = ctx(
            &folders,
            &starts,
            &taken,
            &own,
            None,
            m.date_ts + FORWARD_WINDOW_SECS + 1,
            true,
        );
        assert!(matches!(
            plan_with(&[r], &m, &cx),
            FilterOutcome::Matched(a) if a.forward.is_none()
        ));
    }

    #[test]
    fn an_already_tagged_message_adds_nothing_twice() {
        let mut r = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        r.apply_tag = "账单".into();
        let mut m = candidate();
        m.tags = vec!["账单".into()];
        m.flagged = true;
        m.unread = false;
        let a = actions(&[r], &m);
        assert!(a.is_empty());
        assert!(action_steps(&a).is_empty());
    }

    #[test]
    fn global_rule_forward_key_is_isolated_by_executing_account() {
        let mut r = rule(1, FilterField::From, FilterMatch::Contains, "billing@");
        r.account_email = String::new();
        r.forward_to = "admin@corp.example".into();
        let m = candidate();
        let folders = vec!["INBOX".to_string()];
        let starts = HashMap::new();
        let taken = HashSet::new();
        let own_a = vec!["alice@example.com".to_string()];
        let own_b = vec!["bob@example.com".to_string()];
        let cx_a = ctx(&folders, &starts, &taken, &own_a, None, 2_000, true);
        let cx_b = ctx(&folders, &starts, &taken, &own_b, None, 2_000, true);
        let FilterOutcome::Matched(a_act) = plan_with(&[r.clone()], &m, &cx_a) else {
            panic!("应命中");
        };
        let FilterOutcome::Matched(b_act) = plan_with(&[r], &m, &cx_b) else {
            panic!("应命中");
        };
        let job_a = a_act.forward.unwrap();
        let job_b = b_act.forward.unwrap();
        assert_ne!(job_a.rule_key, job_b.rule_key);
        assert_ne!(job_a.key, job_b.key);
        assert!(job_a.rule_key.starts_with("alice@example.com|"));
        assert!(job_b.rule_key.starts_with("bob@example.com|"));
    }

    #[test]
    fn missing_body_rule_does_not_block_non_body_rules() {
        let mut r_body = rule(1, FilterField::Body, FilterMatch::Contains, "invoice");
        r_body.mark_read = true;
        let mut r_from = rule(2, FilterField::From, FilterMatch::Contains, "billing@");
        r_from.apply_tag = "账单".into();
        r_from.star = true;

        let mut m = candidate();
        m.body = None;

        let refs = [&r_body, &r_from];
        let folders = vec!["INBOX".to_string()];
        let starts = HashMap::new();
        let taken = HashSet::new();
        let own = Vec::new();
        let cx = ctx(&folders, &starts, &taken, &own, None, 2_000, false);

        let planned = plan_filter_actions_with_deferred(&refs, &m, &cx);
        assert!(planned.has_deferred_body_rules);
        let FilterOutcome::Matched(actions) = planned.outcome else {
            panic!("正文规则缺正文时，命中的发件人规则应立即规划执行而非整体延后");
        };
        assert_eq!(actions.tags, vec!["账单".to_string()]);
        assert!(actions.star);
        assert!(!actions.mark_read);

        // 仅存在缺正文规则时仍应返回 Deferred
        let only_body = plan_filter_actions_with_deferred(&[&r_body], &m, &cx);
        assert!(only_body.has_deferred_body_rules);
        assert_eq!(only_body.outcome, FilterOutcome::Deferred);
    }
}
