//! 中栏（方案文档第三节 1.2 与五.3）：
//! - 顶部栏 48px（与左栏、右栏严格齐平）：侧栏折叠开关 + 搜索框（即时过滤，Esc 清空）
//!   + 列表计数 + 筛选下拉按钮（全部 / 仅未读 / 仅星标）。
//! - 邮件列表行：行高约 82px（偏好 compact_list 紧凑密度为 64px 且隐藏摘要行）、
//!   外边距 2px 6px、内边距 13px 8px 13px 10px、圆角 12px（对齐 Linux 原版样式）；
//!   左侧 36x36 圆形头像 + 固定 10px 宽未读蓝点占位（保证已读/未读文字严格左对齐）；
//!   右侧三行（发件人 / 主题 / 摘要 + 多账号胶囊），未读加粗；
//!   第 1 行时间旁为会话计数胶囊（B-4，仅会话邮件数 > 1 时显示，对齐原版 .thread-chip）；
//!   已发送 / 草稿视图第 1 行显示「致：收件人」（B-6）；
//!   选中态整行半透明 accent 底（悬停加深），复刻 Linux 原版列表行样式。
//! - 列表滚动到底部时自动预加载下一批邮件（先本地分页，后远端历史邮件）。
//! - 邮件行右键菜单（B-2）：回复 / 回复全部 / 转发、标记已读/未读、加星/取消星标、
//!   归档、标记为垃圾邮件、移动到子菜单、删除、复制邮件正文、查看邮件原文、导出为 .eml
//!   （演示模式保留本地的已读 / 星标 / 回复 / 复制 / 原文 / 导出项，服务端移动类隐藏）；
//!   回收站 / 垃圾邮件文件夹中「标记为垃圾邮件」替换为「非垃圾邮件（移回收件箱）」+
//!   「移回收件箱」（对齐原版 message_row / card_menu 语义）；
//!   草稿视图行右键为「打开草稿 / 删除草稿」。

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{ContextMenu, ContextMenuExt, PopupMenuItem};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::Icon;
use gpui_kit::component::{h_flex, v_flex, Disableable, Selectable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, list, px, rems, AppContext, Context, Div, DragMoveEvent, InteractiveElement, IntoElement,
    KeyDownEvent, ListSizingBehavior, ListState, MouseButton, ParentElement, Pixels, Render,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, WindowControlArea,
};
use kitemail_mail_core::cache::TagItem;
use kitemail_mail_core::config::ListColumn;
use kitemail_mail_core::{LocalDraft, MessageSort, MessageSummary, QuickFilterSet, SearchScope};

use crate::app::{
    ColumnResizeDrag, CurrentView, HylkiApp, PendingRowAction, ReaderPosition, RightPaneMode,
};
use crate::i18n::{current_locale, tr, UiLocale};
use crate::theme;
use crate::ui::effective_state::EffectiveList;
use crate::ui::preferences::PrefTab;
use crate::ui::{avatar, reader_shared, window_controls};

/// WP-08：宽表默认单行高度（36px）。
const WIDE_ROW_HEIGHT: f32 = 36.0;

/// 中栏默认宽度（方案文档：340 ~ 380px；L-2 起可拖拽调整并持久化到偏好）。
pub(crate) const LIST_WIDTH: f32 = 360.0;
/// 顶部栏高度（与左栏 / 右栏统一为 48px）。
const HEADER_HEIGHT: f32 = 48.0;
/// 列表行最小高度：行内容随字体度量自适应增高（三行文本按 gpui 默认
/// 1.618 倍行高需要约 95px，固定 82px 会把带 truncate 的主题行压扁、
/// 中文被竖向裁切），这里只兜底。
const ROW_HEIGHT: f32 = 82.0;
/// 紧凑列表行最小高度（偏好 compact_list，隐藏摘要行，方案文档五.2）。
const COMPACT_ROW_HEIGHT: f32 = 64.0;

const DATE_GROUP_LABELS: [&str; 5] = ["今天", "昨天", "最近 7 天", "最近 14 天", "更早"];

fn date_group_display_label(group: &'static str) -> &'static str {
    match group {
        "今天" => tr("今天", "Today"),
        "昨天" => tr("昨天", "Yesterday"),
        "最近 7 天" => tr("最近 7 天", "Last 7 days"),
        "最近 14 天" => tr("最近 14 天", "Last 14 days"),
        "更早" => tr("更早", "Older"),
        _ => group,
    }
}

fn list_column_display_label(col: ListColumn) -> &'static str {
    match col {
        ListColumn::Star => "★",
        ListColumn::Replied => "↩",
        ListColumn::Attachment => "📎",
        ListColumn::Importance => "!",
        ListColumn::Sender => tr("发件人", "Sender"),
        ListColumn::Recipients => tr("收件人", "Recipients"),
        ListColumn::Correspondents => tr("往来联系人", "Correspondents"),
        ListColumn::Subject => tr("主题", "Subject"),
        ListColumn::Tags => tr("标签", "Tags"),
        ListColumn::Account => tr("账号", "Account"),
        ListColumn::Due => tr("截止日期", "Due"),
        ListColumn::Date => tr("日期", "Date"),
    }
}

/// 邮件列表行拖拽载荷：携带单封或当前多选快照的 `(账号 ID, 邮件 ID)` 列表。
#[derive(Clone)]
pub(crate) struct MessageDragPayload {
    pub(crate) targets: Vec<(u32, u32)>,
    label: SharedString,
}

struct MessageDragPreview {
    label: SharedString,
}

impl Render for MessageDragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        div()
            .px_2()
            .py_1()
            .rounded(px(8.0))
            .border_1()
            .border_color(p.accent)
            .bg(p.surface_raised)
            .text_xs()
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(p.text)
            .child(self.label.clone())
    }
}

/// 仅在存在服务端搜索结果时构造去重表，返回需要追加到列表尾部的远端结果下标。
fn collect_extra_remote_indices(local: &[MessageSummary], remote: &[MessageSummary]) -> Vec<usize> {
    if remote.is_empty() {
        return Vec::new();
    }
    let cap = local.len() + remote.len();
    let mut seen_ids: HashSet<u32> = HashSet::with_capacity(cap);
    let mut seen_uid_keys: HashSet<(u32, u32)> = HashSet::with_capacity(cap);
    for msg in local {
        seen_ids.insert(msg.id);
        seen_uid_keys.insert((msg.account_id, msg.uid));
    }
    let mut extra = Vec::new();
    for (idx, msg) in remote.iter().enumerate() {
        if !seen_ids.contains(&msg.id) && !seen_uid_keys.contains(&(msg.account_id, msg.uid)) {
            seen_ids.insert(msg.id);
            seen_uid_keys.insert((msg.account_id, msg.uid));
            extra.push(idx);
        }
    }
    extra
}

fn local_day_from_ts(ts: i64) -> Option<chrono::NaiveDate> {
    chrono::DateTime::from_timestamp(ts, 0).map(|dt| dt.with_timezone(&chrono::Local).date_naive())
}

fn date_group_index_for_day(date_ts: i64, today: Option<chrono::NaiveDate>) -> usize {
    if date_ts <= 0 {
        return 4;
    }
    let Some(today) = today else {
        return 4;
    };
    let Some(msg_day) = local_day_from_ts(date_ts) else {
        return 4;
    };
    let delta_days = today.signed_duration_since(msg_day).num_days();
    if delta_days <= 0 {
        0
    } else if delta_days == 1 {
        1
    } else if delta_days <= 6 {
        2
    } else if delta_days <= 13 {
        3
    } else {
        4
    }
}

fn compute_date_group_plan<'a>(
    items: impl Iterator<Item = &'a MessageSummary>,
    item_len_hint: usize,
    now_ts: i64,
) -> (Vec<u8>, [usize; 5]) {
    let today = local_day_from_ts(now_ts);
    let mut indices = Vec::with_capacity(item_len_hint);
    let mut counts = [0usize; 5];
    for msg in items {
        let g = date_group_index_for_day(msg.date_ts, today);
        indices.push(g as u8);
        counts[g] += 1;
    }
    (indices, counts)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MessageSourceIndex {
    Page(usize),
    RemoteSearch(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ListRowKind {
    DateHeader {
        group: &'static str,
        count: usize,
        collapsed: bool,
    },
    Draft {
        draft_index: usize,
    },
    Message {
        source: MessageSourceIndex,
        message_id: u32,
        is_collapsed_head: bool,
    },
    ThreadChild {
        parent_id: u32,
        child_index: usize,
        message_id: u32,
        is_last: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListRowModel {
    pub(crate) kind: ListRowKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ListViewSignature {
    drafts_view: bool,
    current_view: CurrentView,
    selected_folder_id: u32,
    demo_mode: bool,
    search_query: String,
    search_scope: SearchScope,
    server_search_query: String,
    list_sort: MessageSort,
    list_group_by_date: bool,
    collapses_threads: bool,
    is_wide: bool,
    compact: bool,
    preview_lines: u8,
    show_subject: bool,
    show_tags_below: bool,
    ui_text_scale_percent: u32,
    now_day: Option<chrono::NaiveDate>,
    page_total: usize,
    page_len: usize,
    remote_len: usize,
    drafts_len: usize,
    expanded_len: usize,
    collapsed_len: usize,
    thread_cache_len: usize,
    pending_removal_len: usize,
    content_hash: u64,
}

/// 中栏虚拟列表预计算视图模型。
#[derive(Clone, Debug, Default)]
pub(crate) struct ListViewModel {
    pub(crate) drafts_view: bool,
    pub(crate) rows: Vec<ListRowModel>,
    pub(crate) message_row_map: HashMap<u32, usize>,
    pub(crate) loaded_count: usize,
    pub(crate) total: usize,
    pub(crate) has_visible_rows: bool,
}

/// 从当前可见列表视图模型提取所有邮件 ID（含分页项、服务端搜索项与展开后的会话子邮件）。
pub(crate) fn visible_message_ids_from_model(model: &ListViewModel) -> Vec<u32> {
    model
        .rows
        .iter()
        .filter_map(|row| match row.kind {
            ListRowKind::Message { message_id, .. }
            | ListRowKind::ThreadChild { message_id, .. } => Some(message_id),
            ListRowKind::DateHeader { .. } | ListRowKind::Draft { .. } => None,
        })
        .collect()
}

/// 计算 Shift+点击范围多选结果，返回 `(新的选中集合, 新的锚点 ID)`。
pub(crate) fn compute_shift_range_selection(
    visible_ids: &[u32],
    anchor_id: Option<u32>,
    target_id: u32,
    additive: bool,
    existing: &HashSet<u32>,
) -> (HashSet<u32>, u32) {
    let mut selected = if additive {
        existing.clone()
    } else {
        HashSet::new()
    };
    if let (Some(anchor), Some(target_idx)) = (
        anchor_id,
        visible_ids.iter().position(|&id| id == target_id),
    ) {
        if let Some(anchor_idx) = visible_ids.iter().position(|&id| id == anchor) {
            let (start, end) = if anchor_idx <= target_idx {
                (anchor_idx, target_idx)
            } else {
                (target_idx, anchor_idx)
            };
            for &id in &visible_ids[start..=end] {
                selected.insert(id);
            }
            return (selected, anchor);
        }
    }
    selected.insert(target_id);
    (selected, target_id)
}

fn format_menu_label(base: &str, bulk_count: Option<usize>) -> String {
    match bulk_count {
        Some(n) if n > 1 => format!("{base} ({n})"),
        _ => base.to_string(),
    }
}

/// 缓存的列表视图模型与结构签名，命中时跳过筛选/去重/日期分组/树展开重算。
#[derive(Clone, Debug, Default)]
pub(crate) struct ListViewModelCache {
    signature: Option<ListViewSignature>,
    pub(crate) model: Arc<ListViewModel>,
    last_synced_width: Option<Pixels>,
    width_refresh_queued_for: Option<Pixels>,
}

impl ListViewModelCache {
    pub(crate) fn invalidate(&mut self) {
        self.signature = None;
    }
}

fn current_now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn mix_u64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn compute_list_view_signature(
    app: &HylkiApp,
    now_ts: i64,
    list_eff: &EffectiveList,
) -> ListViewSignature {
    let effective_query = app.effective_list_query();
    let has_effective_query = !effective_query.trim().is_empty();
    let cross_folder_search = has_effective_query && app.search_scope == SearchScope::AllFolders;
    let drafts_view =
        app.current_view == CurrentView::Drafts && !app.demo_mode && !cross_folder_search;
    let show_tags_below = list_eff.show_subject && list_eff.show_tags && list_eff.tags_below;

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for msg in &app.current_page.items {
        msg.id.hash(&mut hasher);
        msg.account_id.hash(&mut hasher);
        msg.uid.hash(&mut hasher);
        msg.date_ts.hash(&mut hasher);
        msg.thread_count.hash(&mut hasher);
        msg.tags.hash(&mut hasher);
    }
    for msg in &app.server_search_results {
        msg.id.hash(&mut hasher);
        msg.account_id.hash(&mut hasher);
        msg.uid.hash(&mut hasher);
        msg.date_ts.hash(&mut hasher);
        msg.thread_count.hash(&mut hasher);
        msg.tags.hash(&mut hasher);
    }
    for tag in &app.available_tags {
        tag.name.hash(&mut hasher);
        tag.color.hash(&mut hasher);
    }
    if drafts_view {
        for d in &app.drafts {
            d.id.hash(&mut hasher);
            d.updated_at.hash(&mut hasher);
            d.subject.hash(&mut hasher);
            d.body_text.hash(&mut hasher);
        }
    }

    let mut expanded_acc = 0u64;
    for &id in &app.expanded_threads {
        expanded_acc = expanded_acc.wrapping_add(mix_u64(id as u64));
    }
    expanded_acc.hash(&mut hasher);

    let mut collapsed_acc = 0u64;
    for group in &app.collapsed_day_groups {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        group.hash(&mut h);
        collapsed_acc = collapsed_acc.wrapping_add(mix_u64(h.finish()));
    }
    collapsed_acc.hash(&mut hasher);

    let mut thread_cache_acc = 0u64;
    for (&parent_id, children) in &app.thread_children_cache {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        parent_id.hash(&mut h);
        children.len().hash(&mut h);
        for c in children {
            c.id.hash(&mut hasher);
            c.tags.hash(&mut h);
        }
        thread_cache_acc = thread_cache_acc.wrapping_add(mix_u64(h.finish()));
    }
    thread_cache_acc.hash(&mut hasher);

    let mut removal_acc = 0u64;
    for &(aid, mid) in &app.list_session.pending_removal_ids {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        aid.hash(&mut h);
        mid.hash(&mut h);
        removal_acc = removal_acc.wrapping_add(mix_u64(h.finish()));
    }
    removal_acc.hash(&mut hasher);

    ListViewSignature {
        drafts_view,
        current_view: app.current_view,
        selected_folder_id: app.selected_folder_id,
        demo_mode: app.demo_mode,
        search_query: effective_query,
        search_scope: app.search_scope,
        server_search_query: app.server_search_query.clone(),
        list_sort: app.list_sort,
        list_group_by_date: app.prefs.list_group_by_date,
        collapses_threads: app.current_list_collapses_threads(),
        is_wide: !drafts_view && list_eff.layout.is_single_line(),
        compact: list_eff.compact,
        preview_lines: list_eff.preview_lines,
        show_subject: list_eff.show_subject,
        show_tags_below,
        ui_text_scale_percent: kitemail_mail_core::config::clamp_ui_text_scale(
            app.prefs.ui_text_scale_percent,
        ),
        now_day: local_day_from_ts(now_ts),
        page_total: app.current_page.total,
        page_len: app.current_page.items.len(),
        remote_len: app.server_search_results.len(),
        drafts_len: app.drafts.len(),
        expanded_len: app.expanded_threads.len(),
        collapsed_len: app.collapsed_day_groups.len(),
        thread_cache_len: app.thread_children_cache.len(),
        pending_removal_len: app.list_session.pending_removal_ids.len(),
        content_hash: hasher.finish(),
    }
}

fn build_list_view_model(app: &HylkiApp, now_ts: i64) -> ListViewModel {
    let has_search_query = !app.search_query.trim().is_empty();
    let has_effective_query = !app.effective_list_query().trim().is_empty();
    let cross_folder_search = has_effective_query && app.search_scope == SearchScope::AllFolders;
    let drafts_view =
        app.current_view == CurrentView::Drafts && !app.demo_mode && !cross_folder_search;

    if drafts_view {
        let search_key = app.search_query.trim().to_lowercase();
        let mut rows = Vec::new();
        for (draft_index, d) in app.drafts.iter().enumerate() {
            let matched = search_key.is_empty()
                || d.subject.to_lowercase().contains(&search_key)
                || d.body_text.to_lowercase().contains(&search_key);
            if matched {
                rows.push(ListRowModel {
                    kind: ListRowKind::Draft { draft_index },
                });
            }
        }
        let count = rows.len();
        return ListViewModel {
            drafts_view: true,
            rows,
            message_row_map: HashMap::new(),
            loaded_count: count,
            total: count,
            has_visible_rows: count > 0,
        };
    }

    let pending_removal = &app.list_session.pending_removal_ids;
    let extra_remote_indices =
        if has_search_query && app.server_search_query.trim() == app.search_query.trim() {
            collect_extra_remote_indices(&app.current_page.items, &app.server_search_results)
        } else {
            Vec::new()
        };
    let visible_sources: Vec<(MessageSourceIndex, &MessageSummary)> =
        (0..app.current_page.items.len())
            .map(|ix| (MessageSourceIndex::Page(ix), &app.current_page.items[ix]))
            .chain(extra_remote_indices.iter().map(|&ix| {
                (
                    MessageSourceIndex::RemoteSearch(ix),
                    &app.server_search_results[ix],
                )
            }))
            .filter(|(_, msg)| !pending_removal.contains(&(msg.account_id, msg.id)))
            .collect();
    let visible_page_count = visible_sources
        .iter()
        .filter(|(src, _)| matches!(src, MessageSourceIndex::Page(_)))
        .count();
    let hidden_page_count = app
        .current_page
        .items
        .len()
        .saturating_sub(visible_page_count);
    let visible_remote_count = visible_sources.len().saturating_sub(visible_page_count);
    let merged_len = visible_sources.len();
    let show_date_groups = app.prefs.list_group_by_date && app.list_sort.uses_date_groups();
    let (group_indices, group_counts) = if show_date_groups {
        let items_iter = visible_sources.iter().map(|(_, msg)| *msg);
        compute_date_group_plan(items_iter, merged_len, now_ts)
    } else {
        (Vec::new(), [0usize; 5])
    };

    let collapses_threads = app.current_list_collapses_threads();
    let mut rows = Vec::with_capacity(merged_len + 8);
    let mut message_row_map = HashMap::with_capacity(merged_len);
    let mut last_group: Option<usize> = None;

    for (item_idx, (source, msg)) in visible_sources.into_iter().enumerate() {
        let mut group_collapsed = false;
        if show_date_groups {
            let group_idx = group_indices[item_idx] as usize;
            let group = DATE_GROUP_LABELS[group_idx];
            group_collapsed = app.collapsed_day_groups.contains(group);
            if last_group != Some(group_idx) {
                last_group = Some(group_idx);
                rows.push(ListRowModel {
                    kind: ListRowKind::DateHeader {
                        group,
                        count: group_counts[group_idx],
                        collapsed: group_collapsed,
                    },
                });
            }
        }
        if group_collapsed {
            continue;
        }

        let thread_expanded = msg.thread_count > 1 && app.expanded_threads.contains(&msg.id);
        let is_collapsed_head = collapses_threads && msg.thread_count > 1 && !thread_expanded;
        let row_ix = rows.len();
        message_row_map.insert(msg.id, row_ix);
        rows.push(ListRowModel {
            kind: ListRowKind::Message {
                source,
                message_id: msg.id,
                is_collapsed_head,
            },
        });

        if thread_expanded {
            if let Some(children) = app.thread_children_cache.get(&msg.id) {
                let visible_children: Vec<(usize, &MessageSummary)> = children
                    .iter()
                    .enumerate()
                    .filter(|(_, child)| !pending_removal.contains(&(child.account_id, child.id)))
                    .collect();
                let n = visible_children.len();
                for (pos, (child_index, child)) in visible_children.into_iter().enumerate() {
                    let child_row_ix = rows.len();
                    message_row_map.insert(child.id, child_row_ix);
                    rows.push(ListRowModel {
                        kind: ListRowKind::ThreadChild {
                            parent_id: msg.id,
                            child_index,
                            message_id: child.id,
                            is_last: pos + 1 == n,
                        },
                    });
                }
            }
        }
    }

    ListViewModel {
        drafts_view: false,
        rows,
        message_row_map,
        loaded_count: visible_page_count,
        total: app.current_page.total.saturating_sub(hidden_page_count) + visible_remote_count,
        has_visible_rows: merged_len > 0,
    }
}

fn estimated_row_height(
    drafts_view: bool,
    list_eff: &EffectiveList,
    ui_text_scale_percent: u32,
) -> Pixels {
    let scale =
        kitemail_mail_core::config::clamp_ui_text_scale(ui_text_scale_percent) as f32 / 100.0;
    let base_height = if !drafts_view && list_eff.layout.is_single_line() {
        WIDE_ROW_HEIGHT + 2.0
    } else {
        let show_tags_below = list_eff.show_subject && list_eff.show_tags && list_eff.tags_below;
        let subject_h = if list_eff.show_subject { 22.0 } else { 0.0 };
        let tags_h = if show_tags_below { 20.0 } else { 0.0 };
        if list_eff.compact {
            (COMPACT_ROW_HEIGHT + 4.0 - 22.0) + subject_h + tags_h
        } else {
            let preview_h = if list_eff.preview_lines > 0 {
                20.0 + (list_eff.preview_lines - 1) as f32 * 16.0
            } else {
                0.0
            };
            54.0 + subject_h + tags_h + preview_h
        }
    };
    px(base_height * scale)
}

fn can_tail_append(
    prev_sig: &ListViewSignature,
    next_sig: &ListViewSignature,
    old_rows: &[ListRowModel],
    new_rows: &[ListRowModel],
) -> bool {
    let old_len = old_rows.len();
    let new_len = new_rows.len();
    old_len > 0
        && new_len > old_len
        && prev_sig.drafts_view == next_sig.drafts_view
        && prev_sig.is_wide == next_sig.is_wide
        && prev_sig.compact == next_sig.compact
        && prev_sig.preview_lines == next_sig.preview_lines
        && prev_sig.show_subject == next_sig.show_subject
        && prev_sig.show_tags_below == next_sig.show_tags_below
        && prev_sig.ui_text_scale_percent == next_sig.ui_text_scale_percent
        && old_rows == &new_rows[..old_len]
}

fn sync_list_state(list_state: &ListState, row_count: usize, est_height: Pixels) {
    let saved_top = list_state.logical_scroll_top();
    list_state.reset_with_uniform_height(row_count, est_height);
    if saved_top.item_ix > 0 || saved_top.offset_in_item > px(0.0) {
        if saved_top.item_ix < row_count {
            list_state.scroll_to(saved_top);
        } else if row_count > 0 {
            list_state.scroll_to_end();
        }
    }
}

fn ensure_view_model_with(
    app: &mut HylkiApp,
    now_ts: i64,
    list_eff: &EffectiveList,
) -> Arc<ListViewModel> {
    let sig = compute_list_view_signature(app, now_ts, list_eff);
    let sig_matched = app.list_view_cache.signature.as_ref() == Some(&sig);
    let viewport_width = app.list_state.viewport_bounds().size.width;
    let width_changed =
        viewport_width > px(0.0) && app.list_view_cache.last_synced_width != Some(viewport_width);

    if sig_matched
        && app.list_state.item_count() == app.list_view_cache.model.rows.len()
        && !width_changed
    {
        if viewport_width > px(0.0) {
            app.list_view_cache.width_refresh_queued_for = None;
        }
        return Arc::clone(&app.list_view_cache.model);
    }

    let (model, tail_appended) = if sig_matched {
        (Arc::clone(&app.list_view_cache.model), false)
    } else {
        let prev_sig = app.list_view_cache.signature.take();
        let prev_model = Arc::clone(&app.list_view_cache.model);
        let built = Arc::new(build_list_view_model(app, now_ts));
        let is_tail_append = !width_changed
            && app.list_state.item_count() == prev_model.rows.len()
            && app.list_state.item_count() > 0
            && prev_sig
                .as_ref()
                .is_some_and(|prev| can_tail_append(prev, &sig, &prev_model.rows, &built.rows));
        app.list_view_cache.signature = Some(sig);
        app.list_view_cache.model = Arc::clone(&built);
        (built, is_tail_append)
    };

    if tail_appended {
        let old_len = app.list_state.item_count();
        let new_len = model.rows.len();
        app.list_state.splice(old_len..old_len, new_len - old_len);
    } else {
        let est_height =
            estimated_row_height(model.drafts_view, list_eff, app.prefs.ui_text_scale_percent);
        sync_list_state(&app.list_state, model.rows.len(), est_height);
    }
    if viewport_width > px(0.0) {
        app.list_view_cache.last_synced_width = Some(viewport_width);
        app.list_view_cache.width_refresh_queued_for = None;
    }
    model
}

pub(crate) fn ensure_view_model(app: &mut HylkiApp) -> Arc<ListViewModel> {
    let eff_state = app.effective_state();
    ensure_view_model_with(app, current_now_ts(), &eff_state.list)
}

type AccountFoldersEntry = (u32, String, Vec<(String, String)>);

/// 邮件行右键菜单（方案文档五.3 + B-2）。
///
/// `draft` 为 `Some` 时该行是本地草稿行，菜单切换为「打开草稿 / 删除草稿」。
/// `in_trash_or_junk` 时「标记为垃圾邮件」替换为恢复到收件箱的两项（对齐原版）。
#[allow(clippy::too_many_arguments)]
fn row_context_menu(
    row: Stateful<Div>,
    msg: &MessageSummary,
    draft: Option<LocalDraft>,
    cx: &mut Context<HylkiApp>,
) -> ContextMenu<Stateful<Div>> {
    let entity = cx.entity();
    let unread = msg.unread;
    let flagged = msg.flagged;
    let account_id = msg.account_id;
    let message_id = msg.id;
    let folder_id = msg.folder_id;
    let uid = msg.uid;
    let snoozed_until_ts = msg.snoozed_until_ts;
    row.context_menu(move |menu, window, cx| {
        let entity = entity.clone();
        // 菜单的二级子菜单会伸进右侧正文区，而正文 HTML 由 WebView2 子窗口
        // 绘制、压在窗口绘制层之上：与「排序与筛选」弹层一致，菜单打开时让
        // 正文让位（快照顶替），关闭后由订阅恢复。
        let menu_handle = cx.entity();
        entity.update(cx, |app, cx| app.attach_row_menu_popup(menu_handle, cx));
        if let Some(draft) = draft.clone() {
            // 本地草稿行：打开编辑 / 删除草稿（走现有 DeleteLocalDraft）。
            let draft_id = draft.id;
            let entity_for_open = entity.clone();
            let draft_for_open = draft.clone();
            let entity_for_popout = entity.clone();
            let draft_for_popout = draft.clone();
            return menu
                .item(PopupMenuItem::new(tr("打开草稿", "Open draft")).on_click(
                    move |_, window, cx| {
                        entity_for_open.update(cx, |this, cx| {
                            this.open_local_draft(&draft_for_open, window, cx);
                        });
                    },
                ))
                .item(
                    PopupMenuItem::new(tr("在独立窗口中编辑", "Edit in new window")).on_click(
                        move |_, window, cx| {
                            entity_for_popout.update(cx, |this, cx| {
                                this.open_local_draft(&draft_for_popout, window, cx);
                                this.pop_out_compose(cx);
                            });
                        },
                    ),
                )
                .item(PopupMenuItem::new(tr("删除草稿", "Delete draft")).on_click(
                    move |_, _, cx| {
                        entity.update(cx, |this, cx| this.delete_row_draft(draft_id, cx));
                    },
                ));
        }
        let entity_for_flag = entity.clone();
        let entity_for_archive = entity.clone();
        let entity_for_spam = entity.clone();
        let entity_for_move = entity.clone();
        let entity_for_copy_to = entity.clone();
        let entity_for_delete = entity.clone();
        let entity_for_reply = entity.clone();
        let entity_for_reply_all = entity.clone();
        let entity_for_forward = entity.clone();
        let entity_for_edit_new = entity.clone();
        let entity_for_tags = entity.clone();
        let entity_for_snooze = entity.clone();
        let entity_for_add_contact = entity.clone();
        let entity_for_filter = entity.clone();
        let entity_for_copy = entity.clone();
        let entity_for_source = entity.clone();
        let entity_for_eml = entity.clone();
        let (
            demo_mode,
            exporting_eml,
            in_trash_or_junk,
            inbox_path,
            folders_for_move,
            all_folders_for_copy,
            available_tags_for_menu,
            folder_path,
            msg_tags,
            msg_sender,
            msg_subject,
            bulk_count,
        ) = {
            let app = entity.read(cx);
            let account_folders: Vec<(String, String)> = app
                .folders_by_account
                .get(&account_id)
                .map(|list| {
                    list.iter()
                        .map(|f| (f.name.clone(), f.path.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let all_account_folders: Vec<AccountFoldersEntry> = app
                .accounts
                .iter()
                .filter(|a| a.enabled)
                .map(|a| {
                    let folders = app
                        .folders_by_account
                        .get(&a.id)
                        .map(|list| {
                            list.iter()
                                .map(|f| (f.name.clone(), f.path.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    (a.id, app.account_label_for(a.id), folders)
                })
                .collect();
            let summary = app.find_list_summary(message_id);
            let bulk_count = (app.selected_message_ids.len() > 1
                && app.selected_message_ids.contains(&message_id))
            .then_some(app.selected_message_ids.len());
            (
                app.demo_mode,
                app.pending_eml_export == Some(message_id),
                app.folder_is_trash_or_junk(account_id, folder_id),
                app.inbox_folder_path(account_id),
                account_folders,
                all_account_folders,
                app.available_tags.clone(),
                summary.map(|m| m.folder_path.clone()).unwrap_or_default(),
                summary.map(|m| m.tags.clone()).unwrap_or_default(),
                summary.map(|m| m.sender.clone()).unwrap_or_default(),
                summary.map(|m| m.subject.clone()).unwrap_or_default(),
                bulk_count,
            )
        };
        let folder_path: SharedString = folder_path.into();
        let folder_path_for_seen = folder_path.clone();
        let folder_path_for_flag = folder_path.clone();
        let folder_path_for_reply = folder_path.clone();
        let folder_path_for_reply_all = folder_path.clone();
        let folder_path_for_forward = folder_path.clone();
        let folder_path_for_edit_new = folder_path.clone();
        let folder_path_for_copy = folder_path.clone();
        let folder_path_for_source = folder_path.clone();
        let folder_path_for_eml = folder_path.clone();
        let current_folder_path = folder_path.clone();
        let tags_for_menu = msg_tags;
        let sender_for_contact: SharedString = msg_sender.into();
        let sender_for_filter = sender_for_contact.clone();
        let subject_for_filter = msg_subject;
        let entity_for_popout = entity.clone();
        let folder_path_for_popout = folder_path;
        let is_bulk = bulk_count.is_some();
        let entity_for_clear = entity.clone();
        // B-2 顶部：单封邮件时提供独立窗口 / 回复 / 回复全部 / 转发 / 作为新邮件编辑。
        let mut menu = if is_bulk {
            menu
        } else {
            menu.item(
                PopupMenuItem::new(tr("在独立窗口中打开", "Open in new window")).on_click(
                    move |_, _, cx| {
                        entity_for_popout.update(cx, |this, cx| {
                            this.open_message_in_window(
                                account_id,
                                message_id,
                                uid,
                                unread,
                                &folder_path_for_popout,
                                cx,
                            );
                        });
                    },
                ),
            )
            .separator()
            .item(
                PopupMenuItem::new(tr("回复", "Reply")).on_click(move |_, window, cx| {
                    entity_for_reply.update(cx, |this, cx| {
                        this.begin_row_action(
                            PendingRowAction::Reply,
                            account_id,
                            message_id,
                            uid,
                            unread,
                            &folder_path_for_reply,
                            window,
                            cx,
                        );
                    });
                }),
            )
            .item(
                PopupMenuItem::new(tr("回复全部", "Reply all")).on_click(move |_, window, cx| {
                    entity_for_reply_all.update(cx, |this, cx| {
                        this.begin_row_action(
                            PendingRowAction::ReplyAll,
                            account_id,
                            message_id,
                            uid,
                            unread,
                            &folder_path_for_reply_all,
                            window,
                            cx,
                        );
                    });
                }),
            )
            .item(
                PopupMenuItem::new(tr("转发", "Forward")).on_click(move |_, window, cx| {
                    entity_for_forward.update(cx, |this, cx| {
                        this.begin_row_action(
                            PendingRowAction::Forward,
                            account_id,
                            message_id,
                            uid,
                            unread,
                            &folder_path_for_forward,
                            window,
                            cx,
                        );
                    });
                }),
            )
            .item(
                PopupMenuItem::new(tr("作为新邮件编辑", "Edit as new")).on_click(
                    move |_, window, cx| {
                        entity_for_edit_new.update(cx, |this, cx| {
                            this.begin_row_action(
                                PendingRowAction::EditAsNew,
                                account_id,
                                message_id,
                                uid,
                                unread,
                                &folder_path_for_edit_new,
                                window,
                                cx,
                            );
                        });
                    },
                ),
            )
            .separator()
        };
        menu = menu
            .item(
                PopupMenuItem::new(format_menu_label(
                    if unread {
                        tr("标记为已读", "Mark as read")
                    } else {
                        tr("标记为未读", "Mark as unread")
                    },
                    bulk_count,
                ))
                .on_click(move |_, _, cx| {
                    let path = folder_path_for_seen.to_string();
                    entity.update(cx, |this, cx| {
                        if is_bulk {
                            this.batch_set_seen(!unread, cx);
                        } else {
                            this.set_row_seen(account_id, message_id, uid, path, !unread, cx);
                        }
                    });
                }),
            )
            .item(
                PopupMenuItem::new(format_menu_label(
                    if flagged {
                        tr("取消星标", "Remove star")
                    } else {
                        tr("加星标", "Add star")
                    },
                    bulk_count,
                ))
                .on_click(move |_, _, cx| {
                    let path = folder_path_for_flag.to_string();
                    entity_for_flag.update(cx, |this, cx| {
                        if is_bulk {
                            this.batch_set_flagged(!flagged, cx);
                        } else {
                            this.set_row_flagged(account_id, message_id, uid, path, !flagged, cx);
                        }
                    });
                }),
            )
            .submenu(
                format_menu_label(tr("标签", "Tags"), bulk_count),
                window,
                cx,
                move |sub, _, _| {
                    let e_toggle = entity_for_tags.clone();
                    let e_clear = entity_for_tags.clone();
                    let e_manage = entity_for_tags.clone();
                    reader_shared::append_tags_menu_items(
                        sub,
                        &available_tags_for_menu,
                        &tags_for_menu,
                        Rc::new(move |tag_name, _, cx| {
                            e_toggle.update(cx, |this, cx| {
                                if is_bulk {
                                    this.batch_toggle_tag(&tag_name, cx);
                                } else {
                                    this.toggle_message_tag(account_id, message_id, &tag_name, cx);
                                }
                            });
                        }),
                        Some(Rc::new(move |_, cx| {
                            e_clear.update(cx, |this, cx| {
                                if is_bulk {
                                    this.batch_clear_tags(cx);
                                } else {
                                    this.clear_message_tags(account_id, message_id, cx);
                                }
                            });
                        })),
                        Some(Rc::new(move |_, cx| {
                            e_manage.update(cx, |this, cx| {
                                this.open_settings_on_tab(PrefTab::Tags, cx);
                            });
                        })),
                    )
                },
            )
            .submenu(
                format_menu_label(tr("稍后提醒", "Snooze"), bulk_count),
                window,
                cx,
                move |sub, _, _| {
                    let e_sn = entity_for_snooze.clone();
                    crate::ui::reader_shared::append_snooze_menu_items(
                        sub,
                        snoozed_until_ts,
                        Rc::new(move |until_ts, label, _, cx| {
                            e_sn.update(cx, |this, cx| {
                                if is_bulk {
                                    this.batch_snooze(until_ts, label, cx);
                                } else {
                                    this.snooze_message(
                                        account_id, message_id, until_ts, label, cx,
                                    );
                                }
                            });
                        }),
                    )
                },
            );
        // 演示模式仅支持本地 seen / flagged / 回复 / 复制 / 原文 / 导出项；
        // 归档 / 标垃圾 / 移动 / 删除仅真实账号可用。
        if !demo_mode {
            menu = menu.separator().item(
                PopupMenuItem::new(format_menu_label(tr("归档", "Archive"), bulk_count)).on_click(
                    move |_, _, cx| {
                        entity_for_archive.update(cx, |this, cx| {
                            if is_bulk {
                                this.batch_archive(cx);
                            } else {
                                this.archive_message(account_id, message_id, cx);
                            }
                        });
                    },
                ),
            );
            // B-2：回收站 / 垃圾邮件文件夹中把「标记为垃圾邮件」替换为恢复到收件箱两项。
            if in_trash_or_junk {
                let inbox_target = inbox_path.clone().unwrap_or_else(|| "INBOX".to_string());
                let inbox_for_not_spam = inbox_target.clone();
                menu = menu
                    .item(
                        PopupMenuItem::new(format_menu_label(
                            tr("非垃圾邮件（移回收件箱）", "Not spam (move to Inbox)"),
                            bulk_count,
                        ))
                        .on_click(move |_, _, cx| {
                            let p = inbox_for_not_spam.clone();
                            entity_for_spam.update(cx, |this, cx| {
                                if is_bulk {
                                    this.batch_move(p, cx);
                                } else {
                                    this.move_message(account_id, message_id, p, cx);
                                }
                            });
                        }),
                    )
                    .item(
                        PopupMenuItem::new(format_menu_label(
                            tr("移回收件箱", "Move to Inbox"),
                            bulk_count,
                        ))
                        .on_click(move |_, _, cx| {
                            let p = inbox_target.clone();
                            entity_for_move.update(cx, |this, cx| {
                                if is_bulk {
                                    this.batch_move(p, cx);
                                } else {
                                    this.move_message(account_id, message_id, p, cx);
                                }
                            });
                        }),
                    );
            } else {
                menu = menu.item(
                    PopupMenuItem::new(format_menu_label(
                        tr("标记为垃圾邮件", "Mark as spam"),
                        bulk_count,
                    ))
                    .on_click(move |_, _, cx| {
                        entity_for_spam.update(cx, |this, cx| {
                            if is_bulk {
                                this.batch_mark_spam(cx);
                            } else {
                                this.mark_spam_message(account_id, message_id, cx);
                            }
                        });
                    }),
                );
                menu = menu.submenu(
                    format_menu_label(tr("移动到文件夹...", "Move to folder..."), bulk_count),
                    window,
                    cx,
                    move |mut sub, _, _| {
                        if folders_for_move.is_empty() {
                            sub = sub.item(
                                PopupMenuItem::new(tr("暂无可用文件夹", "No folders available"))
                                    .disabled(true),
                            );
                            return sub;
                        }
                        for (fname, fpath) in &folders_for_move {
                            let is_current =
                                !is_bulk && fpath.as_str() == current_folder_path.as_ref();
                            let target_path = fpath.clone();
                            let e_move = entity_for_move.clone();
                            sub = sub.item(
                                PopupMenuItem::new(fname.clone())
                                    .disabled(is_current)
                                    .when(is_current, |item| item.icon(Icon::new(IconName::Check)))
                                    .on_click(move |_, _, cx| {
                                        let p = target_path.clone();
                                        e_move.update(cx, |this, cx| {
                                            if is_bulk {
                                                this.batch_move(p, cx);
                                            } else {
                                                this.move_message(account_id, message_id, p, cx);
                                            }
                                        });
                                    }),
                            );
                        }
                        sub
                    },
                );
            }
            menu = menu.submenu(
                format_menu_label(tr("复制到文件夹...", "Copy to folder..."), bulk_count),
                window,
                cx,
                move |mut sub, _, _| {
                    if all_folders_for_copy.is_empty() {
                        return sub.item(
                            PopupMenuItem::new(tr("暂无可用文件夹", "No folders available"))
                                .disabled(true),
                        );
                    }
                    for (target_acc_id, acc_label, folders) in &all_folders_for_copy {
                        let target_acc_id = *target_acc_id;
                        for (fname, fpath) in folders {
                            let target_path = fpath.clone();
                            let e_cp = entity_for_copy_to.clone();
                            let item_label = if all_folders_for_copy.len() > 1 {
                                format!("{acc_label} / {fname}")
                            } else {
                                fname.clone()
                            };
                            sub = sub.item(PopupMenuItem::new(item_label).on_click(
                                move |_, _, cx| {
                                    let p = target_path.clone();
                                    e_cp.update(cx, |this, cx| {
                                        if is_bulk {
                                            this.batch_copy_to(target_acc_id, p, cx);
                                        } else {
                                            this.copy_message_to(
                                                account_id,
                                                message_id,
                                                target_acc_id,
                                                p,
                                                cx,
                                            );
                                        }
                                    });
                                },
                            ));
                        }
                    }
                    sub
                },
            );
            menu = menu.item(
                PopupMenuItem::new(format_menu_label(tr("删除", "Delete"), bulk_count)).on_click(
                    move |_, _, cx| {
                        entity_for_delete.update(cx, |this, cx| {
                            if is_bulk {
                                this.batch_delete(cx);
                            } else {
                                this.delete_message(account_id, message_id, cx);
                            }
                        });
                    },
                ),
            );
        }
        if is_bulk {
            menu = menu.separator().item(
                PopupMenuItem::new(format_menu_label(
                    tr("取消选择", "Clear selection"),
                    bulk_count,
                ))
                .on_click(move |_, _, cx| {
                    entity_for_clear.update(cx, |this, cx| {
                        this.clear_message_selection(cx);
                    });
                }),
            );
        } else {
            // B-2 + WP-08 底部：添加联系人 / 创建过滤器 / 复制正文 / 查看原文 / 导出 .eml。
            menu = menu
                .separator()
                .item(
                    PopupMenuItem::new(tr("添加发件人到通讯录", "Add sender to Contacts"))
                        .on_click(move |_, _, cx| {
                            let s = sender_for_contact.clone();
                            entity_for_add_contact.update(cx, |this, cx| {
                                this.add_sender_to_contacts(&s, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(tr(
                        "以此邮件创建过滤器...",
                        "Create filter from message...",
                    ))
                    .on_click(move |_, _, cx| {
                        let s = sender_for_filter.clone();
                        let sub = subject_for_filter.clone();
                        entity_for_filter.update(cx, |this, cx| {
                            this.create_filter_from_message(&s, &sub, cx);
                        });
                    }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(tr("复制邮件正文", "Copy message body")).on_click(
                        move |_, window, cx| {
                            entity_for_copy.update(cx, |this, cx| {
                                this.begin_row_action(
                                    PendingRowAction::CopyBody,
                                    account_id,
                                    message_id,
                                    uid,
                                    unread,
                                    &folder_path_for_copy,
                                    window,
                                    cx,
                                );
                            });
                        },
                    ),
                )
                .item(
                    PopupMenuItem::new(tr("查看邮件原文", "View message source")).on_click(
                        move |_, window, cx| {
                            entity_for_source.update(cx, |this, cx| {
                                this.begin_row_action(
                                    PendingRowAction::ViewSource,
                                    account_id,
                                    message_id,
                                    uid,
                                    unread,
                                    &folder_path_for_source,
                                    window,
                                    cx,
                                );
                            });
                        },
                    ),
                )
                .item(
                    PopupMenuItem::new(if exporting_eml {
                        tr("导出中...", "Exporting...")
                    } else {
                        tr("导出为 .eml", "Export as .eml")
                    })
                    .disabled(exporting_eml)
                    .on_click(move |_, _, cx| {
                        let p = folder_path_for_eml.to_string();
                        entity_for_eml.update(cx, |this, cx| {
                            this.request_export_eml(account_id, message_id, uid, p, cx);
                        });
                    }),
                );
        }
        menu
    })
}

/// 列表布局与行内细项全部读第 9 项的有效状态：普通模式的「经典双行」不再被
/// 宽度产生的 `list_wide` 覆盖，专注 `自动` 布局的宽度迟滞在有效状态里完成。
/// 列头与行共用同一份列集合（专注隐藏星标 / 附件图标时连列头一起去掉）。
fn visible_columns(app: &HylkiApp, list: &EffectiveList) -> Vec<ListColumn> {
    app.prefs
        .list_columns_shown()
        .into_iter()
        .filter(|col| !(matches!(col, ListColumn::Star) && !list.show_stars))
        .filter(|col| !(matches!(col, ListColumn::Attachment) && !list.show_attachment_icons))
        .filter(|col| !(matches!(col, ListColumn::Subject) && !list.show_subject))
        .collect()
}

pub(crate) fn ui_text_scale_factor(ui_text_scale_percent: u32) -> f32 {
    kitemail_mail_core::config::clamp_ui_text_scale(ui_text_scale_percent) as f32 / 100.0
}

pub(crate) fn scaled_wide_row_height(ui_text_scale_percent: u32) -> f32 {
    WIDE_ROW_HEIGHT * ui_text_scale_factor(ui_text_scale_percent)
}

pub(crate) fn scaled_preview_max_height(preview_lines: u32, ui_text_scale_percent: u32) -> f32 {
    preview_lines as f32 * 16.0 * ui_text_scale_factor(ui_text_scale_percent)
}

fn format_due_text(
    snoozed_until_ts: i64,
    date_style: &str,
    clock_style: &str,
    now_ts: i64,
) -> String {
    if snoozed_until_ts <= 0 {
        return "—".to_string();
    }
    kitemail_mail_core::format_message_date(snoozed_until_ts, "", date_style, clock_style, now_ts)
}

fn column_sort_for(
    col: ListColumn,
    current_sort: MessageSort,
    show_recipients: bool,
) -> MessageSort {
    match col {
        ListColumn::Date => {
            if current_sort == MessageSort::DateNewest {
                MessageSort::DateOldest
            } else {
                MessageSort::DateNewest
            }
        }
        ListColumn::Due => {
            if current_sort == MessageSort::DueAsc {
                MessageSort::DueDesc
            } else {
                MessageSort::DueAsc
            }
        }
        ListColumn::Recipients => {
            if current_sort == MessageSort::RecipientsAsc {
                MessageSort::RecipientsDesc
            } else {
                MessageSort::RecipientsAsc
            }
        }
        ListColumn::Sender | ListColumn::Correspondents => {
            if show_recipients {
                if current_sort == MessageSort::RecipientsAsc {
                    MessageSort::RecipientsDesc
                } else {
                    MessageSort::RecipientsAsc
                }
            } else if current_sort == MessageSort::SenderAsc {
                MessageSort::SenderDesc
            } else {
                MessageSort::SenderAsc
            }
        }
        ListColumn::Subject => {
            if current_sort == MessageSort::SubjectAsc {
                MessageSort::SubjectDesc
            } else {
                MessageSort::SubjectAsc
            }
        }
        ListColumn::Account => {
            if current_sort == MessageSort::AccountAsc {
                MessageSort::AccountDesc
            } else {
                MessageSort::AccountAsc
            }
        }
        ListColumn::Star => MessageSort::StarredFirst,
        ListColumn::Attachment => MessageSort::AttachmentFirst,
        ListColumn::Importance => MessageSort::ImportanceFirst,
        ListColumn::Tags => MessageSort::TagsAsc,
        ListColumn::Replied => MessageSort::RepliedFirst,
    }
}

fn column_sort_arrow(
    col: ListColumn,
    current_sort: MessageSort,
    show_recipients: bool,
) -> Option<&'static str> {
    match (col, current_sort) {
        (ListColumn::Date, MessageSort::DateNewest) => Some(" ▾"),
        (ListColumn::Date, MessageSort::DateOldest) => Some(" ▴"),
        (ListColumn::Due, MessageSort::DueAsc) => Some(" ▴"),
        (ListColumn::Due, MessageSort::DueDesc) => Some(" ▾"),
        (ListColumn::Recipients, MessageSort::RecipientsAsc) => Some(" ▴"),
        (ListColumn::Recipients, MessageSort::RecipientsDesc) => Some(" ▾"),
        (ListColumn::Sender | ListColumn::Correspondents, MessageSort::RecipientsAsc)
            if show_recipients =>
        {
            Some(" ▴")
        }
        (ListColumn::Sender | ListColumn::Correspondents, MessageSort::RecipientsDesc)
            if show_recipients =>
        {
            Some(" ▾")
        }
        (ListColumn::Sender | ListColumn::Correspondents, MessageSort::SenderAsc)
            if !show_recipients =>
        {
            Some(" ▴")
        }
        (ListColumn::Sender | ListColumn::Correspondents, MessageSort::SenderDesc)
            if !show_recipients =>
        {
            Some(" ▾")
        }
        (ListColumn::Subject, MessageSort::SubjectAsc) => Some(" ▴"),
        (ListColumn::Subject, MessageSort::SubjectDesc) => Some(" ▾"),
        (ListColumn::Account, MessageSort::AccountAsc) => Some(" ▴"),
        (ListColumn::Account, MessageSort::AccountDesc) => Some(" ▾"),
        (ListColumn::Star, MessageSort::StarredFirst) => Some(" ▾"),
        (ListColumn::Attachment, MessageSort::AttachmentFirst) => Some(" ▾"),
        (ListColumn::Importance, MessageSort::ImportanceFirst) => Some(" ▾"),
        (ListColumn::Tags, MessageSort::TagsAsc) => Some(" ▴"),
        (ListColumn::Replied, MessageSort::RepliedFirst) => Some(" ▾"),
        _ => None,
    }
}

fn column_resizable(col: ListColumn) -> bool {
    matches!(
        col,
        ListColumn::Sender
            | ListColumn::Recipients
            | ListColumn::Correspondents
            | ListColumn::Account
            | ListColumn::Tags
            | ListColumn::Date
            | ListColumn::Due
    )
}

/// 解析列表行标签胶囊的底色与文字色：选中行用高对比度反白；
/// 非选中行优先匹配设置中对应标签颜色，未匹配时回退主题 `accent`。
pub(crate) fn resolve_tag_pill_colors(
    tag_name: &str,
    available_tags: &[TagItem],
    active_sel: bool,
    p: &theme::HylkiPalette,
) -> (gpui_kit::Hsla, gpui_kit::Hsla) {
    if active_sel {
        return (p.accent_fg.opacity(0.20), p.accent_fg);
    }
    if let Some(color) = available_tags
        .iter()
        .find(|item| item.name.eq_ignore_ascii_case(tag_name))
        .and_then(|item| avatar::parse_hex_color(&item.color))
    {
        return (color.opacity(0.15), color);
    }
    (p.accent_soft(), p.accent)
}

/// 卡片行与宽表共用的标签胶囊渲染（最多展示 2 个标签）。
fn tag_pills(
    tags: &[String],
    available_tags: &[TagItem],
    active_sel: bool,
    p: &theme::HylkiPalette,
) -> Vec<gpui_kit::AnyElement> {
    tags.iter()
        .take(2)
        .map(|t| {
            let (bg, fg) = resolve_tag_pill_colors(t, available_tags, active_sel, p);
            div()
                .flex_shrink_0()
                .px_1p5()
                .py_0p5()
                .rounded_full()
                .text_size(rems(0.6875))
                .bg(bg)
                .text_color(fg)
                .child(SharedString::from(t.clone()))
                .into_any_element()
        })
        .collect()
}

/// WP-08：宽表列头栏（`.list-headings-bar`）：显示有效列集合，点击排序，拖拽分隔线调宽。
fn render_headings_bar(
    app: &HylkiApp,
    p: &theme::HylkiPalette,
    list: &EffectiveList,
    wide_columns: &[(ListColumn, f32)],
    show_recipients: bool,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let current_sort = app.list_sort;
    let show_avatars = list.show_avatars;

    let mut bar = h_flex()
        .id("list-headings-bar")
        .w_full()
        .h(px(
            28.0 * ui_text_scale_factor(app.prefs.ui_text_scale_percent)
        ))
        .flex_shrink_0()
        .px(px(14.0))
        .gap_2()
        .items_center()
        .border_b_1()
        .border_color(p.border)
        .bg(p.surface)
        .on_drag_move(
            cx.listener(|this, event: &DragMoveEvent<ColumnResizeDrag>, _, cx| {
                this.on_column_drag_move(event, cx);
            }),
        );

    if show_avatars {
        bar = bar.child(div().w(px(18.0)).flex_shrink_0());
    }
    // 未读圆点占位
    bar = bar.child(div().w(px(10.0)).flex_shrink_0());

    for &(col, width) in wide_columns {
        let arrow = column_sort_arrow(col, current_sort, show_recipients);
        let is_sorted = arrow.is_some();
        let next_sort = column_sort_for(col, current_sort, show_recipients);
        let label_text = match col {
            ListColumn::Sender if show_recipients => tr("收件人", "Recipients"),
            _ => list_column_display_label(col),
        };
        let heading_text = format!("{label_text}{}", arrow.unwrap_or(""));

        let mut cell = h_flex()
            .id(("heading-col", col as usize))
            .h_full()
            .items_center()
            .relative()
            .cursor_pointer()
            .text_xs()
            .font_weight(if is_sorted {
                gpui_kit::FontWeight::SEMIBOLD
            } else {
                gpui_kit::FontWeight::MEDIUM
            })
            .text_color(if is_sorted { p.accent } else { p.text_muted })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_list_sort(next_sort, cx);
            }));

        if col == ListColumn::Subject {
            cell = cell.flex_1().min_w(px(80.0));
        } else {
            cell = cell.w(px(width)).flex_shrink_0();
        }

        let align_right = matches!(col, ListColumn::Date | ListColumn::Due);
        let label_el = div()
            .flex_1()
            .min_w_0()
            .truncate()
            .when(align_right, |d| d.text_right())
            .child(SharedString::from(heading_text));
        cell = cell.child(label_el);

        if column_resizable(col) {
            let drag_payload = ColumnResizeDrag {
                column: col,
                start_x: 0.0,
                start_width: width,
            };
            cell = cell.child(
                div()
                    .id(("col-resize", col as usize))
                    .w(px(6.0))
                    .h_full()
                    .flex_shrink_0()
                    .cursor_col_resize()
                    .hover(|s| s.bg(p.accent.opacity(0.6)))
                    .on_drag(drag_payload, move |drag, position, _, cx| {
                        let updated = ColumnResizeDrag {
                            column: drag.column,
                            start_x: position.x.as_f32(),
                            start_width: drag.start_width,
                        };
                        cx.new(|_| updated)
                    }),
            );
        }

        bar = bar.child(cell);
    }

    bar.into_any_element()
}

struct RowRenderShared<'a> {
    show_account_tag: bool,
    show_recipients: bool,
    list_focused: bool,
    now_ts: i64,
    ui_text_scale_percent: u32,
    list: EffectiveList,
    wide_columns: &'a [(ListColumn, f32)],
    date_style: &'a str,
    clock_style: &'a str,
}

/// 列表行（圆角卡片 / 宽表单行表格）。
///
/// P3 状态参数：`list_focused` 为「列表持焦点」近似态（见 render 中的计算），
/// `kbd_cursor` 为键盘游标行（对齐 Linux .kbd-cursor）。
#[allow(clippy::too_many_arguments)]
fn message_row(
    app: &HylkiApp,
    msg: &MessageSummary,
    draft: Option<LocalDraft>,
    is_selected: bool,
    kbd_cursor: bool,
    shared: &RowRenderShared<'_>,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> ContextMenu<Stateful<Div>> {
    // 行内细项（布局 / 头像 / 主题 / 标签 / 摘要 / 星标 / 附件）统一读有效状态，
    // 与列头、摘要区域共用同一份，避免各入口各自读偏好。
    let list = &shared.list;
    let is_wide = list.layout.is_single_line();
    let account_id = msg.account_id;
    let msg_id = msg.id;
    let uid = msg.uid;
    let unread = msg.unread;
    let (sender_name, sender_email) = crate::app::split_sender(&msg.sender);
    let display_name = if sender_name.is_empty() {
        msg.sender.clone()
    } else {
        sender_name
    };
    // B-6：已发送 / 草稿视图第 1 行显示「致：收件人」（多个收件人由 truncate 截断）。
    let show_recipients = shared.show_recipients;
    let recipients_text = msg.recipients.trim();
    let first_line = if show_recipients && !recipients_text.is_empty() {
        if current_locale() == UiLocale::EnUs {
            format!("To: {recipients_text}")
        } else {
            format!("致：{recipients_text}")
        }
    } else {
        display_name.clone()
    };
    // 头像取色键优先用发件人自身邮箱，缺失时才读账号邮箱。
    let avatar_key = if sender_email.is_empty() {
        app.account_email_for(account_id).to_string()
    } else {
        sender_email
    };
    // 偏好「列表密度」：紧凑模式行高约 64px 且隐藏摘要行（方案文档五.2）；
    // 第 9 项：密度与布局分开，专注模式的列表布局不再改写普通紧凑密度。
    let compact = list.compact;
    let (acc_label, acc_color) =
        if shared.show_account_tag && !is_wide && !compact && list.preview_lines > 0 {
            (
                app.account_label_for(account_id),
                app.account_color_for(account_id).unwrap_or(p.accent),
            )
        } else {
            (String::new(), p.accent)
        };
    // WP-01：选中行双态（对齐 Linux theme.rs install_scheme_css 高优先级动态
    // 样式与 styles.css row:selected 区块）：列表持焦点时选中行是 100% accent
    // 纯色底，行上文字 / 图标全部反白 accent_fg；焦点离开列表（阅读器 / 写信
    // 器 / 文本输入）时选中行退为中性灰 alpha(@window_fg_color, 0.14)，文字保
    // 持正文色（dimming, never vanishing，如同侧栏选中项）。
    let list_focused = shared.list_focused;
    let active_sel = is_selected && list_focused;
    let inactive_sel = is_selected && !list_focused;
    let is_thread_expanded = app.expanded_threads.contains(&msg_id);
    let drag_payload = (draft.is_none() && !app.demo_mode).then(|| {
        let bulk = app.selected_message_ids.len() > 1 && app.selected_message_ids.contains(&msg_id);
        let mut targets: Vec<(u32, u32)> = if bulk {
            app.selected_target_summaries()
                .into_iter()
                .map(|m| (m.account_id, m.id))
                .collect()
        } else {
            Vec::new()
        };
        if targets.is_empty() {
            targets.push((account_id, msg_id));
        }
        let count = targets.len();
        let label = if count > 1 {
            if current_locale() == UiLocale::EnUs {
                format!("{count} messages")
            } else {
                format!("{count} 封邮件")
            }
        } else if msg.subject.trim().is_empty() {
            tr("(无主题)", "(No subject)").to_string()
        } else {
            msg.subject.clone()
        };
        MessageDragPayload {
            targets,
            label: SharedString::from(label),
        }
    });
    let date_text = kitemail_mail_core::format_message_date(
        msg.date_ts,
        &msg.date_display,
        shared.date_style,
        shared.clock_style,
        shared.now_ts,
    );

    let row_base = h_flex()
        .id(("msg", msg_id))
        .flex_shrink_0()
        .when(is_wide, |r| {
            r.h(px(scaled_wide_row_height(shared.ui_text_scale_percent)))
                .mx(px(6.0))
                .px(px(8.0))
                .gap_2()
                .rounded(px(8.0))
        })
        .when(!is_wide, |r| {
            r.min_h(px(if compact {
                COMPACT_ROW_HEIGHT
            } else {
                ROW_HEIGHT
            }))
            // 外边距 / 内边距 / 圆角对齐 Linux 原版（水平 margin 6px、padding 13 8 13 10、radius 12px；垂直间距由虚拟行外包装控制）。
            .mx(px(6.0))
            .pt(px(13.0))
            .pr(px(8.0))
            .pb(px(13.0))
            .pl(px(10.0))
            .gap_2()
            .rounded(px(12.0))
        })
        // 头像在整行垂直居中（对齐原版 avatar valign center）；文本列 h_full 撑满不受影响。
        .items_center()
        .cursor_pointer()
        .overflow_hidden()
        // WP-01 状态底色矩阵（对齐 Linux theme.rs install_scheme_css 与
        // styles.css .message-row 区块）：
        // - 悬停未选中：中性微灰（原版 alpha(currentColor, 0.05)）；
        // - 聚焦选中行（含悬停经过）：100% accent 纯色药丸（原版
        //   install_scheme_css：selected / :hover / :active 均为
        //   @accent_bg_color，非半透明 0.5）；
        // - 失焦选中行：中性灰 alpha(@window_fg_color, 0.14)，不清除（dimming,
        //   never vanishing），不是淡蓝。
        .hover(move |s| {
            if active_sel {
                s.bg(p.accent)
            } else if inactive_sel {
                s.bg(p.text.opacity(0.18))
            } else {
                s.bg(p.text.opacity(0.05))
            }
        })
        .when(is_selected, |row| {
            row.bg(if active_sel {
                p.accent
            } else {
                p.text.opacity(0.14)
            })
        })
        // P3：键盘游标行（原版 .kbd-cursor，列表持焦点时才画）：非选中行加
        // accent 0.1 底 + accent 内描边；聚焦选中行药丸上改用 accent_fg 0.8
        // 内描边（accent-on-accent 会消失）。gpui 无 inset box-shadow，用 2px
        // 圆角边框近似（行盒内绘制，不改布局）。
        .when(kbd_cursor && list_focused, |row| {
            let ring = if active_sel {
                p.accent_fg.opacity(0.80)
            } else {
                p.accent.opacity(0.45)
            };
            row.border_2()
                .border_color(ring)
                .when(!is_selected, |row| row.bg(p.accent.opacity(0.10)))
        })
        .when_some(drag_payload, |row, payload| {
            row.on_drag(payload.clone(), |drag, _, _, cx| {
                cx.new(|_| MessageDragPreview {
                    label: drag.label.clone(),
                })
            })
        })
        .on_click({
            let draft = draft.clone();
            cx.listener(move |this, event: &gpui_kit::ClickEvent, window, cx| {
                // P3：点击行视为列表持焦点，并清除键盘游标（原版 kbd-cursor 在
                // 点击时移除，a click never draws it）。
                this.list_focused = true;
                this.kbd_cursor_message_id = None;
                let is_double_click = match event {
                    gpui_kit::ClickEvent::Mouse(m) => m.up.click_count == 2,
                    _ => false,
                };
                match draft.as_ref() {
                    // 草稿行：点击进入写信编辑；双击直接在独立窗口中打开。
                    Some(d) => {
                        this.open_local_draft(d, window, cx);
                        if is_double_click {
                            this.pop_out_compose(cx);
                        }
                    }
                    None => {
                        let mods = event.modifiers();
                        let ctrl_or_cmd = mods.control || mods.platform;
                        if mods.shift {
                            this.select_message_range(msg_id, ctrl_or_cmd, cx);
                        } else if ctrl_or_cmd {
                            this.toggle_message_selection(msg_id, cx);
                        } else {
                            this.selected_message_ids.clear();
                            this.selection_anchor_id = Some(msg_id);
                            let folder_path = this
                                .find_list_summary(msg_id)
                                .map(|m| m.folder_path.clone())
                                .unwrap_or_default();
                            if is_double_click {
                                this.open_message_in_window_from_double_click(
                                    account_id,
                                    msg_id,
                                    uid,
                                    unread,
                                    &folder_path,
                                    cx,
                                );
                            } else {
                                this.select_message(
                                    account_id,
                                    msg_id,
                                    uid,
                                    unread,
                                    &folder_path,
                                    cx,
                                );
                            }
                        }
                    }
                }
            })
        });

    let row = if is_wide {
        let mut r = row_base
            .when(list.show_avatars, |el| {
                el.child(avatar::avatar(&display_name, &avatar_key, 18.0))
            })
            .child(
                div()
                    .w(px(10.0))
                    .h(px(10.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(unread, |dot| {
                        dot.child(
                            div()
                                .w(px(8.0))
                                .h(px(8.0))
                                .rounded_full()
                                .bg(if active_sel { p.accent_fg } else { p.accent }),
                        )
                    }),
            );
        for &(col, width) in shared.wide_columns {
            let cell = match col {
                ListColumn::Star => div()
                    .w(px(width))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(msg.flagged, |el| {
                        el.child(
                            Icon::new(IconName::StarFill)
                                .with_size(px(13.0))
                                .text_color(theme::star_gold()),
                        )
                    }),
                ListColumn::Replied => h_flex()
                    .w(px(width))
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .gap_0p5()
                    .when(msg.answered, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(if active_sel {
                                    p.accent_fg
                                } else {
                                    p.text_muted
                                })
                                .child("↩"),
                        )
                    })
                    .when(msg.forwarded, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(if active_sel {
                                    p.accent_fg
                                } else {
                                    p.text_muted
                                })
                                .child("↪"),
                        )
                    }),
                ListColumn::Attachment => div()
                    .w(px(width))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(msg.has_attachment, |el| {
                        el.child(
                            Icon::new(IconName::Paperclip)
                                .with_size(px(13.0))
                                .text_color(if active_sel {
                                    p.accent_fg
                                } else {
                                    p.text_muted
                                }),
                        )
                    }),
                ListColumn::Importance => div()
                    .w(px(width))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(msg.importance != 0, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::BOLD)
                                .text_color(if active_sel {
                                    p.accent_fg
                                } else if msg.importance > 0 {
                                    p.danger
                                } else {
                                    p.text_muted
                                })
                                .child(if msg.importance > 0 { "!" } else { "↓" }),
                        )
                    }),
                ListColumn::Sender => div()
                    .w(px(width))
                    .flex_shrink_0()
                    .truncate()
                    .text_sm()
                    .font_weight(if unread {
                        gpui_kit::FontWeight::BOLD
                    } else {
                        gpui_kit::FontWeight::NORMAL
                    })
                    .text_color(if active_sel { p.accent_fg } else { p.text })
                    .child(SharedString::from(first_line.clone())),
                ListColumn::Recipients => div()
                    .w(px(width))
                    .flex_shrink_0()
                    .truncate()
                    .text_xs()
                    .text_color(if active_sel {
                        p.accent_fg
                    } else {
                        p.text_muted
                    })
                    .child(SharedString::from(msg.recipients.clone())),
                ListColumn::Correspondents => {
                    let corr = if show_recipients {
                        msg.recipients.clone()
                    } else {
                        display_name.clone()
                    };
                    div()
                        .w(px(width))
                        .flex_shrink_0()
                        .truncate()
                        .text_sm()
                        .text_color(if active_sel { p.accent_fg } else { p.text })
                        .child(SharedString::from(corr))
                }
                ListColumn::Account => {
                    let lbl = app.account_label_for(account_id);
                    div()
                        .w(px(width))
                        .flex_shrink_0()
                        .truncate()
                        .text_xs()
                        .text_color(if active_sel {
                            p.accent_fg
                        } else {
                            p.text_muted
                        })
                        .child(SharedString::from(lbl))
                }
                ListColumn::Tags => h_flex()
                    .w(px(width))
                    .flex_shrink_0()
                    .gap_1()
                    .overflow_hidden()
                    .children(tag_pills(&msg.tags, &app.available_tags, active_sel, p)),
                ListColumn::Date => div()
                    .w(px(width))
                    .flex_shrink_0()
                    .truncate()
                    .text_right()
                    .text_xs()
                    .text_color(if active_sel {
                        p.accent_fg
                    } else {
                        p.text_muted
                    })
                    .child(SharedString::from(date_text.clone())),
                ListColumn::Due => {
                    let due_text = format_due_text(
                        msg.snoozed_until_ts,
                        shared.date_style,
                        shared.clock_style,
                        shared.now_ts,
                    );
                    div()
                        .w(px(width))
                        .flex_shrink_0()
                        .truncate()
                        .text_right()
                        .text_xs()
                        .text_color(if active_sel {
                            p.accent_fg
                        } else if msg.snoozed_until_ts > 0 {
                            p.accent
                        } else {
                            p.text_muted
                        })
                        .child(SharedString::from(due_text))
                }
                ListColumn::Subject => h_flex()
                    .flex_1()
                    .min_w(px(80.0))
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(if unread {
                                gpui_kit::FontWeight::SEMIBOLD
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(if active_sel {
                                p.accent_fg
                            } else if unread {
                                p.text
                            } else {
                                p.text.opacity(0.85)
                            })
                            .child(SharedString::from(msg.subject.clone())),
                    )
                    .when(msg.thread_count > 1, |el| {
                        el.child(
                            div()
                                .id(("thread-chip", msg_id))
                                .flex_shrink_0()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(if active_sel {
                                    p.accent_fg
                                } else {
                                    p.text.opacity(0.10)
                                })
                                .text_size(rems(0.6875))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(if active_sel {
                                    p.accent
                                } else if inactive_sel {
                                    p.text
                                } else {
                                    p.text.opacity(0.70)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(target) = this.find_list_summary(msg_id).cloned() {
                                        this.toggle_thread_expand(&target, cx);
                                    }
                                }))
                                .child(SharedString::from(format!(
                                    "{} {}",
                                    msg.thread_count,
                                    if is_thread_expanded { "▾" } else { "▸" }
                                ))),
                        )
                    }),
            };
            r = r.child(cell);
        }
        r
    } else {
        row_base
            // 左侧：可选 36x36 圆形头像 + 固定 10px 宽未读圆点占位（确保已读/未读文字严格左对齐）。
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .when(list.show_avatars, |el| {
                        el.child(avatar::avatar(&display_name, &avatar_key, 36.0))
                    })
                    .child(
                        div()
                            .w(px(10.0))
                            .h(px(10.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(unread, |dot| {
                                // 未读圆点 10x10（原版 .unread-dot）：聚焦选中行上反白为
                                // accent_fg（accent-on-accent 会隐形），其余保持 accent。
                                dot.child(
                                    div()
                                        .w(px(10.0))
                                        .h(px(10.0))
                                        .rounded_full()
                                        .bg(if active_sel { p.accent_fg } else { p.accent }),
                                )
                            }),
                    ),
            )
            // 右侧三行信息。
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .gap_0p5()
                    // 第 1 行：发件人 + 附件 / 星标 / 时间。
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .truncate()
                                    // 发件人字重层次（原版 .message-sender：已读 / 未读加粗）；
                                    // 已发送 / 草稿视图显示「致：收件人」（B-6）。
                                    .font_weight(if unread {
                                        gpui_kit::FontWeight::BOLD
                                    } else {
                                        gpui_kit::FontWeight::MEDIUM
                                    })
                                    // WP-01：聚焦选中行（100% accent 纯色底）上反白为
                                    // accent_fg（原版 row:selected label 全量反色）。
                                    .text_color(if active_sel { p.accent_fg } else { p.text })
                                    .child(SharedString::from(first_line)),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .items_center()
                                    .when(msg.flagged && list.show_stars, |icons| {
                                        icons.child(
                                            Icon::new(IconName::StarFill)
                                                .with_size(px(13.0))
                                                .text_color(theme::star_gold()),
                                        )
                                    })
                                    .when(
                                        msg.has_attachment && list.show_attachment_icons,
                                        |icons| {
                                            icons.child(
                                                Icon::new(IconName::Paperclip)
                                                    .with_size(px(13.0))
                                                    // WP-01：聚焦选中行附件图标反白 accent_fg。
                                                    .text_color(if active_sel {
                                                        p.accent_fg
                                                    } else {
                                                        p.text_muted
                                                    }),
                                            )
                                        },
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            // WP-01：聚焦选中行时间反白 accent_fg。
                                            .text_color(if active_sel {
                                                p.accent_fg
                                            } else {
                                                p.text_muted
                                            })
                                            .child(SharedString::from(date_text)),
                                    )
                                    // B-4 + WP-08 会话计数胶囊（点击在列表内联展开/收起子邮件树）。
                                    .when(msg.thread_count > 1, |icons| {
                                        icons.child(
                                            div()
                                                .id(("thread-chip", msg_id))
                                                .flex_shrink_0()
                                                .px(px(7.0))
                                                .py(px(2.0))
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(if active_sel {
                                                    p.accent_fg
                                                } else {
                                                    p.text.opacity(0.10)
                                                })
                                                .text_size(rems(0.6875))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(if active_sel {
                                                    p.accent
                                                } else if inactive_sel {
                                                    p.text
                                                } else {
                                                    p.text.opacity(0.70)
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    if let Some(target) =
                                                        this.find_list_summary(msg_id).cloned()
                                                    {
                                                        this.toggle_thread_expand(&target, cx);
                                                    }
                                                }))
                                                .child(SharedString::from(format!(
                                                    "{} {}",
                                                    msg.thread_count,
                                                    if is_thread_expanded { "▾" } else { "▸" }
                                                ))),
                                        )
                                    }),
                            ),
                    )
                    // 第 2 行：主题（未读加粗；已读 85% 透明度，复刻原版 .message-subject 层次；
                    // WP-01：聚焦选中行反白 accent_fg，覆盖已读的 85% 透明度）。
                    // 第 9 项：专注「隐藏主题」时整行连同行内标签一起不渲染。
                    .when(list.show_subject, |col| {
                        let mut subject_row = h_flex().items_center().gap_1().child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_sm()
                                .truncate()
                                .font_weight(if unread {
                                    gpui_kit::FontWeight::SEMIBOLD
                                } else {
                                    gpui_kit::FontWeight::NORMAL
                                })
                                .text_color(if active_sel {
                                    p.accent_fg
                                } else if unread {
                                    p.text
                                } else {
                                    p.text.opacity(0.85)
                                })
                                .child(SharedString::from(msg.subject.clone())),
                        );
                        // 标签位置按普通 / 专注各自的标签布局规则：普通模式与专注
                        // 默认同行显示，只有专注「标签置于文本下方」才另起一行。
                        if list.show_tags && !list.tags_below {
                            subject_row = subject_row.children(tag_pills(
                                &msg.tags,
                                &app.available_tags,
                                active_sel,
                                p,
                            ));
                        }
                        col.child(subject_row)
                    })
                    .when(
                        list.show_subject
                            && list.show_tags
                            && list.tags_below
                            && !msg.tags.is_empty(),
                        |col| {
                            col.child(h_flex().items_center().gap_1().children(tag_pills(
                                &msg.tags,
                                &app.available_tags,
                                active_sel,
                                p,
                            )))
                        },
                    )
                    // 第 3 行：摘要 + 多账号小胶囊标签；紧凑密度下隐藏，
                    // 摘要条数为 0 时整行跳过渲染（专注模式可设 0 行）。
                    .when(!compact && list.preview_lines > 0, |row| {
                        let preview_lines = list.preview_lines as u32;
                        row.child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .min_w_0()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .when(preview_lines == 1, |d| d.truncate())
                                        .when(preview_lines > 1, |d| {
                                            d.max_h(px(scaled_preview_max_height(
                                                preview_lines,
                                                shared.ui_text_scale_percent,
                                            )))
                                            .overflow_hidden()
                                        })
                                        // 摘要使用语义 text_muted（保可读性与主题一致性）；
                                        // 聚焦选中行反白 accent_fg 并略微降透以拉开与标题的层次。
                                        .text_color(if active_sel {
                                            p.accent_fg.opacity(0.88)
                                        } else {
                                            p.text_muted
                                        })
                                        .child(SharedString::from(msg.preview.clone())),
                                )
                                .when(!acc_label.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .max_w(px(110.0))
                                            .truncate()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_full()
                                            .text_size(rems(0.6875))
                                            // 选中行账号胶囊双态：聚焦选中（实心 accent 底）
                                            // 反白为 accent_fg 弱底与文字；失焦选中（中性灰底）
                                            // 用正文色弱底与正文色文字保层级；未选中保留账号色。
                                            .bg(if active_sel {
                                                p.accent_fg.opacity(0.18)
                                            } else if inactive_sel {
                                                p.text.opacity(0.12)
                                            } else {
                                                acc_color.opacity(0.14)
                                            })
                                            .text_color(if active_sel {
                                                p.accent_fg
                                            } else if inactive_sel {
                                                p.text
                                            } else {
                                                acc_color
                                            })
                                            .child(SharedString::from(acc_label)),
                                    )
                                }),
                        )
                    }),
            )
    };

    row_context_menu(row, msg, draft, cx)
}

/// 渲染中栏。
pub(crate) fn render(
    app: &mut HylkiApp,
    window: &Window,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    // 避坑清单第 4 条：render 开头先把语义色 Copy 成局部变量。
    let p = theme::current(cx);
    let (surface, border, muted_fg) = (p.surface, p.border, p.text_muted);

    let has_search_query = !app.search_query.trim().is_empty();
    let has_effective_query = !app.effective_list_query().trim().is_empty();
    let cross_folder_search = has_effective_query && app.search_scope == SearchScope::AllFolders;
    let quick_filters = app.quick_filters;

    let now_ts = current_now_ts();
    // 第 9 项：列表的布局 / 列头 / 摘要 / 行内细项全部来自同一份有效状态。
    let eff_state = app.effective_state();
    let list_eff = eff_state.list;
    let view_model = ensure_view_model_with(app, now_ts, &list_eff);
    let drafts_view = view_model.drafts_view;
    let is_unified_list = !drafts_view;
    let is_wide = !drafts_view && list_eff.layout.is_single_line();
    let show_recipients = app.list_view_shows_recipients();
    let wide_columns: Vec<(ListColumn, f32)> = if is_wide {
        visible_columns(app, &list_eff)
            .into_iter()
            .map(|col| (col, app.column_width(col)))
            .collect()
    } else {
        Vec::new()
    };

    let loaded_count = view_model.loaded_count;
    let total = view_model.total;
    let has_visible_rows = view_model.has_visible_rows;
    let row_count = view_model.rows.len();
    let has_more_local = !drafts_view && loaded_count < app.current_page.total;
    let has_more_remote =
        !drafts_view && !cross_folder_search && app.current_view_has_more_remote();
    let has_more = has_more_local || has_more_remote;
    let is_loading_more = !drafts_view && (app.loading_more_local || app.loading_more_remote);
    let is_initial_loading = !drafts_view && !has_visible_rows && app.is_list_initial_loading();
    let active_filter_chips = if drafts_view {
        Vec::new()
    } else {
        extract_active_filter_chips(
            quick_filters,
            app.active_tag_filter.as_deref(),
            app.filter_range_days(),
        )
    };

    let viewport_width = app.list_state.viewport_bounds().size.width;
    if has_visible_rows
        && viewport_width > px(0.0)
        && app.list_view_cache.last_synced_width != Some(viewport_width)
        && app.list_view_cache.width_refresh_queued_for != Some(viewport_width)
    {
        app.list_view_cache.width_refresh_queued_for = Some(viewport_width);
        let entity = cx.entity();
        cx.defer(move |cx| {
            entity.update(cx, |_, cx| cx.notify());
        });
    }

    let selected_id = app.selected_message.as_ref().map(|m| m.id);
    let show_account_tag = (app.current_view.is_unified() || cross_folder_search)
        && app.accounts.iter().filter(|a| a.enabled).count() > 1;
    let list_focused = app.list_focused
        && !app.is_text_input_focused(window, cx)
        && app.right_mode != RightPaneMode::Compose;
    let date_style = app.prefs.date_style.clone();
    let clock_style = app.prefs.clock_style.clone();
    let ui_text_scale_percent = app.prefs.ui_text_scale_percent;
    let slot_py = if is_wide { 1.0 } else { 2.0 };

    let count_text = if drafts_view {
        if total == 0 {
            tr("暂无草稿", "No drafts").to_string()
        } else if current_locale() == UiLocale::EnUs {
            if total == 1 {
                "1 draft".to_string()
            } else {
                format!("{total} drafts")
            }
        } else {
            format!("共 {total} 条草稿")
        }
    } else if total == 0 {
        tr("暂无邮件", "No messages").to_string()
    } else if has_more_remote {
        format!("{total}+")
    } else {
        total.to_string()
    };

    // 空态文案：草稿 / 常规筛选无结果。
    let (empty_icon, empty_title, empty_hint) = if drafts_view {
        (
            IconName::FilePen,
            tr("暂无本地草稿", "No local drafts"),
            tr(
                "在写信面板点击「存草稿」后显示在这里",
                "Click Save Draft while composing to see drafts here",
            ),
        )
    } else if has_search_query {
        (
            IconName::Search,
            tr("未找到匹配的邮件", "No matching messages"),
            tr(
                "可尝试切换「全部文件夹」或按回车「搜服务器」",
                "Try All folders or press Enter to search the server",
            ),
        )
    } else if !quick_filters.is_empty() || app.active_tag_filter.is_some() {
        (
            IconName::ListFilter,
            tr(
                "当前筛选条件下暂无邮件",
                "No messages match the current filters",
            ),
            "",
        )
    } else {
        (IconName::Inbox, tr("暂无邮件", "No messages"), "")
    };

    // 顶部「排序与筛选」三块式弹层（对齐 Linux 原版，宽窗三列 / 窄窗堆叠）。
    let filter_menu_button = crate::ui::message_list_filter::filter_button(app, window, cx);

    let can_search_server = !app.demo_mode && app.search_query.trim().chars().count() >= 2;
    let search_scope = app.search_scope;
    let server_loading = app.server_search_loading;
    let search_open = app.search_open;
    // 搜索栏行显示条件：点 🔍 / Ctrl+F 展开时，已有搜索词时，或「始终显示搜索栏」偏好开启时。
    let show_search_bar = search_open || has_search_query || app.prefs.list_search_always_open;
    let search_bottom = app.prefs.list_search_bottom;
    let bulk_bottom = app.prefs.list_bulk_bar_bottom;
    let show_bulk_bar = !drafts_view && app.selected_message_ids.len() > 1;
    let bulk_count = app.selected_message_ids.len();
    let bulk_demo_mode = app.demo_mode;
    // L-6：阅读器在下方 / 关闭时列表顶栏即窗口顶栏（对齐原版 controls_in_list），
    // 需在此承载 Windows 窗口控制按钮（阅读器右侧时由阅读器顶栏承载）。
    let controls_in_list = !app.focus_mode
        && app.right_mode != RightPaneMode::Welcome
        && app.reader_position != ReaderPosition::Right;
    let feedback_el = app
        .uses_list_pane_feedback()
        .then(|| app.render_feedback_block(true, &p, cx))
        .flatten();

    // 宽度由外层容器决定（L-2：可拖拽 / Hidden 模式占满），列表本体填满容器。
    v_flex()
        .w_full()
        .h_full()
        .flex_shrink_0()
        .bg(surface)
        .when(app.reader_position == ReaderPosition::Right, |el| {
            el.border_r_1()
        })
        .when(app.reader_position == ReaderPosition::Below, |el| {
            el.border_b_1()
        })
        .border_color(border)
        // 顶部栏 48px（与左栏、右栏对齐）：折叠开关 + 🔍 图标 + 计数 + 筛选下拉。
        // 搜索框收纳进顶栏下方按需展开的搜索栏行（对齐原版 L-3）。
        .child(
            h_flex()
                .h(px(HEADER_HEIGHT))
                .flex_shrink_0()
                .px_2()
                .gap_1p5()
                .items_center()
                .border_b_1()
                .border_color(border)
                // 审计第 9 项：整栏隐藏时侧栏主菜单一并消失，列表头部保留一个
                // 退出专注入口（与 Ctrl+Shift+F 同一路径），避免无出口。
                .when(list_eff.focused && !eff_state.sidebar.visible, |el| {
                    el.child(
                        Button::new("list-exit-focus")
                            .ghost()
                            .compact()
                            .icon(IconName::X)
                            .tooltip(tr(
                                "退出专注模式（Ctrl+Shift+F）",
                                "Exit Focus Mode (Ctrl+Shift+F)",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_focus_mode(cx);
                            })),
                    )
                })
                .child(
                    Button::new("list-toggle-sidebar")
                        .ghost()
                        .compact()
                        // P3：窄轨（手动折叠或断点自动折叠）且浮层未开时显示展开
                        // 图标；断点窄轨下点击 toggle 打开 / 关闭浮层侧栏而非原地展开。
                        .icon(if app.sidebar_narrow() && !app.sidebar_peek_open {
                            IconName::PanelLeftOpen
                        } else {
                            IconName::PanelLeftClose
                        })
                        .tooltip(tr("折叠 / 展开左栏", "Toggle sidebar"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_sidebar(cx);
                        })),
                )
                // 同步所有账号：原左栏顶栏按钮，移入列表顶栏与折叠 / 搜索同排。
                // 不随「折叠列表头部」隐藏——同步是全局动作，不属于计数区。
                .child(
                    Button::new("list-refresh")
                        .ghost()
                        .compact()
                        .icon(IconName::RefreshCw)
                        .tooltip(if app.demo_mode {
                            tr("刷新演示数据", "Refresh demo data")
                        } else {
                            tr("同步所有账号", "Sync all accounts")
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_all(cx);
                        })),
                )
                // 第 9 项：专注「折叠列表头部」时搜索与计数收进 ⋯，只留侧栏
                // 开关与排序筛选入口（后者本身即列表的 ⋯ 菜单）。
                .when(!list_eff.header_collapsed, |el| {
                    el.child(
                        Button::new("list-search-toggle")
                            .ghost()
                            .compact()
                            .icon(IconName::Search)
                            .tooltip(tr("搜索邮件（Ctrl+F）", "Search mail (Ctrl+F)"))
                            .selected(search_open)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.search_open {
                                    this.clear_and_close_search(window, cx);
                                } else {
                                    this.open_search(window, cx);
                                }
                            })),
                    )
                })
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .items_center()
                        .window_control_area(WindowControlArea::Drag)
                        .when(!list_eff.header_collapsed, |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child(SharedString::from(count_text)),
                            )
                        }),
                )
                .when(is_unified_list, |el| el.child(filter_menu_button))
                // L-6：阅读器不在右侧（下方 / 关闭）时本顶栏即窗口顶栏，承载
                // Windows 窗口控制按钮；拖拽热区由中间计数区的 WindowControlArea 补足。
                .when(controls_in_list, |el| {
                    el.child(window_controls::render_window_controls(
                        "list-wc", window, cx,
                    ))
                }),
        )
        // 搜索栏行（根据偏好置于顶部栏下方或列表底部）。
        .when(show_search_bar && !search_bottom, |el| {
            el.child(render_search_bar(
                app,
                search_scope,
                can_search_server,
                server_loading,
                false,
                &p,
                cx,
            ))
        })
        // 活跃筛选条件胶囊栏（可逐项关闭，并支持一键全部清除）。
        .when(!active_filter_chips.is_empty(), |el| {
            el.child(render_active_filter_bar(&active_filter_chips, &p, cx))
        })
        // 多选批量操作条（Ctrl+点击选中 > 1 封邮件时出现，可配置置顶或置底）。
        .when(show_bulk_bar && !bulk_bottom, |el| {
            el.child(render_bulk_bar(bulk_count, bulk_demo_mode, false, &p, cx))
        })
        // WP-08：宽表列头栏（.list-headings-bar）；显示条件读有效状态
        // （单行布局 + 普通 / 专注各自的列标题开关）。
        .when(is_wide && list_eff.show_headings, |el| {
            el.child(render_headings_bar(
                app,
                &p,
                &list_eff,
                &wide_columns,
                show_recipients,
                cx,
            ))
        })
        // 列表（virtualized 可变行高 `list`，滚到底部自动预加载下一批 100 条）。
        .child({
            let entity_for_width = cx.entity();
            let list_state_for_width = app.list_state.clone();
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .on_children_prepainted(move |_, _window, cx| {
                    let width = list_state_for_width.viewport_bounds().size.width;
                    if width <= px(0.0) {
                        return;
                    }
                    let needs_refresh = {
                        let app = entity_for_width.read(cx);
                        app.list_view_cache.model.has_visible_rows
                            && app.list_view_cache.last_synced_width != Some(width)
                            && app.list_view_cache.width_refresh_queued_for != Some(width)
                    };
                    if needs_refresh {
                        let entity_for_defer = entity_for_width.clone();
                        entity_for_width.update(cx, |app, cx| {
                            app.list_view_cache.width_refresh_queued_for = Some(width);
                            cx.defer(move |cx| {
                                entity_for_defer.update(cx, |_, cx| cx.notify());
                            });
                        });
                    }
                })
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.maybe_preload_more(cx);
                    }),
                )
                .on_scroll(cx.listener(|this, _, _, cx| {
                    this.maybe_preload_more(cx);
                }))
                .when(!has_visible_rows && is_initial_loading, |el| {
                    el.child(
                        v_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::RefreshCw)
                                    .with_size(px(24.0))
                                    .text_color(muted_fg),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(muted_fg)
                                    .child(tr("正在加载邮件…", "Loading messages…")),
                            ),
                    )
                })
                .when(!has_visible_rows && !is_initial_loading, |el| {
                    let show_clear_search = !drafts_view && has_search_query;
                    let show_clear_filters = !drafts_view && !active_filter_chips.is_empty();
                    el.child(
                        v_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .gap_1()
                            .child(
                                Icon::new(empty_icon)
                                    .with_size(px(28.0))
                                    .text_color(muted_fg),
                            )
                            .child(div().text_sm().text_color(muted_fg).child(empty_title))
                            .when(!empty_hint.is_empty(), |el| {
                                el.child(div().text_xs().text_color(muted_fg).child(empty_hint))
                            })
                            .when(show_clear_search || show_clear_filters, |el| {
                                el.child(
                                    h_flex()
                                        .pt_1p5()
                                        .gap_2()
                                        .items_center()
                                        .when(show_clear_search, |row| {
                                            row.child(
                                                Button::new("empty-clear-search")
                                                    .ghost()
                                                    .compact()
                                                    .label(tr("清除搜索", "Clear search"))
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.clear_and_close_search(window, cx);
                                                        },
                                                    )),
                                            )
                                        })
                                        .when(show_clear_filters, |row| {
                                            row.child(
                                                Button::new("empty-clear-filters")
                                                    .ghost()
                                                    .compact()
                                                    .label(tr("清除筛选", "Clear filters"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.clear_all_list_filters(cx);
                                                    })),
                                            )
                                        }),
                                )
                            }),
                    )
                })
                .when(has_visible_rows, |el| {
                    let vm = Arc::clone(&view_model);
                    let entity = cx.entity();
                    let preload_scheduled = Rc::new(Cell::new(false));
                    el.child(
                        list(app.list_state.clone(), move |ix, window, cx| {
                            if has_more
                                && !is_loading_more
                                && ix + 3 >= row_count
                                && !preload_scheduled.get()
                            {
                                preload_scheduled.set(true);
                                let entity_preload = entity.clone();
                                window.defer(cx, move |_, cx| {
                                    entity_preload.update(cx, |this, cx| {
                                        this.maybe_preload_more(cx);
                                    });
                                });
                            }

                            let Some(row_model) = vm.rows.get(ix) else {
                                return div().into_any_element();
                            };

                            let row_shared = RowRenderShared {
                                show_account_tag,
                                show_recipients,
                                list_focused,
                                now_ts,
                                ui_text_scale_percent,
                                list: if vm.drafts_view {
                                    EffectiveList {
                                        layout:
                                            crate::ui::effective_state::EffectiveListLayout::Cards,
                                        ..list_eff
                                    }
                                } else {
                                    list_eff
                                },
                                wide_columns: &wide_columns,
                                date_style: &date_style,
                                clock_style: &clock_style,
                            };

                            entity.update(cx, |this, cx| match row_model.kind {
                                ListRowKind::DateHeader {
                                    group,
                                    count,
                                    collapsed,
                                } => {
                                    let entity_menu = cx.entity();
                                    h_flex()
                                        .w_full()
                                        .px(px(6.0))
                                        .pt(if ix == 0 { px(0.0) } else { px(4.0) })
                                        .pb(px(2.0))
                                        .child(
                                            h_flex()
                                                .id(SharedString::from(format!(
                                                    "day-section-{group}"
                                                )))
                                                .w_full()
                                                .px_2p5()
                                                .py_1()
                                                .rounded(px(8.0))
                                                .items_center()
                                                .justify_between()
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(p.text.opacity(0.05)))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.toggle_day_group(group, cx);
                                                }))
                                                .child(
                                                    h_flex()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(p.text_muted)
                                                                .child(if collapsed {
                                                                    "▸"
                                                                } else {
                                                                    "▾"
                                                                }),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(p.text_muted)
                                                                .child(date_group_display_label(
                                                                    group,
                                                                )),
                                                        ),
                                                )
                                                .child(
                                                    div().text_xs().text_color(p.text_muted).child(
                                                        SharedString::from(format!("{count}")),
                                                    ),
                                                )
                                                .context_menu(move |menu, _, cx| {
                                                    let menu_handle = cx.entity();
                                                    entity_menu.update(cx, |app, cx| {
                                                        app.attach_row_menu_popup(menu_handle, cx)
                                                    });
                                                    let e1 = entity_menu.clone();
                                                    let e2 = entity_menu.clone();
                                                    menu.item(
                                                        PopupMenuItem::new(tr(
                                                            "折叠所有日期分组",
                                                            "Collapse all date groups",
                                                        ))
                                                        .on_click(move |_, _, cx| {
                                                            e1.update(cx, |this, cx| {
                                                                this.collapse_all_day_groups(cx)
                                                            });
                                                        }),
                                                    )
                                                    .item(
                                                        PopupMenuItem::new(tr(
                                                            "展开所有日期分组",
                                                            "Expand all date groups",
                                                        ))
                                                        .on_click(move |_, _, cx| {
                                                            e2.update(cx, |this, cx| {
                                                                this.expand_all_day_groups(cx)
                                                            });
                                                        }),
                                                    )
                                                }),
                                        )
                                        .into_any_element()
                                }
                                ListRowKind::Draft { draft_index } => {
                                    let Some(d) = this.drafts.get(draft_index).cloned() else {
                                        return div().into_any_element();
                                    };
                                    let summary = this.draft_row_summary(&d);
                                    div()
                                        .w_full()
                                        .py(px(slot_py))
                                        .child(message_row(
                                            this,
                                            &summary,
                                            Some(d),
                                            false,
                                            false,
                                            &row_shared,
                                            &p,
                                            cx,
                                        ))
                                        .into_any_element()
                                }
                                ListRowKind::Message {
                                    source,
                                    message_id,
                                    is_collapsed_head,
                                } => {
                                    let msg = match source {
                                        MessageSourceIndex::Page(i) => {
                                            this.current_page.items.get(i)
                                        }
                                        MessageSourceIndex::RemoteSearch(i) => {
                                            this.server_search_results.get(i)
                                        }
                                    };
                                    let Some(msg) = msg else {
                                        return div().into_any_element();
                                    };
                                    let is_selected = selected_id == Some(message_id)
                                        || this.selected_message_ids.contains(&message_id)
                                        || (is_collapsed_head
                                            && this.selected_message.as_ref().is_some_and(|sel| {
                                                sel.thread_messages
                                                    .iter()
                                                    .any(|tm| tm.id == message_id)
                                            }));
                                    let kbd_cursor = this.kbd_cursor_message_id == Some(message_id);
                                    div()
                                        .w_full()
                                        .py(px(slot_py))
                                        .child(message_row(
                                            this,
                                            msg,
                                            None,
                                            is_selected,
                                            kbd_cursor,
                                            &row_shared,
                                            &p,
                                            cx,
                                        ))
                                        .into_any_element()
                                }
                                ListRowKind::ThreadChild {
                                    parent_id,
                                    child_index,
                                    message_id,
                                    is_last,
                                } => {
                                    let Some(child) = this
                                        .thread_children_cache
                                        .get(&parent_id)
                                        .and_then(|v| v.get(child_index))
                                    else {
                                        return div().into_any_element();
                                    };
                                    let child_sel = selected_id == Some(message_id)
                                        || this.selected_message_ids.contains(&message_id);
                                    let child_kbd = this.kbd_cursor_message_id == Some(message_id);
                                    let rail_color = p.text.opacity(0.25);
                                    div()
                                        .w_full()
                                        .py(px(slot_py))
                                        .child(
                                            h_flex()
                                                .id(("thread-child", message_id))
                                                .w_full()
                                                .items_stretch()
                                                .pl(px(12.0))
                                                .child(
                                                    // 左侧树形引导线 + 节点圆点（.thread-node）
                                                    div()
                                                        .w(px(12.0))
                                                        .flex_shrink_0()
                                                        .relative()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .when(!is_last, |r| {
                                                            r.child(
                                                                div()
                                                                    .absolute()
                                                                    .left(px(5.0))
                                                                    .top_0()
                                                                    .bottom_0()
                                                                    .w(px(1.5))
                                                                    .bg(rail_color),
                                                            )
                                                        })
                                                        .when(is_last, |r| {
                                                            r.child(
                                                                div()
                                                                    .absolute()
                                                                    .left(px(5.0))
                                                                    .top_0()
                                                                    .h(px(20.0))
                                                                    .w(px(1.5))
                                                                    .bg(rail_color),
                                                            )
                                                        })
                                                        .child(
                                                            div()
                                                                .w(px(8.0))
                                                                .h(px(8.0))
                                                                .rounded_full()
                                                                .bg(p.text_muted)
                                                                .border_1()
                                                                .border_color(p.surface),
                                                        ),
                                                )
                                                .child(div().flex_1().min_w_0().child(
                                                    message_row(
                                                        this,
                                                        child,
                                                        None,
                                                        child_sel,
                                                        child_kbd,
                                                        &row_shared,
                                                        &p,
                                                        cx,
                                                    ),
                                                )),
                                        )
                                        .into_any_element()
                                }
                            })
                        })
                        .size_full()
                        .py_1()
                        .with_sizing_behavior(ListSizingBehavior::Auto),
                    )
                    .child(Scrollbar::vertical(&app.list_state))
                    .when(is_loading_more, |el| {
                        el.child(
                            h_flex()
                                .id("list-loading-more-bar")
                                .w_full()
                                .py_1()
                                .px_2()
                                .gap_1p5()
                                .items_center()
                                .justify_center()
                                .border_t_1()
                                .border_color(border)
                                .bg(surface)
                                .text_xs()
                                .text_color(muted_fg)
                                .child(
                                    Icon::new(IconName::RefreshCw)
                                        .with_size(px(12.0))
                                        .text_color(muted_fg),
                                )
                                .child(tr("正在加载更多邮件…", "Loading more messages…")),
                        )
                    })
                })
        })
        .when(show_bulk_bar && bulk_bottom, |el| {
            el.child(render_bulk_bar(bulk_count, bulk_demo_mode, true, &p, cx))
        })
        .when(show_search_bar && search_bottom, |el| {
            el.child(render_search_bar(
                app,
                search_scope,
                can_search_server,
                server_loading,
                true,
                &p,
                cx,
            ))
        })
        .when_some(feedback_el, |el, block| {
            el.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_2()
                    .pb_2()
                    .pt_1p5()
                    .child(block),
            )
        })
        .into_any_element()
}

fn render_search_bar(
    app: &HylkiApp,
    search_scope: SearchScope,
    can_search_server: bool,
    server_loading: bool,
    bottom: bool,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let has_query = !app.search_query.is_empty();
    h_flex()
        .h(px(34.0))
        .flex_shrink_0()
        .px_2()
        .gap_1()
        .items_center()
        .when(bottom, |el| el.border_t_1())
        .when(!bottom, |el| el.border_b_1())
        .border_color(p.border)
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            // Esc 阻止冒泡并清空搜索收起；Enter 在搜索词长度 >= 2 时触发服务端在线搜索。
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                this.clear_and_close_search(window, cx);
            } else if event.keystroke.key == "enter" {
                this.trigger_server_search(cx);
            }
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(&app.search_input)),
        )
        .when(has_query, |bar| {
            bar.child(
                Button::new("search-clear-btn")
                    .ghost()
                    .compact()
                    .icon(IconName::X)
                    .tooltip(tr("清除搜索（Esc）", "Clear search (Esc)"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_and_close_search(window, cx);
                    })),
            )
        })
        .child(
            div()
                .id("search-scope-this")
                .flex_shrink_0()
                .px_2()
                .py_0p5()
                .rounded_full()
                .text_xs()
                .cursor_pointer()
                .bg(if search_scope == SearchScope::ThisFolder {
                    p.accent
                } else {
                    p.accent_soft()
                })
                .text_color(if search_scope == SearchScope::ThisFolder {
                    p.accent_fg
                } else {
                    p.text
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_search_scope(SearchScope::ThisFolder, cx);
                }))
                .child(tr("当前视图", "This folder")),
        )
        .child(
            div()
                .id("search-scope-all")
                .flex_shrink_0()
                .px_2()
                .py_0p5()
                .rounded_full()
                .text_xs()
                .cursor_pointer()
                .bg(if search_scope == SearchScope::AllFolders {
                    p.accent
                } else {
                    p.accent_soft()
                })
                .text_color(if search_scope == SearchScope::AllFolders {
                    p.accent_fg
                } else {
                    p.text
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_search_scope(SearchScope::AllFolders, cx);
                }))
                .child(tr("全部文件夹", "All folders")),
        )
        .when(can_search_server, |bar| {
            bar.child(
                Button::new("search-server-btn")
                    .ghost()
                    .compact()
                    .label(if server_loading {
                        tr("搜索中...", "Searching...")
                    } else {
                        tr("搜服务器", "Search server")
                    })
                    .disabled(server_loading)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.trigger_server_search(cx);
                    })),
            )
        })
        .into_any_element()
}

fn render_bulk_bar(
    count: usize,
    demo_mode: bool,
    bottom: bool,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    h_flex()
        .flex_shrink_0()
        .px_2()
        .py_1()
        .gap_1()
        .flex_wrap()
        .items_center()
        .justify_between()
        .when(bottom, |el| el.border_t_1())
        .when(!bottom, |el| el.border_b_1())
        .border_color(p.border)
        .bg(p.accent_soft())
        .child(
            div()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(p.accent)
                .child(SharedString::from(if current_locale() == UiLocale::EnUs {
                    format!("{count} selected")
                } else {
                    format!("已选 {count} 封")
                })),
        )
        .child(
            h_flex()
                .gap_0p5()
                .items_center()
                .child(
                    Button::new("batch-mark-read")
                        .ghost()
                        .compact()
                        .text_xs()
                        .label(tr("标为已读", "Mark read"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.batch_mark_read(cx);
                        })),
                )
                .child(
                    Button::new("batch-star")
                        .ghost()
                        .compact()
                        .text_xs()
                        .label(tr("加星标", "Star"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.batch_toggle_flagged(cx);
                        })),
                )
                .when(!demo_mode, |row| {
                    row.child(
                        Button::new("batch-archive")
                            .ghost()
                            .compact()
                            .text_xs()
                            .label(tr("归档", "Archive"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.batch_archive(cx);
                            })),
                    )
                    .child(
                        Button::new("batch-delete")
                            .ghost()
                            .compact()
                            .text_xs()
                            .label(tr("删除", "Delete"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.batch_delete(cx);
                            })),
                    )
                })
                .child(
                    Button::new("batch-clear")
                        .ghost()
                        .compact()
                        .text_xs()
                        .label(tr("取消选择", "Clear"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.clear_message_selection(cx);
                        })),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: u32, account_id: u32, uid: u32, date_ts: i64) -> MessageSummary {
        MessageSummary {
            id,
            account_id,
            folder_id: 1,
            folder_path: "INBOX".to_string(),
            uid,
            sender: "alice@example.com".to_string(),
            subject: "Subj".to_string(),
            preview: String::new(),
            date_ts,
            date_display: String::new(),
            unread: false,
            flagged: false,
            has_attachment: false,
            recipients: String::new(),
            thread_count: 1,
            importance: 0,
            tags: Vec::new(),
            answered: false,
            forwarded: false,
            snoozed_until_ts: 0,
        }
    }

    #[test]
    fn collect_extra_remote_indices_skips_empty_and_dedups_by_id_or_account_uid() {
        let local = vec![
            msg(1, 10, 100, 1_700_000_000),
            msg(2, 10, 200, 1_700_000_000),
        ];
        assert!(collect_extra_remote_indices(&local, &[]).is_empty());

        let remote = vec![
            msg(1, 99, 999, 1),  // 同 id 去重
            msg(88, 10, 200, 1), // 同 (account_id, uid) 去重
            msg(3, 10, 300, 1),  // 保留
            msg(3, 11, 301, 1),  // 远端自身同 id 去重
            msg(4, 11, 302, 1),  // 保留
        ];
        assert_eq!(collect_extra_remote_indices(&local, &remote), vec![2, 4]);
    }

    #[test]
    fn compute_date_group_plan_matches_mail_core_date_group_label() {
        let now_ts = 1_700_000_000i64;
        let samples = [
            msg(1, 1, 1, 0),
            msg(2, 1, 2, -100),
            msg(3, 1, 3, now_ts + 3600),
            msg(4, 1, 4, now_ts),
            msg(5, 1, 5, now_ts - 86_400),
            msg(6, 1, 6, now_ts - 3 * 86_400),
            msg(7, 1, 7, now_ts - 10 * 86_400),
            msg(8, 1, 8, now_ts - 30 * 86_400),
        ];
        let (indices, counts) = compute_date_group_plan(samples.iter(), samples.len(), now_ts);
        assert_eq!(indices.len(), samples.len());
        let mut expected_counts = [0usize; 5];
        for (idx, item) in samples.iter().enumerate() {
            let expected = kitemail_mail_core::date_group_label(item.date_ts, now_ts);
            let actual = DATE_GROUP_LABELS[indices[idx] as usize];
            assert_eq!(actual, expected);
            expected_counts[indices[idx] as usize] += 1;
        }
        assert_eq!(counts, expected_counts);
    }

    #[test]
    fn list_view_model_flattens_headers_and_threads() {
        let now_ts = 1_700_000_000i64;
        let mut head = msg(10, 1, 10, now_ts);
        head.thread_count = 3;
        head.tags = vec!["重要".to_string()];
        let yesterday = msg(20, 1, 20, now_ts - 86_400);

        let local = [head.clone(), yesterday.clone()];
        let (group_indices, group_counts) =
            compute_date_group_plan(local.iter(), local.len(), now_ts);
        assert_eq!(group_indices, vec![0, 1]);
        assert_eq!(group_counts[0], 1);
        assert_eq!(group_counts[1], 1);

        // 验证 ListRowModel / message_row_map 的扁平结构语义：
        // 索引 0 为 DateHeader("今天")，索引 1 为带标签的消息行，索引 2 为子邮件，
        // 索引 3 为 DateHeader("昨天")，索引 4 为昨天消息行。
        let rows = vec![
            ListRowModel {
                kind: ListRowKind::DateHeader {
                    group: "今天",
                    count: 1,
                    collapsed: false,
                },
            },
            ListRowModel {
                kind: ListRowKind::Message {
                    source: MessageSourceIndex::Page(0),
                    message_id: head.id,
                    is_collapsed_head: false,
                },
            },
            ListRowModel {
                kind: ListRowKind::ThreadChild {
                    parent_id: head.id,
                    child_index: 0,
                    message_id: 11,
                    is_last: true,
                },
            },
            ListRowModel {
                kind: ListRowKind::DateHeader {
                    group: "昨天",
                    count: 1,
                    collapsed: false,
                },
            },
            ListRowModel {
                kind: ListRowKind::Message {
                    source: MessageSourceIndex::Page(1),
                    message_id: yesterday.id,
                    is_collapsed_head: false,
                },
            },
        ];
        let mut map = HashMap::new();
        map.insert(head.id, 1);
        map.insert(11, 2);
        map.insert(yesterday.id, 4);
        let vm = ListViewModel {
            drafts_view: false,
            rows,
            message_row_map: map,
            loaded_count: 2,
            total: 2,
            has_visible_rows: true,
        };
        assert_eq!(vm.rows.len(), 5);
        assert_eq!(vm.message_row_map.get(&11), Some(&2));
        assert_eq!(vm.message_row_map.get(&20), Some(&4));
    }

    #[test]
    fn estimated_row_height_tracks_layout_and_density() {
        let mut eff = crate::ui::effective_state::EffectiveList {
            focused: false,
            visible: true,
            layout: crate::ui::effective_state::EffectiveListLayout::Cards,
            show_headings: true,
            header_collapsed: false,
            show_avatars: true,
            show_subject: true,
            preview_lines: 1,
            show_stars: true,
            show_attachment_icons: true,
            show_tags: true,
            tags_below: false,
            compact: false,
        };
        assert_eq!(estimated_row_height(false, &eff, 100), px(96.0));

        // 预览行数、隐藏主题、下方标签与字体缩放均反映到估算高度。
        eff.preview_lines = 0;
        assert!(estimated_row_height(false, &eff, 100) < px(96.0));
        eff.preview_lines = 3;
        assert!(estimated_row_height(false, &eff, 100) > px(96.0));
        eff.preview_lines = 1;
        eff.tags_below = true;
        assert!(estimated_row_height(false, &eff, 100) > px(96.0));
        eff.tags_below = false;
        eff.show_subject = false;
        assert!(estimated_row_height(false, &eff, 100) < px(96.0));
        eff.show_subject = true;
        assert!(estimated_row_height(false, &eff, 125) > estimated_row_height(false, &eff, 100));

        eff.compact = true;
        assert_eq!(
            estimated_row_height(false, &eff, 100),
            px(COMPACT_ROW_HEIGHT + 4.0)
        );

        eff.layout = crate::ui::effective_state::EffectiveListLayout::SingleLine;
        assert_eq!(
            estimated_row_height(false, &eff, 100),
            px(WIDE_ROW_HEIGHT + 2.0)
        );
        // 草稿视图始终走卡片布局，不按单行宽表估算。
        assert_eq!(
            estimated_row_height(true, &eff, 100),
            px(COMPACT_ROW_HEIGHT + 4.0)
        );
    }

    #[test]
    fn can_tail_append_requires_matching_layout_and_exact_prefix() {
        let base_sig = ListViewSignature {
            drafts_view: false,
            current_view: CurrentView::AccountFolder,
            selected_folder_id: 1,
            demo_mode: false,
            search_query: String::new(),
            search_scope: SearchScope::ThisFolder,
            server_search_query: String::new(),
            list_sort: MessageSort::DateNewest,
            list_group_by_date: false,
            collapses_threads: false,
            is_wide: false,
            compact: false,
            preview_lines: 1,
            show_subject: true,
            show_tags_below: false,
            ui_text_scale_percent: 100,
            now_day: None,
            page_total: 100,
            page_len: 2,
            remote_len: 0,
            drafts_len: 0,
            expanded_len: 0,
            collapsed_len: 0,
            thread_cache_len: 0,
            pending_removal_len: 0,
            content_hash: 1,
        };
        let mut next_sig = base_sig.clone();
        next_sig.page_len = 3;
        next_sig.content_hash = 2;

        let row = |id: u32, ix: usize| ListRowModel {
            kind: ListRowKind::Message {
                source: MessageSourceIndex::Page(ix),
                message_id: id,
                is_collapsed_head: false,
            },
        };
        let old_rows = vec![row(1, 0), row(2, 1)];
        let new_rows = vec![row(1, 0), row(2, 1), row(3, 2)];
        assert!(can_tail_append(&base_sig, &next_sig, &old_rows, &new_rows));

        // 布局参数变化时不可走增量追加。
        let mut scaled_sig = next_sig.clone();
        scaled_sig.ui_text_scale_percent = 125;
        assert!(!can_tail_append(
            &base_sig,
            &scaled_sig,
            &old_rows,
            &new_rows
        ));

        // 前缀不一致时不可走增量追加。
        let replaced_rows = vec![row(99, 0), row(2, 1), row(3, 2)];
        assert!(!can_tail_append(
            &base_sig,
            &next_sig,
            &old_rows,
            &replaced_rows
        ));

        // 验证 ListState::splice 在尾部追加时保留滚动位置。
        let state = ListState::new(0, gpui_kit::ListAlignment::Top, px(240.0));
        sync_list_state(&state, 20, px(96.0));
        state.scroll_to(gpui_kit::ListOffset {
            item_ix: 12,
            offset_in_item: px(10.0),
        });
        state.splice(20..20, 15);
        assert_eq!(state.item_count(), 35);
        assert_eq!(state.logical_scroll_top().item_ix, 12);
        assert_eq!(state.logical_scroll_top().offset_in_item, px(10.0));
    }

    #[test]
    fn sync_list_state_preserves_scroll_position_and_clamps_when_shrunk() {
        let state = ListState::new(0, gpui_kit::ListAlignment::Top, px(240.0));
        sync_list_state(&state, 20, px(96.0));
        assert_eq!(state.item_count(), 20);
        assert_eq!(state.logical_scroll_top().item_ix, 0);

        state.scroll_to(gpui_kit::ListOffset {
            item_ix: 12,
            offset_in_item: px(10.0),
        });
        sync_list_state(&state, 40, px(96.0));
        assert_eq!(state.item_count(), 40);
        assert_eq!(state.logical_scroll_top().item_ix, 12);
        assert_eq!(state.logical_scroll_top().offset_in_item, px(10.0));

        // 列表缩小时不再越界。
        sync_list_state(&state, 5, px(96.0));
        assert_eq!(state.item_count(), 5);
        assert_eq!(state.logical_scroll_top().item_ix, 5);
        assert_eq!(state.logical_scroll_top().offset_in_item, px(0.0));
    }

    #[test]
    fn wide_row_and_preview_heights_scale_with_ui_text_scale() {
        assert!((scaled_wide_row_height(100) - WIDE_ROW_HEIGHT).abs() < 1e-4);
        assert!((scaled_wide_row_height(135) - WIDE_ROW_HEIGHT * 1.35).abs() < 1e-4);
        assert!((scaled_wide_row_height(150) - WIDE_ROW_HEIGHT * 1.5).abs() < 1e-4);
        assert!((scaled_wide_row_height(999) - WIDE_ROW_HEIGHT * 1.5).abs() < 1e-4);

        assert!((scaled_preview_max_height(2, 100) - 32.0).abs() < 1e-4);
        assert!((scaled_preview_max_height(2, 150) - 48.0).abs() < 1e-4);
        assert!((scaled_preview_max_height(3, 120) - 57.6).abs() < 1e-4);
        assert!((scaled_preview_max_height(3, 135) - 64.8).abs() < 1e-4);
    }

    #[test]
    fn due_column_renders_snooze_time_and_sorts_by_real_fields() {
        assert_eq!(format_due_text(0, "system", "24h", 1_700_000_000), "—");
        assert_eq!(format_due_text(-10, "system", "24h", 1_700_000_000), "—");
        let formatted = format_due_text(1_700_003_600, "system", "24h", 1_700_000_000);
        assert_ne!(formatted, "—");
        assert!(!formatted.is_empty());

        assert_eq!(
            column_sort_for(ListColumn::Due, MessageSort::DateNewest, false),
            MessageSort::DueAsc
        );
        assert_eq!(
            column_sort_for(ListColumn::Due, MessageSort::DueAsc, false),
            MessageSort::DueDesc
        );
        assert_eq!(
            column_sort_arrow(ListColumn::Due, MessageSort::DueAsc, false),
            Some(" ▴")
        );
        assert_eq!(
            column_sort_arrow(ListColumn::Due, MessageSort::DueDesc, false),
            Some(" ▾")
        );
        assert_eq!(
            column_sort_arrow(ListColumn::Due, MessageSort::DateNewest, false),
            None
        );

        assert_eq!(
            column_sort_for(ListColumn::Recipients, MessageSort::DateNewest, false),
            MessageSort::RecipientsAsc
        );
        assert_eq!(
            column_sort_for(ListColumn::Correspondents, MessageSort::DateNewest, true),
            MessageSort::RecipientsAsc
        );
        assert_eq!(
            column_sort_for(ListColumn::Correspondents, MessageSort::DateNewest, false),
            MessageSort::SenderAsc
        );
        assert_eq!(
            column_sort_for(ListColumn::Replied, MessageSort::DateNewest, false),
            MessageSort::RepliedFirst
        );
        assert_eq!(
            column_sort_arrow(ListColumn::Replied, MessageSort::RepliedFirst, false),
            Some(" ▾")
        );
    }

    #[test]
    fn compute_shift_range_selection_handles_forward_reverse_additive_and_missing_anchor() {
        let visible = vec![10, 20, 30, 40, 50];

        // 正向范围：20 -> 40
        let (selected, anchor) =
            compute_shift_range_selection(&visible, Some(20), 40, false, &HashSet::new());
        assert_eq!(selected, HashSet::from([20, 30, 40]));
        assert_eq!(anchor, 20);

        // 反向范围：40 -> 10（保持原锚点 40）
        let (selected, anchor) =
            compute_shift_range_selection(&visible, Some(40), 10, false, &HashSet::from([99]));
        assert_eq!(selected, HashSet::from([10, 20, 30, 40]));
        assert_eq!(anchor, 40);

        // Ctrl+Shift 追加模式：保留已有 99 并追加 20..=30
        let (selected, anchor) =
            compute_shift_range_selection(&visible, Some(20), 30, true, &HashSet::from([99]));
        assert_eq!(selected, HashSet::from([99, 20, 30]));
        assert_eq!(anchor, 20);

        // 无锚点或锚点不在可见列表时：回退为仅选中目标并更新锚点
        let (selected, anchor) =
            compute_shift_range_selection(&visible, Some(999), 30, false, &HashSet::new());
        assert_eq!(selected, HashSet::from([30]));
        assert_eq!(anchor, 30);
    }

    #[test]
    fn visible_message_ids_from_model_includes_remote_and_thread_children_for_select_all() {
        let model = ListViewModel {
            rows: vec![
                ListRowModel {
                    kind: ListRowKind::DateHeader {
                        group: "今天",
                        count: 2,
                        collapsed: false,
                    },
                },
                ListRowModel {
                    kind: ListRowKind::Message {
                        source: MessageSourceIndex::Page(0),
                        message_id: 101,
                        is_collapsed_head: false,
                    },
                },
                ListRowModel {
                    kind: ListRowKind::ThreadChild {
                        parent_id: 101,
                        child_index: 0,
                        message_id: 102,
                        is_last: true,
                    },
                },
                ListRowModel {
                    kind: ListRowKind::Message {
                        source: MessageSourceIndex::RemoteSearch(0),
                        message_id: 201,
                        is_collapsed_head: false,
                    },
                },
                ListRowModel {
                    kind: ListRowKind::Draft { draft_index: 0 },
                },
            ],
            ..Default::default()
        };
        assert_eq!(visible_message_ids_from_model(&model), vec![101, 102, 201]);
    }

    #[test]
    fn extract_active_filter_chips_includes_quick_filters_dates_and_tag() {
        assert!(
            extract_active_filter_chips(QuickFilterSet::default(), None, [None, None]).is_empty()
        );

        let filters = QuickFilterSet {
            unread: true,
            has_attachment: true,
            date_from_ts: Some(1),
            date_to_ts: Some(2),
            ..QuickFilterSet::default()
        };
        let from = chrono::NaiveDate::from_ymd_opt(2026, 4, 1);
        let to = chrono::NaiveDate::from_ymd_opt(2026, 4, 15);
        let chips = extract_active_filter_chips(filters, Some("工作"), [from, to]);

        let labels: Vec<&str> = chips.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["仅未读", "含附件", "2026-04-01 ~ 2026-04-15", "标签：工作"]
        );
        assert_eq!(chips[0].kind, ActiveFilterChipKind::Unread);
        assert_eq!(chips[1].kind, ActiveFilterChipKind::HasAttachment);
        assert_eq!(chips[2].kind, ActiveFilterChipKind::DateRange);
        assert_eq!(chips[3].kind, ActiveFilterChipKind::Tag("工作".to_string()));
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActiveFilterChipKind {
    Unread,
    Starred,
    HasAttachment,
    ToMe,
    FromContacts,
    HighImportance,
    Tagged,
    Today,
    DateRange,
    Tag(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActiveFilterChip {
    pub(crate) kind: ActiveFilterChipKind,
    pub(crate) label: String,
}

pub(crate) fn extract_active_filter_chips(
    filters: QuickFilterSet,
    active_tag_filter: Option<&str>,
    date_range: [Option<chrono::NaiveDate>; 2],
) -> Vec<ActiveFilterChip> {
    let mut chips = Vec::new();
    let is_en = current_locale() == UiLocale::EnUs;
    let bool_items = [
        (
            filters.unread,
            ActiveFilterChipKind::Unread,
            tr("仅未读", "Unread only"),
        ),
        (
            filters.starred,
            ActiveFilterChipKind::Starred,
            tr("仅星标", "Starred only"),
        ),
        (
            filters.has_attachment,
            ActiveFilterChipKind::HasAttachment,
            tr("含附件", "Has attachments"),
        ),
        (
            filters.to_me,
            ActiveFilterChipKind::ToMe,
            tr("直接发给我", "To me"),
        ),
        (
            filters.from_contacts,
            ActiveFilterChipKind::FromContacts,
            tr("来自联系人", "From contacts"),
        ),
        (
            filters.high_importance,
            ActiveFilterChipKind::HighImportance,
            tr("高优先级", "High priority"),
        ),
        (
            filters.tagged,
            ActiveFilterChipKind::Tagged,
            tr("含标签", "Tagged"),
        ),
        (
            filters.today,
            ActiveFilterChipKind::Today,
            tr("今天", "Today"),
        ),
    ];
    for (enabled, kind, label) in bool_items {
        if enabled {
            chips.push(ActiveFilterChip {
                kind,
                label: label.to_string(),
            });
        }
    }
    if filters.date_from_ts.is_some() || filters.date_to_ts.is_some() {
        let label = match date_range {
            [Some(from), Some(to)] => {
                format!("{} ~ {}", from.format("%Y-%m-%d"), to.format("%Y-%m-%d"))
            }
            [Some(from), None] => {
                if is_en {
                    format!("From {}", from.format("%Y-%m-%d"))
                } else {
                    format!("{} 起", from.format("%Y-%m-%d"))
                }
            }
            [None, Some(to)] => {
                if is_en {
                    format!("Until {}", to.format("%Y-%m-%d"))
                } else {
                    format!("至 {}", to.format("%Y-%m-%d"))
                }
            }
            [None, None] => tr("日期范围", "Date range").to_string(),
        };
        chips.push(ActiveFilterChip {
            kind: ActiveFilterChipKind::DateRange,
            label,
        });
    }
    if let Some(tag) = active_tag_filter.filter(|t| !t.trim().is_empty()) {
        chips.push(ActiveFilterChip {
            kind: ActiveFilterChipKind::Tag(tag.to_string()),
            label: if is_en {
                format!("Tag: {tag}")
            } else {
                format!("标签：{tag}")
            },
        });
    }
    chips
}

fn clear_active_filter_chip(
    app: &mut HylkiApp,
    kind: ActiveFilterChipKind,
    cx: &mut Context<HylkiApp>,
) {
    match kind {
        ActiveFilterChipKind::Unread => app.toggle_quick_filter_unread(cx),
        ActiveFilterChipKind::Starred => app.toggle_quick_filter_starred(cx),
        ActiveFilterChipKind::HasAttachment => app.toggle_quick_filter_attachment(cx),
        ActiveFilterChipKind::ToMe => app.toggle_quick_filter_to_me(cx),
        ActiveFilterChipKind::FromContacts => app.toggle_quick_filter_from_contacts(cx),
        ActiveFilterChipKind::HighImportance => app.toggle_quick_filter_high_importance(cx),
        ActiveFilterChipKind::Tagged => app.toggle_quick_filter_tagged(cx),
        ActiveFilterChipKind::Today => app.toggle_quick_filter_today(cx),
        ActiveFilterChipKind::DateRange => app.clear_filter_dates(cx),
        ActiveFilterChipKind::Tag(tag) => app.toggle_sidebar_tag_filter(tag, cx),
    }
}

fn render_active_filter_bar(
    chips: &[ActiveFilterChip],
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let show_clear_all = chips.len() > 1;
    let mut row = h_flex()
        .w_full()
        .flex_shrink_0()
        .flex_wrap()
        .px_2()
        .py_1()
        .gap_1()
        .items_center()
        .border_b_1()
        .border_color(p.border);

    for (ix, chip) in chips.iter().enumerate() {
        let kind = chip.kind.clone();
        row = row.child(
            h_flex()
                .id(("active-filter-chip", ix))
                .px_2()
                .py_0p5()
                .gap_1()
                .items_center()
                .rounded_full()
                .bg(p.accent_soft())
                .text_xs()
                .text_color(p.text)
                .child(SharedString::from(chip.label.clone()))
                .child(
                    div()
                        .id(("active-filter-chip-close", ix))
                        .cursor_pointer()
                        .text_color(p.text_muted)
                        .hover(|s| s.text_color(p.text))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            clear_active_filter_chip(this, kind.clone(), cx);
                        }))
                        .child("×"),
                ),
        );
    }

    if show_clear_all {
        row = row.child(
            Button::new("active-filter-clear-all")
                .ghost()
                .compact()
                .label(tr("全部清除", "Clear all"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.clear_all_list_filters(cx);
                })),
        );
    }

    row.into_any_element()
}
