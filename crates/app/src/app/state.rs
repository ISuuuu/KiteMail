//! `HylkiApp` 状态模型、领域子结构体与共享类型定义。

use super::split_sender;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::text::TextViewState;
use gpui_kit::{
    actions, div, AnyWindowHandle, Context, Entity, FocusHandle, Image, IntoElement, ListState,
    Render, SharedString, Subscription, Window,
};
use kitemail_mail_core::app_lock::AutoLockTracker;
use kitemail_mail_core::cache::{CachedAttachment, KnownContact};
use kitemail_mail_core::config::{self, AccountConfig, AppPreferences};
use kitemail_mail_core::demo::DemoStore;
use kitemail_mail_core::markup::ComposeFormat;
use kitemail_mail_core::worker::MailWorkerHandle;
use kitemail_mail_core::{
    ComposeDraft, FolderSummary, LocalDraft, MailPage, MailTemplate, MessageDetail, MessageSort,
    MessageSummary, OutboxItem, QuickFilterSet, SearchScope, UnifiedView,
};

use crate::network_cost;
use crate::sysnotify::MailNotificationRef;
use crate::tray::TrayHandle;
use crate::ui::command_palette::CommandPaletteState;
use crate::ui::contacts::ContactsState;
use crate::ui::gallery::GalleryState;
use crate::ui::preferences::{PrefTab, SettingsWindow};
use crate::ui::print_preview::PrintPreviewState;
use crate::ui::sidebar;
use crate::ui::toast::{ToastKind, WindowToastQueue};

pub(crate) const UNIFIED_INBOX_FOLDER_ID: u32 = 0;

// ---- L-2：三栏宽度常量（对齐原版 app.rs L270-L341 与 list_header.rs）----

/// 左栏最小宽度（原版 OverlaySplitView `min_sidebar_width`）。
pub(crate) const SIDEBAR_MIN_WIDTH: f32 = 180.0;
/// 左栏最大宽度（原版 `max_sidebar_width`）。
pub(crate) const SIDEBAR_MAX_WIDTH: f32 = 280.0;
/// 侧边栏上半区（统一导航区）手动拖拽时的最小高度（约 2 行导航入口）。
pub(crate) const SIDEBAR_UNIFIED_MIN_HEIGHT: f32 = 72.0;
/// 侧边栏下半区（智能文件夹 / 账号树等可滚动区）拖拽时的保底最小高度。
pub(crate) const SIDEBAR_LOWER_MIN_HEIGHT: f32 = 96.0;
/// 中栏列表最小宽度（列表自身的下限）。
pub(crate) const LIST_MIN_WIDTH: f32 = 280.0;
/// 右栏（阅读器）最小宽度（原版 READER_MIN_WIDTH = 441：顶栏整排动作不被挤出窗口）。
pub(crate) const READER_MIN_WIDTH: f32 = 441.0;
/// 中栏 ≥ 该宽度自动切换单行表格模式（原版 LIST_WIDE_ON，含迟滞）。
pub(crate) const LIST_WIDE_ON: f32 = 600.0;
/// 单行表格模式退回卡片模式的迟滞下限（原版 LIST_WIDE_OFF，两侧留余量防抖动）。
pub(crate) const LIST_WIDE_OFF: f32 = 560.0;
/// 阅读器在下方时的最小高度。
pub(crate) const BELOW_PANE_MIN_HEIGHT: f32 = 200.0;
/// 下方模式列表最小高度。
pub(crate) const BELOW_LIST_MIN_HEIGHT: f32 = 240.0;
/// 下方模式列表默认高度（无持久化值时）。
pub(crate) const BELOW_LIST_DEFAULT_HEIGHT: f32 = 360.0;
/// WP-10-4：内联分屏写信面板的默认高度（贴顶）与最小高度。
pub(crate) const COMPOSE_SPLIT_DEFAULT_HEIGHT: f32 = 440.0;
pub(crate) const COMPOSE_SPLIT_MIN_HEIGHT: f32 = 220.0;
/// 内联分屏里下方阅读器的最小高度（再高就把写信面板压得只剩标题栏了）。
pub(crate) const COMPOSE_SPLIT_READER_MIN_HEIGHT: f32 = 160.0;
/// L-2：宽度拖拽停止后的落盘防抖时长（对齐原版 mail_split.rs SAVE_AFTER = 600ms）。
pub(super) const LAYOUT_SAVE_DEBOUNCE: Duration = Duration::from_millis(600);
/// P3：半屏自动窄轨断点（对齐 Linux `adw::Breakpoint` MaxWidth 1094px，
/// src/app/window.rs）：窗口宽度 ≤ 该值（gpui 逻辑像素，与 DPI 缩放无关）时
/// 自动进入 80px 图标窄轨；扩回 > 该值时交还用户的手动折叠偏好。
pub(crate) const AUTO_RAIL_BREAKPOINT: f32 = 1094.0;

/// L-2：单行表格模式迟滞判定（对齐原版 list_header.rs：进入 ≥600、退出 <560，
/// 两侧留余量防拖拽在阈值附近来回抖动）。
pub(super) fn list_wide_next(current_wide: bool, width: f32) -> bool {
    crate::ui::effective_state::automatic_single_line(current_wide, width)
}

/// P3：半屏自动窄轨判定（对齐 Linux libadwaita MaxWidth 断点语义：宽度 ≤ 断点
/// 即进入窄轨，无迟滞；纯函数便于单测）。
pub(super) fn auto_rail_next(width: f32) -> bool {
    width <= AUTO_RAIL_BREAKPOINT
}

/// P3：窄窗口浮层侧栏宽度（对齐 Linux peek 面板：沿用手动宽度偏好并夹取，
/// 上限再夹到窄轨右侧剩余空间，防止极窄窗口下面板溢出屏幕）。
pub(super) fn peek_sidebar_width(pref_width: f32, viewport_w: f32) -> f32 {
    pref_width
        .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
        .min((viewport_w - sidebar::RAIL_WIDTH).max(0.0))
}

/// 计算侧边栏上下分隔把手拖拽后的上半区高度：
/// 上半区不低于 [`SIDEBAR_UNIFIED_MIN_HEIGHT`]，下半区保底 [`SIDEBAR_LOWER_MIN_HEIGHT`]。
pub(crate) fn clamp_sidebar_unified_height(
    pointer_y: f32,
    container_top: f32,
    container_height: f32,
) -> f32 {
    let max = (container_height - SIDEBAR_LOWER_MIN_HEIGHT).max(SIDEBAR_UNIFIED_MIN_HEIGHT);
    (pointer_y - container_top).clamp(SIDEBAR_UNIFIED_MIN_HEIGHT, max)
}

pub(super) fn is_selected_message_ready_for_popout(
    selected_id: Option<u32>,
    target_id: u32,
    pending_body_id: Option<u32>,
    is_placeholder: bool,
) -> bool {
    !is_placeholder && pending_body_id != Some(target_id) && selected_id == Some(target_id)
}

pub(super) fn should_update_main_reader_on_body_loaded(
    detail_id: u32,
    pending_body_id: Option<u32>,
    popped_out: bool,
    selected_id: Option<u32>,
) -> bool {
    match pending_body_id {
        Some(id) => id == detail_id,
        None => !popped_out || selected_id == Some(detail_id),
    }
}

pub(super) fn popout_cascade_offset(open_count: usize) -> f32 {
    (open_count % 8) as f32 * 28.0
}

pub(super) fn compose_session_active(right_mode: RightPaneMode, compose_detached: bool) -> bool {
    right_mode == RightPaneMode::Compose || compose_detached
}

pub(super) fn should_use_compose_split(
    split: bool,
    reply_inline: bool,
    has_selected_message: bool,
) -> bool {
    split && reply_inline && has_selected_message
}

const MAX_NOTIFIED_MAIL_KEYS: usize = 4096;

/// 会话级新邮件通知去重器（有界 FIFO 淘汰）。
/// 按 `(account_id, folder_id, uid)`、规范化 `(account_id, rfc_message_id)` 与
/// `(account_id, remote_id)` 三重身份键去重，防止同一封邮件因重复同步、
/// UID 重排或并发事件再次弹出通知。
#[derive(Clone, Debug, Default)]
pub(crate) struct InboxNotificationDedup {
    keys: HashSet<String>,
    order: VecDeque<String>,
}

impl InboxNotificationDedup {
    fn normalize_rfc_message_id(raw: &str) -> Option<String> {
        let stripped = raw
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>')
            .trim();
        (!stripped.is_empty()).then(|| stripped.to_ascii_lowercase())
    }

    fn keys_for(mail: &kitemail_mail_core::NewInboxMail) -> Vec<String> {
        let mut out = Vec::with_capacity(3);
        out.push(format!(
            "u:{}:{}:{}",
            mail.account_id, mail.folder_id, mail.uid
        ));
        if let Some(mid) = Self::normalize_rfc_message_id(&mail.rfc_message_id) {
            out.push(format!("m:{}:{mid}", mail.account_id));
        }
        let remote_id = mail.remote_id.trim();
        if !remote_id.is_empty() {
            out.push(format!("r:{}:{remote_id}", mail.account_id));
        }
        out
    }

    pub(crate) fn filter_and_record(
        &mut self,
        incoming: Vec<kitemail_mail_core::NewInboxMail>,
    ) -> Vec<kitemail_mail_core::NewInboxMail> {
        let mut fresh = Vec::new();
        for mail in incoming {
            let mail_keys = Self::keys_for(&mail);
            if mail_keys.iter().any(|k| self.keys.contains(k)) {
                continue;
            }
            for key in mail_keys {
                if self.keys.insert(key.clone()) {
                    self.order.push_back(key);
                }
            }
            while self.order.len() > MAX_NOTIFIED_MAIL_KEYS {
                if let Some(evicted) = self.order.pop_front() {
                    self.keys.remove(&evicted);
                }
            }
            fresh.push(mail);
        }
        fresh
    }

    pub(crate) fn remove_account(&mut self, account_id: u32) {
        let uid_prefix = format!("u:{account_id}:");
        let mid_prefix = format!("m:{account_id}:");
        let remote_prefix = format!("r:{account_id}:");
        let belongs_to_account = |key: &String| {
            key.starts_with(&uid_prefix)
                || key.starts_with(&mid_prefix)
                || key.starts_with(&remote_prefix)
        };
        self.keys.retain(|k| !belongs_to_account(k));
        self.order.retain(|k| !belongs_to_account(k));
    }

    pub(crate) fn clear(&mut self) {
        self.keys.clear();
        self.order.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PopoutReplyKind {
    Reply,
    ReplyAll,
    Forward,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RightPaneMode {
    Reader,
    Compose,
    /// 首次启动欢迎向导（无账号且非 demo 时默认进入，方案文档五.1）。
    Welcome,
}

/// 左栏统一导航的当前视图（方案文档五.1）。
///
/// `AccountFolder` 表示正在浏览某个账号的具体文件夹（此时 `selected_folder_id`
/// 才参与列表请求）；其余视图为跨账号统一视图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CurrentView {
    UnifiedInbox,
    Unread,
    Starred,
    Sent,
    Drafts,
    Archive,
    Junk,
    Trash,
    Snoozed,
    AccountFolder,
}

impl CurrentView {
    /// 对应的 mail-core 统一视图查询；`UnifiedInbox`/`Drafts` 走独立链路。
    pub(crate) fn unified(self) -> Option<UnifiedView> {
        match self {
            Self::Unread => Some(UnifiedView::Unread),
            Self::Starred => Some(UnifiedView::Starred),
            Self::Sent => Some(UnifiedView::Sent),
            Self::Archive => Some(UnifiedView::Archive),
            Self::Junk => Some(UnifiedView::Junk),
            Self::Trash => Some(UnifiedView::Trash),
            Self::Snoozed => Some(UnifiedView::Snoozed),
            Self::UnifiedInbox | Self::Drafts | Self::AccountFolder => None,
        }
    }

    /// 是否为跨账号统一视图（中栏多账号标签胶囊的显示条件）。
    pub(crate) fn is_unified(self) -> bool {
        !matches!(self, Self::AccountFolder)
    }
}

/// 列表日期筛选弹层正在编辑的端（「起始日期 / 结束日期」切换）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DateEnd {
    From,
    To,
}

/// 当地日界的 Unix 秒（含当天）。跨夏令时缺午夜时取当日首个有效时刻，
/// 仍缺失时退回 UTC 午夜（对齐 Linux `start_of_day`）。
pub(crate) fn local_day_start_ts(day: chrono::NaiveDate) -> i64 {
    use chrono::TimeZone;
    day.and_hms_opt(0, 0, 0)
        .and_then(|dt| chrono::Local.from_local_datetime(&dt).earliest())
        .or_else(|| {
            day.and_hms_opt(1, 0, 0)
                .and_then(|dt| chrono::Local.from_local_datetime(&dt).earliest())
        })
        .map(|dt| dt.timestamp())
        .unwrap_or_else(|| {
            day.and_hms_opt(0, 0, 0)
                .map(|dt| dt.and_utc().timestamp())
                .unwrap_or(0)
        })
}

/// Unix 秒 → 当地日历日。
pub(crate) fn ts_to_local_day(ts: i64) -> Option<chrono::NaiveDate> {
    chrono::DateTime::from_timestamp(ts, 0)
        .filter(|dt| *dt > chrono::DateTime::from_timestamp(0, 0).unwrap())
        .map(|dt| dt.with_timezone(&chrono::Local).date_naive())
}

/// WP-07 侧边栏文件夹右键操作弹窗状态（新建子文件夹 / 重命名 / 删除确认）。
#[derive(Clone, Debug)]
pub(crate) enum FolderActionPrompt {
    CreateSubfolder {
        account_id: u32,
        parent_path: String,
        delimiter: char,
    },
    RenameFolder {
        account_id: u32,
        folder_id: u32,
        old_path: String,
        current_name: String,
    },
    DeleteFolder {
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        folder_name: String,
    },
}

/// L-6：阅读器位置（对齐原版 config::ReadingPane #475）：列表右侧 / 列表下方 / 关闭。
///
/// 关闭时列表占满内容区，点击邮件仅选中并在状态栏提示（原版「不展示、不拉取正文、
/// 不标已读」中的前两条因写信 / 复制等动作依赖正文而放宽为仍拉取，但保持不标已读）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ReaderPosition {
    #[default]
    Right,
    Below,
    Hidden,
}

impl ReaderPosition {
    /// 持久化到 preferences.toml 的字符串键（对齐原版 ReadingPane::key）。
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Right => "right",
            Self::Below => "below",
            Self::Hidden => "off",
        }
    }

    /// 从偏好字符串解析（未知值回落 Right，兼容手改配置文件）。
    pub(crate) fn from_key(key: &str) -> Option<Self> {
        match key {
            "right" => Some(Self::Right),
            "below" => Some(Self::Below),
            "off" => Some(Self::Hidden),
            _ => None,
        }
    }
}

// L-2：三栏拖拽把手载荷。gpui 按载荷类型区分拖拽事件；渲染为空白 div（无拖拽预览）。
/// 左栏右缘把手载荷。
pub(crate) struct SidebarDrag;
/// 侧边栏统一导航区与下方分区之间的水平分隔把手载荷。
pub(crate) struct SidebarSplitDrag;
/// 列表与右栏之间的竖直分隔把手载荷（Right 模式）。
pub(crate) struct ListDrag;
/// 列表与下方阅读器之间的水平分隔把手载荷（Below 模式）。
pub(crate) struct BelowDrag;
/// WP-10-4：内联分屏中「阅读器 | 写信器」之间的水平分隔把手载荷
/// （对齐原版 `.split-grab-pill`）。
pub(crate) struct ComposeSplitDrag;

/// WP-08：宽表列头分隔线拖拽载荷。
#[derive(Clone, Copy)]
pub(crate) struct ColumnResizeDrag {
    pub(crate) column: kitemail_mail_core::config::ListColumn,
    pub(crate) start_x: f32,
    pub(crate) start_width: f32,
}

impl Render for ColumnResizeDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl Render for SidebarDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl Render for SidebarSplitDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl Render for ListDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl Render for BelowDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl Render for ComposeSplitDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// 回执卡片的显示状态（原生阅读器、WebView 卡片与独立阅读窗共用同一判定）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReceiptCardState {
    /// 显示「发送回执 / 不发送」。
    pub(crate) ask: bool,
    /// 上次投递未确认，显示「重试发送 / 不发送」。
    pub(crate) retry: bool,
}

impl ReceiptCardState {
    /// 卡片是否要出现在阅读器里。
    pub(crate) fn visible(self) -> bool {
        self.ask || self.retry
    }
}

/// 把回执判定映射成卡片状态（纯函数：`receipt_card` 只负责取事实与派发）。
///
/// `Pending` 表示上次投递未确认：此时只给「重试 / 不发送」，不再自动重发；
/// 垃圾邮件、已发出与本人发信的邮件连重试入口都不给。
pub(super) fn receipt_card_state(
    action: kitemail_mail_core::receipt::ReceiptAction,
    answer: Option<kitemail_mail_core::receipt::ReceiptAnswer>,
    facts: kitemail_mail_core::receipt::ReceiptFacts,
    card_visible: bool,
) -> ReceiptCardState {
    use kitemail_mail_core::receipt::{ReceiptAction, ReceiptAnswer, ReceiptPolicy};
    let retry = action == ReceiptAction::Suppress
        && answer == Some(ReceiptAnswer::Pending)
        && !facts.outgoing
        && !facts.junk
        && !facts.from_self
        && !facts.keyless
        && facts.policy != ReceiptPolicy::Never
        && card_visible;
    ReceiptCardState {
        ask: action.shows_card() && card_visible,
        retry,
    }
}

/// WebView2 让位来源标识：每个浮层 / 菜单 / 弹窗独立占坑，开关幂等，不再依赖脆弱的布尔 diff 或引用计数。
///
/// 阅读器卡片与工具栏可能同时存在多个同类菜单实例（如会话多张卡片或「标签 / 移动到」），
/// 按消息 ID / 工具栏项索引参数化，避免连续切换时旧菜单的关闭回调误撤让位。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PopupOcclusionSource {
    MainMenu,
    ListFilter,
    RowMenu,
    Modal,
    ReaderCardMenu(u32),
    ReaderOverflow,
    ReaderToolbarMenu(u8),
    ComposeFromMenu,
    ComposeFormatMenu,
    ComposeTemplateMenu,
    ComposeScheduleMenu,
    ComposeTranslateMenu,
    SidebarTemplateMenu,
}

/// 将阅读器工具栏按钮项映射为稳定的 `ReaderToolbarMenu(u8)` 判别索引。
pub(crate) const fn reader_toolbar_menu_index(item: kitemail_mail_core::config::ToolbarItem) -> u8 {
    use kitemail_mail_core::config::ToolbarItem as T;
    match item {
        T::Reply => 0,
        T::ReplyAll => 1,
        T::Forward => 2,
        T::Star => 3,
        T::Archive => 4,
        T::Snooze => 5,
        T::Delete => 6,
        T::Spam => 7,
        T::ReadUnread => 8,
        T::Tags => 9,
        T::MoveTo => 10,
        T::Find => 11,
        T::Print => 12,
    }
}

/// 判断是否属于邮件主区域（列表 / 阅读器 / 写信面板）的面板级遮挡源。
pub(crate) fn is_mail_panel_occlusion_source(source: &PopupOcclusionSource) -> bool {
    matches!(
        source,
        PopupOcclusionSource::RowMenu
            | PopupOcclusionSource::ReaderCardMenu(_)
            | PopupOcclusionSource::ReaderOverflow
            | PopupOcclusionSource::ReaderToolbarMenu(_)
            | PopupOcclusionSource::ComposeFromMenu
            | PopupOcclusionSource::ComposeFormatMenu
            | PopupOcclusionSource::ComposeTemplateMenu
            | PopupOcclusionSource::ComposeScheduleMenu
            | PopupOcclusionSource::ComposeTranslateMenu
    )
}

/// 切换文件夹或主视图时清理已卸载邮件面板的遮挡来源，返回是否发生变更。
pub(crate) fn clear_unmounted_mail_panel_occlusion_sources(
    sources: &mut HashSet<PopupOcclusionSource>,
) -> bool {
    let before = sources.len();
    sources.retain(|source| !is_mail_panel_occlusion_source(source));
    sources.len() != before
}

/// 清理已不在当前界面树中的遮挡来源，防止触发按钮卸载后遗漏 `on_open_change(false)` 导致 WebView2 长期隐藏。
pub(crate) fn prune_unmounted_occlusion_sources(
    sources: &mut HashSet<PopupOcclusionSource>,
    in_mail_view: bool,
    reader_visible: bool,
    compose_visible: bool,
    sidebar_full_visible: bool,
    reader_folded: Option<bool>,
    active_native_card_ids: Option<&[u32]>,
) -> bool {
    let before = sources.len();
    sources.retain(|source| match source {
        PopupOcclusionSource::MainMenu
        | PopupOcclusionSource::ListFilter
        | PopupOcclusionSource::Modal => true,
        PopupOcclusionSource::RowMenu => in_mail_view,
        PopupOcclusionSource::SidebarTemplateMenu => sidebar_full_visible,
        PopupOcclusionSource::ReaderCardMenu(id) => {
            reader_visible && active_native_card_ids.is_none_or(|ids| ids.contains(id))
        }
        PopupOcclusionSource::ReaderOverflow => reader_visible && reader_folded != Some(false),
        PopupOcclusionSource::ReaderToolbarMenu(_) => reader_visible && reader_folded != Some(true),
        PopupOcclusionSource::ComposeFromMenu
        | PopupOcclusionSource::ComposeFormatMenu
        | PopupOcclusionSource::ComposeTemplateMenu
        | PopupOcclusionSource::ComposeScheduleMenu
        | PopupOcclusionSource::ComposeTranslateMenu => compose_visible,
    });
    sources.len() != before
}

/// 多来源 WebView2 让位判定纯函数：任一浮层来源处于开启状态即需让位。
pub(crate) fn compute_reader_popup_occluded(sources: &HashSet<PopupOcclusionSource>) -> bool {
    !sources.is_empty()
}

/// 列表页请求视图签名（用于异步分页 / 全局搜索 / 统一视图乱序校验）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PageViewSignature {
    UnifiedInbox,
    AccountFolder { folder_id: u32 },
    UnifiedView { view: UnifiedView },
    AllFoldersSearch { account_id: Option<u32> },
}

/// 列表页请求参数快照（结合 `folder_id` / `query` / 排序 / 筛选签名）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListQuerySignature {
    pub(crate) view: PageViewSignature,
    pub(crate) query: String,
    pub(crate) quick_filters: QuickFilterSet,
    pub(crate) sort: MessageSort,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingPageRequest {
    pub(crate) request_id: u64,
    pub(crate) signature: ListQuerySignature,
    pub(crate) offset: usize,
}

/// 独立读信窗口状态同步快照（主窗口变更星标 / 已读 / 移动 / 删除 / 正文重载时同步）。
#[derive(Clone, Debug, Default)]
pub(crate) struct PopoutSyncPatch {
    pub(crate) flagged: Option<bool>,
    pub(crate) unread: Option<bool>,
    pub(crate) folder_path: Option<String>,
    pub(crate) deleted: bool,
    pub(crate) updated_detail: Option<Arc<MessageDetail>>,
}

pub(super) enum PrefsSaveCmd {
    Save {
        generation: u64,
        data_dir: std::path::PathBuf,
        prefs: Box<AppPreferences>,
    },
    SaveSync {
        data_dir: std::path::PathBuf,
        prefs: Box<AppPreferences>,
        reply: std::sync::mpsc::SyncSender<Result<(), String>>,
    },
    Flush {
        reply: std::sync::mpsc::SyncSender<()>,
    },
}

/// 序列化异步偏好落盘通道：合并高频写入并保证落盘顺序不乱序，退出前可 `flush()`。
#[derive(Clone)]
pub(crate) struct PrefsSaver {
    pub(super) tx: std::sync::mpsc::Sender<PrefsSaveCmd>,
}

impl PrefsSaver {
    pub(super) fn spawn(err_tx: futures::channel::mpsc::Sender<(u64, String)>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<PrefsSaveCmd>();
        let _ = std::thread::Builder::new()
            .name("kitemail-prefs-saver".to_string())
            .spawn(move || {
                type SyncPrefJob = (
                    std::path::PathBuf,
                    Box<AppPreferences>,
                    std::sync::mpsc::SyncSender<Result<(), String>>,
                );
                enum BatchItem {
                    Async(u64, std::path::PathBuf, Box<AppPreferences>),
                    Sync(SyncPrefJob),
                    Flush(std::sync::mpsc::SyncSender<()>),
                }
                fn push_cmd(cmd: PrefsSaveCmd, batch: &mut Vec<BatchItem>) {
                    match cmd {
                        PrefsSaveCmd::Save {
                            generation,
                            data_dir,
                            prefs,
                        } => {
                            if let Some(BatchItem::Async(prev_gen, prev_dir, prev_prefs)) =
                                batch.last_mut()
                            {
                                if *prev_dir == data_dir {
                                    *prev_gen = generation;
                                    *prev_prefs = prefs;
                                    return;
                                }
                            }
                            batch.push(BatchItem::Async(generation, data_dir, prefs));
                        }
                        PrefsSaveCmd::SaveSync {
                            data_dir,
                            prefs,
                            reply,
                        } => {
                            if matches!(
                                batch.last(),
                                Some(BatchItem::Async(_, prev_dir, _)) if *prev_dir == data_dir
                            ) {
                                batch.pop();
                            }
                            batch.push(BatchItem::Sync((data_dir, prefs, reply)));
                        }
                        PrefsSaveCmd::Flush { reply } => {
                            batch.push(BatchItem::Flush(reply));
                        }
                    }
                }

                while let Ok(first) = rx.recv() {
                    let mut batch = Vec::new();
                    push_cmd(first, &mut batch);
                    while let Ok(next) = rx.try_recv() {
                        push_cmd(next, &mut batch);
                    }
                    for item in batch {
                        match item {
                            BatchItem::Async(gen, dir, prefs) => {
                                if let Err(err) = config::save_preferences_in(&dir, &prefs) {
                                    let _ = err_tx.clone().try_send((gen, err));
                                }
                            }
                            BatchItem::Sync((dir, prefs, reply)) => {
                                let res = config::save_preferences_in(&dir, &prefs);
                                let _ = reply.send(res);
                            }
                            BatchItem::Flush(reply) => {
                                let _ = reply.send(());
                            }
                        }
                    }
                }
            });
        Self { tx }
    }

    pub(super) fn enqueue(
        &self,
        generation: u64,
        data_dir: std::path::PathBuf,
        prefs: AppPreferences,
    ) {
        let _ = self.tx.send(PrefsSaveCmd::Save {
            generation,
            data_dir,
            prefs: Box::new(prefs),
        });
    }

    pub(super) fn save_sync(
        &self,
        data_dir: std::path::PathBuf,
        prefs: AppPreferences,
    ) -> Result<(), String> {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        if self
            .tx
            .send(PrefsSaveCmd::SaveSync {
                data_dir: data_dir.clone(),
                prefs: Box::new(prefs.clone()),
                reply: reply_tx,
            })
            .is_err()
        {
            return config::save_preferences_in(&data_dir, &prefs);
        }
        reply_rx
            .recv()
            .unwrap_or_else(|_| config::save_preferences_in(&data_dir, &prefs))
    }

    pub(crate) fn flush(&self) {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        if self
            .tx
            .send(PrefsSaveCmd::Flush { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

/// 回执卡片状态与自动发信防重入纯函数：
/// 同一 `(account_id, message_id)` 在本会话已自动尝试过时，阻断渲染期再次自动派发。
pub(super) fn resolve_receipt_card(
    inflight: bool,
    auto_attempted: bool,
    request: Option<&kitemail_mail_core::receipt::ReceiptRequest>,
    answer: Option<kitemail_mail_core::receipt::ReceiptAnswer>,
    facts: kitemail_mail_core::receipt::ReceiptFacts,
) -> (ReceiptCardState, bool) {
    use kitemail_mail_core::receipt::{self, ReceiptAction};
    let Some(request) = request else {
        return (ReceiptCardState::default(), false);
    };
    if inflight {
        return (ReceiptCardState::default(), false);
    }
    let action = receipt::decide(Some(request), facts);
    if action == ReceiptAction::AutoSend {
        if !auto_attempted {
            return (ReceiptCardState::default(), true);
        }
        return (
            receipt_card_state(ReceiptAction::Ask, answer, facts, facts.card_visible),
            false,
        );
    }
    (
        receipt_card_state(action, answer, facts, facts.card_visible),
        false,
    )
}

/// 系统通知激活校验纯函数：账号存在、文件夹存在且缓存详情存在并匹配账号与文件夹。
pub(super) fn notification_reference_valid(
    reference: &MailNotificationRef,
    accounts: &[AccountConfig],
    folder_exists: bool,
    cached_detail: Option<&MessageDetail>,
) -> bool {
    folder_exists
        && accounts.iter().any(|a| a.id == reference.account_id)
        && cached_detail.is_some_and(|detail| {
            detail.account_id == reference.account_id && detail.folder_id == reference.folder_id
        })
}

/// 日历月份翻页纯函数：将年份钳制在 `1970..=2100`。
pub(super) fn clamp_calendar_month(year: i32, month: u8, delta: i32) -> (i32, u8) {
    let total = i64::from(year) * 12 + i64::from(month) - 1 + i64::from(delta);
    let clamped = total.clamp(1970 * 12, 2100 * 12 + 11);
    (
        clamped.div_euclid(12) as i32,
        (clamped.rem_euclid(12) + 1) as u8,
    )
}

/// 缓存已清洗/拆分后的阅读器正文，避免拖拽/重绘时每帧重复跑 html5ever 解析。
pub(crate) use crate::ui::reader_shared::CachedReaderBody;

// 全局快捷键动作（方案文档五.3）；键绑定注册在 main.rs，
// 动作监听挂在根节点 render 上。
//
// F-1 阶段三：`Reply*` / `ViewMessageSource` 为 Ctrl 组合键动作（不受单键偏好
// 控制）；`SingleKey*` 前缀为单键动作，on_action 守卫里统一检查
// `prefs.single_key_shortcuts`（偏好设置「常规」页可关闭）。
actions!(
    kitemail,
    [
        NewCompose,
        OpenCommandPalette,
        OpenCommandPaletteActions,
        FocusSearch,
        RefreshAllAccounts,
        CloseOverlay,
        SendCompose,
        OpenPreferences,
        QuitApp,
        DeleteSelectedMessage,
        SelectNextMessage,
        SelectPrevMessage,
        SelectAllMessages,
        UndoLastMove,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        ToggleFullscreen,
        ToggleAccountsList,
        OpenShortcutsWindow,
        // ---- F-1 阶段三：组合键（始终生效）----
        ReplyCurrent,
        ReplyAllCurrent,
        ViewMessageSource,
        // ---- F-1 阶段三：单键（受 single_key_shortcuts 偏好控制）----
        SingleKeyNextMessage,
        SingleKeyPrevMessage,
        SingleKeyReply,
        SingleKeyReplyAll,
        SingleKeyForward,
        SingleKeyArchive,
        SingleKeyDelete,
        SingleKeyMarkSpam,
        SingleKeyToggleStar,
        SingleKeyToggleRead,
        SingleKeyCompose,
        SingleKeyBackToList,
        SingleKeyNextCard,
        SingleKeyPrevCard,
        // S-05：数字键 1..9 切换自定义标签（受 single_key_shortcuts && !demo_mode 控制）。
        ToggleTagShortcut1,
        ToggleTagShortcut2,
        ToggleTagShortcut3,
        ToggleTagShortcut4,
        ToggleTagShortcut5,
        ToggleTagShortcut6,
        ToggleTagShortcut7,
        ToggleTagShortcut8,
        ToggleTagShortcut9,
        // L-6：阅读器位置（Ctrl+Alt+1/2/3）与专注模式（Ctrl+Shift+F）。
        SetReaderPositionRight,
        SetReaderPositionBelow,
        SetReaderPositionHidden,
        ToggleFocusMode,
        CloseSettingsWindow,
        LockApp
    ]
);

/// 写信页当前激活联系人自动补全的地址输入行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposeAddressField {
    To,
    Cc,
    Bcc,
}

impl ComposeAddressField {
    /// 胶囊「移动到下一个字段」的顺序：To -> Cc -> Bcc -> To
    /// （对齐 Linux `recipient_row` 的胶囊菜单行为）。
    pub(crate) fn next(self) -> Self {
        match self {
            Self::To => Self::Cc,
            Self::Cc => Self::Bcc,
            Self::Bcc => Self::To,
        }
    }

    /// 稳定的数字下标（用于生成唯一 `ElementId`）。
    pub(crate) fn index(self) -> usize {
        match self {
            Self::To => 0,
            Self::Cc => 1,
            Self::Bcc => 2,
        }
    }

    /// 缺失标签文案（无胶囊时显示在输入框前的占位提示）。
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::To => "收件人",
            Self::Cc => "抄送",
            Self::Bcc => "密送",
        }
    }
}

/// WP-10-3 富文本模式的格式化工具条按钮。
///
/// Windows 版正文是一个多行文本框，没有原版 GTK 富文本编辑器的选区命令，
/// 所以这些按钮做的是「往正文里插入对应语法」——写的是 Markdown 标记，
/// 切换格式 / 发信时按语法转换成 HTML。
/// 回复 / 转发时保留的原邮件完整 HTML（纯文本编辑器仅编辑附言与纯文本引用；
/// 发送/预览非纯文本格式时，将分隔线后的纯文本替换为此处保留的原邮件 HTML）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposeQuotedHtml {
    pub(crate) separator: String,
    pub(crate) html: String,
    pub(crate) is_forward: bool,
    pub(crate) trailing_signature: Option<String>,
}

/// 写信正文内联图片（剪贴板粘贴或本地插入），发送与预览时按 `kitemail-inline://{id}` 解析。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposeInlineImage {
    pub(crate) id: u32,
    pub(crate) filename: String,
    pub(crate) mime: String,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposeMarkup {
    Heading,
    Bold,
    Italic,
    Strike,
    InlineCode,
    BulletList,
    NumberedList,
    Quote,
    CodeBlock,
    HorizontalRule,
    Table,
    Link,
    InlineImage,
}

impl ComposeMarkup {
    /// 工具条从左到右的排列顺序。
    pub(crate) const ALL: [ComposeMarkup; 13] = [
        ComposeMarkup::Heading,
        ComposeMarkup::Bold,
        ComposeMarkup::Italic,
        ComposeMarkup::Strike,
        ComposeMarkup::InlineCode,
        ComposeMarkup::BulletList,
        ComposeMarkup::NumberedList,
        ComposeMarkup::Quote,
        ComposeMarkup::CodeBlock,
        ComposeMarkup::HorizontalRule,
        ComposeMarkup::Table,
        ComposeMarkup::Link,
        ComposeMarkup::InlineImage,
    ];

    /// 按钮气泡提示。
    pub(crate) fn hint(self) -> &'static str {
        match self {
            Self::Heading => "标题 (## 标题)",
            Self::Bold => "加粗 (**文字**)",
            Self::Italic => "斜体 (*文字*)",
            Self::Strike => "删除线 (~~文字~~)",
            Self::InlineCode => "行内代码 (`代码`)",
            Self::BulletList => "无序列表 (- 条目)",
            Self::NumberedList => "有序列表 (1. 条目)",
            Self::Quote => "引用 (> 引用)",
            Self::CodeBlock => "代码块 (```)",
            Self::HorizontalRule => "分割线 (---)",
            Self::Table => "插入 2×2 表格",
            Self::Link => "插入链接 ([文字](https://))",
            Self::InlineImage => "插入内联图片 (PNG/JPEG/WebP/GIF)",
        }
    }

    /// 生成要写进正文的片段：有选区时包裹选区，否则用占位文案。
    pub(crate) fn wrap(self, selected: &str) -> String {
        let text = if selected.is_empty() {
            match self {
                Self::Heading => "标题",
                Self::Bold => "粗体",
                Self::Italic => "斜体",
                Self::Strike => "删除线",
                Self::InlineCode => "代码",
                Self::BulletList => "列表项",
                Self::NumberedList => "列表项",
                Self::Quote => "引用内容",
                Self::CodeBlock => "",
                Self::HorizontalRule => "",
                Self::Table => "",
                Self::Link => "链接文字",
                Self::InlineImage => "图片",
            }
        } else {
            selected
        };
        match self {
            Self::Heading => format!("## {text}"),
            Self::Bold => format!("**{text}**"),
            Self::Italic => format!("*{text}*"),
            Self::Strike => format!("~~{text}~~"),
            Self::InlineCode => format!("`{text}`"),
            Self::BulletList => prefix_lines(text, "- "),
            Self::NumberedList => number_lines(text),
            Self::Quote => prefix_lines(text, "> "),
            Self::CodeBlock => format!("```\n{text}\n```"),
            Self::HorizontalRule => "\n---\n".to_string(),
            Self::Table => {
                "| 列1 | 列2 |\n| --- | --- |\n| 内容1 | 内容2 |\n| 内容3 | 内容4 |".to_string()
            }
            Self::Link => format!("[{text}](https://)"),
            Self::InlineImage => format!("![{text}](kitemail-inline://)"),
        }
    }
}

/// 给每一行加同样的前缀（空行不加），用于列表与引用。
pub(super) fn prefix_lines(text: &str, prefix: &str) -> String {
    text.split('\n')
        .map(|line| {
            if line.trim().is_empty() {
                line.to_string()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 给每一行加递增序号，用于有序列表。
pub(super) fn number_lines(text: &str) -> String {
    let mut n = 0usize;
    text.split('\n')
        .map(|line| {
            if line.trim().is_empty() {
                line.to_string()
            } else {
                n += 1;
                format!("{n}. {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// WP-10-2 写信 From 下拉的一个候选身份（账号默认身份或某个发信别名）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposeFromChoice {
    /// 下拉项与 From 行显示的文本（`Name <addr>` 或纯地址）。
    pub(crate) label: String,
    /// 写入 `ComposeDraft::from_addr` 的值；空 = 账号默认身份。
    pub(crate) from_addr: String,
    /// 别名自带的 Reply-To（选中且用户未填 Reply-To 时预填）。
    pub(crate) reply_to: String,
}

/// 把显示名与地址拼成 `Name <addr>`；缺少显示名时只留地址。
pub(crate) fn format_identity(name: &str, email: &str) -> String {
    let name = name.trim();
    let email = email.trim();
    if email.is_empty() {
        return name.to_string();
    }
    if name.is_empty() {
        email.to_string()
    } else {
        format!("{name} <{email}>")
    }
}

/// 写信收件人胶囊（对齐 Linux `src/ui/recipient_row.rs` 的 `.recipient-pill`）：
/// 一个已确认的收件地址。输入框里按回车 / 逗号 / 空格 / 失焦后转成胶囊。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecipientPill {
    /// 胶囊显示文本：有显示名时用显示名，否则用地址本身。
    pub(crate) label: String,
    /// 实际收件地址（发信与草稿落盘用它，`Name <addr>` 取尖括号内部分）。
    pub(crate) address: String,
    /// 地址格式是否合法；`false` 时渲染红色 `.invalid` 边框。
    pub(crate) valid: bool,
}

impl RecipientPill {
    /// 解析一段收件人文本；空白段返回 `None`。
    ///
    /// 支持 `addr`、`Name <addr>`、以及只写了显示名的半成品（后者
    /// `valid = false`，渲染为红胶囊提示用户补全地址）。
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let (name, email) = split_sender(raw);
        // `split_sender` 对不含尖括号的输入把整段当成显示名返回；
        // 这类输入既可能是裸地址，也可能是纯显示名，统一当地址候选校验。
        let address = if email.is_empty() {
            name.clone()
        } else {
            email
        };
        let valid = looks_like_address(&address);
        let label = if name.is_empty() {
            address.clone()
        } else {
            name
        };
        Some(Self {
            label,
            address,
            valid,
        })
    }

    /// 送入发信 / 草稿的文本：有显示名时保留 `Name <addr>` 形式。
    pub(crate) fn to_field_text(&self) -> String {
        if self.label == self.address {
            self.address.clone()
        } else {
            format!("{} <{}>", self.label, self.address)
        }
    }
}

/// 轻量邮箱格式校验（本地段 + `@` + 含点的域名），用于胶囊 `.invalid` 标红。
pub(crate) fn looks_like_address(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() || s.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    let Some((local, domain)) = s.rsplit_once('@') else {
        return false;
    };
    !local.is_empty()
        && !local.contains('@')
        && !domain.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

/// 按逗号 / 分号（含全角）切分收件人串，忽略 `<>` 内的分隔符
/// （显示名里可能含逗号，如 `Doe, John <j@ex.com>`）。
pub(crate) fn split_recipient_parts(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut buf = String::new();
    let mut depth = 0usize;
    for ch in text.chars() {
        match ch {
            '<' => {
                depth += 1;
                buf.push(ch);
            }
            '>' => {
                depth = depth.saturating_sub(1);
                buf.push(ch);
            }
            ',' | ';' | '，' | '；' | '\n' if depth == 0 => {
                parts.push(std::mem::take(&mut buf));
            }
            _ => buf.push(ch),
        }
    }
    parts.push(buf);
    parts
}

/// 写信字段就地校验错误（对齐 `compose.rs`）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ComposeFieldErrors {
    pub(crate) from_addr: Option<SharedString>,
    pub(crate) to: Option<SharedString>,
    pub(crate) cc: Option<SharedString>,
    pub(crate) bcc: Option<SharedString>,
    pub(crate) reply_to: Option<SharedString>,
}

impl ComposeFieldErrors {
    pub(crate) fn clear(&mut self) {
        self.from_addr = None;
        self.to = None;
        self.cc = None;
        self.bcc = None;
        self.reply_to = None;
    }

    pub(crate) fn clear_address_field(&mut self, field: ComposeAddressField) {
        match field {
            ComposeAddressField::To => self.to = None,
            ComposeAddressField::Cc => self.cc = None,
            ComposeAddressField::Bcc => self.bcc = None,
        }
    }
}

/// 发起发送时的写信窗口归属，用于撤销恢复到合适的写信形态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SendOrigin {
    MainWindow,
    ComposeWindow,
}

/// 撤销发送（Undo Send）与在途发送入队追踪。
/// 记录先持久化到发件箱（Queued + UTC 截止时间戳），撤销 = 删除该记录，到期 / 立即发送 = Worker 投递。
#[derive(Clone, Debug)]
pub(crate) struct PendingSend {
    pub(crate) token: u64,
    pub(crate) account_id: u32,
    pub(crate) draft: ComposeDraft,
    pub(crate) local_draft_id: Option<u32>,
    pub(crate) total_delay_secs: u8,
    /// 与发件箱 `send_at` 对齐的 UTC 截止时间（秒）。
    pub(crate) deadline_utc_secs: Option<i64>,
    /// 若为定时发送，记录计划的 UTC 时间戳；仅用于等待入队回执，不展示撤销发送倒计时。
    pub(crate) scheduled_at: Option<i64>,
    pub(crate) origin: SendOrigin,
    /// 发件箱记录 ID（worker 落盘回执 `OutboxEnqueued` 到达后回填）。
    pub(crate) outbox_id: Option<u32>,
    /// 用户已点击撤销但落盘回执未到：回执到达后删除记录并恢复草稿。
    pub(crate) undo_requested: bool,
    /// 已点击立即发送但落盘回执未到：回执到达后触发投递。
    pub(crate) commit_requested: bool,
    /// 已点击立即发送或倒计时到期，等待 Worker 确认。
    pub(crate) sending_now: bool,
    /// 随发件保留的内联图片字节（撤销发送回填编辑区时恢复，避免占位符失效）。
    pub(crate) inline_images: Vec<ComposeInlineImage>,
    /// 入队失败且无法写回草稿表时的内存兜底错误文案；存在时阻断退出。
    pub(crate) enqueue_failed: Option<SharedString>,
}

/// 主内容区路由（方案文档五.1）：`Mail` 默认三栏，`Gallery` 附件总览，
/// `Contacts` 联系人（后两者保留左栏，中栏 + 右栏整体替换）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MainContentView {
    Mail,
    Gallery,
    Contacts,
}

#[derive(Clone)]
pub(crate) enum SettingsOpenTarget {
    Tab(PrefTab),
    EditAccount(Option<Box<AccountConfig>>),
    PresetAccount(usize),
}

/// 检查更新流程状态（关于浮层里展示；启动检查只写状态栏）。
#[derive(Default)]
pub(crate) struct UpdateState {
    pub(crate) checking: bool,
    pub(crate) downloading: bool,
    pub(crate) download_progress: Option<kitemail_mail_core::update::DownloadProgress>,
    pub(super) pending_install:
        Option<(kitemail_mail_core::update::UpdateInfo, std::path::PathBuf)>,
    pub(crate) info: Option<kitemail_mail_core::update::UpdateInfo>,
    pub(crate) error: Option<SharedString>,
    /// 最近一次检查的结论（已是最新 / 正在检查）。
    pub(crate) status: Option<SharedString>,
}

fn cleanup_pending_update_dir(package_path: &std::path::Path) {
    if let Some(parent) = package_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

impl UpdateState {
    pub(super) fn cancel_install(&mut self) {
        if let Some((_, package_path)) = self.pending_install.take() {
            cleanup_pending_update_dir(&package_path);
            self.downloading = false;
            self.download_progress = None;
            self.status = None;
        }
    }
}

impl Drop for UpdateState {
    fn drop(&mut self) {
        if let Some((_, package_path)) = self.pending_install.take() {
            cleanup_pending_update_dir(&package_path);
        }
    }
}

/// 构建版本：发布流水线注入 `KITEMAIL_VERSION`（标签去掉 v），本地构建回落到 Cargo 版本。
pub(crate) fn app_version() -> &'static str {
    option_env!("KITEMAIL_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// 当前全局浮层（命令面板、快捷键、关于）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActiveModal {
    None,
    CommandPalette,
    /// 键盘快捷键速查（F1 / ?，对齐原版 win.shortcuts）。
    Shortcuts,
    /// 关于 Hylki（对齐原版 win.about）。
    About,
}

/// F-3：最近一次可撤销的移动 / 删除 / 归档记录（状态栏轻量撤销条，15 秒后自动消失）。
#[derive(Clone, Debug)]
pub(crate) struct UndoRecord {
    pub(crate) account_id: u32,
    pub(crate) message_id: u32,
    /// RFC Message-ID（撤销时用于在服务端当前文件夹定位邮件）。
    pub(crate) rfc_message_id: String,
    /// 撤销时邮件所在的文件夹（回收站 / 归档 / 垃圾 / 移动目标）。
    pub(crate) current_folder_path: String,
    /// 移动 / 删除 / 归档前邮件所在的文件夹路径（撤销时的恢复目标）。
    pub(crate) original_folder_path: String,
    /// 动作描述（如「已删除」「已归档」「已移动」）。
    pub(crate) action_label: SharedString,
    /// 记录时刻（用于 15 秒过期与定时清理比对）。
    pub(crate) at: Instant,
}

/// F-3：请求发出时捕获的撤销前半段信息（成功回执到达后补全为 [`UndoRecord`]）。
#[derive(Clone, Debug)]
pub(super) struct PendingUndo {
    pub(super) account_id: u32,
    pub(super) message_id: u32,
    pub(super) original_folder_path: String,
    pub(super) action_label: SharedString,
    pub(super) at: Instant,
}

impl PendingUndo {
    /// 用成功回执携带的服务端定位信息补全撤销记录。
    pub(super) fn into_record(
        self,
        dest_folder_path: String,
        rfc_message_id: String,
    ) -> UndoRecord {
        UndoRecord {
            account_id: self.account_id,
            message_id: self.message_id,
            rfc_message_id,
            current_folder_path: dest_folder_path,
            original_folder_path: self.original_folder_path,
            action_label: self.action_label,
            at: self.at,
        }
    }
}

/// 撤销条过期时长（秒）。
pub(super) const UNDO_TTL_SECS: u64 = 15;

/// B-2：列表行菜单触发的「等正文加载完成后执行」的后续动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingRowAction {
    Reply,
    ReplyAll,
    Forward,
    EditAsNew,
    CopyBody,
    ViewSource,
}

/// OpenPGP 口令解锁弹窗用途（读信解密 / 发件箱重试签名）。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PgpPassphrasePurpose {
    DecryptMessage { account_id: u32, message_id: u32 },
    RetryOutbox { account_id: u32, outbox_id: u32 },
}

/// 居中模态 OpenPGP 口令解锁弹窗状态（纯内存瞬态）。
#[derive(Clone, Debug)]
pub(crate) struct PgpPassphrasePrompt {
    pub(crate) purpose: PgpPassphrasePurpose,
    pub(crate) title: SharedString,
    pub(crate) detail: SharedString,
    pub(crate) error: Option<SharedString>,
}

/// 写信发送前内联二次确认类型（遗漏附件关键词 / 空主题）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ComposeSendConfirmKind {
    MissingAttachment { keyword: String },
    EmptySubject,
}

/// 写信发送前内联二次确认状态（保留可选的定时发送时间戳）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposeAttachmentReminder {
    pub(crate) kind: ComposeSendConfirmKind,
    pub(crate) schedule_at: Option<i64>,
}

#[derive(PartialEq)]
pub(crate) struct ComposeWindowSnapshot {
    pub(super) ui_text_scale_percent: u32,
    pub(super) dark_mode: bool,
    pub(super) reader_zoom_percent: u32,
    pub(super) block_remote_images: bool,
    pub(super) accounts: Vec<AccountConfig>,
    pub(super) compose_account_id: u32,
    pub(super) compose_draft_id: Option<u32>,
    pub(super) compose_show_cc_bcc: bool,
    pub(super) compose_from_addr: String,
    pub(super) compose_from_custom: bool,
    pub(super) compose_format: ComposeFormat,
    pub(super) compose_preview: bool,
    pub(super) compose_quoted_html_present: bool,
    pub(super) compose_detached: bool,
    pub(super) compose_schedule_open: bool,
    pub(super) compose_schedule_error: Option<SharedString>,
    pub(super) compose_template_save_open: bool,
    pub(super) compose_attachments: Vec<String>,
    pub(super) inline_images_summary: Vec<(u32, String, usize)>,
    pub(super) compose_pgp_expanded: bool,
    pub(super) inline_image_preview_id: Option<u32>,
    pub(super) compose_contact_picker_field: Option<ComposeAddressField>,
    pub(super) compose_confirm_discard: bool,
    pub(super) compose_autocomplete_field: Option<ComposeAddressField>,
    pub(super) compose_autocomplete_selected: Option<usize>,
    pub(super) compose_to_pills: Vec<RecipientPill>,
    pub(super) compose_cc_pills: Vec<RecipientPill>,
    pub(super) compose_bcc_pills: Vec<RecipientPill>,
    pub(super) compose_autosave_pending: bool,
    pub(super) compose_autosaved_at: Option<SharedString>,
    pub(super) known_contacts_len: usize,
    pub(super) compose_attachment_reminder: Option<ComposeAttachmentReminder>,
    pub(super) compose_cloud_prompt: Option<Vec<String>>,
    pub(super) compose_cloud_busy: usize,
    pub(super) compose_translation: Option<crate::ui::translate::ComposeTranslationState>,
    pub(super) compose_field_errors: ComposeFieldErrors,
    pub(super) compose_template_error: Option<SharedString>,
    pub(super) templates_len: usize,
    pub(super) pending_forward_msg_id: Option<u32>,
    pub(super) compose_session_generation: u64,
    pub(super) compose_autosave_generation: u64,
    pub(super) pgp_sign_override: Option<bool>,
    pub(super) pgp_encrypt_override: Option<bool>,
    pub(super) reader_popup_open: bool,
    pub(super) compose_toasts: Vec<(String, ToastKind, SharedString, Option<SharedString>)>,
}

/// 任务四：后台历史索引驱动状态（按账号/文件夹视图隔离；最多 1 个在途批次，事件驱动排队）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BackfillDriveState {
    pub(super) in_flight: bool,
    pub(super) exhausted: bool,
}

/// 全局与子窗口 Toast 队列及持久状态行。
pub(crate) struct ToastHub {
    /// 持续性连接 / 同步 / 迁移状态文本（不再承担瞬时结果和错误提示）。
    pub(crate) status_line: SharedString,
    /// 主窗口、独立写信窗口与独立设置窗口各自维护的 Toast 队列。
    pub(crate) toasts: WindowToastQueue,
    pub(crate) compose_toasts: WindowToastQueue,
    pub(crate) settings_toasts: WindowToastQueue,
    pub(super) toast_expiry_scheduled: bool,
}

/// 锁屏状态异步落盘保序协调器：
/// 为每次状态切换分配单调递增序号，后台任务持锁落盘前校验自身是否仍为最新意图，
/// 防止连续快速锁定/解锁时旧任务乱序把过期状态覆写回磁盘与凭据管理器。
pub(crate) struct AppLockPersistCoordinator {
    persist_seq: std::sync::atomic::AtomicU64,
    persist_lock: std::sync::Mutex<()>,
}

impl AppLockPersistCoordinator {
    pub(crate) const fn new() -> Self {
        Self {
            persist_seq: std::sync::atomic::AtomicU64::new(0),
            persist_lock: std::sync::Mutex::new(()),
        }
    }

    pub(crate) fn next_seq(&self) -> u64 {
        self.persist_seq
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1
    }

    pub(crate) fn persist_if_latest<E>(
        &self,
        seq: u64,
        persist_fn: impl FnOnce() -> Result<(), E>,
    ) -> Result<bool, E> {
        let _guard = self
            .persist_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.persist_seq.load(std::sync::atomic::Ordering::Acquire) != seq {
            return Ok(false);
        }
        persist_fn()?;
        Ok(true)
    }
}

pub(crate) fn app_lock_persist_coordinator() -> &'static AppLockPersistCoordinator {
    static COORDINATOR: std::sync::OnceLock<AppLockPersistCoordinator> = std::sync::OnceLock::new();
    COORDINATOR.get_or_init(AppLockPersistCoordinator::new)
}

/// 应用锁屏密码哈希、失败计数与空闲追踪状态。
pub(crate) struct AppLockSession {
    // ---- 应用锁屏密码与自动锁定状态机 ----
    pub(super) app_lock_hash: Option<String>,
    pub(super) lock_failed_attempts: u32,
    pub(super) lock_tracker: AutoLockTracker,
    pub(super) restore_detached_compose_on_unlock: bool,
}

/// WebView2 宿主、线程同步锚点及右键菜单遮挡协调状态。
pub(crate) struct WebViewCoordinator {
    #[cfg(windows)]
    pub(crate) reader_webview: Option<std::rc::Rc<crate::webview_host::WebViewHost>>,
    #[cfg(windows)]
    pub(crate) reader_webview_key: Option<u64>,
    #[cfg(windows)]
    pub(crate) reader_webview_warmup_scheduled: bool,
    #[cfg(windows)]
    pub(crate) reader_webview_is_thread: bool,
    #[cfg(windows)]
    pub(crate) reader_thread_synced_folds: Option<Vec<u32>>,
    #[cfg(windows)]
    pub(crate) reader_thread_synced_meta: Option<u64>,
    #[cfg(windows)]
    pub(crate) reader_thread_scroll_anchor: Option<(u32, u32, i32)>,
    #[cfg(windows)]
    pub(crate) compose_preview_webview_key:
        Option<(String, crate::webview_host::DocumentAppearance, bool)>,
    /// 列表行右键菜单的关闭与释放订阅：菜单打开期间正文 WebView2 让位，关闭或释放后恢复。
    pub(super) row_menu_sub: Option<(Subscription, Subscription)>,
    pub(super) row_menu_entity_id: Option<gpui_kit::EntityId>,
    pub(super) popup_occlusion_sources: HashSet<PopupOcclusionSource>,
}

/// 写信草稿、分屏高度、发件队列与自动保存防抖状态。
pub(crate) struct ComposeSession {
    pub(crate) compose_draft_id: Option<u32>,
    /// WP-10-4 写信是否以「阅读器在上、写信器在下」的内联分屏呈现
    /// （对齐原版 `compose_inline` / `.reader-split`）。仅回复 / 转发且
    /// 阅读器里有可对照的邮件时成立。
    pub(crate) compose_split: bool,
    /// 内联分屏中写信面板的高度（贴底，px）；拖拽中间手柄时更新。
    pub(crate) compose_split_height: f32,
    pub(crate) compose_in_reply_to: String,
    /// 当前正在等待导出原附件的转发邮件 ID。
    pub(crate) pending_forward_msg_id: Option<u32>,
    pub(crate) compose_cc_pills: Vec<RecipientPill>,
    pub(crate) compose_bcc_pills: Vec<RecipientPill>,
    /// WP-10-1 最近一次点击编辑的胶囊下标（再次提交时尽量放回原位置）。
    pub(super) compose_pill_resume: Option<(ComposeAddressField, usize)>,
    /// F-4 草稿自动保存：防抖代际（每次输入变更 +1，旧定时器醒来后失效）。
    pub(super) compose_autosave_generation: u64,
    pub(super) compose_session_generation: u64,
    /// F-4 自上次落库以来写信内容有变更（变更事件仅由真实编辑触发）。
    pub(super) compose_autosave_dirty: bool,
    /// F-4 自动保存请求已发出（`DraftSaved` 回执到达后显示提示并绑定草稿 ID）。
    pub(super) compose_autosave_pending: bool,
    /// F-4 当前草稿是否由自动保存静默创建（「放弃」时连同该草稿删除）。
    pub(super) compose_autosaved_new: bool,
    /// 当前写信会话初始/最近已保存状态的表单快照哈希（用于准确判定是否产生未保存修改）。
    pub(super) compose_clean_snapshot_hash: Option<u64>,
    /// 多令牌发送缓冲队列（延迟撤销发送 / 入队中 / 失败内存兜底）。
    pub(crate) pending_sends: Vec<PendingSend>,
    pub(super) send_ticker_running: bool,
    pub(super) next_send_token: u64,
    /// 写信端翻译请求代际（写信会话切换后过期回包丢弃）。
    pub(super) compose_translation_generation: u64,
    /// 本次会话上次写信翻译选用的目标语言（供翻译菜单置顶推荐）。
    pub(crate) last_compose_translate_target: Option<String>,
    /// D-04：逐封 OpenPGP 覆盖开关（`None` 沿用账号默认与全局策略；新会话/切换账号时重置）。
    pub(crate) pgp_sign_override: Option<bool>,
    pub(crate) pgp_encrypt_override: Option<bool>,
    /// 本次写信会话内存中的内联图片列表（发送与预览时按 `kitemail-inline://{id}` 解析）。
    pub(crate) inline_images: Vec<ComposeInlineImage>,
    pub(crate) next_inline_image_id: u32,
    /// 用户是否主动展开了发件人行下方的 OpenPGP 签名/加密控制行（无密钥时默认折叠）。
    pub(crate) compose_pgp_expanded: bool,
    /// 当前正在放大预览的内联图片 ID（供 C-05/C-06 灯箱使用，新会话自动清空）。
    pub(crate) inline_image_preview_id: Option<u32>,
    /// 当前打开快捷通讯录选人弹层的收件人字段（`None` = 关闭，新会话/结束会话自动清空）。
    pub(crate) compose_contact_picker_field: Option<ComposeAddressField>,
}

/// 附件抽屉图片灯箱的加载状态机（对齐附件总览预览，避免失败后永久停在加载中）。
#[derive(Clone)]
pub(crate) enum DrawerImagePreviewStatus {
    Loading,
    Loaded(Arc<Image>),
    Unsupported,
    Failed(SharedString),
}

/// 附件抽屉图片灯箱当前项（同邮件多图左右切换时整体替换）。
#[derive(Clone)]
pub(crate) struct DrawerImagePreview {
    pub(crate) attachment_id: u32,
    pub(crate) filename: String,
    pub(crate) mime_type: String,
    pub(crate) status: DrawerImagePreviewStatus,
}

/// 阅读器详情缓存、页内查找、附件抽屉与回执追踪状态。
pub(crate) struct ReaderSession {
    /// 每当 `selected_message` 切换或正文/附件/线程顺序原地变更时递增，用于 WebView key O(1) 判等。
    pub(crate) selected_detail_rev: u64,
    /// `selected_message` 是否仅是 `show_message_loading` 写入的空占位详情。
    pub(crate) selected_message_is_placeholder: bool,
    /// 正在等待远端正文的邮件 ID：用于立即占位显示并丢弃过期正文回包。
    pub(crate) pending_body_message_id: Option<u32>,
    /// 选中未读的折叠会话代表行且本地暂无线程元数据时，待正文加载后补标同文件夹会话成员已读。
    pub(crate) pending_mark_thread_seen: Option<u32>,
    pub(super) print_preview_generation: u64,
    /// 审计第 19 项：阅读端翻译请求代际（发起新请求即推进，过期回包丢弃）。
    pub(super) reader_translation_generation: u64,
    /// 附件抽屉逐项下载进度、批量保存状态与内联错误。
    pub(crate) downloading_attachment_ids: HashSet<u32>,
    pub(crate) saving_all_attachments: bool,
    pub(crate) attachment_item_errors: HashMap<u32, SharedString>,
    pub(crate) attachment_drawer_error: Option<SharedString>,
    /// 阅读器是否强制以纯文本渲染（false = 有 HTML 时渲染富文本）。
    pub(crate) reader_prefer_plain: bool,
    /// 本次会话中用户手动放行远程图片的邮件 ID 集合。
    pub(crate) allowed_remote_image_ids: HashSet<u32>,
    /// 当前会话阅读器中处于折叠状态的卡片邮件 ID 集合。
    pub(crate) collapsed_thread_cards: HashSet<u32>,
    /// 当前会话阅读器中处于「查看邮件原文」模式的卡片邮件 ID 集合。
    pub(crate) raw_source_message_ids: HashSet<u32>,
    /// WP-09：阅读器中已展开历史引用块的邮件 ID 集合（默认折叠）。
    pub(crate) expanded_quote_message_ids: HashSet<u32>,
    /// WP-09：底部附件抽屉折叠状态、高度、列表/网格模式与排序方向。
    pub(crate) attachment_drawer_collapsed: bool,
    pub(crate) attachment_drawer_height: f32,
    pub(crate) attachment_drawer_list_view: bool,
    pub(crate) attachment_drawer_sort_desc: bool,
    /// WP-09：附件缩略图内存缓存与已请求标记（缓存上限 128 条）。
    pub(crate) attachment_thumb_cache: HashMap<u32, Arc<Image>>,
    pub(super) attachment_thumb_order: VecDeque<u32>,
    pub(crate) attachment_thumb_requested: HashSet<u32>,
    /// WP-09：正在从服务器剥离中的附件 ID 集合及待二次确认的附件 ID。
    pub(crate) stripping_attachment_ids: HashSet<u32>,
    pub(crate) pending_strip_attachment_id: Option<u32>,
    /// WP-09：附件抽屉图片点击大图预览状态机。
    pub(crate) drawer_image_preview: Option<DrawerImagePreview>,
    /// WP-09：阅读器页内查找栏状态与每个卡片的 `TextViewState` 缓存。
    pub(crate) reader_find_open: bool,
    pub(crate) reader_find_input: Entity<InputState>,
    pub(crate) reader_find_query: String,
    pub(crate) reader_find_active_match: usize,
    pub(crate) reader_find_total_matches: usize,
    pub(crate) reader_text_states: HashMap<u32, (String, Entity<TextViewState>)>,
    pub(crate) reader_body_cache: HashMap<u32, CachedReaderBody>,
    /// 双击列表行或右键「在独立窗口中打开」时若正文尚未拉取完成，记录此邮件 ID 集合，待 MessageBodyLoaded 时自动弹出独立窗口。
    pub(crate) pending_popout_message_ids: std::collections::HashSet<u32>,
    /// 已打开的独立阅读窗口句柄表（按邮件 ID 去重激活，关闭时移除）。
    pub(super) popout_message_windows: HashMap<u32, AnyWindowHandle>,
    /// 主窗口对已打开独立阅读窗的状态增量同步（星标 / 已读 / 移动 / 删除）。
    pub(super) popout_sync_patches: HashMap<u32, PopoutSyncPatch>,
    /// 选中邮件已读标记代际（用于 2 秒延迟标已读防抖）。
    pub(super) read_mark_generation: u64,
    /// 已读回执正在投递的邮件（账号 + 消息 ID）：
    /// 界面重复渲染时不再重复派发，直到 worker 回执到达。
    pub(crate) receipt_inflight: HashSet<(u32, u32)>,
    /// 本会话已自动尝试投递过回执的邮件（账号 + 消息 ID）：
    /// 阻断 worker 返回 `answer: None` 时渲染期无限自动重发死循环。
    pub(crate) receipt_auto_attempted: HashSet<(u32, u32)>,

    // ---- B-5：单封邮件亮 / 暗背景覆盖（msg_id → true=暗 / false=亮，会话级不持久化）----
    pub(crate) message_bg_picks: HashMap<u32, bool>,
}

/// 列表分页、历史回溯驱动、轮询时钟与撤销/列宽状态。
pub(crate) struct ListSession {
    /// 当前列表已展开的总条数上限（初始为偏好 `page_size`，滚到底部每次递增一批）。
    pub(crate) loaded_limit: usize,
    /// 任务四：后台历史索引驱动状态（最多一个在途批次，事件驱动排队）。
    pub(crate) backfill: BackfillDriveState,
    /// 审计第 8 项：系统网络计费状态（未知状态按非计费处理，走当前正常策略）。
    pub(crate) network_cost: network_cost::NetworkCostClass,
    /// 后台计费网络状态查询是否正在进行（避免并发重复探测）。
    pub(super) metered_query_inflight: bool,
    /// 待二次确认的「清空文件夹」目标 `(account_id, folder_id, folder_path, 显示名)`。
    pub(crate) pending_empty_folder: Option<(u32, u32, String, String)>,
    /// 待二次确认的「移除账号」目标 `(account_id, 显示名)`。
    pub(crate) pending_remove_account: Option<(u32, String)>,
    /// B-2：列表行菜单挂起的后续动作（等对应正文加载完成后执行）。
    pub(crate) pending_row_action: Option<(u32, PendingRowAction)>,
    /// F-3：进行中的移动 / 删除 / 归档，按 `(account_id, message_id)` 键索引（成功回执到达后转成 `last_move_undo`）。
    pub(super) pending_undos: HashMap<(u32, u32), PendingUndo>,
    /// T-12：正在后台移除中的邮件 `(account_id, message_id)`，用于列表乐观隐藏与连按防重。
    pub(crate) pending_removal_ids: HashSet<(u32, u32)>,
    /// F-3：最近一次可撤销的移动 / 删除 / 归档记录（状态栏撤销条）。
    pub(crate) last_move_undo: Option<UndoRecord>,
    /// 列表请求单调 ID、最新有效世代号与在途请求快照（按 `request_id` 精确匹配，防止乱序覆盖）。
    pub(super) next_page_request_id: u64,
    pub(super) page_request_generation: u64,
    pub(super) inflight_page_requests: HashMap<u64, PendingPageRequest>,
    /// 各账号上一轮同步完成时刻，供按账号轮询周期判定到期（审计第 6 项；
    /// demo 模式不轮询）。停用 / 删除的账号不保留。
    pub(super) poll_last_sync: HashMap<u32, Instant>,
    /// 会话级新邮件通知去重器，按 UID / Message-ID / remote_id 防止同一封邮件重复弹出通知。
    pub(super) notified_inbox_dedup: InboxNotificationDedup,
    /// 中栏列表宽度（≥280；Hidden / Welcome 模式下列表可能占满或保持该宽度）。
    pub(crate) list_width: f32,
    /// 宽度落盘防抖截止时刻（`None` 表示无待写入）。
    pub(super) layout_save_deadline: Option<Instant>,
    /// 宽度落盘防抖任务是否已在后台轮询（避免每次拖拽都重复 spawn）。
    pub(super) layout_save_scheduled: bool,
    /// 阅读器在下方时列表的高度（持久化到 prefs.list_below_height）。
    pub(crate) list_below_height: f32,

    // ---- WP-08：宽表列宽、内联会话展开、日期分组折叠 ----
    pub(crate) list_column_widths: HashMap<kitemail_mail_core::config::ListColumn, f32>,
    /// 本次进程会话期间在「未读」视图中展示过的邮件 `(message_id -> account_id)`。
    /// 已读后仍保留在「未读」列表中，直至程序退出、所属账号被删除或切换数据目录。
    pub(crate) unread_session_retained_ids: HashMap<u32, u32>,
}

impl ListSession {
    pub(crate) fn record_unread_retained(&mut self, items: &[MessageSummary]) {
        for item in items {
            self.unread_session_retained_ids
                .insert(item.id, item.account_id);
        }
    }
}

pub(crate) struct HylkiApp {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) demo_mode: bool,
    pub(crate) demo_store: Arc<DemoStore>,
    pub(crate) worker: Option<Arc<MailWorkerHandle>>,
    /// 审计第 21 项：MCP 本地命名管道服务句柄（启用设置时启动，禁用 / 退出时关闭）。
    pub(crate) mcp: Option<Arc<kitemail_mail_core::mcp::McpServerHandle>>,
    /// 最近一次 MCP 服务启动失败原因（禁用或启动成功时清零）。
    pub(crate) mcp_last_error: Option<SharedString>,
    pub(crate) accounts: Vec<AccountConfig>,
    pub(crate) folders_by_account: BTreeMap<u32, Vec<FolderSummary>>,
    /// `0` means Unified Inbox across all accounts.
    pub(crate) selected_folder_id: u32,
    /// 左栏统一导航当前视图（决定列表请求走统一视图还是具体文件夹）。
    pub(crate) current_view: CurrentView,
    /// 中栏邮件列表状态（用于可变行高 `list` 虚拟化与底部自动预加载）。
    pub(crate) list_state: ListState,
    /// 中栏邮件列表预计算视图模型缓存（按结构签名增量重建）。
    pub(crate) list_view_cache: crate::ui::message_list::ListViewModelCache,
    /// 正在从本地缓存增量追加下一批邮件（防止重复触发）。
    pub(crate) loading_more_local: bool,
    /// 正在从远端服务器（IMAP / Graph）预加载更早历史邮件（防止重复触发）。
    pub(crate) loading_more_remote: bool,
    pub(crate) current_page: MailPage,
    pub(crate) selected_message: Option<Arc<MessageDetail>>,
    /// Ctrl+点击 / Shift+范围多选的邮件 ID 集合。
    pub(crate) selected_message_ids: HashSet<u32>,
    /// Shift+点击范围多选的锚点邮件 ID（普通点击 / Ctrl+点击 / 键盘上下移动时更新，切文件夹或清空选中时复位）。
    pub(crate) selection_anchor_id: Option<u32>,
    pub(crate) drafts: Vec<LocalDraft>,
    /// WP-10-5 写信模板（`Save as Template` 保存的整套草稿快照）。
    pub(crate) templates: Vec<MailTemplate>,
    pub(crate) outbox_by_account: BTreeMap<u32, Vec<OutboxItem>>,
    pub(crate) right_mode: RightPaneMode,
    /// WP-10：首次启动欢迎向导当前步骤（0..=4：Welcome -> Theme & Layout -> Add Account -> Sync & AI -> Ready）。
    pub(crate) welcome_step: usize,
    pub(crate) search_input: Entity<InputState>,
    pub(crate) search_query: String,

    // Compose / Reply fields
    pub(crate) compose_account_id: u32,
    pub(crate) compose_to: Entity<InputState>,
    pub(crate) compose_cc: Entity<InputState>,
    pub(crate) compose_bcc: Entity<InputState>,
    /// Cc / Bcc 输入行是否展开（默认折叠，方案文档页面 3）。
    pub(crate) compose_show_cc_bcc: bool,
    /// WP-10-2 自定义发件人（`Name <addr>` 或纯地址）；空 = 沿用所选账号默认身份。
    pub(crate) compose_from_addr: String,
    /// WP-10-2 是否处于「自定义 From」手输态（对应原版 `custom_from_row`）。
    pub(crate) compose_from_custom: bool,
    /// WP-10-2 自定义 From 的手输框。
    pub(crate) compose_from: Entity<InputState>,
    /// WP-10-2 `Reply-To` 行（空 = 不写该信头）。
    pub(crate) compose_reply_to: Entity<InputState>,
    pub(crate) compose_subject: Entity<InputState>,
    pub(crate) compose_body: Entity<TextareaState>,
    /// WP-10-3 正文格式（富文本 / Markdown / HTML / 纯文本）。
    ///
    /// 与原版一致，切换格式会把正文转换成目标表示；当前格式随草稿一起
    /// 落盘（`body_format`），重新打开草稿时按原格式恢复。
    pub(crate) compose_format: ComposeFormat,
    pub(crate) compose_preview: bool,
    /// 回复 / 转发时保留的原邮件 HTML（纯文本编辑区保留纯文本引用，发信/预览时还原原邮件 HTML）。
    pub(crate) compose_quoted_html: Option<ComposeQuotedHtml>,
    /// WP-10-4 写信任意弹出为独立窗口：主窗口回到阅读器，不再重复画写信页。
    pub(crate) compose_detached: bool,
    /// 独立写信窗口的句柄（`None` = 未弹出或在别处已被关掉）。
    pub(crate) compose_window: Option<AnyWindowHandle>,
    /// WP-10-5 定时发送：自定义时间输入行是否展开（预设时间直接从下拉里选）。
    pub(crate) compose_schedule_open: bool,
    /// WP-10-5 自定义定时时间手输框（`YYYY-MM-DD HH:MM`）。
    pub(crate) compose_schedule_input: Entity<InputState>,
    /// WP-10-5 自定义定时时间的校验提示。
    pub(crate) compose_schedule_error: Option<SharedString>,
    /// WP-10-5 保存模板时的名称输入行是否展开。
    pub(crate) compose_template_save_open: bool,
    /// WP-10-5 保存模板的名称输入框。
    pub(crate) compose_template_name: Entity<InputState>,
    pub(crate) compose_attachments: Vec<String>,
    /// 写信退出前未保存确认条显示状态。
    pub(crate) compose_confirm_discard: bool,
    /// 当前触发联系人自动补全的地址框。
    pub(crate) compose_autocomplete_field: Option<ComposeAddressField>,
    /// 自动补全下拉框当前键盘高亮的候选下标（`None` 表示尚未用上下键选中）。
    pub(crate) compose_autocomplete_selected: Option<usize>,
    /// WP-10-1 收件人胶囊：To / Cc / Bcc 各自已确认的地址列表。
    pub(crate) compose_to_pills: Vec<RecipientPill>,
    pub(super) file_dialog_open: bool,
    /// F-4 最近一次自动保存时刻（写信页常驻小字「草稿已自动保存 HH:MM」）。
    pub(crate) compose_autosaved_at: Option<SharedString>,
    /// 已知联系人本地缓存（供写信收件人自动补全）。
    pub(crate) known_contacts: Vec<KnownContact>,
    /// WP-07 侧边栏 Tags 分区展示的自定义标签列表（从 SQLite `tags` 表加载）。
    pub(crate) available_tags: Vec<kitemail_mail_core::cache::TagItem>,
    /// WP-07 侧边栏文件夹右键「新建子文件夹 / 重命名 / 删除」内联确认条。
    pub(crate) folder_action: Option<FolderActionPrompt>,
    pub(crate) folder_action_input: Entity<InputState>,
    pub(crate) folder_action_error: Option<SharedString>,
    pub(crate) folder_action_busy: bool,
    pub(super) quitting: bool,
    pub(super) quit_preparing: bool,
    /// 写信发送前内联二次确认横幅（遗漏附件关键词 / 空主题，含可选定时发送时间）。
    pub(crate) compose_attachment_reminder: Option<ComposeAttachmentReminder>,
    /// 审计第 18 项：超阈值附件等待用户确认「上传云盘并替换为分享链接」的路径列表。
    pub(crate) compose_cloud_prompt: Option<Vec<String>>,
    /// 审计第 18 项：正在上传到云盘的附件数（用于写信页「正在上传」状态条）。
    pub(crate) compose_cloud_busy: usize,
    /// 阅读端翻译状态（按卡片 msg_id 绑定，支持原位显示译文与回切原文）。
    pub(crate) reader_translations: HashMap<u32, crate::ui::translate::ReaderTranslationState>,
    /// 写信端翻译预览状态（先预览译文再应用，可撤销恢复原文）。
    pub(crate) compose_translation: Option<crate::ui::translate::ComposeTranslationState>,
    /// 写信字段内联校验错误与模板保存内联错误。
    pub(crate) compose_field_errors: ComposeFieldErrors,
    pub(crate) compose_template_error: Option<SharedString>,

    // 账号配置验证 / 保存 / OAuth 授权进行中状态
    pub(crate) account_verifying: bool,
    pub(crate) account_saving: bool,
    pub(crate) oauth_in_progress: bool,
    /// 从欢迎向导打开的临时账号添加窗口：保存成功后自动关闭并留在欢迎向导。
    pub(crate) welcome_settings_popup: bool,
    /// 侧栏账号级同步进度 / 失败徽标与发件箱焦点展开状态。
    pub(crate) syncing_accounts: HashSet<u32>,
    pub(crate) account_sync_errors: HashMap<u32, SharedString>,
    pub(crate) expanded_account_errors: HashSet<u32>,
    pub(crate) outbox_expanded: bool,
    pub(crate) focused_outbox_item: Option<(u32, u32)>,
    pub(crate) expanded_outbox_errors: HashSet<(u32, u32)>,
    /// 更新检查 / 下载 / 安装状态。
    pub(crate) update: UpdateState,

    // 迭代 1 新增：纯视觉状态（不影响后端行为）
    /// 当前主题（`theme::THEME_LIST` 中的 id）。
    pub(crate) theme_id: &'static str,
    /// 亮 / 暗模式（菜单「切换亮/暗主题」即时生效）。
    pub(crate) dark_mode: bool,
    /// 系统当前的深浅色外观（由 `window.appearance()` 检测，供 `dark_mode: None` 跟随系统使用）。
    pub(crate) system_dark_mode: bool,
    /// 左栏是否隐藏（中栏顶部开关）。
    pub(crate) sidebar_hidden: bool,
    /// P3：断点驱动的自动窄轨（窗口 ≤ 1094px 时为 true）。不落盘、不覆盖
    /// `sidebar_hidden` 手动偏好（对齐 Linux AutoRail：窄轨自动接管，扩回
    /// 宽窗口时手动偏好原样恢复）。
    pub(crate) auto_rail_active: bool,
    /// P3：窄窗口浮层侧栏是否展开（完整侧栏以浮层盖在中栏之上；导航选择后
    /// 自动关闭，对齐 Linux sidebar_peek）。
    pub(crate) sidebar_peek_open: bool,
    /// P3：列表焦点近似态（Linux focus-within）：最近一次列表交互（点击行 /
    /// 键盘选择）后为 true，点击阅读器后为 false；渲染时再结合文本输入焦点
    /// 判定，驱动选中行药丸在 0.5 / 0.3 两档间切换。
    pub(crate) list_focused: bool,
    /// P3：键盘游标所在邮件（j/k、方向键移动，点击行后清除；对齐 Linux
    /// .kbd-cursor：列表持焦点时非选中行画 accent 轮廓，选中行轮廓改 accent_fg）。
    pub(crate) kbd_cursor_message_id: Option<u32>,
    /// 中栏搜索栏是否展开（对齐原版：顶栏常驻 🔍 图标，点按或 Ctrl+F 展开）。
    pub(crate) search_open: bool,
    /// 列表排序方式（6 种，默认最新优先）。
    pub(crate) list_sort: MessageSort,
    /// 多条件快捷筛选（仅未读 / 仅星标 / 含附件 / 今天）。
    pub(crate) quick_filters: QuickFilterSet,
    /// 排序与筛选弹层日历正在编辑的端（会话级，弹层关闭可保留）。
    pub(crate) filter_date_editing: Option<DateEnd>,
    /// 排序与筛选弹层日历当前显示的年 / 月（会话级）。
    pub(crate) filter_cal_year: i32,
    pub(crate) filter_cal_month: u8,
    /// 本地搜索范围（当前视图 / 全部文件夹）。
    pub(crate) search_scope: SearchScope,
    /// 智能文件夹绑定的账号作用域（`None` = 全部账号；`Some(id)` = 仅该账号）。
    /// 仅在点击智能文件夹进入其搜索视图时有值；普通搜索/其他路由必须为 `None`。
    pub(crate) search_account_id: Option<u32>,
    /// 当前处于激活状态的智能文件夹 ID；侧栏选中态按文件夹 ID 比较，
    /// 搜索词被编辑后即清除，避免普通搜索沿用智能文件夹作用域。
    pub(crate) active_smart_folder_id: Option<u32>,
    /// 当前在侧栏「标签」分区选中的标签名（单选切换，不写入列表搜索框）。
    pub(crate) active_tag_filter: Option<String>,
    /// 服务端在线搜索状态与远端命中缓存。
    pub(crate) server_search_loading: bool,
    pub(crate) server_search_query: String,
    pub(crate) server_search_results: Vec<MessageSummary>,
    /// 账号分组折叠状态（缺省展开）。
    pub(crate) collapsed_accounts: HashSet<u32>,
    /// 是否在左栏显示账号列表（对齐原版 show-accounts 偏好，Ctrl+Shift+A / 主菜单切换）。
    pub(crate) show_accounts: bool,
    #[cfg(windows)]
    pub(crate) compose_preview_webview: Option<(
        AnyWindowHandle,
        std::rc::Rc<crate::webview_host::WebViewHost>,
    )>,
    pub(crate) reader_popup_open: bool,
    /// 主菜单弹层（左上三横线）受控开合；动作点击后收起并撤销正文让位。
    pub(crate) main_menu_open: bool,
    /// 列表「排序与筛选」弹层受控开合（会话级，点击任一项保持打开）。
    pub(crate) list_filter_open: bool,
    /// WP-09：打印预览浮层状态。
    pub(crate) print_preview: Option<PrintPreviewState>,
    /// B-2：正在抓取原始 MIME 以导出 .eml 的邮件 ID（「导出中…」状态，防重复点击）。
    pub(crate) pending_eml_export: Option<u32>,

    // ---- 阶段 3：全局路由 / 模态 / 偏好（方案文档五.1、五.2）----
    /// 持久化偏好副本（preferences.toml；last_view / last_folder 随切换落盘）。
    pub(crate) prefs: AppPreferences,
    pub(crate) prefs_saver: PrefsSaver,
    pub(super) prefs_save_generation: u64,
    /// 联系人请求单调 ID、最新有效世代号、150ms 输入防抖世代号与在途请求快照。
    pub(super) next_contacts_request_id: u64,
    pub(super) contacts_request_generation: u64,
    pub(super) contacts_search_debounce_gen: u64,
    pub(super) inflight_contacts_requests: HashMap<u64, String>,
    /// 主内容区当前视图（Mail 三栏 / Gallery / Contacts）。
    pub(crate) main_view: MainContentView,
    /// 主窗口 / 全局浮层。
    pub(crate) active_modal: ActiveModal,
    /// 独立非模态设置窗口单实例引用。
    pub(super) settings_window: Option<(AnyWindowHandle, Entity<SettingsWindow>)>,
    /// 独立设置窗口异步打开防重入标记。
    pub(super) settings_window_opening: bool,
    /// 邮件存储目录正在切换或迁移中（主窗口展示加载遮罩并禁止旧库只读访问）。
    pub(crate) mail_dir_switching: bool,
    pub(super) mail_dir_switching_label: SharedString,
    /// 进入专注模式并临时强制简化阅读视图前保存的原视图开关，退出专注时恢复。
    pub(super) focus_saved_prefer_plain: Option<bool>,
    /// 审计第 9 项：专注模式「折叠账号为头像」期间被用户手动展开的账号。专注
    /// 内的折叠只是暂时的样子（不是新选择），因此单独记，不碰 `collapsed_accounts`。
    pub(super) focus_expanded_accounts: HashSet<u32>,
    /// 上一次应用到主窗口 `window.set_rem_size` 的界面缩放百分比。
    pub(super) last_rem_scale: u32,
    /// 命令面板浮层实体（关闭时卸载）。
    pub(super) palette: Option<Entity<CommandPaletteState>>,
    pub(super) palette_sub: Option<Subscription>,
    /// 附件总览视图实体（首次进入时懒创建，常驻）。
    pub(super) gallery: Option<Entity<GalleryState>>,
    pub(super) gallery_sub: Option<Subscription>,
    /// 联系人视图实体（同上）。
    pub(super) contacts: Option<Entity<ContactsState>>,
    pub(super) contacts_sub: Option<Subscription>,
    /// 附件总览最近一次查询结果副本（供保存 / 定位原邮件）。
    pub(super) gallery_items: Vec<CachedAttachment>,
    /// 附件总览当前搜索词（QueryChanged 时更新，重进视图重新请求）。
    pub(super) gallery_query: String,
    /// 联系人当前搜索词（同上）。
    pub(super) contacts_query: String,
    /// F-6 图片预览等待字节回传的附件 ID（`AttachmentBytesFetched` 时匹配）。
    pub(super) gallery_preview_pending: Option<u32>,
    /// Windows 系统托盘句柄（退出时显式销毁图标避免残留）。
    pub(crate) tray: Option<Arc<TrayHandle>>,
    /// 主窗口句柄（供托盘菜单触发写信 / 退出前保存窗口几何）。
    pub(super) window_handle: AnyWindowHandle,

    // ---- L-2：三栏可拖拽调宽（宽度实时更新，停 600ms 后防抖落盘）----
    /// 左栏宽度（180~280；窄轨模式固定 80px 不参与）。
    pub(crate) sidebar_width: f32,
    /// 侧边栏上半区（统一导航区）手动拖拽后的高度；`None` 表示自动随内容撑开。
    pub(crate) sidebar_unified_height: Option<f32>,
    /// 中栏 ≥600px 自动单行表格模式的迟滞状态（原版 LIST_WIDE_ON / LIST_WIDE_OFF）。
    pub(crate) list_wide: bool,

    // ---- L-6：阅读器位置与专注模式 ----
    /// 阅读器位置（右 / 下 / 关，持久化到 prefs.reader_position）。
    pub(crate) reader_position: ReaderPosition,
    /// 专注模式（会话级，不持久化）：隐藏左栏与列表，只保留阅读器。
    pub(crate) focus_mode: bool,
    pub(crate) expanded_threads: HashSet<u32>,
    pub(crate) thread_children_cache: HashMap<u32, Vec<MessageSummary>>,
    pub(crate) collapsed_day_groups: HashSet<String>,
    pub(crate) app_locked: bool,
    pub(crate) lock_passcode_input: Entity<InputState>,
    pub(crate) lock_error: Option<SharedString>,
    pub(crate) lock_verifying: bool,
    pub(crate) lock_cooldown_until: Option<Instant>,
    pub(crate) lock_input_needs_focus: bool,
    pub(crate) pgp_passphrase_prompt: Option<PgpPassphrasePrompt>,
    pub(crate) pgp_passphrase_input: Entity<InputState>,
    pub(crate) pgp_prompted_failures: HashSet<PgpPassphrasePurpose>,
    pub(crate) toast_hub: ToastHub,
    pub(crate) app_lock: AppLockSession,
    pub(crate) webview: WebViewCoordinator,
    pub(crate) compose_session: ComposeSession,
    pub(crate) reader_session: ReaderSession,
    pub(crate) list_session: ListSession,
}
