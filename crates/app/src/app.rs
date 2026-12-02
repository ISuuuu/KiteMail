//! HylkiApp 全局状态机（从单文件原型 `main.rs` 迁入）。
//!
//! 职责：视图路由（[`RightPaneMode`]）、账号 / 文件夹 / 邮件状态、
//! WorkerEvent 轮询分发、写信与账号配置的动作逻辑，以及主窗口三栏
//! 组装（左栏 / 中栏由 `ui::` 模块渲染）。
//!
//! 本轮（迭代 1）只做「纯重构 + 视觉升级」，所有既有行为不变：
//! --demo、多账号同步、OAuth、搜索、分页、草稿、Outbox 重试、附件保存、
//! 标记已读 / 星标、账号增删配置全部保留。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::resizable::{resize_handle, HandleEdge};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::text::{RangeHighlight, TextViewState};
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    actions, black, div, img, point, px, size, AnyWindowHandle, AppContext, Axis, Bounds,
    ClipboardItem, Context, DragMoveEvent, Entity, FocusHandle, Focusable, Hsla, Image,
    InteractiveElement, IntoElement, MouseButton, ObjectFit, ParentElement, Render, ScrollHandle,
    SharedString, Styled, StyledImage, Subscription, TitlebarOptions, Window, WindowAppearance,
    WindowBounds, WindowOptions,
};
use kitemail_mail_core::app_lock::{
    self, AutoLockTickInput, AutoLockTracker, BackgroundLockPolicy,
};
use kitemail_mail_core::cache::{
    sanitize_filename, CachedAttachment, KnownContact, MailDirSwitchMode,
};
use kitemail_mail_core::cloud_nextcloud::{self, CloudPromptDecision};
use kitemail_mail_core::config::{
    self, AccountConfig, AppPreferences, NotificationButton, NotificationButtons,
    SettingsBackupBundle,
};
use kitemail_mail_core::demo::{
    DemoStore, DEMO_ARCHIVE_ID, DEMO_DRAFTS_ID, DEMO_INBOX_ID, DEMO_SENT_ID,
};
use kitemail_mail_core::markup::ComposeFormat;
use kitemail_mail_core::receipt::ReceiptAnswer;
use kitemail_mail_core::secrets;
use kitemail_mail_core::signature;
use kitemail_mail_core::worker::MailWorkerHandle;
use kitemail_mail_core::{
    background_task_allowed, contacts_io, detect_attachment_reminder, format_reply_header,
    ComposeDraft, FolderSummary, LocalDraft, MailPage, MailRequest, MailTemplate, MessageDetail,
    MessageFilter, MessageSort, MessageSummary, OutboxItem, QuickFilterSet, SearchScope,
    SendTiming, TaskSource, UndoOutboxOutcome, UnifiedView, UserContact, WorkerEvent,
};

use crate::compose_schedule::{self, LaterPreset};
use crate::network_cost;
use crate::sound;
use crate::sysnotify::{self, MailNotificationRef, ToastActivation};
use crate::theme;
use crate::tray::{self, TrayCommand, TrayHandle};
use crate::ui::attachment_drawer::{
    self, AttachmentDrawerDrag, DRAWER_DEFAULT_HEIGHT, DRAWER_MAX_HEIGHT, DRAWER_MIN_HEIGHT,
};
use crate::ui::command_palette::{CommandPaletteEvent, CommandPaletteState, PaletteCommand};
use crate::ui::compose_window::ComposeWindow;
use crate::ui::contacts::{ContactExportKind, ContactsEvent, ContactsState};
use crate::ui::gallery::{GalleryEvent, GalleryState};
use crate::ui::message_window::{self, MessageWindow};
use crate::ui::preferences::{PrefTab, SettingsWindow};
use crate::ui::print_preview::{self, PrintPreviewState};
use crate::ui::toast::{
    self, SendToastStage, SendToastViewModel, ToastAction, ToastActionKind, ToastKind,
    WindowToastQueue, MOVE_UNDO_TOAST_DURATION, TRANSIENT_TOAST_DURATION,
};
use crate::ui::{compose, lock_screen, message_list, reader, sidebar, welcome, window_controls};
use crate::win_idle;

pub(crate) const UNIFIED_INBOX_FOLDER_ID: u32 = 0;

// ---- L-2：三栏宽度常量（对齐原版 app.rs L270-L341 与 list_header.rs）----

/// 左栏最小宽度（原版 OverlaySplitView `min_sidebar_width`）。
pub(crate) const SIDEBAR_MIN_WIDTH: f32 = 180.0;
/// 左栏最大宽度（原版 `max_sidebar_width`）。
pub(crate) const SIDEBAR_MAX_WIDTH: f32 = 280.0;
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
const LAYOUT_SAVE_DEBOUNCE: Duration = Duration::from_millis(600);
/// P3：半屏自动窄轨断点（对齐 Linux `adw::Breakpoint` MaxWidth 1094px，
/// src/app/window.rs）：窗口宽度 ≤ 该值（gpui 逻辑像素，与 DPI 缩放无关）时
/// 自动进入 80px 图标窄轨；扩回 > 该值时交还用户的手动折叠偏好。
pub(crate) const AUTO_RAIL_BREAKPOINT: f32 = 1094.0;

/// L-2：单行表格模式迟滞判定（对齐原版 list_header.rs：进入 ≥600、退出 <560，
/// 两侧留余量防拖拽在阈值附近来回抖动）。
fn list_wide_next(current_wide: bool, width: f32) -> bool {
    crate::ui::effective_state::automatic_single_line(current_wide, width)
}

/// P3：半屏自动窄轨判定（对齐 Linux libadwaita MaxWidth 断点语义：宽度 ≤ 断点
/// 即进入窄轨，无迟滞；纯函数便于单测）。
fn auto_rail_next(width: f32) -> bool {
    width <= AUTO_RAIL_BREAKPOINT
}

/// P3：窄窗口浮层侧栏宽度（对齐 Linux peek 面板：沿用手动宽度偏好并夹取，
/// 上限再夹到窄轨右侧剩余空间，防止极窄窗口下面板溢出屏幕）。
fn peek_sidebar_width(pref_width: f32, viewport_w: f32) -> f32 {
    pref_width
        .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
        .min((viewport_w - sidebar::RAIL_WIDTH).max(0.0))
}

fn is_selected_message_ready_for_popout(
    selected_id: Option<u32>,
    target_id: u32,
    pending_body_id: Option<u32>,
    is_placeholder: bool,
) -> bool {
    !is_placeholder && pending_body_id != Some(target_id) && selected_id == Some(target_id)
}

fn should_update_main_reader_on_body_loaded(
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

fn popout_cascade_offset(open_count: usize) -> f32 {
    (open_count % 8) as f32 * 28.0
}

fn compose_session_active(right_mode: RightPaneMode, compose_detached: bool) -> bool {
    right_mode == RightPaneMode::Compose || compose_detached
}

fn should_use_compose_split(split: bool, reply_inline: bool, has_selected_message: bool) -> bool {
    split && reply_inline && has_selected_message
}

/// 新邮件通知的预览信息（审计第 16 项）：文案（发件人 / 主题）之外，
/// 携带最新一封未读邮件的本地引用（账号 + 文件夹 + 邮件 ID + UID），
/// 单封通知的动作按钮据此把激活路由回对应邮件。
struct NotifyPreview {
    sender: String,
    subject: String,
    reference: MailNotificationRef,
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
fn receipt_card_state(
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PopupOcclusionSource {
    MainMenu,
    ListFilter,
    RowMenu,
    Modal,
    ReaderCardMenu,
    ReaderOverflow,
    ReaderToolbarMenu,
    ComposeFromMenu,
    ComposeFormatMenu,
    ComposeTemplateMenu,
    ComposeScheduleMenu,
    SidebarTemplateMenu,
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
    pub(crate) generation: u64,
    pub(crate) signature: ListQuerySignature,
    pub(crate) offset: usize,
}

/// 独立读信窗口状态同步快照（主窗口变更星标 / 已读 / 移动 / 删除时同步）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PopoutSyncPatch {
    pub(crate) flagged: Option<bool>,
    pub(crate) unread: Option<bool>,
    pub(crate) folder_path: Option<String>,
    pub(crate) deleted: bool,
}

enum PrefsSaveCmd {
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
struct PrefsSaver {
    tx: std::sync::mpsc::Sender<PrefsSaveCmd>,
}

impl PrefsSaver {
    fn spawn(err_tx: futures::channel::mpsc::Sender<(u64, String)>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<PrefsSaveCmd>();
        let _ = std::thread::Builder::new()
            .name("kitemail-prefs-saver".to_string())
            .spawn(move || {
                fn push_cmd(
                    cmd: PrefsSaveCmd,
                    latest_async: &mut Option<(u64, std::path::PathBuf, Box<AppPreferences>)>,
                    sync_jobs: &mut Vec<(
                        std::path::PathBuf,
                        Box<AppPreferences>,
                        std::sync::mpsc::SyncSender<Result<(), String>>,
                    )>,
                    flushes: &mut Vec<std::sync::mpsc::SyncSender<()>>,
                ) {
                    match cmd {
                        PrefsSaveCmd::Save {
                            generation,
                            data_dir,
                            prefs,
                        } => {
                            *latest_async = Some((generation, data_dir, prefs));
                        }
                        PrefsSaveCmd::SaveSync {
                            data_dir,
                            prefs,
                            reply,
                        } => {
                            *latest_async = None;
                            sync_jobs.push((data_dir, prefs, reply));
                        }
                        PrefsSaveCmd::Flush { reply } => {
                            flushes.push(reply);
                        }
                    }
                }

                while let Ok(first) = rx.recv() {
                    let mut latest_async = None;
                    let mut sync_jobs = Vec::new();
                    let mut flushes = Vec::new();
                    push_cmd(first, &mut latest_async, &mut sync_jobs, &mut flushes);
                    while let Ok(next) = rx.try_recv() {
                        push_cmd(next, &mut latest_async, &mut sync_jobs, &mut flushes);
                    }
                    if let Some((gen, dir, prefs)) = latest_async {
                        if let Err(err) = config::save_preferences_in(&dir, &prefs) {
                            let _ = err_tx.clone().try_send((gen, err));
                        }
                    }
                    for (dir, prefs, reply) in sync_jobs {
                        let res = config::save_preferences_in(&dir, &prefs);
                        let _ = reply.send(res);
                    }
                    for reply in flushes {
                        let _ = reply.send(());
                    }
                }
            });
        Self { tx }
    }

    fn enqueue(&self, generation: u64, data_dir: std::path::PathBuf, prefs: AppPreferences) {
        let _ = self.tx.send(PrefsSaveCmd::Save {
            generation,
            data_dir,
            prefs: Box::new(prefs),
        });
    }

    fn save_sync(&self, data_dir: std::path::PathBuf, prefs: AppPreferences) -> Result<(), String> {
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

    fn flush(&self) {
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
fn resolve_receipt_card(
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
fn notification_reference_valid(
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
fn clamp_calendar_month(year: i32, month: u8, delta: i32) -> (i32, u8) {
    let total = i64::from(year) * 12 + i64::from(month) - 1 + i64::from(delta);
    let clamped = total.clamp(1970 * 12, 2100 * 12 + 11);
    (
        clamped.div_euclid(12) as i32,
        (clamped.rem_euclid(12) + 1) as u8,
    )
}

/// 缓存已清洗/拆分后的阅读器正文，避免拖拽/重绘时每帧重复跑 html5ever 解析。
#[derive(Clone)]
pub(crate) struct CachedReaderBody {
    pub(crate) body_view_is_native: bool,
    pub(crate) show_raw_source: bool,
    pub(crate) prefer_plain: bool,
    pub(crate) block_remote_images: bool,
    pub(crate) clean_links: bool,
    pub(crate) raw_html: Option<String>,
    pub(crate) body_text: String,
    pub(crate) main_html: String,
    pub(crate) quoted_part: Option<(String, usize)>,
    pub(crate) blocked_images: usize,
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposeMarkup {
    Bold,
    Italic,
    Strike,
    InlineCode,
    BulletList,
    NumberedList,
    Quote,
    CodeBlock,
    Link,
}

impl ComposeMarkup {
    /// 工具条从左到右的排列顺序。
    pub(crate) const ALL: [ComposeMarkup; 9] = [
        ComposeMarkup::Bold,
        ComposeMarkup::Italic,
        ComposeMarkup::Strike,
        ComposeMarkup::InlineCode,
        ComposeMarkup::BulletList,
        ComposeMarkup::NumberedList,
        ComposeMarkup::Quote,
        ComposeMarkup::CodeBlock,
        ComposeMarkup::Link,
    ];

    /// 按钮气泡提示。
    pub(crate) fn hint(self) -> &'static str {
        match self {
            Self::Bold => "加粗 (**文字**)",
            Self::Italic => "斜体 (*文字*)",
            Self::Strike => "删除线 (~~文字~~)",
            Self::InlineCode => "行内代码 (`代码`)",
            Self::BulletList => "无序列表 (- 条目)",
            Self::NumberedList => "有序列表 (1. 条目)",
            Self::Quote => "引用 (> 引用)",
            Self::CodeBlock => "代码块 (```)",
            Self::Link => "插入链接 ([文字](https://))",
        }
    }

    /// 生成要写进正文的片段：有选区时包裹选区，否则用占位文案。
    pub(crate) fn wrap(self, selected: &str) -> String {
        let text = if selected.is_empty() {
            match self {
                Self::Bold => "粗体",
                Self::Italic => "斜体",
                Self::Strike => "删除线",
                Self::InlineCode => "代码",
                Self::BulletList => "列表项",
                Self::NumberedList => "列表项",
                Self::Quote => "引用内容",
                Self::CodeBlock => "",
                Self::Link => "链接文字",
            }
        } else {
            selected
        };
        match self {
            Self::Bold => format!("**{text}**"),
            Self::Italic => format!("*{text}*"),
            Self::Strike => format!("~~{text}~~"),
            Self::InlineCode => format!("`{text}`"),
            Self::BulletList => prefix_lines(text, "- "),
            Self::NumberedList => number_lines(text),
            Self::Quote => prefix_lines(text, "> "),
            Self::CodeBlock => format!("```\n{text}\n```"),
            Self::Link => format!("[{text}](https://)"),
        }
    }
}

/// 给每一行加同样的前缀（空行不加），用于列表与引用。
fn prefix_lines(text: &str, prefix: &str) -> String {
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
fn number_lines(text: &str) -> String {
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
    pub(crate) reply_to: Option<SharedString>,
}

impl ComposeFieldErrors {
    pub(crate) fn clear(&mut self) {
        self.from_addr = None;
        self.to = None;
        self.reply_to = None;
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
enum SettingsOpenTarget {
    Tab(PrefTab),
    EditAccount(Option<AccountConfig>),
    PresetAccount(usize),
}

/// 检查更新流程状态（关于浮层里展示；启动检查只写状态栏）。
#[derive(Default)]
pub(crate) struct UpdateState {
    pub(crate) checking: bool,
    pub(crate) downloading: bool,
    pending_install: Option<(kitemail_mail_core::update::UpdateInfo, Vec<u8>)>,
    pub(crate) info: Option<kitemail_mail_core::update::UpdateInfo>,
    pub(crate) error: Option<SharedString>,
    /// 最近一次检查的结论（已是最新 / 正在检查）。
    pub(crate) status: Option<SharedString>,
}

impl UpdateState {
    fn cancel_install(&mut self) {
        if self.pending_install.take().is_some() {
            self.downloading = false;
            self.status = None;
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
struct PendingUndo {
    account_id: u32,
    message_id: u32,
    original_folder_path: String,
    action_label: SharedString,
    at: Instant,
}

impl PendingUndo {
    /// 用成功回执携带的服务端定位信息补全撤销记录。
    fn into_record(self, dest_folder_path: String, rfc_message_id: String) -> UndoRecord {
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
const UNDO_TTL_SECS: u64 = 15;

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

/// 审计第 19 项：翻译任务落到哪一端（决定回包写入哪份状态）。
#[derive(Clone, Copy, Debug)]
enum TranslateTarget {
    Reader(u32),
    Composer,
}

#[derive(PartialEq)]
pub(crate) struct ComposeWindowSnapshot {
    ui_text_scale_percent: u32,
    dark_mode: bool,
    reader_zoom_percent: u32,
    block_remote_images: bool,
    accounts: Vec<AccountConfig>,
    compose_account_id: u32,
    compose_draft_id: Option<u32>,
    compose_show_cc_bcc: bool,
    compose_from_addr: String,
    compose_from_custom: bool,
    compose_format: ComposeFormat,
    compose_preview: bool,
    compose_quoted_html_present: bool,
    compose_detached: bool,
    compose_schedule_open: bool,
    compose_schedule_error: Option<SharedString>,
    compose_template_save_open: bool,
    compose_attachments: Vec<String>,
    compose_confirm_discard: bool,
    compose_autocomplete_field: Option<ComposeAddressField>,
    compose_to_pills: Vec<RecipientPill>,
    compose_cc_pills: Vec<RecipientPill>,
    compose_bcc_pills: Vec<RecipientPill>,
    compose_autosave_pending: bool,
    compose_autosaved_at: Option<SharedString>,
    known_contacts_len: usize,
    compose_attachment_reminder: Option<String>,
    compose_cloud_prompt: Option<Vec<String>>,
    compose_cloud_busy: usize,
    compose_translation: Option<crate::ui::translate::ComposeTranslationState>,
    compose_field_errors: ComposeFieldErrors,
    compose_template_error: Option<SharedString>,
    templates_len: usize,
    pending_forward_msg_id: Option<u32>,
    compose_session_generation: u64,
    compose_autosave_generation: u64,
    reader_popup_open: bool,
    compose_toasts: Vec<(String, ToastKind, SharedString, Option<SharedString>)>,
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
    /// 当前列表已展开的总条数上限（初始为偏好 `page_size`，滚到底部每次递增一批）。
    pub(crate) loaded_limit: usize,
    /// 中栏邮件列表滚动句柄（用于检测滚动到底部自动预加载下一批）。
    pub(crate) list_scroll_handle: ScrollHandle,
    /// 正在从本地缓存增量追加下一批邮件（防止重复触发）。
    pub(crate) loading_more_local: bool,
    /// 正在从远端服务器（IMAP / Graph）预加载更早历史邮件（防止重复触发）。
    pub(crate) loading_more_remote: bool,
    /// 任务四：后台历史索引驱动状态（最多一个在途批次，事件驱动排队）。
    pub(crate) backfill: BackfillDriveState,
    /// 审计第 8 项：系统网络计费状态（未知状态按非计费处理，走当前正常策略）。
    pub(crate) network_cost: network_cost::NetworkCostClass,
    /// 后台计费网络状态查询是否正在进行（避免并发重复探测）。
    metered_query_inflight: bool,
    pub(crate) current_page: MailPage,
    pub(crate) selected_message: Option<Arc<MessageDetail>>,
    /// 每当 `selected_message` 切换或正文/附件/线程顺序原地变更时递增，用于 WebView key O(1) 判等。
    pub(crate) selected_detail_rev: u64,
    /// `selected_message` 是否仅是 `show_message_loading` 写入的空占位详情。
    pub(crate) selected_message_is_placeholder: bool,
    /// 正在等待远端正文的邮件 ID：用于立即占位显示并丢弃过期正文回包。
    pub(crate) pending_body_message_id: Option<u32>,
    /// 选中未读的折叠会话代表行且本地暂无线程元数据时，待正文加载后补标同文件夹会话成员已读。
    pub(crate) pending_mark_thread_seen: Option<u32>,
    /// Ctrl+点击多选的邮件 ID 集合。
    pub(crate) selected_message_ids: HashSet<u32>,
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
    pub(crate) compose_draft_id: Option<u32>,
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
    /// WP-10-4 写信是否以「阅读器在上、写信器在下」的内联分屏呈现
    /// （对齐原版 `compose_inline` / `.reader-split`）。仅回复 / 转发且
    /// 阅读器里有可对照的邮件时成立。
    pub(crate) compose_split: bool,
    /// 内联分屏中写信面板的高度（贴底，px）；拖拽中间手柄时更新。
    pub(crate) compose_split_height: f32,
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
    pub(crate) compose_in_reply_to: String,
    pub(crate) compose_attachments: Vec<String>,
    /// 写信退出前未保存确认条显示状态。
    pub(crate) compose_confirm_discard: bool,
    /// 当前正在等待导出原附件的转发邮件 ID。
    pub(crate) pending_forward_msg_id: Option<u32>,
    /// 当前触发联系人自动补全的地址框。
    pub(crate) compose_autocomplete_field: Option<ComposeAddressField>,
    /// WP-10-1 收件人胶囊：To / Cc / Bcc 各自已确认的地址列表。
    pub(crate) compose_to_pills: Vec<RecipientPill>,
    pub(crate) compose_cc_pills: Vec<RecipientPill>,
    pub(crate) compose_bcc_pills: Vec<RecipientPill>,
    /// WP-10-1 最近一次点击编辑的胶囊下标（再次提交时尽量放回原位置）。
    compose_pill_resume: Option<(ComposeAddressField, usize)>,
    /// F-4 草稿自动保存：防抖代际（每次输入变更 +1，旧定时器醒来后失效）。
    compose_autosave_generation: u64,
    compose_session_generation: u64,
    file_dialog_open: bool,
    print_preview_generation: u64,
    /// F-4 自上次落库以来写信内容有变更（变更事件仅由真实编辑触发）。
    compose_autosave_dirty: bool,
    /// F-4 自动保存请求已发出（`DraftSaved` 回执到达后显示提示并绑定草稿 ID）。
    compose_autosave_pending: bool,
    /// F-4 当前草稿是否由自动保存静默创建（「放弃」时连同该草稿删除）。
    compose_autosaved_new: bool,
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
    /// 多令牌发送缓冲队列（延迟撤销发送 / 入队中 / 失败内存兜底）。
    pub(crate) pending_sends: Vec<PendingSend>,
    send_ticker_running: bool,
    quitting: bool,
    quit_preparing: bool,
    next_send_token: u64,
    /// 写信发送前检测到正文/主题提及附件关键词但未附带文件时触发的内联确认横幅（命中关键词）。
    pub(crate) compose_attachment_reminder: Option<String>,
    /// 审计第 18 项：超阈值附件等待用户确认「上传云盘并替换为分享链接」的路径列表。
    pub(crate) compose_cloud_prompt: Option<Vec<String>>,
    /// 审计第 18 项：正在上传到云盘的附件数（用于写信页「正在上传」状态条）。
    pub(crate) compose_cloud_busy: usize,
    /// 审计第 19 项：阅读端翻译状态（按邮件 ID 绑定的一张可折叠译文卡片）。
    pub(crate) reader_translation: Option<crate::ui::translate::ReaderTranslationState>,
    /// 审计第 19 项：阅读端翻译请求代际（发起新请求即推进，过期回包丢弃）。
    reader_translation_generation: u64,
    /// 审计第 19 项：写信端翻译预览状态（先预览译文再应用，可撤销恢复原文）。
    pub(crate) compose_translation: Option<crate::ui::translate::ComposeTranslationState>,
    /// 审计第 19 项：写信端翻译请求代际（写信会话切换后过期回包丢弃）。
    compose_translation_generation: u64,
    /// 写信字段内联校验错误与模板保存内联错误。
    pub(crate) compose_field_errors: ComposeFieldErrors,
    pub(crate) compose_template_error: Option<SharedString>,

    // Account management banner state
    pub(crate) cfg_feedback: Option<(bool, SharedString)>,

    /// 持续性连接 / 同步 / 迁移状态文本（不再承担瞬时结果和错误提示）。
    pub(crate) status_line: SharedString,
    /// 主窗口、独立写信窗口与独立设置窗口各自维护的 Toast 队列。
    pub(crate) toasts: WindowToastQueue,
    pub(crate) compose_toasts: WindowToastQueue,
    pub(crate) settings_toasts: WindowToastQueue,
    toast_expiry_scheduled: bool,
    /// 侧栏账号级同步进度 / 失败徽标与发件箱焦点展开状态。
    pub(crate) syncing_accounts: HashSet<u32>,
    pub(crate) account_sync_errors: HashMap<u32, SharedString>,
    pub(crate) expanded_account_errors: HashSet<u32>,
    pub(crate) outbox_expanded: bool,
    pub(crate) focused_outbox_item: Option<(u32, u32)>,
    pub(crate) expanded_outbox_errors: HashSet<(u32, u32)>,
    /// 附件抽屉逐项下载进度、批量保存状态与内联错误。
    pub(crate) downloading_attachment_ids: HashSet<u32>,
    pub(crate) saving_all_attachments: bool,
    pub(crate) attachment_item_errors: HashMap<u32, SharedString>,
    pub(crate) attachment_drawer_error: Option<SharedString>,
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
    /// 服务端在线搜索状态与远端命中缓存。
    pub(crate) server_search_loading: bool,
    pub(crate) server_search_query: String,
    pub(crate) server_search_results: Vec<MessageSummary>,
    /// 账号分组折叠状态（缺省展开）。
    pub(crate) collapsed_accounts: HashSet<u32>,
    /// 是否在左栏显示账号列表（对齐原版 show-accounts 偏好，Ctrl+Shift+A / 主菜单切换）。
    pub(crate) show_accounts: bool,
    /// 待二次确认的「清空文件夹」目标 `(account_id, folder_id, folder_path, 显示名)`。
    pub(crate) pending_empty_folder: Option<(u32, u32, String, String)>,
    /// 待二次确认的「移除账号」目标 `(account_id, 显示名)`。
    pub(crate) pending_remove_account: Option<(u32, String)>,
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
    attachment_thumb_order: VecDeque<u32>,
    pub(crate) attachment_thumb_requested: HashSet<u32>,
    /// WP-09：正在从服务器剥离中的附件 ID 集合及待二次确认的附件 ID。
    pub(crate) stripping_attachment_ids: HashSet<u32>,
    pub(crate) pending_strip_attachment_id: Option<u32>,
    /// WP-09：附件抽屉图片点击大图预览 `(attachment_id, filename, image)`。
    pub(crate) drawer_image_preview: Option<(u32, String, Option<Arc<Image>>)>,
    /// WP-09：阅读器页内查找栏状态与每个卡片的 `TextViewState` 缓存。
    pub(crate) reader_find_open: bool,
    pub(crate) reader_find_input: Entity<InputState>,
    pub(crate) reader_find_query: String,
    pub(crate) reader_find_active_match: usize,
    pub(crate) reader_find_total_matches: usize,
    pub(crate) reader_text_states: HashMap<u32, (String, Entity<TextViewState>)>,
    pub(crate) reader_body_cache: HashMap<u32, CachedReaderBody>,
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
    pub(crate) compose_preview_webview: Option<(
        AnyWindowHandle,
        std::rc::Rc<crate::webview_host::WebViewHost>,
    )>,
    #[cfg(windows)]
    pub(crate) compose_preview_webview_key:
        Option<(String, crate::webview_host::DocumentAppearance, bool)>,
    pub(crate) reader_popup_open: bool,
    /// 列表行右键菜单的关闭与释放订阅：菜单打开期间正文 WebView2 让位，关闭或释放后恢复。
    row_menu_sub: Option<(Subscription, Subscription)>,
    row_menu_entity_id: Option<gpui_kit::EntityId>,
    popup_occlusion_sources: HashSet<PopupOcclusionSource>,
    /// 主菜单弹层（左上三横线）受控开合；动作点击后收起并撤销正文让位。
    pub(crate) main_menu_open: bool,
    /// 列表「排序与筛选」弹层受控开合（会话级，点击任一项保持打开）。
    pub(crate) list_filter_open: bool,
    /// WP-09：打印预览浮层状态。
    pub(crate) print_preview: Option<PrintPreviewState>,
    /// B-2：列表行菜单挂起的后续动作（等对应正文加载完成后执行）。
    pub(crate) pending_row_action: Option<(u32, PendingRowAction)>,
    /// 双击列表行或右键「在独立窗口中打开」时若正文尚未拉取完成，记录此邮件 ID 集合，待 MessageBodyLoaded 时自动弹出独立窗口。
    pub(crate) pending_popout_message_ids: std::collections::HashSet<u32>,
    /// 已打开的独立阅读窗口句柄表（按邮件 ID 去重激活，关闭时移除）。
    popout_message_windows: HashMap<u32, AnyWindowHandle>,
    /// 主窗口对已打开独立阅读窗的状态增量同步（星标 / 已读 / 移动 / 删除）。
    popout_sync_patches: HashMap<u32, PopoutSyncPatch>,
    /// B-2：正在抓取原始 MIME 以导出 .eml 的邮件 ID（「导出中…」状态，防重复点击）。
    pub(crate) pending_eml_export: Option<u32>,
    /// F-3：进行中的移动 / 删除 / 归档（成功回执到达后转成 `last_move_undo`）。
    pending_undo: Option<PendingUndo>,
    /// F-3：最近一次可撤销的移动 / 删除 / 归档记录（状态栏撤销条）。
    pub(crate) last_move_undo: Option<UndoRecord>,

    // ---- 阶段 3：全局路由 / 模态 / 偏好（方案文档五.1、五.2）----
    /// 持久化偏好副本（preferences.toml；last_view / last_folder 随切换落盘）。
    pub(crate) prefs: AppPreferences,
    prefs_saver: PrefsSaver,
    prefs_save_generation: u64,
    /// 列表请求单调世代号与在途请求快照（防止旧分页 / 搜索 / 统一视图回包乱序覆盖）。
    page_request_generation: u64,
    inflight_page_requests: VecDeque<PendingPageRequest>,
    /// 联系人请求单调世代号、150ms 输入防抖世代号与在途请求快照。
    contacts_request_generation: u64,
    contacts_search_debounce_gen: u64,
    inflight_contacts_requests: VecDeque<(u64, String)>,
    /// 主内容区当前视图（Mail 三栏 / Gallery / Contacts）。
    pub(crate) main_view: MainContentView,
    /// 主窗口 / 全局浮层。
    pub(crate) active_modal: ActiveModal,
    /// 独立非模态设置窗口单实例引用。
    settings_window: Option<(AnyWindowHandle, Entity<SettingsWindow>)>,
    /// 独立设置窗口异步打开防重入标记。
    settings_window_opening: bool,
    /// 邮件存储目录正在切换或迁移中（主窗口展示加载遮罩并禁止旧库只读访问）。
    pub(crate) mail_dir_switching: bool,
    mail_dir_switching_label: SharedString,
    /// 进入专注模式并临时强制简化阅读视图前保存的原视图开关，退出专注时恢复。
    focus_saved_prefer_plain: Option<bool>,
    /// 审计第 9 项：专注模式「折叠账号为头像」期间被用户手动展开的账号。专注
    /// 内的折叠只是暂时的样子（不是新选择），因此单独记，不碰 `collapsed_accounts`。
    focus_expanded_accounts: HashSet<u32>,
    /// 选中邮件已读标记代际（用于 2 秒延迟标已读防抖）。
    read_mark_generation: u64,
    /// 上一次应用到主窗口 `window.set_rem_size` 的界面缩放百分比。
    last_rem_scale: u32,
    /// 命令面板浮层实体（关闭时卸载）。
    palette: Option<Entity<CommandPaletteState>>,
    palette_sub: Option<Subscription>,
    /// 附件总览视图实体（首次进入时懒创建，常驻）。
    gallery: Option<Entity<GalleryState>>,
    gallery_sub: Option<Subscription>,
    /// 联系人视图实体（同上）。
    contacts: Option<Entity<ContactsState>>,
    contacts_sub: Option<Subscription>,
    /// 附件总览最近一次查询结果副本（供保存 / 定位原邮件）。
    gallery_items: Vec<CachedAttachment>,
    /// 附件总览当前搜索词（QueryChanged 时更新，重进视图重新请求）。
    gallery_query: String,
    /// 联系人当前搜索词（同上）。
    contacts_query: String,
    /// F-6 图片预览等待字节回传的附件 ID（`AttachmentBytesFetched` 时匹配）。
    gallery_preview_pending: Option<u32>,
    /// F-7 退订横幅待确认的邮件 ID（横幅内二次确认；切换邮件时清除）。
    pub(crate) pending_unsubscribe: Option<u32>,
    /// 已读回执正在投递的邮件（账号 + 消息 ID）：
    /// 界面重复渲染时不再重复派发，直到 worker 回执到达。
    pub(crate) receipt_inflight: HashSet<(u32, u32)>,
    /// 本会话已自动尝试投递过回执的邮件（账号 + 消息 ID）：
    /// 阻断 worker 返回 `answer: None` 时渲染期无限自动重发死循环。
    pub(crate) receipt_auto_attempted: HashSet<(u32, u32)>,
    /// 各账号上一轮同步完成时刻，供按账号轮询周期判定到期（审计第 6 项；
    /// demo 模式不轮询）。停用 / 删除的账号不保留。
    poll_last_sync: HashMap<u32, Instant>,
    /// Windows 系统托盘句柄（退出时显式销毁图标避免残留）。
    pub(crate) tray: Option<Arc<TrayHandle>>,
    /// 主窗口句柄（供托盘菜单触发写信 / 退出前保存窗口几何）。
    window_handle: AnyWindowHandle,
    /// 各账号最近一次收件箱未读数基线（首次加载只建基线不弹窗，后续增长才触发桌面通知）。
    last_unread_by_account: BTreeMap<u32, u32>,

    // ---- L-2：三栏可拖拽调宽（宽度实时更新，停 600ms 后防抖落盘）----
    /// 左栏宽度（180~280；窄轨模式固定 80px 不参与）。
    pub(crate) sidebar_width: f32,
    /// 中栏列表宽度（≥280；Hidden / Welcome 模式下列表可能占满或保持该宽度）。
    pub(crate) list_width: f32,
    /// 中栏 ≥600px 自动单行表格模式的迟滞状态（原版 LIST_WIDE_ON / LIST_WIDE_OFF）。
    pub(crate) list_wide: bool,
    /// 宽度落盘防抖截止时刻（`None` 表示无待写入）。
    layout_save_deadline: Option<Instant>,
    /// 宽度落盘防抖任务是否已在后台轮询（避免每次拖拽都重复 spawn）。
    layout_save_scheduled: bool,

    // ---- L-6：阅读器位置与专注模式 ----
    /// 阅读器位置（右 / 下 / 关，持久化到 prefs.reader_position）。
    pub(crate) reader_position: ReaderPosition,
    /// 专注模式（会话级，不持久化）：隐藏左栏与列表，只保留阅读器。
    pub(crate) focus_mode: bool,
    /// 阅读器在下方时列表的高度（持久化到 prefs.list_below_height）。
    pub(crate) list_below_height: f32,

    // ---- B-5：单封邮件亮 / 暗背景覆盖（msg_id → true=暗 / false=亮，会话级不持久化）----
    pub(crate) message_bg_picks: HashMap<u32, bool>,

    // ---- WP-08：宽表列宽、内联会话展开、日期分组折叠 ----
    pub(crate) list_column_widths: HashMap<kitemail_mail_core::config::ListColumn, f32>,
    pub(crate) expanded_threads: HashSet<u32>,
    pub(crate) thread_children_cache: HashMap<u32, Vec<MessageSummary>>,
    pub(crate) collapsed_day_groups: HashSet<String>,

    // ---- 应用锁屏密码与自动锁定状态机 ----
    app_lock_hash: Option<String>,
    pub(crate) app_locked: bool,
    pub(crate) lock_passcode_input: Entity<InputState>,
    pub(crate) lock_error: Option<SharedString>,
    pub(crate) lock_verifying: bool,
    lock_failed_attempts: u32,
    pub(crate) lock_cooldown_until: Option<Instant>,
    pub(crate) lock_input_needs_focus: bool,
    lock_tracker: AutoLockTracker,
    restore_detached_compose_on_unlock: bool,
}

impl HylkiApp {
    pub(crate) fn new(
        demo_mode: bool,
        prefs: AppPreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let demo_store = Arc::new(DemoStore::new());
        let window_handle = window.window_handle();
        let tray = TrayHandle::start(crate::APP_ICON_PNG).map(Arc::new);
        window.set_window_title("KiteMail");
        // 点右上角关闭按钮时先保存窗口尺寸，再按偏好隐藏到系统托盘（不直接退出），
        // 真正退出由菜单或托盘右键「退出 KiteMail」触发。
        let weak_self = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            if let Some(app) = weak_self.upgrade() {
                let should_hide = app.update(cx, |this, _| {
                    this.save_window_geometry(window);
                    this.prefs.close_to_minimize
                });
                if should_hide {
                    let hidden = app
                        .read(cx)
                        .tray
                        .as_ref()
                        .is_some_and(|t| t.hide_main_window());
                    if !hidden {
                        window.minimize_window();
                    }
                    return false;
                }
                app.update(cx, |this, cx| this.quit_app(cx));
                return false;
            }
            true
        });

        // 轮询 Windows 系统托盘命令，并在 minimize_to_tray 开启时将最小化窗口自动隐藏到托盘。
        if let Some(ref tray_handle) = tray {
            let weak_tray = Arc::downgrade(tray_handle);
            cx.spawn(async move |this, cx| loop {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                let Some(tray_handle) = weak_tray.upgrade() else {
                    break;
                };
                let cmds = tray_handle.drain_commands();
                let minimized = tray_handle.is_main_window_minimized();
                if cmds.is_empty() && !minimized {
                    continue;
                }
                let res = this.update(cx, |app, cx| {
                    if minimized && app.prefs.minimize_to_tray {
                        tray_handle.hide_main_window();
                    }
                    for cmd in cmds {
                        app.handle_tray_command(cmd, cx);
                    }
                });
                if res.is_err() {
                    break;
                }
            })
            .detach();
        }

        // 每秒评估一次前台无操作 / 切后台自动锁屏状态与冷却倒计时（正式与演示模式共用）。
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let res = this.update(cx, |app, cx| app.app_lock_tick(cx));
            if res.is_err() {
                break;
            }
        })
        .detach();

        let data_dir = config::data_dir();
        // 头像来源开关先交给渲染层，避免首帧按「全部关闭」的默认值解析。
        crate::ui::avatar::set_source_prefs(prefs.use_gravatar, prefs.sender_logos);
        let existing_accounts = if demo_mode {
            Vec::new()
        } else {
            config::load_accounts_in(&data_dir).unwrap_or_default()
        };

        // 方案文档五.2：default_view == "last" 时恢复上次浏览的文件夹 / 统一视图
        //（演示模式忽略恢复，仍从统一收件箱开始）。
        let mut start_view = CurrentView::UnifiedInbox;
        let mut start_folder_id = UNIFIED_INBOX_FOLDER_ID;
        if prefs.default_view == "last" && !demo_mode {
            if let Some((account_id, folder_id)) = prefs.last_folder {
                if existing_accounts.iter().any(|a| a.id == account_id) {
                    start_view = CurrentView::AccountFolder;
                    start_folder_id = folder_id;
                }
            } else if let Some(view) = Self::current_view_from_last(prefs.last_view.as_deref()) {
                start_view = view;
            }
        }

        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索主题、发件人、正文（支持 from: / has:attachment）...")
        });

        cx.subscribe(&search_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.search_query = input.read(cx).value().to_string();
                this.sync_smart_folder_scope_with_query();
                this.clear_server_search();
                this.reset_list_pagination();
                this.reload_current_page(cx);
            }
        })
        .detach();

        let compose_to =
            cx.new(|cx| InputState::new(window, cx).placeholder("收件人：name@example.com"));
        let compose_cc = cx.new(|cx| {
            InputState::new(window, cx).placeholder("抄送：cc1@example.com, cc2@example.com")
        });
        let compose_bcc =
            cx.new(|cx| InputState::new(window, cx).placeholder("密送：bcc@example.com"));
        cx.subscribe(&compose_to, |this, _input, event: &InputEvent, cx| {
            this.on_recipient_input_event(ComposeAddressField::To, event, cx);
        })
        .detach();
        cx.subscribe(&compose_cc, |this, _input, event: &InputEvent, cx| {
            this.on_recipient_input_event(ComposeAddressField::Cc, event, cx);
        })
        .detach();
        cx.subscribe(&compose_bcc, |this, _input, event: &InputEvent, cx| {
            this.on_recipient_input_event(ComposeAddressField::Bcc, event, cx);
        })
        .detach();
        let compose_subject = cx.new(|cx| {
            InputState::new(window, cx).placeholder("主题：输入邮件主题（支持中文 IME）")
        });
        // WP-10-2：Reply-To 行（默认折叠在「抄送 / 密送 / Reply-To」开关之后）。
        let compose_reply_to = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Reply-To：回信转发到该地址（可留空）")
        });
        // WP-10-2：自定义 From 手输框（对应原版 `custom_from_row`）。
        let compose_from =
            cx.new(|cx| InputState::new(window, cx).placeholder("发件人：自定义 Name <addr>"));
        // WP-10-5：定时发送的自定义时间（默认收起，点「自定义时间…」才展开）。
        let compose_schedule_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("定时发送时间：2026-11-23 08:00"));
        // WP-10-5：保存模板时的名称输入框（默认取主题）。
        let compose_template_name =
            cx.new(|cx| InputState::new(window, cx).placeholder("模板名称（例如：客户回访）"));
        // WP-10-5：模板名称回车即保存（与「保存」按钮同一条路径）。
        cx.subscribe(
            &compose_template_name,
            |this, _input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.confirm_save_compose_template(cx);
                }
            },
        )
        .detach();
        // WP-10-5：定时时间输入框回车即确认（与「确定」按钮同一条路径）。
        cx.subscribe(
            &compose_schedule_input,
            |this, _input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.confirm_custom_compose_schedule(cx);
                }
            },
        )
        .detach();
        let compose_body = cx.new(|cx| TextareaState::new(window, cx).placeholder("输入邮件正文"));
        // F-4：主题 / 正文变更同样重置 5 秒防抖自动保存定时器。
        cx.subscribe(&compose_subject, |this, _input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.schedule_draft_autosave(cx);
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&compose_body, |this, _input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.schedule_draft_autosave(cx);
                cx.notify();
            }
        })
        .detach();
        // WP-10-2：自定义 From 与 Reply-To 变更同样参与自动保存；From 手输内容
        // 同步回 `compose_from_addr`，避免切回下拉后丢失。
        cx.subscribe(&compose_from, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.compose_from_addr = input.read(cx).value().to_string();
                this.schedule_draft_autosave(cx);
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&compose_reply_to, |this, _input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.schedule_draft_autosave(cx);
                cx.notify();
            }
        })
        .detach();

        let reader_find_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("在邮件正文中查找..."));
        cx.subscribe(
            &reader_find_input,
            |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    this.reader_find_query = input.read(cx).value().to_string();
                    this.reader_find_active_match = 0;
                    this.refresh_reader_find_highlights(cx);
                }
                InputEvent::PressEnter { secondary, shift } => {
                    this.step_reader_find(if *secondary || *shift { -1 } else { 1 }, cx);
                }
                _ => {}
            },
        )
        .detach();

        let lock_passcode_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("输入锁屏密码…")
        });
        cx.subscribe(
            &lock_passcode_input,
            |this, _, event: &InputEvent, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.submit_unlock_passcode(cx);
                }
                InputEvent::Change => {
                    if this
                        .lock_cooldown_until
                        .is_none_or(|until| until <= Instant::now())
                    {
                        this.lock_error = None;
                    }
                }
                _ => {}
            },
        )
        .detach();

        let initial_rem_scale = config::clamp_ui_text_scale(prefs.ui_text_scale_percent);
        window.set_rem_size(px(16.0 * initial_rem_scale as f32 / 100.0));
        let initial_show_accounts = prefs.show_accounts;
        let initial_sidebar_hidden = prefs.remember_sidebar_collapsed && prefs.sidebar_collapsed;
        let initial_focus_mode = prefs.focus_start_enabled;
        let initial_reader_prefer_plain =
            (initial_focus_mode && prefs.focus_reader_view) || prefs.reader_default_mode == "on";
        let focus_saved_prefer_plain = if initial_focus_mode && prefs.focus_reader_view {
            Some(prefs.reader_default_mode == "on")
        } else {
            None
        };
        let initial_fold_mode = prefs.effective_fold_messages_mode().to_string();

        let system_dark_mode = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let initial_theme_id = theme::static_theme_id(&prefs.theme_id);
        let initial_dark_mode = prefs.dark_mode.unwrap_or(system_dark_mode);
        // L-2/L-6：从持久化偏好恢复三栏宽度与阅读器位置（旧配置缺字段回落默认值）。
        let initial_sidebar_width = prefs
            .sidebar_width
            .unwrap_or(crate::ui::sidebar::SIDEBAR_WIDTH)
            .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
        let initial_list_width = prefs
            .list_width
            .unwrap_or(message_list::LIST_WIDTH)
            .max(LIST_MIN_WIDTH);
        let initial_list_wide = initial_list_width >= LIST_WIDE_ON;
        let initial_list_below_height = prefs
            .list_below_height
            .unwrap_or(BELOW_LIST_DEFAULT_HEIGHT)
            .clamp(BELOW_LIST_MIN_HEIGHT, BELOW_PANE_MIN_HEIGHT * 4.0);
        let initial_reader_position =
            ReaderPosition::from_key(&prefs.reader_position).unwrap_or_default();
        // 当偏好为「跟随系统」且系统是暗色时，补一次主题应用对齐 Windows 外观。
        if prefs.dark_mode.is_none() && system_dark_mode {
            theme::apply(initial_theme_id, true, cx);
        }

        let (prefs_err_tx, mut prefs_err_rx) = futures::channel::mpsc::channel::<(u64, String)>(8);
        let prefs_saver = PrefsSaver::spawn(prefs_err_tx);
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while let Some((gen, err)) = prefs_err_rx.next().await {
                if this
                    .update(cx, |app, cx| {
                        if app.prefs_save_generation == gen {
                            app.push_settings_or_main_toast(
                                "prefs-save-fail",
                                ToastKind::Error,
                                err,
                                None,
                                cx,
                            );
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        let mut avatar_rx = crate::ui::avatar::subscribe_avatar_updates();
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while avatar_rx.next().await.is_some() {
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
                while avatar_rx.try_recv().is_ok() {}
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();

        let (
            worker,
            accounts,
            folders_by_account,
            selected_folder_id,
            current_view,
            current_page,
            selected_message,
            right_mode,
            compose_account_id,
            known_contacts,
            status_line,
            collapsed_thread_cards,
            initial_app_lock_hash,
            initial_app_lock_error,
            initial_app_locked,
            initial_contacts_gen,
            initial_inflight_contacts,
        ) = if demo_mode {
            let demo_contacts = demo_store.list_known_contacts("", 0, 500);
            let current_page = demo_store.list_messages_page(DEMO_INBOX_ID, "", 0, prefs.page_size);
            let mut selected_message = current_page
                .items
                .first()
                .and_then(|msg| demo_store.get_message_detail(msg.id))
                .map(Arc::new);
            if !prefs.thread_newest_first {
                if let Some(ref mut d) = selected_message {
                    Arc::make_mut(d).thread_messages.reverse();
                }
            }
            let initial_collapsed = selected_message
                .as_ref()
                .map(|d| {
                    compute_default_collapsed_cards(
                        d,
                        prefs.thread_newest_first,
                        &initial_fold_mode,
                    )
                })
                .unwrap_or_default();
            let mut folders_by_account = BTreeMap::new();
            folders_by_account.insert(1, demo_store.folders.clone());
            let demo_acc = AccountConfig {
                id: 1,
                display_name: demo_store.accounts[0].display_name.clone(),
                email: demo_store.accounts[0].email.clone(),
                ..Default::default()
            };
            (
                None,
                vec![demo_acc],
                folders_by_account,
                DEMO_INBOX_ID,
                CurrentView::UnifiedInbox,
                current_page,
                selected_message,
                RightPaneMode::Reader,
                1,
                demo_contacts,
                SharedString::from("演示模式 (--demo)：已加载模拟邮件"),
                initial_collapsed,
                None,
                None,
                false,
                0u64,
                VecDeque::new(),
            )
        } else {
            let (initial_app_lock_hash, initial_app_lock_error) =
                match secrets::load_app_lock_hash() {
                    Ok(hash) => (hash, None),
                    Err(err) => (None, Some(err)),
                };
            let initial_app_locked = if initial_app_lock_hash.is_some() {
                app_lock::is_lock_persisted_in(&data_dir)
            } else {
                let _ = app_lock::set_lock_persisted_in(&data_dir, false);
                false
            };
            if let Some(ref tray_handle) = tray {
                tray_handle.set_lock_enabled(initial_app_lock_hash.is_some());
            }

            let (worker_evt_tx, mut worker_evt_rx) = futures::channel::mpsc::channel::<()>(16);
            let worker = MailWorkerHandle::spawn_with_notifier(
                data_dir,
                Some(Arc::new(move || {
                    let _ = worker_evt_tx.clone().try_send(());
                })),
            )
            .ok()
            .map(Arc::new);
            let mut init_contacts_gen = 0u64;
            let mut init_inflight_contacts = VecDeque::new();
            if let Some(ref w) = worker {
                if !existing_accounts.is_empty() {
                    w.send(MailRequest::LoadAllCached);
                    // WP-10-5：写信模板与缓存一起加载，首次打开写信就有模板可选。
                    w.send(MailRequest::LoadTemplates);
                    init_contacts_gen = 1;
                    init_inflight_contacts.push_back((1, String::new()));
                    w.send(MailRequest::ListKnownContacts {
                        query: String::new(),
                        offset: 0,
                        limit: 500,
                        // 联系人页口径：邮件派生统计不受自动收集开关影响。
                        auto_collect: true,
                    });
                    w.send(MailRequest::SyncAllAccounts {
                        user_initiated: false,
                    });
                }
                let weak_worker = Arc::downgrade(w);
                cx.spawn(async move |this, cx| {
                    use futures::StreamExt as _;
                    loop {
                        let Some(w) = weak_worker.upgrade() else {
                            break;
                        };
                        let events = w.drain_events();
                        if !events.is_empty() {
                            if this
                                .update(cx, |app, cx| {
                                    app.apply_worker_events(events, cx);
                                })
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        if worker_evt_rx.next().await.is_none() {
                            break;
                        }
                    }
                })
                .detach();

                // 方案文档五.2：后台定时刷新——每 30 秒醒来检查一次到期状态，
                // 间隔由偏好 auto_sync_minutes 控制（0 = 手动），demo 模式不轮询。
                cx.spawn(async move |this, cx| loop {
                    cx.background_executor()
                        .timer(Duration::from_secs(30))
                        .await;
                    let res = this.update(cx, |app, cx| app.auto_sync_tick(cx));
                    if res.is_err() {
                        break;
                    }
                })
                .detach();
            }

            let has_account = !existing_accounts.is_empty();
            let compose_account_id = existing_accounts.first().map(|a| a.id).unwrap_or(1);
            let status_line = if has_account {
                SharedString::from("正在从本地缓存加载并同步所有账号...")
            } else {
                SharedString::default()
            };

            // 审计第 8 项：启动时异步识别系统网络计费状态并同步给 worker（避免阻塞 UI 线程 COM 调用）。
            if let Some(ref w) = worker {
                w.send(MailRequest::SetMeteredNetwork {
                    pref_enabled: prefs.metered_save_data,
                    metered: false,
                });
            }

            (
                worker,
                existing_accounts,
                BTreeMap::new(),
                start_folder_id,
                start_view,
                MailPage {
                    folder_id: UNIFIED_INBOX_FOLDER_ID,
                    offset: 0,
                    total: 0,
                    items: Vec::new(),
                },
                None,
                if has_account {
                    RightPaneMode::Reader
                } else {
                    RightPaneMode::Welcome
                },
                compose_account_id,
                Vec::new(),
                status_line,
                HashSet::new(),
                initial_app_lock_hash,
                initial_app_lock_error,
                initial_app_locked,
                init_contacts_gen,
                init_inflight_contacts,
            )
        };

        let mut app = Self {
            focus_handle,
            welcome_step: 0,
            demo_mode,
            demo_store,
            worker,
            mcp: None,
            mcp_last_error: None,
            accounts,
            folders_by_account,
            selected_folder_id,
            current_view,
            loaded_limit: prefs.page_size,
            list_scroll_handle: ScrollHandle::new(),
            loading_more_local: false,
            loading_more_remote: false,
            backfill: BackfillDriveState::default(),
            network_cost: network_cost::NetworkCostClass::Unknown,
            metered_query_inflight: false,
            current_page,
            selected_message,
            selected_detail_rev: 0,
            selected_message_is_placeholder: false,
            pending_body_message_id: None,
            pending_mark_thread_seen: None,
            selected_message_ids: HashSet::new(),
            drafts: Vec::new(),
            templates: Vec::new(),
            outbox_by_account: BTreeMap::new(),
            right_mode,
            search_input,
            search_query: String::new(),
            compose_account_id,
            compose_draft_id: None,
            compose_to,
            compose_cc,
            compose_bcc,
            compose_show_cc_bcc: false,
            compose_from_addr: String::new(),
            compose_from_custom: false,
            compose_from,
            compose_reply_to,
            compose_subject,
            compose_body,
            compose_format: ComposeFormat::default(),
            compose_preview: false,
            compose_quoted_html: None,
            compose_split: false,
            compose_split_height: COMPOSE_SPLIT_DEFAULT_HEIGHT,
            compose_detached: false,
            compose_window: None,
            compose_schedule_open: false,
            compose_schedule_input: compose_schedule_input.clone(),
            compose_schedule_error: None,
            compose_template_save_open: false,
            compose_template_name: compose_template_name.clone(),
            compose_in_reply_to: String::new(),
            compose_attachments: Vec::new(),
            compose_confirm_discard: false,
            pending_forward_msg_id: None,
            compose_autocomplete_field: None,
            compose_to_pills: Vec::new(),
            compose_cc_pills: Vec::new(),
            compose_bcc_pills: Vec::new(),
            compose_pill_resume: None,
            compose_autosave_generation: 0,
            compose_session_generation: 0,
            file_dialog_open: false,
            print_preview_generation: 0,
            compose_autosave_dirty: false,
            compose_autosave_pending: false,
            compose_autosaved_new: false,
            compose_autosaved_at: None,
            known_contacts,
            available_tags: Vec::new(),
            folder_action: None,
            folder_action_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("输入文件夹名称…")),
            folder_action_error: None,
            folder_action_busy: false,
            pending_sends: Vec::new(),
            send_ticker_running: false,
            quitting: false,
            quit_preparing: false,
            next_send_token: 1,
            compose_attachment_reminder: None,
            compose_cloud_prompt: None,
            compose_cloud_busy: 0,
            reader_translation: None,
            reader_translation_generation: 0,
            compose_translation: None,
            compose_translation_generation: 0,
            compose_field_errors: ComposeFieldErrors::default(),
            compose_template_error: None,
            cfg_feedback: None,
            status_line,
            toasts: WindowToastQueue::default(),
            compose_toasts: WindowToastQueue::default(),
            settings_toasts: WindowToastQueue::default(),
            toast_expiry_scheduled: false,
            syncing_accounts: HashSet::new(),
            account_sync_errors: HashMap::new(),
            expanded_account_errors: HashSet::new(),
            outbox_expanded: false,
            focused_outbox_item: None,
            expanded_outbox_errors: HashSet::new(),
            downloading_attachment_ids: HashSet::new(),
            saving_all_attachments: false,
            attachment_item_errors: HashMap::new(),
            attachment_drawer_error: None,
            update: UpdateState::default(),
            theme_id: initial_theme_id,
            dark_mode: initial_dark_mode,
            system_dark_mode,
            sidebar_hidden: initial_sidebar_hidden,
            auto_rail_active: false,
            sidebar_peek_open: false,
            list_focused: false,
            kbd_cursor_message_id: None,
            search_open: false,
            list_sort: MessageSort::DateNewest,
            quick_filters: QuickFilterSet::default(),
            filter_date_editing: None,
            filter_cal_year: chrono::Datelike::year(&chrono::Local::now()),
            filter_cal_month: chrono::Datelike::month(&chrono::Local::now()) as u8,
            search_scope: SearchScope::ThisFolder,
            search_account_id: None,
            active_smart_folder_id: None,
            server_search_loading: false,
            server_search_query: String::new(),
            server_search_results: Vec::new(),
            collapsed_accounts: HashSet::new(),
            show_accounts: initial_show_accounts,
            pending_empty_folder: None,
            pending_remove_account: None,
            reader_prefer_plain: initial_reader_prefer_plain,
            allowed_remote_image_ids: HashSet::new(),
            collapsed_thread_cards,
            raw_source_message_ids: HashSet::new(),
            expanded_quote_message_ids: HashSet::new(),
            attachment_drawer_collapsed: false,
            attachment_drawer_height: DRAWER_DEFAULT_HEIGHT,
            attachment_drawer_list_view: false,
            attachment_drawer_sort_desc: false,
            attachment_thumb_cache: HashMap::new(),
            attachment_thumb_order: VecDeque::new(),
            attachment_thumb_requested: HashSet::new(),
            stripping_attachment_ids: HashSet::new(),
            pending_strip_attachment_id: None,
            drawer_image_preview: None,
            reader_find_open: false,
            reader_find_input,
            reader_find_query: String::new(),
            reader_find_active_match: 0,
            reader_find_total_matches: 0,
            reader_text_states: HashMap::new(),
            reader_body_cache: HashMap::new(),
            #[cfg(windows)]
            reader_webview: None,
            #[cfg(windows)]
            compose_preview_webview: None,
            #[cfg(windows)]
            compose_preview_webview_key: None,
            #[cfg(windows)]
            reader_webview_key: None,
            #[cfg(windows)]
            reader_webview_warmup_scheduled: false,
            #[cfg(windows)]
            reader_webview_is_thread: false,
            #[cfg(windows)]
            reader_thread_synced_folds: None,
            #[cfg(windows)]
            reader_thread_synced_meta: None,
            #[cfg(windows)]
            reader_thread_scroll_anchor: None,
            reader_popup_open: false,
            row_menu_sub: None,
            row_menu_entity_id: None,
            popup_occlusion_sources: HashSet::new(),
            main_menu_open: false,
            list_filter_open: false,
            print_preview: None,
            pending_row_action: None,
            pending_popout_message_ids: std::collections::HashSet::new(),
            popout_message_windows: HashMap::new(),
            popout_sync_patches: HashMap::new(),
            pending_eml_export: None,
            pending_undo: None,
            last_move_undo: None,
            prefs,
            prefs_saver,
            prefs_save_generation: 0,
            page_request_generation: 0,
            inflight_page_requests: VecDeque::new(),
            contacts_request_generation: initial_contacts_gen,
            contacts_search_debounce_gen: 0,
            inflight_contacts_requests: initial_inflight_contacts,
            main_view: MainContentView::Mail,
            active_modal: ActiveModal::None,
            settings_window: None,
            settings_window_opening: false,
            mail_dir_switching: false,
            mail_dir_switching_label: SharedString::default(),
            focus_saved_prefer_plain,
            focus_expanded_accounts: HashSet::new(),
            read_mark_generation: 0,
            last_rem_scale: initial_rem_scale,
            palette: None,
            palette_sub: None,
            gallery: None,
            gallery_sub: None,
            contacts: None,
            contacts_sub: None,
            gallery_items: Vec::new(),
            gallery_query: String::new(),
            contacts_query: String::new(),
            gallery_preview_pending: None,
            pending_unsubscribe: None,
            receipt_inflight: HashSet::new(),
            receipt_auto_attempted: HashSet::new(),
            poll_last_sync: HashMap::new(),
            tray,
            window_handle,
            last_unread_by_account: BTreeMap::new(),
            sidebar_width: initial_sidebar_width,
            list_width: initial_list_width,
            list_wide: initial_list_wide,
            layout_save_deadline: None,
            layout_save_scheduled: false,
            reader_position: initial_reader_position,
            focus_mode: initial_focus_mode,
            list_below_height: initial_list_below_height,
            message_bg_picks: HashMap::new(),
            list_column_widths: HashMap::new(),
            expanded_threads: HashSet::new(),
            thread_children_cache: HashMap::new(),
            collapsed_day_groups: HashSet::new(),
            app_lock_hash: initial_app_lock_hash,
            app_locked: initial_app_locked,
            lock_passcode_input,
            lock_error: None,
            lock_verifying: false,
            lock_failed_attempts: 0,
            lock_cooldown_until: None,
            lock_input_needs_focus: initial_app_locked,
            lock_tracker: AutoLockTracker::new(Instant::now()),
            restore_detached_compose_on_unlock: false,
        };

        if app.demo_mode {
            return app;
        }

        if let Some(err) = initial_app_lock_error {
            app.push_toast(
                "app-lock-load-err",
                ToastKind::Warning,
                format!("无法读取锁屏密码配置：{err}"),
                None,
                cx,
            );
        }

        // 启动时按偏好里的视图排序覆盖恢复当前视图的有效排序。
        app.resolve_list_sort_for_current_view();

        // 审计第 7 项：把旧偏好里的侧栏隐藏文件夹记录迁移进账号配置
        // （账号配置成功落盘后才清理旧记录，失败留待下次启动或首次操作重试）。
        app.migrate_legacy_hidden_folders(cx);

        // 审计第 21 项：偏好里启用了 MCP 时随应用启动本地命名管道服务。
        if app.prefs.mcp_enabled && !app.demo_mode {
            app.sync_mcp_server(cx);
        }

        // 审计第 8 项：后台探测当前系统网络计费状态。
        app.refresh_metered_state(cx);

        // 启动视图非统一收件箱时立即请求对应列表（LoadAllCached 只覆盖收件箱）。
        if app.current_view != CurrentView::UnifiedInbox {
            app.reload_current_page(cx);
        }

        // 启动后延迟检查更新：避开首屏加载，结果只写状态栏（设置中可关闭）。
        // 调试构建的版本号与发布标签不一致，自动检查只会误报，跳过。
        if app.prefs.check_updates && !cfg!(debug_assertions) {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(10))
                    .await;
                let _ = this.update(cx, |app, cx| app.check_updates(false, cx));
            })
            .detach();
        }
        app
    }

    /// 把持久化的 last_view 字符串映射回统一视图（未知值回落 None）。
    fn current_view_from_last(last: Option<&str>) -> Option<CurrentView> {
        match last? {
            "unified" => Some(CurrentView::UnifiedInbox),
            "unread" => Some(CurrentView::Unread),
            "starred" => Some(CurrentView::Starred),
            "sent" => Some(CurrentView::Sent),
            "drafts" => Some(CurrentView::Drafts),
            "archive" => Some(CurrentView::Archive),
            "junk" => Some(CurrentView::Junk),
            "trash" => Some(CurrentView::Trash),
            "snoozed" => Some(CurrentView::Snoozed),
            _ => None,
        }
    }

    pub(crate) fn push_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        self.push_toast_with_duration(key, kind, message, action, TRANSIENT_TOAST_DURATION, cx);
    }

    pub(crate) fn push_toast_with_duration(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        action: Option<ToastAction>,
        duration: Duration,
        cx: &mut Context<Self>,
    ) {
        let key = key.into();
        let message: SharedString = message.into();
        crate::app_log::log_toast("main", &key, kind, message.as_ref(), None);
        self.toasts
            .push_with_duration(key, kind, message, action, duration);
        self.ensure_toast_expiry_tick(cx);
        cx.notify();
    }

    pub(crate) fn push_recovery_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        detail: Option<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        let key = key.into();
        let message: SharedString = message.into();
        crate::app_log::log_toast("main", &key, kind, message.as_ref(), detail.as_deref());
        self.toasts
            .push_recovery(key, kind, message, detail, action);
        cx.notify();
    }

    pub(crate) fn has_open_settings_window(&self) -> bool {
        self.settings_window.is_some() || self.settings_window_opening
    }

    /// 记录已知来源浮层（菜单 / 弹层 / 弹窗）的开关（按来源独立占坑，幂等无引用计数漂移）。
    pub(crate) fn set_popup_occlusion(&mut self, source: PopupOcclusionSource, open: bool) {
        if open {
            self.popup_occlusion_sources.insert(source);
        } else {
            self.popup_occlusion_sources.remove(&source);
        }
        self.sync_reader_popup_occlusion();
    }

    /// 兼容外部模块（`sidebar.rs` / `message_list_filter.rs`）的旧入口：
    /// 识别刚同步修改过的 `list_filter_open`，其余交由 `SidebarTemplateMenu` 独立占坑。
    pub(crate) fn set_reader_popup_open(&mut self, open: bool) {
        if self.list_filter_open
            != self
                .popup_occlusion_sources
                .contains(&PopupOcclusionSource::ListFilter)
        {
            self.sync_reader_popup_occlusion();
            return;
        }
        self.set_popup_occlusion(PopupOcclusionSource::SidebarTemplateMenu, open);
    }

    fn sync_occlusion_flag(&mut self, source: PopupOcclusionSource, active: bool) {
        if active {
            self.popup_occlusion_sources.insert(source);
        } else {
            self.popup_occlusion_sources.remove(&source);
        }
    }

    /// 综合主菜单、筛选弹层、行右键菜单、各阅读器/写信下拉与居中确认弹窗，重算 WebView2 让位态。
    pub(crate) fn sync_reader_popup_occlusion(&mut self) {
        self.sync_occlusion_flag(PopupOcclusionSource::MainMenu, self.main_menu_open);
        self.sync_occlusion_flag(PopupOcclusionSource::ListFilter, self.list_filter_open);
        let modal_occludes = self.reader_modal_occludes();
        self.sync_occlusion_flag(PopupOcclusionSource::Modal, modal_occludes);
        let open = compute_reader_popup_occluded(&self.popup_occlusion_sources);
        if open == self.reader_popup_open {
            return;
        }
        self.reader_popup_open = open;
        #[cfg(windows)]
        {
            let base_visible = !open && self.reader_webview_base_visible();
            if let Some(host) = self.reader_webview.clone() {
                let restore_visible = base_visible
                    && self.reader_webview_key.is_some()
                    && host.load_status().1 == crate::webview_host::BodyView::Html;
                host.set_popup_open(open, restore_visible);
            }
            if let Some((_, host)) = self.compose_preview_webview.clone() {
                let restore_visible = !open
                    && self.compose_preview_webview_base_visible()
                    && host.load_status().1 == crate::webview_host::BodyView::Html;
                if open {
                    host.set_visible(false);
                } else if restore_visible {
                    host.set_visible(true);
                }
            }
        }
    }

    /// 列表行右键菜单打开时让正文 WebView2 让位，并在菜单关闭或释放后恢复。
    ///
    /// 行菜单挂在中栏列表上，二级子菜单（移动 / 复制到文件夹、标签、稍后提醒）
    /// 会伸进右侧正文区；正文 HTML 由 WebView2 子窗口绘制，压在窗口绘制层
    /// 之上，浮层再高也盖不过它。这里沿用「排序与筛选」弹层同一套做法：
    /// 打开时走 `sync_reader_popup_occlusion` 给正文拍快照顶替、藏起子窗口，菜单
    /// 自己 dismiss 或释放后立刻放回。
    pub(crate) fn attach_row_menu_popup(
        &mut self,
        menu: Entity<PopupMenu>,
        cx: &mut Context<Self>,
    ) {
        let menu_id = menu.entity_id();
        self.row_menu_entity_id = Some(menu_id);
        self.set_popup_occlusion(PopupOcclusionSource::RowMenu, true);
        let dismiss_sub =
            cx.subscribe(&menu, move |this, _menu, _: &gpui_kit::DismissEvent, cx| {
                if this.row_menu_entity_id == Some(menu_id) {
                    this.row_menu_entity_id = None;
                    this.set_popup_occlusion(PopupOcclusionSource::RowMenu, false);
                    cx.notify();
                }
            });
        let release_sub = cx.observe_release(&menu, move |this, _menu, cx| {
            if this.row_menu_entity_id == Some(menu_id) {
                this.row_menu_entity_id = None;
                this.set_popup_occlusion(PopupOcclusionSource::RowMenu, false);
                cx.notify();
            }
        });
        self.row_menu_sub = Some((dismiss_sub, release_sub));
        cx.notify();
    }

    /// 居中确认弹窗是否占用正文（菜单类浮层另由 `set_reader_popup_open` 驱动）。
    ///
    /// 这类弹窗同样得让 WebView2 让位，但直接把子窗口藏掉会在遮罩下留出空白；
    /// 打开时改走与菜单一致的快照顶替，正文看起来只是被压暗。
    pub(crate) fn reader_modal_occludes(&self) -> bool {
        self.pending_remove_account.is_some() || self.pending_empty_folder.is_some()
    }

    #[cfg(windows)]
    pub(crate) fn reader_webview_base_visible(&self) -> bool {
        self.main_view == MainContentView::Mail
            && self.selected_message.is_some()
            && self.right_mode == RightPaneMode::Reader
            && self.reader_position != ReaderPosition::Hidden
            && self.active_modal == ActiveModal::None
            && self.pending_empty_folder.is_none()
            && self.pending_remove_account.is_none()
            && self.print_preview.is_none()
            && !self.reader_find_open
            && !self.compose_split
            && !self.sidebar_peek_open
            && self.drawer_image_preview.is_none()
            && !self.mail_dir_switching
            && !self.app_locked
    }

    #[cfg(windows)]
    pub(crate) fn compose_preview_webview_base_visible(&self) -> bool {
        self.compose_preview
            && self.compose_format != ComposeFormat::Plain
            && !self.compose_confirm_discard
            && self.compose_autocomplete_field.is_none()
            && self.compose_attachment_reminder.is_none()
            && self.compose_cloud_prompt.is_none()
            && !self.mail_dir_switching
            && !self.app_locked
            && if self.compose_detached {
                self.compose_window.is_some_and(|w| {
                    self.compose_preview_webview
                        .as_ref()
                        .is_some_and(|(hw, _)| *hw == w)
                })
            } else {
                self.compose_preview_webview
                    .as_ref()
                    .is_some_and(|(hw, _)| *hw == self.window_handle)
                    && self.main_view == MainContentView::Mail
                    && self.right_mode == RightPaneMode::Compose
                    && self.reader_position != ReaderPosition::Hidden
                    && self.active_modal == ActiveModal::None
                    && self.pending_empty_folder.is_none()
                    && self.pending_remove_account.is_none()
                    && self.print_preview.is_none()
                    && !self.sidebar_peek_open
                    && self.drawer_image_preview.is_none()
            }
    }

    pub(crate) fn compose_window_snapshot(&self) -> ComposeWindowSnapshot {
        let compose_toasts = self
            .compose_toasts
            .visible()
            .into_iter()
            .map(|t| (t.key.clone(), t.kind, t.message.clone(), t.detail.clone()))
            .collect();
        ComposeWindowSnapshot {
            ui_text_scale_percent: self.prefs.ui_text_scale_percent,
            dark_mode: self.dark_mode,
            reader_zoom_percent: self.prefs.reader_zoom_percent,
            block_remote_images: self.prefs.block_remote_images,
            accounts: self.accounts.clone(),
            compose_account_id: self.compose_account_id,
            compose_draft_id: self.compose_draft_id,
            compose_show_cc_bcc: self.compose_show_cc_bcc,
            compose_from_addr: self.compose_from_addr.clone(),
            compose_from_custom: self.compose_from_custom,
            compose_format: self.compose_format,
            compose_preview: self.compose_preview,
            compose_quoted_html_present: self.compose_quoted_html.is_some(),
            compose_detached: self.compose_detached,
            compose_schedule_open: self.compose_schedule_open,
            compose_schedule_error: self.compose_schedule_error.clone(),
            compose_template_save_open: self.compose_template_save_open,
            compose_attachments: self.compose_attachments.clone(),
            compose_confirm_discard: self.compose_confirm_discard,
            compose_autocomplete_field: self.compose_autocomplete_field,
            compose_to_pills: self.compose_to_pills.clone(),
            compose_cc_pills: self.compose_cc_pills.clone(),
            compose_bcc_pills: self.compose_bcc_pills.clone(),
            compose_autosave_pending: self.compose_autosave_pending,
            compose_autosaved_at: self.compose_autosaved_at.clone(),
            known_contacts_len: self.known_contacts.len(),
            compose_attachment_reminder: self.compose_attachment_reminder.clone(),
            compose_cloud_prompt: self.compose_cloud_prompt.clone(),
            compose_cloud_busy: self.compose_cloud_busy,
            compose_translation: self.compose_translation.clone(),
            compose_field_errors: self.compose_field_errors.clone(),
            compose_template_error: self.compose_template_error.clone(),
            templates_len: self.templates.len(),
            pending_forward_msg_id: self.pending_forward_msg_id,
            compose_session_generation: self.compose_session_generation,
            compose_autosave_generation: self.compose_autosave_generation,
            reader_popup_open: self.reader_popup_open,
            compose_toasts,
        }
    }

    pub(crate) fn compose_webview_bottom_clearance_px(&self) -> f32 {
        if self.compose_detached {
            let visible = self.compose_toasts.visible();
            let details: Vec<bool> = visible.iter().map(|t| t.detail.is_some()).collect();
            return compute_overlay_webview_clearance(
                self.prefs.ui_text_scale_percent,
                false,
                false,
                &details,
            );
        }
        self.reader_webview_bottom_clearance_px()
    }

    /// 浮层打开期间 WebView2 是否该让位（快照已到手，或没得拍）。
    #[cfg(windows)]
    pub(crate) fn reader_webview_yields_to_popup(&self) -> bool {
        self.reader_webview
            .as_ref()
            .is_some_and(|host| host.popup_settled())
    }

    pub(crate) fn push_settings_or_main_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        if self.has_open_settings_window() {
            let key = key.into();
            let message: SharedString = message.into();
            crate::app_log::log_toast("settings", &key, kind, message.as_ref(), None);
            self.settings_toasts
                .push_transient(key, kind, message, action);
            self.ensure_toast_expiry_tick(cx);
            cx.notify();
        } else {
            self.push_toast(key, kind, message, action, cx);
        }
    }

    pub(crate) fn push_settings_recovery_or_main_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        detail: Option<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        if self.has_open_settings_window() {
            let key = key.into();
            let message: SharedString = message.into();
            crate::app_log::log_toast("settings", &key, kind, message.as_ref(), detail.as_deref());
            self.settings_toasts
                .push_recovery(key, kind, message, detail, action);
            cx.notify();
        } else {
            self.push_recovery_toast(key, kind, message, detail, action, cx);
        }
    }

    pub(crate) fn push_compose_or_main_toast(
        &mut self,
        key: impl Into<String>,
        kind: ToastKind,
        message: impl Into<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        let key = key.into();
        let message: SharedString = message.into();
        if self.compose_detached && self.compose_window.is_some() {
            crate::app_log::log_toast("compose", &key, kind, message.as_ref(), None);
            self.compose_toasts
                .push_transient(key, kind, message, action);
        } else {
            crate::app_log::log_toast("main", &key, kind, message.as_ref(), None);
            self.toasts.push_transient(key, kind, message, action);
        }
        self.ensure_toast_expiry_tick(cx);
        cx.notify();
    }

    pub(crate) fn dismiss_toast(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.toasts.dismiss_by_key(key) {
            cx.notify();
        }
    }

    pub(crate) fn dismiss_compose_toast(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.compose_toasts.dismiss_by_key(key) {
            cx.notify();
        }
    }

    pub(crate) fn dismiss_settings_toast(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.settings_toasts.dismiss_by_key(key) {
            cx.notify();
        }
    }

    fn ensure_toast_expiry_tick(&mut self, cx: &mut Context<Self>) {
        if self.toast_expiry_scheduled {
            return;
        }
        let next = [
            self.toasts.next_expiry(),
            self.compose_toasts.next_expiry(),
            self.settings_toasts.next_expiry(),
        ]
        .into_iter()
        .flatten()
        .min();
        let Some(deadline) = next else {
            return;
        };
        self.toast_expiry_scheduled = true;
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(50));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |app, cx| {
                app.toast_expiry_scheduled = false;
                let now = Instant::now();
                let changed_main = app.toasts.prune_expired(now);
                let changed_compose = app.compose_toasts.prune_expired(now);
                let changed_settings = app.settings_toasts.prune_expired(now);
                app.ensure_toast_expiry_tick(cx);
                if changed_main || changed_compose || changed_settings {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn dismiss_toast_everywhere(&mut self, key: &str) {
        self.toasts.dismiss_by_key(key);
        self.compose_toasts.dismiss_by_key(key);
        self.settings_toasts.dismiss_by_key(key);
    }

    pub(crate) fn handle_toast_action(
        &mut self,
        kind: ToastActionKind,
        key: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match kind {
            ToastActionKind::UndoLastMove => {
                self.undo_last_move(cx);
                self.dismiss_toast_everywhere(&key);
            }
            ToastActionKind::ViewOutbox {
                account_id,
                outbox_id,
            } => {
                self.focused_outbox_item = Some((account_id, outbox_id));
                self.outbox_expanded = true;
                self.expanded_outbox_errors.insert((account_id, outbox_id));
                self.dismiss_toast_everywhere(&key);
                cx.notify();
            }
            ToastActionKind::ViewDrafts => {
                self.select_unified_view(CurrentView::Drafts, cx);
                self.dismiss_toast_everywhere(&key);
            }
            ToastActionKind::RecoverCompose => {
                if let Some(token) = self
                    .pending_sends
                    .iter()
                    .find(|p| p.enqueue_failed.is_some())
                    .map(|p| p.token)
                {
                    self.recover_failed_pending_send(token, window, cx);
                }
                self.dismiss_toast_everywhere(&key);
            }
            ToastActionKind::RefreshFolders { account_id } => {
                self.sync_account(account_id, cx);
                self.dismiss_toast_everywhere(&key);
            }
            ToastActionKind::OpenAccountSettings { account_id } => {
                let target_acc =
                    account_id.and_then(|id| self.accounts.iter().find(|a| a.id == id).cloned());
                if target_acc.is_some() {
                    self.open_settings_edit_account(target_acc, cx);
                } else {
                    self.open_settings_on_tab(PrefTab::MailAccounts, cx);
                }
                self.dismiss_toast_everywhere(&key);
            }
            ToastActionKind::FocusActiveCompose => {
                self.focus_active_compose_window(window, cx);
            }
        }
    }

    pub(crate) fn focus_active_compose_window(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(handle) = self.compose_window {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, win, _| win.activate_window());
            });
            return;
        }
        if let Ok(main_res) = self.window_handle.update(cx, |_, win, _| {
            win.activate_window();
        }) {
            let _ = main_res;
        } else {
            window.activate_window();
        }
    }

    pub(crate) fn uses_reserved_feedback_strip(&self) -> bool {
        self.main_view == MainContentView::Mail
            && self.right_mode == RightPaneMode::Reader
            && !self.compose_split
            && toast::main_window_uses_reserved_strip(
                self.focus_mode,
                self.reader_position == ReaderPosition::Below,
                self.reader_position == ReaderPosition::Hidden,
                self.auto_rail_active,
                self.list_width,
            )
    }

    fn clear_transient_status_line(&mut self) {
        if !self.syncing_accounts.is_empty() || self.mail_dir_switching {
            return;
        }
        self.status_line = SharedString::default();
    }

    fn is_persistent_worker_status(text: &str) -> bool {
        let t = text.trim();
        !t.starts_with('已')
            && (t.contains("正在")
                || t.contains("连接")
                || t.contains("重连")
                || t.contains("IDLE")
                || t.contains("断开")
                || t.contains("离线"))
    }

    fn apply_worker_events(&mut self, events: Vec<WorkerEvent>, cx: &mut Context<Self>) {
        let mut folders_updated = false;
        let mut reload_view_after_folder_sync = false;
        let mut refresh_thread_accounts: HashSet<u32> = HashSet::new();
        let mut total_new_unread: u32 = 0;
        let mut notify_account_id: Option<u32> = None;
        let mut latest_unread_preview: Option<NotifyPreview> = None;

        for evt in events {
            // 发信提示音只在 worker 确认服务端已接收（`DraftSent`）后播放一次；
            // 撤销、仅落盘排队与投递失败都不发声。
            if is_delivery_confirmed(&evt) {
                sound::play_send(self.prefs.send_sound_enabled);
            }
            match evt {
                WorkerEvent::AccountVerified { ok, message } => {
                    self.cfg_feedback = Some((ok, SharedString::from(message)));
                    if !ok {
                        self.with_settings_window(cx, |win, _, cx| win.on_account_save_failed(cx));
                    }
                }
                WorkerEvent::AccountSaved { account } => {
                    if let Some(existing) = self.accounts.iter_mut().find(|a| a.id == account.id) {
                        *existing = account.clone();
                    } else {
                        self.accounts.push(account.clone());
                    }
                    if account.enabled {
                        self.compose_account_id = account.id;
                        self.syncing_accounts.insert(account.id);
                    }
                    self.account_sync_errors.remove(&account.id);
                    self.expanded_account_errors.remove(&account.id);
                    self.right_mode = RightPaneMode::Reader;
                    self.cfg_feedback = Some((
                        true,
                        SharedString::from(format!("账号 {} 已保存，正在同步...", account.email)),
                    ));
                    let account_for_win = account.clone();
                    self.with_settings_window(cx, move |win, window, cx| {
                        win.on_account_saved(&account_for_win, window, cx);
                    });
                    if self.current_view.is_unified() {
                        self.reload_current_page(cx);
                    }
                    self.status_line =
                        SharedString::from(format!("账号 {} 已保存，正在同步...", account.email));
                    self.push_settings_or_main_toast(
                        format!("account-saved-{}", account.id),
                        ToastKind::Success,
                        format!("账号 {} 已保存", account.email),
                        None,
                        cx,
                    );
                }
                WorkerEvent::AccountDeleted { account_id } => {
                    self.accounts.retain(|a| a.id != account_id);
                    // 审计第 6 项：账号删除后清理它的轮询到期记录。
                    self.poll_last_sync.remove(&account_id);
                    self.folders_by_account.remove(&account_id);
                    self.outbox_by_account.remove(&account_id);
                    self.last_unread_by_account.remove(&account_id);
                    self.syncing_accounts.remove(&account_id);
                    self.account_sync_errors.remove(&account_id);
                    self.expanded_account_errors.remove(&account_id);
                    self.receipt_inflight.retain(|&(aid, _)| aid != account_id);
                    self.receipt_auto_attempted
                        .retain(|&(aid, _)| aid != account_id);
                    if self
                        .pending_remove_account
                        .as_ref()
                        .is_some_and(|(id, _)| *id == account_id)
                    {
                        self.pending_remove_account = None;
                    }
                    folders_updated = true;
                    self.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
                    self.current_view = CurrentView::UnifiedInbox;
                    self.clear_selected_message();
                    self.with_settings_window(cx, move |win, window, cx| {
                        win.on_account_deleted(account_id, window, cx);
                    });
                    if self.accounts.is_empty() {
                        self.current_page = MailPage {
                            folder_id: UNIFIED_INBOX_FOLDER_ID,
                            offset: 0,
                            total: 0,
                            items: Vec::new(),
                        };
                    } else if self.current_view.is_unified() {
                        self.reload_current_page(cx);
                    }
                    self.right_mode = if self.accounts.is_empty() {
                        RightPaneMode::Welcome
                    } else {
                        RightPaneMode::Reader
                    };
                    self.clear_transient_status_line();
                    self.push_settings_or_main_toast(
                        "account-deleted",
                        ToastKind::Success,
                        "账号及本地缓存已移除",
                        None,
                        cx,
                    );
                }
                WorkerEvent::AccountsUpdated { accounts } => {
                    // 审计第 6 项：账号保存 / 启停 / 删除后重算按账号轮询的到期记录。
                    let prev_accounts = std::mem::replace(&mut self.accounts, accounts);
                    self.poll_last_sync = refresh_poll_schedule(
                        &self.accounts,
                        &prev_accounts,
                        &self.poll_last_sync,
                        Instant::now(),
                    );
                    if !self
                        .accounts
                        .iter()
                        .any(|a| a.id == self.compose_account_id && a.enabled)
                    {
                        if let Some(first) = self
                            .accounts
                            .iter()
                            .find(|a| a.enabled)
                            .or_else(|| self.accounts.first())
                        {
                            self.compose_account_id = first.id;
                        }
                    }
                    if self.accounts.is_empty() {
                        self.right_mode = RightPaneMode::Welcome;
                    } else if self.right_mode == RightPaneMode::Welcome {
                        self.right_mode = RightPaneMode::Reader;
                    }
                    // 任务一：停用账号不再静默切换写信账号。写信界面检测到当前所选
                    // 账号停用时显示提示，由用户明确选择可用账号后才能发送。
                    if self.current_view == CurrentView::AccountFolder {
                        let current_disabled =
                            self.folders_by_account.iter().any(|(&acc_id, folders)| {
                                folders.iter().any(|f| f.id == self.selected_folder_id)
                                    && self.accounts.iter().any(|a| a.id == acc_id && !a.enabled)
                            });
                        if current_disabled {
                            self.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
                            self.current_view = CurrentView::UnifiedInbox;
                            self.clear_selected_message();
                        }
                    }
                    folders_updated = true;
                    if self.current_view.is_unified() {
                        self.reload_current_page(cx);
                    }
                    // 任务四：账号列表变化（保存 / 启停）后重新允许后台历史索引
                    // 探测，续排由随后的页面事件驱动。
                    self.backfill.on_scope_refresh();
                }
                WorkerEvent::FoldersLoaded {
                    account_id,
                    folders,
                } => {
                    let inbox_unread: u32 = folders
                        .iter()
                        .filter(|f| {
                            f.path.eq_ignore_ascii_case("INBOX") || f.name.contains("收件箱")
                        })
                        .map(|f| f.unread_count)
                        .sum();
                    let delta = detect_new_unread(
                        &mut self.last_unread_by_account,
                        account_id,
                        inbox_unread,
                    );
                    if delta > 0 {
                        total_new_unread = total_new_unread.saturating_add(delta);
                        notify_account_id = Some(account_id);
                    }
                    let selected_removed = folder_selection_removed(
                        self.current_view,
                        self.selected_folder_id,
                        self.folders_by_account.get(&account_id).map(Vec::as_slice),
                        &folders,
                    );
                    self.folders_by_account.insert(account_id, folders);
                    // 启动恢复的账号文件夹视图要等文件夹清单到达才能解析
                    // 视图排序覆盖；解析到不同排序时重载当前页。
                    if self.current_view == CurrentView::AccountFolder
                        && self
                            .folders_by_account
                            .values()
                            .any(|fs| fs.iter().any(|f| f.id == self.selected_folder_id))
                    {
                        let prev_sort = self.list_sort;
                        self.resolve_list_sort_for_current_view();
                        if self.list_sort != prev_sort {
                            self.reset_list_pagination();
                            self.reload_current_page(cx);
                        }
                    }
                    if self.folder_action_busy {
                        self.folder_action_busy = false;
                        self.folder_action = None;
                        self.folder_action_error = None;
                    }
                    if selected_removed {
                        self.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
                        self.current_view = CurrentView::UnifiedInbox;
                        self.clear_selected_message();
                        self.reset_list_pagination();
                        self.reload_current_page(cx);
                    }
                    folders_updated = true;
                    // 任务四：新文件夹可能出现（首次同步 / 新账号），重新允许
                    // 后台历史索引探测；实际续排仍由下一个事件驱动点执行。
                    self.backfill.on_scope_refresh();
                }
                WorkerEvent::MessagesPageLoaded(page) => {
                    if latest_unread_preview.is_none() {
                        if let Some(msg) = page.items.iter().find(|m| m.unread) {
                            let (name, email) = split_sender(&msg.sender);
                            let from = if name.is_empty() {
                                if email.is_empty() {
                                    msg.sender.clone()
                                } else {
                                    email
                                }
                            } else {
                                name
                            };
                            latest_unread_preview = Some(NotifyPreview {
                                sender: from,
                                subject: msg.subject.clone(),
                                reference: MailNotificationRef::new(
                                    msg.account_id,
                                    msg.folder_id,
                                    msg.id,
                                    msg.uid,
                                ),
                            });
                        }
                    }
                    let current_sig = self.active_list_signature();
                    let matched_req = self.take_matching_page_request(
                        |sig| match &sig.view {
                            PageViewSignature::UnifiedInbox => {
                                page.folder_id == UNIFIED_INBOX_FOLDER_ID
                            }
                            PageViewSignature::AccountFolder { folder_id } => {
                                page.folder_id == *folder_id
                            }
                            _ => false,
                        },
                        page.offset,
                    );

                    if let Some(req) = matched_req {
                        let is_fresh = req.generation == self.page_request_generation
                            && current_sig.as_ref() == Some(&req.signature);
                        if is_fresh {
                            self.loading_more_local = false;
                            self.merge_loaded_page(page, cx);
                        } else if self.inflight_page_requests.is_empty() {
                            self.loading_more_local = false;
                        }
                    } else if self.inflight_page_requests.is_empty() {
                        // 后台同步（LoadAllCached / SyncAllAccounts / SyncFolder 等）主动推送的默认首页。
                        self.loading_more_local = false;
                        let page_matches = match self.current_view {
                            CurrentView::UnifiedInbox => {
                                !self.demo_mode && page.folder_id == UNIFIED_INBOX_FOLDER_ID
                            }
                            CurrentView::AccountFolder => page.folder_id == self.selected_folder_id,
                            _ => false,
                        };
                        if page_matches {
                            if self.is_default_unfiltered_list_params() {
                                self.merge_loaded_page(page, cx);
                            } else {
                                self.reload_current_page(cx);
                            }
                        } else if matches!(
                            self.current_view,
                            CurrentView::UnifiedInbox | CurrentView::AccountFolder
                        ) {
                            self.reload_current_page(cx);
                        }
                    }
                    // 任务四：首屏页面就绪后启动后台历史索引；此后每次列表页
                    // 事件都会顺带检查是否需要续排（in-flight 保证最多一个批次）。
                    self.maybe_drive_backfill(cx);
                }
                WorkerEvent::OlderMessagesLoaded {
                    folder_id: _,
                    fetched_count,
                    has_more_remote: _,
                } => {
                    self.loading_more_remote = false;
                    self.clear_transient_status_line();
                    if fetched_count > 0 {
                        self.push_toast(
                            "older-messages",
                            ToastKind::Success,
                            format!("已加载 {fetched_count} 封更早邮件"),
                            None,
                            cx,
                        );
                        self.reload_current_page(cx);
                    } else {
                        self.push_toast(
                            "older-messages",
                            ToastKind::Info,
                            "已加载全部历史邮件",
                            None,
                            cx,
                        );
                    }
                }
                WorkerEvent::BackfillHistoryBatchDone {
                    folder_id,
                    fetched_count,
                    body_only,
                    has_more_remote,
                } => {
                    // 仅当本批确有新邮件头落盘且展示范围覆盖该文件夹（统一视图
                    // 或正选中该文件夹）时才刷新页面；后台其他文件夹或纯正文
                    // 索引批次不重绘，避免索引期间列表高频抖动。
                    let view_covers_folder =
                        !matches!(self.current_view, CurrentView::AccountFolder)
                            || folder_id == self.selected_folder_id;
                    if fetched_count > 0 && !body_only && view_covers_folder {
                        self.reload_current_page(cx);
                    }
                    self.backfill.on_batch_done(has_more_remote);
                    self.maybe_drive_backfill(cx);
                }
                WorkerEvent::MessageBodyLoaded(detail) => {
                    let popped_out = self.pending_popout_message_ids.remove(&detail.id);
                    let detail = Arc::new(detail);
                    if popped_out {
                        self.pop_out_message_window(Arc::clone(&detail), cx);
                    }
                    if !should_update_main_reader_on_body_loaded(
                        detail.id,
                        self.pending_body_message_id,
                        popped_out,
                        self.selected_message.as_ref().map(|m| m.id),
                    ) {
                        // 用户已切换主阅读器邮件，或仅在独立窗口打开：不覆盖主阅读器。
                        continue;
                    }
                    let pending = self.pending_row_action.take();
                    let mark_thread_seen = self.pending_mark_thread_seen.take() == Some(detail.id);
                    self.set_selected_message(Arc::clone(&detail));
                    if mark_thread_seen && self.is_collapsed_thread_head(detail.id) {
                        self.mark_thread_same_folder_unread_seen(&detail);
                    }
                    // B-2：行菜单挂起的动作（回复 / 复制正文 / 查看原文）在正文就绪后执行。
                    if let Some((msg_id, action)) = pending {
                        if msg_id == detail.id {
                            // 同样运行在 `HylkiApp::update` 内部，需延后一 tick 再更新自身实体。
                            let entity = cx.entity();
                            let handle = self.window_handle;
                            cx.defer(move |cx| {
                                let _ = handle.update(cx, |_, window, cx| {
                                    entity.update(cx, |app, cx| {
                                        app.finish_pending_row_action(&detail, window, cx);
                                    });
                                });
                            });
                        } else {
                            self.pending_row_action = Some((msg_id, action));
                        }
                    }
                }
                WorkerEvent::ReceiptAnswered {
                    account_id,
                    message_id,
                    answer,
                    result,
                } => {
                    self.receipt_inflight.remove(&(account_id, message_id));
                    if let Some(state) = answer {
                        // 回执卡片按新的处理状态重绘：会话卡片与单封详情同步。
                        if let Some(detail_arc) = self.selected_message.as_mut().filter(|d| {
                            d.id == message_id
                                || d.thread_messages.iter().any(|m| m.id == message_id)
                        }) {
                            let detail = Arc::make_mut(detail_arc);
                            if detail.id == message_id {
                                detail.receipt_answer = Some(state);
                            }
                            for tm in detail.thread_messages.iter_mut() {
                                if tm.id == message_id {
                                    tm.receipt_answer = Some(state);
                                }
                            }
                            self.selected_detail_rev = self.selected_detail_rev.wrapping_add(1);
                        }
                    }
                    match result {
                        Ok(()) if answer == Some(ReceiptAnswer::Sent) => self.push_toast(
                            "read-receipt",
                            ToastKind::Success,
                            "已读回执已发送",
                            None,
                            cx,
                        ),
                        Ok(()) => {}
                        Err(message) => self.push_toast(
                            "read-receipt",
                            ToastKind::Error,
                            format!("已读回执未发出：{message}"),
                            None,
                            cx,
                        ),
                    }
                    cx.notify();
                }
                WorkerEvent::RawMessageFetched { message_id, bytes } => {
                    // B-2：.eml 原始字节已取回，弹系统保存对话框写出「主题.eml」。
                    self.pending_eml_export = None;
                    let subject = self
                        .selected_message
                        .as_ref()
                        .filter(|d| d.id == message_id)
                        .map(|d| d.subject.clone())
                        .or_else(|| {
                            self.current_page
                                .items
                                .iter()
                                .find(|m| m.id == message_id)
                                .map(|m| m.subject.clone())
                        })
                        .unwrap_or_else(|| "邮件".to_string());
                    self.export_eml_bytes(&subject, bytes, cx);
                }
                WorkerEvent::DraftsUpdated { drafts } => {
                    self.drafts = drafts;
                }
                WorkerEvent::TemplatesUpdated { templates } => {
                    self.templates = templates;
                }
                WorkerEvent::OutboxUpdated { account_id, items } => {
                    // 若正在撤销的令牌还在等待结果，不提前清除，等 OutboxUndoResult 统一处理。
                    self.pending_sends.retain(|p| {
                        if p.account_id != account_id
                            || p.undo_requested
                            || p.enqueue_failed.is_some()
                        {
                            return true;
                        }
                        let Some(outbox_id) = p.outbox_id else {
                            return true;
                        };
                        match items.iter().find(|item| item.id == outbox_id) {
                            Some(item) => matches!(
                                item.status,
                                kitemail_mail_core::OutboxStatus::Queued
                                    | kitemail_mail_core::OutboxStatus::Sending
                            ),
                            None => false,
                        }
                    });
                    for p in &mut self.pending_sends {
                        if p.account_id == account_id {
                            if let Some(outbox_id) = p.outbox_id {
                                if items.iter().any(|item| {
                                    item.id == outbox_id
                                        && item.status == kitemail_mail_core::OutboxStatus::Sending
                                }) {
                                    p.sending_now = true;
                                }
                            }
                        }
                    }
                    self.expanded_outbox_errors.retain(|(aid, oid)| {
                        *aid != account_id || items.iter().any(|item| item.id == *oid)
                    });
                    if let Some((aid, oid)) = self.focused_outbox_item {
                        if aid == account_id && !items.iter().any(|item| item.id == oid) {
                            self.focused_outbox_item = None;
                        }
                    }
                    if items.is_empty() {
                        self.outbox_by_account.remove(&account_id);
                    } else {
                        self.outbox_by_account.insert(account_id, items);
                    }
                }
                WorkerEvent::OutboxEnqueued {
                    token,
                    account_id,
                    outbox_id,
                    send_at,
                    scheduled,
                } => {
                    let Some(pos) = self.pending_sends.iter().position(|p| p.token == token) else {
                        continue;
                    };
                    let is_scheduled = scheduled || self.pending_sends[pos].scheduled_at.is_some();
                    let undo_requested = {
                        let pending = &mut self.pending_sends[pos];
                        pending.outbox_id = Some(outbox_id);
                        pending.deadline_utc_secs = send_at;
                        pending.undo_requested
                    };
                    if is_scheduled {
                        if undo_requested {
                            let result = self
                                .worker
                                .as_ref()
                                .ok_or_else(|| "邮件后台线程不可用".to_string())
                                .and_then(|w| {
                                    w.send_checked(MailRequest::UndoOutboxItem {
                                        account_id,
                                        outbox_id,
                                        token,
                                    })
                                });
                            if let Err(message) = result {
                                self.quitting = false;
                                self.update.cancel_install();
                                if let Some(p) =
                                    self.pending_sends.iter_mut().find(|p| p.token == token)
                                {
                                    p.undo_requested = false;
                                }
                                self.push_toast(
                                    format!("undo-fail-{token}"),
                                    ToastKind::Error,
                                    message,
                                    None,
                                    cx,
                                );
                            }
                        } else {
                            let scheduled_at = self.pending_sends[pos].scheduled_at.or(send_at);
                            self.pending_sends.remove(pos);
                            let when = scheduled_at
                                .map(compose_schedule::schedule_label)
                                .unwrap_or_else(|| "指定时间".to_string());
                            self.push_toast(
                                format!("scheduled-ok-{outbox_id}"),
                                ToastKind::Success,
                                format!("已排入定时发送：{when}"),
                                Some(ToastAction {
                                    label: "查看发件箱".into(),
                                    primary: false,
                                    kind: ToastActionKind::ViewOutbox {
                                        account_id,
                                        outbox_id,
                                    },
                                }),
                                cx,
                            );
                            if self.quitting {
                                self.quit_app(cx);
                            }
                        }
                    } else if self.quitting && !undo_requested {
                        // 退出保留发件箱 queued 状态与原有 send_at。
                        self.quit_app(cx);
                    } else if undo_requested {
                        let result = self
                            .worker
                            .as_ref()
                            .ok_or_else(|| "邮件后台线程不可用".to_string())
                            .and_then(|w| {
                                w.send_checked(MailRequest::UndoOutboxItem {
                                    account_id,
                                    outbox_id,
                                    token,
                                })
                            });
                        if let Err(message) = result {
                            self.quitting = false;
                            self.update.cancel_install();
                            if let Some(p) =
                                self.pending_sends.iter_mut().find(|p| p.token == token)
                            {
                                p.undo_requested = false;
                            }
                            self.push_toast(
                                format!("undo-fail-{token}"),
                                ToastKind::Error,
                                message,
                                None,
                                cx,
                            );
                        }
                    } else if self.pending_sends[pos].commit_requested
                        || self.pending_sends[pos].total_delay_secs == 0
                    {
                        self.commit_pending_send(token, cx);
                    } else {
                        self.ensure_send_ticker(cx);
                    }
                    cx.notify();
                }
                WorkerEvent::OutboxEnqueueFailed {
                    token,
                    message,
                    recovered_draft_id,
                } => {
                    self.quitting = false;
                    self.update.cancel_install();
                    if let Some(pos) = self.pending_sends.iter().position(|p| p.token == token) {
                        if recovered_draft_id.is_some() {
                            self.pending_sends.remove(pos);
                        } else {
                            let pending = &mut self.pending_sends[pos];
                            pending.undo_requested = false;
                            pending.commit_requested = false;
                            pending.sending_now = false;
                            pending.enqueue_failed = Some(SharedString::from(message.clone()));
                        }
                    }
                    if recovered_draft_id.is_some() {
                        self.push_recovery_toast(
                            format!("enqueue-fail-{token}"),
                            ToastKind::Error,
                            format!("发送入队失败：{message}"),
                            Some("原邮件内容已保存到草稿，可随时继续编辑。".into()),
                            Some(ToastAction {
                                label: "查看草稿".into(),
                                primary: true,
                                kind: ToastActionKind::ViewDrafts,
                            }),
                            cx,
                        );
                    } else {
                        self.push_recovery_toast(
                            format!("enqueue-fail-{token}"),
                            ToastKind::Error,
                            format!("发送入队失败：{message}"),
                            Some("邮件暂时保留在内存中，请点击恢复编辑以免丢失。".into()),
                            Some(ToastAction {
                                label: "恢复编辑".into(),
                                primary: true,
                                kind: ToastActionKind::RecoverCompose,
                            }),
                            cx,
                        );
                    }
                    cx.notify();
                }
                WorkerEvent::QuitPrepared { result } => {
                    self.quit_preparing = false;
                    match result {
                        Ok(()) if self.quitting => {
                            self.shutdown_tray();
                            cx.quit();
                        }
                        Ok(()) => {}
                        Err(message) => {
                            self.quitting = false;
                            self.update.cancel_install();
                            self.push_toast("quit-failed", ToastKind::Error, message, None, cx);
                        }
                    }
                }
                WorkerEvent::OutboxUndoResult {
                    token,
                    account_id: _,
                    outbox_id: _,
                    result,
                } => {
                    if let Some(pos) = self.pending_sends.iter().position(|p| p.token == token) {
                        match result {
                            Ok(outcome) => {
                                let origin = self.pending_sends[pos].origin;
                                self.pending_sends.remove(pos);
                                match outcome {
                                    UndoOutboxOutcome::Restored { draft_id, draft } => {
                                        let handle = self.window_handle;
                                        cx.spawn(async move |this, cx| {
                                            let _ = cx.update(|cx| {
                                                handle.update(cx, |_, window, cx| {
                                                    let _ = this.update(cx, |app, cx| {
                                                        app.handle_restored_draft_from_undo(
                                                            draft_id,
                                                            draft,
                                                            Some(origin),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                })
                                            });
                                        })
                                        .detach();
                                    }
                                    UndoOutboxOutcome::AlreadySending => {
                                        self.push_toast(
                                            format!("undo-sending-{token}"),
                                            ToastKind::Warning,
                                            "邮件已开始投递，无法撤销",
                                            None,
                                            cx,
                                        );
                                    }
                                    UndoOutboxOutcome::NotFound => {
                                        self.push_toast(
                                            format!("undo-missing-{token}"),
                                            ToastKind::Info,
                                            "邮件已发送或不在发件箱队列中",
                                            None,
                                            cx,
                                        );
                                    }
                                }
                            }
                            Err(message) => {
                                self.quitting = false;
                                self.update.cancel_install();
                                if let Some(pending) = self.pending_sends.get_mut(pos) {
                                    pending.undo_requested = false;
                                }
                                self.push_toast(
                                    format!("undo-err-{token}"),
                                    ToastKind::Error,
                                    format!("撤销发送失败：{message}"),
                                    None,
                                    cx,
                                );
                            }
                        }
                    } else if let Ok(outcome) = result {
                        // 侧栏发件箱直接点击「撤销并恢复草稿 / 取消定时并恢复草稿」
                        match outcome {
                            UndoOutboxOutcome::Restored { draft_id, draft } => {
                                let handle = self.window_handle;
                                cx.spawn(async move |this, cx| {
                                    let _ = cx.update(|cx| {
                                        handle.update(cx, |_, window, cx| {
                                            let _ = this.update(cx, |app, cx| {
                                                app.handle_restored_draft_from_undo(
                                                    draft_id, draft, None, window, cx,
                                                );
                                            });
                                        })
                                    });
                                })
                                .detach();
                            }
                            UndoOutboxOutcome::AlreadySending => {
                                self.push_toast(
                                    "sidebar-undo-sending",
                                    ToastKind::Warning,
                                    "邮件已开始投递，无法撤销",
                                    None,
                                    cx,
                                );
                            }
                            UndoOutboxOutcome::NotFound => {
                                self.push_toast(
                                    "sidebar-undo-missing",
                                    ToastKind::Info,
                                    "发件箱记录已不存在",
                                    None,
                                    cx,
                                );
                            }
                        }
                    } else if let Err(message) = result {
                        self.push_toast(
                            "sidebar-undo-err",
                            ToastKind::Error,
                            format!("恢复草稿失败：{message}"),
                            None,
                            cx,
                        );
                    }
                    if self.quitting {
                        let has_undo = self.pending_sends.iter().any(|p| p.undo_requested);
                        if has_undo {
                            self.quitting = false;
                            self.update.cancel_install();
                        } else {
                            self.quit_app(cx);
                        }
                    }
                    cx.notify();
                }
                WorkerEvent::DraftSent {
                    account_id,
                    outbox_id,
                    subject,
                } => {
                    self.pending_sends.retain(|p| {
                        !(p.account_id == account_id && p.outbox_id == Some(outbox_id))
                    });
                    let subj = subject.trim();
                    let msg = if subj.is_empty() {
                        "邮件已发出".to_string()
                    } else {
                        format!("邮件已发出：「{subj}」")
                    };
                    self.push_toast(
                        format!("draft-sent-{account_id}-{outbox_id}"),
                        ToastKind::Success,
                        msg,
                        None,
                        cx,
                    );
                }
                WorkerEvent::SentCopySaveFailed {
                    account_id,
                    outbox_id,
                    subject,
                    message,
                } => {
                    let subj = subject.trim();
                    let label = if subj.is_empty() {
                        "(无主题)".to_string()
                    } else {
                        subj.to_string()
                    };
                    self.push_recovery_toast(
                        format!("sent-copy-fail-{account_id}-{outbox_id}"),
                        ToastKind::Warning,
                        "邮件已发出，但保存到「已发送」失败",
                        Some(SharedString::from(format!("{label}：{message}"))),
                        None,
                        cx,
                    );
                }
                WorkerEvent::OutboxDeliveryFailed {
                    account_id,
                    outbox_id,
                    status,
                    subject,
                    message,
                } => {
                    self.pending_sends.retain(|p| {
                        !(p.account_id == account_id && p.outbox_id == Some(outbox_id))
                    });
                    self.outbox_expanded = true;
                    self.focused_outbox_item = Some((account_id, outbox_id));
                    self.expanded_outbox_errors.insert((account_id, outbox_id));
                    let subj = subject.trim();
                    let label = if subj.is_empty() {
                        "(无主题)".to_string()
                    } else {
                        subj.to_string()
                    };
                    let uncertain = status == kitemail_mail_core::OutboxStatus::Uncertain;
                    self.push_recovery_toast(
                        format!("outbox-delivery-fail-{account_id}-{outbox_id}"),
                        if uncertain {
                            ToastKind::Warning
                        } else {
                            ToastKind::Error
                        },
                        if uncertain {
                            "发件结果待核对（请勿盲目重发）"
                        } else {
                            "邮件发送失败"
                        },
                        Some(SharedString::from(format!("{label}：{message}"))),
                        Some(ToastAction {
                            label: "查看发件箱".into(),
                            primary: true,
                            kind: ToastActionKind::ViewOutbox {
                                account_id,
                                outbox_id,
                            },
                        }),
                        cx,
                    );
                }
                WorkerEvent::FolderSyncFailed {
                    account_id,
                    folder_id: _,
                    folder_path,
                    folder_name,
                    user_initiated,
                    removed_from_server,
                    message,
                } => {
                    let display = if folder_name.trim().is_empty() {
                        folder_path.clone()
                    } else {
                        folder_name
                    };
                    if removed_from_server {
                        if user_initiated {
                            self.push_settings_recovery_or_main_toast(
                                format!("folder-missing-{account_id}-{folder_path}"),
                                ToastKind::Warning,
                                format!("文件夹「{display}」在服务器上已不存在"),
                                Some(SharedString::from(message)),
                                Some(ToastAction {
                                    label: "刷新文件夹".into(),
                                    primary: true,
                                    kind: ToastActionKind::RefreshFolders { account_id },
                                }),
                                cx,
                            );
                        }
                    } else {
                        self.account_sync_errors
                            .insert(account_id, SharedString::from(message.clone()));
                        if user_initiated {
                            self.push_settings_recovery_or_main_toast(
                                format!("folder-sync-fail-{account_id}-{folder_path}"),
                                ToastKind::Error,
                                format!("同步文件夹「{display}」失败"),
                                Some(SharedString::from(message)),
                                Some(ToastAction {
                                    label: "重试同步".into(),
                                    primary: true,
                                    kind: ToastActionKind::RefreshFolders { account_id },
                                }),
                                cx,
                            );
                        }
                    }
                }
                WorkerEvent::FolderSynced {
                    account_id,
                    folder_id,
                    folder_path,
                    folder_name,
                } => {
                    if !self.demo_mode {
                        let special = self
                            .accounts
                            .iter()
                            .find(|a| a.id == account_id)
                            .map(|a| &a.special_folders);
                        if folder_matches_current_view(
                            self.current_view,
                            self.selected_folder_id,
                            folder_id,
                            &folder_name,
                            &folder_path,
                            special,
                        ) {
                            let account_folder_needs_reapply = self.current_view
                                == CurrentView::AccountFolder
                                && (!self.search_query.trim().is_empty()
                                    || self.quick_filters != QuickFilterSet::default()
                                    || self.list_sort != MessageSort::DateNewest);
                            if self.current_view != CurrentView::AccountFolder
                                || account_folder_needs_reapply
                            {
                                reload_view_after_folder_sync = true;
                            }
                        }
                        if is_account_sent_folder(&folder_name, &folder_path, special) {
                            refresh_thread_accounts.insert(account_id);
                        }
                    }
                }
                WorkerEvent::FilterRulesFinished {
                    account_id: _,
                    report,
                } => {
                    // 自动执行只回报有结果的那些轮次；手动运行总会回来，反馈写进
                    // 设置页的过滤器反馈条。
                    let text = SharedString::from(report.summary());
                    let ok = report.failed == 0;
                    self.with_settings_window(cx, move |win, _, cx| {
                        win.filter_feedback = Some((ok, text.clone()));
                        cx.notify();
                    });
                    if report.manual {
                        self.push_settings_or_main_toast(
                            "filter-run-report",
                            if ok {
                                ToastKind::Success
                            } else {
                                ToastKind::Warning
                            },
                            report.summary(),
                            None,
                            cx,
                        );
                    } else if report.failed > 0 {
                        // 自动执行只在有失败时打扰：失败动作已保留邮件真实状态。
                        self.push_settings_or_main_toast(
                            "filter-auto-report",
                            ToastKind::Warning,
                            report.summary(),
                            None,
                            cx,
                        );
                    }
                    cx.notify();
                }
                WorkerEvent::AccountSyncFinished {
                    account_id,
                    user_initiated,
                    failed_folders,
                } => {
                    // 审计第 6 项：推送 / 定时 / 手动同步都算这一轮完成，按账号轮询
                    // 从这里重新起算，避免刚同步完又被定时器判到期（重复同步）。
                    self.poll_last_sync.insert(account_id, Instant::now());
                    self.syncing_accounts.remove(&account_id);
                    if failed_folders.is_empty() {
                        self.account_sync_errors.remove(&account_id);
                        self.expanded_account_errors.remove(&account_id);
                        if user_initiated {
                            let label = self
                                .accounts
                                .iter()
                                .find(|a| a.id == account_id)
                                .map(|a| a.display_label())
                                .unwrap_or_else(|| format!("账号 #{account_id}"));
                            self.push_settings_or_main_toast(
                                format!("acc-sync-ok-{account_id}"),
                                ToastKind::Success,
                                format!("{label} 已完成同步"),
                                None,
                                cx,
                            );
                        }
                    } else {
                        let summary = failed_folders
                            .iter()
                            .map(|(f, e)| format!("{f}: {e}"))
                            .collect::<Vec<_>>()
                            .join("；");
                        self.account_sync_errors
                            .insert(account_id, SharedString::from(summary.clone()));
                        if user_initiated {
                            self.push_settings_recovery_or_main_toast(
                                format!("acc-sync-partial-{account_id}"),
                                ToastKind::Warning,
                                format!("部分文件夹同步失败（{} 个）", failed_folders.len()),
                                Some(SharedString::from(summary)),
                                Some(ToastAction {
                                    label: "账号设置".into(),
                                    primary: false,
                                    kind: ToastActionKind::OpenAccountSettings {
                                        account_id: Some(account_id),
                                    },
                                }),
                                cx,
                            );
                        }
                    }
                    self.clear_transient_status_line();
                }
                WorkerEvent::MessageBodyLoadFailed {
                    account_id: _,
                    message_id,
                    message,
                } => {
                    if self.pending_body_message_id == Some(message_id) {
                        self.pending_body_message_id = None;
                    }
                    if self.pending_mark_thread_seen == Some(message_id) {
                        self.pending_mark_thread_seen = None;
                    }
                    self.pending_popout_message_ids.remove(&message_id);
                    self.push_toast(
                        format!("body-fail-{message_id}"),
                        ToastKind::Error,
                        format!("加载邮件正文失败：{message}"),
                        None,
                        cx,
                    );
                }
                WorkerEvent::EmlExportFailed {
                    account_id: _,
                    message_id,
                    message,
                } => {
                    if self.pending_eml_export == Some(message_id) {
                        self.pending_eml_export = None;
                    }
                    self.push_toast(
                        format!("eml-fail-{message_id}"),
                        ToastKind::Error,
                        format!("导出 .eml 失败：{message}"),
                        None,
                        cx,
                    );
                }
                WorkerEvent::AttachmentSaved { path } => {
                    self.downloading_attachment_ids.clear();
                    if let Some(ref g) = self.gallery {
                        g.update(cx, |state, cx| {
                            for item in self.gallery_items.iter() {
                                state.set_saving(item.id, false);
                            }
                            cx.notify();
                        });
                    }
                    self.push_toast(
                        "att-saved",
                        ToastKind::Success,
                        format!("附件已保存至：{}", path.display()),
                        None,
                        cx,
                    );
                }
                WorkerEvent::AttachmentsSaved { count, dest_dir } => {
                    self.saving_all_attachments = false;
                    self.push_toast(
                        "att-saved-all",
                        ToastKind::Success,
                        format!("已保存 {count} 个附件至：{}", dest_dir.display()),
                        None,
                        cx,
                    );
                }
                WorkerEvent::Status { account_id, text } => {
                    if Self::is_persistent_worker_status(&text) {
                        self.status_line = SharedString::from(text);
                    } else {
                        self.clear_transient_status_line();
                        if !text.trim().is_empty() {
                            let key = account_id
                                .map(|id| format!("worker-status-{id}"))
                                .unwrap_or_else(|| "worker-status".to_string());
                            self.push_settings_or_main_toast(key, ToastKind::Info, text, None, cx);
                        }
                    }
                }
                WorkerEvent::Error {
                    account_id,
                    message,
                } => {
                    self.pending_eml_export = None;
                    self.pending_body_message_id = None;
                    self.pending_mark_thread_seen = None;
                    self.pending_popout_message_ids.clear();
                    self.downloading_attachment_ids.clear();
                    self.saving_all_attachments = false;
                    if self.folder_action_busy {
                        self.folder_action_busy = false;
                        self.folder_action_error = Some(SharedString::from(message.clone()));
                    }
                    self.with_settings_window(cx, |win, _, cx| win.on_account_save_failed(cx));
                    if self.main_view == MainContentView::Contacts {
                        if let Some(ref c) = self.contacts {
                            let msg = message.clone();
                            c.update(cx, |state, cx| {
                                state.set_feedback(false, msg);
                                cx.notify();
                            });
                        }
                    }
                    if let Some(aid) = self.gallery_preview_pending.take() {
                        if let Some(ref g) = self.gallery {
                            let msg = message.clone();
                            g.update(cx, |state, cx| {
                                state.set_preview_failed(aid, msg);
                                cx.notify();
                            });
                        }
                    }
                    if let Some(aid) = self.downloading_attachment_ids.iter().next().copied() {
                        if let Some(ref g) = self.gallery {
                            let msg = message.clone();
                            g.update(cx, |state, cx| {
                                state.set_item_error(aid, msg);
                                cx.notify();
                            });
                        }
                    }
                    if let Some(aid) = account_id {
                        self.account_sync_errors
                            .insert(aid, SharedString::from(message.clone()));
                    }
                    self.clear_transient_status_line();
                    self.push_settings_or_main_toast(
                        "worker-error",
                        ToastKind::Error,
                        message,
                        None,
                        cx,
                    );
                }
                WorkerEvent::OAuthRebindRejected {
                    account_id: _,
                    returned_email,
                } => {
                    let message = format!(
                        "微软授权返回了不同的邮箱（{returned_email}），已保留原账号不变。请重新授权并选择原邮箱，或通过「添加账号」接入新邮箱。"
                    );
                    self.cfg_feedback = Some((false, SharedString::from(message.clone())));
                    self.with_settings_window(cx, |win, _, cx| win.on_account_save_failed(cx));
                    self.push_settings_or_main_toast(
                        "oauth-rebind-rejected",
                        ToastKind::Warning,
                        message,
                        None,
                        cx,
                    );
                }
                WorkerEvent::OAuthReauthorized { account_id, email } => {
                    self.account_sync_errors.remove(&account_id);
                    let message = format!("账号 {email} 重新授权成功");
                    self.cfg_feedback = Some((true, SharedString::from(message.clone())));
                    self.push_settings_or_main_toast(
                        "oauth-reauth",
                        ToastKind::Success,
                        message,
                        None,
                        cx,
                    );
                }
                WorkerEvent::MessageArchived {
                    account_id,
                    message_id,
                    dest_folder_path,
                    rfc_message_id,
                }
                | WorkerEvent::MessageMarkedSpam {
                    account_id,
                    message_id,
                    dest_folder_path,
                    rfc_message_id,
                } => {
                    if self.popout_message_windows.contains_key(&message_id) {
                        let patch = self.popout_sync_patches.entry(message_id).or_default();
                        if !dest_folder_path.is_empty() {
                            patch.folder_path = Some(dest_folder_path.clone());
                        } else {
                            patch.deleted = true;
                        }
                    }
                    if let Some(pending) = self.pending_undo.take() {
                        if pending.account_id == account_id
                            && pending.message_id == message_id
                            && !dest_folder_path.is_empty()
                            && !rfc_message_id.is_empty()
                        {
                            let record = pending.into_record(dest_folder_path, rfc_message_id);
                            self.set_last_move_undo(record, cx);
                        }
                    }
                    self.after_message_moved(account_id, message_id, cx);
                }
                WorkerEvent::MessageDeleted {
                    account_id,
                    message_id,
                    dest_folder_path,
                    rfc_message_id,
                } => {
                    if self.popout_message_windows.contains_key(&message_id) {
                        self.popout_sync_patches
                            .entry(message_id)
                            .or_default()
                            .deleted = true;
                    }
                    if let Some(pending) = self.pending_undo.take() {
                        if pending.account_id == account_id
                            && pending.message_id == message_id
                            && !dest_folder_path.is_empty()
                            && !rfc_message_id.is_empty()
                        {
                            let record = pending.into_record(dest_folder_path, rfc_message_id);
                            self.set_last_move_undo(record, cx);
                        }
                    }
                    self.after_message_moved(account_id, message_id, cx);
                }
                WorkerEvent::MessageMoved {
                    account_id,
                    message_id,
                    target_folder_path,
                    rfc_message_id,
                } => {
                    if self.popout_message_windows.contains_key(&message_id) {
                        self.popout_sync_patches
                            .entry(message_id)
                            .or_default()
                            .folder_path = Some(target_folder_path.clone());
                    }
                    if let Some(pending) = self.pending_undo.take() {
                        if pending.account_id == account_id
                            && pending.message_id == message_id
                            && !rfc_message_id.is_empty()
                        {
                            let record = pending.into_record(target_folder_path, rfc_message_id);
                            self.set_last_move_undo(record, cx);
                        }
                    }
                    self.after_message_moved(account_id, message_id, cx);
                }
                WorkerEvent::AllFoldersSearchLoaded(page) => {
                    let current_sig = self.active_list_signature();
                    let matched_req = self.take_matching_page_request(
                        |sig| matches!(sig.view, PageViewSignature::AllFoldersSearch { .. }),
                        page.offset,
                    );
                    if let Some(req) = matched_req {
                        let is_fresh = req.generation == self.page_request_generation
                            && current_sig.as_ref() == Some(&req.signature);
                        if is_fresh {
                            self.loading_more_local = false;
                            self.merge_loaded_page(page, cx);
                        } else if self.inflight_page_requests.is_empty() {
                            self.loading_more_local = false;
                        }
                    } else if self.inflight_page_requests.is_empty() {
                        self.loading_more_local = false;
                    }
                }
                WorkerEvent::ServerSearchResults { query, items } => {
                    if query.trim() == self.search_query.trim() {
                        self.server_search_loading = false;
                        self.server_search_query = query;
                        self.server_search_results = items;
                        self.clear_transient_status_line();
                    }
                }
                WorkerEvent::ForwardAttachmentsExported { message_id, paths } => {
                    if self.pending_forward_msg_id == Some(message_id) {
                        let mut added = 0usize;
                        for path in paths {
                            if !self.compose_attachments.contains(&path) {
                                self.compose_attachments.push(path);
                                added += 1;
                            }
                        }
                        if added > 0 {
                            self.push_compose_or_main_toast(
                                format!("fwd-att-{message_id}"),
                                ToastKind::Info,
                                format!("已自动携带原邮件 {added} 个附件"),
                                None,
                                cx,
                            );
                        }
                    }
                }
                WorkerEvent::UnifiedViewLoaded { view, page } => {
                    let current_sig = self.active_list_signature();
                    let matched_req = self.take_matching_page_request(
                        |sig| matches!(sig.view, PageViewSignature::UnifiedView { view: v } if v == view),
                        page.offset,
                    );
                    if let Some(req) = matched_req {
                        let is_fresh = req.generation == self.page_request_generation
                            && current_sig.as_ref() == Some(&req.signature);
                        if is_fresh {
                            self.loading_more_local = false;
                            self.merge_loaded_page(page, cx);
                        } else if self.inflight_page_requests.is_empty() {
                            self.loading_more_local = false;
                        }
                    } else if self.inflight_page_requests.is_empty() {
                        self.loading_more_local = false;
                    }
                }
                WorkerEvent::TagsLoaded { tags } => {
                    self.available_tags = tags;
                }
                WorkerEvent::CachedAttachmentsLoaded { items } => {
                    self.gallery_items = items.clone();
                    if let Some(ref g) = self.gallery {
                        g.update(cx, |state, cx| {
                            state.set_items(items.clone());
                            cx.notify();
                        });
                    }
                }
                WorkerEvent::KnownContactsLoaded { items } => {
                    // 审计第 20 项：写信补全缓存按自动收集开关过滤来源
                    //（联系人页仍用完整列表，往来统计口径不变）。开关关闭时
                    // 邮件派生的候选不再进入补全；手工 / 导入 / 已同步的
                    // CardDAV 联系人始终保留。
                    let compose_items = if self.prefs.contacts_auto_collect_senders {
                        items.clone()
                    } else {
                        items
                            .iter()
                            .filter(|c| {
                                kitemail_mail_core::cache::contact_visible_for_compose(
                                    false,
                                    c.custom,
                                    c.remote_synced,
                                )
                            })
                            .cloned()
                            .collect()
                    };
                    if let Some((req_gen, req_query)) = self.inflight_contacts_requests.pop_front()
                    {
                        let matches_latest = req_gen == self.contacts_request_generation
                            && req_query == self.contacts_query;
                        if matches_latest {
                            if req_query.is_empty() || self.known_contacts.is_empty() {
                                self.known_contacts = compose_items;
                            }
                            if let Some(ref c) = self.contacts {
                                c.update(cx, |state, cx| {
                                    state.set_contacts(items);
                                    cx.notify();
                                });
                            }
                        } else if req_query.is_empty() && self.known_contacts.is_empty() {
                            self.known_contacts = compose_items;
                        }
                    } else {
                        // 联系人增删改 / 导入 / CardDAV 同步后的全量推送。
                        self.known_contacts = compose_items;
                        if self.contacts_query.trim().is_empty() {
                            if let Some(ref c) = self.contacts {
                                c.update(cx, |state, cx| {
                                    state.set_contacts(items);
                                    cx.notify();
                                });
                            }
                        } else if self.main_view == MainContentView::Contacts {
                            self.request_known_contacts(cx);
                        }
                    }
                }
                // F-4：草稿落库回执——绑定新分配的本地草稿 ID，自动保存时显示提示。
                WorkerEvent::DraftSaved { draft_id } => {
                    if self.has_active_compose() && draft_id > 0 {
                        if self.compose_draft_id.is_none() {
                            self.compose_draft_id = Some(draft_id);
                            if self.compose_autosave_pending {
                                self.compose_autosaved_new = true;
                            }
                        }
                        if self.compose_autosave_pending {
                            let now = chrono::Local::now().format("%H:%M").to_string();
                            self.compose_autosaved_at = Some(SharedString::from(now));
                        }
                    }
                    self.compose_autosave_pending = false;
                    cx.notify();
                }
                // F-5：批量导入回执（`KnownContactsLoaded` 已先行刷新列表）。
                WorkerEvent::ContactsImported { added, skipped } => {
                    let msg =
                        format!("联系人导入完成：新增 {added} 个，跳过 {skipped} 个（重复或无效）");
                    if let Some(ref c) = self.contacts {
                        let m = msg.clone();
                        c.update(cx, |state, cx| {
                            state.set_feedback(true, m);
                            cx.notify();
                        });
                    }
                    self.push_toast("contacts-imported", ToastKind::Success, msg, None, cx);
                    cx.notify();
                }
                WorkerEvent::ThreadChildrenLoaded {
                    head_message_id,
                    children,
                    ..
                } => {
                    self.thread_children_cache.insert(head_message_id, children);
                    cx.notify();
                }
                WorkerEvent::MessageTagsUpdated {
                    message_id, tags, ..
                } => {
                    for m in &mut self.current_page.items {
                        if m.id == message_id {
                            m.tags = tags.clone();
                        }
                    }
                    self.push_toast("msg-tags", ToastKind::Success, "已更新邮件标签", None, cx);
                    cx.notify();
                }
                WorkerEvent::MessageSnoozed {
                    message_id,
                    until_ts,
                    ..
                } => {
                    for m in &mut self.current_page.items {
                        if m.id == message_id {
                            m.snoozed_until_ts = until_ts;
                        }
                    }
                    self.push_toast(
                        "msg-snooze",
                        ToastKind::Success,
                        if until_ts > 0 {
                            "已设置稍后提醒"
                        } else {
                            "已取消稍后提醒"
                        },
                        None,
                        cx,
                    );
                    cx.notify();
                }
                WorkerEvent::MessageCopied {
                    target_folder_path, ..
                } => {
                    self.push_toast(
                        "msg-copied",
                        ToastKind::Success,
                        format!("已复制邮件到 {target_folder_path}"),
                        None,
                        cx,
                    );
                    cx.notify();
                }
                // F-6：附件总览图片预览字节到达（同时回填 WP-09 底部附件抽屉缩略图与大图预览）。
                WorkerEvent::AttachmentBytesFetched {
                    attachment_id,
                    filename,
                    mime_type,
                    bytes,
                } => {
                    if let Some(fmt) = attachment_drawer::image_format_for_mime(&mime_type) {
                        let image = Arc::new(Image::from_bytes(fmt, bytes.clone()));
                        self.cache_attachment_thumb(attachment_id, image.clone());
                        if let Some((prev_id, _, ref mut slot)) = self.drawer_image_preview {
                            if prev_id == attachment_id {
                                *slot = Some(image);
                            }
                        }
                    }
                    if let Some(ref g) = self.gallery {
                        let mime_c = mime_type.clone();
                        let bytes_c = bytes.clone();
                        g.update(cx, |state, cx| {
                            state.set_thumbnail(attachment_id, &mime_c, bytes_c);
                            cx.notify();
                        });
                    }
                    if self.gallery_preview_pending == Some(attachment_id) {
                        self.gallery_preview_pending = None;
                        if let Some(ref g) = self.gallery {
                            g.update(cx, |state, cx| {
                                state.set_preview_image(&filename, &mime_type, bytes);
                                cx.notify();
                            });
                        }
                    }
                }
                WorkerEvent::AttachmentDownloaded {
                    message_id,
                    attachment_id,
                    size_bytes,
                } => {
                    self.downloading_attachment_ids.remove(&attachment_id);
                    self.attachment_item_errors.remove(&attachment_id);
                    let mut rev_dirty = false;
                    if let Some(ref mut detail_arc) = self.selected_message {
                        let needs_mut = detail_arc.id == message_id
                            || detail_arc
                                .thread_messages
                                .iter()
                                .any(|tm| tm.id == message_id);
                        if needs_mut {
                            let detail = Arc::make_mut(detail_arc);
                            if detail.id == message_id {
                                for att in &mut detail.attachments {
                                    if att.id == attachment_id {
                                        att.downloaded = true;
                                        att.size_bytes = size_bytes;
                                        rev_dirty = true;
                                    }
                                }
                            }
                            for tm in &mut detail.thread_messages {
                                if tm.id == message_id {
                                    for att in &mut tm.attachments {
                                        if att.id == attachment_id {
                                            att.downloaded = true;
                                            att.size_bytes = size_bytes;
                                            rev_dirty = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if rev_dirty {
                        self.bump_selected_detail_rev();
                    }
                    for item in &mut self.gallery_items {
                        if item.id == attachment_id {
                            item.downloaded = true;
                            item.size_bytes = size_bytes;
                        }
                    }
                    if let Some(ref g) = self.gallery {
                        g.update(cx, |state, cx| {
                            state.mark_downloaded(attachment_id, size_bytes);
                            cx.notify();
                        });
                    }
                    cx.notify();
                }
                WorkerEvent::AttachmentStripped {
                    account_id: _,
                    message_id,
                    attachment_id,
                    attachments,
                } => {
                    self.stripping_attachment_ids.remove(&attachment_id);
                    if self.pending_strip_attachment_id == Some(attachment_id) {
                        self.pending_strip_attachment_id = None;
                    }
                    let mut rev_dirty = false;
                    if let Some(ref mut sel_arc) = self.selected_message {
                        let needs_mut = sel_arc.id == message_id
                            || sel_arc.thread_messages.iter().any(|tm| tm.id == message_id);
                        if needs_mut {
                            let sel = Arc::make_mut(sel_arc);
                            if sel.id == message_id {
                                sel.attachments = attachments.clone();
                                rev_dirty = true;
                            }
                            for tm in &mut sel.thread_messages {
                                if tm.id == message_id {
                                    tm.attachments = attachments.clone();
                                    rev_dirty = true;
                                }
                            }
                        }
                    }
                    if rev_dirty {
                        self.bump_selected_detail_rev();
                    }
                }
                WorkerEvent::AttachmentStripFailed {
                    account_id: _,
                    message_id: _,
                    attachment_id,
                    message,
                } => {
                    self.stripping_attachment_ids.remove(&attachment_id);
                    let err_text = format!("剥离附件失败：{message}");
                    self.attachment_item_errors
                        .insert(attachment_id, SharedString::from(err_text.clone()));
                    self.push_toast(
                        format!("att-strip-fail-{attachment_id}"),
                        ToastKind::Error,
                        err_text,
                        None,
                        cx,
                    );
                }
                WorkerEvent::MailDataDirChanged {
                    ok,
                    mail_data_dir,
                    message,
                } => {
                    self.mail_dir_switching = false;
                    if let Some(ref w) = self.worker {
                        w.reset_read_cache();
                    }
                    if ok {
                        self.folders_by_account.clear();
                        self.outbox_by_account.clear();
                        self.last_unread_by_account.clear();
                        self.clear_selected_message();
                        self.selected_message_is_placeholder = false;
                        self.selected_message_ids.clear();
                        self.pending_body_message_id = None;
                        self.pending_mark_thread_seen = None;
                        self.pending_popout_message_ids.clear();
                        self.pending_row_action = None;
                        self.attachment_thumb_cache.clear();
                        self.attachment_thumb_order.clear();
                        self.attachment_thumb_requested.clear();
                        self.expanded_threads.clear();
                        self.thread_children_cache.clear();
                        self.collapsed_day_groups.clear();
                        self.gallery_items.clear();
                        self.receipt_inflight.clear();
                        self.receipt_auto_attempted.clear();
                        self.backfill.on_scope_refresh();
                        #[cfg(windows)]
                        {
                            self.reader_webview_key = None;
                            self.reader_webview_is_thread = false;
                            self.reader_thread_synced_folds = None;
                            self.reader_thread_synced_meta = None;
                            self.reader_thread_scroll_anchor = None;
                        }
                        self.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
                        self.current_view = CurrentView::UnifiedInbox;
                        self.reset_list_pagination();
                        self.current_page = MailPage {
                            folder_id: UNIFIED_INBOX_FOLDER_ID,
                            offset: 0,
                            total: 0,
                            items: Vec::new(),
                        };
                        folders_updated = true;
                        match self.main_view {
                            MainContentView::Gallery => {
                                self.request_gallery_items(cx);
                            }
                            MainContentView::Contacts => {
                                self.request_known_contacts(cx);
                            }
                            MainContentView::Mail => {}
                        }
                        if !self.search_query.trim().is_empty()
                            || self.quick_filters != QuickFilterSet::default()
                            || self.list_sort != MessageSort::DateNewest
                        {
                            self.reload_current_page(cx);
                        }
                    }
                    self.clear_transient_status_line();
                    self.push_settings_or_main_toast(
                        "mail-dir-changed",
                        if ok {
                            ToastKind::Success
                        } else {
                            ToastKind::Error
                        },
                        message.clone(),
                        None,
                        cx,
                    );
                    let msg_for_win = message;
                    let dir_for_win = mail_data_dir;
                    self.with_settings_window(cx, move |win, _, cx| {
                        win.on_mail_data_dir_changed(ok, &dir_for_win, &msg_for_win, cx);
                    });
                }
            }
        }
        if folders_updated {
            if let Some(ref tray) = self.tray {
                tray.set_tooltip(tray::format_tray_tooltip(self.unified_unread_count()));
                if total_new_unread > 0 && self.prefs.desktop_notifications && !self.demo_mode {
                    let account_label = notify_account_id
                        .map(|id| self.account_email_for(id))
                        .filter(|s| !s.is_empty());
                    let (sender, subject) = match latest_unread_preview.as_ref() {
                        Some(preview) => (
                            Some(preview.sender.as_str()),
                            Some(preview.subject.as_str()),
                        ),
                        None => (None, None),
                    };
                    let (title, body) = tray::format_new_mail_notification(
                        total_new_unread,
                        sender,
                        subject,
                        account_label,
                        self.prefs.notification_show_content && !self.app_locked,
                    );
                    // 提示音按通知批次播放一次：`total_new_unread` 已把本批多封
                    // 新信合并成一条气泡，这里不再逐封触发。气泡恒要求系统静音，
                    // 声音只由应用按随包音源播放（开关关闭时完全不出声）。
                    let sound_plan = sound::new_mail_plan(self.prefs.notification_sound_enabled);
                    // 审计第 16 项：单封新邮件且引用与通知账号一致时，按用户偏好
                    // 渲染动作按钮（最多 3 个），走 WinRT toast；多封合并通知只
                    // 显示摘要、不带动作；锁定 / 无引用 / toast 不可用回退气泡。
                    let actions = sysnotify::select_notification_actions(
                        &NotificationButtons::from_list(&self.prefs.notification_buttons),
                    );
                    let reference = latest_unread_preview.as_ref().and_then(|preview| {
                        if notify_account_id == Some(preview.reference.account_id) {
                            Some(preview.reference.clone())
                        } else {
                            None
                        }
                    });
                    let use_action_buttons = reference.as_ref().is_some_and(|r| {
                        sysnotify::should_render_action_buttons(
                            total_new_unread,
                            Some(r),
                            self.app_locked,
                            &actions,
                        )
                    });
                    if let (true, Some(reference)) = (use_action_buttons, reference.as_ref()) {
                        tray.show_notification_with_actions(
                            &title,
                            &body,
                            sound_plan.balloon_silent,
                            &actions,
                            reference,
                        );
                    } else {
                        tray.show_notification(&title, &body, sound_plan.balloon_silent);
                    }
                    if sound_plan.play {
                        sound::play_new_mail(&self.prefs.notification_sound);
                    }
                }
            }
        }
        if reload_view_after_folder_sync {
            self.reload_current_page(cx);
        }
        if !refresh_thread_accounts.is_empty()
            && !self.selected_message_is_placeholder
            && self.pending_body_message_id.is_none()
        {
            if let Some(selected_id) = self
                .selected_message
                .as_ref()
                .filter(|m| refresh_thread_accounts.contains(&m.account_id))
                .map(|m| m.id)
            {
                self.spawn_cached_detail_lookup(selected_id, cx, move |app, result, cx| {
                    let Some((fresh_detail, _)) = result else {
                        return;
                    };
                    if app.selected_message_is_placeholder || app.pending_body_message_id.is_some()
                    {
                        return;
                    }
                    let changed = app.selected_message.as_ref().is_some_and(|prev| {
                        prev.id == selected_id
                            && (prev.thread_messages.len() != fresh_detail.thread_messages.len()
                                || prev
                                    .thread_messages
                                    .iter()
                                    .map(|m| m.id)
                                    .ne(fresh_detail.thread_messages.iter().map(|m| m.id)))
                    });
                    if changed {
                        app.set_selected_message(fresh_detail);
                        cx.notify();
                    }
                });
            }
        }
        cx.notify();
    }

    fn merge_loaded_page(&mut self, page: MailPage, cx: &mut Context<Self>) {
        if page.offset > 0 && page.offset == self.current_page.items.len() {
            let existing: HashSet<u32> = self.current_page.items.iter().map(|m| m.id).collect();
            for item in page.items {
                if !existing.contains(&item.id) {
                    self.current_page.items.push(item);
                }
            }
            self.current_page.total = page.total;
        } else {
            let prev_counts: HashMap<u32, u32> = self
                .current_page
                .items
                .iter()
                .map(|m| (m.id, m.thread_count))
                .collect();
            self.current_page = page;
            self.refresh_expanded_threads_after_reload(&prev_counts);
            // 若后台同步推回了默认首屏（如 100 条），而用户此前已向下滚动加载了更多条，
            // 则按当前 loaded_limit 补刷一次以保持已展开列表不回弹。
            if self.loaded_limit > self.prefs.page_size
                && self.current_page.items.len() < self.loaded_limit
                && self.current_page.items.len() < self.current_page.total
            {
                self.reload_current_page(cx);
            }
        }
        if self.selected_message.is_none() {
            if let Some(first) = self.current_page.items.first().cloned() {
                // L-6：阅读器关闭或设为仅手动标已读时，首屏自动选中不立即标已读。
                let mark_now = first.unread
                    && !self.app_locked
                    && self.reader_position != ReaderPosition::Hidden
                    && self.prefs.read_mark_mode == "shown";
                self.load_message_detail_for_reader(
                    first.account_id,
                    first.id,
                    first.uid,
                    mark_now,
                    &first.folder_path,
                    self.read_mark_generation,
                    cx,
                );
            }
        }
    }

    fn refresh_expanded_threads_after_reload(&mut self, prev_counts: &HashMap<u32, u32>) {
        self.expanded_threads.retain(|id| {
            self.current_page
                .items
                .iter()
                .any(|m| m.id == *id && m.thread_count > 1)
        });
        self.thread_children_cache.retain(|id, _| {
            self.current_page.items.iter().any(|m| {
                m.id == *id && m.thread_count > 1 && prev_counts.get(id) == Some(&m.thread_count)
            })
        });
        let to_refresh: Vec<(u32, u32, String)> = self
            .current_page
            .items
            .iter()
            .filter(|m| {
                m.thread_count > 1
                    && self.expanded_threads.contains(&m.id)
                    && !self.thread_children_cache.contains_key(&m.id)
            })
            .map(|m| (m.account_id, m.id, m.subject.clone()))
            .collect();
        for (account_id, msg_id, subject) in to_refresh {
            if self.demo_mode {
                let children = self.demo_store.list_thread_summaries(msg_id);
                self.thread_children_cache.insert(msg_id, children);
            } else if let Some(ref w) = self.worker {
                w.send(MailRequest::LoadThreadChildren {
                    account_id,
                    message_id: msg_id,
                    subject,
                });
            }
        }
    }

    pub(crate) fn reset_list_pagination(&mut self) {
        self.page_request_generation = self.page_request_generation.wrapping_add(1);
        self.loaded_limit = self.prefs.page_size;
        self.loading_more_local = false;
        self.loading_more_remote = false;
        self.selected_message_ids.clear();
        self.list_scroll_handle.set_offset(point(px(0.0), px(0.0)));
    }

    fn is_default_unfiltered_list_params(&self) -> bool {
        self.search_query.trim().is_empty()
            && self.quick_filters == QuickFilterSet::default()
            && self.list_sort == MessageSort::DateNewest
    }

    fn active_list_signature(&self) -> Option<ListQuerySignature> {
        if self.demo_mode {
            return None;
        }
        let cross_folder_search =
            !self.search_query.trim().is_empty() && self.search_scope == SearchScope::AllFolders;
        let view = if cross_folder_search {
            PageViewSignature::AllFoldersSearch {
                account_id: self.search_account_id,
            }
        } else {
            match self.current_view {
                CurrentView::UnifiedInbox => PageViewSignature::UnifiedInbox,
                CurrentView::AccountFolder => PageViewSignature::AccountFolder {
                    folder_id: self.selected_folder_id,
                },
                CurrentView::Drafts => return None,
                other => PageViewSignature::UnifiedView {
                    view: other.unified()?,
                },
            }
        };
        Some(ListQuerySignature {
            view,
            query: self.search_query.clone(),
            quick_filters: self.quick_filters,
            sort: self.list_sort,
        })
    }

    fn take_matching_page_request(
        &mut self,
        matches_view: impl Fn(&ListQuerySignature) -> bool,
        offset: usize,
    ) -> Option<PendingPageRequest> {
        let pos = self
            .inflight_page_requests
            .iter()
            .position(|req| req.offset == offset && matches_view(&req.signature))?;
        let mut matched = None;
        for _ in 0..=pos {
            matched = self.inflight_page_requests.pop_front();
        }
        matched
    }

    pub(crate) fn reload_current_page(&mut self, cx: &mut Context<Self>) {
        let limit = self.loaded_limit.max(self.prefs.page_size);
        let cross_folder_search =
            !self.search_query.trim().is_empty() && self.search_scope == SearchScope::AllFolders;
        if self.demo_mode {
            // 演示模式：支持跨文件夹搜索、多条件快捷筛选与 6 种排序。
            self.current_page = if cross_folder_search {
                self.demo_store.search_all_folders(
                    &self.search_query,
                    self.quick_filters,
                    self.list_sort,
                    0,
                    limit,
                )
            } else {
                match self.current_view {
                    CurrentView::Unread => self.demo_store.list_unread_page_with_options(
                        &self.search_query,
                        self.quick_filters,
                        self.list_sort,
                        0,
                        limit,
                    ),
                    CurrentView::Starred => self.demo_store.list_starred_page_with_options(
                        &self.search_query,
                        self.quick_filters,
                        self.list_sort,
                        0,
                        limit,
                    ),
                    other => {
                        let folder_id = match other {
                            CurrentView::UnifiedInbox | CurrentView::AccountFolder => {
                                self.selected_folder_id
                            }
                            CurrentView::Sent => DEMO_SENT_ID,
                            CurrentView::Drafts => DEMO_DRAFTS_ID,
                            CurrentView::Archive => DEMO_ARCHIVE_ID,
                            CurrentView::Unread
                            | CurrentView::Starred
                            | CurrentView::Junk
                            | CurrentView::Trash
                            | CurrentView::Snoozed => DEMO_INBOX_ID,
                        };
                        self.demo_store.list_messages_page_with_options(
                            folder_id,
                            &self.search_query,
                            self.quick_filters,
                            self.list_sort,
                            0,
                            limit,
                        )
                    }
                }
            };
            cx.notify();
            return;
        }
        // 本地草稿视图：直接由渲染层从 `self.drafts` 合成，无需 worker 请求。
        if self.current_view == CurrentView::Drafts && !cross_folder_search {
            cx.notify();
            return;
        }
        self.send_page_request(0, limit);
    }

    fn send_page_request(&mut self, offset: usize, limit: usize) {
        let Some(signature) = self.active_list_signature() else {
            return;
        };
        let quick_filters = self.quick_filters;
        let sort = self.list_sort;
        let cross_folder_search =
            !self.search_query.trim().is_empty() && self.search_scope == SearchScope::AllFolders;
        if let Some(ref w) = self.worker {
            self.page_request_generation = self.page_request_generation.wrapping_add(1);
            if self.inflight_page_requests.len() >= 32 {
                self.inflight_page_requests.pop_front();
            }
            self.inflight_page_requests.push_back(PendingPageRequest {
                generation: self.page_request_generation,
                signature,
                offset,
            });
            if cross_folder_search {
                w.send(MailRequest::SearchAllFolders {
                    query: self.search_query.clone(),
                    account_id: self.search_account_id,
                    quick_filters,
                    sort,
                    offset,
                    limit,
                });
                return;
            }
            match self.current_view {
                CurrentView::UnifiedInbox => {
                    w.send(MailRequest::LoadUnifiedInbox {
                        query: self.search_query.clone(),
                        filter: MessageFilter::All,
                        quick_filters,
                        sort,
                        offset,
                        limit,
                    });
                }
                CurrentView::Unread
                | CurrentView::Starred
                | CurrentView::Sent
                | CurrentView::Archive
                | CurrentView::Junk
                | CurrentView::Trash
                | CurrentView::Snoozed => {
                    if let Some(view) = self.current_view.unified() {
                        w.send(MailRequest::LoadUnifiedView {
                            view,
                            query: self.search_query.clone(),
                            filter: MessageFilter::All,
                            quick_filters,
                            sort,
                            offset,
                            limit,
                        });
                    }
                }
                CurrentView::AccountFolder => {
                    w.send(MailRequest::LoadMessagesPage {
                        folder_id: self.selected_folder_id,
                        query: self.search_query.clone(),
                        filter: MessageFilter::All,
                        quick_filters,
                        sort,
                        offset,
                        limit,
                    });
                }
                CurrentView::Drafts => {}
            }
        }
    }

    /// 关联 GPUI 主窗口 HWND 到系统托盘（用于隐藏/恢复主窗口）。
    pub(crate) fn attach_main_hwnd(&self, hwnd: usize) {
        if let Some(ref tray) = self.tray {
            tray.set_main_hwnd(hwnd);
        }
    }

    /// 销毁系统托盘图标（真正退出前调用，避免托盘残留幽灵图标）。
    pub(crate) fn shutdown_tray(&self) {
        if let Some(ref tray) = self.tray {
            tray.shutdown();
        }
    }

    /// 持久化当前窗口尺寸与最大化状态到 `preferences.toml`（顺带写入三栏宽度，
    /// 覆盖拖拽防抖未及落盘的情形，如拖拽后立即关闭 / 隐藏窗口）。
    pub(crate) fn save_window_geometry(&mut self, window: &Window) {
        let geometry_changed = capture_window_geometry(&mut self.prefs, window.window_bounds());
        let layout_changed = self.layout_save_deadline.take().is_some();
        if geometry_changed || layout_changed {
            self.prefs.sidebar_width = Some(self.sidebar_width);
            self.prefs.list_width = Some(self.list_width);
            self.prefs.list_below_height = Some(self.list_below_height);
            self.enqueue_preferences_save();
        }
    }

    /// 顶栏最小化按钮动作：偏好 `minimize_to_tray` 为 true 时隐藏到托盘，否则常规最小化。
    pub(crate) fn minimize_window_or_tray(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        self.save_window_geometry(window);
        if self.prefs.minimize_to_tray {
            if let Some(ref tray) = self.tray {
                if tray.hide_main_window() {
                    return;
                }
            }
        }
        window.minimize_window();
    }

    /// 消费 Windows 系统托盘菜单 / 左键单击事件。
    fn handle_tray_command(&mut self, cmd: TrayCommand, cx: &mut Context<Self>) {
        match cmd {
            TrayCommand::ShowWindow => {
                if let Some(ref tray) = self.tray {
                    tray.show_main_window();
                }
                if self.app_locked {
                    self.lock_input_needs_focus = true;
                    cx.notify();
                }
            }
            TrayCommand::NewCompose => {
                if let Some(ref tray) = self.tray {
                    tray.show_main_window();
                }
                if self.app_locked {
                    self.lock_input_needs_focus = true;
                    cx.notify();
                    return;
                }
                // 本方法运行在 `HylkiApp::update` 内部（托盘轮询任务），此处再
                // `entity.update` 会对同一实体重复租借并 panic，故延后到下一 tick。
                let handle = self.window_handle;
                let entity = cx.entity();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        entity.update(cx, |this, cx| {
                            if this.app_locked {
                                return;
                            }
                            this.active_modal = ActiveModal::None;
                            this.main_view = MainContentView::Mail;
                            this.start_new_compose(window, cx);
                        });
                    });
                });
            }
            TrayCommand::SyncAll => {
                self.refresh_all(cx);
            }
            TrayCommand::LockNow => {
                self.lock_app(cx);
            }
            TrayCommand::SystemLockOrSuspend => {
                if self.prefs.app_lock_on_system_lock {
                    self.lock_app(cx);
                }
            }
            TrayCommand::Quit => {
                self.quit_app(cx);
            }
            TrayCommand::NotificationAction(activation) => {
                self.handle_notification_activation(activation, cx);
            }
        }
    }

    /// 系统通知激活（审计第 16 项）：根据参数里的邮件本地引用重新定位邮件
    /// 并调用已有邮件动作；锁屏拒绝执行，引用失效时反馈。
    fn handle_notification_activation(
        &mut self,
        activation: ToastActivation,
        cx: &mut Context<Self>,
    ) {
        if self.app_locked {
            // 锁屏边界：锁定期间通知动作一律拒绝执行。
            self.push_toast(
                "notify-action-locked",
                ToastKind::Info,
                "应用已锁定，通知操作已忽略",
                None,
                cx,
            );
            return;
        }
        let reference = activation.reference;
        let button = activation.button;
        // 引用有效性：账号仍存在、引用的文件夹仍在，且缓存详情存在并同时匹配 account_id 与 folder_id。
        let folder_path = self
            .folders_by_account
            .get(&reference.account_id)
            .and_then(|folders| folders.iter().find(|f| f.id == reference.folder_id))
            .map(|f| f.path.clone());
        let Some(folder_path) = folder_path else {
            self.push_notification_action_stale_toast(cx);
            return;
        };
        self.spawn_cached_detail_lookup(reference.message_id, cx, move |app, res, cx| {
            if app.app_locked {
                return;
            }
            let cached_detail = res.map(|(detail, _)| detail);
            if !notification_reference_valid(
                &reference,
                &app.accounts,
                true,
                cached_detail.as_ref(),
            ) {
                app.push_notification_action_stale_toast(cx);
                return;
            }
            match button {
                None => app.open_message_from_notification(&reference, &folder_path, cx),
                Some(NotificationButton::MarkRead) => {
                    app.mark_notification_message_read(&reference, &folder_path, cx);
                }
                Some(NotificationButton::Archive) => {
                    app.archive_message(reference.account_id, reference.message_id, cx);
                }
                Some(NotificationButton::Delete) => {
                    app.delete_message(reference.account_id, reference.message_id, cx);
                }
                Some(NotificationButton::Spam) => {
                    app.mark_spam_message(reference.account_id, reference.message_id, cx);
                }
                Some(NotificationButton::Reply) => {
                    app.defer_notification_reply_or_forward(&reference, false, cx);
                }
                Some(NotificationButton::Forward) => {
                    app.defer_notification_reply_or_forward(&reference, true, cx);
                }
            }
        });
    }

    fn push_notification_action_stale_toast(&mut self, cx: &mut Context<Self>) {
        self.push_toast(
            "notify-action-stale",
            ToastKind::Info,
            "通知引用的邮件已移动或失效",
            None,
            cx,
        );
    }

    /// 通知默认点击：前置主窗口并在阅读器中打开引用的邮件（与列表点击同一
    /// `select_message` 路径，不绕过任何业务权限）。
    fn open_message_from_notification(
        &mut self,
        reference: &MailNotificationRef,
        folder_path: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref tray) = self.tray {
            tray.show_main_window();
        }
        self.close_modal(cx);
        self.main_view = MainContentView::Mail;
        self.right_mode = RightPaneMode::Reader;
        // 新信通知对应的邮件在发布时仍未读；即使期间已被读过，
        // 传 unread=true 最多再发一次 SetSeen(true)，无副作用。
        self.select_message(
            reference.account_id,
            reference.message_id,
            reference.uid,
            true,
            folder_path,
            cx,
        );
    }

    /// 通知动作「标记为已读」：复用现有 `MailRequest::SetSeen` 路径。
    fn mark_notification_message_read(
        &mut self,
        reference: &MailNotificationRef,
        folder_path: &str,
        cx: &mut Context<Self>,
    ) {
        self.sync_local_seen_state(reference.message_id, true);
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetSeen {
                    account_id: reference.account_id,
                    folder_path: folder_path.to_string(),
                    message_id: reference.message_id,
                    uid: reference.uid,
                    seen: true,
                });
            }
        }
        self.push_toast(
            "notify-action-done",
            ToastKind::Success,
            "已标记为已读",
            None,
            cx,
        );
        cx.notify();
    }

    /// 通知动作「回复 / 转发」：先打开引用的邮件，正文已缓存时直接进入写信
    /// （复用 `start_reply` / `start_forward`）；未缓存时给出提示，由用户在
    /// 阅读器中完成回复。
    fn defer_notification_reply_or_forward(
        &mut self,
        reference: &MailNotificationRef,
        forward: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref tray) = self.tray {
            tray.show_main_window();
        }
        self.close_modal(cx);
        self.main_view = MainContentView::Mail;
        let folder_path = self
            .folders_by_account
            .get(&reference.account_id)
            .and_then(|folders| folders.iter().find(|f| f.id == reference.folder_id))
            .map(|f| f.path.clone());
        if let Some(folder_path) = folder_path {
            self.select_message(
                reference.account_id,
                reference.message_id,
                reference.uid,
                false,
                &folder_path,
                cx,
            );
        }
        // 本方法运行在 `HylkiApp::update` 内部（托盘轮询任务），写信窗口需要
        // `Window`，故在异步任务中延后执行（与 `TrayCommand::NewCompose` 同一模式）。
        let handle = self.window_handle;
        let entity = cx.entity();
        let message_id = reference.message_id;
        let has_worker = self.worker.is_some();
        let demo_mode = self.demo_mode;
        let mail_dir_switching = self.mail_dir_switching;
        let newest_first = self.prefs.thread_newest_first;
        let data_dir = config::data_dir();
        cx.spawn(async move |_, cx| {
            let cached = if demo_mode || mail_dir_switching || !has_worker {
                None
            } else {
                cx.background_executor()
                    .spawn(async move {
                        Self::load_cached_message_detail_in(&data_dir, message_id, newest_first)
                            .map(|(detail, _)| detail)
                    })
                    .await
            };
            let _ = handle.update(cx, |_, window, cx| {
                let _ = entity.update(cx, |this, cx| {
                    if this.app_locked {
                        return;
                    }
                    this.close_modal(cx);
                    this.main_view = MainContentView::Mail;
                    let detail = this
                        .selected_message
                        .as_ref()
                        .filter(|d| d.id == message_id && !this.selected_message_is_placeholder)
                        .map(|d| (**d).clone())
                        .or(cached);
                    if let Some(detail) = detail {
                        if forward {
                            this.start_forward(&detail, window, cx);
                        } else {
                            this.start_reply(&detail, window, cx);
                        }
                    } else {
                        this.push_toast(
                            "notify-action-reply",
                            ToastKind::Info,
                            "邮件正文尚未加载，请在阅读器中回复",
                            None,
                            cx,
                        );
                    }
                });
            });
        })
        .detach();
    }

    pub(crate) fn has_app_lock_passcode(&self) -> bool {
        self.app_lock_hash.is_some()
    }

    pub(crate) fn app_lock_hash_snapshot(&self) -> Option<String> {
        self.app_lock_hash.clone()
    }

    pub(crate) fn apply_app_lock_hash(
        &mut self,
        new_hash: Option<String>,
        is_initial_setup: bool,
        cx: &mut Context<Self>,
    ) {
        self.app_lock_hash = new_hash;
        if let Some(ref tray) = self.tray {
            tray.set_lock_enabled(self.app_lock_hash.is_some());
        }
        if is_initial_setup && self.app_lock_hash.is_some() {
            self.mutate_preferences(cx, |p| {
                if p.app_lock_idle_minutes == 0 {
                    p.app_lock_idle_minutes = 15;
                }
                if config::normalize_app_lock_background_timeout(&p.app_lock_background_timeout)
                    == "never"
                {
                    p.app_lock_background_timeout = "5".to_string();
                }
                p.app_lock_on_system_lock = true;
            });
        }
        self.lock_tracker.reset_after_unlock(Instant::now());
        self.lock_failed_attempts = 0;
        self.lock_cooldown_until = None;
        if self.app_lock_hash.is_none() {
            self.app_locked = false;
            self.sync_mcp_lock();
            self.lock_error = None;
            self.lock_verifying = false;
            if !self.demo_mode {
                let _ = app_lock::set_lock_persisted_in(&config::data_dir(), false);
            }
        }
        cx.notify();
    }

    fn app_lock_tick(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        if self.app_locked {
            if let Some(until) = self.lock_cooldown_until {
                if now >= until {
                    self.lock_cooldown_until = None;
                    self.lock_error = None;
                }
                cx.notify();
            }
            return;
        }
        if self.app_lock_hash.is_none() {
            return;
        }
        let in_foreground = win_idle::is_current_process_foreground();
        let system_idle = if in_foreground
            || config::normalize_app_lock_background_timeout(
                &self.prefs.app_lock_background_timeout,
            ) == "never"
        {
            win_idle::system_idle_duration()
        } else {
            None
        };
        let settings_dialog_open = self
            .settings_window
            .as_ref()
            .is_some_and(|(_, entity)| entity.read(cx).file_dialog_open);
        let file_dialog_open = self.file_dialog_open || settings_dialog_open;
        let trigger = self.lock_tracker.evaluate(AutoLockTickInput {
            now,
            has_passcode: true,
            is_locked: false,
            in_foreground,
            file_dialog_open,
            system_idle,
            idle_minutes: self.prefs.app_lock_idle_minutes,
            background_policy: BackgroundLockPolicy::from_pref_str(
                &self.prefs.app_lock_background_timeout,
            ),
        });
        if let Some(trigger) = trigger {
            crate::app_log::log(
                "INFO",
                "app_lock",
                &format!(
                    "自动锁定触发: reason={trigger:?}, in_foreground={in_foreground}, idle_minutes={}, bg_timeout={}",
                    self.prefs.app_lock_idle_minutes, self.prefs.app_lock_background_timeout
                ),
            );
            self.lock_app(cx);
        }
    }

    pub(crate) fn lock_app(&mut self, cx: &mut Context<Self>) {
        if self.app_lock_hash.is_none() || self.app_locked {
            return;
        }
        let is_composing = self.right_mode == RightPaneMode::Compose
            || self.compose_split
            || (self.compose_detached && self.compose_window.is_some());
        if is_composing && self.compose_has_unsaved_content(cx) && !self.demo_mode {
            self.cancel_draft_autosave();
            self.save_local_draft(cx);
        }
        if self.compose_detached && self.compose_window.is_some() {
            self.restore_detached_compose_on_unlock = true;
            self.close_compose_window(cx);
        }
        self.pending_popout_message_ids.clear();
        self.popout_sync_patches.clear();
        let popout_handles: Vec<AnyWindowHandle> = self
            .popout_message_windows
            .drain()
            .map(|(_, h)| h)
            .collect();
        if !popout_handles.is_empty() {
            cx.defer(move |cx| {
                for handle in popout_handles {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            });
        }
        if let Some((settings_handle, _)) = self.settings_window.take() {
            self.clear_settings_window_ref();
            cx.defer(move |cx| {
                let _ = settings_handle.update(cx, |_, window, _| window.remove_window());
            });
        } else {
            self.settings_window_opening = false;
        }

        self.app_locked = true;
        self.sync_mcp_lock();
        crate::app_log::log("INFO", "app_lock", "应用已进入锁定状态");
        if !self.demo_mode {
            if let Err(err) = app_lock::set_lock_persisted_in(&config::data_dir(), true) {
                crate::app_log::log("WARN", "app_lock", &err);
            }
        }
        self.lock_error = None;
        self.lock_verifying = false;
        self.lock_input_needs_focus = true;
        self.active_modal = ActiveModal::None;
        self.palette = None;
        self.palette_sub = None;
        self.sidebar_peek_open = false;
        self.main_menu_open = false;
        self.list_filter_open = false;
        self.row_menu_entity_id = None;
        self.row_menu_sub = None;
        self.popup_occlusion_sources.clear();
        self.reader_popup_open = false;
        self.reader_translation = None;
        self.reader_translation_generation = self.reader_translation_generation.wrapping_add(1);
        self.lock_tracker.reset_after_unlock(Instant::now());

        #[cfg(windows)]
        {
            if let Some(ref host) = self.reader_webview {
                host.set_popup_open(false, false);
                host.set_visible(false);
                host.try_suspend();
            }
            if let Some((_, ref host)) = self.compose_preview_webview {
                host.set_popup_open(false, false);
                host.set_visible(false);
                host.try_suspend();
            }
        }

        let handle = self.window_handle;
        let input = self.lock_passcode_input.clone();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                input.update(cx, |s, cx| s.set_value("", window, cx));
            });
        });
        cx.notify();
    }

    pub(crate) fn submit_unlock_passcode(&mut self, cx: &mut Context<Self>) {
        if !self.app_locked || self.lock_verifying {
            return;
        }
        let now = Instant::now();
        if let Some(until) = self.lock_cooldown_until {
            if until > now {
                let d = until.saturating_duration_since(now);
                let secs = d
                    .as_secs()
                    .saturating_add(if d.subsec_nanos() > 0 { 1 } else { 0 });
                self.lock_error = Some(SharedString::from(format!(
                    "密码错误次数过多，请 {secs} 秒后再试"
                )));
                cx.notify();
                return;
            }
            self.lock_cooldown_until = None;
        }
        let passcode = self.lock_passcode_input.read(cx).value().to_string();
        if passcode.is_empty() {
            self.lock_error = Some(SharedString::from("请输入锁屏密码"));
            self.lock_input_needs_focus = true;
            cx.notify();
            return;
        }
        let Some(stored_hash) = self.app_lock_hash.clone() else {
            self.app_locked = false;
            self.sync_mcp_lock();
            self.lock_error = None;
            cx.notify();
            return;
        };
        self.lock_verifying = true;
        self.lock_error = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let matched = cx
                .background_executor()
                .spawn(async move { app_lock::verify_passcode(&passcode, &stored_hash) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.lock_verifying = false;
                if !app.app_locked {
                    return;
                }
                let handle = app.window_handle;
                let input = app.lock_passcode_input.clone();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        input.update(cx, |s, cx| s.set_value("", window, cx));
                    });
                });
                if matched {
                    app.app_locked = false;
                    app.sync_mcp_lock();
                    if !app.demo_mode {
                        if let Err(err) =
                            app_lock::set_lock_persisted_in(&config::data_dir(), false)
                        {
                            crate::app_log::log("WARN", "app_lock", &err);
                        }
                    }
                    app.lock_failed_attempts = 0;
                    app.lock_cooldown_until = None;
                    app.lock_error = None;
                    app.lock_tracker.reset_after_unlock(Instant::now());
                    if std::mem::take(&mut app.restore_detached_compose_on_unlock) {
                        app.pop_out_compose(cx);
                    }
                } else {
                    app.lock_failed_attempts = app.lock_failed_attempts.saturating_add(1);
                    let cooldown = app_lock::unlock_cooldown_secs(app.lock_failed_attempts);
                    if cooldown > 0 {
                        app.lock_cooldown_until =
                            Some(Instant::now() + Duration::from_secs(cooldown));
                        app.lock_error = Some(SharedString::from(format!(
                            "密码错误次数过多，请 {cooldown} 秒后再试"
                        )));
                    } else {
                        app.lock_error = Some(SharedString::from("锁屏密码错误，请重新输入"));
                    }
                    app.lock_input_needs_focus = true;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 彻底退出应用（菜单「退出 Hylki」或托盘右键「退出 Hylki」入口）。
    pub(crate) fn quit_app(&mut self, cx: &mut Context<Self>) {
        let mut bounds_snapshot = None;
        let _ = self.window_handle.update(cx, |_, window, _| {
            bounds_snapshot = Some(window.window_bounds());
        });
        if let Some(wb) = bounds_snapshot {
            if capture_window_geometry(&mut self.prefs, wb) {
                self.enqueue_preferences_save();
            }
        }
        // L-2：退出前把未及防抖落盘的三栏宽度一并写入，并刷盘待写队列。
        if self.layout_save_deadline.take().is_some() {
            self.persist_layout_prefs();
        }
        self.prefs_saver.flush();
        self.quitting = true;
        if let Some(failed) = self
            .pending_sends
            .iter()
            .find(|p| p.enqueue_failed.is_some())
        {
            let token = failed.token;
            self.quitting = false;
            self.update.cancel_install();
            self.push_recovery_toast(
                format!("quit-blocked-failed-{token}"),
                ToastKind::Warning,
                "尚有未保存成功的邮件，请先恢复或放弃后再退出",
                None,
                Some(ToastAction {
                    label: "恢复编辑".into(),
                    primary: true,
                    kind: ToastActionKind::RecoverCompose,
                }),
                cx,
            );
            cx.notify();
            return;
        }
        if !self.demo_mode && self.pending_sends.iter().any(|p| p.outbox_id.is_none()) {
            self.status_line = SharedString::from("正在保存待发送邮件，完成后退出…");
            cx.notify();
            return;
        }
        if self.pending_sends.iter().any(|p| p.undo_requested) {
            self.status_line = SharedString::from("正在完成撤销，然后退出…");
            cx.notify();
            return;
        }
        if self.quit_preparing {
            return;
        }
        if let Some(ref worker) = self.worker {
            // 退出前确保持久化已排队状态，但保留每条记录既有的 `send_at`（撤销窗口与定时发送均不强制提前）。
            if let Err(err) = worker.prepare_quit_now() {
                if !self.pending_sends.is_empty() {
                    self.quitting = false;
                    self.update.cancel_install();
                    self.push_toast(
                        "quit-prepare-failed",
                        ToastKind::Error,
                        format!("退出前保存发件队列失败：{err}"),
                        None,
                        cx,
                    );
                    cx.notify();
                    return;
                }
            }
        }
        if let Some((info, bytes)) = self.update.pending_install.take() {
            if let Err(error) = kitemail_mail_core::update::install(&info, &bytes) {
                self.quitting = false;
                self.update.downloading = false;
                self.update.status = None;
                self.update.error = Some(SharedString::from(error));
                cx.notify();
                return;
            }
        }
        // 审计第 21 项：退出时在后台线程关闭 MCP 命名管道监听并清理连接，避免阻塞 UI。
        if let Some(srv) = self.mcp.take() {
            std::thread::spawn(move || {
                srv.shutdown();
            });
        }
        self.shutdown_tray();
        cx.quit();
    }

    /// 切换左栏统一导航视图（收件箱 / 星标 / 已发送 / 草稿 / 归档）。
    pub(crate) fn select_unified_view(&mut self, view: CurrentView, cx: &mut Context<Self>) {
        // P3：浮层侧栏里点选统一视图即导航完成，收起浮层。
        self.close_sidebar_peek();
        // 路由切换时收起主菜单与排序筛选弹层并重算让位态，同时清除智能文件夹激活状态。
        self.main_menu_open = false;
        self.list_filter_open = false;
        self.sync_reader_popup_occlusion();
        self.active_smart_folder_id = None;
        self.search_account_id = None;
        self.current_view = view;
        // 视图切换后先解析该视图的有效排序（覆盖 → 默认），再重载列表。
        self.resolve_list_sort_for_current_view();
        self.reset_list_pagination();
        self.clear_selected_message();
        self.pending_mark_thread_seen = None;
        self.expanded_threads.clear();
        self.thread_children_cache.clear();
        self.right_mode = RightPaneMode::Reader;
        self.main_view = MainContentView::Mail;
        if self.demo_mode {
            // 演示模式下统一视图映射到对应的演示文件夹。
            self.selected_folder_id = match view {
                CurrentView::UnifiedInbox
                | CurrentView::Unread
                | CurrentView::Starred
                | CurrentView::Junk
                | CurrentView::Trash
                | CurrentView::Snoozed => DEMO_INBOX_ID,
                CurrentView::Sent => DEMO_SENT_ID,
                CurrentView::Drafts => DEMO_DRAFTS_ID,
                CurrentView::Archive => DEMO_ARCHIVE_ID,
                CurrentView::AccountFolder => self.selected_folder_id,
            };
        }
        self.remember_last_location(None);
        self.reload_current_page(cx);
        if !self.demo_mode && !self.mail_dir_switching {
            if let Some(ref w) = self.worker {
                match view {
                    CurrentView::UnifiedInbox => {
                        w.send(MailRequest::SyncUnifiedView { view: None });
                    }
                    CurrentView::Sent
                    | CurrentView::Trash
                    | CurrentView::Junk
                    | CurrentView::Archive
                    | CurrentView::Unread => {
                        if let Some(unified) = view.unified() {
                            w.send(MailRequest::SyncUnifiedView {
                                view: Some(unified),
                            });
                        }
                    }
                    CurrentView::Drafts
                    | CurrentView::Starred
                    | CurrentView::Snoozed
                    | CurrentView::AccountFolder => {}
                }
            }
        }
        cx.notify();
    }

    /// WP-07 侧边栏快捷入口（筛选文件夹 / 智能文件夹 / 标签）：
    /// 写入搜索词并切到全部文件夹搜索，立即刷新列表。
    ///
    /// `smart_folder_id` / `account_id` 仅在点击智能文件夹时传入：
    /// 记录激活的文件夹 ID（侧栏选中态按 ID 比较）与绑定的账号作用域
    /// （跨文件夹搜索只覆盖该账号）；其他入口传 `None` 以清除残留状态。
    pub(crate) fn apply_sidebar_query_shortcut(
        &mut self,
        query: String,
        smart_folder_id: Option<u32>,
        account_id: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_sidebar_peek();
        self.main_view = MainContentView::Mail;
        self.right_mode = RightPaneMode::Reader;
        self.current_view = CurrentView::UnifiedInbox;
        self.resolve_list_sort_for_current_view();
        self.search_scope = SearchScope::AllFolders;
        self.search_query = query.clone();
        self.active_smart_folder_id = smart_folder_id;
        self.search_account_id = account_id;
        self.search_input
            .update(cx, |s, cx| s.set_value(query, window, cx));
        self.reset_list_pagination();
        self.clear_selected_message();
        self.pending_mark_thread_seen = None;
        self.expanded_threads.clear();
        self.thread_children_cache.clear();
        self.reload_current_page(cx);
        cx.notify();
    }

    /// 打开智能文件夹：按已保存配置解析绑定账号作用域后进入其搜索视图。
    ///
    /// 绑定账号不存在或已停用时不回退为全部账号，而是弹 toast 提示用户重新绑定。
    pub(crate) fn open_smart_folder(
        &mut self,
        folder_id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sf) = self
            .prefs
            .smart_folders
            .iter()
            .find(|sf| sf.id == folder_id)
        else {
            return;
        };
        let name = sf.name.clone();
        let scope = resolve_smart_folder_account(&sf.account_email, &self.accounts);
        let account_id = match scope {
            SmartAccountScope::All => None,
            SmartAccountScope::Account(id) => Some(id),
            SmartAccountScope::Missing => {
                self.push_settings_or_main_toast(
                    format!("smart-folder-missing-account-{folder_id}"),
                    ToastKind::Warning,
                    format!("智能文件夹「{name}」绑定的账号不存在或已停用，请重新选择绑定账号"),
                    None,
                    cx,
                );
                return;
            }
        };
        self.apply_sidebar_query_shortcut(sf.query.clone(), Some(sf.id), account_id, window, cx);
    }

    /// 搜索输入框内容变化时同步智能文件夹作用域：
    /// 若激活的智能文件夹查询表达式已不再等于当前搜索词（用户手动编辑了搜索框），
    /// 则清除激活文件夹 ID 与绑定账号作用域，避免普通搜索沿用旧作用域。
    /// 智能文件夹点击路径 `set_value` 写入的就是该文件夹的 query，状态得以保留。
    fn sync_smart_folder_scope_with_query(&mut self) {
        let Some(id) = self.active_smart_folder_id else {
            return;
        };
        let Some(sf) = self.prefs.smart_folders.iter().find(|sf| sf.id == id) else {
            self.active_smart_folder_id = None;
            self.search_account_id = None;
            return;
        };
        if sf.query.trim() != self.search_query.trim() {
            self.active_smart_folder_id = None;
            self.search_account_id = None;
        }
    }

    /// WP-07 侧边栏右键「新建子文件夹…」。
    pub(crate) fn begin_create_subfolder(
        &mut self,
        account_id: u32,
        parent_path: String,
        delimiter: char,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.folder_action_error = None;
        self.folder_action_busy = false;
        self.folder_action = Some(FolderActionPrompt::CreateSubfolder {
            account_id,
            parent_path,
            delimiter,
        });
        self.folder_action_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// WP-07 侧边栏右键「重命名…」。
    pub(crate) fn begin_rename_folder(
        &mut self,
        account_id: u32,
        folder_id: u32,
        old_path: String,
        current_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.folder_action_error = None;
        self.folder_action_busy = false;
        self.folder_action = Some(FolderActionPrompt::RenameFolder {
            account_id,
            folder_id,
            old_path,
            current_name: current_name.clone(),
        });
        self.folder_action_input.update(cx, |s, cx| {
            s.set_value(current_name, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// WP-07 侧边栏右键「删除…」。
    pub(crate) fn begin_delete_folder(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        folder_name: String,
        cx: &mut Context<Self>,
    ) {
        self.folder_action_error = None;
        self.folder_action_busy = false;
        self.folder_action = Some(FolderActionPrompt::DeleteFolder {
            account_id,
            folder_id,
            folder_path,
            folder_name,
        });
        cx.notify();
    }

    pub(crate) fn cancel_folder_action(&mut self, cx: &mut Context<Self>) {
        self.folder_action = None;
        self.folder_action_error = None;
        self.folder_action_busy = false;
        cx.notify();
    }

    pub(crate) fn confirm_folder_action(&mut self, cx: &mut Context<Self>) {
        let Some(action) = self.folder_action.clone() else {
            return;
        };
        if self.folder_action_busy {
            return;
        }
        let input_val = self.folder_action_input.read(cx).value().trim().to_string();
        match &action {
            FolderActionPrompt::CreateSubfolder { .. } if input_val.is_empty() => {
                self.folder_action_error = Some(SharedString::from("请输入新文件夹名称"));
                cx.notify();
                return;
            }
            FolderActionPrompt::RenameFolder { current_name, .. } if input_val.is_empty() => {
                self.folder_action_error = Some(SharedString::from("文件夹名称不能为空"));
                cx.notify();
                return;
            }
            FolderActionPrompt::RenameFolder { current_name, .. } if input_val == *current_name => {
                self.folder_action_error = Some(SharedString::from("新名称与当前名称相同"));
                cx.notify();
                return;
            }
            _ => {}
        }
        if self.demo_mode {
            self.folder_action = None;
            self.folder_action_error = None;
            self.push_toast(
                "demo-folder-op",
                ToastKind::Info,
                "演示模式下不支持修改服务器文件夹",
                None,
                cx,
            );
            return;
        }
        let Some(ref w) = self.worker else {
            self.folder_action_error = Some(SharedString::from("邮件后台线程不可用"));
            cx.notify();
            return;
        };
        let req = match action {
            FolderActionPrompt::CreateSubfolder {
                account_id,
                parent_path,
                delimiter,
            } => {
                let folder_path = if parent_path.is_empty() {
                    input_val
                } else {
                    format!("{parent_path}{delimiter}{input_val}")
                };
                MailRequest::CreateFolder {
                    account_id,
                    folder_path,
                }
            }
            FolderActionPrompt::RenameFolder {
                account_id,
                folder_id,
                old_path,
                ..
            } => MailRequest::RenameFolder {
                account_id,
                folder_id,
                old_path,
                new_name: input_val,
            },
            FolderActionPrompt::DeleteFolder {
                account_id,
                folder_id,
                folder_path,
                ..
            } => MailRequest::DeleteFolder {
                account_id,
                folder_id,
                folder_path,
            },
        };
        match w.send_checked(req) {
            Ok(()) => {
                self.folder_action_error = None;
                self.folder_action_busy = true;
            }
            Err(err) => {
                self.folder_action_error = Some(SharedString::from(err));
            }
        }
        cx.notify();
    }

    pub(crate) fn select_folder(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        // P3：浮层侧栏里点选文件夹即导航完成，收起浮层。
        self.close_sidebar_peek();
        // 路由切换时收起主菜单与排序筛选弹层并重算让位态，同时清除智能文件夹激活状态。
        self.main_menu_open = false;
        self.list_filter_open = false;
        self.sync_reader_popup_occlusion();
        self.active_smart_folder_id = None;
        self.search_account_id = None;
        self.selected_folder_id = folder_id;
        self.current_view = CurrentView::AccountFolder;
        // 视图切换后先解析该视图的有效排序（覆盖 → 默认），再重载列表。
        self.resolve_list_sort_for_current_view();
        self.reset_list_pagination();
        self.clear_selected_message();
        self.pending_mark_thread_seen = None;
        self.expanded_threads.clear();
        self.thread_children_cache.clear();
        self.right_mode = RightPaneMode::Reader;
        self.main_view = MainContentView::Mail;

        if self.demo_mode {
            self.current_page = self.demo_store.list_messages_page_with_options(
                folder_id,
                &self.search_query,
                self.quick_filters,
                self.list_sort,
                0,
                self.prefs.page_size,
            );
            let first_detail = self
                .current_page
                .items
                .first()
                .and_then(|m| self.demo_message_detail(m.id));
            if let Some(d) = first_detail {
                self.set_selected_message(d);
            } else {
                self.clear_selected_message();
            }
            cx.notify();
            return;
        }

        self.remember_last_location(Some(account_id));
        self.reload_current_page(cx);
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SyncFolder {
                account_id,
                folder_id,
                folder_path,
                user_initiated: true,
            });
        }
        cx.notify();
    }

    /// 在后台线程打开只读缓存库读取单封邮件详情，避免捕获非 `Send` 的 `MailWorkerHandle`。
    fn load_cached_message_detail_in(
        data_dir: &std::path::Path,
        message_id: u32,
        newest_first: bool,
    ) -> Option<(MessageDetail, bool)> {
        if !config::global_db_in(data_dir).exists() {
            return None;
        }
        let store =
            kitemail_mail_core::cache::CacheStore::open_for_data_dir_read_only(data_dir).ok()?;
        match store.get_message_detail_ordered(message_id, newest_first) {
            Ok(Some((detail, _uid, body_loaded))) => Some((detail, body_loaded)),
            _ => None,
        }
    }

    /// 在后台线程读取本地已缓存邮件详情（绝不在 UI 主线程同步访问 SQLite）。
    fn spawn_cached_detail_lookup(
        &self,
        message_id: u32,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Option<(MessageDetail, bool)>, &mut Context<Self>) + 'static,
    ) {
        if self.demo_mode || self.mail_dir_switching || self.worker.is_none() {
            return;
        }
        let newest_first = self.prefs.thread_newest_first;
        let data_dir = config::data_dir();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    Self::load_cached_message_detail_in(&data_dir, message_id, newest_first)
                })
                .await;
            let _ = this.update(cx, |app, cx| on_done(app, res, cx));
        })
        .detach();
    }

    /// 异步尝试命中本地缓存详情；命中完整正文则立即渲染，否则向 worker 请求正文。
    #[allow(clippy::too_many_arguments)]
    fn load_message_detail_for_reader(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        mark_now: bool,
        folder_path: &str,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        self.show_message_loading(message_id);
        let folder_path_owned = folder_path.to_string();
        if self.worker.is_none() || self.demo_mode {
            return;
        }
        let skip_disk = self.mail_dir_switching;
        let newest_first = self.prefs.thread_newest_first;
        let data_dir = config::data_dir();
        cx.spawn(async move |this, cx| {
            let res = if skip_disk {
                None
            } else {
                cx.background_executor()
                    .spawn(async move {
                        Self::load_cached_message_detail_in(&data_dir, message_id, newest_first)
                    })
                    .await
            };
            let _ = this.update(cx, |app, cx| {
                if app.read_mark_generation != generation
                    || !app
                        .selected_message
                        .as_ref()
                        .is_some_and(|m| m.id == message_id)
                {
                    return;
                }
                let is_collapsed_head = app.is_collapsed_thread_head(message_id);
                if let Some((detail, true)) = res {
                    let detail = Arc::new(detail);
                    app.set_selected_message(Arc::clone(&detail));
                    if mark_now {
                        app.mark_message_seen_now(account_id, message_id, uid, &folder_path_owned);
                        if is_collapsed_head {
                            app.mark_thread_same_folder_unread_seen(&detail);
                        }
                    }
                    if app.pending_popout_message_ids.remove(&message_id) && !app.app_locked {
                        app.pop_out_message_window(detail, cx);
                    }
                    cx.notify();
                } else {
                    app.request_message_detail(
                        account_id,
                        message_id,
                        uid,
                        mark_now,
                        &folder_path_owned,
                    );
                    if mark_now && is_collapsed_head {
                        if let Some((cached_meta, _)) = res {
                            app.mark_thread_same_folder_unread_seen(&cached_meta);
                        } else {
                            app.pending_mark_thread_seen = Some(message_id);
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(windows)]
    pub(crate) fn ensure_reader_webview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<std::rc::Rc<crate::webview_host::WebViewHost>> {
        if let Some(host) = &self.reader_webview {
            return Some(host.clone());
        }
        let host = crate::webview_host::WebViewHost::for_window(window, Some(window.to_async(cx)))?;
        let (tx, mut rx) = futures::channel::mpsc::channel::<()>(16);
        host.set_notifier(tx);
        host.set_svg_renderer(cx.svg_renderer());
        let host = std::rc::Rc::new(host);
        self.reader_webview = Some(host.clone());
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            let mut previous = None;
            while rx.next().await.is_some() {
                if this
                    .update(cx, |this, cx| {
                        let Some(host) = this.reader_webview.clone() else {
                            return;
                        };
                        if let (Some(detail), Some((msg_id, offset))) =
                            (this.selected_message.as_ref(), host.last_scroll_anchor())
                        {
                            if this.reader_webview_is_thread
                                && detail.thread_messages.iter().any(|m| m.id == msg_id)
                            {
                                this.reader_thread_scroll_anchor =
                                    Some((detail.id, msg_id, offset));
                            }
                        }
                        let status = Some((host.load_status(), host.popup_settled()));
                        if status != previous {
                            previous = status;
                            cx.notify();
                        }
                        if this.active_modal == ActiveModal::None
                            && !this.reader_find_open
                            && !this.reader_popup_open
                        {
                            for link in host.take_links() {
                                this.open_mail_link(&link, cx);
                            }
                            for action in host.take_actions() {
                                this.handle_thread_webview_action(action, cx);
                            }
                        } else {
                            let _ = host.take_links();
                            let _ = host.take_actions();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Some(host)
    }

    #[cfg(windows)]
    fn handle_thread_webview_action(
        &mut self,
        action: crate::webview_host::WebViewAction,
        cx: &mut Context<Self>,
    ) {
        use crate::webview_host::WebViewAction;

        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        if detail.thread_messages.len() <= 1 {
            return;
        }
        let find_tm = |id: u32| detail.thread_messages.iter().find(|m| m.id == id);

        match action {
            WebViewAction::CardFold { msg_id, collapsed } => {
                if find_tm(msg_id).is_none() {
                    return;
                }
                if collapsed {
                    self.collapsed_thread_cards.insert(msg_id);
                } else {
                    self.collapsed_thread_cards.remove(&msg_id);
                }
                self.reader_thread_synced_folds = Some(sorted_thread_collapsed_ids(
                    &detail,
                    &self.collapsed_thread_cards,
                ));
                cx.notify();
            }
            WebViewAction::CardReply(msg_id)
            | WebViewAction::CardReplyAll(msg_id)
            | WebViewAction::CardForward(msg_id) => {
                let Some(tm) = find_tm(msg_id) else {
                    return;
                };
                let card_detail = build_thread_card_detail(&detail, tm);
                let entity = cx.entity();
                let handle = self.window_handle;
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        let _ = entity.update(cx, |app, cx| match action {
                            WebViewAction::CardReply(_) => {
                                app.start_reply(&card_detail, window, cx);
                            }
                            WebViewAction::CardReplyAll(_) => {
                                app.start_reply_all(&card_detail, window, cx);
                            }
                            WebViewAction::CardForward(_) => {
                                app.start_forward(&card_detail, window, cx);
                            }
                            _ => {}
                        });
                    });
                });
            }
            WebViewAction::CardMarkUnread(msg_id) => {
                let Some(tm) = find_tm(msg_id) else {
                    return;
                };
                let uid = if tm.uid > 0 { tm.uid } else { detail.uid };
                let folder_path = if tm.folder_path.is_empty() {
                    detail.folder_path.clone()
                } else {
                    tm.folder_path.clone()
                };
                self.set_row_seen(detail.account_id, tm.id, uid, folder_path, false, cx);
            }
            WebViewAction::CardToggleFlag(msg_id) => {
                let Some(tm) = find_tm(msg_id) else {
                    return;
                };
                let uid = if tm.uid > 0 { tm.uid } else { detail.uid };
                let folder_path = if tm.folder_path.is_empty() {
                    detail.folder_path.clone()
                } else {
                    tm.folder_path.clone()
                };
                self.set_row_flagged(detail.account_id, tm.id, uid, folder_path, !tm.flagged, cx);
            }
            WebViewAction::CardArchive(msg_id) => {
                if find_tm(msg_id).is_some() {
                    self.archive_message(detail.account_id, msg_id, cx);
                }
            }
            WebViewAction::CardDelete(msg_id) => {
                if find_tm(msg_id).is_some() {
                    self.delete_message(detail.account_id, msg_id, cx);
                }
            }
            WebViewAction::CardExportEml(msg_id) => {
                let Some(tm) = find_tm(msg_id) else {
                    return;
                };
                let uid = if tm.uid > 0 { tm.uid } else { detail.uid };
                let folder_path = if tm.folder_path.is_empty() {
                    detail.folder_path.clone()
                } else {
                    tm.folder_path.clone()
                };
                self.request_export_eml(detail.account_id, tm.id, uid, folder_path, cx);
            }
            WebViewAction::CardCopyBody(msg_id) => {
                let Some(tm) = find_tm(msg_id) else {
                    return;
                };
                self.copy_text_to_clipboard(tm.body_text.clone(), cx);
            }
            WebViewAction::CardToggleRaw(msg_id) => {
                if find_tm(msg_id).is_some() {
                    self.toggle_raw_source(msg_id, cx);
                }
            }
            WebViewAction::CardUnsubscribe(msg_id) => {
                if msg_id == detail.id {
                    if let Some(url) = detail.unsubscribe_url.clone() {
                        self.trigger_unsubscribe(&url, detail.unsubscribe_one_click, cx);
                    }
                }
            }
            WebViewAction::CardAllowRemote(msg_id) => {
                if find_tm(msg_id).is_some() {
                    self.allow_remote_images_for(msg_id, cx);
                }
            }
            WebViewAction::CardLoadBody(msg_id) => {
                if find_tm(msg_id).is_some() {
                    if let Some(ref w) = self.worker {
                        w.send(MailRequest::LoadMessageBody {
                            account_id: detail.account_id,
                            message_id: msg_id,
                        });
                        cx.notify();
                    }
                }
            }
            WebViewAction::CardSaveAttachment(att_id) => {
                if let Some(att) = detail
                    .thread_messages
                    .iter()
                    .flat_map(|m| m.attachments.iter())
                    .find(|a| a.id == att_id)
                {
                    let filename = att.filename.clone();
                    self.save_attachment(att_id, &filename, cx);
                }
            }
            WebViewAction::CardSaveAllAttachments(msg_id) => {
                if let Some(tm) = find_tm(msg_id) {
                    let ids: Vec<u32> = tm.attachments.iter().map(|a| a.id).collect();
                    self.save_all_attachments(ids, cx);
                }
            }
            WebViewAction::CardIcsReply { msg_id, status } => {
                if let Some(tm) = find_tm(msg_id) {
                    if tm.body_text.contains("BEGIN:VCALENDAR") {
                        if let Some(inv) = kitemail_mail_core::invite::parse(&tm.body_text) {
                            let account_id = detail.account_id;
                            self.reply_to_calendar_invite(account_id, msg_id, &inv, &status, cx);
                        } else {
                            self.push_toast(
                                "ics-reply-unparsed",
                                ToastKind::Warning,
                                "无法解析此日程邀请内容，请保存附件后在日历应用中处理",
                                None,
                                cx,
                            );
                        }
                    } else {
                        self.push_toast(
                            "ics-reply-unparsed",
                            ToastKind::Warning,
                            "当前邮件正文中未包含可解析的日历邀请",
                            None,
                            cx,
                        );
                    }
                }
            }
            WebViewAction::CardMdn { msg_id, send } => {
                // WebView 卡片的「发送回执 / 不发送」与原生卡片走同一入口。
                if find_tm(msg_id).is_some() {
                    let account_id = detail.account_id;
                    self.answer_read_receipt(account_id, msg_id, send, false, cx);
                }
            }
            WebViewAction::ScrollAnchor { .. } => {}
        }
    }

    pub(crate) fn select_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        unread: bool,
        folder_path: &str,
        cx: &mut Context<Self>,
    ) {
        // P3：选中邮件即导航完成，收起浮层侧栏（浮层打开时列表仍可点选）。
        self.close_sidebar_peek();
        self.right_mode = RightPaneMode::Reader;
        self.pending_mark_thread_seen = None;
        self.read_mark_generation = self.read_mark_generation.wrapping_add(1);
        let gen = self.read_mark_generation;

        // L-6：阅读器关闭时点击邮件仅选中不展示（对齐原版 select_without_reader 语义），
        // 轻量 Toast 提示如何重新打开；正文仍拉取以支撑回复 / 复制等动作，但不自动标已读。
        let reader_hidden = self.reader_position == ReaderPosition::Hidden;
        if reader_hidden {
            self.push_toast(
                "reader-hidden-hint",
                ToastKind::Info,
                "阅读器已关闭：按 Ctrl+Alt+1 重新打开",
                None,
                cx,
            );
        }

        let mark_mode = self.prefs.read_mark_mode.as_str();
        let should_mark_now = unread && !reader_hidden && mark_mode == "shown";
        let should_mark_delay = unread && !reader_hidden && mark_mode == "delay";

        if self.demo_mode {
            if let Some(detail) = self.demo_message_detail(message_id) {
                self.set_selected_message(detail);
            } else {
                self.clear_selected_message();
            }
            if should_mark_now {
                self.mark_message_seen_now(account_id, message_id, uid, folder_path);
            } else if should_mark_delay {
                self.schedule_delayed_read_mark(
                    gen,
                    account_id,
                    message_id,
                    uid,
                    folder_path.to_string(),
                    cx,
                );
            }
            cx.notify();
            return;
        }
        self.load_message_detail_for_reader(
            account_id,
            message_id,
            uid,
            should_mark_now,
            folder_path,
            gen,
            cx,
        );
        if should_mark_delay {
            self.schedule_delayed_read_mark(
                gen,
                account_id,
                message_id,
                uid,
                folder_path.to_string(),
                cx,
            );
        }
        cx.notify();
    }

    fn schedule_delayed_read_mark(
        &self,
        generation: u64,
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |app, cx| {
                if app.read_mark_generation == generation
                    && app
                        .selected_message
                        .as_ref()
                        .is_some_and(|m| m.id == message_id)
                {
                    app.mark_message_seen_now(account_id, message_id, uid, &folder_path);
                    if app.is_collapsed_thread_head(message_id) {
                        if let Some(detail) = app
                            .selected_message
                            .as_ref()
                            .filter(|m| m.id == message_id && !app.selected_message_is_placeholder)
                            .cloned()
                        {
                            app.mark_thread_same_folder_unread_seen(&detail);
                        } else {
                            app.pending_mark_thread_seen = Some(message_id);
                            app.spawn_cached_detail_lookup(message_id, cx, move |app, res, cx| {
                                if app.read_mark_generation == generation {
                                    if let Some((cached_meta, _)) = res {
                                        app.pending_mark_thread_seen = None;
                                        app.mark_thread_same_folder_unread_seen(&cached_meta);
                                        cx.notify();
                                    }
                                }
                            });
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn current_list_collapses_threads(&self) -> bool {
        if self.demo_mode {
            return false;
        }
        if !self.search_query.trim().is_empty() && self.search_scope == SearchScope::AllFolders {
            return false;
        }
        match self.current_view {
            CurrentView::UnifiedInbox => true,
            CurrentView::AccountFolder => self
                .folders_by_account
                .values()
                .flatten()
                .find(|f| f.id == self.selected_folder_id)
                .is_some_and(|f| is_inbox_folder(&f.name, &f.path)),
            CurrentView::Unread
            | CurrentView::Starred
            | CurrentView::Sent
            | CurrentView::Drafts
            | CurrentView::Archive
            | CurrentView::Junk
            | CurrentView::Trash
            | CurrentView::Snoozed => false,
        }
    }

    pub(crate) fn is_collapsed_thread_head(&self, message_id: u32) -> bool {
        self.current_list_collapses_threads()
            && !self.expanded_threads.contains(&message_id)
            && self
                .current_page
                .items
                .iter()
                .any(|m| m.id == message_id && m.thread_count > 1)
    }

    fn mark_thread_same_folder_unread_seen(&mut self, detail: &MessageDetail) {
        for (tm_id, tm_uid, tm_folder_path) in collect_same_folder_unread_thread_targets(detail) {
            self.mark_message_seen_now(detail.account_id, tm_id, tm_uid, &tm_folder_path);
        }
    }

    fn find_list_summary(&self, message_id: u32) -> Option<&MessageSummary> {
        self.current_page
            .items
            .iter()
            .find(|m| m.id == message_id)
            .or_else(|| {
                self.thread_children_cache
                    .values()
                    .flatten()
                    .find(|m| m.id == message_id)
            })
    }

    fn sync_local_seen_state(&mut self, message_id: u32, seen: bool) {
        if self.popout_message_windows.contains_key(&message_id) {
            self.popout_sync_patches
                .entry(message_id)
                .or_default()
                .unread = Some(!seen);
        }
        for item in &mut self.current_page.items {
            if item.id == message_id {
                item.unread = !seen;
            }
        }
        for children in self.thread_children_cache.values_mut() {
            for child in children {
                if child.id == message_id {
                    child.unread = !seen;
                }
            }
        }
        if let Some(sel_arc) = self.selected_message.as_mut() {
            if sel_arc.thread_messages.iter().any(|tm| tm.id == message_id) {
                let sel = Arc::make_mut(sel_arc);
                for tm in &mut sel.thread_messages {
                    if tm.id == message_id {
                        tm.unread = !seen;
                    }
                }
            }
        }
    }

    fn sync_local_flagged_state(&mut self, message_id: u32, flagged: bool) {
        if self.popout_message_windows.contains_key(&message_id) {
            self.popout_sync_patches
                .entry(message_id)
                .or_default()
                .flagged = Some(flagged);
        }
        for item in &mut self.current_page.items {
            if item.id == message_id {
                item.flagged = flagged;
            }
        }
        for children in self.thread_children_cache.values_mut() {
            for child in children {
                if child.id == message_id {
                    child.flagged = flagged;
                }
            }
        }
        if let Some(sel_arc) = self.selected_message.as_mut() {
            if sel_arc.id == message_id
                || sel_arc.thread_messages.iter().any(|tm| tm.id == message_id)
            {
                let sel = Arc::make_mut(sel_arc);
                if sel.id == message_id {
                    sel.flagged = flagged;
                }
                for tm in &mut sel.thread_messages {
                    if tm.id == message_id {
                        tm.flagged = flagged;
                    }
                }
            }
        }
    }

    fn mark_message_seen_now(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: &str,
    ) {
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetSeen {
                    account_id,
                    folder_path: folder_path.to_string(),
                    message_id,
                    uid,
                    seen: true,
                });
            }
        }
        self.sync_local_seen_state(message_id, true);
    }

    fn request_message_detail(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        mark_seen: bool,
        folder_path: &str,
    ) {
        if let Some(ref w) = self.worker {
            self.pending_body_message_id = Some(message_id);
            w.send(MailRequest::LoadMessageBody {
                account_id,
                message_id,
            });
            if mark_seen {
                self.mark_message_seen_now(account_id, message_id, uid, folder_path);
            }
        }
    }

    /// 当前阅读邮件在列表中的未读状态（默认已读）。
    pub(crate) fn selected_message_unread(&self) -> bool {
        let Some(detail) = self.selected_message.as_ref() else {
            return false;
        };
        self.find_list_summary(detail.id)
            .map(|m| m.unread)
            .or_else(|| {
                detail
                    .thread_messages
                    .iter()
                    .find(|tm| tm.id == detail.id)
                    .map(|tm| tm.unread)
            })
            .unwrap_or(false)
    }

    /// 标记已读 / 未读（双向切换，复用现有 `MailRequest::SetSeen`）。
    pub(crate) fn toggle_message_seen(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        // 当前未读则标为已读（seen = true），当前已读则标为未读（seen = false）。
        let next_seen = self.selected_message_unread();
        self.sync_local_seen_state(detail.id, next_seen);
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetSeen {
                    account_id: detail.account_id,
                    folder_path: detail.folder_path.clone(),
                    message_id: detail.id,
                    uid: detail.uid,
                    seen: next_seen,
                });
            }
            if next_seen && self.is_collapsed_thread_head(detail.id) {
                self.mark_thread_same_folder_unread_seen(&detail);
            }
        }
        self.push_toast(
            "mark-seen",
            ToastKind::Success,
            if next_seen {
                "已标记为已读"
            } else {
                "已标记为未读"
            },
            None,
            cx,
        );
        cx.notify();
    }

    /// 切换阅读器「原样 HTML / 纯文本」显示模式。
    pub(crate) fn toggle_reader_plain_mode(&mut self, cx: &mut Context<Self>) {
        self.reader_prefer_plain = !self.reader_prefer_plain;
        cx.notify();
    }

    /// 把指定邮件标为已读 / 未读（独立阅读窗工具栏使用，不依赖主窗选中项）。
    pub(crate) fn set_seen_for_message(
        &mut self,
        detail: &MessageDetail,
        seen: bool,
        cx: &mut Context<Self>,
    ) {
        self.sync_local_seen_state(detail.id, seen);
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetSeen {
                    account_id: detail.account_id,
                    folder_path: detail.folder_path.clone(),
                    message_id: detail.id,
                    uid: detail.uid,
                    seen,
                });
            }
        }
        self.push_toast(
            "mark-seen",
            ToastKind::Success,
            if seen {
                "已标记为已读"
            } else {
                "已标记为未读"
            },
            None,
            cx,
        );
        cx.notify();
    }

    /// 阅读器工具栏按钮的统一分发（第 10 项）：按 `ToolbarItem` 落到已有动作，
    /// 动作作用于主阅读器的当前邮件；独立阅读窗用同一套 `ToolbarItem` 语义，
    /// 分发见 `MessageWindow::run_toolbar_item`（目标为本窗邮件）。
    pub(crate) fn run_reader_toolbar_item(
        &mut self,
        item: config::ToolbarItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        match item {
            config::ToolbarItem::Reply => {
                self.start_reply(&detail, window, cx);
            }
            config::ToolbarItem::ReplyAll => {
                self.start_reply_all(&detail, window, cx);
            }
            config::ToolbarItem::Forward => {
                self.start_forward(&detail, window, cx);
            }
            config::ToolbarItem::Star => self.toggle_flagged(&detail, cx),
            config::ToolbarItem::Archive => self.archive_selected(cx),
            // 稍后处理尚未实现：按钮不会渲染到这里。
            config::ToolbarItem::Snooze => {}
            config::ToolbarItem::Delete => self.delete_selected(cx),
            config::ToolbarItem::Spam => self.mark_spam_selected(cx),
            config::ToolbarItem::ReadUnread => self.toggle_message_seen(cx),
            // 「标签」「移动到」由各自的子菜单处理。
            config::ToolbarItem::Tags | config::ToolbarItem::MoveTo => {}
            config::ToolbarItem::Find => self.toggle_reader_find(window, cx),
            config::ToolbarItem::Print => self.open_print_preview((*detail).clone(), cx),
        }
    }

    /// 临时允许指定邮件加载远程图片。
    pub(crate) fn allow_remote_images_for(&mut self, message_id: u32, cx: &mut Context<Self>) {
        self.allowed_remote_image_ids.insert(message_id);
        cx.notify();
    }

    /// 按偏好顺序返回演示邮件详情。
    fn demo_message_detail(&self, message_id: u32) -> Option<MessageDetail> {
        let mut detail = self.demo_store.get_message_detail(message_id)?;
        if !self.prefs.thread_newest_first && detail.thread_messages.len() > 1 {
            detail.thread_messages.reverse();
        }
        Some(detail)
    }

    /// 立即用列表摘要构造占位详情，让列表高亮与阅读器在远端正文返回前先切换。
    fn show_message_loading(&mut self, message_id: u32) {
        if self
            .selected_message
            .as_ref()
            .is_some_and(|d| d.id == message_id)
        {
            return;
        }
        let Some(msg) = self.find_list_summary(message_id) else {
            return;
        };
        let placeholder = MessageDetail {
            id: msg.id,
            account_id: msg.account_id,
            folder_id: msg.folder_id,
            folder_path: msg.folder_path.clone(),
            uid: msg.uid,
            rfc_message_id: String::new(),
            sender: msg.sender.clone(),
            recipients: msg.recipients.clone(),
            cc: String::new(),
            subject: msg.subject.clone(),
            date_ts: msg.date_ts,
            date_display: msg.date_display.clone(),
            body_text: String::new(),
            body_html: None,
            flagged: msg.flagged,
            attachments: Vec::new(),
            thread_messages: Vec::new(),
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            receipt: None,
            receipt_answer: None,
            sender_check: None,
            pgp_status: None,
        };
        self.selected_message_is_placeholder = true;
        self.selected_message = Some(Arc::new(placeholder));
        self.bump_selected_detail_rev();
    }

    #[inline]
    pub(crate) fn bump_selected_detail_rev(&mut self) {
        self.selected_detail_rev = self.selected_detail_rev.wrapping_add(1);
    }

    fn clear_selected_message(&mut self) {
        if self.selected_message.take().is_some() {
            self.bump_selected_detail_rev();
        }
    }

    /// 更新当前选中邮件详情并初始化会话卡片折叠态 / 原文态。
    fn set_selected_message(&mut self, detail: impl Into<Arc<MessageDetail>>) {
        let detail = detail.into();
        // 占位详情（空正文 / 空会话）切到真实详情时必须按新会话重新初始化折叠态；
        // 已经是同一封完整邮件（重复点击 / 缓存命中）时保留现有折叠态。
        let was_pending = self.pending_body_message_id == Some(detail.id)
            && self.selected_message.as_ref().is_some_and(|prev| {
                prev.id == detail.id && prev.body_text.is_empty() && prev.thread_messages.is_empty()
            });
        let same_thread = !was_pending
            && self.selected_message.as_ref().is_some_and(|prev| {
                prev.id == detail.id || prev.thread_messages.iter().any(|m| m.id == detail.id)
            });
        if same_thread {
            // 同一会话内加载单张卡片正文：保留其他卡片状态，但确保刚加载的卡片处于展开态。
            self.collapsed_thread_cards.remove(&detail.id);
        } else {
            self.raw_source_message_ids.clear();
            #[cfg(windows)]
            {
                self.reader_thread_scroll_anchor = None;
            }
            // F-7：切换会话时清除未确认的退订横幅。
            self.pending_unsubscribe = None;
            if self.focus_mode && self.prefs.focus_reader_view {
                self.reader_prefer_plain = true;
            } else {
                match self.prefs.reader_default_mode.as_str() {
                    "on" => self.reader_prefer_plain = true,
                    "off" => self.reader_prefer_plain = false,
                    _ => {}
                }
            }
            self.collapsed_thread_cards = compute_default_collapsed_cards(
                &detail,
                self.prefs.thread_newest_first,
                self.prefs.effective_fold_messages_mode(),
            );
        }
        self.pending_body_message_id = None;
        self.selected_message_is_placeholder = false;
        self.selected_message = Some(detail);
        self.bump_selected_detail_rev();
    }

    /// 切换指定会话卡片的折叠/展开态。
    pub(crate) fn toggle_thread_card_collapsed(&mut self, msg_id: u32, cx: &mut Context<Self>) {
        if !self.collapsed_thread_cards.remove(&msg_id) {
            self.collapsed_thread_cards.insert(msg_id);
        }
        cx.notify();
    }

    /// 展开当前会话中的全部卡片。
    pub(crate) fn expand_all_thread_cards(&mut self, cx: &mut Context<Self>) {
        self.collapsed_thread_cards.clear();
        cx.notify();
    }

    /// 折叠当前会话中的较早卡片（保留最新一封展开）。
    pub(crate) fn collapse_older_thread_cards(&mut self, cx: &mut Context<Self>) {
        if let Some(ref detail) = self.selected_message {
            if detail.thread_messages.len() >= 2 {
                let newest_id = if self.prefs.thread_newest_first {
                    detail.thread_messages.first().map(|m| m.id)
                } else {
                    detail.thread_messages.last().map(|m| m.id)
                };
                self.collapsed_thread_cards = detail
                    .thread_messages
                    .iter()
                    .map(|m| m.id)
                    .filter(|&id| Some(id) != newest_id)
                    .collect();
            }
        }
        cx.notify();
    }

    /// 切换指定卡片的「查看邮件原文 / 返回正文」视图。
    pub(crate) fn toggle_raw_source(&mut self, msg_id: u32, cx: &mut Context<Self>) {
        if !self.raw_source_message_ids.remove(&msg_id) {
            self.raw_source_message_ids.insert(msg_id);
            self.collapsed_thread_cards.remove(&msg_id);
        }
        cx.notify();
    }

    /// 调整阅读器正文字号缩放（步进 ±10%，范围 50..=250）并持久化。
    pub(crate) fn adjust_reader_zoom(&mut self, delta: i32, cx: &mut Context<Self>) {
        let next = (self.prefs.reader_zoom_percent as i32 + delta).clamp(50, 250) as u32;
        self.set_reader_zoom(next, cx);
    }

    /// 设置阅读器正文字号缩放百分比（范围 50..=250）并持久化。
    pub(crate) fn set_reader_zoom(&mut self, percent: u32, cx: &mut Context<Self>) {
        let clamped = config::clamp_reader_zoom(percent);
        if self.prefs.reader_zoom_percent != clamped {
            self.mutate_preferences(cx, |p| p.reader_zoom_percent = clamped);
            cx.notify();
        }
    }

    /// 复制任意文本到系统剪贴板（供单张会话卡片复制正文使用）。
    pub(crate) fn copy_text_to_clipboard(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.push_toast(
            "clipboard-copy",
            ToastKind::Success,
            "已复制邮件正文到剪贴板",
            None,
            cx,
        );
        cx.notify();
    }

    /// 复制当前阅读邮件的正文到系统剪贴板。
    pub(crate) fn copy_selected_body(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.as_ref() else {
            return;
        };
        let text = detail.body_text.clone();
        self.copy_text_to_clipboard(text, cx);
    }

    pub(crate) fn toggle_flagged(&mut self, detail: &MessageDetail, cx: &mut Context<Self>) {
        let next_flagged = !detail.flagged;
        self.sync_local_flagged_state(detail.id, next_flagged);
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetFlagged {
                    account_id: detail.account_id,
                    folder_path: detail.folder_path.clone(),
                    message_id: detail.id,
                    uid: detail.uid,
                    flagged: next_flagged,
                });
            }
        }
        cx.notify();
    }

    // ---- 迭代 2：归档 / 删除与列表行操作（方案文档五.3）----

    /// 归档 / 删除 / 移动 / 标垃圾完成后的公共收尾：清空正在显示的目标邮件并刷新当前列表；
    /// F-2：被移除邮件正显示在阅读态时，自动推进选中相邻下一封（末尾则上一封）并加载其正文。
    fn after_message_moved(&mut self, account_id: u32, message_id: u32, cx: &mut Context<Self>) {
        self.selected_message_ids.remove(&message_id);
        let was_displayed = self
            .selected_message
            .as_ref()
            .is_some_and(|m| m.account_id == account_id && m.id == message_id);
        // 先在旧列表中定位被移除邮件的下标（F-2），再刷新列表。
        let advance_to = if was_displayed {
            let len = self.current_page.items.len();
            self.current_page
                .items
                .iter()
                .position(|m| m.id == message_id)
                .and_then(|idx| next_index_after_removal(idx, len))
                .and_then(|next_idx| self.current_page.items.get(next_idx).cloned())
        } else {
            None
        };
        if was_displayed {
            self.clear_selected_message();
            self.selected_message_is_placeholder = false;
        }
        // 先请求相邻邮件正文、后刷新列表：worker 按顺序处理，详情先回、页面后回，
        // 避免 merge_loaded_page 在 selected_message 仍为空时误选第一封。
        if let Some(next) = advance_to.as_ref() {
            self.select_message(
                next.account_id,
                next.id,
                next.uid,
                next.unread,
                &next.folder_path,
                cx,
            );
        }
        self.reload_current_page(cx);
    }

    /// 阅读态归档当前邮件（发 `MailRequest::ArchiveMessage`）。
    pub(crate) fn archive_selected(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        self.archive_message(detail.account_id, detail.id, cx);
    }

    /// 阅读态删除当前邮件（发 `MailRequest::DeleteMessage`）。
    pub(crate) fn delete_selected(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        self.delete_message(detail.account_id, detail.id, cx);
    }

    /// 阅读态标记当前邮件为垃圾邮件（发 `MailRequest::MarkSpam`）。
    pub(crate) fn mark_spam_selected(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        self.mark_spam_message(detail.account_id, detail.id, cx);
    }

    /// 归档指定邮件（右键菜单入口）。
    pub(crate) fn archive_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        if let Some(ref w) = self.worker {
            self.pending_undo = self.capture_undo_record(account_id, message_id, "已归档");
            w.send(MailRequest::ArchiveMessage {
                account_id,
                message_id,
            });
        }
        cx.notify();
    }

    /// 删除指定邮件（右键菜单入口）。
    pub(crate) fn delete_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        if let Some(ref w) = self.worker {
            self.pending_undo = self.capture_undo_record(account_id, message_id, "已删除");
            w.send(MailRequest::DeleteMessage {
                account_id,
                message_id,
            });
        }
        cx.notify();
    }

    /// 标记指定邮件为垃圾邮件（移动到账号 Junk / Spam 文件夹）。
    pub(crate) fn mark_spam_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        if let Some(ref w) = self.worker {
            self.pending_undo =
                self.capture_undo_record(account_id, message_id, "已标记为垃圾邮件");
            w.send(MailRequest::MarkSpam {
                account_id,
                message_id,
            });
        }
        cx.notify();
    }

    /// 移动指定邮件到目标文件夹（顶栏下拉菜单 / 右键子菜单入口）。
    pub(crate) fn move_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        target_folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        if let Some(ref w) = self.worker {
            self.pending_undo = self.capture_undo_record(account_id, message_id, "已移动");
            w.send(MailRequest::MoveMessage {
                account_id,
                message_id,
                target_folder_path,
            });
        }
        cx.notify();
    }

    // ---- B-2 行菜单挂起动作 / F-3 撤销 / .eml 导出 ----

    /// F-3：请求发出前从当前列表捕获撤销前半段信息（原文件夹路径；定位信息由成功回执补全）。
    fn capture_undo_record(
        &self,
        account_id: u32,
        message_id: u32,
        action_label: &str,
    ) -> Option<PendingUndo> {
        let msg = self
            .find_list_summary(message_id)
            .filter(|m| m.account_id == account_id)?;
        Some(PendingUndo {
            account_id,
            message_id: msg.id,
            original_folder_path: msg.folder_path.clone(),
            action_label: SharedString::from(action_label.to_string()),
            at: Instant::now(),
        })
    }

    /// F-3：写入可撤销记录并弹出 15 秒带撤销按钮的 Toast（新记录覆盖旧记录）。
    fn set_last_move_undo(&mut self, record: UndoRecord, cx: &mut Context<Self>) {
        let at = record.at;
        let label = record.action_label.clone();
        self.last_move_undo = Some(record);
        self.push_toast_with_duration(
            "last-move-undo",
            ToastKind::Info,
            format!("{label}邮件"),
            Some(ToastAction {
                label: "撤销 (Ctrl+Z)".into(),
                primary: true,
                kind: ToastActionKind::UndoLastMove,
            }),
            MOVE_UNDO_TOAST_DURATION,
            cx,
        );
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(UNDO_TTL_SECS))
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.last_move_undo.as_ref().is_some_and(|r| r.at == at) {
                    app.last_move_undo = None;
                    app.toasts.dismiss_by_key("last-move-undo");
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// F-3：撤销最近一次移动 / 删除 / 归档——邮件已不在本地缓存，走专用
    /// `UndoMessageMove`（服务端按 Message-ID 定位后移回原文件夹），不再记录新的撤销。
    pub(crate) fn undo_last_move(&mut self, cx: &mut Context<Self>) {
        let Some(record) = self.last_move_undo.take() else {
            return;
        };
        self.toasts.dismiss_by_key("last-move-undo");
        if self.worker.is_some() {
            self.push_toast(
                "undo-move-progress",
                ToastKind::Info,
                format!("正在撤销{}，移回原文件夹...", record.action_label),
                None,
                cx,
            );
            if let Some(ref w) = self.worker {
                w.send(MailRequest::UndoMessageMove {
                    account_id: record.account_id,
                    message_id: record.message_id,
                    rfc_message_id: record.rfc_message_id,
                    current_folder_path: record.current_folder_path,
                    original_folder_path: record.original_folder_path,
                });
            }
        }
        cx.notify();
    }

    /// B-2：列表行菜单的回复 / 复制正文 / 查看原文入口。
    ///
    /// 详情已就绪（demo 或当前选中）时立即执行；否则挂起动作并按需加载正文。
    pub(crate) fn begin_row_action(
        &mut self,
        action: PendingRowAction,
        account_id: u32,
        message_id: u32,
        uid: u32,
        unread: bool,
        folder_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            if let Some(detail) = self.demo_message_detail(message_id) {
                self.right_mode = RightPaneMode::Reader;
                // 查看原文 / 回复针对当前显示的邮件：先切换选中再执行动作。
                self.set_selected_message(detail.clone());
                self.run_row_action(action, &detail, window, cx);
            }
            cx.notify();
            return;
        }
        if self
            .selected_message
            .as_ref()
            .is_some_and(|d| d.id == message_id)
        {
            if let Some(detail) = self.selected_message.clone() {
                self.run_row_action(action, &detail, window, cx);
            }
            cx.notify();
            return;
        }
        self.right_mode = RightPaneMode::Reader;
        self.pending_row_action = Some((message_id, action));
        self.request_message_detail(account_id, message_id, uid, unread, folder_path);
        cx.notify();
    }

    /// 执行已就绪的行菜单动作（B-2）。
    fn run_row_action(
        &mut self,
        action: PendingRowAction,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PendingRowAction::Reply => {
                self.start_reply(detail, window, cx);
            }
            PendingRowAction::ReplyAll => {
                self.start_reply_all(detail, window, cx);
            }
            PendingRowAction::Forward => {
                self.start_forward(detail, window, cx);
            }
            PendingRowAction::EditAsNew => self.start_edit_as_new(detail, window, cx),
            PendingRowAction::CopyBody => {
                let text = detail.body_text.clone();
                self.copy_text_to_clipboard(text, cx);
            }
            PendingRowAction::ViewSource => {
                self.raw_source_message_ids.insert(detail.id);
                self.collapsed_thread_cards.remove(&detail.id);
                cx.notify();
            }
        }
    }

    /// 正文加载完成后执行挂起的行菜单动作（MessageBodyLoaded 回调入口）。
    fn finish_pending_row_action(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((msg_id, action)) = self.pending_row_action.take() else {
            return;
        };
        if msg_id != detail.id {
            // 回执与挂起动作不匹配（用户切换了目标）：放回等待对应正文。
            self.pending_row_action = Some((msg_id, action));
            return;
        }
        self.run_row_action(action, detail, window, cx);
    }

    /// B-2：请求导出 .eml——真实账号异步抓取原文（导出中…），演示模式直接合成。
    pub(crate) fn request_export_eml(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.pending_eml_export == Some(message_id) {
            return;
        }
        if self.demo_mode {
            match self.demo_message_detail(message_id) {
                Some(detail) => {
                    let bytes = compose_demo_eml(&detail);
                    self.export_eml_bytes(&detail.subject, bytes, cx);
                }
                None => {
                    self.push_toast(
                        "eml-demo-unavailable",
                        ToastKind::Info,
                        "演示数据没有该邮件的原始正文，无法导出",
                        None,
                        cx,
                    );
                }
            }
            cx.notify();
            return;
        }
        self.pending_eml_export = Some(message_id);
        self.push_toast(
            "eml-fetch",
            ToastKind::Info,
            "正在获取邮件原文...",
            None,
            cx,
        );
        if let Some(ref w) = self.worker {
            w.send(MailRequest::FetchRawMessage {
                account_id,
                message_id,
                uid,
                folder_path,
            });
        }
        cx.notify();
    }

    /// B-2：弹系统保存对话框并把 .eml 字节写出（文件名 = 过滤非法字符后的主题）。
    fn export_eml_bytes(&mut self, subject: &str, bytes: Vec<u8>, cx: &mut Context<Self>) {
        let filename = format!("{}.eml", sanitize_filename(subject));
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    rfd::FileDialog::new()
                        .set_file_name(&filename)
                        .save_file()
                        .map(|dest| {
                            let result = std::fs::write(&dest, &bytes);
                            (dest, result)
                        })
                })
                .await;
            if let Some((dest, result)) = result {
                let _ = this.update(cx, |app, cx| {
                    match result {
                        Ok(()) => app.push_toast(
                            "eml-exported",
                            ToastKind::Success,
                            format!("已导出邮件原文至：{}", dest.display()),
                            None,
                            cx,
                        ),
                        Err(e) => app.push_toast(
                            "eml-exported",
                            ToastKind::Error,
                            format!("保存邮件原文失败：{e}"),
                            None,
                            cx,
                        ),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 查找账号的收件箱文件夹路径（B-2 Trash/Junk 恢复目标）。
    pub(crate) fn inbox_folder_path(&self, account_id: u32) -> Option<String> {
        self.folders_by_account
            .get(&account_id)?
            .iter()
            .find(|f| {
                f.path.eq_ignore_ascii_case("INBOX")
                    || f.name.eq_ignore_ascii_case("INBOX")
                    || f.name == "收件箱"
            })
            .map(|f| f.path.clone())
    }

    /// 判定指定文件夹是否为回收站 / 垃圾邮件文件夹（B-2 菜单语义切换）。
    pub(crate) fn folder_is_trash_or_junk(&self, account_id: u32, folder_id: u32) -> bool {
        self.folders_by_account
            .get(&account_id)
            .and_then(|list| list.iter().find(|f| f.id == folder_id))
            .is_some_and(|f| is_trash_or_junk_folder(&f.name, &f.path))
    }

    /// B-6：当前列表视图是否显示收件人（统一已发送 / 草稿视图 / 账号 Sent 文件夹）。
    pub(crate) fn list_view_shows_recipients(&self) -> bool {
        if let Some(key) = self.list_view_key() {
            if let Some(&recipients) = self.prefs.list_view_recipients.get(&key) {
                return recipients;
            }
        }
        self.list_view_recipients_default()
    }

    /// 显示对象的视图默认值（不含弹层覆盖；对齐 Linux `names_recipients_by_default`）。
    fn list_view_recipients_default(&self) -> bool {
        match self.current_view {
            CurrentView::Sent | CurrentView::Drafts => true,
            CurrentView::AccountFolder => self
                .folders_by_account
                .values()
                .flatten()
                .find(|f| f.id == self.selected_folder_id)
                .is_some_and(|f| is_sent_folder(&f.name, &f.path)),
            CurrentView::UnifiedInbox
            | CurrentView::Unread
            | CurrentView::Starred
            | CurrentView::Archive
            | CurrentView::Junk
            | CurrentView::Trash
            | CurrentView::Snoozed => false,
        }
    }

    /// 弹层「发件人 / 收件人」切换：与视图默认相同则移除覆盖
    /// （对齐 Linux `keep_names`，Sent 文件夹日后改回默认时仍显示收件人）。
    pub(crate) fn set_list_show_recipients(&mut self, recipients: bool, cx: &mut Context<Self>) {
        if let Some(key) = self.list_view_key() {
            let default = self.list_view_recipients_default();
            self.mutate_preferences(cx, |prefs| {
                if recipients == default {
                    prefs.list_view_recipients.remove(&key);
                } else {
                    prefs.list_view_recipients.insert(key.clone(), recipients);
                }
            });
        }
        cx.notify();
    }

    // ---- 多选与批量操作 ----

    /// Ctrl+点击切换某封邮件的多选状态。
    pub(crate) fn toggle_message_selection(&mut self, message_id: u32, cx: &mut Context<Self>) {
        if self.selected_message_ids.is_empty() {
            if let Some(sel) = self.selected_message.as_ref() {
                if sel.id != message_id {
                    self.selected_message_ids.insert(sel.id);
                }
            }
        }
        if !self.selected_message_ids.remove(&message_id) {
            self.selected_message_ids.insert(message_id);
        }
        cx.notify();
    }

    /// 取消当前多选。
    pub(crate) fn clear_message_selection(&mut self, cx: &mut Context<Self>) {
        self.selected_message_ids.clear();
        cx.notify();
    }

    /// 批量将当前多选邮件标为已读。
    pub(crate) fn batch_mark_read(&mut self, cx: &mut Context<Self>) {
        let targets: Vec<MessageSummary> = self
            .current_page
            .items
            .iter()
            .filter(|m| self.selected_message_ids.contains(&m.id))
            .cloned()
            .collect();
        if targets.is_empty() {
            return;
        }
        for msg in &targets {
            self.sync_local_seen_state(msg.id, true);
            if !self.demo_mode {
                if let Some(ref w) = self.worker {
                    w.send(MailRequest::SetSeen {
                        account_id: msg.account_id,
                        folder_path: msg.folder_path.clone(),
                        message_id: msg.id,
                        uid: msg.uid,
                        seen: true,
                    });
                }
                if self.is_collapsed_thread_head(msg.id) {
                    let msg_id = msg.id;
                    self.spawn_cached_detail_lookup(msg_id, cx, move |app, res, cx| {
                        if let Some((cached_meta, _)) = res {
                            app.mark_thread_same_folder_unread_seen(&cached_meta);
                            cx.notify();
                        }
                    });
                }
            }
        }
        self.push_toast(
            "batch-mark-read",
            ToastKind::Success,
            format!("已将 {} 封邮件标为已读", targets.len()),
            None,
            cx,
        );
        self.selected_message_ids.clear();
        cx.notify();
    }

    /// 批量加星标（若全部已加星则批量取消星标）。
    pub(crate) fn batch_toggle_flagged(&mut self, cx: &mut Context<Self>) {
        let targets: Vec<MessageSummary> = self
            .current_page
            .items
            .iter()
            .filter(|m| self.selected_message_ids.contains(&m.id))
            .cloned()
            .collect();
        if targets.is_empty() {
            return;
        }
        let next_flagged = !targets.iter().all(|m| m.flagged);
        for msg in &targets {
            self.sync_local_flagged_state(msg.id, next_flagged);
            if !self.demo_mode {
                if let Some(ref w) = self.worker {
                    w.send(MailRequest::SetFlagged {
                        account_id: msg.account_id,
                        folder_path: msg.folder_path.clone(),
                        message_id: msg.id,
                        uid: msg.uid,
                        flagged: next_flagged,
                    });
                }
            }
        }
        self.push_toast(
            "batch-flagged",
            ToastKind::Success,
            if next_flagged {
                format!("已为 {} 封邮件加星标", targets.len())
            } else {
                format!("已取消 {} 封邮件的星标", targets.len())
            },
            None,
            cx,
        );
        self.selected_message_ids.clear();
        cx.notify();
    }

    /// 批量归档当前多选邮件。
    pub(crate) fn batch_archive(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        let targets: Vec<(u32, u32)> = self
            .current_page
            .items
            .iter()
            .filter(|m| self.selected_message_ids.contains(&m.id))
            .map(|m| (m.account_id, m.id))
            .collect();
        if targets.is_empty() {
            return;
        }
        if let Some(ref w) = self.worker {
            for (account_id, message_id) in &targets {
                w.send(MailRequest::ArchiveMessage {
                    account_id: *account_id,
                    message_id: *message_id,
                });
            }
        }
        self.push_toast(
            "batch-archive",
            ToastKind::Info,
            format!("正在批量归档 {} 封邮件...", targets.len()),
            None,
            cx,
        );
        self.selected_message_ids.clear();
        cx.notify();
    }

    /// 批量删除当前多选邮件。
    pub(crate) fn batch_delete(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        let targets: Vec<(u32, u32)> = self
            .current_page
            .items
            .iter()
            .filter(|m| self.selected_message_ids.contains(&m.id))
            .map(|m| (m.account_id, m.id))
            .collect();
        if targets.is_empty() {
            return;
        }
        if let Some(ref w) = self.worker {
            for (account_id, message_id) in &targets {
                w.send(MailRequest::DeleteMessage {
                    account_id: *account_id,
                    message_id: *message_id,
                });
            }
        }
        self.push_toast(
            "batch-delete",
            ToastKind::Info,
            format!("正在批量删除 {} 封邮件...", targets.len()),
            None,
            cx,
        );
        self.selected_message_ids.clear();
        cx.notify();
    }

    /// 列表行「标记已读 / 未读」：真实账号走 `SetSeen`，演示模式仅本地切换。
    pub(crate) fn set_row_seen(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: String,
        seen: bool,
        cx: &mut Context<Self>,
    ) {
        self.sync_local_seen_state(message_id, seen);
        if self.demo_mode {
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SetSeen {
                account_id,
                folder_path,
                message_id,
                uid,
                seen,
            });
        }
        if seen && self.is_collapsed_thread_head(message_id) {
            if let Some(detail) = self
                .selected_message
                .as_ref()
                .filter(|d| d.id == message_id && !self.selected_message_is_placeholder)
                .cloned()
            {
                self.mark_thread_same_folder_unread_seen(&detail);
            } else {
                self.spawn_cached_detail_lookup(message_id, cx, move |app, res, cx| {
                    if let Some((cached_meta, _)) = res {
                        app.mark_thread_same_folder_unread_seen(&cached_meta);
                        cx.notify();
                    }
                });
            }
        }
        cx.notify();
    }

    /// 列表行「加星 / 取消星标」：真实账号走 `SetFlagged`，演示模式仅本地切换。
    pub(crate) fn set_row_flagged(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: String,
        flagged: bool,
        cx: &mut Context<Self>,
    ) {
        self.sync_local_flagged_state(message_id, flagged);
        if self.demo_mode {
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SetFlagged {
                account_id,
                folder_path,
                message_id,
                uid,
                flagged,
            });
        }
        cx.notify();
    }

    /// 删除本地草稿（草稿视图右键菜单入口，走现有 `DeleteLocalDraft`）。
    pub(crate) fn delete_row_draft(&mut self, draft_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::DeleteLocalDraft { draft_id });
        }
        cx.notify();
    }

    /// 把本地草稿合成为中栏列表行（草稿视图，真实账号模式）。
    pub(crate) fn draft_row_summary(&self, draft: &LocalDraft) -> MessageSummary {
        let subject = if draft.subject.trim().is_empty() {
            "(无主题草稿)".to_string()
        } else {
            draft.subject.clone()
        };
        let preview = draft
            .body_text
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(120)
            .collect::<String>();
        let owner_email = self.account_email_for(draft.account_id).to_string();
        MessageSummary {
            id: draft.id,
            account_id: draft.account_id,
            folder_id: 0,
            folder_path: String::new(),
            uid: 0,
            sender: if owner_email.is_empty() {
                "草稿".to_string()
            } else {
                format!("草稿 · {owner_email}")
            },
            subject,
            preview,
            date_ts: draft.updated_at,
            // 本地草稿不展示时钟时间（避免 UI 层引入时区处理）。
            date_display: String::new(),
            unread: false,
            flagged: false,
            has_attachment: !draft.attachment_paths.is_empty(),
            // B-6：草稿视图列表行显示「致：收件人」。
            recipients: draft.to_addr.clone(),
            thread_count: 1,
            importance: 0,
            tags: Vec::new(),
            answered: false,
            forwarded: false,
            snoozed_until_ts: 0,
        }
    }

    /// 展开 / 折叠 Cc / Bcc / Reply-To 输入行（方案文档页面 3 + WP-10-2）。
    pub(crate) fn toggle_compose_cc_bcc(&mut self, cx: &mut Context<Self>) {
        self.compose_show_cc_bcc = !self.compose_show_cc_bcc;
        cx.notify();
    }

    // ---- WP-10-2 发件人 From 下拉 + Reply-To 行 ----

    /// 当前写信账号自身的默认身份文本（`Name <addr>`，无显示名时只有地址）。
    pub(crate) fn compose_account_identity(&self) -> String {
        self.accounts
            .iter()
            .find(|a| a.id == self.compose_account_id)
            .map(|a| format_identity(&a.display_name, &a.email))
            .unwrap_or_default()
    }

    /// From 行显示的文本：自定义地址优先，否则账号默认身份。
    pub(crate) fn compose_from_display(&self) -> String {
        if self.compose_from_addr.trim().is_empty() {
            self.compose_account_identity()
        } else {
            self.compose_from_addr.clone()
        }
    }

    /// From 下拉候选：账号默认身份 + 该账号已配置的别名（按邮箱去重）。
    pub(crate) fn compose_from_choices(&self) -> Vec<ComposeFromChoice> {
        let Some(account) = self
            .accounts
            .iter()
            .find(|a| a.id == self.compose_account_id)
        else {
            return Vec::new();
        };
        let mut choices = vec![ComposeFromChoice {
            label: format_identity(&account.display_name, &account.email),
            from_addr: String::new(),
            reply_to: String::new(),
        }];
        for alias in &account.aliases {
            if alias.email.trim().is_empty() {
                continue;
            }
            let label = format_identity(&alias.name, &alias.email);
            if choices.iter().any(|c| c.label == label) {
                continue;
            }
            choices.push(ComposeFromChoice {
                from_addr: label.clone(),
                label,
                reply_to: alias.reply_to.clone(),
            });
        }
        choices
    }

    /// 选择发件身份：`from_addr` 为空表示账号默认；别名自带的 Reply-To 仅在
    /// 用户尚未填写时预填，避免覆盖手输内容。
    pub(crate) fn select_compose_from(
        &mut self,
        from_addr: String,
        alias_reply_to: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose_from_addr = from_addr;
        self.compose_from_custom = false;
        if !alias_reply_to.trim().is_empty()
            && self.compose_reply_to.read(cx).value().trim().is_empty()
        {
            self.compose_reply_to
                .update(cx, |s, cx| s.set_value(alias_reply_to, window, cx));
        }
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 切到「自定义 From」手输态（对应原版 `custom_from_row` 的铅笔按钮）。
    pub(crate) fn begin_custom_compose_from(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.compose_from_addr.trim().is_empty() {
            self.compose_from_addr = self.compose_account_identity();
        }
        self.compose_from_custom = true;
        let current = self.compose_from_addr.clone();
        self.compose_from
            .update(cx, |s, cx| s.set_value(current, window, cx));
        cx.notify();
    }

    /// 从自定义 From 退回下拉选择。
    pub(crate) fn end_custom_compose_from(&mut self, cx: &mut Context<Self>) {
        self.compose_from_custom = false;
        self.compose_from_addr.clear();
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 新写信 / 回复 / 转发入口复位发件身份与 Reply-To。
    fn reset_compose_identity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.compose_from_addr.clear();
        self.compose_from_custom = false;
        self.compose_from
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.compose_reply_to
            .update(cx, |s, cx| s.set_value("", window, cx));
    }

    fn compose_signature_for_account(&self, account_id: u32) -> (String, bool) {
        let is_reply_or_forward = !self.compose_in_reply_to.is_empty()
            || self.pending_forward_msg_id.is_some()
            || self.compose_quoted_html.is_some();
        if is_reply_or_forward {
            self.account_reply_signature(account_id)
        } else {
            self.account_signature(account_id)
        }
    }

    /// 切换写信发件账号：复位自定义发件人 / Reply-To，并把旧账号签名平滑替换为新账号签名。
    pub(crate) fn switch_compose_account(
        &mut self,
        acc_id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old_acc_id = self.compose_account_id;
        if old_acc_id == acc_id {
            return;
        }
        self.compose_account_id = acc_id;
        self.reset_compose_identity(window, cx);

        let (old_sig_body, old_is_html) = self.compose_signature_for_account(old_acc_id);
        let (new_sig_body, new_is_html) = self.compose_signature_for_account(acc_id);
        let old_block = signature::signature_for(
            self.compose_format,
            &old_sig_body,
            old_is_html,
            self.prefs.signature_dashes,
        );
        let new_block = signature::signature_for(
            self.compose_format,
            &new_sig_body,
            new_is_html,
            self.prefs.signature_dashes,
        );
        let is_reply_or_forward = !self.compose_in_reply_to.is_empty()
            || self.pending_forward_msg_id.is_some()
            || self.compose_quoted_html.is_some();

        let current_body = self.compose_body.read(cx).value().to_string();
        let next_body = swap_signature_in_body(
            &current_body,
            &old_block,
            &new_block,
            is_reply_or_forward,
            self.prefs.signature_above_quote,
        );
        if next_body != current_body {
            self.compose_body
                .update(cx, |s, cx| s.set_value(next_body, window, cx));
        }
        if let Some(ref mut qh) = self.compose_quoted_html {
            qh.trailing_signature = if self.prefs.signature_above_quote || new_block.is_empty() {
                None
            } else {
                Some(new_block)
            };
        }
        cx.notify();
    }

    /// 从草稿 / 撤销缓冲恢复发件身份与 Reply-To。
    fn restore_compose_identity(
        &mut self,
        from_addr: &str,
        reply_to: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose_from_addr = from_addr.to_string();
        // 草稿里存的是自定义地址时，恢复后直接进入手输态，避免被下拉覆盖。
        self.compose_from_custom = !from_addr.trim().is_empty();
        self.compose_from
            .update(cx, |s, cx| s.set_value(from_addr.to_string(), window, cx));
        self.compose_reply_to
            .update(cx, |s, cx| s.set_value(reply_to.to_string(), window, cx));
    }

    /// 发送前校验：Reply-To 非空时必须是合法邮箱（多个用逗号分隔）。
    pub(crate) fn compose_reply_to_problem(&self, cx: &Context<Self>) -> Option<String> {
        let raw = self.compose_reply_to.read(cx).value().to_string();
        for part in split_recipient_parts(&raw) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if !RecipientPill::parse(part).is_some_and(|pill| pill.valid) {
                return Some(format!("Reply-To「{part}」不是有效的邮箱地址"));
            }
        }
        None
    }

    // ---- WP-10-1 收件人胶囊（对齐 Linux `src/ui/recipient_row.rs`） ----

    /// 取某个收件人字段对应的输入框实体（`Entity` 是引用计数，克隆开销极小）。
    pub(crate) fn compose_field_input(&self, field: ComposeAddressField) -> Entity<InputState> {
        match field {
            ComposeAddressField::To => self.compose_to.clone(),
            ComposeAddressField::Cc => self.compose_cc.clone(),
            ComposeAddressField::Bcc => self.compose_bcc.clone(),
        }
    }

    /// 只读访问某个字段的胶囊列表。
    pub(crate) fn compose_pills(&self, field: ComposeAddressField) -> &[RecipientPill] {
        match field {
            ComposeAddressField::To => &self.compose_to_pills,
            ComposeAddressField::Cc => &self.compose_cc_pills,
            ComposeAddressField::Bcc => &self.compose_bcc_pills,
        }
    }

    fn compose_pills_mut(&mut self, field: ComposeAddressField) -> &mut Vec<RecipientPill> {
        match field {
            ComposeAddressField::To => &mut self.compose_to_pills,
            ComposeAddressField::Cc => &mut self.compose_cc_pills,
            ComposeAddressField::Bcc => &mut self.compose_bcc_pills,
        }
    }

    /// 按当前正文格式算出投递用的 HTML。
    ///
    /// 纯文本模式返回 `None`（只发 `text/plain`）；其余三种格式把正文转换到
    /// HTML，交给 SMTP 层组成 `multipart/alternative`，纯文本作为兜底。
    pub(crate) fn compose_body_html(&self, cx: &Context<Self>) -> Option<String> {
        if self.compose_format == ComposeFormat::Plain {
            return None;
        }
        let body = self.compose_body.read(cx).value().to_string();
        if body.trim().is_empty() {
            return None;
        }
        if let Some(ref quoted) = self.compose_quoted_html {
            return Some(kitemail_mail_core::markup::compose_with_quoted_html(
                &body,
                self.compose_format,
                &quoted.separator,
                &quoted.html,
                quoted.is_forward,
                quoted.trailing_signature.as_deref(),
            ));
        }
        Some(kitemail_mail_core::markup::convert(
            &body,
            self.compose_format,
            ComposeFormat::Html,
        ))
    }

    /// WP-10-3：切换正文格式。
    ///
    /// 与原版 `on_load_as` 一致，切换不是「换一个空编辑器」，而是把当前正文
    /// **转换**到目标表示后写回编辑区，因此切过去不会丢内容。用 `replace_all`
    /// 而不是 `set_value`，保留撤销历史（一次误切换可以 Ctrl+Z 撤回）。
    pub(crate) fn set_compose_format(
        &mut self,
        to: ComposeFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if to == self.compose_format {
            return;
        }
        let from = self.compose_format;
        let body = self.compose_body.read(cx).value().to_string();
        let converted = kitemail_mail_core::markup::convert(&body, from, to);
        if let Some(ref mut quoted) = self.compose_quoted_html {
            if let Some(ref sig) = quoted.trailing_signature {
                quoted.trailing_signature =
                    Some(kitemail_mail_core::markup::convert(sig, from, to));
            }
        }
        self.compose_format = to;
        self.compose_preview = false;
        self.compose_body
            .update(cx, |state, cx| state.replace_all(converted, window, cx));
        // `replace_all` 是静默写入（不触发 Change 事件），自动保存要手动续上。
        self.schedule_draft_autosave(cx);
        self.compose_body.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(crate) fn toggle_compose_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.compose_preview = !self.compose_preview;
        if !self.compose_preview {
            #[cfg(windows)]
            {
                if let Some((_, ref host)) = self.compose_preview_webview {
                    host.set_visible(false);
                }
                crate::webview_host::WebViewHost::focus_host_window(window);
            }
            self.compose_body.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    /// WP-10-3：向正文插入一段格式语法（加粗 / 斜体 / 列表 / 引用 / 代码块 / 链接）。
    ///
    /// 有选区时包裹选区，没有选区时插入带占位文案的完整片段。
    /// 光标只能落在插入内容末尾（`gpui-base` 的 `set_cursor_to` 不对外），
    /// 所以占位文案用的是「一看就知道要改哪个字」的词，而不是空标记。
    pub(crate) fn insert_compose_markup(
        &mut self,
        kind: ComposeMarkup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.compose_format.has_format_toolbar() {
            return;
        }
        self.compose_body.update(cx, |state, cx| {
            let selected = state.selected_text().to_string();
            let snippet = kind.wrap(&selected);
            state.replace(snippet, window, cx);
        });
        self.schedule_draft_autosave(cx);
        self.compose_body.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// 某个字段的完整收件人串（胶囊 + 仍在输入的那一段），发信与草稿落盘用。
    pub(crate) fn compose_field_text(
        &self,
        field: ComposeAddressField,
        cx: &Context<Self>,
    ) -> String {
        let mut parts: Vec<String> = self
            .compose_pills(field)
            .iter()
            .map(RecipientPill::to_field_text)
            .collect();
        let typed = self
            .compose_field_input(field)
            .read(cx)
            .value()
            .trim()
            .to_string();
        if !typed.is_empty() {
            parts.push(typed);
        }
        parts.join(", ")
    }

    /// 把一个已确认的地址加入胶囊（同地址去重）。返回是否真的新增。
    fn push_recipient_pill(&mut self, field: ComposeAddressField, raw: &str) -> bool {
        let Some(pill) = RecipientPill::parse(raw) else {
            return false;
        };
        // 点击胶囊编辑后再次提交时，尽量放回原位置，避免顺序跳动。
        let resume = self
            .compose_pill_resume
            .filter(|(f, _)| *f == field)
            .map(|(_, idx)| idx);
        let pills = self.compose_pills_mut(field);
        if pills
            .iter()
            .any(|p| p.address.eq_ignore_ascii_case(&pill.address))
        {
            return false;
        }
        match resume {
            Some(idx) if idx <= pills.len() => pills.insert(idx, pill),
            _ => pills.push(pill),
        }
        true
    }

    /// 收件人输入框内容变更后：把已写完的分段吸收成胶囊，输入框只留最后一段。
    ///
    /// 触发点与 Linux 原版一致：逗号 / 分号切分；段末空格且该段已是合法地址
    /// 时也立即成胶囊（`Zhang San` 这类带空格显示名不会被误切）。
    pub(crate) fn absorb_recipient_typed(
        &mut self,
        field: ComposeAddressField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.compose_field_input(field);
        let value = input.read(cx).value().to_string();
        if value.is_empty() {
            return;
        }
        let mut parts = split_recipient_parts(&value);
        let tail = parts.pop().unwrap_or_default();
        let mut changed = false;
        for part in parts {
            changed |= self.push_recipient_pill(field, &part);
        }
        // 段末空格表示「这一段写完了」，但只在该段已是合法地址时才切，
        // 否则会把正在输入的显示名（如 `Zhang San`）提前切走。
        let trimmed = tail.trim_end();
        let mut remaining = tail.clone();
        if trimmed.len() != tail.len() && RecipientPill::parse(trimmed).is_some_and(|p| p.valid) {
            changed |= self.push_recipient_pill(field, trimmed);
            remaining.clear();
        }
        if remaining != value {
            input.update(cx, |state, cx| state.set_value(remaining, window, cx));
            changed = true;
        }
        if changed {
            self.schedule_draft_autosave(cx);
            cx.notify();
        }
    }

    /// 把输入框里剩下的内容整段提交成胶囊（回车 / 失焦触发）。
    pub(crate) fn commit_recipient_typed(
        &mut self,
        field: ComposeAddressField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.compose_field_input(field);
        let value = input.read(cx).value().trim().to_string();
        self.compose_pill_resume = self.compose_pill_resume.filter(|(f, _)| *f != field);
        if value.is_empty() {
            return;
        }
        let mut changed = false;
        for part in split_recipient_parts(&value) {
            changed |= self.push_recipient_pill(field, &part);
        }
        input.update(cx, |state, cx| state.set_value("", window, cx));
        self.compose_pill_resume = None;
        if changed {
            self.schedule_draft_autosave(cx);
        }
        cx.notify();
    }

    /// 收件人输入框事件统一处理。
    ///
    /// 订阅回调没有 `&mut Window`，而改写输入框内容需要窗口，故经
    /// `window_handle` 在 `cx.defer` 的下一 tick 执行，避免借用重入。
    fn on_recipient_input_event(
        &mut self,
        field: ComposeAddressField,
        event: &InputEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                self.compose_autocomplete_field = Some(field);
                self.schedule_draft_autosave(cx);
                let handle = self.compose_window.unwrap_or(self.window_handle);
                let entity = cx.entity();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        entity.update(cx, |app, cx| app.absorb_recipient_typed(field, window, cx));
                    });
                });
                cx.notify();
            }
            InputEvent::PressEnter { .. } | InputEvent::Blur => {
                if self.compose_autocomplete_field == Some(field) {
                    self.compose_autocomplete_field = None;
                }
                let handle = self.compose_window.unwrap_or(self.window_handle);
                let entity = cx.entity();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        entity.update(cx, |app, cx| app.commit_recipient_typed(field, window, cx));
                    });
                });
                cx.notify();
            }
            _ => {}
        }
    }

    /// 点击胶囊尾部 `×`：删除该地址。
    pub(crate) fn remove_recipient_pill(
        &mut self,
        field: ComposeAddressField,
        idx: usize,
        cx: &mut Context<Self>,
    ) {
        let pills = self.compose_pills_mut(field);
        if idx >= pills.len() {
            return;
        }
        pills.remove(idx);
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 点击胶囊主体：把地址放回输入框继续编辑（对齐原版「点击胶囊可编辑」）。
    pub(crate) fn edit_recipient_pill(
        &mut self,
        field: ComposeAddressField,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pill = {
            let pills = self.compose_pills_mut(field);
            if idx >= pills.len() {
                return;
            }
            pills.remove(idx)
        };
        let input = self.compose_field_input(field);
        let existing = input.read(cx).value().trim().to_string();
        let next = if existing.is_empty() {
            pill.to_field_text()
        } else {
            format!("{}, {}", existing, pill.to_field_text())
        };
        self.compose_pill_resume = Some((field, idx));
        input.update(cx, |state, cx| {
            state.set_value(next, window, cx);
            state.focus(window, cx);
        });
        self.compose_autocomplete_field = Some(field);
        cx.notify();
    }

    /// 点击胶囊上的 `⇄`：移到下一个收件人字段（To -> Cc -> Bcc -> To），
    /// 目标字段为 Cc / Bcc 时自动展开抄送行。
    pub(crate) fn move_recipient_pill(
        &mut self,
        field: ComposeAddressField,
        idx: usize,
        cx: &mut Context<Self>,
    ) {
        let pill = {
            let pills = self.compose_pills_mut(field);
            if idx >= pills.len() {
                return;
            }
            pills.remove(idx)
        };
        let target = field.next();
        let pills = self.compose_pills_mut(target);
        if !pills
            .iter()
            .any(|p| p.address.eq_ignore_ascii_case(&pill.address))
        {
            pills.push(pill);
        }
        if matches!(target, ComposeAddressField::Cc | ComposeAddressField::Bcc) {
            self.compose_show_cc_bcc = true;
        }
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 整体设置某个收件人字段（逗号分隔文本解析为胶囊，输入框清空）。
    fn set_recipient_field_text(
        &mut self,
        field: ComposeAddressField,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pills: Vec<RecipientPill> = split_recipient_parts(text)
            .iter()
            .filter_map(|part| RecipientPill::parse(part))
            .collect();
        *self.compose_pills_mut(field) = pills;
        let input = self.compose_field_input(field);
        input.update(cx, |state, cx| state.set_value("", window, cx));
    }

    /// 清空某个收件人字段（胶囊 + 输入框）。
    fn clear_recipient_field(
        &mut self,
        field: ComposeAddressField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_recipient_field_text(field, "", window, cx);
    }

    fn account_signature_with(
        &self,
        account_id: u32,
        pick: fn(&AccountConfig) -> (String, bool),
    ) -> (String, bool) {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(pick)
            .unwrap_or_default()
    }

    /// 查询指定账号配置的新邮件默认签名，以及它是不是 HTML。
    fn account_signature(&self, account_id: u32) -> (String, bool) {
        self.account_signature_with(account_id, AccountConfig::primary_signature)
    }

    /// 查询指定账号配置的回复/转发默认签名，以及它是不是 HTML。
    fn account_reply_signature(&self, account_id: u32) -> (String, bool) {
        self.account_signature_with(account_id, AccountConfig::reply_signature)
    }

    /// 确保写信自动补全有联系人缓存。
    fn ensure_contacts_loaded(&mut self) {
        if !self.demo_mode && self.known_contacts.is_empty() {
            if let Some(ref w) = self.worker {
                self.contacts_request_generation = self.contacts_request_generation.wrapping_add(1);
                if self.inflight_contacts_requests.len() >= 32 {
                    self.inflight_contacts_requests.pop_front();
                }
                self.inflight_contacts_requests
                    .push_back((self.contacts_request_generation, String::new()));
                w.send(MailRequest::ListKnownContacts {
                    query: String::new(),
                    offset: 0,
                    limit: 500,
                    // 审计第 20 项：写信补全跟随自动收集开关。
                    auto_collect: self.prefs.contacts_auto_collect_senders,
                });
            }
        }
    }

    // ---- WP-10-5：定时发送（Send Later） ----

    /// 定时发送下拉里的预设时间（今晚 / 明早 / 明天下午 / 周六 / 周一），
    /// 与 Snooze 共用同一份时间表（对齐原版 `src/ui/later.rs`）。
    pub(crate) fn compose_later_presets(&self) -> Vec<LaterPreset> {
        compose_schedule::later_presets()
    }

    /// 展开「自定义时间…」输入行，预填下一个整点。
    pub(crate) fn begin_custom_compose_schedule(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let at = (chrono::Local::now() + chrono::Duration::hours(1))
            .format("%Y-%m-%d %H:00")
            .to_string();
        self.compose_schedule_open = true;
        self.compose_schedule_error = None;
        self.compose_schedule_input
            .update(cx, |input, cx| input.set_value(at, window, cx));
        self.compose_schedule_input
            .focus_handle(cx)
            .focus(window, cx);
        cx.notify();
    }

    /// 确认手输的定时时间：解析成功后直接排入发件箱。
    pub(crate) fn confirm_custom_compose_schedule(&mut self, cx: &mut Context<Self>) {
        let text = self.compose_schedule_input.read(cx).value().to_string();
        match compose_schedule::parse_schedule_input(&text, chrono::Local::now()) {
            Ok(at) => {
                self.compose_schedule_error = None;
                self.send_compose_scheduled(at, cx);
            }
            Err(message) => {
                self.compose_schedule_error = Some(SharedString::from(message));
                cx.notify();
            }
        }
    }

    /// 收起自定义时间输入行（不影响已排期的邮件）。
    pub(crate) fn cancel_custom_compose_schedule(&mut self, cx: &mut Context<Self>) {
        self.compose_schedule_open = false;
        self.compose_schedule_error = None;
        cx.notify();
    }

    /// WP-10-5 拖拽上传附件：把拖进写信区的文件追加到附件列表。
    ///
    /// 目录直接忽略（拖一整个文件夹进来没有意义），同名/同路径的跳过，
    /// 避免重复拖入同一份文件把附件列表撑成一串重复项。
    pub(crate) fn attach_dropped_files(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let mut added: Vec<String> = Vec::new();
        for path in paths {
            if path.is_dir() {
                continue;
            }
            let display = path.to_string_lossy().to_string();
            if display.is_empty() || self.compose_attachments.contains(&display) {
                continue;
            }
            self.compose_attachments.push(display.clone());
            added.push(display);
        }
        if !added.is_empty() {
            self.push_compose_or_main_toast(
                "compose-attach-drop",
                ToastKind::Success,
                format!("已添加 {} 个附件", added.len()),
                None,
                cx,
            );
            self.cancel_draft_autosave();
            self.maybe_prompt_cloud_upload(&added, cx);
            cx.notify();
        }
    }

    // ---- 审计第 18 项：超大附件转存 Nextcloud 并插入分享链接 ----

    /// 当前可用的云盘账号：已启用的 Nextcloud（其他提供商本阶段暂未开放）。
    fn ready_cloud_account(&self) -> Option<config::CloudStorageAccount> {
        self.prefs
            .cloud_accounts
            .iter()
            .find(|a| a.enabled && a.provider == "Nextcloud")
            .cloned()
    }

    /// 附件统一入口的超阈值判断：本次新增附件合计体积超过自动上传阈值，
    /// 且配置了可用的 Nextcloud 账号时，只挂出确认横幅（中文说明将上传并
    /// 替换为分享链接），用户确认前不改动任何附件。
    pub(crate) fn maybe_prompt_cloud_upload(
        &mut self,
        added_paths: &[String],
        cx: &mut Context<Self>,
    ) {
        if added_paths.is_empty() || self.ready_cloud_account().is_none() {
            return;
        }
        let paths = added_paths.to_vec();
        let threshold_mb = self.prefs.cloud_auto_upload_threshold_mb;
        let generation = self.compose_session_generation;
        cx.spawn(async move |this, cx| {
            let paths_bg = paths.clone();
            let total_bytes: u64 = cx
                .background_executor()
                .spawn(async move {
                    paths_bg
                        .iter()
                        .map(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
                        .sum()
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.compose_session_generation != generation {
                    return;
                }
                let has_ready_account = app.ready_cloud_account().is_some();
                if cloud_nextcloud::cloud_prompt_decision(
                    threshold_mb,
                    has_ready_account,
                    total_bytes,
                ) == CloudPromptDecision::Prompt
                {
                    let prompt = app.compose_cloud_prompt.get_or_insert_with(Vec::new);
                    for path in &paths {
                        if !prompt.iter().any(|existing| existing == path) {
                            prompt.push(path.clone());
                        }
                    }
                    compose::seed_cloud_prompt_size_cache(prompt, total_bytes);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 用户确认：逐个把待上传附件转存云盘（后台线程），确认前原附件一律保留。
    pub(crate) fn confirm_cloud_upload(&mut self, cx: &mut Context<Self>) {
        let Some(paths) = self.compose_cloud_prompt.take() else {
            return;
        };
        let Some(account) = self.ready_cloud_account() else {
            cx.notify();
            return;
        };
        let generation = self.compose_session_generation;
        self.compose_cloud_busy += paths.len();
        for path in paths {
            self.spawn_cloud_upload(account.clone(), path, generation, cx);
        }
        cx.notify();
    }

    /// 用户取消：保留全部原附件并撤下提示条。
    pub(crate) fn dismiss_cloud_upload(&mut self, cx: &mut Context<Self>) {
        if self.compose_cloud_prompt.take().is_some() {
            cx.notify();
        }
    }

    /// 后台上传单个附件；成功后把分享链接追加到草稿正文并移除对应普通附件。
    ///
    /// 失败、取消或草稿会话已切换时保留原附件；过期上传结果（代际号不匹配）
    /// 一律丢弃，不触碰当前写信内容。
    fn spawn_cloud_upload(
        &mut self,
        account: config::CloudStorageAccount,
        path: String,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let uploaded = secrets::load_cloud_secret_bound(
                        account.id,
                        &account.server_url,
                        &account.username,
                    )
                    .and_then(|secret| {
                        secret.ok_or_else(|| {
                            "云账号尚未配置密码（应用密码），请到设置中补填".to_string()
                        })
                    })
                    .and_then(|secret| {
                        cloud_nextcloud::upload_and_share(
                            &account.server_url,
                            &account.username,
                            &account.bucket_or_path,
                            &secret,
                            std::path::Path::new(&path),
                        )
                    });
                    (path, uploaded)
                })
                .await;
            let Ok(handle) = this.update(cx, |app, cx| {
                if !cloud_nextcloud::upload_result_is_stale(
                    generation,
                    app.compose_session_generation,
                ) {
                    app.compose_cloud_busy = app.compose_cloud_busy.saturating_sub(1);
                    cx.notify();
                }
                app.compose_window.unwrap_or(app.window_handle)
            }) else {
                return;
            };
            let _ = handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |app, cx| {
                    let (path, result) = outcome;
                    // 草稿会话已切换：丢弃过期上传结果，不改动当前写信内容。
                    if cloud_nextcloud::upload_result_is_stale(
                        generation,
                        app.compose_session_generation,
                    ) {
                        return;
                    }
                    match result {
                        Ok(share) => {
                            let before_len = app.compose_attachments.len();
                            app.compose_attachments.retain(|p| *p != path);
                            if app.compose_attachments.len() < before_len {
                                let line = cloud_nextcloud::compose_link_line(
                                    &share.file_name,
                                    &share.url,
                                    share.size_bytes,
                                );
                                let current = app.compose_body.read(cx).value().to_string();
                                let mut updated = current.trim_end().to_string();
                                if updated.is_empty() {
                                    updated = line;
                                } else {
                                    updated.push_str("\n\n");
                                    updated.push_str(&line);
                                }
                                app.compose_body
                                    .update(cx, |s, cx| s.set_value(updated, window, cx));
                                app.schedule_draft_autosave(cx);
                                app.push_compose_or_main_toast(
                                    "cloud-upload-done",
                                    ToastKind::Success,
                                    format!("已上传 {} 并插入分享链接", share.file_name),
                                    None,
                                    cx,
                                );
                            }
                        }
                        Err(err) => {
                            // 上传失败：保留原附件，仅给出明确提示。
                            app.push_compose_or_main_toast(
                                "cloud-upload-fail",
                                ToastKind::Error,
                                format!("云盘上传失败，已保留原附件：{err}"),
                                None,
                                cx,
                            );
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    // ---- 审计第 19 项：翻译（LibreTranslate 最小闭环） ----

    /// 共享后台任务：决策放行后在后台执行器跑一次真实翻译请求，
    /// 回 UI 线程后按目标端写回状态；写信会话已切换的过期回包直接丢弃。
    fn spawn_translation_job(
        &mut self,
        plan: kitemail_mail_core::translate::TranslatePlan,
        text: String,
        target: TranslateTarget,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { kitemail_mail_core::translate::run_translation(&plan, &text) })
                .await;
            let _ = this.update(cx, |app, cx| match target {
                TranslateTarget::Reader(msg_id) => {
                    app.finish_reader_translation(msg_id, generation, result, cx);
                }
                TranslateTarget::Composer => {
                    app.finish_compose_translation(generation, result, cx);
                }
            });
        })
        .detach();
    }

    /// 阅读端入口：点「翻译正文」后按偏好决策，放行则后台翻译整段正文
    /// （不含历史引用；原生卡片暂无选中提取能力，回包卡片上会注明）。
    pub(crate) fn request_reader_translation(
        &mut self,
        msg_id: u32,
        body_text: &str,
        cx: &mut Context<Self>,
    ) {
        let text = crate::ui::translate::translate_main_body(body_text);
        let prefs = &self.prefs;
        let decision = kitemail_mail_core::translate::decide(
            &prefs.translation_engine,
            &prefs.translation_api_url,
            &prefs.translation_target_language,
            true,
            prefs.translation_offer_reader,
            prefs.translation_offer_composer,
            kitemail_mail_core::translate::Surface::Reader,
            &text,
        );
        match decision {
            kitemail_mail_core::translate::Decision::Blocked(reason) => {
                self.push_toast(
                    "translate-blocked",
                    ToastKind::Warning,
                    reason.message(),
                    None,
                    cx,
                );
            }
            kitemail_mail_core::translate::Decision::Plan(plan) => {
                self.reader_translation_generation += 1;
                let generation = self.reader_translation_generation;
                self.reader_translation = Some(crate::ui::translate::ReaderTranslationState {
                    msg_id,
                    generation,
                    run: crate::ui::translate::TranslateRunState::Loading,
                    show_translation: true,
                });
                self.spawn_translation_job(
                    plan,
                    text,
                    TranslateTarget::Reader(msg_id),
                    generation,
                    cx,
                );
                cx.notify();
            }
        }
    }

    /// 阅读端回包：邮件 ID 或代际任一变化（切走邮件 / 又发起新请求）即丢弃。
    fn finish_reader_translation(
        &mut self,
        msg_id: u32,
        generation: u64,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.reader_translation.as_mut() else {
            return;
        };
        if state.msg_id != msg_id || state.generation != generation {
            return;
        }
        state.run = match result {
            Ok(text) => crate::ui::translate::TranslateRunState::Done(text),
            Err(err) => crate::ui::translate::TranslateRunState::Failed(err),
        };
        cx.notify();
    }

    /// 译文 / 原文回切。
    pub(crate) fn toggle_reader_translation_visibility(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.reader_translation.as_mut() {
            state.show_translation = !state.show_translation;
            cx.notify();
        }
    }

    /// 收起阅读端译文卡片。
    pub(crate) fn dismiss_reader_translation(&mut self, cx: &mut Context<Self>) {
        if self.reader_translation.take().is_some() {
            cx.notify();
        }
    }

    /// 写信端入口：拆出 `-- ` 签名块后翻译正文；先出预览，用户确认才应用。
    pub(crate) fn request_compose_translation(&mut self, cx: &mut Context<Self>) {
        let body = self.compose_body.read(cx).value().to_string();
        let (main, _signature) = kitemail_mail_core::translate::split_signature(&body);
        let prefs = &self.prefs;
        let decision = kitemail_mail_core::translate::decide(
            &prefs.translation_engine,
            &prefs.translation_api_url,
            &prefs.translation_target_language,
            true,
            prefs.translation_offer_reader,
            prefs.translation_offer_composer,
            kitemail_mail_core::translate::Surface::Composer,
            &main,
        );
        match decision {
            kitemail_mail_core::translate::Decision::Blocked(reason) => {
                self.push_compose_or_main_toast(
                    "compose-translate-blocked",
                    ToastKind::Warning,
                    reason.message(),
                    None,
                    cx,
                );
            }
            kitemail_mail_core::translate::Decision::Plan(plan) => {
                self.compose_translation_generation += 1;
                let generation = self.compose_translation_generation;
                self.compose_translation = Some(crate::ui::translate::ComposeTranslationState {
                    generation,
                    run: crate::ui::translate::TranslateRunState::Loading,
                    original_body: body,
                    translated_body: String::new(),
                    applied: false,
                });
                self.spawn_translation_job(plan, main, TranslateTarget::Composer, generation, cx);
                cx.notify();
            }
        }
    }

    /// 写信端回包：代际不匹配（写信会话已切换 / 又发起新请求）即丢弃；
    /// 成功时把签名块原样接回译文末尾，进入「先预览再应用」状态。
    fn finish_compose_translation(
        &mut self,
        generation: u64,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.compose_translation.as_mut() else {
            return;
        };
        if state.generation != generation {
            return;
        }
        state.run = match result {
            Ok(text) => {
                let signature =
                    kitemail_mail_core::translate::split_signature(&state.original_body).1;
                state.translated_body =
                    kitemail_mail_core::translate::reattach_signature(&text, signature.as_deref());
                crate::ui::translate::TranslateRunState::Done(state.translated_body.clone())
            }
            Err(err) => crate::ui::translate::TranslateRunState::Failed(err),
        };
        cx.notify();
    }

    /// 应用译文：替换写信正文；签名块在翻译前已拆出、此处原样接回，
    /// 不受译文影响。原文保留在状态里供撤销。
    pub(crate) fn apply_compose_translation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut state) = self.compose_translation.clone() else {
            return;
        };
        if state.applied {
            return;
        }
        let crate::ui::translate::TranslateRunState::Done(translated) = state.run.clone() else {
            return;
        };
        if translated.is_empty() {
            return;
        }
        state.applied = true;
        self.compose_translation = Some(state);
        self.compose_body
            .update(cx, |s, cx| s.set_value(translated, window, cx));
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 撤销：把写信正文恢复为翻译前的原文（译文卡片保留，可再次应用）。
    pub(crate) fn undo_compose_translation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.compose_translation.as_ref() else {
            return;
        };
        if !state.applied {
            return;
        }
        let original = state.original_body.clone();
        if let Some(state) = self.compose_translation.as_mut() {
            state.applied = false;
        }
        self.compose_body
            .update(cx, |s, cx| s.set_value(original, window, cx));
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 放弃写信端译文预览。
    pub(crate) fn dismiss_compose_translation(&mut self, cx: &mut Context<Self>) {
        if self.compose_translation.take().is_some() {
            cx.notify();
        }
    }

    // ---- WP-10-5：写信模板（Save as Template） ----

    /// 把模板内容填回写信器：收件人、主题、正文、正文格式与附件一并恢复。
    pub(crate) fn apply_compose_template(
        &mut self,
        template: &MailTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_recipient_field_text(ComposeAddressField::To, &template.to_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Cc, &template.cc_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Bcc, &template.bcc_addr, window, cx);
        if !template.cc_addr.is_empty() || !template.bcc_addr.is_empty() {
            self.compose_show_cc_bcc = true;
        }
        self.compose_subject.update(cx, |s, cx| {
            s.set_value(template.subject.clone(), window, cx)
        });
        // 正文按模板记录里的格式打开，避免把 Markdown 源当成纯文本发出去。
        self.compose_format = ComposeFormat::from_str_lossy(&template.body_format);
        self.compose_quoted_html = None;
        self.compose_preview = false;
        self.compose_body.update(cx, |s, cx| {
            s.set_value(template.body_text.clone(), window, cx)
        });
        // 附件按路径去重合并，已在信里的不重复添加。
        for path in &template.attachment_paths {
            if !self.compose_attachments.contains(path) {
                self.compose_attachments.push(path.clone());
            }
        }
        self.cancel_draft_autosave();
        self.compose_template_save_open = false;
        self.compose_template_error = None;
        self.compose_field_errors.clear();
        self.push_compose_or_main_toast(
            "compose-template",
            ToastKind::Success,
            format!("已套用模板「{}」", template.name),
            None,
            cx,
        );
        cx.notify();
    }

    /// 展开「存为模板」的名称输入行，默认用当前主题当名称。
    pub(crate) fn begin_save_compose_template(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let subject = self.compose_subject.read(cx).value().trim().to_string();
        let name = if subject.is_empty() {
            "未命名模板".to_string()
        } else {
            subject
        };
        self.compose_template_save_open = true;
        self.compose_template_error = None;
        self.compose_template_name
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.compose_template_name
            .focus_handle(cx)
            .focus(window, cx);
        cx.notify();
    }

    /// 把当前写信内容存成一条新模板。
    pub(crate) fn confirm_save_compose_template(&mut self, cx: &mut Context<Self>) {
        let name = self
            .compose_template_name
            .read(cx)
            .value()
            .trim()
            .to_string();
        if name.is_empty() {
            self.compose_template_error = Some(SharedString::from("请填写模板名称"));
            cx.notify();
            return;
        }
        let template = MailTemplate {
            id: 0,
            name,
            to_addr: self.compose_field_text(ComposeAddressField::To, cx),
            cc_addr: self.compose_field_text(ComposeAddressField::Cc, cx),
            bcc_addr: self.compose_field_text(ComposeAddressField::Bcc, cx),
            subject: self.compose_subject.read(cx).value().to_string(),
            body_text: self.compose_body.read(cx).value().to_string(),
            body_format: self.compose_format.as_str().to_string(),
            attachment_paths: self.compose_attachments.clone(),
            created_at: chrono::Local::now().timestamp(),
        };
        if self.demo_mode {
            self.compose_template_save_open = false;
            self.compose_template_error = None;
            self.push_compose_or_main_toast(
                "compose-template",
                ToastKind::Info,
                format!("演示模式：已模拟保存模板「{}」", template.name),
                None,
                cx,
            );
            cx.notify();
            return;
        }
        let result = self
            .worker
            .as_ref()
            .ok_or_else(|| "邮件后台线程不可用".to_string())
            .and_then(|w| w.send_checked(MailRequest::SaveTemplate { template }));
        match result {
            Ok(()) => {
                self.compose_template_save_open = false;
                self.compose_template_error = None;
                self.push_compose_or_main_toast(
                    "compose-template",
                    ToastKind::Success,
                    "模板已保存",
                    None,
                    cx,
                );
            }
            Err(message) => {
                self.compose_template_error = Some(SharedString::from(message));
            }
        }
        cx.notify();
    }

    /// 收起「存为模板」的名称输入行。
    pub(crate) fn cancel_save_compose_template(&mut self, cx: &mut Context<Self>) {
        self.compose_template_save_open = false;
        self.compose_template_error = None;
        cx.notify();
    }

    /// 删除一条模板（下拉里每项的「删除」）。
    pub(crate) fn delete_compose_template(&mut self, template_id: u32, cx: &mut Context<Self>) {
        self.templates.retain(|t| t.id != template_id);
        if self.demo_mode {
            cx.notify();
            return;
        }
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_checked(MailRequest::DeleteTemplate { template_id });
        }
        cx.notify();
    }

    // ---- WP-10-4：内联上下分屏回复与独立写信窗口 ----

    pub(crate) fn has_active_compose(&self) -> bool {
        compose_session_active(self.right_mode, self.compose_detached)
    }

    fn is_selected_message_ready_for_popout(&self, message_id: u32) -> bool {
        is_selected_message_ready_for_popout(
            self.selected_message.as_ref().map(|m| m.id),
            message_id,
            self.pending_body_message_id,
            self.selected_message_is_placeholder,
        )
    }

    pub(crate) fn unregister_popout_message_window(
        &mut self,
        message_id: u32,
        handle: Option<AnyWindowHandle>,
    ) {
        let should_remove = match (self.popout_message_windows.get(&message_id), handle) {
            (Some(current), Some(target)) => *current == target,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if should_remove {
            self.popout_message_windows.remove(&message_id);
            self.popout_sync_patches.remove(&message_id);
        }
    }

    pub(crate) fn popout_sync_state(&self, message_id: u32) -> PopoutSyncPatch {
        let mut patch = self
            .popout_sync_patches
            .get(&message_id)
            .cloned()
            .unwrap_or_default();
        if patch.flagged.is_none() {
            patch.flagged = self
                .selected_message
                .as_ref()
                .filter(|d| d.id == message_id)
                .map(|d| d.flagged)
                .or_else(|| self.find_list_summary(message_id).map(|m| m.flagged));
        }
        if patch.unread.is_none() {
            patch.unread = self.find_list_summary(message_id).map(|m| m.unread);
        }
        if patch.folder_path.is_none() {
            patch.folder_path = self
                .selected_message
                .as_ref()
                .filter(|d| d.id == message_id)
                .map(|d| d.folder_path.clone())
                .or_else(|| {
                    self.find_list_summary(message_id)
                        .map(|m| m.folder_path.clone())
                });
        }
        patch
    }

    /// 发送日历邀请回复（RFC 5546 `METHOD:REPLY`）：在后台生成 `.ics` 附件并经统一发信队列发出。
    pub(crate) fn reply_to_calendar_invite(
        &mut self,
        account_id: u32,
        message_id: u32,
        invite: &kitemail_mail_core::invite::Invite,
        status: &str,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            self.push_toast(
                "ics-reply-demo",
                ToastKind::Info,
                "演示模式下无法实际发送日程回复",
                None,
                cx,
            );
            return;
        }
        let organizer_email = invite
            .organizer
            .as_ref()
            .map(|o| o.email.trim().to_string())
            .unwrap_or_default();
        if organizer_email.is_empty() || !organizer_email.contains('@') {
            self.push_toast(
                "ics-reply-no-org",
                ToastKind::Warning,
                "此日程邀请缺少组织者邮箱，无法发送回复",
                None,
                cx,
            );
            return;
        }
        let Some(acc) = self
            .accounts
            .iter()
            .find(|a| a.id == account_id && a.enabled)
            .or_else(|| self.accounts.iter().find(|a| a.enabled))
            .cloned()
        else {
            self.push_toast(
                "ics-reply-no-account",
                ToastKind::Warning,
                "未找到可用发信账号，无法发送日程回复",
                None,
                cx,
            );
            return;
        };

        let status_label = match status {
            "ACCEPTED" => "已接受",
            "TENTATIVE" => "暂定",
            "DECLINED" => "已拒绝",
            _ => status,
        };
        let ics_payload =
            kitemail_mail_core::invite::reply_ics(invite, &acc.display_name, &acc.email, status);
        let summary_clean = invite.summary.trim();
        let subject = if summary_clean.is_empty() {
            format!("日程回复：{status_label}")
        } else {
            format!("{status_label}：{summary_clean}")
        };
        let body = if summary_clean.is_empty() {
            format!("已回复日程邀请：{status_label}。")
        } else {
            format!("已回复日程邀请「{summary_clean}」：{status_label}。")
        };
        let in_reply_to = self
            .selected_message
            .as_ref()
            .and_then(|d| {
                if d.id == message_id {
                    Some(d.rfc_message_id.clone())
                } else {
                    d.thread_messages
                        .iter()
                        .find(|tm| tm.id == message_id)
                        .map(|tm| tm.rfc_message_id.clone())
                }
            })
            .unwrap_or_default();
        let token = self.next_send_token;
        self.next_send_token = self.next_send_token.wrapping_add(1).max(1);
        let acc_id = acc.id;
        let from_addr = if acc.display_name.trim().is_empty() {
            acc.email.clone()
        } else {
            format!("{} <{}>", acc.display_name.trim(), acc.email)
        };
        let status_owned = status_label.to_string();

        cx.spawn(async move |this, cx| {
            let write_res = cx
                .background_executor()
                .spawn(async move {
                    let dir = std::env::temp_dir().join("kitemail-invite-replies");
                    std::fs::create_dir_all(&dir)?;
                    let path = dir.join(format!("invite-reply-{message_id}-{token}.ics"));
                    std::fs::write(&path, ics_payload.as_bytes())?;
                    Ok::<String, std::io::Error>(path.to_string_lossy().to_string())
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.app_locked {
                    return;
                }
                let ics_path = match write_res {
                    Ok(p) => p,
                    Err(e) => {
                        app.push_toast(
                            "ics-reply-err",
                            ToastKind::Error,
                            format!("生成日程回复附件失败：{e}"),
                            None,
                            cx,
                        );
                        return;
                    }
                };
                let draft = ComposeDraft {
                    to: organizer_email.clone(),
                    cc: String::new(),
                    bcc: String::new(),
                    subject,
                    body,
                    in_reply_to,
                    from_addr,
                    reply_to: String::new(),
                    body_format: ComposeFormat::Plain.as_str().to_string(),
                    body_html: None,
                    attachment_paths: vec![ics_path],
                };
                let request = MailRequest::SendDraft {
                    account_id: acc_id,
                    draft: draft.clone(),
                    local_draft_id: None,
                    undo_token: token,
                    timing: SendTiming::Immediate,
                };
                let result = app
                    .worker
                    .as_ref()
                    .ok_or_else(|| "邮件后台线程不可用".to_string())
                    .and_then(|w| w.send_checked(request));
                if let Err(err) = result {
                    app.push_toast(
                        "ics-reply-err",
                        ToastKind::Error,
                        format!("发送日程回复失败：{err}"),
                        None,
                        cx,
                    );
                    return;
                }
                app.pending_sends.push(PendingSend {
                    token,
                    account_id: acc_id,
                    draft,
                    local_draft_id: None,
                    total_delay_secs: 0,
                    deadline_utc_secs: None,
                    scheduled_at: None,
                    origin: SendOrigin::MainWindow,
                    outbox_id: None,
                    undo_requested: false,
                    commit_requested: false,
                    sending_now: false,
                    enqueue_failed: None,
                });
                app.push_toast(
                    format!("ics-reply-{message_id}"),
                    ToastKind::Success,
                    format!("已发送日程回复（{status_owned}）给 {organizer_email}"),
                    None,
                    cx,
                );
                cx.notify();
            });
        })
        .detach();
    }

    /// 进入写信会话时决定挂载方式。
    ///
    /// 对齐原版 "where composers live"（`src/app/compose_host.rs`）：
    /// - `split = true`（回复 / 回复全部 / 转发 / 作为新邮件编辑）且偏好
    ///   `reply_inline` 打开、阅读器里还留着一封可对照的邮件时，写信面板贴在
    ///   分屏上半部分（默认落点），原邮件在下方对照，中间带可拖拽的 `.split-grab-pill`；
    /// - `split = false`（新写信 / 打开草稿 / 撤销发送回填）时整栏呈现。
    ///
    /// 若此时写信正弹在独立窗口里，先把窗口收回，避免同一份表单在两处渲染。
    fn begin_compose_session(&mut self, split: bool, cx: &mut Context<Self>) {
        self.compose_session_generation += 1;
        self.compose_cloud_busy = 0;
        self.compose_preview = false;
        if self.compose_detached {
            self.close_compose_window(cx);
        }
        self.compose_detached = false;
        // 定时发送 / 存模板都是「这一次写信」的一次性动作，新会话重新收起。
        self.compose_schedule_open = false;
        self.compose_schedule_error = None;
        self.compose_template_save_open = false;
        self.compose_split = should_use_compose_split(
            split,
            self.prefs.reply_inline,
            self.selected_message.is_some(),
        );
        if self.compose_split_height < COMPOSE_SPLIT_MIN_HEIGHT {
            self.compose_split_height = COMPOSE_SPLIT_DEFAULT_HEIGHT;
        }
    }

    /// 内联分屏把手移动：写信面板贴顶，高度 = 指针 y − 分屏容器顶；
    /// 下方阅读器保底 [`COMPOSE_SPLIT_READER_MIN_HEIGHT`]。
    fn on_compose_split_drag_move(
        &mut self,
        event: &DragMoveEvent<ComposeSplitDrag>,
        cx: &mut Context<Self>,
    ) {
        let pointer_y = event.event.position.y.as_f32();
        let container_top = event.bounds.top().as_f32();
        let container_height = event.bounds.size.height.as_f32();
        let max =
            (container_height - COMPOSE_SPLIT_READER_MIN_HEIGHT).max(COMPOSE_SPLIT_MIN_HEIGHT);
        let next = (pointer_y - container_top).clamp(COMPOSE_SPLIT_MIN_HEIGHT, max);
        if (next - self.compose_split_height).abs() < 0.01 {
            return;
        }
        self.compose_split_height = next;
        cx.notify();
    }

    /// 把当前写信会话弹出为独立窗口（写信栏右上角 `↗`）。
    ///
    /// 独立窗口直接渲染同一份 [`HylkiApp`] 写信状态（对齐设置窗口的做法），
    /// 所以草稿自动保存、发送、附件等逻辑无需复制；主窗口同时回到阅读器。
    pub(crate) fn pop_out_compose(&mut self, cx: &mut Context<Self>) {
        if self.app_locked {
            return;
        }
        if self.compose_detached {
            if let Some(handle) = self.compose_window {
                let app_entity = cx.entity();
                cx.defer(move |cx| {
                    if app_entity.read(cx).app_locked {
                        return;
                    }
                    let _ = handle.update(cx, |_, window, _| window.activate_window());
                });
            }
            return;
        }
        self.close_compose_window(cx);
        self.compose_detached = true;
        self.compose_split = false;
        // 独立窗口写信时，主窗口保持在阅读模式，不展示回信页面。
        self.right_mode = RightPaneMode::Reader;

        let subject = self.compose_subject.read(cx).value().to_string();
        let title = if subject.trim().is_empty() {
            "写邮件".to_string()
        } else {
            subject
        };
        let generation = self.compose_session_generation;
        let app_entity = cx.entity();
        let centered = Bounds::centered(None, size(px(780.0), px(700.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(centered)),
            titlebar: Some(TitlebarOptions {
                title: Some(title.clone().into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            ..Default::default()
        };
        // 独立窗口首帧渲染会借用主窗口实体，等当前更新释放实体借用后再打开，避免重入 panic。
        let app_entity_for_new = app_entity.clone();
        cx.defer(move |cx| {
            let still_valid = {
                let app = app_entity.read(cx);
                !app.app_locked
                    && app.compose_session_generation == generation
                    && app.compose_detached
            };
            if !still_valid {
                return;
            }
            let opened = gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title(&title);
                cx.new(|cx| ComposeWindow::new(app_entity_for_new, window, cx))
            });
            match opened {
                Ok((handle, _entity)) => {
                    #[cfg(target_os = "windows")]
                    crate::apply_window_icon();
                    let _ = app_entity.update(cx, |app, cx| {
                        if app.app_locked {
                            app.compose_detached = false;
                            cx.defer(move |cx| {
                                let _ = handle.update(cx, |_, window, _| window.remove_window());
                            });
                            return;
                        }
                        app.compose_window = Some(handle);
                        app.compose_detached = true;
                        cx.notify();
                    });
                }
                Err(err) => {
                    let _ = app_entity.update(cx, |app, cx| {
                        app.compose_detached = false;
                        app.push_toast(
                            "popout-compose-fail",
                            ToastKind::Error,
                            format!("无法打开独立写信窗口：{err}"),
                            None,
                            cx,
                        );
                        cx.notify();
                    });
                }
            }
        });
        cx.notify();
    }

    /// 把独立窗口里的写信收回主窗口（`↙` 按钮）。
    pub(crate) fn attach_compose_back(&mut self, cx: &mut Context<Self>) {
        self.close_compose_window(cx);
        self.right_mode = RightPaneMode::Compose;
        cx.notify();
    }

    /// 结束写信会话：清掉分屏 / 独立窗口形态，回到阅读器。
    /// 发送成功、放弃、保存草稿退出三条路径共用。
    fn finish_compose_session(&mut self, cx: &mut Context<Self>) {
        self.compose_session_generation += 1;
        self.compose_cloud_busy = 0;
        self.compose_split = false;
        self.compose_preview = false;
        // 离开写信会话：撤下超阈值云盘上传提示；仍在后台上传的结果因代际号
        // 变化会被丢弃，不改动后续写信内容。
        self.compose_cloud_prompt = None;
        // 审计第 19 项：写信端翻译预览同样随会话结束撤下；仍在途的翻译回包
        // 因代际号变化会被丢弃。
        self.compose_translation = None;
        self.compose_translation_generation += 1;
        #[cfg(windows)]
        {
            if let Some((_, ref host)) = self.compose_preview_webview {
                host.set_visible(false);
            }
            self.compose_preview_webview = None;
            self.compose_preview_webview_key = None;
        }
        self.right_mode = RightPaneMode::Reader;
        if self.compose_detached || self.compose_window.is_some() {
            self.close_compose_window(cx);
        }
    }

    /// 关掉残留的独立写信窗口（新写信会话抢占 / 发送 / 放弃 / 收回前调用）。
    fn close_compose_window(&mut self, cx: &mut Context<Self>) {
        self.compose_detached = false;
        if let Some(handle) = self.compose_window.take() {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            });
        }
    }

    pub(crate) fn start_new_compose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.main_view = MainContentView::Mail;
        // P3：从浮层侧栏 / 窄轨发起写信时同步收起浮层。
        self.close_sidebar_peek();
        let preferred_id = if !self.prefs.compose_default_from.trim().is_empty() {
            self.accounts
                .iter()
                .find(|a| {
                    a.enabled
                        && a.email
                            .eq_ignore_ascii_case(self.prefs.compose_default_from.trim())
                })
                .map(|a| a.id)
        } else {
            None
        };
        self.compose_account_id = preferred_id
            .or_else(|| {
                self.accounts
                    .iter()
                    .find(|a| a.enabled)
                    .or_else(|| self.accounts.first())
                    .map(|a| a.id)
            })
            .unwrap_or(1);
        self.compose_draft_id = None;
        self.compose_in_reply_to.clear();
        self.compose_attachments.clear();
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_quoted_html = None;
        self.compose_attachment_reminder = None;
        self.pending_forward_msg_id = None;
        self.compose_autocomplete_field = None;
        self.begin_compose_autosave_tracking();
        self.reset_compose_identity(window, cx);
        let (signature_body, signature_is_html) = self.account_signature(self.compose_account_id);
        let initial_body = append_signature_with_dashes(
            "",
            &signature_body,
            signature_is_html,
            self.prefs.signature_dashes,
            self.compose_format,
        );
        self.clear_recipient_field(ComposeAddressField::To, window, cx);
        self.clear_recipient_field(ComposeAddressField::Cc, window, cx);
        self.clear_recipient_field(ComposeAddressField::Bcc, window, cx);
        self.compose_show_cc_bcc = false;
        self.compose_subject
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.compose_body
            .update(cx, |s, cx| s.set_value(initial_body, window, cx));
        // WP-10-4：新写信没有可对照的原邮件，独占右栏。
        self.begin_compose_session(false, cx);
        self.right_mode = RightPaneMode::Compose;
        self.ensure_contacts_loaded();
        if !self.prefs.compose_inline {
            self.pop_out_compose(cx);
        }
        cx.notify();
    }

    // ---- F-4 写信草稿 5 秒防抖自动保存 ----

    /// 进入写信页（新写信 / 回复 / 转发 / 打开草稿）时重置自动保存跟踪。
    fn begin_compose_autosave_tracking(&mut self) {
        self.compose_autosave_generation += 1;
        self.compose_autosave_dirty = false;
        self.compose_autosave_pending = false;
        self.compose_autosaved_new = false;
        self.compose_autosaved_at = None;
    }

    /// 离开写信流程（发送 / 取消 / 存草稿退出）时清除挂起的自动保存。
    fn cancel_draft_autosave(&mut self) {
        self.compose_autosave_generation += 1;
        self.compose_autosave_dirty = false;
        self.compose_autosave_pending = false;
    }

    /// 内容变更后重置 5 秒防抖定时器：代际号 +1 使旧定时器醒来后失效，
    /// 5 秒内无新输入才真正执行静默保存（demo 模式无本地草稿库，跳过）。
    pub(crate) fn schedule_draft_autosave(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        self.compose_autosave_dirty = true;
        self.compose_autosave_generation += 1;
        let generation = self.compose_autosave_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = this.update(cx, |app, cx| {
                if app.compose_autosave_generation == generation
                    && app.compose_autosave_dirty
                    && app.has_active_compose()
                {
                    app.autosave_draft_now(cx);
                }
            });
        })
        .detach();
    }

    /// 立即执行一次静默草稿保存（`AutosaveLocalDraft`，不回发状态行）。
    fn autosave_draft_now(&mut self, cx: &mut Context<Self>) {
        self.compose_autosave_dirty = false;
        self.compose_autosave_pending = true;
        let draft = LocalDraft {
            id: self.compose_draft_id.unwrap_or(0),
            account_id: self.compose_account_id,
            to_addr: self.compose_field_text(ComposeAddressField::To, cx),
            cc_addr: self.compose_field_text(ComposeAddressField::Cc, cx),
            bcc_addr: self.compose_field_text(ComposeAddressField::Bcc, cx),
            subject: self.compose_subject.read(cx).value().to_string(),
            body_text: self.compose_body.read(cx).value().to_string(),
            in_reply_to: self.compose_in_reply_to.clone(),
            from_addr: self.compose_from_addr.clone(),
            reply_to: self.compose_reply_to.read(cx).value().to_string(),
            body_format: self.compose_format.as_str().to_string(),
            attachment_paths: self.compose_attachments.clone(),
            updated_at: 0,
        };
        if let Some(ref w) = self.worker {
            w.send(MailRequest::AutosaveLocalDraft { draft });
        }
    }

    pub(crate) fn start_popout_compose_from_message(
        &mut self,
        detail: impl Into<Arc<MessageDetail>>,
        kind: PopoutReplyKind,
        cx: &mut Context<Self>,
    ) -> bool {
        let detail = detail.into();
        if self.has_active_compose() && self.compose_has_unsaved_content(cx) {
            self.push_toast(
                "compose-busy",
                ToastKind::Warning,
                "当前写信尚未完成，请先发送、存草稿或取消",
                Some(ToastAction {
                    label: "回到当前草稿".into(),
                    primary: true,
                    kind: ToastActionKind::FocusActiveCompose,
                }),
                cx,
            );
            if let Some(handle) = self.compose_window {
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, _| window.activate_window());
                });
            }
            cx.notify();
            return false;
        }
        self.unregister_popout_message_window(detail.id, None);
        let entity = cx.entity();
        let handle = self.window_handle;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                entity.update(cx, |app, cx| {
                    let ok = match kind {
                        PopoutReplyKind::Reply => app.start_reply(&detail, window, cx),
                        PopoutReplyKind::ReplyAll => app.start_reply_all(&detail, window, cx),
                        PopoutReplyKind::Forward => app.start_forward(&detail, window, cx),
                    };
                    if ok && !app.compose_detached {
                        app.pop_out_compose(cx);
                    }
                });
            });
        });
        true
    }

    pub(crate) fn start_reply(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.start_reply_with(detail, "Re:", &detail.sender, window, cx)
    }

    /// 回复全部：收件人 = 原发件人 + 原收件人（沿用现有写信状态，无新 API）。
    pub(crate) fn start_reply_all(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut to = detail.sender.clone();
        let recipients = detail.recipients.trim();
        if !recipients.is_empty() {
            to.push_str(", ");
            to.push_str(recipients);
        }
        self.start_reply_with(detail, "Re:", &to, window, cx)
    }

    /// 转发：主题加 Fwd: 前缀，正文引用原邮件，收件人留空，并自动携带原邮件已缓存附件。
    pub(crate) fn start_forward(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // WP-10-4：内联分屏时原邮件仍在眼前，回复 / 转发按钮随时可点；
        // 当前写信已有内容时先拦下，避免一次误点把正在写的正文换掉。
        if self.has_active_compose() && self.compose_has_unsaved_content(cx) {
            self.push_toast(
                "compose-busy",
                ToastKind::Warning,
                "当前写信尚未完成，请先发送、存草稿或取消",
                Some(ToastAction {
                    label: "回到当前草稿".into(),
                    primary: true,
                    kind: ToastActionKind::FocusActiveCompose,
                }),
                cx,
            );
            cx.notify();
            return false;
        }
        let forward_subject = if detail.subject.to_lowercase().starts_with("fwd:") {
            detail.subject.clone()
        } else {
            format!("Fwd: {}", detail.subject)
        };
        let quoted = format!(
            "\n\n------------------ 转发邮件 ------------------\n发件人：{}\n时间：{}\n主题：{}\n\n{}",
            detail.sender, detail.date_display, detail.subject, detail.body_text
        );
        self.compose_account_id = detail.account_id;
        self.compose_draft_id = None;
        self.compose_in_reply_to.clear();
        self.compose_attachments.clear();
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_attachment_reminder = None;
        self.pending_forward_msg_id = Some(detail.id);
        self.compose_autocomplete_field = None;
        self.begin_compose_autosave_tracking();
        self.reset_compose_identity(window, cx);
        self.clear_recipient_field(ComposeAddressField::To, window, cx);
        self.clear_compose_cc_bcc(window, cx);
        self.compose_subject
            .update(cx, |s, cx| s.set_value(forward_subject, window, cx));
        let (signature_body, signature_is_html) = self.account_reply_signature(detail.account_id);
        let trailing_signature = if self.prefs.signature_above_quote {
            None
        } else {
            let block = signature::signature_for(
                self.compose_format,
                &signature_body,
                signature_is_html,
                self.prefs.signature_dashes,
            );
            (!block.is_empty()).then_some(block)
        };
        self.compose_quoted_html = detail
            .body_html
            .as_deref()
            .filter(|h| !h.trim().is_empty())
            .map(|h| ComposeQuotedHtml {
                separator: "------------------ 转发邮件 ------------------".to_string(),
                html: h.to_string(),
                is_forward: true,
                trailing_signature,
            });
        let body_with_sig = insert_signature_with_quote(
            &quoted,
            &signature_body,
            signature_is_html,
            self.prefs.signature_above_quote,
            self.prefs.signature_dashes,
            self.compose_format,
        );
        self.compose_body
            .update(cx, |s, cx| s.set_value(body_with_sig, window, cx));
        // WP-10-4：转发时原邮件留在阅读器上半部分对照（偏好可关）。
        self.begin_compose_session(true, cx);
        self.right_mode = RightPaneMode::Compose;
        self.ensure_contacts_loaded();

        if !detail.attachments.is_empty() {
            if self.demo_mode {
                let detail_id = detail.id;
                let filenames: Vec<String> = detail
                    .attachments
                    .iter()
                    .map(|a| a.filename.clone())
                    .collect();
                let generation = self.compose_session_generation;
                cx.spawn(async move |this, cx| {
                    let paths = cx
                        .background_executor()
                        .spawn(async move {
                            let dest_dir =
                                std::env::temp_dir().join(format!("kitemail-forward-{detail_id}"));
                            let mut out = Vec::new();
                            if std::fs::create_dir_all(&dest_dir).is_ok() {
                                for filename in filenames {
                                    let path = dest_dir.join(&filename);
                                    if std::fs::write(&path, format!("Demo attachment: {filename}"))
                                        .is_ok()
                                    {
                                        out.push(path.to_string_lossy().to_string());
                                    }
                                }
                            }
                            out
                        })
                        .await;
                    let _ = this.update(cx, |app, cx| {
                        if app.compose_session_generation != generation {
                            return;
                        }
                        for p in paths {
                            if !app.compose_attachments.contains(&p) {
                                app.compose_attachments.push(p);
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            } else if let Some(ref w) = self.worker {
                w.send(MailRequest::ExportForwardAttachments {
                    message_id: detail.id,
                });
            }
        }
        if !self.prefs.reply_inline {
            self.pop_out_compose(cx);
        } else {
            window.activate_window();
            #[cfg(windows)]
            crate::webview_host::WebViewHost::focus_host_window(window);
            self.compose_to.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
        true
    }

    /// WP-08：作为新邮件编辑（保留原主题、收件人与正文，打开新写信面板）。
    pub(crate) fn start_edit_as_new(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose_account_id = detail.account_id;
        self.compose_draft_id = None;
        self.compose_in_reply_to.clear();
        self.compose_attachments.clear();
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_quoted_html = None;
        self.compose_attachment_reminder = None;
        self.pending_forward_msg_id = None;
        self.compose_autocomplete_field = None;
        self.begin_compose_autosave_tracking();
        self.reset_compose_identity(window, cx);
        self.set_recipient_field_text(ComposeAddressField::To, &detail.recipients, window, cx);
        self.clear_compose_cc_bcc(window, cx);
        self.compose_subject
            .update(cx, |s, cx| s.set_value(detail.subject.clone(), window, cx));
        self.compose_body.update(cx, |s, cx| {
            s.set_value(detail.body_text.clone(), window, cx)
        });
        // WP-10-4：作为新邮件编辑同样保留原邮件对照。
        self.begin_compose_session(true, cx);
        self.right_mode = RightPaneMode::Compose;
        self.ensure_contacts_loaded();
        if !self.prefs.reply_inline {
            self.pop_out_compose(cx);
        }
        cx.notify();
    }

    /// start_reply / start_reply_all 的共用主体。
    fn start_reply_with(
        &mut self,
        detail: &MessageDetail,
        prefix: &str,
        to: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // WP-10-4：内联分屏时原邮件仍在眼前，回复 / 转发按钮随时可点；
        // 当前写信已有内容时先拦下，避免一次误点把正在写的正文换掉。
        if self.has_active_compose() && self.compose_has_unsaved_content(cx) {
            self.push_toast(
                "compose-busy",
                ToastKind::Warning,
                "当前写信尚未完成，请先发送、存草稿或取消",
                Some(ToastAction {
                    label: "回到当前草稿".into(),
                    primary: true,
                    kind: ToastActionKind::FocusActiveCompose,
                }),
                cx,
            );
            cx.notify();
            return false;
        }
        let reply_subject = if detail
            .subject
            .to_lowercase()
            .starts_with(&prefix.to_lowercase())
        {
            detail.subject.clone()
        } else {
            format!("{} {}", prefix, detail.subject)
        };
        let header = format_reply_header(
            &self.prefs.reply_header_template,
            &detail.sender,
            &detail.date_display,
            &detail.subject,
        );
        let quoted = format!("\n\n{header}\n\n{}", detail.body_text);
        self.compose_account_id = detail.account_id;
        self.compose_draft_id = None;
        self.compose_in_reply_to = detail.rfc_message_id.clone();
        self.compose_attachments.clear();
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_attachment_reminder = None;
        self.pending_forward_msg_id = None;
        self.compose_autocomplete_field = None;
        self.begin_compose_autosave_tracking();
        self.reset_compose_identity(window, cx);
        self.set_recipient_field_text(ComposeAddressField::To, to, window, cx);
        self.clear_compose_cc_bcc(window, cx);
        self.compose_subject
            .update(cx, |s, cx| s.set_value(reply_subject, window, cx));
        let (signature_body, signature_is_html) = self.account_reply_signature(detail.account_id);
        let trailing_signature = if self.prefs.signature_above_quote {
            None
        } else {
            let block = signature::signature_for(
                self.compose_format,
                &signature_body,
                signature_is_html,
                self.prefs.signature_dashes,
            );
            (!block.is_empty()).then_some(block)
        };
        let reply_separator = header
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_string();
        self.compose_quoted_html = detail
            .body_html
            .as_deref()
            .filter(|h| !h.trim().is_empty() && !reply_separator.is_empty())
            .map(|h| ComposeQuotedHtml {
                separator: reply_separator,
                html: h.to_string(),
                is_forward: false,
                trailing_signature,
            });
        let body_with_sig = insert_signature_with_quote(
            &quoted,
            &signature_body,
            signature_is_html,
            self.prefs.signature_above_quote,
            self.prefs.signature_dashes,
            self.compose_format,
        );
        self.compose_body
            .update(cx, |s, cx| s.set_value(body_with_sig, window, cx));
        // WP-10-4：回复 / 回复全部默认把原邮件留在上半部分（对齐原版 reader-split）。
        self.begin_compose_session(true, cx);
        self.right_mode = RightPaneMode::Compose;
        self.ensure_contacts_loaded();
        if !self.prefs.reply_inline {
            self.pop_out_compose(cx);
        } else {
            window.activate_window();
            #[cfg(windows)]
            crate::webview_host::WebViewHost::focus_host_window(window);
            self.compose_body.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
        true
    }

    /// 判断当前写信表单是否存在未保存内容。
    pub(crate) fn compose_has_unsaved_content(&self, cx: &Context<Self>) -> bool {
        has_unsaved_compose_content(
            &self.compose_field_text(ComposeAddressField::To, cx),
            &self.compose_field_text(ComposeAddressField::Cc, cx),
            &self.compose_field_text(ComposeAddressField::Bcc, cx),
            self.compose_subject.read(cx).value().as_ref(),
            self.compose_body.read(cx).value().as_ref(),
            self.compose_attachments.len(),
        )
    }

    /// 点击「取消」或按 Esc 尝试离开写信页：有内容时弹出内联确认条；
    /// 已在确认态再次按 Esc 则继续编辑（与 Linux 一致）。
    pub(crate) fn request_close_compose(&mut self, cx: &mut Context<Self>) {
        if self.compose_confirm_discard {
            self.compose_confirm_discard = false;
            cx.notify();
            return;
        }
        if self.compose_has_unsaved_content(cx) {
            self.compose_confirm_discard = true;
            cx.notify();
        } else {
            self.discard_compose(cx);
        }
    }

    /// 放弃当前写信内容并返回阅读态。
    /// F-4：若该草稿此前由自动保存静默创建，则连同删除（避免留下孤儿草稿）。
    pub(crate) fn discard_compose(&mut self, cx: &mut Context<Self>) {
        self.cancel_draft_autosave();
        if self.compose_autosaved_new {
            if let Some(draft_id) = self.compose_draft_id.take() {
                if let Some(ref w) = self.worker {
                    w.send(MailRequest::DeleteLocalDraft { draft_id });
                }
            }
            self.compose_autosaved_new = false;
            self.compose_autosaved_at = None;
        }
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_quoted_html = None;
        self.compose_attachment_reminder = None;
        self.pending_forward_msg_id = None;
        self.compose_autocomplete_field = None;
        self.finish_compose_session(cx);
        self.right_mode = RightPaneMode::Reader;
        cx.notify();
    }

    /// 保存为草稿并退出写信页。
    pub(crate) fn save_draft_and_close_compose(&mut self, cx: &mut Context<Self>) {
        self.cancel_draft_autosave();
        self.save_local_draft(cx);
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_quoted_html = None;
        self.compose_attachment_reminder = None;
        self.pending_forward_msg_id = None;
        self.compose_autocomplete_field = None;
        self.finish_compose_session(cx);
        self.right_mode = RightPaneMode::Reader;
        cx.notify();
    }

    /// 点击收件人联系人补全建议项：补全当前段并立即转成胶囊。
    pub(crate) fn apply_contact_suggestion(
        &mut self,
        field: ComposeAddressField,
        contact: &KnownContact,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.compose_field_input(field);
        let current = target.read(cx).value().to_string();
        let next = apply_contact_completion(&current, contact);
        target.update(cx, |s, cx| s.set_value(next, window, cx));
        self.compose_autocomplete_field = None;
        self.commit_recipient_typed(field, window, cx);
    }

    /// 清空 Cc / Bcc 输入（新写信 / 回复 / 转发入口共用）。
    fn clear_compose_cc_bcc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_recipient_field(ComposeAddressField::Cc, window, cx);
        self.clear_recipient_field(ComposeAddressField::Bcc, window, cx);
        self.compose_show_cc_bcc = false;
    }

    pub(crate) fn open_local_draft(
        &mut self,
        draft: &LocalDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose_account_id = draft.account_id;
        self.compose_draft_id = Some(draft.id);
        self.compose_in_reply_to = draft.in_reply_to.clone();
        self.compose_attachments = draft.attachment_paths.clone();
        self.begin_compose_autosave_tracking();
        self.set_recipient_field_text(ComposeAddressField::To, &draft.to_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Cc, &draft.cc_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Bcc, &draft.bcc_addr, window, cx);
        self.restore_compose_identity(&draft.from_addr, &draft.reply_to, window, cx);
        self.compose_show_cc_bcc = !draft.cc_addr.trim().is_empty()
            || !draft.bcc_addr.trim().is_empty()
            || !draft.reply_to.trim().is_empty();
        self.compose_subject
            .update(cx, |s, cx| s.set_value(draft.subject.clone(), window, cx));
        // WP-10-3：草稿里记着正文格式，按原格式打开，避免把 Markdown 源当成纯文本。
        self.compose_format = ComposeFormat::from_str_lossy(&draft.body_format);
        self.compose_quoted_html = None;
        self.compose_body
            .update(cx, |s, cx| s.set_value(draft.body_text.clone(), window, cx));
        // WP-10-4：草稿自带头与正文，整栏呈现。
        self.begin_compose_session(false, cx);
        self.right_mode = RightPaneMode::Compose;
        cx.notify();
    }

    pub(crate) fn save_local_draft(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.push_compose_or_main_toast(
                "draft-save-demo",
                ToastKind::Info,
                "演示模式下不支持写入本地草稿数据库",
                None,
                cx,
            );
            cx.notify();
            return;
        }
        let draft = LocalDraft {
            id: self.compose_draft_id.unwrap_or(0),
            account_id: self.compose_account_id,
            to_addr: self.compose_field_text(ComposeAddressField::To, cx),
            cc_addr: self.compose_field_text(ComposeAddressField::Cc, cx),
            bcc_addr: self.compose_field_text(ComposeAddressField::Bcc, cx),
            subject: self.compose_subject.read(cx).value().to_string(),
            body_text: self.compose_body.read(cx).value().to_string(),
            in_reply_to: self.compose_in_reply_to.clone(),
            from_addr: self.compose_from_addr.clone(),
            reply_to: self.compose_reply_to.read(cx).value().to_string(),
            body_format: self.compose_format.as_str().to_string(),
            attachment_paths: self.compose_attachments.clone(),
            updated_at: 0,
        };
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SaveLocalDraft { draft });
        }
        cx.notify();
    }

    pub(crate) fn pick_mail_merge_csv(&mut self, cx: &mut Context<Self>) {
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        let generation = self.compose_session_generation;
        cx.spawn(async move |this, cx| {
            let table = cx
                .background_executor()
                .spawn(async move {
                    let path = rfd::FileDialog::new()
                        .add_filter("CSV 表格", &["csv", "tsv", "txt"])
                        .pick_file()?;
                    let bytes = std::fs::read(path).ok()?;
                    kitemail_mail_core::merge::Table::from_csv_bytes(&bytes).ok()
                })
                .await;
            cx.update(|cx| {
                let Ok(handle) = this.update(cx, |app, _| {
                    app.file_dialog_open = false;
                    app.compose_window.unwrap_or(app.window_handle)
                }) else {
                    return;
                };
                let Some(table) = table else { return };
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |app, cx| {
                        if app.compose_session_generation != generation {
                            return;
                        }
                        let cols = table.columns.join(", ");
                        let tpl = kitemail_mail_core::merge::Letter {
                            to: app.compose_to.read(cx).value().to_string(),
                            cc: app.compose_cc.read(cx).value().to_string(),
                            bcc: app.compose_bcc.read(cx).value().to_string(),
                            reply_to: String::new(),
                            subject: app.compose_subject.read(cx).value().to_string(),
                            body: app.compose_body.read(cx).value().to_string(),
                        };
                        let generated = table.generate_all(&tpl, false);
                        if let Some(first) = generated.first() {
                            if !first.to.trim().is_empty() {
                                app.compose_to
                                    .update(cx, |s, cx| s.set_value(first.to.clone(), window, cx));
                            }
                            if !first.subject.trim().is_empty() {
                                app.compose_subject.update(cx, |s, cx| {
                                    s.set_value(first.subject.clone(), window, cx)
                                });
                            }
                            if !first.body.trim().is_empty() {
                                app.compose_body.update(cx, |s, cx| {
                                    s.set_value(first.body.clone(), window, cx)
                                });
                            }
                        }
                        app.compose_autosaved_at = Some(
                            format!("已合并 CSV（{} 行，字段：{cols}）", generated.len()).into(),
                        );
                        cx.notify();
                    });
                });
            });
        })
        .detach();
    }

    pub(crate) fn pick_attachments(&mut self, cx: &mut Context<Self>) {
        let generation = self.compose_session_generation;
        cx.spawn(async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move { rfd::FileDialog::new().pick_files() })
                .await;
            if let Some(files) = files {
                let _ = this.update(cx, |app, cx| {
                    if app.compose_session_generation != generation {
                        return;
                    }
                    let mut added: Vec<String> = Vec::new();
                    for file in files {
                        let p = file.to_string_lossy().to_string();
                        if !app.compose_attachments.contains(&p) {
                            app.compose_attachments.push(p.clone());
                            added.push(p);
                        }
                    }
                    app.schedule_draft_autosave(cx);
                    app.maybe_prompt_cloud_upload(&added, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn save_attachment(&mut self, att_id: u32, filename: &str, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.attachment_item_errors.insert(
                att_id,
                SharedString::from("演示模式下不支持导出真实附件文件"),
            );
            cx.notify();
            return;
        }
        self.attachment_item_errors.remove(&att_id);
        self.attachment_drawer_error = None;
        // 在后台线程弹出系统文件保存对话框，避免嵌套 Win32 消息循环阻塞主线程并在事件分发期间重入 AppCell::borrow_mut。
        let filename = filename.to_string();
        cx.spawn(async move |this, cx| {
            let dest = cx
                .background_executor()
                .spawn(async move { rfd::FileDialog::new().set_file_name(&filename).save_file() })
                .await;
            if let Some(dest) = dest {
                let _ = this.update(cx, |app, cx| {
                    app.downloading_attachment_ids.insert(att_id);
                    if let Some(ref w) = app.worker {
                        w.send(MailRequest::SaveAttachment {
                            attachment_id: att_id,
                            dest_path: dest,
                        });
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 选择目标目录并批量导出指定附件列表（重名自动追加 `(1)` 后缀）。
    pub(crate) fn save_all_attachments(
        &mut self,
        attachment_ids: Vec<u32>,
        cx: &mut Context<Self>,
    ) {
        if attachment_ids.is_empty() {
            return;
        }
        if self.demo_mode {
            self.attachment_drawer_error =
                Some(SharedString::from("演示模式下不支持导出真实附件文件"));
            cx.notify();
            return;
        }
        self.attachment_drawer_error = None;
        // 同上，放到后台线程执行，避免模态目录选择器嵌套消息循环触发 AppCell 重入 panic。
        cx.spawn(async move |this, cx| {
            let dest_dir = cx
                .background_executor()
                .spawn(async move { rfd::FileDialog::new().pick_folder() })
                .await;
            if let Some(dest_dir) = dest_dir {
                let _ = this.update(cx, |app, cx| {
                    app.saving_all_attachments = true;
                    if let Some(ref w) = app.worker {
                        w.send(MailRequest::SaveAllAttachments {
                            attachment_ids,
                            dest_dir,
                        });
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // ---- WP-09：引用折叠、附件抽屉、页内查找、打印预览与独立窗口 ----

    pub(crate) fn toggle_quote_expanded(&mut self, msg_id: u32, cx: &mut Context<Self>) {
        if !self.expanded_quote_message_ids.remove(&msg_id) {
            self.expanded_quote_message_ids.insert(msg_id);
        }
        cx.notify();
    }

    pub(crate) fn toggle_attachment_drawer(&mut self, cx: &mut Context<Self>) {
        self.attachment_drawer_collapsed = !self.attachment_drawer_collapsed;
        cx.notify();
    }

    pub(crate) fn toggle_attachment_drawer_view(&mut self, cx: &mut Context<Self>) {
        self.attachment_drawer_list_view = !self.attachment_drawer_list_view;
        cx.notify();
    }

    pub(crate) fn toggle_attachment_drawer_sort(&mut self, cx: &mut Context<Self>) {
        self.attachment_drawer_sort_desc = !self.attachment_drawer_sort_desc;
        cx.notify();
    }

    pub(crate) fn on_attachment_drawer_drag_move(
        &mut self,
        event: &DragMoveEvent<AttachmentDrawerDrag>,
        cx: &mut Context<Self>,
    ) {
        let pointer_y = event.event.position.y.as_f32();
        let bottom_y = event.bounds.bottom().as_f32();
        // 抽屉位于底部，总高度约为 bottom_y - pointer_y；减去标题与手柄高度（~48px）得到内容区高度。
        let body_h = (bottom_y - pointer_y - 48.0).clamp(DRAWER_MIN_HEIGHT, DRAWER_MAX_HEIGHT);
        if !self.attachment_drawer_collapsed
            && (body_h - self.attachment_drawer_height).abs() < 0.01
        {
            return;
        }
        self.attachment_drawer_collapsed = false;
        self.attachment_drawer_height = body_h;
        cx.notify();
    }

    fn cache_attachment_thumb(&mut self, attachment_id: u32, image: Arc<Image>) {
        const MAX_ATTACHMENT_THUMBS: usize = 128;
        if self.attachment_thumb_cache.contains_key(&attachment_id) {
            if let Some(pos) = self
                .attachment_thumb_order
                .iter()
                .position(|&id| id == attachment_id)
            {
                self.attachment_thumb_order.remove(pos);
            }
            self.attachment_thumb_order.push_back(attachment_id);
            self.attachment_thumb_cache.insert(attachment_id, image);
            return;
        }
        while self.attachment_thumb_cache.len() >= MAX_ATTACHMENT_THUMBS {
            if let Some(evicted_id) = self.attachment_thumb_order.pop_front() {
                self.attachment_thumb_cache.remove(&evicted_id);
                self.attachment_thumb_requested.remove(&evicted_id);
            } else {
                break;
            }
        }
        self.attachment_thumb_order.push_back(attachment_id);
        self.attachment_thumb_cache.insert(attachment_id, image);
    }

    pub(crate) fn ensure_attachment_thumbnail(
        &mut self,
        att_id: u32,
        mime_type: &str,
        downloaded: bool,
    ) {
        if self.demo_mode
            || !downloaded
            || attachment_drawer::image_format_for_mime(mime_type).is_none()
            || self.attachment_thumb_cache.contains_key(&att_id)
            || !self.attachment_thumb_requested.insert(att_id)
        {
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::FetchAttachmentBytes {
                attachment_id: att_id,
            });
        }
    }

    pub(crate) fn ask_strip_attachment(&mut self, att_id: u32, cx: &mut Context<Self>) {
        self.pending_strip_attachment_id = Some(att_id);
        cx.notify();
    }

    pub(crate) fn cancel_strip_attachment(&mut self, cx: &mut Context<Self>) {
        self.pending_strip_attachment_id = None;
        cx.notify();
    }

    pub(crate) fn confirm_strip_attachment(
        &mut self,
        account_id: u32,
        message_id: u32,
        attachment_id: u32,
        attachment_name: String,
        size_bytes: usize,
        cx: &mut Context<Self>,
    ) {
        self.pending_strip_attachment_id = None;
        if self.demo_mode {
            self.attachment_item_errors.insert(
                attachment_id,
                SharedString::from("演示模式下不支持修改服务器附件"),
            );
            cx.notify();
            return;
        }
        self.attachment_item_errors.remove(&attachment_id);
        self.stripping_attachment_ids.insert(attachment_id);
        if let Some(ref w) = self.worker {
            w.send(MailRequest::StripAttachment {
                account_id,
                message_id,
                attachment_id,
                attachment_name,
                size_bytes,
            });
        }
        cx.notify();
    }

    pub(crate) fn open_drawer_image_preview(
        &mut self,
        att_id: u32,
        filename: String,
        mime_type: String,
        cx: &mut Context<Self>,
    ) {
        let cached = self.attachment_thumb_cache.get(&att_id).cloned();
        if cached.is_none() {
            self.ensure_attachment_thumbnail(att_id, &mime_type, true);
        }
        self.drawer_image_preview = Some((att_id, filename, cached));
        cx.notify();
    }

    pub(crate) fn close_drawer_image_preview(&mut self, cx: &mut Context<Self>) {
        self.drawer_image_preview = None;
        cx.notify();
    }

    pub(crate) fn toggle_reader_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reader_find_open = !self.reader_find_open;
        if self.reader_find_open {
            self.reader_find_input
                .update(cx, |s, cx| s.focus(window, cx));
            self.refresh_reader_find_highlights(cx);
        } else {
            self.reader_find_query.clear();
            self.reader_find_total_matches = 0;
            self.reader_find_active_match = 0;
            for (_, state) in self.reader_text_states.values() {
                state.update(cx, |s, cx| s.clear_range_highlights(cx));
            }
        }
        cx.notify();
    }

    pub(crate) fn step_reader_find(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.reader_find_total_matches == 0 {
            return;
        }
        let len = self.reader_find_total_matches as isize;
        self.reader_find_active_match =
            ((self.reader_find_active_match as isize + delta).rem_euclid(len)) as usize;
        self.refresh_reader_find_highlights(cx);
    }

    pub(crate) fn retain_current_reader_text_states(&mut self) {
        let Some(detail) = self.selected_message.as_ref() else {
            self.reader_text_states.clear();
            self.reader_body_cache.clear();
            return;
        };
        self.reader_text_states.retain(|id, _| {
            !self.collapsed_thread_cards.contains(id)
                && (*id == detail.id
                    || detail
                        .thread_messages
                        .iter()
                        .any(|message| message.id == *id))
        });
        self.reader_body_cache.retain(|id, _| {
            !self.collapsed_thread_cards.contains(id)
                && (*id == detail.id
                    || detail
                        .thread_messages
                        .iter()
                        .any(|message| message.id == *id))
        });
    }

    pub(crate) fn refresh_reader_find_highlights(&mut self, cx: &mut Context<Self>) {
        self.retain_current_reader_text_states();
        let query = self.reader_find_query.trim().to_ascii_lowercase();
        if query.is_empty() {
            self.reader_find_total_matches = 0;
            self.reader_find_active_match = 0;
            for (_, state) in self.reader_text_states.values() {
                state.update(cx, |s, cx| s.clear_range_highlights(cx));
            }
            cx.notify();
            return;
        }
        let mut ordered_ids: Vec<u32> = self.reader_text_states.keys().copied().collect();
        ordered_ids.sort_unstable();

        let mut all_matches = Vec::new();
        let mut total = 0usize;
        for id in ordered_ids {
            if let Some((_, state)) = self.reader_text_states.get(&id) {
                let rendered = state.read(cx).rendered_text();
                let ranges =
                    message_window::find_case_insensitive_ranges(rendered.as_str(), &query);
                total += ranges.len();
                all_matches.push((state.clone(), ranges));
            }
        }
        self.reader_find_total_matches = total;
        if total == 0 || self.reader_find_active_match >= total {
            self.reader_find_active_match = 0;
        }

        let normal_bg = gpui_kit::hsla(48.0 / 360.0, 0.96, 0.62, 0.45);
        let active_bg = gpui_kit::hsla(28.0 / 360.0, 0.96, 0.56, 0.78);
        let mut cursor = 0usize;
        for (state, ranges) in all_matches {
            let mut highlights = Vec::with_capacity(ranges.len());
            let mut reveal = None;
            for r in ranges {
                let is_active = total > 0 && cursor == self.reader_find_active_match;
                if is_active {
                    reveal = Some(r.clone());
                }
                highlights.push(RangeHighlight::new(
                    r,
                    if is_active { active_bg } else { normal_bg },
                ));
                cursor += 1;
            }
            state.update(cx, |s, cx| {
                let _ = s.set_range_highlights(highlights, cx);
                if let Some(r) = reveal {
                    let _ = s.reveal_range(r, cx);
                }
            });
        }
        cx.notify();
    }

    pub(crate) fn ensure_reader_text_state(
        &mut self,
        msg_id: u32,
        html: &str,
        cx: &mut Context<Self>,
    ) -> Entity<TextViewState> {
        if let Some((cached_html, state)) = self.reader_text_states.get(&msg_id) {
            if cached_html == html {
                return state.clone();
            }
        }
        let state = cx.new(|cx| TextViewState::html(html, cx).selectable(true));
        self.reader_text_states
            .insert(msg_id, (html.to_string(), state.clone()));
        if self.reader_find_open && !self.reader_find_query.trim().is_empty() {
            let entity = cx.entity();
            cx.defer(move |cx| {
                entity.update(cx, |this, cx| this.refresh_reader_find_highlights(cx))
            });
        }
        state
    }

    pub(crate) fn open_print_preview(&mut self, detail: MessageDetail, cx: &mut Context<Self>) {
        self.print_preview_generation += 1;
        self.print_preview = Some(PrintPreviewState::new(detail));
        cx.notify();
    }

    pub(crate) fn close_print_preview(&mut self, cx: &mut Context<Self>) {
        self.print_preview_generation += 1;
        self.print_preview = None;
        cx.notify();
    }

    pub(crate) fn export_print_preview_pdf(&mut self, cx: &mut Context<Self>) {
        let Some(ref mut pp) = self.print_preview else {
            return;
        };
        if pp.busy {
            return;
        }
        pp.begin_export_pdf();
        let default_name = format!(
            "{}.pdf",
            sanitize_filename(&pp.detail.subject)
                .chars()
                .take(48)
                .collect::<String>()
        );
        let state = pp.clone();
        let date_style = self.prefs.date_style.clone();
        let clock_style = self.prefs.clock_style.clone();
        let generation = self.print_preview_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    rfd::FileDialog::new()
                        .add_filter("PDF 文件", &["pdf"])
                        .set_file_name(&default_name)
                        .save_file()
                        .map(|dest| {
                            print_preview::export_print_pdf(
                                &state,
                                &dest,
                                &date_style,
                                &clock_style,
                            )
                        })
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.print_preview_generation != generation {
                    return;
                }
                if let Some(ref mut pp) = app.print_preview {
                    match result {
                        Some(Ok(msg)) => pp.mark_pdf_exported(msg),
                        Some(Err(err)) => pp.set_error(err),
                        None => pp.clear_feedback(),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn run_system_print(&mut self, cx: &mut Context<Self>) {
        let Some(ref mut pp) = self.print_preview else {
            return;
        };
        if pp.busy {
            return;
        }
        pp.begin_system_print();
        let state = pp.clone();
        let date_style = self.prefs.date_style.clone();
        let clock_style = self.prefs.clock_style.clone();
        let generation = self.print_preview_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    print_preview::launch_system_print(&state, &date_style, &clock_style)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.print_preview_generation != generation {
                    return;
                }
                if let Some(ref mut pp) = app.print_preview {
                    match result {
                        Ok(()) => pp.mark_system_print_opened(),
                        Err(err) => pp.set_error(err),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 右键「在独立窗口中打开」：仅单独弹出该邮件，不改变主窗口当前选中的邮件。
    pub(crate) fn open_message_in_window(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        unread: bool,
        folder_path: &str,
        cx: &mut Context<Self>,
    ) {
        if self.app_locked {
            return;
        }
        if let Some(&handle) = self.popout_message_windows.get(&message_id) {
            let app_entity = cx.entity();
            let folder_path = folder_path.to_string();
            cx.defer(move |cx| {
                if app_entity.read(cx).app_locked {
                    return;
                }
                if handle
                    .update(cx, |_, window, _| window.activate_window())
                    .is_err()
                {
                    let _ = app_entity.update(cx, |app, cx| {
                        if app.app_locked {
                            return;
                        }
                        app.unregister_popout_message_window(message_id, Some(handle));
                        app.open_message_in_window(
                            account_id,
                            message_id,
                            uid,
                            unread,
                            &folder_path,
                            cx,
                        );
                    });
                }
            });
            return;
        }
        let mark_shown = unread && self.prefs.read_mark_mode == "shown";
        let is_collapsed_head = self.is_collapsed_thread_head(message_id);
        if self.demo_mode {
            if mark_shown {
                self.mark_message_seen_now(account_id, message_id, uid, folder_path);
            }
            if let Some(detail) = self.demo_message_detail(message_id) {
                self.pop_out_message_window(detail, cx);
            }
            cx.notify();
            return;
        }
        if self.is_selected_message_ready_for_popout(message_id) {
            if let Some(detail) = self.selected_message.clone() {
                if mark_shown {
                    self.mark_message_seen_now(account_id, message_id, uid, folder_path);
                    if is_collapsed_head {
                        self.mark_thread_same_folder_unread_seen(&detail);
                    }
                }
                self.pop_out_message_window(detail, cx);
            }
            return;
        }
        self.pending_popout_message_ids.insert(message_id);
        let folder_path_owned = folder_path.to_string();
        if self.mail_dir_switching || self.worker.is_none() {
            return;
        }
        self.spawn_cached_detail_lookup(message_id, cx, move |app, res, cx| {
            if app.app_locked {
                app.pending_popout_message_ids.remove(&message_id);
                return;
            }
            if !app.pending_popout_message_ids.contains(&message_id) {
                return;
            }
            if let Some((detail, true)) = res {
                app.pending_popout_message_ids.remove(&message_id);
                if mark_shown {
                    app.mark_message_seen_now(account_id, message_id, uid, &folder_path_owned);
                    if is_collapsed_head {
                        app.mark_thread_same_folder_unread_seen(&detail);
                    }
                }
                app.pop_out_message_window(detail, cx);
                cx.notify();
                return;
            }
            if mark_shown {
                app.mark_message_seen_now(account_id, message_id, uid, &folder_path_owned);
                if is_collapsed_head {
                    if let Some((cached_meta, _)) = res {
                        app.mark_thread_same_folder_unread_seen(&cached_meta);
                    }
                }
            }
            if app.pending_body_message_id != Some(message_id) {
                if let Some(ref w) = app.worker {
                    w.send(MailRequest::LoadMessageBody {
                        account_id,
                        message_id,
                    });
                }
            }
            cx.notify();
        });
        cx.notify();
    }

    /// 列表行双击：在主窗口选中并弹出独立窗口；若正文尚未拉取完成，等正文返回后再弹出完整窗。
    pub(crate) fn open_message_in_window_from_double_click(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        unread: bool,
        folder_path: &str,
        cx: &mut Context<Self>,
    ) {
        if self.app_locked {
            return;
        }
        if let Some(&handle) = self.popout_message_windows.get(&message_id) {
            let app_entity = cx.entity();
            let folder_path = folder_path.to_string();
            cx.defer(move |cx| {
                if app_entity.read(cx).app_locked {
                    return;
                }
                if handle
                    .update(cx, |_, window, _| window.activate_window())
                    .is_err()
                {
                    let _ = app_entity.update(cx, |app, cx| {
                        if app.app_locked {
                            return;
                        }
                        app.unregister_popout_message_window(message_id, Some(handle));
                        app.open_message_in_window_from_double_click(
                            account_id,
                            message_id,
                            uid,
                            unread,
                            &folder_path,
                            cx,
                        );
                    });
                }
            });
            return;
        }
        if self.is_selected_message_ready_for_popout(message_id) {
            if let Some(detail) = self.selected_message.clone() {
                self.pop_out_message_window(detail, cx);
            }
            return;
        }
        self.pending_popout_message_ids.insert(message_id);
        if self.pending_body_message_id != Some(message_id) {
            self.select_message(account_id, message_id, uid, unread, folder_path, cx);
        }
        if self.is_selected_message_ready_for_popout(message_id) {
            self.pending_popout_message_ids.remove(&message_id);
            if let Some(detail) = self.selected_message.clone() {
                self.pop_out_message_window(detail, cx);
            }
            return;
        }
        cx.notify();
    }

    pub(crate) fn pop_out_message_window(
        &mut self,
        detail: impl Into<Arc<MessageDetail>>,
        cx: &mut Context<Self>,
    ) {
        let detail = detail.into();
        if self.app_locked {
            return;
        }
        if let Some(&existing) = self.popout_message_windows.get(&detail.id) {
            let app_entity = cx.entity();
            let msg_id = detail.id;
            cx.defer(move |cx| {
                if app_entity.read(cx).app_locked {
                    return;
                }
                if existing
                    .update(cx, |_, window, _| window.activate_window())
                    .is_err()
                {
                    let _ = app_entity.update(cx, |app, cx| {
                        if app.app_locked {
                            return;
                        }
                        app.unregister_popout_message_window(msg_id, Some(existing));
                        app.pop_out_message_window(detail, cx);
                    });
                }
            });
            return;
        }
        let msg_id = detail.id;
        let app_entity = cx.entity();
        let app_weak = app_entity.downgrade();
        let prefs = self.prefs.clone();
        // 第 10 项：独立阅读窗的工具栏要按当前邮件的未读状态渲染「已读 / 未读」。
        let detail_unread = self
            .find_list_summary(detail.id)
            .map(|m| m.unread)
            .unwrap_or_else(|| {
                detail
                    .thread_messages
                    .iter()
                    .find(|tm| tm.id == detail.id)
                    .map(|tm| tm.unread)
                    .unwrap_or(false)
            });
        let title = if detail.subject.trim().is_empty() {
            "邮件阅读".to_string()
        } else {
            detail.subject.clone()
        };
        let offset = popout_cascade_offset(self.popout_message_windows.len());
        let mut centered = Bounds::centered(None, size(px(860.0), px(720.0)), cx);
        centered.origin.x += px(offset);
        centered.origin.y += px(offset);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(centered)),
            titlebar: Some(TitlebarOptions {
                title: Some(title.clone().into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            ..Default::default()
        };
        // 独立窗口首帧会读取主窗口状态，等当前更新释放主窗口实体后再打开。
        cx.defer(move |cx| {
            if app_entity.read(cx).app_locked {
                return;
            }
            if let Some(existing) = app_entity
                .read(cx)
                .popout_message_windows
                .get(&msg_id)
                .copied()
            {
                if existing
                    .update(cx, |_, window, _| window.activate_window())
                    .is_ok()
                {
                    return;
                }
                let _ = app_entity.update(cx, |app, _| {
                    app.unregister_popout_message_window(msg_id, Some(existing));
                });
            }
            if let Ok((handle, _entity)) = gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title(&title);
                cx.new(|cx| MessageWindow::new(detail, detail_unread, app_weak, prefs, window, cx))
            }) {
                #[cfg(target_os = "windows")]
                crate::apply_window_icon();
                let _ = app_entity.update(cx, |app, cx| {
                    if app.app_locked {
                        cx.defer(move |cx| {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        });
                        return;
                    }
                    app.popout_message_windows.insert(msg_id, handle);
                });
            }
        });
    }

    pub(crate) fn send_compose_with_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let origin = if self.compose_detached {
            SendOrigin::ComposeWindow
        } else {
            SendOrigin::MainWindow
        };
        self.send_compose_inner(true, None, origin, Some(window), cx);
    }

    pub(crate) fn send_compose_in_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.send_compose_inner(true, None, SendOrigin::ComposeWindow, Some(window), cx);
    }

    pub(crate) fn send_compose_forced(&mut self, cx: &mut Context<Self>) {
        let origin = if self.compose_detached {
            SendOrigin::ComposeWindow
        } else {
            SendOrigin::MainWindow
        };
        self.send_compose_inner(false, None, origin, None, cx);
    }

    /// WP-10-5 定时发送：走与立即发送完全相同的校验，只是把到期时间换成用户
    /// 挑的那一刻，并且不进入撤销发送倒计时。
    pub(crate) fn send_compose_scheduled(&mut self, at: i64, cx: &mut Context<Self>) {
        let origin = if self.compose_detached {
            SendOrigin::ComposeWindow
        } else {
            SendOrigin::MainWindow
        };
        self.send_compose_inner(true, Some(at), origin, None, cx);
    }

    fn send_compose_inner(
        &mut self,
        check_attachments: bool,
        schedule_at: Option<i64>,
        origin: SendOrigin,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.quitting {
            self.push_compose_or_main_toast(
                "compose-quitting",
                ToastKind::Warning,
                "正在退出应用，无法发起新的发送",
                None,
                cx,
            );
            cx.notify();
            return;
        }
        self.compose_field_errors.clear();
        let to = self.compose_field_text(ComposeAddressField::To, cx);
        let cc = self.compose_field_text(ComposeAddressField::Cc, cx);
        let bcc = self.compose_field_text(ComposeAddressField::Bcc, cx);
        let subject = self.compose_subject.read(cx).value().to_string();
        let body = self.compose_body.read(cx).value().to_string();

        if !self.demo_mode && self.accounts.is_empty() {
            self.push_compose_or_main_toast(
                "compose-no-account",
                ToastKind::Warning,
                "请先配置并保存邮箱账号",
                Some(ToastAction {
                    label: "设置邮箱账号".into(),
                    primary: true,
                    kind: ToastActionKind::OpenAccountSettings { account_id: None },
                }),
                cx,
            );
            cx.notify();
            return;
        }
        // 发送入口校验（任务一）：所选发件账号必须存在且已启用，停用账号阻断发送。
        if !self.demo_mode
            && !self
                .accounts
                .iter()
                .any(|a| a.id == self.compose_account_id && a.enabled)
        {
            self.compose_field_errors.from_addr = Some(SharedString::from(
                "当前所选发件账号已停用或不存在，请选择可用账号",
            ));
            cx.notify();
            return;
        }
        // WP-10-2：自定义 From 与 Reply-To 都必须是可解析的邮箱，否则不发信。
        if !self.demo_mode && !self.compose_from_addr.trim().is_empty() {
            if !RecipientPill::parse(&self.compose_from_addr).is_some_and(|pill| pill.valid) {
                self.compose_field_errors.from_addr = Some(SharedString::from(
                    "自定义发件人地址格式无效，请填写 `Name <addr>` 或纯邮箱地址",
                ));
                if self.compose_from_custom {
                    if let Some(win) = window {
                        self.compose_from.focus_handle(cx).focus(win, cx);
                    }
                }
                cx.notify();
                return;
            }
        }
        if let Some(problem) = self.compose_reply_to_problem(cx) {
            self.compose_field_errors.reply_to = Some(SharedString::from(problem));
            self.compose_show_cc_bcc = true;
            if let Some(win) = window {
                self.compose_reply_to.focus_handle(cx).focus(win, cx);
            }
            cx.notify();
            return;
        }
        if !self.demo_mode && to.trim().is_empty() {
            self.compose_field_errors.to = Some(SharedString::from("请填写收件人邮箱地址"));
            if let Some(win) = window {
                self.compose_to.focus_handle(cx).focus(win, cx);
            }
            cx.notify();
            return;
        }
        if check_attachments && self.compose_attachments.is_empty() {
            if let Some(keyword) = detect_attachment_reminder(
                &subject,
                &body,
                &self.prefs.attachment_reminder_keywords,
            ) {
                self.compose_attachment_reminder = Some(keyword);
                cx.notify();
                return;
            }
        }
        self.compose_attachment_reminder = None;

        let delay_secs = self.prefs.undo_send_secs.min(30) as u8;
        let timing = if let Some(at) = schedule_at {
            if at <= chrono::Local::now().timestamp() {
                self.compose_schedule_error =
                    Some(SharedString::from("定时发送时间必须晚于当前时间"));
                cx.notify();
                return;
            }
            SendTiming::ScheduledAt(at)
        } else if delay_secs == 0 {
            SendTiming::Immediate
        } else {
            SendTiming::DelaySecs(delay_secs)
        };

        let token = self.next_send_token;
        self.next_send_token = self.next_send_token.wrapping_add(1).max(1);
        let pending = PendingSend {
            token,
            account_id: self.compose_account_id,
            draft: ComposeDraft {
                to,
                cc,
                bcc,
                subject,
                body,
                in_reply_to: self.compose_in_reply_to.clone(),
                from_addr: self.compose_from_addr.clone(),
                reply_to: self.compose_reply_to.read(cx).value().to_string(),
                body_format: self.compose_format.as_str().to_string(),
                body_html: self.compose_body_html(cx),
                attachment_paths: self.compose_attachments.clone(),
            },
            local_draft_id: self.compose_draft_id,
            total_delay_secs: if schedule_at.is_some() { 0 } else { delay_secs },
            deadline_utc_secs: if self.demo_mode && schedule_at.is_none() && delay_secs > 0 {
                Some(chrono::Utc::now().timestamp() + i64::from(delay_secs))
            } else {
                schedule_at
            },
            scheduled_at: schedule_at,
            origin,
            outbox_id: None,
            undo_requested: false,
            commit_requested: false,
            sending_now: false,
            enqueue_failed: None,
        };

        // 任务一：撤销发送先把待发记录持久化到发件箱（Queued + UTC 截止时间）；
        // 撤销 = 删除该记录，到期 / 立即发送 = 直接触发投递。
        if !self.demo_mode {
            let request = MailRequest::SendDraft {
                account_id: pending.account_id,
                draft: pending.draft.clone(),
                local_draft_id: pending.local_draft_id,
                undo_token: token,
                timing,
            };
            let result = self
                .worker
                .as_ref()
                .ok_or_else(|| "邮件后台线程不可用".to_string())
                .and_then(|w| w.send_checked(request));
            if let Err(message) = result {
                self.push_compose_or_main_toast(
                    format!("send-dispatch-fail-{token}"),
                    ToastKind::Error,
                    format!("发起发送失败：{message}"),
                    None,
                    cx,
                );
                cx.notify();
                return;
            }
            self.pending_sends.push(pending);
        } else if schedule_at.is_none() && delay_secs > 0 {
            self.pending_sends.push(pending);
        }

        self.compose_confirm_discard = false;
        self.compose_autocomplete_field = None;
        self.pending_forward_msg_id = None;
        self.compose_quoted_html = None;
        // F-4：发送即清除挂起的自动保存（草稿由发送流程交接删除，不再落库）。
        self.cancel_draft_autosave();
        self.compose_autosaved_new = false;
        self.compose_autosaved_at = None;
        self.pending_unsubscribe = None;
        // WP-10-4：发出后分屏 / 独立写信窗口一并收起，回到阅读器。
        self.finish_compose_session(cx);
        self.right_mode = RightPaneMode::Reader;

        if let Some(at) = schedule_at {
            self.compose_schedule_open = false;
            self.compose_schedule_error = None;
            if self.demo_mode {
                let when = compose_schedule::schedule_label(at);
                self.push_toast(
                    "demo-scheduled",
                    ToastKind::Info,
                    format!("演示模式：已模拟定时发送（{when}）"),
                    None,
                    cx,
                );
            }
            cx.notify();
            return;
        }

        if self.demo_mode {
            if delay_secs == 0 {
                self.push_toast(
                    "demo-sent",
                    ToastKind::Success,
                    "演示模式：邮件已模拟发送",
                    None,
                    cx,
                );
            } else {
                self.ensure_send_ticker(cx);
            }
        } else {
            self.ensure_send_ticker(cx);
        }
        cx.notify();
    }

    fn ensure_send_ticker(&mut self, cx: &mut Context<Self>) {
        if self.send_ticker_running {
            return;
        }
        let has_active = self
            .pending_sends
            .iter()
            .any(|p| p.scheduled_at.is_none() && p.enqueue_failed.is_none() && !p.undo_requested);
        if !has_active {
            return;
        }
        self.send_ticker_running = true;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let keep_going = this
                .update(cx, |app, cx| {
                    let now_ts = chrono::Utc::now().timestamp();
                    let mut expired_demo_tokens = Vec::new();
                    for pending in &mut app.pending_sends {
                        if pending.scheduled_at.is_some()
                            || pending.enqueue_failed.is_some()
                            || pending.undo_requested
                            || pending.sending_now
                        {
                            continue;
                        }
                        if let Some(deadline) = pending.deadline_utc_secs {
                            if now_ts >= deadline {
                                if app.demo_mode {
                                    expired_demo_tokens.push(pending.token);
                                } else {
                                    // 仅更新界面阶段提示，真实投递由后台按 send_at 到点触发，不重复发 RetryOutboxItem。
                                    pending.sending_now = true;
                                }
                            }
                        }
                    }
                    for token in expired_demo_tokens {
                        app.commit_pending_send(token, cx);
                    }
                    let active = app.pending_sends.iter().any(|p| {
                        p.scheduled_at.is_none()
                            && p.enqueue_failed.is_none()
                            && !p.undo_requested
                            && !p.sending_now
                    });
                    if active {
                        cx.notify();
                        true
                    } else {
                        app.send_ticker_running = false;
                        cx.notify();
                        false
                    }
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        })
        .detach();
    }

    /// 真正将 `PendingSend` 投递给 Worker（仅用于用户点击「立即发送」或演示模式到期）。
    pub(crate) fn commit_pending_send(&mut self, token: u64, cx: &mut Context<Self>) {
        if self.quitting {
            return;
        }
        let Some(pos) = self.pending_sends.iter().position(|p| p.token == token) else {
            return;
        };
        if self.demo_mode {
            let pending = self.pending_sends.remove(pos);
            let recipient = if pending.draft.to.trim().is_empty() {
                "(未填写)".to_string()
            } else {
                pending.draft.to.trim().to_string()
            };
            self.push_toast(
                format!("demo-sent-{token}"),
                ToastKind::Success,
                format!("演示模式：已模拟发送给 {recipient}"),
                None,
                cx,
            );
            cx.notify();
            return;
        }

        // 撤销请求优先：不投递、不让缓冲失效。
        if self.pending_sends[pos].undo_requested
            || self.pending_sends[pos].enqueue_failed.is_some()
        {
            cx.notify();
            return;
        }

        let (account_id, outbox_id) = {
            let pending = &mut self.pending_sends[pos];
            pending.sending_now = true;
            if pending.outbox_id.is_none() {
                pending.commit_requested = true;
                cx.notify();
                return;
            }
            (pending.account_id, pending.outbox_id)
        };
        if let (Some(oid), Some(w)) = (outbox_id, self.worker.as_ref()) {
            w.send(MailRequest::RetryOutboxItem {
                account_id,
                outbox_id: oid,
            });
        }
        cx.notify();
    }

    /// 撤销指定令牌的待发送邮件：删除发件箱排队记录并将内容恢复到写信页/草稿。
    pub(crate) fn undo_pending_send_token(
        &mut self,
        token: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.quitting {
            return;
        }
        let Some(pos) = self.pending_sends.iter().position(|p| p.token == token) else {
            return;
        };
        if self.pending_sends[pos].enqueue_failed.is_some() {
            self.recover_failed_pending_send(token, window, cx);
            return;
        }
        if self.pending_sends[pos].undo_requested {
            return;
        }
        if self.pending_sends[pos].sending_now {
            self.push_toast(
                format!("undo-locked-{token}"),
                ToastKind::Warning,
                "邮件已开始投递，无法撤销",
                None,
                cx,
            );
            return;
        }
        if self.demo_mode {
            let pending = self.pending_sends.remove(pos);
            self.restore_pending_send_to_compose(&pending, window, cx);
            if pending.origin == SendOrigin::ComposeWindow {
                self.pop_out_compose(cx);
            }
            self.push_toast(
                format!("undo-demo-{token}"),
                ToastKind::Success,
                "已撤销发送，返回编辑",
                None,
                cx,
            );
            cx.notify();
            return;
        }
        let (account_id, outbox_id) = {
            let pending = &mut self.pending_sends[pos];
            pending.undo_requested = true;
            pending.commit_requested = false;
            (pending.account_id, pending.outbox_id)
        };
        if let (Some(oid), Some(w)) = (outbox_id, self.worker.as_ref()) {
            if let Err(message) = w.send_checked(MailRequest::UndoOutboxItem {
                account_id,
                outbox_id: oid,
                token,
            }) {
                if let Some(p) = self.pending_sends.iter_mut().find(|p| p.token == token) {
                    p.undo_requested = false;
                }
                self.push_toast(
                    format!("undo-dispatch-fail-{token}"),
                    ToastKind::Error,
                    message,
                    None,
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub(crate) fn undo_latest_pending_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(token) = self
            .pending_sends
            .iter()
            .rev()
            .find(|p| p.scheduled_at.is_none() && !p.undo_requested && !p.sending_now)
            .map(|p| p.token)
        {
            self.undo_pending_send_token(token, window, cx);
        }
    }

    pub(crate) fn recover_failed_pending_send(
        &mut self,
        token: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pos) = self.pending_sends.iter().position(|p| p.token == token) else {
            return;
        };
        if self.has_active_compose() {
            self.push_toast(
                "recover-compose-busy",
                ToastKind::Warning,
                "请先完成或保存当前正在编辑的草稿，再恢复未保存邮件",
                Some(ToastAction {
                    label: "回到当前草稿".into(),
                    primary: true,
                    kind: ToastActionKind::FocusActiveCompose,
                }),
                cx,
            );
            return;
        }
        let pending = self.pending_sends.remove(pos);
        self.toasts.dismiss_by_key(&format!("enqueue-fail-{token}"));
        self.toasts
            .dismiss_by_key(&format!("quit-blocked-failed-{token}"));
        self.restore_pending_send_to_compose(&pending, window, cx);
        self.compose_draft_id = pending.local_draft_id;
        self.push_toast(
            "recovered-compose",
            ToastKind::Info,
            "已恢复未保存邮件到编辑器，请重新发送或保存草稿",
            None,
            cx,
        );
        cx.notify();
    }

    fn handle_restored_draft_from_undo(
        &mut self,
        draft_id: u32,
        draft: LocalDraft,
        origin: Option<SendOrigin>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_active_compose() {
            self.main_view = MainContentView::Mail;
            self.open_local_draft(&draft, window, cx);
            self.compose_draft_id = Some(draft_id);
            if origin == Some(SendOrigin::ComposeWindow) {
                self.pop_out_compose(cx);
            }
            self.push_toast(
                "undo-send-restored",
                ToastKind::Success,
                "已撤销发送，返回编辑",
                None,
                cx,
            );
        } else {
            self.push_toast(
                "undo-send-saved-draft",
                ToastKind::Info,
                "已撤销发送，原邮件已恢复到草稿",
                Some(ToastAction {
                    label: "查看草稿".into(),
                    primary: true,
                    kind: ToastActionKind::ViewDrafts,
                }),
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn active_send_toast_model(&self) -> Option<SendToastViewModel> {
        build_send_toast_model(&self.pending_sends, &self.outbox_by_account, self.demo_mode)
    }

    pub(crate) fn primary_send_toast_outbox_key(&self) -> Option<(u32, u32)> {
        self.active_send_toast_model()
            .and_then(|m| m.outbox_id.map(|oid| (m.account_id, oid)))
    }

    pub(crate) fn is_active_undo_outbox(&self, account_id: u32, outbox_id: u32) -> bool {
        self.pending_sends.iter().any(|p| {
            p.account_id == account_id
                && p.outbox_id == Some(outbox_id)
                && p.scheduled_at.is_none()
                && p.enqueue_failed.is_none()
                && !p.sending_now
        })
    }

    pub(crate) fn toggle_outbox_error_detail(
        &mut self,
        account_id: u32,
        outbox_id: u32,
        cx: &mut Context<Self>,
    ) {
        let key = (account_id, outbox_id);
        if !self.expanded_outbox_errors.remove(&key) {
            self.expanded_outbox_errors.insert(key);
        }
        cx.notify();
    }

    pub(crate) fn undo_outbox_item_from_sidebar(
        &mut self,
        account_id: u32,
        outbox_id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(token) = self
            .pending_sends
            .iter()
            .find(|p| p.account_id == account_id && p.outbox_id == Some(outbox_id))
            .map(|p| p.token)
        {
            self.undo_pending_send_token(token, window, cx);
            return;
        }
        if let Some(ref w) = self.worker {
            if let Err(err) = w.send_checked(MailRequest::UndoOutboxItem {
                account_id,
                outbox_id,
                token: 0,
            }) {
                self.push_toast("sidebar-undo-fail", ToastKind::Error, err, None, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn retry_outbox_item_from_sidebar(
        &mut self,
        account_id: u32,
        outbox_id: u32,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref w) = self.worker {
            w.send(MailRequest::RetryOutboxItem {
                account_id,
                outbox_id,
            });
            self.push_toast(
                format!("outbox-retry-{account_id}-{outbox_id}"),
                ToastKind::Info,
                "正在重新投递发件箱邮件…",
                None,
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn delete_outbox_item_from_sidebar(
        &mut self,
        account_id: u32,
        outbox_id: u32,
        cx: &mut Context<Self>,
    ) {
        self.pending_sends
            .retain(|p| !(p.account_id == account_id && p.outbox_id == Some(outbox_id)));
        self.expanded_outbox_errors.remove(&(account_id, outbox_id));
        if self.focused_outbox_item == Some((account_id, outbox_id)) {
            self.focused_outbox_item = None;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::DeleteOutboxItem {
                account_id,
                outbox_id,
            });
        }
        cx.notify();
    }

    pub(crate) fn toggle_account_sync_error_detail(
        &mut self,
        account_id: u32,
        cx: &mut Context<Self>,
    ) {
        if !self.expanded_account_errors.remove(&account_id) {
            self.expanded_account_errors.insert(account_id);
        }
        cx.notify();
    }

    pub(crate) fn dismiss_account_sync_error(&mut self, account_id: u32, cx: &mut Context<Self>) {
        self.account_sync_errors.remove(&account_id);
        self.expanded_account_errors.remove(&account_id);
        cx.notify();
    }

    /// 把撤销缓冲的内容恢复到写信页（原草稿已随落盘交接删除，恢复后由自动保存重建）。
    fn restore_pending_send_to_compose(
        &mut self,
        pending: &PendingSend,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.main_view = MainContentView::Mail;
        self.compose_account_id = pending.account_id;
        self.compose_draft_id = None;
        self.compose_in_reply_to = pending.draft.in_reply_to.clone();
        self.compose_attachments = pending.draft.attachment_paths.clone();
        self.begin_compose_autosave_tracking();
        self.compose_show_cc_bcc = !pending.draft.cc.trim().is_empty()
            || !pending.draft.bcc.trim().is_empty()
            || !pending.draft.reply_to.trim().is_empty();
        let draft = &pending.draft;
        let (to_addr, cc_addr, bcc_addr) = (draft.to.clone(), draft.cc.clone(), draft.bcc.clone());
        self.set_recipient_field_text(ComposeAddressField::To, &to_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Cc, &cc_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Bcc, &bcc_addr, window, cx);
        self.restore_compose_identity(&draft.from_addr, &draft.reply_to, window, cx);
        self.compose_subject
            .update(cx, |s, cx| s.set_value(draft.subject.clone(), window, cx));
        self.compose_format = ComposeFormat::from_str_lossy(&draft.body_format);
        self.compose_quoted_html = None;
        self.compose_body
            .update(cx, |s, cx| s.set_value(draft.body.clone(), window, cx));
        self.compose_confirm_discard = false;
        // WP-10-4：撤销发送回填的邮件整栏呈现（没有原邮件可对照）。
        self.begin_compose_session(false, cx);
        self.right_mode = RightPaneMode::Compose;
    }

    /// 在独立设置窗口编辑或新建指定账号。
    pub(crate) fn open_settings_edit_account(
        &mut self,
        cfg: Option<AccountConfig>,
        cx: &mut Context<Self>,
    ) {
        self.cfg_feedback = None;
        self.open_settings_window(SettingsOpenTarget::EditAccount(cfg), cx);
    }

    /// 欢迎页服务商预设入口：在设置窗口「邮箱账号」直接进入新建页并套用对应服务商。
    pub(crate) fn open_settings_preset_account(
        &mut self,
        provider_idx: usize,
        cx: &mut Context<Self>,
    ) {
        self.cfg_feedback = None;
        self.open_settings_window(SettingsOpenTarget::PresetAccount(provider_idx), cx);
    }

    /// 运行时进入演示模式（欢迎页入口 3）：复用 `--demo` 启动路径的初始化。
    pub(crate) fn enter_demo_mode(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        self.demo_mode = true;
        let current_page =
            self.demo_store
                .list_messages_page(DEMO_INBOX_ID, "", 0, self.prefs.page_size);
        let selected_message = current_page
            .items
            .first()
            .and_then(|msg| self.demo_message_detail(msg.id));
        self.current_page = current_page;
        if let Some(detail) = selected_message {
            self.set_selected_message(detail);
        } else {
            self.clear_selected_message();
        }
        let mut folders_by_account = BTreeMap::new();
        folders_by_account.insert(1, self.demo_store.folders.clone());
        self.folders_by_account = folders_by_account;
        let demo_acc = AccountConfig {
            id: 1,
            display_name: self.demo_store.accounts[0].display_name.clone(),
            email: self.demo_store.accounts[0].email.clone(),
            ..Default::default()
        };
        self.accounts = vec![demo_acc];
        self.selected_folder_id = DEMO_INBOX_ID;
        self.current_view = CurrentView::UnifiedInbox;
        self.reset_list_pagination();
        self.compose_account_id = 1;
        self.right_mode = RightPaneMode::Reader;
        self.main_view = MainContentView::Mail;
        self.clear_transient_status_line();
        self.push_toast(
            "demo-entered",
            ToastKind::Info,
            "已切换为演示模式（模拟邮箱数据）",
            None,
            cx,
        );
        cx.notify();
    }

    /// 打开统一设置窗口并定位到「邮箱账号」页（菜单 / 欢迎页 / 命令面板入口），保留当前表单选择。
    pub(crate) fn open_account_manager(&mut self, cx: &mut Context<Self>) {
        self.open_settings_on_tab(PrefTab::MailAccounts, cx);
    }

    /// 确认移除账号：发 `MailRequest::DeleteAccount`（清理配置、缓存与凭据）。
    pub(crate) fn delete_account(&mut self, account_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::DeleteAccount { account_id });
        }
        cx.notify();
    }

    pub(crate) fn start_outlook_oauth(
        &mut self,
        custom_client_id: String,
        login_hint_email: String,
        editing_account_id: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        self.cfg_feedback = Some((
            true,
            SharedString::from("正在打开系统浏览器，请在微软页面完成 Outlook 授权..."),
        ));
        let login_hint = {
            let trimmed = login_hint_email.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        if let Some(ref w) = self.worker {
            w.send(MailRequest::StartMicrosoftOAuth {
                custom_client_id,
                login_hint_email: login_hint,
                editing_account_id,
            });
        }
        cx.notify();
    }

    pub(crate) fn verify_account_config(
        &mut self,
        config: AccountConfig,
        imap_password: String,
        smtp_password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.cfg_feedback = Some((true, SharedString::from("正在验证 IMAP / SMTP 连接...")));
        if let Some(ref w) = self.worker {
            w.send(MailRequest::VerifyAccount {
                config,
                imap_password,
                smtp_password,
            });
        }
        cx.notify();
    }

    pub(crate) fn save_account_config(
        &mut self,
        config: AccountConfig,
        imap_password: String,
        smtp_password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.cfg_feedback = Some((true, SharedString::from("正在保存凭据并启动同步...")));
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SaveAndSyncAccount {
                config,
                imap_password,
                smtp_password,
            });
        }
        cx.notify();
    }

    /// 当前视图对应的远端邮箱是否仍有未拉取的更早历史邮件。
    pub(crate) fn current_view_has_more_remote(&self) -> bool {
        if self.demo_mode || !self.search_query.trim().is_empty() {
            return false;
        }
        match self.current_view {
            // 任务四：统一视图只统计 `enabled && in_unified` 账号（与列表、
            // 未读数、分页拉取同范围）；退出统一视图的账号在独立文件夹视图
            // 走 AccountFolder 分支，不受影响。
            CurrentView::UnifiedInbox => {
                unified_view_has_more_remote(&self.accounts, &self.folders_by_account)
            }
            CurrentView::AccountFolder => self
                .folders_by_account
                .values()
                .flatten()
                .find(|f| f.id == self.selected_folder_id)
                .is_some_and(|f| f.has_more_remote),
            CurrentView::Unread
            | CurrentView::Starred
            | CurrentView::Sent
            | CurrentView::Drafts
            | CurrentView::Archive
            | CurrentView::Junk
            | CurrentView::Trash
            | CurrentView::Snoozed => false,
        }
    }

    /// 滚动位置接近底部（距底不足约 3 行高度）时自动预加载下一批 100 条。
    pub(crate) fn maybe_preload_more(&mut self, cx: &mut Context<Self>) {
        if self.current_view == CurrentView::Drafts && !self.demo_mode {
            return;
        }
        let max_y = self.list_scroll_handle.max_offset().y.abs();
        let offset_y = (-self.list_scroll_handle.offset().y).max(px(0.0));
        if max_y > px(0.0) && offset_y + px(240.0) >= max_y {
            self.trigger_load_more(cx);
        }
    }

    /// 立即预加载下一批邮件（优先从本地缓存/Demo 追加，本地见底后再向远端拉取更早批次）。
    pub(crate) fn trigger_load_more(&mut self, cx: &mut Context<Self>) {
        if self.current_view == CurrentView::Drafts && !self.demo_mode {
            return;
        }
        let batch = self.prefs.page_size.max(1);
        let loaded = self.current_page.items.len();

        // 1. 本地缓存或演示数据还有剩余：直接追加下一批。
        if loaded < self.current_page.total {
            if self.loading_more_local {
                return;
            }
            self.loaded_limit = loaded + batch;
            if self.demo_mode {
                self.reload_current_page(cx);
            } else {
                self.loading_more_local = true;
                self.send_page_request(loaded, batch);
                cx.notify();
            }
            return;
        }

        // 2. 本地已见底，但远端服务器仍有更早历史邮件：发起增量拉取。
        if self.current_view_has_more_remote() && !self.loading_more_remote {
            self.loading_more_remote = true;
            self.loaded_limit = loaded + batch;
            let target_folder = match self.current_view {
                CurrentView::UnifiedInbox => UNIFIED_INBOX_FOLDER_ID,
                CurrentView::AccountFolder => self.selected_folder_id,
                _ => return,
            };
            self.status_line = SharedString::from("正在预加载更早的邮件...");
            if let Some(ref w) = self.worker {
                w.send(MailRequest::LoadOlderMessages {
                    folder_id: target_folder,
                    limit: batch,
                });
            }
            cx.notify();
        }
    }

    /// 审计第 8 项：当前系统网络是否按「计费」处理（`Unknown` 归一化为非计费）。
    pub(crate) fn network_metered(&self) -> bool {
        self.network_cost.is_metered()
    }

    /// 审计第 8 项：刷新系统网络计费状态（应用启动、`auto_sync_tick` 周期与
    /// 省流开关变更时调用）。状态变化时同步 worker 内存标志；从计费恢复为
    /// 非计费时复用现有后台调度唤醒，续排被暂停的历史索引批次。
    fn refresh_metered_state(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode || self.metered_query_inflight {
            return;
        }
        self.metered_query_inflight = true;
        cx.spawn(async move |this, cx| {
            let next = cx
                .background_executor()
                .spawn(async move { network_cost::query_network_cost_class() })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.metered_query_inflight = false;
                if app.demo_mode || next == app.network_cost {
                    return;
                }
                let was_metered = app.network_cost.is_metered();
                app.network_cost = next;
                if let Some(ref w) = app.worker {
                    w.send(MailRequest::SetMeteredNetwork {
                        pref_enabled: app.prefs.metered_save_data,
                        metered: next.is_metered(),
                    });
                }
                if was_metered {
                    app.maybe_drive_backfill(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 任务四：后台历史索引驱动。仅在无在途批次且本轮未结束时向单队列排下一个
    /// 批次——已入队的读信、搜索和发信请求会先于下一批执行，当前批次跑完后
    /// 下一批才排到队尾（事件驱动，无需定时器）。
    fn maybe_drive_backfill(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode || self.quitting || !self.backfill.should_queue() {
            return;
        }
        // 审计第 8 项：计费省流生效时不向 worker 排后台历史索引批次
        // （总开关关闭或状态未知时不改变现有行为）。
        if !background_task_allowed(
            self.prefs.metered_save_data,
            self.network_metered(),
            TaskSource::Background,
        ) {
            return;
        }
        let Some(ref w) = self.worker else {
            return;
        };
        self.backfill.on_batch_queued();
        w.send(MailRequest::BackfillHistoryBatch);
        cx.notify();
    }

    pub(crate) fn account_email_for(&self, account_id: u32) -> &str {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(|a| a.email.as_str())
            .unwrap_or("")
    }

    pub(crate) fn account_label_for(&self, account_id: u32) -> String {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(AccountConfig::display_label)
            .unwrap_or_default()
    }

    pub(crate) fn account_color_for(&self, account_id: u32) -> Option<Hsla> {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(|a| crate::ui::avatar::account_accent_color(&a.email, a.color.as_deref()))
    }

    pub(crate) fn reorder_accounts(
        &mut self,
        from_idx: usize,
        to_idx: usize,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode
            || from_idx == to_idx
            || from_idx >= self.accounts.len()
            || to_idx >= self.accounts.len()
        {
            return;
        }
        let moved = self.accounts.remove(from_idx);
        self.accounts.insert(to_idx, moved);
        let account_ids: Vec<u32> = self.accounts.iter().map(|a| a.id).collect();
        if let Some(ref w) = self.worker {
            w.send(MailRequest::ReorderAccounts { account_ids });
        }
        cx.notify();
    }

    pub(crate) fn set_account_enabled(
        &mut self,
        account_id: u32,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        let Some(acc) = self.accounts.iter_mut().find(|a| a.id == account_id) else {
            return;
        };
        if acc.enabled == enabled {
            return;
        }
        acc.enabled = enabled;
        // 任务一：停用写信所用账号时不静默切换写信账号；写信界面会提示用户
        // 明确选择可用账号后才能发送。
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SetAccountEnabled {
                account_id,
                enabled,
            });
        }
        cx.notify();
    }

    /// 写信当前所选发件账号是否不可用（真实账号模式下已停用或不存在），
    /// 写信界面据此提示用户明确选择可用账号。
    pub(crate) fn compose_sender_unavailable(&self) -> bool {
        !self.demo_mode
            && !self
                .accounts
                .iter()
                .any(|a| a.id == self.compose_account_id && a.enabled)
    }

    /// 统一收件箱未读总数（仅统计已启用且加入统一收件箱的账号 INBOX 未读之和）。
    pub(crate) fn unified_unread_count(&self) -> u32 {
        self.folders_by_account
            .iter()
            .filter(|(&account_id, _)| {
                self.accounts
                    .iter()
                    .find(|a| a.id == account_id)
                    .map(|a| a.enabled && a.in_unified)
                    .unwrap_or(true)
            })
            .flat_map(|(_, folders)| folders.iter())
            .filter(|f| {
                f.path.eq_ignore_ascii_case("INBOX")
                    || f.name.eq_ignore_ascii_case("INBOX")
                    || f.name.contains("收件箱")
            })
            .map(|f| f.unread_count)
            .sum()
    }

    pub(crate) fn account_expanded(&self, account_id: u32) -> bool {
        !self.collapsed_accounts.contains(&account_id)
    }

    // ---- 迭代 1 新增的纯视觉动作 ----

    /// 菜单「切换亮/暗主题」：即时生效，并把选择固化为 `Some(bool)` 持久化。
    pub(crate) fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let next_dark = !self.dark_mode;
        self.mutate_preferences(cx, |p| p.dark_mode = Some(next_dark));
        cx.notify();
    }

    /// 左栏当前是否处于 80px 图标窄轨：手动折叠、断点自动折叠，或专注模式的
    /// 图标轨任一成立（读取有效状态，对齐 Linux
    /// `rail_wanted = auto_rail || (focus ? focus.rail_sidebar : sidebar_collapsed)`）。
    pub(crate) fn sidebar_narrow(&self) -> bool {
        self.effective_state().sidebar.rail
    }

    /// P3：窄窗口浮层侧栏开关（中栏顶部按钮）。断点自动窄轨生效时不再原地
    /// 展开窄轨，而是打开 / 关闭覆盖在中栏之上的完整侧栏浮层（对齐 Linux
    /// toggle_sidebar：narrow 窗口下 toggle 只浮动 peek 面板，不落盘）。
    pub(crate) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        // 专注模式借用的图标轨同理：只浮动完整侧栏，不改布局也不落盘，
        // 退出专注后仍是用户自己的折叠状态。
        let borrowed_rail = self.focus_mode && self.effective_state().sidebar.rail;
        if self.auto_rail_active || borrowed_rail {
            self.sidebar_peek_open = !self.sidebar_peek_open;
            cx.notify();
            return;
        }
        self.sidebar_hidden = !self.sidebar_hidden;
        // 专注期间侧栏的折叠只是暂时的样子（对齐 Linux sidebar_layout_borrowed），
        // 不写回 `sidebar_collapsed`，退出专注后原手动状态照旧。
        if !self.focus_mode && self.prefs.remember_sidebar_collapsed {
            let collapsed = self.sidebar_hidden;
            self.mutate_preferences(cx, |p| p.sidebar_collapsed = collapsed);
        }
        cx.notify();
    }

    /// P3：关闭窄窗口浮层侧栏（导航 / 选择完成后调用，对齐 Linux
    /// close_sidebar_peek：在浮层里点完导航即收起，浮层不再遮挡中栏）。
    pub(crate) fn close_sidebar_peek(&mut self) {
        if self.sidebar_peek_open {
            self.sidebar_peek_open = false;
        }
    }

    /// 审计第 9 项：专注模式「悬停图标栏时滑出完整侧边栏」。窄轨被指针扫过
    /// 时打开与窄窗口共用的浮层侧栏（导航选择或点击遮罩即收起，对齐 Linux
    /// `SidebarHoverEnter`）。
    pub(crate) fn hover_expand_sidebar(&mut self, cx: &mut Context<Self>) {
        // 指针每动一下都会进来一次：先按最便宜的条件早退。
        if self.sidebar_peek_open || !(self.focus_mode && self.prefs.focus_hover_expand) {
            return;
        }
        let sb = self.effective_state().sidebar;
        if !sb.visible || !sb.rail {
            return;
        }
        self.sidebar_peek_open = true;
        cx.notify();
    }

    // ---- L-2：三栏宽度拖拽与持久化 ----

    /// 当前左栏在界面上的实际宽度（窄轨模式为固定 80px，不参与拖拽）。
    pub(crate) fn sidebar_visual_width(&self) -> f32 {
        if self.sidebar_narrow() {
            sidebar::RAIL_WIDTH
        } else {
            self.sidebar_width
        }
    }

    /// 阅读器窗格可用宽度（第 10 项）：工具栏折叠按窗格而不是整个窗口宽度判定。
    /// 专注模式隐藏列表时列表不占宽；阅读器在下方时列表与阅读器等宽。
    pub(crate) fn reader_pane_width(&self, window: &Window) -> f32 {
        // 列表窗格是否占宽同样读有效状态（专注模式隐藏列表时不占宽）。
        let list_width = if self.effective_state().list.visible {
            self.list_width
        } else {
            0.0
        };
        crate::ui::reader_toolbar::pane_width(
            window.viewport_size().width.as_f32(),
            self.sidebar_visual_width(),
            list_width,
            self.reader_position == ReaderPosition::Below,
        )
    }

    /// 把当前三栏宽度写入偏好副本并排入异步序列化落盘队列（拖拽结束 / 退出时调用）。
    fn persist_layout_prefs(&mut self) {
        self.prefs.sidebar_width = Some(self.sidebar_width);
        self.prefs.list_width = Some(self.list_width);
        self.prefs.list_below_height = Some(self.list_below_height);
        self.enqueue_preferences_save();
    }

    /// 宽度拖拽进行中调用：延迟 600ms 防抖落盘（对齐原版 mail_split.rs 的 SAVE_AFTER）。
    fn schedule_layout_save(&mut self, cx: &mut Context<Self>) {
        self.layout_save_deadline = Some(Instant::now() + LAYOUT_SAVE_DEBOUNCE);
        if self.layout_save_scheduled {
            return;
        }
        self.layout_save_scheduled = true;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            // 返回 true 表示本轮应结束（无待写入或已完成写入；实体释放也结束）。
            let done = this
                .update(cx, |app, _cx| match app.layout_save_deadline {
                    None => true,
                    Some(deadline) => {
                        if Instant::now() >= deadline {
                            app.layout_save_deadline = None;
                            app.layout_save_scheduled = false;
                            app.persist_layout_prefs();
                            true
                        } else {
                            false
                        }
                    }
                })
                .unwrap_or(true);
            if done {
                break;
            }
        })
        .detach();
    }

    /// 左栏拖拽把手移动：宽度 = 指针 x − 内容行左缘，钳制 180~280。
    fn on_sidebar_drag_move(&mut self, event: &DragMoveEvent<SidebarDrag>, cx: &mut Context<Self>) {
        let pointer_x = event.event.position.x.as_f32();
        let row_left = event.bounds.left().as_f32();
        let next = (pointer_x - row_left).clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
        if (next - self.sidebar_width).abs() < 0.01 {
            return;
        }
        self.sidebar_width = next;
        self.schedule_layout_save(cx);
        cx.notify();
    }

    /// 列表 | 右栏分隔把手移动（Right 模式）：列表宽 = 指针 x − 行左缘 − 左栏宽，
    /// 右栏保底 READER_MIN_WIDTH；同时按迟滞阈值更新单行表格模式状态。
    fn on_list_drag_move(&mut self, event: &DragMoveEvent<ListDrag>, cx: &mut Context<Self>) {
        let pointer_x = event.event.position.x.as_f32();
        let row_left = event.bounds.left().as_f32();
        let row_width = event.bounds.size.width.as_f32();
        let max_list =
            (row_width - self.sidebar_visual_width() - READER_MIN_WIDTH).max(LIST_MIN_WIDTH);
        let next =
            (pointer_x - row_left - self.sidebar_visual_width()).clamp(LIST_MIN_WIDTH, max_list);
        if (next - self.list_width).abs() < 0.01 {
            return;
        }
        self.list_width = next;
        // 原版迟滞：进入宽表格 ≥600，退出 <560，两侧留余量防拖拽抖动。
        self.list_wide = list_wide_next(self.list_wide, self.list_width);
        self.schedule_layout_save(cx);
        cx.notify();
    }

    /// 列表 | 下方阅读器分隔把手移动（Below 模式）：列表高 = 指针 y − 行上缘，
    /// 阅读器保底 BELOW_PANE_MIN_HEIGHT。
    fn on_below_drag_move(&mut self, event: &DragMoveEvent<BelowDrag>, cx: &mut Context<Self>) {
        let pointer_y = event.event.position.y.as_f32();
        let row_top = event.bounds.top().as_f32();
        let row_height = event.bounds.size.height.as_f32();
        let max_list = (row_height - BELOW_PANE_MIN_HEIGHT).max(BELOW_LIST_MIN_HEIGHT);
        let next = (pointer_y - row_top).clamp(BELOW_LIST_MIN_HEIGHT, max_list);
        if (next - self.list_below_height).abs() < 0.01 {
            return;
        }
        self.list_below_height = next;
        self.schedule_layout_save(cx);
        cx.notify();
    }

    // ---- L-6：阅读器位置与专注模式 ----

    /// 阅读器 / 写信窗格是否位于窗口顶部（决定窗口控制按钮放阅读器顶栏还是列表顶栏，
    /// 对齐原版 controls_in_list：阅读器在下方或关闭时列表顶栏即窗口顶栏）。
    pub(crate) fn pane_at_window_top(&self) -> bool {
        self.focus_mode
            || self.main_view != MainContentView::Mail
            || self.right_mode == RightPaneMode::Welcome
            || self.reader_position == ReaderPosition::Right
    }

    /// 切换阅读器位置（菜单 / 快捷键入口），经统一 `mutate_preferences` 出口落盘。
    pub(crate) fn set_reader_position(&mut self, position: ReaderPosition, cx: &mut Context<Self>) {
        if self.reader_position == position {
            return;
        }
        self.mutate_preferences(cx, |p| p.reader_position = position.key().to_string());
        if position == ReaderPosition::Hidden {
            self.push_toast(
                "reader-hidden",
                ToastKind::Info,
                "阅读器已隐藏，按 Ctrl+Alt+1 重新打开",
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// WP-10：欢迎向导设置主题深浅模式（`None` 跟随系统，`Some(true/false)` 暗/亮）。
    pub(crate) fn set_welcome_dark_mode(&mut self, mode: Option<bool>, cx: &mut Context<Self>) {
        self.mutate_preferences(cx, |p| p.dark_mode = mode);
        cx.notify();
    }

    /// WP-10：欢迎向导持久化偏好变更。
    pub(crate) fn save_welcome_prefs(&mut self, cx: &mut Context<Self>) {
        self.enqueue_preferences_save();
        cx.notify();
    }

    /// WP-10：完成欢迎向导，有账号则进入收件箱，无账号则进入演示模式。
    pub(crate) fn finish_welcome_wizard(&mut self, cx: &mut Context<Self>) {
        self.enqueue_preferences_save();
        if self.accounts.is_empty() {
            self.enter_demo_mode(cx);
        } else {
            self.right_mode = RightPaneMode::Reader;
            cx.notify();
        }
    }

    // ---- 审计第 9 项：专注模式的统一有效状态 ----

    /// 普通偏好 + 专注覆盖 + 是否处于专注 + 中栏实际宽度 → 侧栏与列表的有效
    /// 状态。完整侧栏、图标窄轨、悬浮侧栏与列表行 / 列头 / 摘要只读这一份结果，
    /// 不再各自读 `focus_*` 字段（对齐 Linux `src/app/focus.rs` 向三处推送有效
    /// 状态的做法）。
    pub(crate) fn effective_state(&self) -> crate::ui::effective_state::EffectiveState {
        use crate::ui::effective_state::{resolve, FocusListLayout, FocusOverrides, NormalLayout};
        let p = &self.prefs;
        let normal = NormalLayout {
            sidebar_collapsed: self.sidebar_hidden,
            auto_rail: self.auto_rail_active,
            show_accounts: self.show_accounts,
            rail_dots: p.rail_unread_dots,
            show_filters: p.sidebar_show_filtered,
            show_smart: p.sidebar_show_smart,
            show_tags: p.sidebar_show_tags,
            show_contacts: p.sidebar_show_contacts,
            show_attachments: p.sidebar_show_attachments,
            unified_inbox: p.unified_show_inbox,
            unified_unread: p.unified_show_unread,
            unified_starred: p.unified_show_starred,
            unified_sent: p.unified_show_sent,
            unified_drafts: p.unified_show_drafts,
            unified_archive: p.unified_show_archive,
            unified_junk: p.unified_show_junk,
            unified_trash: p.unified_show_trash,
            unified_snoozed: p.unified_show_snoozed,
            list_wide_layout: p.list_layout == "wide",
            list_wide_now: self.list_wide,
            list_show_headings: p.list_show_headings,
            list_preview_lines: p.list_preview_lines,
            show_avatars: p.show_avatars,
            compact_list: p.compact_list,
        };
        let focus = FocusOverrides {
            hide_sidebar: p.focus_hide_sidebar,
            hide_list: p.focus_hide_list,
            rail_sidebar: p.focus_rail_sidebar,
            rail_dots: p.focus_rail_dots,
            unread_counts: p.focus_unread_counts,
            hover_expand: p.focus_hover_expand,
            hide_accounts: p.focus_hide_accounts,
            fold_accounts: p.focus_fold_accounts,
            click_folds: p.focus_click_folds,
            fold_unified: p.focus_fold_unified,
            show_favorites: p.focus_show_favorites,
            show_filters: p.focus_show_filters,
            show_tags: p.focus_show_tags,
            show_contacts: p.focus_show_contacts,
            show_attachments: p.focus_show_attachments,
            show_inboxes: p.focus_show_inboxes,
            unified_starred: p.focus_unified_starred,
            unified_sent: p.focus_unified_sent,
            unified_drafts: p.focus_unified_drafts,
            unified_archive: p.focus_unified_archive,
            unified_junk: p.focus_unified_junk,
            unified_trash: p.focus_unified_trash,
            unified_snoozed: p.focus_unified_snoozed,
            list_header: p.focus_list_header,
            hide_avatars: p.focus_hide_avatars,
            hide_subject: p.focus_hide_subject,
            column_headings: p.focus_column_headings,
            hide_stars: p.focus_hide_stars,
            hide_attachment_icons: p.focus_hide_attachment_icons,
            preview_lines: p.focus_preview_lines,
            layout: FocusListLayout::from_key(&p.focus_layout),
            tags_below: p.focus_tags_below,
        };
        resolve(&normal, &focus, self.focus_mode, self.list_width)
    }

    /// 专注模式的简化阅读视图：进入、退出以及在专注模式内修改「简化阅读视图」
    /// 都走同一套保存与恢复（第 9 项验收：专注内改偏好不得留下临时状态）。
    fn sync_focus_reader_view(&mut self) {
        let wants_plain = self.focus_mode && self.prefs.focus_reader_view;
        match (wants_plain, self.focus_saved_prefer_plain) {
            (true, None) => {
                self.focus_saved_prefer_plain = Some(self.reader_prefer_plain);
                self.reader_prefer_plain = true;
            }
            (false, Some(prev)) => {
                self.reader_prefer_plain = prev;
                self.focus_saved_prefer_plain = None;
            }
            _ => {}
        }
    }

    /// 专注模式「折叠账号为头像」下账号分区的当前展开态：只看本次专注里手动
    /// 展开过哪些，用户的持久折叠状态（`collapsed_accounts`）不受影响。
    pub(crate) fn focus_account_expanded(&self, account_id: u32) -> bool {
        self.focus_expanded_accounts.contains(&account_id)
    }

    /// 专注折叠账号时切换单个账号的展开态。
    pub(crate) fn toggle_focus_account_expanded(&mut self, account_id: u32) {
        if !self.focus_expanded_accounts.remove(&account_id) {
            self.focus_expanded_accounts.insert(account_id);
        }
    }

    /// 切换专注模式（会话级）：侧栏与列表的细项全部由 [`Self::effective_state`]
    /// 解析，这里只负责阅读视图与账号折叠这两项需要保存 / 恢复的临时状态。
    pub(crate) fn toggle_focus_mode(&mut self, cx: &mut Context<Self>) {
        self.focus_mode = !self.focus_mode;
        // 专注内的手动展开只在本次专注有效，进出都清空。
        self.focus_expanded_accounts.clear();
        self.sync_focus_reader_view();
        if self.focus_mode {
            // 专注「自动」布局按进入时的实际宽度重新起算宽度迟滞。
            self.list_wide = list_wide_next(self.list_wide, self.list_width);
            self.push_toast(
                "focus-mode",
                ToastKind::Info,
                "专注模式已开启（Ctrl+Shift+F 恢复）",
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// WP-05：设置窗口的专注模式开关（与快捷键 / 主菜单切换同一行为路径，
    /// 仅改运行时状态，不写偏好）。
    pub(crate) fn set_focus_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.focus_mode != on {
            self.toggle_focus_mode(cx);
        }
    }

    pub(crate) fn open_mail_link(&mut self, value: &str, cx: &mut Context<Self>) {
        if let Some(link) = crate::webview_host::prepared_mail_link(value, self.prefs.clean_links) {
            if link.starts_with("mailto:") {
                cx.open_url(&link);
            } else {
                self.open_link(&link, cx);
            }
        }
    }

    pub(crate) fn open_clicked_mail_link(
        app: &gpui_kit::WeakEntity<Self>,
        url: &str,
        event: &gpui_kit::ClickEvent,
        cx: &mut gpui_kit::App,
    ) {
        let activate = match event {
            gpui_kit::ClickEvent::Mouse(click) => matches!(
                click.up.button,
                gpui_kit::MouseButton::Left | gpui_kit::MouseButton::Middle
            ),
            gpui_kit::ClickEvent::Keyboard(_) => true,
            gpui_kit::ClickEvent::Touch(click) => !click.long_press,
        };
        if activate {
            let _ = app.update(cx, |app, cx| app.open_mail_link(url, cx));
        }
    }

    pub(crate) fn remote_images_allowed(&self, id: u32) -> bool {
        // 审计第 8 项：计费省流时抑制「全局放行远程图片」偏好——未主动请求的
        // 远程图片一律不加载，仅保留对单封邮件显式点「加载图片」的请求。
        if !background_task_allowed(
            self.prefs.metered_save_data,
            self.network_metered(),
            TaskSource::Background,
        ) {
            return self.allowed_remote_image_ids.contains(&id);
        }
        self.prefs
            .allow_message_images(self.allowed_remote_image_ids.contains(&id))
    }

    /// WP-05：按「系统 → 链接打开方式」偏好打开邮件内链接。`system` 走
    /// gpui 的系统 shell；指定浏览器时优先探测其安装路径并用其打开，
    /// 未安装时回退系统默认。
    pub(crate) fn open_link(&mut self, url: &str, cx: &mut Context<Self>) {
        let Some(parsed) = crate::webview_host::parse_external_url(url.trim()) else {
            return;
        };
        let safe_url = parsed.as_str();
        if parsed.scheme() == "mailto" {
            cx.open_url(safe_url);
            return;
        }
        let mode = self.prefs.link_open_mode.as_str();
        let mut candidates: Vec<std::path::PathBuf> = match mode {
            "edge" => vec![
                std::path::PathBuf::from(
                    r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
                ),
                std::path::PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
            ],
            "chrome" => {
                let mut paths = vec![
                    std::path::PathBuf::from(
                        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                    ),
                    std::path::PathBuf::from(
                        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
                    ),
                ];
                if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
                    paths.push(
                        std::path::PathBuf::from(local_app_data)
                            .join(r"Google\Chrome\Application\chrome.exe"),
                    );
                }
                paths
            }
            "firefox" => vec![
                std::path::PathBuf::from(r"C:\Program Files\Mozilla Firefox\firefox.exe"),
                std::path::PathBuf::from(r"C:\Program Files (x86)\Mozilla Firefox\firefox.exe"),
            ],
            _ => {
                cx.open_url(safe_url);
                return;
            }
        };
        let exe = candidates.drain(..).find(|p| p.is_file());
        match exe {
            Some(path) => {
                let url_flag = if mode == "firefox" { "-url" } else { "--" };
                let _ = std::process::Command::new(path)
                    .arg(url_flag)
                    .arg(safe_url)
                    .spawn();
            }
            None => {
                // 指定浏览器未找到：回退系统默认。
                cx.open_url(safe_url);
            }
        }
    }

    // ---- B-5：标题区视图切换 ----

    /// 切换单封邮件正文的亮 / 暗背景覆盖（会话级，键为邮件 ID；不持久化）。
    /// 首次点击取与当前主题相反的背景，再次点击在亮 / 暗之间切换。
    pub(crate) fn toggle_message_bg_pick(&mut self, message_id: u32, cx: &mut Context<Self>) {
        let next = match self.message_bg_picks.get(&message_id).copied() {
            None => !self.dark_mode,
            Some(picked_dark) => !picked_dark,
        };
        self.message_bg_picks.insert(message_id, next);
        cx.notify();
    }

    /// 列表视图稳定键：统一视图用类别，账号文件夹用账号邮箱 + 远端完整路径
    /// （对齐 Linux `list_view_name`：改名后路径不变的文件夹仍持有自己的排序）。
    pub(crate) fn list_view_key(&self) -> Option<String> {
        match self.current_view {
            CurrentView::UnifiedInbox => Some("unified\tInbox".into()),
            CurrentView::Unread => Some("unified\tUnread".into()),
            CurrentView::Starred => Some("unified\tStarred".into()),
            CurrentView::Sent => Some("unified\tSent".into()),
            CurrentView::Drafts => Some("drafts".into()),
            CurrentView::Archive => Some("unified\tArchive".into()),
            CurrentView::Junk => Some("unified\tJunk".into()),
            CurrentView::Trash => Some("unified\tTrash".into()),
            CurrentView::Snoozed => Some("unified\tSnoozed".into()),
            CurrentView::AccountFolder => {
                for (account_id, folders) in &self.folders_by_account {
                    if let Some(f) = folders.iter().find(|f| f.id == self.selected_folder_id) {
                        return Some(format!(
                            "{}\t{}",
                            self.account_email_for(*account_id),
                            f.path
                        ));
                    }
                }
                None
            }
        }
    }

    /// 全局默认排序（未配置时为「日期最新优先」）。
    fn list_default_sort(&self) -> MessageSort {
        self.prefs
            .list_default_sort
            .unwrap_or(MessageSort::DateNewest)
    }

    /// 把当前视图的有效排序（视图覆盖 → 全局默认）同步进 `list_sort`；
    /// 供切换视图 / 文件夹与启动恢复调用（随后由调用方统一重载列表）。
    pub(crate) fn resolve_list_sort_for_current_view(&mut self) {
        self.list_sort = self
            .list_view_key()
            .and_then(|key| self.prefs.list_view_sorts.get(&key).copied())
            .unwrap_or_else(|| self.list_default_sort());
    }

    /// 弹层 / 列头选排序：写入当前视图，与全局默认相同则移除该视图覆盖
    /// （对齐 Linux `keep_sort`），并重载列表。
    pub(crate) fn set_list_sort(&mut self, sort: MessageSort, cx: &mut Context<Self>) {
        if let Some(key) = self.list_view_key() {
            let default = self.list_default_sort();
            self.mutate_preferences(cx, |prefs| {
                if sort == default {
                    prefs.list_view_sorts.remove(&key);
                } else {
                    prefs.list_view_sorts.insert(key.clone(), sort);
                }
            });
        }
        if self.list_sort != sort {
            self.list_sort = sort;
            self.reset_list_pagination();
            self.reload_current_page(cx);
        } else {
            cx.notify();
        }
    }

    /// 「应用于所有文件夹」：当前排序写成全局默认并清空各视图覆盖。
    pub(crate) fn apply_list_sort_to_all_folders(&mut self, cx: &mut Context<Self>) {
        let sort = self.list_sort;
        self.mutate_preferences(cx, |prefs| {
            prefs.list_default_sort = Some(sort);
            prefs.list_view_sorts.clear();
        });
        cx.notify();
    }

    /// 是否存在视图排序覆盖（决定「应用于所有文件夹」是否可用）。
    pub(crate) fn list_sort_overrides_active(&self) -> bool {
        !self.prefs.list_view_sorts.is_empty()
    }

    /// 弹层点击「起始日期 / 结束日期」切换日历编辑端，并把日历视图跳到该端
    /// 所在月份（对齐 Linux：切换端显示该端的日期）。
    pub(crate) fn set_filter_date_editing(&mut self, end: Option<DateEnd>) {
        self.filter_date_editing = end;
        let days = self.filter_range_days();
        let day = match end {
            Some(DateEnd::From) => days[0],
            Some(DateEnd::To) => days[1],
            None => None,
        };
        if let Some(day) = day {
            self.filter_cal_year = chrono::Datelike::year(&day);
            self.filter_cal_month = chrono::Datelike::month(&day) as u8;
        }
    }

    /// 当前日期区间的两端日历日（起始日、结束日；结束日由排除上限 - 1s 还原）。
    pub(crate) fn filter_range_days(&self) -> [Option<chrono::NaiveDate>; 2] {
        [
            self.quick_filters.date_from_ts.and_then(ts_to_local_day),
            self.quick_filters
                .date_to_ts
                .and_then(|ts| ts.checked_sub(1))
                .and_then(ts_to_local_day),
        ]
    }

    /// 日历点击某日：写入当前编辑端（两端均未编辑时先设起始日），
    /// 该端变为编辑端（对齐 Linux DateRange 点击语义）。
    pub(crate) fn set_filter_date_day(&mut self, day: chrono::NaiveDate, cx: &mut Context<Self>) {
        let end = self.filter_date_editing.unwrap_or(DateEnd::From);
        let [mut from, mut to] = self.filter_range_days();
        match end {
            DateEnd::From => from = Some(day),
            DateEnd::To => to = Some(day),
        }
        self.filter_date_editing = Some(end);
        self.apply_filter_date_days(from, to, cx);
    }

    /// 写入日期区间（两端倒置时按日期排序）。时间边界：起日当地日界作包含
    /// 下限、结束日次日当地日界作排除上限（SQL `date_ts >= from` / `< to`）。
    pub(crate) fn apply_filter_date_days(
        &mut self,
        from: Option<chrono::NaiveDate>,
        to: Option<chrono::NaiveDate>,
        cx: &mut Context<Self>,
    ) {
        let (from, to) = match (from, to) {
            (Some(a), Some(b)) if a > b => (Some(b), Some(a)),
            other => other,
        };
        self.set_quick_filter_date_range(
            from.map(local_day_start_ts),
            to.map(|d| local_day_start_ts(d.succ_opt().unwrap_or(d))),
            cx,
        );
    }

    /// 「清除日期」：只清时间范围并退出编辑态。
    pub(crate) fn clear_filter_dates(&mut self, cx: &mut Context<Self>) {
        self.filter_date_editing = None;
        self.set_quick_filter_date_range(None, None, cx);
    }

    /// 弹层日历「上一月 / 下一月」导航（年份钳制在 1970..=2100）。
    pub(crate) fn shift_filter_calendar_month(&mut self, delta: i32) {
        let (year, month) =
            clamp_calendar_month(self.filter_cal_year, self.filter_cal_month, delta);
        self.filter_cal_year = year;
        self.filter_cal_month = month;
    }

    /// 弹层把日历跳到今天所在月（点选未设置的一端时给一个就近起点）。
    pub(crate) fn jump_filter_calendar_to_today(&mut self) {
        let today = chrono::Local::now().date_naive();
        self.filter_cal_year = chrono::Datelike::year(&today);
        self.filter_cal_month = chrono::Datelike::month(&today) as u8;
    }

    pub(crate) fn toggle_quick_filter_unread(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.unread = !self.quick_filters.unread;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_starred(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.starred = !self.quick_filters.starred;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_attachment(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.has_attachment = !self.quick_filters.has_attachment;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_today(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.today = !self.quick_filters.today;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_to_me(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.to_me = !self.quick_filters.to_me;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_from_contacts(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.from_contacts = !self.quick_filters.from_contacts;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_high_importance(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.high_importance = !self.quick_filters.high_importance;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_tagged(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.tagged = !self.quick_filters.tagged;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn set_quick_filter_date_range(
        &mut self,
        from_ts: Option<i64>,
        to_ts: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        self.quick_filters.date_from_ts = from_ts;
        self.quick_filters.date_to_ts = to_ts;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    /// WP-08：宽表列宽查询（带默认宽度）。
    pub(crate) fn column_width(&self, col: kitemail_mail_core::config::ListColumn) -> f32 {
        use kitemail_mail_core::config::ListColumn;
        if let Some(&w) = self.list_column_widths.get(&col) {
            return w;
        }
        match col {
            ListColumn::Star => 22.0,
            ListColumn::Replied => 28.0,
            ListColumn::Attachment => 22.0,
            ListColumn::Importance => 22.0,
            ListColumn::Sender | ListColumn::Recipients => 140.0,
            ListColumn::Correspondents => 150.0,
            ListColumn::Account => 96.0,
            ListColumn::Tags => 96.0,
            ListColumn::Date | ListColumn::Due => 86.0,
            ListColumn::Subject => 220.0,
        }
    }

    /// WP-08：拖拽列分隔线实时调整列宽（32px..=500px）。
    pub(crate) fn on_column_drag_move(
        &mut self,
        event: &DragMoveEvent<ColumnResizeDrag>,
        cx: &mut Context<Self>,
    ) {
        let drag = event.drag(cx);
        let delta = event.event.position.x.as_f32() - drag.start_x;
        let next = (drag.start_width + delta).clamp(32.0, 500.0);
        if self
            .list_column_widths
            .get(&drag.column)
            .is_some_and(|prev| (next - *prev).abs() < 0.01)
        {
            return;
        }
        self.list_column_widths.insert(drag.column, next);
        cx.notify();
    }

    /// WP-08：展开 / 收起会话内联子邮件树。
    pub(crate) fn toggle_thread_expand(&mut self, msg: &MessageSummary, cx: &mut Context<Self>) {
        if self.expanded_threads.contains(&msg.id) {
            self.expanded_threads.remove(&msg.id);
            cx.notify();
            return;
        }
        self.expanded_threads.insert(msg.id);
        if self.demo_mode {
            let children = self.demo_store.list_thread_summaries(msg.id);
            self.thread_children_cache.insert(msg.id, children);
            cx.notify();
        } else if !self.thread_children_cache.contains_key(&msg.id) {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::LoadThreadChildren {
                    account_id: msg.account_id,
                    message_id: msg.id,
                    subject: msg.subject.clone(),
                });
            }
            cx.notify();
        } else {
            cx.notify();
        }
    }

    /// WP-08：切换日期分组折叠/展开。
    pub(crate) fn toggle_day_group(&mut self, label: &str, cx: &mut Context<Self>) {
        if self.collapsed_day_groups.contains(label) {
            self.collapsed_day_groups.remove(label);
        } else {
            self.collapsed_day_groups.insert(label.to_string());
        }
        cx.notify();
    }

    pub(crate) fn collapse_all_day_groups(&mut self, cx: &mut Context<Self>) {
        for label in kitemail_mail_core::DATE_GROUP_LABELS {
            self.collapsed_day_groups.insert(label.to_string());
        }
        cx.notify();
    }

    pub(crate) fn expand_all_day_groups(&mut self, cx: &mut Context<Self>) {
        self.collapsed_day_groups.clear();
        cx.notify();
    }

    /// WP-08：快捷打标签（1..9）。
    pub(crate) fn toggle_message_tag(
        &mut self,
        account_id: u32,
        message_id: u32,
        tag: &str,
        cx: &mut Context<Self>,
    ) {
        let mut next_tags = self
            .current_page
            .items
            .iter()
            .find(|m| m.id == message_id)
            .map(|m| m.tags.clone())
            .unwrap_or_default();
        if let Some(pos) = next_tags.iter().position(|t| t == tag) {
            next_tags.remove(pos);
        } else {
            next_tags.push(tag.to_string());
        }
        for m in &mut self.current_page.items {
            if m.id == message_id {
                m.tags = next_tags.clone();
            }
        }
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetMessageTags {
                    account_id,
                    message_id,
                    tags: next_tags,
                });
            }
        } else {
            self.push_toast(
                "tags-updated",
                ToastKind::Success,
                format!("已更新标签：{tag}"),
                None,
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn clear_message_tags(
        &mut self,
        account_id: u32,
        message_id: u32,
        cx: &mut Context<Self>,
    ) {
        for m in &mut self.current_page.items {
            if m.id == message_id {
                m.tags.clear();
            }
        }
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetMessageTags {
                    account_id,
                    message_id,
                    tags: Vec::new(),
                });
            }
        } else {
            self.push_toast(
                "tags-cleared",
                ToastKind::Success,
                "已清除邮件标签",
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// WP-08：稍后提醒（Snooze）。
    pub(crate) fn snooze_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        until_ts: i64,
        label: &str,
        cx: &mut Context<Self>,
    ) {
        for m in &mut self.current_page.items {
            if m.id == message_id {
                m.snoozed_until_ts = until_ts;
            }
        }
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SnoozeMessage {
                    account_id,
                    message_id,
                    until_ts,
                });
            }
        } else {
            self.push_toast(
                "msg-snooze",
                ToastKind::Success,
                if until_ts > 0 {
                    format!("已设置稍后提醒：{label}")
                } else {
                    "已取消稍后提醒".to_string()
                },
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// WP-08：跨账号复制到文件夹。
    pub(crate) fn copy_message_to(
        &mut self,
        account_id: u32,
        message_id: u32,
        target_account_id: u32,
        target_folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            self.push_toast(
                "msg-copy-demo",
                ToastKind::Info,
                format!("演示模式：已模拟复制到 {target_folder_path}"),
                None,
                cx,
            );
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::CopyMessage {
                account_id,
                message_id,
                target_account_id,
                target_folder_path,
            });
        }
        cx.notify();
    }

    /// WP-08：将发件人添加到通讯录。
    pub(crate) fn add_sender_to_contacts(&mut self, sender: &str, cx: &mut Context<Self>) {
        let (name, email) = split_sender(sender);
        let target_email = if email.is_empty() {
            sender.trim().to_string()
        } else {
            email
        };
        if target_email.is_empty() {
            return;
        }
        let display_name = if name.is_empty() {
            target_email.clone()
        } else {
            name
        };
        self.save_user_contact(
            None,
            target_email.clone(),
            display_name,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            Vec::new(),
            cx,
        );
        self.push_toast(
            "add-sender-contact",
            ToastKind::Success,
            format!("已将 {target_email} 添加到通讯录"),
            None,
            cx,
        );
        cx.notify();
    }

    /// WP-08：以此邮件创建过滤器。
    pub(crate) fn create_filter_from_message(
        &mut self,
        sender: &str,
        subject: &str,
        cx: &mut Context<Self>,
    ) {
        let (_, email) = split_sender(sender);
        let addr = if email.is_empty() {
            sender.trim().to_string()
        } else {
            email
        };
        self.push_toast(
            "create-filter-tpl",
            ToastKind::Info,
            format!("已生成过滤条件模板：发件人={addr}，主题包含「{subject}」"),
            None,
            cx,
        );
        cx.notify();
    }

    pub(crate) fn clear_quick_filters(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.clear();
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn set_search_scope(&mut self, scope: SearchScope, cx: &mut Context<Self>) {
        if self.search_scope != scope {
            self.search_scope = scope;
            self.reset_list_pagination();
            self.reload_current_page(cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn clear_server_search(&mut self) {
        self.server_search_loading = false;
        self.server_search_query.clear();
        self.server_search_results.clear();
    }

    pub(crate) fn trigger_server_search(&mut self, cx: &mut Context<Self>) {
        let query = self.search_query.trim().to_string();
        if query.chars().count() < 2 || self.demo_mode || self.server_search_loading {
            return;
        }
        let account_id = if self.search_scope == SearchScope::ThisFolder
            && self.current_view == CurrentView::AccountFolder
        {
            self.folders_by_account
                .iter()
                .find(|(_, fs)| fs.iter().any(|f| f.id == self.selected_folder_id))
                .map(|(aid, _)| *aid)
        } else {
            None
        };
        self.server_search_loading = true;
        self.server_search_query = query.clone();
        self.status_line = SharedString::from(format!("正在搜索服务器：{query}..."));
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SearchServer { query, account_id });
        }
        cx.notify();
    }

    pub(crate) fn toggle_account_expanded(&mut self, account_id: u32, cx: &mut Context<Self>) {
        if self.collapsed_accounts.contains(&account_id) {
            self.collapsed_accounts.remove(&account_id);
        } else {
            self.collapsed_accounts.insert(account_id);
        }
        cx.notify();
    }

    // ---- 阶段二：主菜单补齐（对齐原版 boot.rs / window.rs 的菜单动作）----

    /// 主菜单「显示 / 隐藏账号列表」（Ctrl+Shift+A）：对齐原版
    /// `app.show-accounts`——隐藏或恢复侧栏的账号区段（统一导航保持不动，
    /// 不是隐藏整个侧栏，故不复用 toggle_sidebar）。
    pub(crate) fn toggle_accounts_list(&mut self, cx: &mut Context<Self>) {
        let next = !self.show_accounts;
        self.set_show_accounts(next, cx);
    }

    /// F11 全屏切换（对齐原版 `win.fullscreen`）。
    pub(crate) fn toggle_fullscreen(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        window.toggle_fullscreen();
    }

    /// F1 / ? 快捷键速查弹窗（原版同键可再次按下关闭）。
    pub(crate) fn open_shortcuts(&mut self, cx: &mut Context<Self>) {
        if self.active_modal == ActiveModal::Shortcuts {
            self.active_modal = ActiveModal::None;
        } else {
            self.active_modal = ActiveModal::Shortcuts;
        }
        cx.notify();
    }

    /// 「关于 Hylki」弹窗（对齐原版 win.about）。
    pub(crate) fn open_about(&mut self, cx: &mut Context<Self>) {
        self.active_modal = ActiveModal::About;
        cx.notify();
    }

    /// 检查 GitHub 最新发布；`manual` 为 true 时在关于浮层展示进度与结论。
    pub(crate) fn check_updates(&mut self, manual: bool, cx: &mut Context<Self>) {
        if self.update.checking || self.update.downloading {
            return;
        }
        self.update.checking = true;
        self.update.error = None;
        if manual {
            self.update.status = Some(SharedString::from("正在检查更新…"));
        }
        cx.notify();
        let current = app_version();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { kitemail_mail_core::update::check(current) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.update.checking = false;
                match result {
                    Ok(Some(info)) => {
                        app.update.status = Some(SharedString::from(format!(
                            "发现新版本 v{}（当前 v{}）",
                            info.version, info.current_version
                        )));
                        app.push_toast(
                            "update-available",
                            ToastKind::Info,
                            format!("发现新版本 v{}，可在「关于 KiteMail」中更新", info.version),
                            None,
                            cx,
                        );
                        app.update.info = Some(info);
                    }
                    Ok(None) => {
                        app.update.info = None;
                        app.update.status = Some(SharedString::from("当前已是最新版本"));
                    }
                    Err(error) => {
                        app.update.error = Some(SharedString::from(error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 下载已发现的更新并安装；安装版静默运行安装包，便携版替换 exe 后重启。
    pub(crate) fn download_and_install_update(&mut self, cx: &mut Context<Self>) {
        let Some(info) = self.update.info.clone() else {
            return;
        };
        if self.update.downloading {
            return;
        }
        self.update.downloading = true;
        self.update.error = None;
        self.update.status = Some(SharedString::from(format!("正在下载 v{}…", info.version)));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let bytes = kitemail_mail_core::update::download(&info)?;
                    Ok::<_, String>((info, bytes))
                })
                .await;
            let _ = this.update(cx, |app, cx| match result {
                Ok((info, bytes)) => {
                    app.update.pending_install = Some((info, bytes));
                    app.status_line = SharedString::from("正在安装更新，程序即将重启…");
                    cx.notify();
                    app.quit_app(cx);
                }
                Err(error) => {
                    app.update.downloading = false;
                    app.update.status = None;
                    app.update.error = Some(SharedString::from(error));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // ---- 阶段二：文件夹右键动作（对齐原版 sidebar/menus.rs 的 folder_menu_items）----

    /// 右键「刷新此账号」：独立同步指定账号的文件夹与邮件（demo 模式禁用）。
    pub(crate) fn sync_account(&mut self, account_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        let label = self
            .accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(|a| a.display_label())
            .unwrap_or_else(|| format!("账号 #{account_id}"));
        if let Some(ref w) = self.worker {
            self.syncing_accounts.insert(account_id);
            self.account_sync_errors.remove(&account_id);
            self.status_line = SharedString::from(format!("正在同步 {label}..."));
            w.send(MailRequest::SyncAccount {
                account_id,
                user_initiated: true,
            });
        }
        cx.notify();
    }

    /// 右键「刷新此文件夹」：复用现有 `MailRequest::SyncFolder`（demo 模式禁用）。
    pub(crate) fn refresh_folder(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        if let Some(ref w) = self.worker {
            self.status_line = SharedString::from("正在同步文件夹...");
            w.send(MailRequest::SyncFolder {
                account_id,
                folder_id,
                folder_path,
                user_initiated: true,
            });
        }
        cx.notify();
    }

    /// 右键「全部标为已读」：对一个账号文件夹批量发起 `MarkFolderAllRead`
    /// 并乐观清除当前列表中该文件夹的未读标记（demo 模式禁用）。
    pub(crate) fn mark_folder_all_read(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        let current_folder =
            self.current_view == CurrentView::AccountFolder && self.selected_folder_id == folder_id;
        if current_folder || self.current_view == CurrentView::UnifiedInbox {
            for item in self
                .current_page
                .items
                .iter_mut()
                .filter(|m| m.folder_id == folder_id)
            {
                item.unread = false;
            }
        }
        if self.worker.is_some() {
            self.push_toast(
                "mark-folder-read",
                ToastKind::Info,
                "正在将文件夹全部标为已读...",
                None,
                cx,
            );
            if let Some(ref w) = self.worker {
                w.send(MailRequest::MarkFolderAllRead {
                    account_id,
                    folder_id,
                    folder_path,
                });
            }
        }
        cx.notify();
    }

    /// 统一收件箱行右键「全部标为已读」：对所有账号的收件箱批量发起，
    /// 并乐观清除当前统一收件箱页面的未读标记（demo 模式禁用）。
    pub(crate) fn mark_all_inboxes_read(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        let targets: Vec<(u32, u32, String)> = self
            .folders_by_account
            .values()
            .flatten()
            .filter(|f| f.path.eq_ignore_ascii_case("INBOX") || f.name.contains("收件箱"))
            .map(|f| (f.account_id, f.id, f.path.clone()))
            .collect();
        if targets.is_empty() {
            return;
        }
        if let Some(ref w) = self.worker {
            for (account_id, folder_id, folder_path) in &targets {
                w.send(MailRequest::MarkFolderAllRead {
                    account_id: *account_id,
                    folder_id: *folder_id,
                    folder_path: folder_path.clone(),
                });
            }
        }
        if self.current_view == CurrentView::UnifiedInbox {
            let inbox_folder_ids: HashSet<u32> = targets.iter().map(|(_, id, _)| *id).collect();
            for item in self.current_page.items.iter_mut() {
                if inbox_folder_ids.contains(&item.folder_id) {
                    item.unread = false;
                }
            }
        }
        self.push_toast(
            "mark-all-inboxes-read",
            ToastKind::Info,
            format!("正在把 {} 个账号的收件箱全部标为已读...", targets.len()),
            None,
            cx,
        );
        cx.notify();
    }

    /// 右键 Trash / Junk「清空文件夹…」：进入二次确认（对齐原版
    /// Empty Trash… 的确认交互；Graph 账号已在菜单禁用）。
    pub(crate) fn request_empty_folder(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        folder_name: String,
        cx: &mut Context<Self>,
    ) {
        self.pending_empty_folder = Some((account_id, folder_id, folder_path, folder_name));
        self.sync_reader_popup_occlusion();
        cx.notify();
    }

    /// 取消「清空文件夹」确认。
    pub(crate) fn cancel_empty_folder(&mut self, cx: &mut Context<Self>) {
        self.pending_empty_folder = None;
        self.sync_reader_popup_occlusion();
        cx.notify();
    }

    /// 确认清空：发 `MailRequest::EmptyFolder` 并乐观清空当前列表中该文件夹的条目。
    pub(crate) fn confirm_empty_folder(&mut self, cx: &mut Context<Self>) {
        let Some((account_id, folder_id, folder_path, _)) = self.pending_empty_folder.take() else {
            return;
        };
        self.sync_reader_popup_occlusion();
        if self.current_view == CurrentView::AccountFolder && self.selected_folder_id == folder_id {
            self.current_page.items.clear();
            self.current_page.total = 0;
            self.clear_selected_message();
        }
        if self.worker.is_some() {
            self.push_toast(
                "empty-folder",
                ToastKind::Info,
                "正在清空文件夹...",
                None,
                cx,
            );
            if let Some(ref w) = self.worker {
                w.send(MailRequest::EmptyFolder {
                    account_id,
                    folder_id,
                    folder_path,
                });
            }
        }
        cx.notify();
    }

    /// 右键账号「移除账号…」：进入二次确认（demo 模式禁用）。
    pub(crate) fn request_remove_account(
        &mut self,
        account_id: u32,
        account_label: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        self.pending_remove_account = Some((account_id, account_label));
        self.sync_reader_popup_occlusion();
        cx.notify();
    }

    /// 取消「移除账号」确认。
    pub(crate) fn cancel_remove_account(&mut self, cx: &mut Context<Self>) {
        self.pending_remove_account = None;
        self.sync_reader_popup_occlusion();
        cx.notify();
    }

    /// 确认移除账号：调用 `delete_account` 清理配置、缓存与凭据。
    pub(crate) fn confirm_remove_account(&mut self, cx: &mut Context<Self>) {
        if let Some((account_id, _)) = self.pending_remove_account.take() {
            self.sync_reader_popup_occlusion();
            self.delete_account(account_id, cx);
        }
    }

    // ---- 阶段 3：全局路由、偏好、命令面板、快捷键（方案文档第五节）----

    /// 附件总览数据请求（进入视图 / 搜索词变化时触发；demo 模式直接加载模拟附件）。
    fn request_gallery_items(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            let items = self
                .demo_store
                .list_cached_attachments(&self.gallery_query, 0, 200);
            self.gallery_items = items.clone();
            if let Some(ref g) = self.gallery {
                g.update(cx, |state, cx| {
                    state.set_items(items);
                    cx.notify();
                });
            }
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::ListCachedAttachments {
                query: self.gallery_query.clone(),
                offset: 0,
                limit: 200,
            });
        }
    }

    /// 进入附件总览主视图（侧栏底部入口）。
    pub(crate) fn open_gallery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.gallery.is_none() {
            let entity = cx.new(|cx| GalleryState::new(window, cx));
            let sub = cx.subscribe_in(
                &entity,
                window,
                |this, _gallery, event: &GalleryEvent, _window, cx| match event {
                    GalleryEvent::QueryChanged(query) => {
                        this.gallery_query = query.clone();
                        this.request_gallery_items(cx);
                    }
                    // 账号筛选由组件内部做客户端过滤，无需重新请求。
                    GalleryEvent::AccountFilterChanged(_) => {}
                    GalleryEvent::SaveAttachment(attachment_id) => {
                        this.save_gallery_attachment(*attachment_id, cx);
                    }
                    GalleryEvent::LocateMessage(message_id) => {
                        this.locate_gallery_message(*message_id, cx);
                    }
                    // F-6：图片附件预览——读取本地缓存的附件字节后回填浮层。
                    GalleryEvent::PreviewImage(attachment_id) => {
                        this.fetch_gallery_preview(*attachment_id, cx);
                    }
                    // WP-10：网格视图请求图片缩略图。
                    GalleryEvent::RequestThumbnail(attachment_id) => {
                        if !this.demo_mode {
                            if let Some(ref w) = this.worker {
                                w.send(MailRequest::FetchAttachmentBytes {
                                    attachment_id: *attachment_id,
                                });
                            }
                        }
                    }
                },
            );
            self.gallery = Some(entity);
            self.gallery_sub = Some(sub);
        }
        self.main_view = MainContentView::Gallery;
        // P3：切到 Gallery 即导航完成，收起浮层侧栏。
        self.close_sidebar_peek();
        // 同步账号筛选列表并按当前搜索词重新拉取缓存数据。
        let accounts = self
            .accounts
            .iter()
            .filter(|a| a.enabled)
            .map(|a| (a.id, a.display_label()))
            .collect();
        if let Some(ref g) = self.gallery {
            g.update(cx, |state, _cx| {
                state.set_demo_mode(self.demo_mode);
                state.set_accounts(accounts);
            });
        }
        self.request_gallery_items(cx);
        cx.notify();
    }

    /// 附件总览「保存」：复用现有 rfd 保存对话框 + `SaveAttachment` 流程。
    fn save_gallery_attachment(&mut self, attachment_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            if let Some(ref g) = self.gallery {
                g.update(cx, |state, cx| {
                    state.set_item_error(attachment_id, "演示模式下不支持导出真实附件");
                    cx.notify();
                });
            }
            return;
        }
        if let Some(ref g) = self.gallery {
            g.update(cx, |state, cx| {
                state.set_saving(attachment_id, true);
                cx.notify();
            });
        }
        let filename = self
            .gallery_items
            .iter()
            .find(|item| item.id == attachment_id)
            .map(|item| item.filename.clone())
            .unwrap_or_else(|| "attachment".to_string());
        self.save_attachment(attachment_id, &filename, cx);
    }

    /// 附件总览「定位到原邮件」：切回三栏并加载该邮件正文。
    fn locate_gallery_message(&mut self, message_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.main_view = MainContentView::Mail;
            self.right_mode = RightPaneMode::Reader;
            if let Some(detail) = self.demo_message_detail(message_id) {
                self.set_selected_message(detail);
            } else {
                self.clear_selected_message();
            }
            cx.notify();
            return;
        }
        let Some(item) = self
            .gallery_items
            .iter()
            .find(|item| item.message_id == message_id)
        else {
            return;
        };
        let account_id = item.account_id;
        self.main_view = MainContentView::Mail;
        self.right_mode = RightPaneMode::Reader;
        self.read_mark_generation = self.read_mark_generation.wrapping_add(1);
        let gen = self.read_mark_generation;
        self.load_message_detail_for_reader(account_id, message_id, 0, false, "", gen, cx);
        cx.notify();
    }

    // ---- F-6 附件总览图片预览 ----

    /// 网格 / 列表中的图片附件点击预览：请求读取本地缓存的附件字节。
    /// demo 模式无真实字节，直接以占位浮层展示。
    pub(crate) fn fetch_gallery_preview(&mut self, attachment_id: u32, cx: &mut Context<Self>) {
        self.gallery_preview_pending = Some(attachment_id);
        if self.demo_mode {
            if let Some(ref g) = self.gallery {
                g.update(cx, |state, cx| {
                    state.set_preview_unavailable();
                    cx.notify();
                });
            }
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::FetchAttachmentBytes { attachment_id });
        }
        cx.notify();
    }

    // ---- F-7 一键退订 ----

    // ---- 已读回执（RFC 8098）：三个阅读入口的统一处理 ----

    /// 账号的全部发信身份（主地址 + 别名）；判定与发信都按此比对。
    pub(crate) fn account_identities(&self, account_id: u32) -> Vec<String> {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(kitemail_mail_core::receipt::account_identities)
            .unwrap_or_default()
    }

    /// 发件人仿冒警告显示模型：三处阅读器（原生卡片 / WebView 会话卡片 /
    /// 独立阅读窗）共用。优先消费缓存的结构化 `SenderCheck`（抓取时随信头
    /// 计算落库）；旧缓存缺头为 `None` 时从已取得的信头现场计算，缺头
    /// 一律按「未核验」处理。`Suspicious` 级别横幅受 `show_spoof_banner`
    /// 控制，`Fail`（可信来源的认证失败）始终提示。
    pub(crate) fn spoof_warning(
        &self,
        account_id: u32,
        sender: &str,
        cached: Option<&kitemail_mail_core::verify::SenderCheck>,
        auth_results: Option<&str>,
    ) -> kitemail_mail_core::verify::SpoofWarning {
        use kitemail_mail_core::verify;
        let trusted = self.trusted_receiver_domains(account_id);
        let check = cached.cloned().unwrap_or_else(|| {
            verify::check_headers(
                &verify::SenderHeaders::from_parts(sender, None, None, auth_results),
                &trusted,
            )
        });
        verify::spoof_warning(&check, self.prefs.show_spoof_banner)
    }

    /// 账号收件域 + 已知收件服务商域名合并出的可信接收域列表。
    fn trusted_receiver_domains(&self, account_id: u32) -> Vec<String> {
        use kitemail_mail_core::verify;
        let account_domains = self
            .accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(verify::account_receiver_domains)
            .unwrap_or_default();
        verify::trusted_receiver_domains(&account_domains)
    }

    /// 主窗当前详情里某封邮件的回执处理状态：外层 `None` 表示这封邮件不在当前详情中。
    ///
    /// 独立阅读窗没有自己的 worker 通道，靠它把 worker 写回的状态同步到本地卡片。
    pub(crate) fn receipt_answer_for(
        &self,
        message_id: u32,
    ) -> Option<Option<kitemail_mail_core::receipt::ReceiptAnswer>> {
        let detail = self.selected_message.as_ref()?;
        if detail.id == message_id {
            return Some(detail.receipt_answer);
        }
        detail
            .thread_messages
            .iter()
            .find(|m| m.id == message_id)
            .map(|m| m.receipt_answer)
    }

    /// 查验一封邮件的回执请求：卡片是否显示，以及是否需要自动发送。
    ///
    /// 原生阅读器卡片、WebView 会话卡片与独立阅读窗都调用这里，保证三处
    /// 的显示与自动发送判定完全一致；`card_visible` 表示该卡片此刻真的在屏幕上
    /// （折叠卡片、隐藏的阅读器传 `false`）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn receipt_card(
        &mut self,
        account_id: u32,
        message_id: u32,
        request: Option<&kitemail_mail_core::receipt::ReceiptRequest>,
        answer: Option<kitemail_mail_core::receipt::ReceiptAnswer>,
        folder_path: &str,
        sender: &str,
        to: &str,
        cc: &str,
        card_visible: bool,
    ) -> ReceiptCardState {
        use kitemail_mail_core::receipt;
        let policy = receipt::ReceiptPolicy::parse(&self.prefs.read_receipt_policy);
        let identities = self.account_identities(account_id);
        let (outgoing, junk) = receipt::folder_flags(folder_path);
        let (sender_addr, _) = split_sender(sender);
        let key_pair = (account_id, message_id);
        let inflight = self.receipt_inflight.contains(&key_pair);
        let auto_attempted = self.receipt_auto_attempted.contains(&key_pair);
        let facts = receipt::ReceiptFacts {
            policy,
            answered: answer.is_some(),
            outgoing,
            junk,
            from_self: identities
                .iter()
                .any(|own| own.eq_ignore_ascii_case(sender_addr.trim())),
            card_visible,
            self_addressed: receipt::contains_identity(&format!("{to}, {cc}"), &identities),
            keyless: request.is_some_and(|r| r.message_id.trim().is_empty()),
        };
        let (state, should_auto) =
            resolve_receipt_card(inflight, auto_attempted, request, answer, facts);
        if should_auto {
            self.receipt_auto_attempted.insert(key_pair);
            self.dispatch_read_receipt(account_id, message_id);
        }
        state
    }

    /// 派发一次自动回执投递（策略 `always` 且四个前提齐备时），并记为在途。
    fn dispatch_read_receipt(&mut self, account_id: u32, message_id: u32) {
        if !self.receipt_inflight.insert((account_id, message_id)) {
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::AnswerReadReceipt {
                account_id,
                message_id,
                send: true,
                automatic: true,
            });
        } else {
            self.receipt_inflight.remove(&(account_id, message_id));
        }
    }

    /// 回执卡片上的「发送回执 / 不发送 / 重试」点击入口。
    pub(crate) fn answer_read_receipt(
        &mut self,
        account_id: u32,
        message_id: u32,
        send: bool,
        automatic: bool,
        cx: &mut Context<Self>,
    ) {
        // 先记为在途：卡片立刻消失，重复渲染与连点都不会重复派发。
        if !self.receipt_inflight.insert((account_id, message_id)) {
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::AnswerReadReceipt {
                account_id,
                message_id,
                send,
                automatic,
            });
        } else {
            self.receipt_inflight.remove(&(account_id, message_id));
            // 没有 worker 时「不发送」也要就地生效，避免卡片反复出现。
            if !send {
                if let Some(detail) = self
                    .selected_message
                    .as_mut()
                    .filter(|d| d.id == message_id)
                {
                    Arc::make_mut(detail).receipt_answer =
                        Some(kitemail_mail_core::receipt::ReceiptAnswer::Refused);
                }
            }
        }
        cx.notify();
    }

    /// 退订横幅「退订」按钮：进入卡内二次确认（对齐原版 confirm 流程）。
    #[allow(dead_code)]
    pub(crate) fn request_unsubscribe(&mut self, message_id: u32, cx: &mut Context<Self>) {
        self.pending_unsubscribe = Some(message_id);
        cx.notify();
    }

    /// 退订确认条「取消」。
    #[allow(dead_code)]
    pub(crate) fn cancel_unsubscribe(&mut self, cx: &mut Context<Self>) {
        self.pending_unsubscribe = None;
        cx.notify();
    }

    /// 执行退订：one-click 句柄直接 POST（原版行为）；https 打开浏览器；
    /// mailto 交给系统处理（gpui open_url 走系统 shell，可唤起默认邮件客户端）。
    pub(crate) fn trigger_unsubscribe(
        &mut self,
        url: &str,
        one_click: bool,
        cx: &mut Context<Self>,
    ) {
        self.pending_unsubscribe = None;
        let Some(parsed) = crate::webview_host::parse_external_url(url.trim()) else {
            self.push_toast(
                "unsubscribe",
                ToastKind::Error,
                "该退订地址不受支持（仅支持有效的 http/https/mailto）",
                None,
                cx,
            );
            cx.notify();
            return;
        };
        let clean_url = parsed.as_str();
        if one_click && parsed.scheme() == "https" {
            if self.demo_mode {
                self.push_toast(
                    "unsubscribe",
                    ToastKind::Info,
                    "演示模式：已模拟发送一键退订请求（不访问网络）",
                    None,
                    cx,
                );
                cx.notify();
                return;
            }
            if self.worker.is_some() {
                self.push_toast(
                    "unsubscribe",
                    ToastKind::Info,
                    "正在发送一键退订请求...",
                    None,
                    cx,
                );
                if let Some(ref w) = self.worker {
                    w.send(MailRequest::UnsubscribeOneClick {
                        url: clean_url.to_string(),
                    });
                }
            }
        } else if matches!(parsed.scheme(), "http" | "https") {
            self.push_toast(
                "unsubscribe",
                ToastKind::Info,
                "已在浏览器打开退订页面",
                None,
                cx,
            );
            self.open_link(clean_url, cx);
        } else if parsed.scheme() == "mailto" {
            // gpui open_url 经系统 shell 打开，mailto 唤起默认邮件客户端。
            self.push_toast(
                "unsubscribe",
                ToastKind::Info,
                "已调用系统邮件客户端发送退订邮件",
                None,
                cx,
            );
            cx.open_url(clean_url);
        }
        cx.notify();
    }

    /// 确认退订（保留兼容）。
    #[allow(dead_code)]
    pub(crate) fn confirm_unsubscribe(&mut self, _message_id: u32, cx: &mut Context<Self>) {
        if let Some((url, one_click)) = self.selected_message.as_ref().and_then(|d| {
            d.unsubscribe_url
                .clone()
                .map(|u| (u, d.unsubscribe_one_click))
        }) {
            self.trigger_unsubscribe(&url, one_click, cx);
        }
    }

    /// 联系人数据请求（进入视图 / 搜索词变化时触发；demo 模式直接聚合模拟发件人）。
    fn request_known_contacts(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            let items = self
                .demo_store
                .list_known_contacts(&self.contacts_query, 0, 500);
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_contacts(items);
                    cx.notify();
                });
            }
            return;
        }
        if let Some(ref w) = self.worker {
            self.contacts_request_generation = self.contacts_request_generation.wrapping_add(1);
            if self.inflight_contacts_requests.len() >= 32 {
                self.inflight_contacts_requests.pop_front();
            }
            self.inflight_contacts_requests.push_back((
                self.contacts_request_generation,
                self.contacts_query.clone(),
            ));
            w.send(MailRequest::ListKnownContacts {
                query: self.contacts_query.clone(),
                offset: 0,
                limit: 500,
                auto_collect: true,
            });
        }
    }

    /// 联系人搜索输入 150ms 防抖调度：输入变化先递增世代号，到期且仍是最新输入再发查询。
    fn schedule_contacts_search(&mut self, cx: &mut Context<Self>) {
        self.contacts_search_debounce_gen = self.contacts_search_debounce_gen.wrapping_add(1);
        let debounce_gen = self.contacts_search_debounce_gen;
        if self.demo_mode {
            self.request_known_contacts(cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.contacts_search_debounce_gen == debounce_gen {
                    app.request_known_contacts(cx);
                }
            });
        })
        .detach();
    }

    /// 进入联系人主视图（侧栏底部入口）。
    pub(crate) fn open_contacts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.contacts.is_none() {
            let entity = cx.new(|cx| ContactsState::new(window, cx));
            let sub = cx.subscribe_in(
                &entity,
                window,
                |this, _contacts, event: &ContactsEvent, window, cx| match event {
                    ContactsEvent::QueryChanged(query) => {
                        this.contacts_query = query.clone();
                        this.contacts_request_generation =
                            this.contacts_request_generation.wrapping_add(1);
                        this.schedule_contacts_search(cx);
                    }
                    ContactsEvent::ComposeTo(email) => {
                        this.compose_to_contact(email.clone(), window, cx);
                    }
                    ContactsEvent::SaveContact {
                        id,
                        email,
                        display_name,
                        notes,
                        phone,
                        organization,
                        job_title,
                        birthday,
                        groups,
                    } => {
                        this.save_user_contact(
                            *id,
                            email.clone(),
                            display_name.clone(),
                            notes.clone(),
                            phone.clone(),
                            organization.clone(),
                            job_title.clone(),
                            birthday.clone(),
                            groups.clone(),
                            cx,
                        );
                    }
                    ContactsEvent::DeleteContact(contact_id) => {
                        this.delete_user_contact(*contact_id, cx);
                    }
                    ContactsEvent::ImportContacts => {
                        this.import_contacts_file(cx);
                    }
                    ContactsEvent::ExportContacts { kind, items } => {
                        this.export_contacts(*kind, items.clone(), cx);
                    }
                },
            );
            self.contacts = Some(entity);
            self.contacts_sub = Some(sub);
        }
        if let Some(ref c) = self.contacts {
            c.update(cx, |state, _cx| state.set_demo_mode(self.demo_mode));
        }
        self.main_view = MainContentView::Contacts;
        // P3：切到联系人页即导航完成，收起浮层侧栏。
        self.close_sidebar_peek();
        self.request_known_contacts(cx);
        cx.notify();
    }

    /// 联系人页「给 TA 写信」：切回三栏并预填收件人。
    fn compose_to_contact(&mut self, email: String, window: &mut Window, cx: &mut Context<Self>) {
        self.main_view = MainContentView::Mail;
        self.start_new_compose(window, cx);
        self.set_recipient_field_text(ComposeAddressField::To, &email, window, cx);
        cx.notify();
    }

    // ---- F-5 用户联系人 CRUD 与导入 / 导出 ----

    /// 保存用户联系人（新建或编辑；去重校验已在联系人页完成）。
    #[allow(clippy::too_many_arguments)]
    fn save_user_contact(
        &mut self,
        id: Option<u32>,
        email: String,
        display_name: String,
        notes: String,
        phone: String,
        organization: String,
        job_title: String,
        birthday: String,
        groups: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(false, "演示模式下不支持修改联系人数据库");
                    cx.notify();
                });
            }
            self.push_toast(
                "contacts-demo",
                ToastKind::Info,
                "演示模式下不支持修改联系人数据库",
                None,
                cx,
            );
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SaveUserContact {
                contact: UserContact {
                    id: id.unwrap_or(0),
                    email,
                    display_name,
                    notes,
                    phone,
                    organization,
                    job_title,
                    birthday,
                    groups,
                },
            });
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(true, "已保存联系人");
                    cx.notify();
                });
            }
            self.push_toast(
                "contact-saved",
                ToastKind::Success,
                "已保存联系人",
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// 删除用户联系人（仅自定义联系人可删，`contact_id` 为行 ID）。
    fn delete_user_contact(&mut self, contact_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(false, "演示模式下不支持删除联系人");
                    cx.notify();
                });
            }
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::DeleteUserContact { contact_id });
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(true, "已删除联系人");
                    cx.notify();
                });
            }
            self.push_toast(
                "contact-deleted",
                ToastKind::Success,
                "已删除联系人",
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// 联系人导入：rfd 选择 .vcf / .csv 文件，按内容特征识别格式解析后批量入库。
    fn import_contacts_file(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(false, "演示模式下不支持导入联系人");
                    cx.notify();
                });
            }
            cx.notify();
            return;
        }
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let path = rfd::FileDialog::new()
                        .add_filter("联系人文件 (vCard / CSV)", &["vcf", "csv"])
                        .pick_file()?;
                    let text = match std::fs::read_to_string(&path) {
                        Ok(text) => text,
                        Err(e) => return Some(Err(format!("读取联系人文件失败：{e}"))),
                    };
                    // 按扩展名或内容特征（BEGIN:VCARD）识别格式；解析失败的行被跳过。
                    let contacts = if contacts_io::looks_like_vcard(&path, &text) {
                        contacts_io::parse_vcards(&text)
                    } else {
                        contacts_io::parse_csv_contacts(&text)
                    };
                    Some(Ok(contacts))
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.file_dialog_open = false;
                let Some(res) = outcome else {
                    return;
                };
                let contacts = match res {
                    Ok(c) => c,
                    Err(err) => {
                        if let Some(ref c) = app.contacts {
                            let m = err.clone();
                            c.update(cx, |state, cx| {
                                state.set_feedback(false, m);
                                cx.notify();
                            });
                        }
                        app.push_toast("contacts-import-err", ToastKind::Error, err, None, cx);
                        cx.notify();
                        return;
                    }
                };
                if contacts.is_empty() {
                    let msg = "未在文件中找到带邮箱的联系人（支持 vCard 与 CSV）";
                    if let Some(ref c) = app.contacts {
                        c.update(cx, |state, cx| {
                            state.set_feedback(false, msg);
                            cx.notify();
                        });
                    }
                    app.push_toast("contacts-import-empty", ToastKind::Warning, msg, None, cx);
                    cx.notify();
                    return;
                }
                let count = contacts.len();
                if let Some(ref w) = app.worker {
                    if let Some(ref c) = app.contacts {
                        c.update(cx, |state, cx| {
                            state.set_feedback(true, format!("正在导入 {count} 个联系人..."));
                            cx.notify();
                        });
                    }
                    w.send(MailRequest::ImportUserContacts { contacts });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 联系人导出：把联系人页当前列表写入 vCard / CSV 文件（demo 模式同样可用）。
    fn export_contacts(
        &mut self,
        kind: ContactExportKind,
        items: Vec<KnownContact>,
        cx: &mut Context<Self>,
    ) {
        if items.is_empty() {
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(false, "暂无可导出的联系人");
                    cx.notify();
                });
            }
            cx.notify();
            return;
        }
        let count = items.len();
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        let (title, filter_label, filter_exts, default_name) = match kind {
            ContactExportKind::Vcard => (
                "导出 vCard 联系人",
                "vCard 文件",
                &["vcf"][..],
                "contacts.vcf",
            ),
            ContactExportKind::Csv => ("导出 CSV 联系人", "CSV 文件", &["csv"][..], "contacts.csv"),
        };
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let dest = rfd::FileDialog::new()
                        .set_title(title)
                        .add_filter(filter_label, filter_exts)
                        .set_file_name(default_name)
                        .save_file()?;
                    let user_contacts: Vec<UserContact> = items
                        .iter()
                        .map(|c| UserContact {
                            id: c.id,
                            email: c.email.clone(),
                            display_name: c.name.clone(),
                            notes: c.notes.clone(),
                            phone: c.phone.clone(),
                            organization: c.organization.clone(),
                            job_title: c.job_title.clone(),
                            birthday: c.birthday.clone(),
                            groups: c.groups.clone(),
                        })
                        .collect();
                    let content = match kind {
                        ContactExportKind::Vcard => contacts_io::export_vcards(&user_contacts),
                        ContactExportKind::Csv => contacts_io::export_csv(&user_contacts),
                    };
                    let res = std::fs::write(&dest, content);
                    Some((dest, res))
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.file_dialog_open = false;
                let Some((dest, res)) = outcome else {
                    return;
                };
                match res {
                    Ok(()) => {
                        let msg = format!("已导出 {} 个联系人至 {}", count, dest.display());
                        if let Some(ref c) = app.contacts {
                            let m = msg.clone();
                            c.update(cx, |state, cx| {
                                state.set_feedback(true, m);
                                cx.notify();
                            });
                        }
                        app.push_toast("contacts-exported", ToastKind::Success, msg, None, cx);
                    }
                    Err(e) => {
                        let err = format!("写入联系人文件失败：{e}");
                        if let Some(ref c) = app.contacts {
                            let m = err.clone();
                            c.update(cx, |state, cx| {
                                state.set_feedback(false, m);
                                cx.notify();
                            });
                        }
                        app.push_toast("contacts-export-err", ToastKind::Error, err, None, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开统一设置窗口（侧栏菜单 / 命令面板 / Ctrl+,）。
    pub(crate) fn open_preferences(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.app_locked {
            return;
        }
        let tab = if self.prefs.settings_open_accounts {
            PrefTab::MailAccounts
        } else {
            PrefTab::General
        };
        self.open_settings_on_tab(tab, cx);
    }

    /// 打开独立设置窗口并切换到指定分类页。
    pub(crate) fn open_settings_on_tab(&mut self, tab: PrefTab, cx: &mut Context<Self>) {
        self.open_settings_window(SettingsOpenTarget::Tab(tab), cx);
    }

    fn with_settings_window(
        &self,
        cx: &Context<Self>,
        f: impl FnOnce(&mut SettingsWindow, &mut Window, &mut Context<SettingsWindow>) + 'static,
    ) {
        let Some((handle, entity)) = self.settings_window.clone() else {
            return;
        };
        cx.spawn(async move |_, cx| {
            cx.update(|cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = entity.update(cx, |win, cx| f(win, window, cx));
                });
            });
        })
        .detach();
    }

    fn open_settings_window(&mut self, target: SettingsOpenTarget, cx: &mut Context<Self>) {
        if self.app_locked || self.settings_window_opening {
            return;
        }
        self.settings_window_opening = true;
        let existing = self.settings_window.clone();
        let initial_prefs = self.prefs.clone();
        let app_entity = cx.entity();

        cx.spawn(async move |this, cx| {
            let outcome: Option<(AnyWindowHandle, Entity<SettingsWindow>)> = cx.update(|cx| {
                if app_entity.read(cx).app_locked {
                    return None;
                }
                if let Some((handle, entity)) = existing {
                    let target_copy = target.clone();
                    let ok = handle.update(cx, |_, window, cx| {
                        window.activate_window();
                        let _ = entity.update(cx, |win, cx| match target_copy {
                            SettingsOpenTarget::Tab(tab) => win.select_tab(tab, window, cx),
                            // 任务二：跳转到指定账号编辑 / 新建前先走未保存确认
                            //（保存 / 放弃 / 继续编辑），保存成功后再执行跳转。
                            SettingsOpenTarget::EditAccount(Some(ref cfg)) => {
                                win.request_edit_account_editor(cfg.id, window, cx);
                            }
                            SettingsOpenTarget::EditAccount(None) => {
                                win.request_new_account_editor(window, cx);
                            }
                            SettingsOpenTarget::PresetAccount(idx) => {
                                win.request_preset_account_editor(idx, window, cx);
                            }
                        });
                    });
                    if ok.is_ok() {
                        return Some((handle, entity));
                    }
                }

                let (initial_tab, edit_acc, preset_idx, open_account_editor) = match target {
                    SettingsOpenTarget::Tab(tab) => (tab, None, None, false),
                    SettingsOpenTarget::EditAccount(cfg) => {
                        (PrefTab::MailAccounts, cfg, None, true)
                    }
                    SettingsOpenTarget::PresetAccount(idx) => {
                        (PrefTab::MailAccounts, None, Some(idx), true)
                    }
                };

                let centered = Bounds::centered(None, size(px(920.0), px(848.0)), cx);
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(centered)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("偏好设置".into()),
                        appears_transparent: true,
                        traffic_light_position: None,
                    }),
                    ..Default::default()
                };
                match gpui_kit::open_window(options, cx, move |window, cx| {
                    window.set_window_title("偏好设置");
                    cx.new(|cx| {
                        SettingsWindow::new(
                            app_entity,
                            initial_prefs,
                            initial_tab,
                            edit_acc,
                            preset_idx,
                            open_account_editor,
                            window,
                            cx,
                        )
                    })
                }) {
                    Ok((handle, entity)) => {
                        #[cfg(target_os = "windows")]
                        crate::apply_window_icon();
                        Some((handle.into(), entity))
                    }
                    Err(_) => None,
                }
            });

            let _ = this.update(cx, |app, cx| {
                app.settings_window_opening = false;
                if app.app_locked {
                    if let Some((handle, _)) = outcome {
                        cx.defer(move |cx| {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        });
                    }
                    return;
                }
                app.settings_window = outcome;
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn clear_settings_window_ref(&mut self) {
        self.settings_window = None;
        self.settings_window_opening = false;
        self.settings_toasts = WindowToastQueue::default();
    }

    /// 审计第 7 项：隐藏 / 恢复文件夹的唯一保存操作。
    ///
    /// 生效来源是 `AccountConfig.hidden_folders`（键为账号 ID + 远端完整路径）。
    /// 账号表单、右键隐藏与右键恢复都走这里，写入磁盘后完整侧栏与图标窄轨读同一份
    /// 账号配置，两条渲染路径同时刷新。
    pub(crate) fn set_folder_hidden(
        &mut self,
        account_id: u32,
        path: &str,
        hidden: bool,
        cx: &mut Context<Self>,
    ) {
        // 首次操作前先把旧偏好记录迁移走，避免新写入的状态又被旧数据盖回去。
        self.migrate_legacy_hidden_folders(cx);
        let Some(account) = self.accounts.iter_mut().find(|a| a.id == account_id) else {
            return;
        };
        if !account.set_folder_hidden(path, hidden) {
            return;
        }
        let account = account.clone();
        self.save_hidden_folders(&account, cx);
        cx.notify();
    }

    /// 审计第 7 项：取消该账号全部隐藏文件夹（账号右键「显示全部隐藏文件夹」）。
    pub(crate) fn show_all_hidden_folders(&mut self, account_id: u32, cx: &mut Context<Self>) {
        self.migrate_legacy_hidden_folders(cx);
        let Some(account) = self.accounts.iter_mut().find(|a| a.id == account_id) else {
            return;
        };
        if !account.clear_hidden_folders() {
            return;
        }
        let account = account.clone();
        self.save_hidden_folders(&account, cx);
        cx.notify();
    }

    /// 隐藏列表落盘：只改 `accounts.toml` 中该账号的 `hidden_folders`，
    /// 不触碰凭据与其他账号设置。
    fn save_hidden_folders(&mut self, account: &AccountConfig, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        if let Err(e) = config::upsert_account_in(&config::data_dir(), account.clone()) {
            self.push_settings_or_main_toast(
                "hidden-folders-save-fail",
                ToastKind::Error,
                e,
                None,
                cx,
            );
        }
    }

    /// 审计第 7 项：启动或首次操作时把旧偏好 `prefs.sidebar_hidden_folders`
    /// 按账号合并进 `AccountConfig.hidden_folders` 并去重。
    ///
    /// 只有账号配置成功落盘后才清理旧记录；失败时保留旧记录，下次启动或操作时重试，
    /// 不会出现「旧记录已删、账号配置没写进去」而丢失用户隐藏列表的情况。
    /// 指向已删除账号的旧记录按 mail-core 里的说明（见
    /// [`config::migrate_sidebar_hidden_folders`]）一并丢弃。
    pub(crate) fn migrate_legacy_hidden_folders(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode || self.prefs.sidebar_hidden_folders.is_empty() {
            return;
        }
        let outcome = config::migrate_sidebar_hidden_folders(&mut self.accounts, &self.prefs);
        let pending: Vec<AccountConfig> = self
            .accounts
            .iter()
            .filter(|a| outcome.changed_account_ids.contains(&a.id))
            .cloned()
            .collect();
        let data_dir = config::data_dir();
        let mut failure: Option<String> = None;
        for account in pending {
            if let Err(e) = config::upsert_account_in(&data_dir, account) {
                failure = Some(e);
                break;
            }
        }
        if let Some(e) = failure {
            self.push_settings_or_main_toast(
                "hidden-folders-migrate-fail",
                ToastKind::Error,
                format!("{e}（旧版隐藏文件夹记录已保留，下次启动或操作时重试）"),
                None,
                cx,
            );
            return;
        }
        self.mutate_preferences(cx, |prefs| config::commit_hidden_folder_migration(prefs));
        if outcome.migrated > 0 {
            self.status_line = SharedString::from("已把旧版侧栏隐藏文件夹记录迁移到账号设置");
        }
    }

    /// 设置页「试听」：解析当前音色后异步播放，与实际通知共用
    /// [`sound::play`] 入口，可反复点击重听。不做任何偏好写入。
    pub(crate) fn preview_notification_sound(&self) {
        sound::preview(&self.prefs.notification_sound);
    }

    /// 把当前 `self.prefs` 经序列化异步落盘通道写入磁盘。
    fn enqueue_preferences_save(&mut self) {
        self.prefs_save_generation = self.prefs_save_generation.wrapping_add(1);
        self.prefs_saver.enqueue(
            self.prefs_save_generation,
            config::data_dir(),
            self.prefs.clone(),
        );
    }

    /// 应用偏好变更并统一触发对应副作用与异步序列化落盘。
    pub(crate) fn mutate_preferences(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut AppPreferences),
    ) {
        let prev = self.prefs.clone();
        f(&mut self.prefs);
        self.apply_preferences_snapshot(&prev, cx);
    }

    /// 应用偏好变更并经序列化通道原子落盘；落盘失败时回滚内存变更、弹错误提示并返回 `Err`，
    /// 供需要基于落盘结果做内联提示或阻止后续动作的设置页调用。
    pub(crate) fn try_mutate_preferences(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut AppPreferences),
    ) -> Result<(), String> {
        let prev = self.prefs.clone();
        f(&mut self.prefs);
        self.normalize_preferences_bounds();
        self.prefs_save_generation = self.prefs_save_generation.wrapping_add(1);
        if let Err(e) = self
            .prefs_saver
            .save_sync(config::data_dir(), self.prefs.clone())
        {
            self.prefs = prev;
            self.push_settings_or_main_toast(
                "prefs-save-fail",
                ToastKind::Error,
                e.clone(),
                None,
                cx,
            );
            cx.notify();
            return Err(e);
        }
        self.apply_preferences_side_effects(&prev, cx);
        Ok(())
    }

    fn normalize_preferences_bounds(&mut self) {
        self.prefs.ui_text_scale_percent =
            config::clamp_ui_text_scale(self.prefs.ui_text_scale_percent);
        self.prefs.reader_zoom_percent = config::clamp_reader_zoom(self.prefs.reader_zoom_percent);
        self.prefs.app_lock_idle_minutes =
            config::normalize_app_lock_idle_minutes(self.prefs.app_lock_idle_minutes);
        self.prefs.app_lock_background_timeout =
            config::normalize_app_lock_background_timeout(&self.prefs.app_lock_background_timeout)
                .to_string();
    }

    fn apply_preferences_snapshot(&mut self, prev: &AppPreferences, cx: &mut Context<Self>) {
        self.normalize_preferences_bounds();
        self.enqueue_preferences_save();
        self.apply_preferences_side_effects(prev, cx);
    }

    fn apply_preferences_side_effects(&mut self, prev: &AppPreferences, cx: &mut Context<Self>) {
        let page_size_changed = self.prefs.page_size != prev.page_size;
        let sync_changed = self.prefs.auto_sync_minutes != prev.auto_sync_minutes;
        let theme_changed =
            self.prefs.theme_id != prev.theme_id || self.prefs.dark_mode != prev.dark_mode;
        let thread_order_changed = self.prefs.thread_newest_first != prev.thread_newest_first;
        let fold_changed =
            self.prefs.effective_fold_messages_mode() != prev.effective_fold_messages_mode();
        let reader_pos_changed = self.prefs.reader_position != prev.reader_position;
        let show_accounts_changed = self.prefs.show_accounts != prev.show_accounts;
        let default_reader_mode_changed =
            self.prefs.reader_default_mode != prev.reader_default_mode;
        let focus_reader_view_changed = self.prefs.focus_reader_view != prev.focus_reader_view;
        let keep_downloads_changed = self.prefs.keep_downloads_days != prev.keep_downloads_days;

        if reader_pos_changed {
            self.reader_position = ReaderPosition::from_key(&self.prefs.reader_position)
                .unwrap_or(ReaderPosition::Right);
        }
        if show_accounts_changed {
            self.show_accounts = self.prefs.show_accounts;
        }
        if theme_changed {
            self.theme_id = theme::static_theme_id(&self.prefs.theme_id);
            self.dark_mode = self.prefs.dark_mode.unwrap_or(self.system_dark_mode);
            theme::apply(self.theme_id, self.dark_mode, cx);
        }
        if sync_changed {
            // 全局轮询间隔改了：各账号的到期时间按新间隔重算（保留已有同步时刻）。
            let now = Instant::now();
            for last in self.poll_last_sync.values_mut() {
                *last = now;
            }
        }
        if page_size_changed {
            self.reset_list_pagination();
            self.reload_current_page(cx);
        }
        if thread_order_changed {
            let mut rev_dirty = false;
            if let Some(ref mut detail) = self.selected_message {
                if detail.thread_messages.len() > 1 {
                    Arc::make_mut(detail).thread_messages.reverse();
                    rev_dirty = true;
                }
            }
            if rev_dirty {
                self.bump_selected_detail_rev();
            }
        }
        if fold_changed || thread_order_changed {
            let fold_mode = self.prefs.effective_fold_messages_mode().to_string();
            if let Some(ref detail) = self.selected_message {
                self.collapsed_thread_cards = compute_default_collapsed_cards(
                    detail,
                    self.prefs.thread_newest_first,
                    &fold_mode,
                );
            }
        }
        // 审计第 9 项：在专注模式内改「简化阅读视图」仍走进入 / 退出专注的
        // 保存与恢复逻辑，退出后回到用户原来的阅读视图。
        if focus_reader_view_changed && self.focus_mode {
            self.sync_focus_reader_view();
        }
        if default_reader_mode_changed && !(self.focus_mode && self.prefs.focus_reader_view) {
            match self.prefs.reader_default_mode.as_str() {
                "on" => self.reader_prefer_plain = true,
                "off" => self.reader_prefer_plain = false,
                _ => {}
            }
        }
        if keep_downloads_changed && self.prefs.keep_downloads_days > 0 {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::PruneExpiredDownloads {
                    keep_days: self.prefs.keep_downloads_days,
                });
            }
        }
        if self.prefs.use_gravatar != prev.use_gravatar
            || self.prefs.sender_logos != prev.sender_logos
        {
            // 头像来源按新开关重新分层：丢弃旧结论与队列去重，阅读器 / 列表 / HTML 卡片
            // 下一帧统一按新的层级解析。
            crate::ui::avatar::set_source_prefs(self.prefs.use_gravatar, self.prefs.sender_logos);
            self.bump_selected_detail_rev();
        }
        // 审计第 8 项：省流总开关变更时同步 worker 内存标志；恢复可后台执行
        // （开关关闭或当前网络非计费）时复用现有调度唤醒续排历史索引。
        if self.prefs.metered_save_data != prev.metered_save_data {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetMeteredNetwork {
                    pref_enabled: self.prefs.metered_save_data,
                    metered: self.network_metered(),
                });
            }
            self.maybe_drive_backfill(cx);
        }
        // 审计第 21 项：MCP 偏好变更即时生效 —— 能力开关仅更新共享状态，
        // 启用 / 路径变更重启本地命名管道监听。
        if self.prefs.mcp_enabled != prev.mcp_enabled
            || self.prefs.mcp_socket_path != prev.mcp_socket_path
            || self.prefs.mcp_allow_read != prev.mcp_allow_read
            || self.prefs.mcp_allow_search != prev.mcp_allow_search
            || self.prefs.mcp_allow_draft != prev.mcp_allow_draft
            || self.prefs.mcp_allow_modify_flags != prev.mcp_allow_modify_flags
        {
            self.sync_mcp_server(cx);
        }
        cx.notify();
    }

    /// 审计第 21 项：按当前 MCP 偏好同步本地命名管道服务生命周期。
    fn sync_mcp_server(&mut self, cx: &mut Context<Self>) {
        let caps = kitemail_mail_core::mcp::McpCaps::from_prefs(&self.prefs);
        let path = kitemail_mail_core::mcp::normalize_pipe_path(&self.prefs.mcp_socket_path);
        let enabled = self.prefs.mcp_enabled && !self.demo_mode;
        if let Some(srv) = self.mcp.as_ref() {
            srv.set_caps(caps);
            if !enabled || srv.status().path != path {
                if let Some(old_srv) = self.mcp.take() {
                    cx.background_executor()
                        .spawn(async move {
                            old_srv.shutdown();
                        })
                        .detach();
                }
            }
        }
        if !enabled {
            self.mcp_last_error = None;
            return;
        }
        if self.mcp.is_none() {
            match kitemail_mail_core::mcp::McpServerHandle::start(
                config::data_dir(),
                path,
                caps,
                self.app_locked,
            ) {
                Ok(srv) => {
                    self.mcp = Some(srv);
                    self.mcp_last_error = None;
                }
                Err(message) => {
                    self.mcp_last_error = Some(SharedString::from(message.clone()));
                    self.push_settings_or_main_toast(
                        "mcp-start-failed",
                        ToastKind::Error,
                        message,
                        None,
                        cx,
                    );
                }
            }
        }
    }

    /// 审计第 21 项：把当前锁屏状态同步给 MCP 服务（下一次请求即时生效）。
    pub(crate) fn sync_mcp_lock(&self) {
        if let Some(ref srv) = self.mcp {
            srv.set_locked(self.app_locked);
        }
    }

    pub(crate) fn set_push_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.mutate_preferences(cx, |p| p.push_enabled = enabled);
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SetPushEnabled { enabled });
        }
        cx.notify();
    }

    pub(crate) fn set_show_accounts(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.show_accounts = visible;
        self.mutate_preferences(cx, |p| p.show_accounts = visible);
        cx.notify();
    }

    pub(crate) fn clear_body_caches(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        if self.worker.is_some() {
            self.push_settings_or_main_toast(
                "clear-body-cache",
                ToastKind::Info,
                "正在清理正文缓存...",
                None,
                cx,
            );
            if let Some(ref w) = self.worker {
                w.send(MailRequest::ClearBodyCaches);
            }
        }
        cx.notify();
    }

    pub(crate) fn change_mail_data_dir(
        &mut self,
        target_dir: Option<std::path::PathBuf>,
        mode: MailDirSwitchMode,
        import_accounts: Vec<AccountConfig>,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        let Some(ref w) = self.worker else {
            let current_dir = config::resolve_mail_data_dir_in(&config::data_dir());
            self.with_settings_window(cx, move |win, _, cx| {
                win.on_mail_data_dir_changed(
                    false,
                    &current_dir,
                    "邮件后台服务未就绪，无法切换目录",
                    cx,
                );
            });
            return;
        };
        let label = match mode {
            MailDirSwitchMode::MigrateCurrent => "正在迁移邮件数据并重新加载...",
            MailDirSwitchMode::ReuseExisting => "正在切换邮件存储目录并重新加载...",
        };
        self.mail_dir_switching = true;
        self.mail_dir_switching_label = SharedString::from(label);
        self.status_line = self.mail_dir_switching_label.clone();
        w.reset_read_cache();
        w.send(MailRequest::ChangeMailDataDir {
            target_dir,
            mode,
            import_accounts,
        });
        cx.notify();
    }

    pub(crate) fn import_discovered_accounts(
        &mut self,
        import_accounts: Vec<AccountConfig>,
        cx: &mut Context<Self>,
    ) -> Result<usize, String> {
        if self.demo_mode {
            return Ok(0);
        }
        let data_dir = config::data_dir();
        let existing = config::load_accounts_in(&data_dir)?;
        let (merged, added) =
            kitemail_mail_core::cache::merge_imported_accounts(&existing, &import_accounts);
        if added == 0 {
            return Ok(0);
        }
        let _verified = config::validate_discovered_account_import(
            &data_dir,
            &existing,
            &import_accounts,
            &merged,
        )?;
        config::save_accounts_in(&data_dir, &merged)?;
        config::register_known_data_dir(&data_dir);
        self.accounts = merged;
        if !self
            .accounts
            .iter()
            .any(|a| a.id == self.compose_account_id && a.enabled)
        {
            if let Some(first) = self
                .accounts
                .iter()
                .find(|a| a.enabled)
                .or_else(|| self.accounts.first())
            {
                self.compose_account_id = first.id;
            }
        }
        if !self.accounts.is_empty() && self.right_mode == RightPaneMode::Welcome {
            self.right_mode = RightPaneMode::Reader;
        }
        self.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
        self.current_view = CurrentView::UnifiedInbox;
        self.reset_list_pagination();
        self.backfill.on_scope_refresh();
        if let Some(ref w) = self.worker {
            w.reset_read_cache();
            w.send(MailRequest::SetPushEnabled {
                enabled: self.prefs.push_enabled,
            });
            w.send(MailRequest::LoadAllCached);
        }
        self.push_settings_or_main_toast(
            "import-discovered-accounts",
            ToastKind::Success,
            format!("已导入 {added} 个关联账号配置，正在加载本地邮件..."),
            None,
            cx,
        );
        cx.notify();
        Ok(added)
    }

    pub(crate) fn apply_imported_backup(
        &mut self,
        bundle: SettingsBackupBundle,
        cx: &mut Context<Self>,
    ) -> Result<usize, String> {
        let count = config::import_settings_bundle_in(&config::data_dir(), &bundle)?;
        let prev = self.prefs.clone();
        self.prefs = bundle.preferences;
        if !self.demo_mode {
            self.accounts = bundle.accounts;
            if !self
                .accounts
                .iter()
                .any(|a| a.id == self.compose_account_id && a.enabled)
            {
                if let Some(first) = self
                    .accounts
                    .iter()
                    .find(|a| a.enabled)
                    .or_else(|| self.accounts.first())
                {
                    self.compose_account_id = first.id;
                }
            }
            if self.accounts.is_empty() {
                self.right_mode = RightPaneMode::Welcome;
            } else if self.right_mode == RightPaneMode::Welcome {
                self.right_mode = RightPaneMode::Reader;
            }
            if let Some(ref w) = self.worker {
                w.reset_read_cache();
                w.send(MailRequest::SetPushEnabled {
                    enabled: self.prefs.push_enabled,
                });
                w.send(MailRequest::LoadAllCached);
            }
        }
        self.apply_preferences_snapshot(&prev, cx);
        self.push_settings_or_main_toast(
            "import-backup",
            ToastKind::Success,
            format!("已导入配置备份（{count} 个账号配置）"),
            None,
            cx,
        );
        Ok(count)
    }

    /// 关闭当前浮层并卸载对应实体（命令面板 / 快捷键 / 关于）。
    pub(crate) fn close_modal(&mut self, cx: &mut Context<Self>) {
        self.active_modal = ActiveModal::None;
        self.palette = None;
        self.palette_sub = None;
        cx.notify();
    }

    /// 打开命令面板浮层（侧栏菜单 / Ctrl+K）；`actions_only` 为 true 时
    /// 预填 `>` 仅筛选操作命令（Ctrl+Shift+K，对齐原版「actions only」）。
    pub(crate) fn open_command_palette(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        actions_only: bool,
    ) {
        self.active_modal = ActiveModal::CommandPalette;
        if self.palette.is_none() {
            let commands = self.palette_commands();
            let entity = cx.new(|cx| CommandPaletteState::new(window, cx, commands, actions_only));
            let sub = cx.subscribe_in(
                &entity,
                window,
                |this, _palette, event: &CommandPaletteEvent, window, cx| match event {
                    CommandPaletteEvent::CommandExecuted(command) => {
                        this.execute_palette_command(*command, window, cx);
                    }
                    CommandPaletteEvent::Closed => this.close_modal(cx),
                },
            );
            self.palette = Some(entity);
            self.palette_sub = Some(sub);
        }
        let names = self.palette_folder_names();
        if let Some(ref p) = self.palette {
            p.update(cx, |state, _cx| state.set_folder_names(names));
        }
        cx.notify();
    }

    /// 固定命令 + 选中邮件操作 + 统一视图 / 联系人 / 附件入口 +
    /// 遍历 folders_by_account 生成的文件夹跳转命令。
    fn palette_commands(&self) -> Vec<PaletteCommand> {
        let mut commands = vec![
            PaletteCommand::NewCompose,
            PaletteCommand::RefreshAll,
            PaletteCommand::ToggleUnifiedInbox,
            PaletteCommand::OpenAccountSettings,
            PaletteCommand::OpenPreferences,
            PaletteCommand::ToggleTheme,
        ];
        // 对当前选中邮件的操作：无选中时不显示（对齐原版 acts_on_selection）；
        // 归档 / 删除仅真实账号可用（demo 模式下右键菜单同样隐藏）。
        if self.selected_message.is_some() {
            commands.push(PaletteCommand::ReplySelected);
            commands.push(PaletteCommand::MarkUnreadSelected);
            commands.push(PaletteCommand::ToggleStarSelected);
            if !self.demo_mode {
                commands.push(PaletteCommand::ArchiveSelected);
                commands.push(PaletteCommand::DeleteSelected);
            }
        }
        // 统一视图与联系人 / 附件入口（原版命令面板的 go-to 分组）。
        commands.push(PaletteCommand::GoStarred);
        commands.push(PaletteCommand::GoSent);
        commands.push(PaletteCommand::GoDrafts);
        commands.push(PaletteCommand::GoArchive);
        commands.push(PaletteCommand::OpenContacts);
        commands.push(PaletteCommand::OpenGallery);
        for (&account_id, folders) in &self.folders_by_account {
            for folder in folders {
                commands.push(PaletteCommand::GoFolder {
                    account_id,
                    folder_id: folder.id,
                });
            }
        }
        commands
    }

    /// GoFolder 命令的显示名（多账号时带账号前缀）。
    fn palette_folder_names(&self) -> Vec<(u32, u32, String)> {
        let multi_account = self.accounts.iter().filter(|a| a.enabled).count() > 1;
        self.folders_by_account
            .iter()
            .filter(|(&account_id, _)| {
                self.accounts
                    .iter()
                    .find(|a| a.id == account_id)
                    .map(|a| a.enabled)
                    .unwrap_or(true)
            })
            .flat_map(|(&account_id, folders)| {
                let account_label = self.account_label_for(account_id);
                folders.iter().map(move |folder| {
                    let name = if multi_account {
                        format!("{account_label} / {}", folder.name)
                    } else {
                        folder.name.clone()
                    };
                    (account_id, folder.id, name)
                })
            })
            .collect()
    }

    /// 分发命令面板选中的命令到现有动作。
    fn execute_palette_command(
        &mut self,
        command: PaletteCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            PaletteCommand::NewCompose => {
                self.main_view = MainContentView::Mail;
                self.start_new_compose(window, cx);
            }
            PaletteCommand::RefreshAll => {
                self.main_view = MainContentView::Mail;
                self.refresh_all(cx);
            }
            PaletteCommand::ToggleUnifiedInbox => {
                self.main_view = MainContentView::Mail;
                self.select_unified_view(CurrentView::UnifiedInbox, cx);
            }
            PaletteCommand::OpenAccountSettings => {
                self.close_modal(cx);
                self.open_account_manager(cx);
                return;
            }
            PaletteCommand::OpenPreferences => {
                // 先关闭命令面板再打开偏好设置，避免下方 close_modal 误关刚打开的偏好设置。
                self.close_modal(cx);
                self.main_view = MainContentView::Mail;
                self.open_preferences(window, cx);
                return;
            }
            PaletteCommand::ToggleTheme => {
                self.toggle_theme(cx);
            }
            PaletteCommand::GoStarred => {
                self.main_view = MainContentView::Mail;
                self.select_unified_view(CurrentView::Starred, cx);
            }
            PaletteCommand::GoSent => {
                self.main_view = MainContentView::Mail;
                self.select_unified_view(CurrentView::Sent, cx);
            }
            PaletteCommand::GoDrafts => {
                self.main_view = MainContentView::Mail;
                self.select_unified_view(CurrentView::Drafts, cx);
            }
            PaletteCommand::GoArchive => {
                self.main_view = MainContentView::Mail;
                self.select_unified_view(CurrentView::Archive, cx);
            }
            PaletteCommand::OpenContacts => {
                self.close_modal(cx);
                self.open_contacts(window, cx);
                return;
            }
            PaletteCommand::OpenGallery => {
                self.close_modal(cx);
                self.open_gallery(window, cx);
                return;
            }
            PaletteCommand::ReplySelected => {
                let Some(detail) = self.selected_message.clone() else {
                    return;
                };
                self.close_modal(cx);
                self.main_view = MainContentView::Mail;
                self.start_reply(&detail, window, cx);
                return;
            }
            PaletteCommand::ArchiveSelected => {
                self.archive_selected(cx);
            }
            PaletteCommand::DeleteSelected => {
                self.delete_selected(cx);
            }
            PaletteCommand::MarkUnreadSelected => {
                let Some(detail) = self.selected_message.clone() else {
                    return;
                };
                self.set_row_seen(
                    detail.account_id,
                    detail.id,
                    detail.uid,
                    detail.folder_path.clone(),
                    false,
                    cx,
                );
            }
            PaletteCommand::ToggleStarSelected => {
                let Some(detail) = self.selected_message.clone() else {
                    return;
                };
                self.toggle_flagged(&detail, cx);
            }
            PaletteCommand::GoFolder {
                account_id,
                folder_id,
            } => {
                self.main_view = MainContentView::Mail;
                let folder_path = self
                    .folders_by_account
                    .get(&account_id)
                    .and_then(|folders| folders.iter().find(|f| f.id == folder_id))
                    .map(|folder| folder.path.clone())
                    .unwrap_or_default();
                self.select_folder(account_id, folder_id, folder_path, cx);
            }
        }
        self.close_modal(cx);
    }

    /// 刷新全部（侧栏刷新按钮 / 命令面板 / F5 共用；阶段三起 Ctrl+R 改为回复）。
    pub(crate) fn refresh_all(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.reload_current_page(cx);
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            for acc in self.accounts.iter().filter(|a| a.enabled) {
                self.syncing_accounts.insert(acc.id);
                self.account_sync_errors.remove(&acc.id);
            }
            self.status_line = SharedString::from("正在独立刷新所有账号...");
            w.send(MailRequest::SyncAllAccounts {
                user_initiated: true,
            });
        }
        cx.notify();
    }
}

/// 单个账号的定时轮询参数：已把账号覆盖与全局间隔折算成「有效间隔分钟」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PollAccount {
    pub(crate) id: u32,
    /// 有效间隔分钟；`None` = 该账号不做定时轮询（`Some(0)` 覆盖或全局手动）。
    pub(crate) interval_minutes: Option<u32>,
}

/// 账号的有效轮询间隔（审计第 6 项）。
///
/// `Some(正数)` 覆盖全局，`None` 继承全局，`Some(0)` 停止该账号的定时轮询
/// （实时推送仍按推送开关独立生效）。全局为 0（仅手动）时继承者也不轮询。
pub(crate) fn effective_poll_minutes(account: &AccountConfig, global_minutes: u32) -> Option<u32> {
    match account.sync_interval_minutes {
        Some(0) => None,
        Some(minutes) => Some(minutes),
        None if global_minutes == 0 => None,
        None => Some(global_minutes),
    }
}

/// 本轮到期、需要发单账号同步的账号 ID（审计第 6 项）。
///
/// 纯函数：给定账号列表、全局间隔（含各账号的 `sync_interval_minutes` 覆盖）、
/// 上一轮同步时刻与当前时间，返回本轮要同步的账号 ID。停用账号永不入列；
/// 没有同步记录（新账号 / 刚清理过）视为到期。
pub(crate) fn poll_due_accounts(
    accounts: &[AccountConfig],
    global_minutes: u32,
    last_sync: &HashMap<u32, Instant>,
    now: Instant,
) -> Vec<u32> {
    let polls: Vec<PollAccount> = accounts
        .iter()
        .filter(|acc| acc.enabled)
        .map(|acc| PollAccount {
            id: acc.id,
            interval_minutes: effective_poll_minutes(acc, global_minutes),
        })
        .collect();
    due_poll_accounts(&polls, last_sync, now)
}

/// 本轮到期、需要发单账号同步的账号 ID（审计第 6 项）。
///
/// 纯函数：给定各账号的有效间隔、上一轮同步时刻与当前时间，返回到期账号。
/// 没有同步记录（新账号 / 刚清理过）视为到期；`interval_minutes` 为 `None`
/// 的账号永不入列。
pub(crate) fn due_poll_accounts(
    accounts: &[PollAccount],
    last_sync: &HashMap<u32, Instant>,
    now: Instant,
) -> Vec<u32> {
    accounts
        .iter()
        .filter_map(|acc| {
            let interval = Duration::from_secs(u64::from(acc.interval_minutes?) * 60);
            match last_sync.get(&acc.id) {
                Some(last) => (now >= *last + interval).then_some(acc.id),
                None => Some(acc.id),
            }
        })
        .collect()
}

/// 账号列表变化后维护轮询时刻表（审计第 6 项）：停用或删除的账号清理记录；
/// 新账号、以及轮询周期改过的账号从 `now` 重新起算一个周期。
pub(crate) fn refresh_poll_schedule(
    accounts: &[AccountConfig],
    prev_accounts: &[AccountConfig],
    prev_last_sync: &HashMap<u32, Instant>,
    now: Instant,
) -> HashMap<u32, Instant> {
    let mut next = HashMap::new();
    for acc in accounts.iter().filter(|a| a.enabled) {
        let unchanged = prev_accounts
            .iter()
            .find(|old| old.id == acc.id)
            .is_some_and(|old| old.sync_interval_minutes == acc.sync_interval_minutes);
        match prev_last_sync.get(&acc.id) {
            Some(last) if unchanged => {
                next.insert(acc.id, *last);
            }
            // 新账号 / 周期改过 / 刚重新启用：从现在重新起算。
            _ => {
                next.insert(acc.id, now);
            }
        }
    }
    next
}

impl HylkiApp {
    /// 后台定时刷新 tick（每 30 秒醒来，按账号轮询周期发**单账号**同步）。
    ///
    /// 轮询基线是全局 `auto_sync_minutes`：账号的 `sync_interval_minutes` 为
    /// `Some(正数)` 时覆盖它，`None` 继承全局，`Some(0)` 表示该账号只手动同步。
    /// 实时推送不受这里影响，仍由账号 / 全局推送开关独立决定。到期后只发
    /// `SyncAccount`，与手动同步、推送同时到达时由 worker 的防重入合并。
    fn auto_sync_tick(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        // 审计第 8 项：借用现成定时器周期探测网络计费状态（状态变化时同步
        // worker 并在恢复非计费时唤醒后台索引调度）。
        self.refresh_metered_state(cx);
        let now = Instant::now();
        // 停用 / 删除的账号不再保留同步时刻（避免重新启用时沿用旧的到期判断）。
        let live: HashSet<u32> = self
            .accounts
            .iter()
            .filter(|acc| acc.enabled)
            .map(|acc| acc.id)
            .collect();
        self.poll_last_sync.retain(|id, _| live.contains(id));
        let due = poll_due_accounts(
            &self.accounts,
            self.prefs.auto_sync_minutes,
            &self.poll_last_sync,
            now,
        );
        if due.is_empty() {
            return;
        }
        let Some(ref w) = self.worker else {
            return;
        };
        for account_id in due {
            // 先记时刻再发请求：即使同步失败或排队中被合并，也要等满一个周期再试。
            self.poll_last_sync.insert(account_id, now);
            self.syncing_accounts.insert(account_id);
            self.account_sync_errors.remove(&account_id);
            w.send(MailRequest::SyncAccount {
                account_id,
                user_initiated: false,
            });
        }
    }

    /// 切换视图 / 文件夹时把「上次位置」写入偏好并落盘（切换频率低，同步写可接受）。
    fn remember_last_location(&mut self, folder_account_id: Option<u32>) {
        if self.demo_mode {
            return;
        }
        match self.current_view {
            CurrentView::UnifiedInbox => {
                self.prefs.last_view = Some("unified".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Unread => {
                self.prefs.last_view = Some("unread".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Starred => {
                self.prefs.last_view = Some("starred".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Sent => {
                self.prefs.last_view = Some("sent".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Drafts => {
                self.prefs.last_view = Some("drafts".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Archive => {
                self.prefs.last_view = Some("archive".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Junk => {
                self.prefs.last_view = Some("junk".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Trash => {
                self.prefs.last_view = Some("trash".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Snoozed => {
                self.prefs.last_view = Some("snoozed".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::AccountFolder => {
                if let Some(account_id) = folder_account_id {
                    self.prefs.last_view = None;
                    self.prefs.last_folder = Some((account_id, self.selected_folder_id));
                }
            }
        }
        self.enqueue_preferences_save();
    }

    /// 检查当前窗口焦点是否位于任意文本输入框（防止 Delete / 方向键与打字冲突；
    /// P3 起也供邮件行渲染判定「列表焦点近似态」使用）。
    pub(crate) fn is_text_input_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.search_input.focus_handle(cx).is_focused(window)
            || self.compose_to.focus_handle(cx).is_focused(window)
            || self.compose_cc.focus_handle(cx).is_focused(window)
            || self.compose_bcc.focus_handle(cx).is_focused(window)
            || self.compose_from.focus_handle(cx).is_focused(window)
            || self.compose_reply_to.focus_handle(cx).is_focused(window)
            || self.compose_subject.focus_handle(cx).is_focused(window)
            || self.compose_body.focus_handle(cx).is_focused(window)
            || self.reader_find_input.focus_handle(cx).is_focused(window)
            || self.folder_action_input.focus_handle(cx).is_focused(window)
            || self.lock_passcode_input.focus_handle(cx).is_focused(window)
    }

    /// 键盘方向键切换中栏下一封 (`delta = 1`) / 上一封 (`delta = -1`) 邮件。
    fn select_adjacent_message(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.current_view == CurrentView::Drafts && !self.demo_mode {
            return;
        }
        let items = &self.current_page.items;
        let current_idx = self.selected_message.as_ref().and_then(|sel| {
            resolve_selected_list_index(items, sel, |id| self.is_collapsed_thread_head(id))
        });
        let Some(next_idx) = next_adjacent_index(current_idx, items.len(), delta) else {
            return;
        };
        let msg = items[next_idx].clone();
        // P3：键盘导航视为列表持焦点，并把键盘游标移到该行（对齐 Linux j/k 的
        // .kbd-cursor：点击行后由行点击处理器清除）。
        self.list_focused = true;
        self.kbd_cursor_message_id = Some(msg.id);
        self.selected_message_ids.clear();
        self.select_message(
            msg.account_id,
            msg.id,
            msg.uid,
            msg.unread,
            &msg.folder_path,
            cx,
        );
    }

    /// F-1：会话内步进下一张 (`delta = 1`) / 上一张 (`delta = -1`) 卡片（单键 w / b）。
    ///
    /// 复用现有选择路径：把选中锚点切到目标卡片并加载其正文——`set_selected_message`
    /// 的同会话分支会自动展开目标折叠卡片，阅读器的 is_current 高亮随锚点移动。
    /// 不做程序化滚动：阅读器滚动容器没有逐卡片锚点（如需可后续加 ScrollHandle）。
    /// 单卡 / 空会话时无邻卡，no-op。
    fn step_thread_card(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        let cards = &detail.thread_messages;
        let current_idx = cards.iter().position(|tm| tm.id == detail.id);
        let Some(next_idx) = next_adjacent_index(current_idx, cards.len(), delta) else {
            return;
        };
        let card = &cards[next_idx];
        // 卡片未读态优先取当前列表行；不在列表中则不触发已读标记（传 false）。
        let unread = self
            .current_page
            .items
            .iter()
            .find(|m| m.id == card.id)
            .map(|m| m.unread)
            .unwrap_or(false);
        let uid = if card.uid > 0 { card.uid } else { detail.uid };
        let folder_path = if card.folder_path.is_empty() {
            detail.folder_path.clone()
        } else {
            card.folder_path.clone()
        };
        self.select_message(detail.account_id, card.id, uid, unread, &folder_path, cx);
    }

    // ---- 右栏渲染（阅读态 / 写信 / 账号管理 / 欢迎页由 ui:: 渲染）----

    /// L-2/L-6：Mail 内容区组装——专注模式与阅读器位置（Right / Below / Hidden）路由。
    ///
    /// - 专注模式：左栏与列表整体隐藏，右栏（阅读器 / 写信 / 欢迎页）占满。
    /// - Right：侧栏 | 列表（持久化宽度）| 右栏（左缘拖拽把手）。
    /// - Below：侧栏 | 垂直分割列（列表上，持久化高度；阅读器下占满，上缘把手）。
    /// - Hidden：侧栏 | 列表占满（无右栏、无右栏把手）。
    /// - 欢迎页（无账号）：侧栏 | 列表 | 欢迎页（只有侧栏把手）。
    pub(crate) fn reader_webview_bottom_clearance_px(&self) -> f32 {
        if self.uses_reserved_feedback_strip() {
            return toast::feedback_strip_height(self.prefs.ui_text_scale_percent);
        }
        let has_send = self.active_send_toast_model().is_some();
        let visible = self.toasts.visible();
        let details: Vec<bool> = visible.iter().map(|t| t.detail.is_some()).collect();
        compute_overlay_webview_clearance(
            self.prefs.ui_text_scale_percent,
            !self.prefs.status_bar_top && !self.status_line.is_empty(),
            has_send,
            &details,
        )
    }

    fn build_send_toast_element(
        &self,
        compact_width: bool,
        p: &theme::HylkiPalette,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let model = self.active_send_toast_model()?;
        let token = model.token;
        let extra_target = model.first_extra_target;
        let ent_undo = cx.entity();
        let ent_now = cx.entity();
        let ent_recover = cx.entity();
        let ent_outbox = cx.entity();
        Some(toast::render_send_toast(
            &model,
            compact_width,
            p,
            move |window, cx| {
                ent_undo.update(cx, |this, cx| {
                    this.undo_pending_send_token(token, window, cx);
                });
            },
            move |_, cx| {
                ent_now.update(cx, |this, cx| {
                    this.commit_pending_send(token, cx);
                });
            },
            move |window, cx| {
                ent_recover.update(cx, |this, cx| {
                    this.recover_failed_pending_send(token, window, cx);
                });
            },
            move |_, cx| {
                ent_outbox.update(cx, |this, cx| {
                    this.outbox_expanded = true;
                    if let Some((aid, oid)) = extra_target {
                        this.focused_outbox_item = Some((aid, oid));
                    }
                    cx.notify();
                });
            },
        ))
    }

    fn build_main_toast_elements(
        &self,
        compact_width: bool,
        p: &theme::HylkiPalette,
        cx: &mut Context<Self>,
    ) -> Vec<gpui_kit::AnyElement> {
        let visible = self.toasts.visible();
        if visible.is_empty() {
            return Vec::new();
        }
        let ent_act = cx.entity();
        let ent_dismiss = cx.entity();
        toast::render_toast_stack(
            &visible,
            compact_width,
            p,
            move |kind, key, window, cx| {
                ent_act.update(cx, |this, cx| {
                    this.handle_toast_action(kind, key, window, cx);
                });
            },
            move |key, _, cx| {
                ent_dismiss.update(cx, |this, cx| {
                    this.dismiss_toast(&key, cx);
                });
            },
        )
    }

    fn render_feedback_block(
        &self,
        compact_width: bool,
        p: &theme::HylkiPalette,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let send_el = self.build_send_toast_element(compact_width, p, cx);
        let toast_els = self.build_main_toast_elements(compact_width, p, cx);
        if send_el.is_none() && toast_els.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .w_full()
                .gap_1p5()
                .children(toast_els)
                .children(send_el)
                .into_any_element(),
        )
    }

    pub(crate) fn render_compose_window_toasts(
        &self,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let visible = self.compose_toasts.visible();
        if visible.is_empty() {
            return None;
        }
        let p = theme::current(cx);
        let ent_act = cx.entity();
        let ent_dismiss = cx.entity();
        let els = toast::render_toast_stack(
            &visible,
            false,
            &p,
            move |kind, key, window, cx| {
                ent_act.update(cx, |this, cx| {
                    this.handle_toast_action(kind, key, window, cx);
                });
            },
            move |key, _, cx| {
                ent_dismiss.update(cx, |this, cx| {
                    this.dismiss_compose_toast(&key, cx);
                });
            },
        );
        Some(
            div()
                .absolute()
                .bottom(px(14.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .px_4()
                .child(
                    v_flex()
                        .w_full()
                        .max_w(px(480.0))
                        .gap_1p5()
                        .occlude()
                        .children(els),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn render_settings_window_toasts(
        &self,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let visible = self.settings_toasts.visible();
        if visible.is_empty() {
            return None;
        }
        let p = theme::current(cx);
        let ent_act = cx.entity();
        let ent_dismiss = cx.entity();
        let els = toast::render_toast_stack(
            &visible,
            false,
            &p,
            move |kind, key, window, cx| {
                ent_act.update(cx, |this, cx| {
                    this.handle_toast_action(kind, key, window, cx);
                });
            },
            move |key, _, cx| {
                ent_dismiss.update(cx, |this, cx| {
                    this.dismiss_settings_toast(&key, cx);
                });
            },
        );
        Some(
            div()
                .absolute()
                .bottom(px(16.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .px_4()
                .child(
                    v_flex()
                        .w_full()
                        .max_w(px(480.0))
                        .gap_1p5()
                        .occlude()
                        .children(els),
                )
                .into_any_element(),
        )
    }

    fn render_mail_body(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        sidebar_el: Option<gpui_kit::AnyElement>,
    ) -> gpui_kit::AnyElement {
        // 审计第 9 项：专注模式的两处整栏隐藏与其余细项都读同一份有效状态。
        let eff = self.effective_state();
        if eff.sidebar.focused {
            let show_list = eff.list.visible;
            let list_el = show_list.then(|| message_list::render(self, window, cx));
            // 整栏与整个列表都隐藏时，侧栏主菜单一并消失：在非正文顶栏提供
            // 「退出专注」入口，避免放在正文区被 WebView2 子窗口遮挡。
            let both_hidden = !eff.sidebar.visible && !show_list;
            if both_hidden {
                let p = theme::current(cx);
                return h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(
                                h_flex()
                                    .h(px(32.0))
                                    .flex_shrink_0()
                                    .px_3()
                                    .gap_2()
                                    .items_center()
                                    .bg(p.sidebar)
                                    .border_b_1()
                                    .border_color(p.border)
                                    .child(
                                        div().text_xs().text_color(p.text_muted).child("专注模式"),
                                    )
                                    .child(window_controls::drag_spacer())
                                    .child(
                                        Button::new("focus-exit-floating")
                                            .outline()
                                            .compact()
                                            .icon(IconName::X)
                                            .label("退出专注")
                                            .tooltip("退出专注模式（Ctrl+Shift+F）")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_focus_mode(cx);
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .child(self.render_right_pane(window, cx)),
                            ),
                    )
                    .into_any_element();
            }
            return h_flex()
                .flex_1()
                .min_h_0()
                .relative()
                .children(sidebar_el)
                .when_some(list_el, |el, list| {
                    el.child(
                        div()
                            .w(px(self.list_width))
                            .h_full()
                            .flex_shrink_0()
                            .child(list),
                    )
                })
                .child(self.render_right_pane(window, cx))
                .into_any_element();
        }

        let list_el = message_list::render(self, window, cx);

        match self.right_mode {
            RightPaneMode::Welcome => h_flex()
                .flex_1()
                .min_h_0()
                .children(sidebar_el)
                .child(
                    div()
                        .w(px(self.list_width))
                        .h_full()
                        .flex_shrink_0()
                        .child(list_el),
                )
                .child(self.render_right_pane(window, cx))
                .into_any_element(),
            RightPaneMode::Compose | RightPaneMode::Reader => match self.reader_position {
                ReaderPosition::Right => h_flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar_el)
                    .child(
                        div()
                            .w(px(self.list_width))
                            .h_full()
                            .flex_shrink_0()
                            .child(list_el),
                    )
                    .child(self.render_mail_pane(window, cx))
                    .into_any_element(),
                ReaderPosition::Below => h_flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar_el)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(
                                div()
                                    .w_full()
                                    .h(px(self.list_below_height))
                                    .min_h(px(BELOW_LIST_MIN_HEIGHT))
                                    .flex_shrink_0()
                                    .child(list_el),
                            )
                            .child(self.render_mail_pane_below(window, cx)),
                    )
                    .into_any_element(),
                ReaderPosition::Hidden => h_flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar_el)
                    .child(div().flex_1().min_w_0().h_full().child(list_el))
                    .into_any_element(),
            },
        }
    }

    /// 右栏容器（阅读器 / 写信）：内容 + 左缘拖拽把手（列表与右栏之间，L-2）。
    fn render_mail_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let inner = self.render_right_pane(window, cx);
        div()
            .relative()
            .flex_1()
            .min_w(px(READER_MIN_WIDTH))
            .h_full()
            .child(inner)
            .child(
                resize_handle::<ListDrag, ListDrag>("mail-pane-handle", Axis::Horizontal)
                    .inside(HandleEdge::Leading)
                    .on_drag(ListDrag, |_, _, _, cx| cx.new(|_| ListDrag)),
            )
            .into_any_element()
    }

    /// 右栏容器（阅读器在下方）：内容 + 上缘拖拽把手（列表与阅读器之间，L-6）。
    fn render_mail_pane_below(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let inner = self.render_right_pane(window, cx);
        div()
            .relative()
            .flex_1()
            .w_full()
            .min_h(px(BELOW_PANE_MIN_HEIGHT))
            .child(inner)
            .child(
                resize_handle::<BelowDrag, BelowDrag>("mail-below-handle", Axis::Vertical)
                    .inside(HandleEdge::Leading)
                    .on_drag(BelowDrag, |_, _, _, cx| cx.new(|_| BelowDrag)),
            )
            .into_any_element()
    }

    fn render_right_pane(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        match self.right_mode {
            RightPaneMode::Compose => {
                // WP-10-4：写信已弹出为独立窗口时，主窗口回到阅读器。
                if self.compose_detached {
                    return reader::render(self, window, cx);
                }
                // WP-10-4：内联上下分屏——写信面板贴顶（默认落点就在手边），
                // 原邮件留在下半部分可随时对照滚动，中间是 `.split-grab-pill` 拖拽手柄。
                if self.compose_split && self.selected_message.is_some() {
                    let p = theme::current(cx);
                    // 窗口控制按钮画在上半部分写信面板的顶栏里。
                    let compose_el = self.render_compose_pane(window, cx, true, false);
                    let reader_el = reader::render_with_pane_top(self, window, cx, false);
                    return v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .bg(p.canvas)
                        .child(
                            div()
                                .relative()
                                .h(px(self.compose_split_height))
                                .min_h(px(COMPOSE_SPLIT_MIN_HEIGHT))
                                .flex_shrink_0()
                                .child(compose_el)
                                .child(
                                    resize_handle::<ComposeSplitDrag, ComposeSplitDrag>(
                                        "compose-split-handle",
                                        Axis::Vertical,
                                    )
                                    .inside(HandleEdge::Trailing)
                                    .on_drag(ComposeSplitDrag, |_, _, _, cx| {
                                        cx.new(|_| ComposeSplitDrag)
                                    }),
                                ),
                        )
                        .child(div().flex_1().min_h_0().child(reader_el))
                        .on_drag_move(cx.listener(
                            |this, event: &DragMoveEvent<ComposeSplitDrag>, _, cx| {
                                this.on_compose_split_drag_move(event, cx);
                            },
                        ))
                        .into_any_element();
                }
                let pane_top = self.pane_at_window_top();
                self.render_compose_pane(window, cx, pane_top, false)
            }
            RightPaneMode::Welcome => welcome::render(self, window, cx),
            RightPaneMode::Reader => reader::render(self, window, cx),
        }
    }
    /// 写信页（标题栏 + 表单），供主窗口与独立写信窗口共用。
    ///
    /// - `pane_top`：是否在本页顶栏画窗口控制按钮（内联分屏时由上方写信面板承载）；
    /// - `detached`：本页已在独立窗口里，标题栏换成「收回」按钮。
    pub(crate) fn render_compose_pane(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        pane_top: bool,
        detached: bool,
    ) -> gpui_kit::AnyElement {
        #[cfg(windows)]
        self.sync_compose_preview_webview(window, cx);
        let p = theme::current(cx);
        // 写信页唯一标题栏（B-8：合并进 48px 顶栏，compose.rs 不再画第二层标题）：
        // 左侧「取消 / 存草稿」，中间拖拽区，右侧「附件 / 发送」，复用现有动作。
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(p.canvas)
            .child(
                h_flex()
                    .h(px(window_controls::HEADER_HEIGHT))
                    .flex_shrink_0()
                    .px_2()
                    .gap_1()
                    .items_center()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        Button::new("compose-bar-cancel")
                            .ghost()
                            .compact()
                            .label("取消")
                            .tooltip("放弃当前邮件（Esc）")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_close_compose(cx);
                            })),
                    )
                    .child(
                        Button::new("compose-bar-save-draft")
                            .ghost()
                            .compact()
                            .label("存草稿")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_local_draft(cx);
                            })),
                    )
                    .child(window_controls::drag_spacer())
                    // WP-10-4：内联分屏 / 独立窗口互转。
                    .when(detached, |bar| {
                        bar.child(
                            Button::new("compose-bar-attach-back")
                                .ghost()
                                .compact()
                                .icon(IconName::Minimize2)
                                .label("收回")
                                .tooltip("收回主窗口")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.attach_compose_back(cx);
                                    window.remove_window();
                                })),
                        )
                    })
                    .when(!detached, |bar| {
                        bar.child(
                            Button::new("compose-bar-pop-out")
                                .ghost()
                                .compact()
                                .icon(IconName::ExternalLink)
                                .tooltip("在独立窗口中撰写")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pop_out_compose(cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("compose-bar-attach")
                            .ghost()
                            .compact()
                            .icon(IconName::Paperclip)
                            .label("附件")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pick_attachments(cx);
                            })),
                    )
                    .child({
                        // WP-10-5 写信模板：套用 / 存为模板 / 删除。
                        let templates = self.templates.clone();
                        let ent_tpl = cx.entity();
                        let ent_tpl_popup = cx.entity();
                        Button::new("compose-bar-template")
                            .ghost()
                            .compact()
                            .icon(IconName::Bookmark)
                            .tooltip("写信模板")
                            .dropdown_menu(move |mut menu, _, _| {
                                if templates.is_empty() {
                                    menu =
                                        menu.item(PopupMenuItem::label("还没有模板，先写一封再存"));
                                }
                                for tpl in templates.iter() {
                                    let tpl_item = tpl.clone();
                                    let ent_item = ent_tpl.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(tpl.name.clone())
                                            .icon(Icon::new(IconName::Bookmark))
                                            .on_click(move |_, window, cx| {
                                                ent_item.update(cx, |this, cx| {
                                                    this.apply_compose_template(
                                                        &tpl_item, window, cx,
                                                    )
                                                });
                                            }),
                                    );
                                }
                                let ent_save = ent_tpl.clone();
                                menu = menu.item(PopupMenuItem::separator());
                                menu = menu.item(
                                    PopupMenuItem::new("存为模板…")
                                        .icon(Icon::new(IconName::BookmarkPlus))
                                        .on_click(move |_, window, cx| {
                                            ent_save.update(cx, |this, cx| {
                                                this.begin_save_compose_template(window, cx)
                                            });
                                        }),
                                );
                                if templates.is_empty() {
                                    return menu;
                                }
                                menu = menu.item(PopupMenuItem::separator());
                                for tpl in templates.iter() {
                                    let id = tpl.id;
                                    let name = tpl.name.clone();
                                    let ent_item = ent_tpl.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(format!("删除「{name}」"))
                                            .icon(Icon::new(IconName::Trash))
                                            .on_click(move |_, _, cx| {
                                                ent_item.update(cx, |this, cx| {
                                                    this.delete_compose_template(id, cx)
                                                });
                                            }),
                                    );
                                }
                                menu
                            })
                            .on_open_change(move |open, _, cx| {
                                ent_tpl_popup.update(cx, |app, cx| {
                                    app.set_popup_occlusion(
                                        PopupOcclusionSource::ComposeTemplateMenu,
                                        *open,
                                    );
                                    cx.notify();
                                });
                            })
                    })
                    .child({
                        // WP-10-5 定时发送：预设时间与「自定义时间…」。
                        let presets = self.compose_later_presets();
                        let ent_schedule = cx.entity();
                        let ent_schedule_popup = cx.entity();
                        Button::new("compose-bar-schedule")
                            .ghost()
                            .compact()
                            .icon(IconName::AlarmClock)
                            .tooltip("定时发送")
                            .dropdown_menu(move |mut menu, _, _| {
                                for preset in presets.iter() {
                                    let at = preset.at;
                                    let ent_item = ent_schedule.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(preset.label.clone()).on_click(
                                            move |_, _, cx| {
                                                ent_item.update(cx, |this, cx| {
                                                    this.send_compose_scheduled(at, cx)
                                                });
                                            },
                                        ),
                                    );
                                }
                                let ent_custom = ent_schedule.clone();
                                menu.item(
                                    PopupMenuItem::new("自定义时间…")
                                        .icon(Icon::new(IconName::Pencil))
                                        .on_click(move |_, window, cx| {
                                            ent_custom.update(cx, |this, cx| {
                                                this.begin_custom_compose_schedule(window, cx)
                                            });
                                        }),
                                )
                            })
                            .on_open_change(move |open, _, cx| {
                                ent_schedule_popup.update(cx, |app, cx| {
                                    app.set_popup_occlusion(
                                        PopupOcclusionSource::ComposeScheduleMenu,
                                        *open,
                                    );
                                    cx.notify();
                                });
                            })
                    })
                    .child(
                        Button::new("compose-bar-send")
                            .primary()
                            .compact()
                            .label("发送")
                            .tooltip("发送（Ctrl+Enter）")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.send_compose_with_window(window, cx);
                            })),
                    )
                    .when(pane_top, |bar| {
                        bar.child(if detached {
                            window_controls::render_standalone_window_controls(
                                "compose-wc",
                                window,
                                cx,
                            )
                        } else {
                            window_controls::render_window_controls("compose-wc", window, cx)
                        })
                    }),
            )
            .child(compose::render(self, cx))
            .into_any_element()
    }

    #[cfg(windows)]
    fn sync_compose_preview_webview(&mut self, window: &Window, cx: &mut Context<Self>) {
        use crate::webview_host::{build_body_document, DocumentAppearance, WebViewHost};
        let show = self.compose_preview && self.compose_format != ComposeFormat::Plain;
        if !show {
            if let Some((_, ref host)) = self.compose_preview_webview {
                host.set_visible(false);
            }
            return;
        }
        let target_handle = window.window_handle();
        if self
            .compose_preview_webview
            .as_ref()
            .is_some_and(|(h, _)| *h != target_handle)
        {
            if let Some((_, old)) = self.compose_preview_webview.take() {
                old.set_visible(false);
            }
            self.compose_preview_webview_key = None;
        }
        let allow_remote = !self.prefs.block_remote_images;
        let rendered = self.compose_body_html(cx).unwrap_or_default();
        let (background, foreground) = theme::reader_body_colors(self.dark_mode);
        let appearance = DocumentAppearance {
            dark: self.dark_mode,
            zoom_percent: self.prefs.reader_zoom_percent,
            background,
            foreground,
        };
        let next_key = (rendered.clone(), appearance, allow_remote);
        if self.compose_preview_webview_key.as_ref() == Some(&next_key)
            && self.compose_preview_webview.is_some()
        {
            return;
        }
        if self
            .compose_preview_webview
            .as_ref()
            .is_some_and(|(_, host)| host.retire_for_remote_reload(allow_remote))
        {
            self.compose_preview_webview = None;
            self.compose_preview_webview_key = None;
        }
        self.compose_preview_webview_key = Some(next_key.clone());
        let document = build_body_document(&rendered, appearance);
        if let Some((_, ref host)) = self.compose_preview_webview {
            let _ = host.load_with_remote(document, allow_remote);
        } else {
            cx.defer_in(window, move |this, window, cx| {
                if !this.compose_preview
                    || this.compose_format == ComposeFormat::Plain
                    || window.window_handle() != target_handle
                    || this.compose_preview_webview_key.as_ref() != Some(&next_key)
                {
                    return;
                }
                if let Some((existing_handle, ref existing_host)) = this.compose_preview_webview {
                    if existing_handle == target_handle {
                        let _ = existing_host.load_with_remote(document, allow_remote);
                        return;
                    }
                }
                if let Some(host) = WebViewHost::for_window(window, None) {
                    let (tx, mut rx) = futures::channel::mpsc::channel::<()>(16);
                    host.set_notifier(tx);
                    let _ = host.load_with_remote(document, allow_remote);
                    let host = std::rc::Rc::new(host);
                    this.compose_preview_webview = Some((target_handle, host));
                    cx.spawn(async move |weak_app, cx| {
                        use futures::StreamExt as _;
                        while rx.next().await.is_some() {
                            if weak_app
                                .update(cx, |app, cx| {
                                    if let Some((_, ref h)) = app.compose_preview_webview {
                                        for link in h.take_links() {
                                            app.open_mail_link(&link, cx);
                                        }
                                    }
                                    cx.notify();
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                    cx.notify();
                }
            });
        }
    }

    fn render_status_bar(
        &self,
        top: bool,
        p: &theme::HylkiPalette,
        _cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let border = p.border;
        let muted_fg = p.text_muted;
        h_flex()
            .h(px(24.0))
            .flex_shrink_0()
            .px_3()
            .items_center()
            .when(top, |el| el.border_b_1())
            .when(!top, |el| el.border_t_1())
            .border_color(border)
            .bg(p.sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(muted_fg)
                    .truncate()
                    .child(self.status_line.clone()),
            )
            .into_any_element()
    }
}

impl Render for HylkiApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.last_rem_scale != self.prefs.ui_text_scale_percent {
            let scale = config::clamp_ui_text_scale(self.prefs.ui_text_scale_percent);
            window.set_rem_size(px(16.0 * scale as f32 / 100.0));
            self.last_rem_scale = scale;
        }
        if self.app_locked {
            #[cfg(windows)]
            {
                let reader_host = self.reader_webview.clone();
                let compose_host = self
                    .compose_preview_webview
                    .as_ref()
                    .map(|(_, host)| host.clone());
                if reader_host.is_some() || compose_host.is_some() {
                    cx.defer_in(window, move |_, _, _| {
                        if let Some(host) = reader_host {
                            host.set_visible(false);
                            host.try_suspend();
                        }
                        if let Some(host) = compose_host {
                            host.set_visible(false);
                            host.try_suspend();
                        }
                    });
                }
            }
            return lock_screen::render(self, window, cx);
        }
        self.retain_current_reader_text_states();
        #[cfg(windows)]
        if !self.reader_webview_warmup_scheduled && self.reader_webview.is_none() {
            self.reader_webview_warmup_scheduled = true;
            let handle = self.window_handle;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                let _ = cx.update(|cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |app, cx| {
                            let _ = app.ensure_reader_webview(window, cx);
                        });
                    });
                });
            })
            .detach();
        }
        #[cfg(windows)]
        if self.selected_message.is_none() {
            self.reader_webview_is_thread = false;
            self.reader_thread_synced_folds = None;
            self.reader_thread_synced_meta = None;
            self.reader_thread_scroll_anchor = None;
            if self.reader_webview_key.take().is_some() {
                if let Some(host) = self.reader_webview.clone() {
                    cx.defer_in(window, move |this, _, _| {
                        if this.reader_webview_key.is_none() {
                            if host.retire_for_remote_reload(false) {
                                this.reader_webview = None;
                            } else {
                                host.unload_and_suspend();
                            }
                        }
                    });
                }
            }
        }
        #[cfg(windows)]
        {
            let base_visible = self.reader_webview_base_visible();
            let should_suspend = !self.reader_popup_open
                && (self.main_view != MainContentView::Mail
                    || self.reader_position == ReaderPosition::Hidden);
            if let Some(host) = self.reader_webview.clone() {
                let visible = base_visible && !self.reader_webview_yields_to_popup();
                if !visible {
                    cx.defer_in(window, move |_, _, _| {
                        host.set_visible(false);
                        if should_suspend {
                            host.try_suspend();
                        }
                    });
                }
            }
            if let Some((host_window, host)) = self.compose_preview_webview.clone() {
                let in_main_window = host_window == self.window_handle;
                let active = self.compose_preview
                    && self.compose_format != ComposeFormat::Plain
                    && !self.compose_confirm_discard
                    && !self.reader_popup_open
                    && self.compose_autocomplete_field.is_none()
                    && self.compose_attachment_reminder.is_none()
                    && self.compose_cloud_prompt.is_none()
                    && !self.mail_dir_switching
                    && !self.app_locked
                    && if self.compose_detached {
                        self.compose_window == Some(host_window)
                    } else {
                        in_main_window
                            && self.main_view == MainContentView::Mail
                            && self.right_mode == RightPaneMode::Compose
                            && self.reader_position != ReaderPosition::Hidden
                            && self.active_modal == ActiveModal::None
                            && self.pending_empty_folder.is_none()
                            && self.pending_remove_account.is_none()
                            && self.print_preview.is_none()
                            && !self.sidebar_peek_open
                            && self.drawer_image_preview.is_none()
                            && !self.reader_webview_yields_to_popup()
                    };
                if !active {
                    let should_suspend_compose = !self.reader_popup_open
                        && (self.main_view != MainContentView::Mail
                            || self.right_mode != RightPaneMode::Compose
                            || self.reader_position == ReaderPosition::Hidden);
                    cx.defer_in(window, move |_, _, _| {
                        host.set_visible(false);
                        if should_suspend_compose {
                            host.try_suspend();
                        }
                    });
                }
            }
        }
        // 避坑清单第 4 条：先把语义色 Copy 成局部变量再构建 UI。
        let p = theme::current(cx);
        let border = p.border;
        // F-3：撤销条过期（15 秒）时顺手清理（定时器负责主动通知）。
        if self
            .last_move_undo
            .as_ref()
            .is_some_and(|r| r.at.elapsed() > Duration::from_secs(UNDO_TTL_SECS))
        {
            self.last_move_undo = None;
        }

        // P3：半屏自动窄轨断点（对齐 Linux adw::Breakpoint MaxWidth 1094px）。
        // gpui 无断点组件，沿用现有 render 帧读取 viewport 的模式（与
        // preferences/reader 相同）：窗口 resize 必然触发重渲染，此处仅在跨越
        // 断点时翻转状态，不每帧改状态。自动折叠不覆盖手动偏好 `sidebar_hidden`。
        let viewport_w = window.viewport_size().width.as_f32();
        let auto_rail = auto_rail_next(viewport_w);
        if auto_rail != self.auto_rail_active {
            self.auto_rail_active = auto_rail;
            // 扩回宽窗口时收起浮层并还原为分栏侧栏（对齐 Linux AutoRail(false)）。
            if !auto_rail {
                self.sidebar_peek_open = false;
            }
        }

        // 审计第 9 项：整栏是否显示、连同窄轨形态都由有效状态决定
        // （整栏隐藏优先于图标轨 / 折叠等细项）。
        let sidebar_eff = self.effective_state().sidebar;
        let sidebar_el = if !sidebar_eff.visible {
            None
        } else if sidebar_eff.rail {
            // 折叠为 80px 图标窄轨（对齐原版 rail），不再整体移除左栏；
            // 断点自动窄轨与手动折叠共用同一窄轨形态。
            Some(sidebar::render_collapsed(self, cx))
        } else {
            Some(sidebar::render(self, cx))
        };
        // P3：浮层侧栏渲染参数（仅断点窄轨下打开；专注模式隐藏左栏时不渲染）。
        let peek_open = self.sidebar_peek_open && sidebar_el.is_some();
        let peek_w = peek_sidebar_width(self.sidebar_width, viewport_w);

        // 主内容区路由（方案文档五.1）：Gallery / Contacts 保留左栏，
        // 中栏 + 右栏区域整体替换为对应组件。
        let body = match self.main_view {
            MainContentView::Mail => self.render_mail_body(window, cx, sidebar_el),
            MainContentView::Gallery => {
                let win_controls =
                    window_controls::render_window_controls("gallery-wc", window, cx);
                let gallery_el = match self.gallery.clone() {
                    Some(entity) => div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .h_full()
                        .child(entity)
                        .child(
                            h_flex()
                                .absolute()
                                .top_0()
                                .right_0()
                                .h(px(window_controls::HEADER_HEIGHT))
                                .items_center()
                                .child(win_controls),
                        )
                        .into_any_element(),
                    None => div().flex_1().into_any_element(),
                };
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar_el)
                    .child(gallery_el)
                    .into_any_element()
            }
            MainContentView::Contacts => {
                let win_controls =
                    window_controls::render_window_controls("contacts-wc", window, cx);
                let contacts_el = match self.contacts.clone() {
                    Some(entity) => div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .h_full()
                        .child(entity)
                        .child(
                            h_flex()
                                .absolute()
                                .top_0()
                                .left(px(300.0))
                                .right_0()
                                .h(px(window_controls::HEADER_HEIGHT))
                                .items_center()
                                .child(window_controls::drag_spacer())
                                .child(win_controls),
                        )
                        .into_any_element(),
                    None => div().flex_1().into_any_element(),
                };
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .children(sidebar_el)
                    .child(contacts_el)
                    .into_any_element()
            }
        };

        let status_top = self.prefs.status_bar_top;
        let reserved_strip = self.uses_reserved_feedback_strip();
        let overlay_feedback = if !reserved_strip {
            self.render_feedback_block(false, &p, cx)
        } else {
            None
        };
        let reserved_send_el = if reserved_strip {
            self.build_send_toast_element(false, &p, cx)
        } else {
            None
        };
        let reserved_toast_els = if reserved_strip {
            self.build_main_toast_elements(false, &p, cx)
        } else {
            Vec::new()
        };
        let overlay_bottom_offset = if !status_top && !self.status_line.is_empty() {
            36.0
        } else {
            14.0
        };
        if window.focused(cx).is_none() {
            self.focus_handle.focus(window, cx);
        }
        let mut root = v_flex()
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(p.canvas)
            .text_color(p.text)
            .when(status_top && !self.status_line.is_empty(), |el| {
                el.child(self.render_status_bar(true, &p, cx))
            })
            .child(body)
            .when_some(overlay_feedback, |el, block| {
                el.child(
                    div()
                        .absolute()
                        .bottom(px(overlay_bottom_offset))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .px_4()
                        .child(div().w_full().max_w(px(480.0)).occlude().child(block)),
                )
            })
            // 「清空文件夹」居中危险确认弹窗（右键 Trash / Junk 触发，取消优先，Esc 取消）。
            .when_some(self.pending_empty_folder.as_ref(), |el, pending| {
                let (_, _, _, name) = pending.clone();
                el.child(
                    div()
                        .id("empty-folder-modal-backdrop")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .bg(black().opacity(0.42))
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.cancel_empty_folder(cx);
                            }),
                        )
                        .child(
                            h_flex().size_full().items_center().justify_center().child(
                                v_flex()
                                    .w(px(420.0))
                                    .p_5()
                                    .gap_3()
                                    .bg(p.surface)
                                    .rounded(px(12.0))
                                    .border_1()
                                    .border_color(border)
                                    .shadow_xl()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(SharedString::from(format!(
                                                "清空文件夹「{name}」？"
                                            ))),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child("其中的全部邮件将被永久删除，且无法恢复。"),
                                    )
                                    .child(
                                        h_flex()
                                            .pt_2()
                                            .gap_2()
                                            .justify_end()
                                            .child(
                                                Button::new("empty-folder-cancel")
                                                    .outline()
                                                    .compact()
                                                    .label("取消")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.cancel_empty_folder(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("empty-folder-confirm")
                                                    .danger()
                                                    .compact()
                                                    .label("确认清空")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_empty_folder(cx);
                                                    })),
                                            ),
                                    ),
                            ),
                        ),
                )
            })
            // 「移除账号」居中危险确认弹窗（侧栏账号右键触发，取消优先，Esc 取消）。
            .when_some(self.pending_remove_account.as_ref(), |el, pending| {
                let (_, label) = pending.clone();
                el.child(
                    div()
                        .id("remove-account-modal-backdrop")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .bg(black().opacity(0.42))
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.cancel_remove_account(cx);
                            }),
                        )
                        .child(
                            h_flex().size_full().items_center().justify_center().child(
                                v_flex()
                                    .w(px(440.0))
                                    .p_5()
                                    .gap_3()
                                    .bg(p.surface)
                                    .rounded(px(12.0))
                                    .border_1()
                                    .border_color(border)
                                    .shadow_xl()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(SharedString::from(format!(
                                                "移除邮箱账号「{label}」？"
                                            ))),
                                    )
                                    .child(div().text_xs().text_color(p.text_muted).child(
                                        "将删除本地邮件缓存、配置与凭据管理器中的密钥，不影响服务器上的邮件。",
                                    ))
                                    .child(
                                        h_flex()
                                            .pt_2()
                                            .gap_2()
                                            .justify_end()
                                            .child(
                                                Button::new("remove-account-cancel")
                                                    .outline()
                                                    .compact()
                                                    .label("取消")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.cancel_remove_account(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("remove-account-confirm")
                                                    .danger()
                                                    .compact()
                                                    .label("确认移除")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_remove_account(cx);
                                                    })),
                                            ),
                                    ),
                            ),
                        ),
                )
            })
            // P3：窄窗口浮层侧栏（对齐 Linux sidebar_peek：完整侧栏从窄轨右缘
            // 滑出、盖在中栏列表 / 阅读器之上；导航选择后由各入口自动关闭）。
            // WP-01：浮层下方先铺全屏半透明遮罩（对齐 Linux OverlaySplitView 的
            // scrim），点击遮罩任意区域收起抽屉；侧边栏浮层后挂、绘制在遮罩之上。
            .when(peek_open, |el| {
                el.child(
                    div()
                        .id("sidebar-peek-scrim")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(sidebar::RAIL_WIDTH))
                        .right_0()
                        .bg(black().opacity(0.18))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.sidebar_peek_open = false;
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(sidebar::RAIL_WIDTH))
                        .w(px(peek_w))
                        .shadow_xl()
                        .bg(p.sidebar)
                        .child(sidebar::render(&*self, cx)),
                )
            })
            // L-2：三栏拖拽把手的移动监听（把手元素只负责发起拖拽，宽度更新在此完成），
            // 挂在根节点上使 Mail / Gallery / Contacts 等任意视图下的侧栏把手都生效。
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<SidebarDrag>, _, cx| {
                this.on_sidebar_drag_move(event, cx);
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<ListDrag>, _, cx| {
                this.on_list_drag_move(event, cx);
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<BelowDrag>, _, cx| {
                this.on_below_drag_move(event, cx);
            }))
            .when(!status_top && !self.status_line.is_empty(), |el| {
                el.child(self.render_status_bar(false, &p, cx))
            })
            .when(reserved_strip, |el| {
                let strip_h = toast::feedback_strip_height(self.prefs.ui_text_scale_percent);
                let has_send = reserved_send_el.is_some();
                let toast_slots = if has_send {
                    if viewport_w >= 640.0 {
                        1
                    } else {
                        0
                    }
                } else {
                    2
                };
                el.child(
                    h_flex()
                        .w_full()
                        .h(px(strip_h))
                        .flex_shrink_0()
                        .px_3()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .justify_center()
                        .border_t_1()
                        .border_color(border)
                        .bg(p.sidebar)
                        .when_some(reserved_send_el, |row, card| {
                            row.child(div().flex_1().min_w_0().max_w(px(520.0)).child(card))
                        })
                        .children(
                            reserved_toast_els
                                .into_iter()
                                .take(toast_slots)
                                .map(|card| div().flex_1().min_w_0().max_w(px(480.0)).child(card)),
                        ),
                )
            })
            // 全局快捷键动作（键绑定注册在 main.rs，方案文档五.3）。
            .on_action(cx.listener(|this, _: &NewCompose, window, cx| {
                // 浮层打开时不响应（先 Esc 关闭），避免动作穿透。
                if this.active_modal == ActiveModal::None {
                    this.main_view = MainContentView::Mail;
                    this.start_new_compose(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                if this.active_modal == ActiveModal::None {
                    this.open_command_palette(window, cx, false);
                }
            }))
            // Ctrl+Shift+K：命令面板预填 `>`，仅筛选操作命令。
            .on_action(cx.listener(|this, _: &OpenCommandPaletteActions, window, cx| {
                if this.active_modal == ActiveModal::None {
                    this.open_command_palette(window, cx, true);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                // 仅三栏视图且无浮层时：若阅读器页内查找已打开或处于专注阅读模式，则聚焦页内查找，
                // 否则展开并聚焦中栏搜索栏（Ctrl+F / `/`）。
                if this.main_view == MainContentView::Mail && this.active_modal == ActiveModal::None
                {
                    if this.reader_find_open
                        || (this.focus_mode
                            && this.right_mode == RightPaneMode::Reader
                            && this.selected_message.is_some())
                    {
                        this.reader_find_open = true;
                        this.reader_find_input.update(cx, |state, cx| {
                            state.focus(window, cx);
                        });
                        cx.notify();
                    } else {
                        this.search_open = true;
                        this.search_input.update(cx, |state, cx| {
                            state.focus(window, cx);
                        });
                        cx.notify();
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &RefreshAllAccounts, _window, cx| {
                if this.active_modal == ActiveModal::None {
                    this.refresh_all(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SendCompose, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Compose
                {
                    this.send_compose_with_window(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenPreferences, window, cx| {
                if this.active_modal == ActiveModal::None {
                    this.open_preferences(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuitApp, _window, cx| {
                this.quit_app(cx);
            }))
            .on_action(cx.listener(|this, _: &LockApp, _window, cx| {
                if !this.app_locked && this.has_app_lock_passcode() {
                    this.lock_app(cx);
                }
            }))
            // F11 全屏切换（不设浮层守卫：全屏与浮层互不干扰）。
            .on_action(cx.listener(|this, _: &ToggleFullscreen, window, cx| {
                this.toggle_fullscreen(window, cx);
            }))
            // Ctrl+Shift+A 显示 / 隐藏账号列表（对齐原版 show-accounts）。
            .on_action(cx.listener(|this, _: &ToggleAccountsList, _window, cx| {
                this.toggle_accounts_list(cx);
            }))
            // L-6：阅读器位置（Ctrl+Alt+1/2/3，对齐原版 reading-pane 单选动作）。
            .on_action(cx.listener(|this, _: &SetReaderPositionRight, _window, cx| {
                if this.active_modal == ActiveModal::None {
                    this.set_reader_position(ReaderPosition::Right, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SetReaderPositionBelow, _window, cx| {
                if this.active_modal == ActiveModal::None {
                    this.set_reader_position(ReaderPosition::Below, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SetReaderPositionHidden, _window, cx| {
                if this.active_modal == ActiveModal::None {
                    this.set_reader_position(ReaderPosition::Hidden, cx);
                }
            }))
            // L-6：专注模式开关（Ctrl+Shift+F，对齐原版 focus-mode）。
            .on_action(cx.listener(|this, _: &ToggleFocusMode, _window, cx| {
                if this.active_modal == ActiveModal::None {
                    this.toggle_focus_mode(cx);
                }
            }))
            // F1 / ? 快捷键速查：无浮层或已在速查浮层时响应（同键再按关闭）。
            .on_action(cx.listener(|this, _: &OpenShortcutsWindow, _window, cx| {
                if this.active_modal == ActiveModal::None
                    || this.active_modal == ActiveModal::Shortcuts
                {
                    this.open_shortcuts(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &DeleteSelectedMessage, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Reader
                    && !this.is_text_input_focused(window, cx)
                {
                    if this.selected_message_ids.len() > 1 {
                        this.batch_delete(cx);
                    } else {
                        this.delete_selected(cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SelectNextMessage, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Reader
                    && !this.is_text_input_focused(window, cx)
                {
                    this.select_adjacent_message(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SelectPrevMessage, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Reader
                    && !this.is_text_input_focused(window, cx)
                {
                    this.select_adjacent_message(-1, cx);
                }
            }))
            // F-3：Ctrl+Z 撤销最近一次移动 / 删除 / 归档（条件与 DeleteSelectedMessage 一致）。
            .on_action(cx.listener(|this, _: &UndoLastMove, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Reader
                    && !this.is_text_input_focused(window, cx)
                {
                    this.undo_last_move(cx);
                }
            }))
            // 阅读器缩放快捷键（Ctrl+= / Ctrl+- / Ctrl+0，复用现有持久化路径）。
            .on_action(cx.listener(|this, _: &ZoomIn, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Reader
                    && !this.is_text_input_focused(window, cx)
                {
                    this.adjust_reader_zoom(10, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Reader
                    && !this.is_text_input_focused(window, cx)
                {
                    this.adjust_reader_zoom(-10, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Reader
                    && !this.is_text_input_focused(window, cx)
                {
                    this.set_reader_zoom(100, cx);
                }
            }))
            // ---- F-1 阶段三：组合键动作（始终生效，不受单键偏好控制）----
            // Ctrl+R 回复当前邮件（原 RefreshAllAccounts 语义移除，刷新仅保留 F5）。
            .on_action(cx.listener(|this, _: &ReplyCurrent, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Reader
                    && !this.is_text_input_focused(window, cx)
                {
                    if let Some(detail) = this.selected_message.clone() {
                        this.start_reply(&detail, window, cx);
                    }
                }
            }))
            // Ctrl+Shift+R 回复全部。
            .on_action(cx.listener(|this, _: &ReplyAllCurrent, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Reader
                    && !this.is_text_input_focused(window, cx)
                {
                    if let Some(detail) = this.selected_message.clone() {
                        this.start_reply_all(&detail, window, cx);
                    }
                }
            }))
            // Ctrl+U 查看原文（再按返回正文，复用 toggle_raw_source 的切换语义）。
            .on_action(cx.listener(|this, _: &ViewMessageSource, window, cx| {
                if this.active_modal == ActiveModal::None
                    && this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Reader
                    && !this.is_text_input_focused(window, cx)
                {
                    if let Some(detail) = this.selected_message.clone() {
                        this.toggle_raw_source(detail.id, cx);
                    }
                }
            }))
            // ---- F-1 阶段三：单键动作（single_key_guard_allows 含偏好开关检查）----
            .on_action(cx.listener(|this, _: &SingleKeyNextMessage, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    this.select_adjacent_message(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyPrevMessage, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    this.select_adjacent_message(-1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyReply, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    if let Some(detail) = this.selected_message.clone() {
                        this.start_reply(&detail, window, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyReplyAll, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    if let Some(detail) = this.selected_message.clone() {
                        this.start_reply_all(&detail, window, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyForward, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    if let Some(detail) = this.selected_message.clone() {
                        this.start_forward(&detail, window, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyArchive, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    this.archive_selected(cx);
                }
            }))
            // d / Backspace 删除：多选时走批量删除（与 DeleteSelectedMessage 一致）。
            .on_action(cx.listener(|this, _: &SingleKeyDelete, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    if this.selected_message_ids.len() > 1 {
                        this.batch_delete(cx);
                    } else {
                        this.delete_selected(cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyMarkSpam, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    this.mark_spam_selected(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyToggleStar, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    if let Some(detail) = this.selected_message.clone() {
                        this.toggle_flagged(&detail, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyToggleRead, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    this.toggle_message_seen(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyCompose, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    this.start_new_compose(window, cx);
                }
            }))
            // u 返回列表：清空选中锚点，阅读态回到「选择一封邮件查看正文」空态。
            .on_action(cx.listener(|this, _: &SingleKeyBackToList, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    if this.selected_message.take().is_some() {
                        this.bump_selected_detail_rev();
                        cx.notify();
                    }
                }
            }))
            // w / b 会话内下一张 / 上一张卡片。
            .on_action(cx.listener(|this, _: &SingleKeyNextCard, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    this.step_thread_card(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SingleKeyPrevCard, window, cx| {
                if single_key_guard_allows(
                    this.active_modal,
                    this.main_view,
                    this.right_mode,
                    this.is_text_input_focused(window, cx),
                    this.prefs.single_key_shortcuts,
                ) {
                    this.step_thread_card(-1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CloseOverlay, window, cx| {
                if this.print_preview.is_some() {
                    this.close_print_preview(cx);
                    return;
                }
                if this.drawer_image_preview.is_some() {
                    this.close_drawer_image_preview(cx);
                    return;
                }
                if this.reader_find_open {
                    this.toggle_reader_find(window, cx);
                    return;
                }
                // Esc 优先级：收起抽屉侧栏 > 关闭浮层 > 清空文件夹确认 > 写信退出确认
                // > 撤销发送 > 取消多选。WP-01：半屏抽屉对齐 Linux OverlaySplitView，
                // Esc 先收起抽屉。
                if this.sidebar_peek_open || this.main_menu_open || this.list_filter_open {
                    this.sidebar_peek_open = false;
                    this.main_menu_open = false;
                    this.list_filter_open = false;
                    this.sync_reader_popup_occlusion();
                    cx.notify();
                    return;
                }
                if this.active_modal != ActiveModal::None {
                    this.close_modal(cx);
                    return;
                }
                if this.main_view == MainContentView::Gallery
                    && this.gallery.as_ref().is_some_and(|g| {
                        g.update(cx, |s, cx| {
                            let closed = s.dismiss_overlay();
                            if closed {
                                cx.notify();
                            }
                            closed
                        })
                    })
                {
                    return;
                }
                if this.main_view == MainContentView::Contacts
                    && this.contacts.as_ref().is_some_and(|c| {
                        c.update(cx, |s, cx| {
                            let closed = s.dismiss_overlay();
                            if closed {
                                cx.notify();
                            }
                            closed
                        })
                    })
                {
                    return;
                }
                if this.folder_action.is_some() {
                    this.cancel_folder_action(cx);
                } else if this.pending_empty_folder.is_some() {
                    this.cancel_empty_folder(cx);
                } else if this.pending_remove_account.is_some() {
                    this.cancel_remove_account(cx);
                } else if this.main_view == MainContentView::Mail
                    && this.right_mode == RightPaneMode::Compose
                {
                    this.request_close_compose(cx);
                } else if this.pending_sends.iter().any(|p| {
                    p.scheduled_at.is_none() && !p.undo_requested && !p.sending_now
                }) && !this.is_text_input_focused(window, cx)
                {
                    this.undo_latest_pending_send(window, cx);
                } else if !this.selected_message_ids.is_empty() {
                    this.clear_message_selection(cx);
                }
            }));

        // 全局浮层：快捷键速查 / 关于 / 命令面板。
        match self.active_modal {
            ActiveModal::CommandPalette => {
                if let Some(entity) = self.palette.clone() {
                    root = root.child(entity);
                }
            }
            ActiveModal::Shortcuts => {
                root = root.child(
                    div()
                        .absolute()
                        .top(px(0.0))
                        .left(px(0.0))
                        .size_full()
                        .bg(black().opacity(0.4))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.close_modal(cx);
                            }),
                        )
                        .child(
                            h_flex().size_full().items_center().justify_center().child(
                                v_flex()
                                    .w(px(600.0))
                                    .h(px(560.0))
                                    .bg(p.surface)
                                    .rounded(px(12.0))
                                    .border_1()
                                    .border_color(border)
                                    .shadow_xl()
                                    .overflow_hidden()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .child(shortcuts_modal(&p, cx)),
                            ),
                        ),
                );
            }
            ActiveModal::About => {
                let about_notes = self
                    .update
                    .info
                    .as_ref()
                    .and_then(|info| parse_update_notes(&info.notes));
                let about_height = if about_notes.is_some() {
                    px(640.0)
                } else {
                    px(540.0)
                };
                root = root.child(
                    div()
                        .absolute()
                        .top(px(0.0))
                        .left(px(0.0))
                        .size_full()
                        .bg(black().opacity(0.4))
                        // 挡住下层（收件箱列表）的 hover/cursor：否则指针移到浮层上，
                        // 下层命中盒仍判定为悬停，出现行高亮和手型光标。
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.close_modal(cx);
                            }),
                        )
                        .child(
                            h_flex()
                                .size_full()
                                .items_center()
                                .justify_center()
                                .p_4()
                                .child(
                                    v_flex()
                                        .w(px(500.0))
                                        .max_w_full()
                                        .h(about_height)
                                        .max_h_full()
                                        .bg(p.surface_raised)
                                        .rounded(px(14.0))
                                        .border_1()
                                        .border_color(border)
                                        .shadow_xl()
                                        .overflow_hidden()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|_, _, _, cx| {
                                                cx.stop_propagation();
                                            }),
                                        )
                                        .child(about_modal(self, &p, border, about_notes, cx)),
                                ),
                        ),
                );
            }
            ActiveModal::None => {}
        }
        if let Some(ref pp) = self.print_preview {
            root = root.child(print_preview::render_modal(
                pp,
                &self.prefs.date_style,
                &self.prefs.clock_style,
                cx,
            ));
        }
        if let Some((_att_id, ref filename, ref image_opt)) = self.drawer_image_preview {
            let fname = filename.clone();
            let img_opt = image_opt.clone();
            root = root.child(
                div()
                    .id("drawer-image-lightbox")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .bg(black().opacity(0.65))
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_8()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.close_drawer_image_preview(cx);
                        }),
                    )
                    .child(
                        v_flex()
                            .max_w(px(860.0))
                            .max_h(px(680.0))
                            .bg(p.surface)
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(border)
                            .p_4()
                            .gap_3()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(SharedString::from(fname)),
                                    )
                                    .child(
                                        Button::new("drawer-lightbox-close")
                                            .ghost()
                                            .compact()
                                            .icon(IconName::X)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.close_drawer_image_preview(cx);
                                            })),
                                    ),
                            )
                            .child(if let Some(image) = img_opt {
                                img(image)
                                    .object_fit(ObjectFit::Contain)
                                    .max_w(px(820.0))
                                    .max_h(px(580.0))
                                    .into_any_element()
                            } else {
                                div()
                                    .p_8()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .child("正在加载图片预览...")
                                    .into_any_element()
                            }),
                    ),
            );
        }
        if self.mail_dir_switching {
            let label = if self.mail_dir_switching_label.is_empty() {
                SharedString::from("正在切换邮件存储目录并重新加载...")
            } else {
                self.mail_dir_switching_label.clone()
            };
            root = root.child(
                div()
                    .id("mail-dir-switching-overlay")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .bg(black().opacity(0.45))
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex().size_full().items_center().justify_center().child(
                            v_flex()
                                .w(px(380.0))
                                .bg(p.surface)
                                .rounded(px(12.0))
                                .border_1()
                                .border_color(border)
                                .shadow_xl()
                                .p_6()
                                .gap_2()
                                .items_center()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    Icon::new(IconName::RefreshCw)
                                        .with_size(px(28.0))
                                        .text_color(p.accent),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text_muted)
                                        .child("正在关闭旧数据库连接并重新加载邮件数据，请稍候…"),
                                ),
                        ),
                    ),
            );
        }
        root.into_any_element()
    }
}

/// 快捷键速查分组数据（键位 + 说明）。F-1 阶段三起与 main.rs bind_keys /
/// on_action 实际生效的绑定逐条对应；未实现的键（l / h / x 等）不列出，
/// 避免「写了但不生效」的误导。
const SHORTCUT_GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "移动",
        &[
            ("下一条邮件", "j / ↓"),
            ("上一条邮件", "k / ↑"),
            ("返回邮件列表", "u"),
            ("会话内下一张卡片", "w"),
            ("会话内上一张卡片", "b"),
            ("搜索", "/"),
            ("写邮件", "c"),
            ("本清单", "?"),
            ("删除选中邮件", "Delete"),
        ],
    ),
    (
        "对邮件的操作",
        &[
            ("回复", "r"),
            ("回复全部", "R"),
            ("转发", "f"),
            ("归档", "a"),
            ("删除", "d / Backspace / Delete"),
            ("标记为垃圾邮件", "!"),
            ("加星标 / 取消星标", "s"),
            ("已读 / 未读切换", "m"),
        ],
    ),
    (
        "全局快捷键（始终可用）",
        &[
            ("写新邮件", "Ctrl+N"),
            ("命令面板", "Ctrl+K"),
            ("命令面板（仅操作）", "Ctrl+Shift+K"),
            ("回复当前邮件", "Ctrl+R"),
            ("回复全部", "Ctrl+Shift+R"),
            ("查看邮件原文", "Ctrl+U"),
            ("检查新邮件", "F5"),
            ("搜索邮件列表", "Ctrl+F"),
            ("显示 / 隐藏侧栏账号列表", "Ctrl+Shift+A"),
            ("阅读器移到右侧 / 下方 / 关闭", "Ctrl+Alt+1 / 2 / 3"),
            ("专注模式", "Ctrl+Shift+F"),
            ("全屏切换", "F11"),
            ("本清单", "F1 / ?"),
            ("打开偏好设置", "Ctrl+,"),
            ("立即锁定应用", "Ctrl+Shift+L"),
            ("退出 KiteMail", "Ctrl+Q"),
            ("关闭浮层 / 返回", "Esc"),
        ],
    ),
];

/// 键盘快捷键速查弹窗内容（F1 / ?，风格复用现有模态卡片）。
fn shortcuts_modal(p: &theme::HylkiPalette, cx: &mut Context<HylkiApp>) -> gpui_kit::AnyElement {
    let (text, muted_fg, accent, accent_soft, border) =
        (p.text, p.text_muted, p.accent, p.accent_soft(), p.border);
    let mut list = v_flex()
        .id("shortcuts-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .px_5()
        .py_3()
        .gap_1p5();
    for (group_title, rows) in SHORTCUT_GROUPS {
        list = list
            .child(
                div()
                    .pt_2()
                    .pb_1()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(accent)
                    .child(SharedString::from(*group_title)),
            )
            .children(rows.iter().map(|(desc, keys)| {
                h_flex()
                    .justify_between()
                    .items_center()
                    .min_h(px(28.0))
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(text)
                            .truncate()
                            .child(SharedString::from(*desc)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(6.0))
                            .bg(accent_soft)
                            .text_xs()
                            .text_color(accent)
                            .child(SharedString::from(*keys)),
                    )
            }));
    }
    v_flex()
        .flex_1()
        .min_h_0()
        .child(
            // 标题栏：标题 + 关闭按钮（Esc 亦可关闭）。
            h_flex()
                .flex_shrink_0()
                .px_5()
                .py_3()
                .items_start()
                .justify_between()
                .border_b_1()
                .border_color(border)
                .child(
                    v_flex().gap_1().child(
                        div()
                            .text_base()
                            .font_weight(gpui_kit::FontWeight::BOLD)
                            .text_color(text)
                            .child("键盘快捷键"),
                    ),
                )
                .child(
                    Button::new("shortcuts-close")
                        .ghost()
                        .compact()
                        .icon(IconName::X)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.close_modal(cx);
                        })),
                ),
        )
        .child(list)
        .child(
            div()
                .flex_shrink_0()
                .px_5()
                .py_2()
                .border_t_1()
                .border_color(border)
                .text_xs()
                .text_color(muted_fg)
                .child("单键快捷键可在 偏好设置 → 常规 → 「启用单键快捷键」关闭；关闭后上表单键（j / k / r / a 等）停用，Ctrl 组合键与 Delete / F5 不受影响。"),
        )
        .into_any_element()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum UpdateNoteBlock {
    Heading(String),
    Bullet(String),
    Paragraph(String),
}

/// 去掉更新说明里的成对 `**` 粗体与 `` ` `` 行内代码标记，保留完整文本内容。
fn strip_inline_markdown_markers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("**") {
            if let Some(end) = after.find("**") {
                if !after[..end].is_empty() {
                    out.push_str(&strip_inline_markdown_markers(&after[..end]));
                    rest = &after[end + 2..];
                    continue;
                }
            }
        }
        if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`') {
                if !after[..end].is_empty() {
                    out.push_str(&after[..end]);
                    rest = &after[end + 1..];
                    continue;
                }
            }
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

/// 将发布说明正文拆分为标题、列表项与段落块，完整保留内容而不做字数截断。
fn parse_update_notes(raw: &str) -> Option<Vec<UpdateNoteBlock>> {
    let normalized = raw.trim().replace("\r\n", "\n");
    if normalized.is_empty() {
        return None;
    }

    let mut blocks: Vec<UpdateNoteBlock> = Vec::new();
    let mut current: Option<UpdateNoteBlock> = None;
    let flush = |current: &mut Option<UpdateNoteBlock>, blocks: &mut Vec<UpdateNoteBlock>| {
        if let Some(block) = current.take() {
            blocks.push(block);
        }
    };

    for raw_line in normalized.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            flush(&mut current, &mut blocks);
            continue;
        }

        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            flush(&mut current, &mut blocks);
            let title = strip_inline_markdown_markers(trimmed[hashes + 1..].trim());
            if !title.is_empty() {
                blocks.push(UpdateNoteBlock::Heading(title));
            }
            continue;
        }

        if let Some(bullet_body) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            flush(&mut current, &mut blocks);
            let text = strip_inline_markdown_markers(bullet_body.trim());
            if !text.is_empty() {
                current = Some(UpdateNoteBlock::Bullet(text));
            }
            continue;
        }

        let clean = strip_inline_markdown_markers(trimmed);
        match current.as_mut() {
            Some(UpdateNoteBlock::Bullet(buf)) | Some(UpdateNoteBlock::Paragraph(buf)) => {
                if !buf.is_empty() && !clean.is_empty() {
                    buf.push(' ');
                }
                buf.push_str(&clean);
            }
            _ => {
                if !clean.is_empty() {
                    current = Some(UpdateNoteBlock::Paragraph(clean));
                }
            }
        }
    }
    flush(&mut current, &mut blocks);

    if blocks.is_empty() {
        None
    } else {
        Some(blocks)
    }
}

/// 「关于 Hylki」弹窗内容（对齐原版 about.rs：版本、描述、协议、链接与致谢）。
fn about_modal(
    app: &HylkiApp,
    p: &theme::HylkiPalette,
    border: gpui_kit::Hsla,
    notes: Option<Vec<UpdateNoteBlock>>,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let (text, muted_fg, accent, accent_soft) = (p.text, p.text_muted, p.accent, p.accent_soft());
    let wordmark_path = if app.dark_mode {
        "welcome/kitemail-wordmark-white.png"
    } else {
        "welcome/kitemail-wordmark-black.png"
    };
    let has_update = app.update.info.is_some();
    let busy = app.update.checking || app.update.downloading;
    let (update_title, update_title_color, update_subtitle, update_subtitle_color): (
        SharedString,
        gpui_kit::Hsla,
        SharedString,
        gpui_kit::Hsla,
    ) = if app.update.downloading {
        (
            "正在下载更新包…".into(),
            text,
            "下载完成后将提示安装".into(),
            muted_fg,
        )
    } else if app.update.checking {
        (
            "正在检查更新…".into(),
            text,
            "正在获取最新发布信息".into(),
            muted_fg,
        )
    } else if let Some(error) = &app.update.error {
        (
            if has_update {
                "更新下载失败"
            } else {
                "更新检查失败"
            }
            .into(),
            p.danger,
            error.clone(),
            p.danger.opacity(0.85),
        )
    } else if let Some(info) = &app.update.info {
        (
            format!("发现新版本 v{}", info.version).into(),
            accent,
            format!("当前安装版本 v{}", info.current_version).into(),
            muted_fg,
        )
    } else if let Some(status) = &app.update.status {
        ("软件更新".into(), text, status.clone(), muted_fg)
    } else {
        (
            "软件更新".into(),
            text,
            "点击右侧按钮检查新版本".into(),
            muted_fg,
        )
    };
    let update_button = if app.update.downloading {
        "正在下载…"
    } else if app.update.checking {
        "检查中…"
    } else if has_update {
        "下载并安装"
    } else {
        "检查更新"
    };
    let new_version_badge: Option<SharedString> = app
        .update
        .info
        .as_ref()
        .map(|info| format!("v{}", info.version).into());
    let repo = "https://github.com/ISuuuu/KiteMail";
    let issues = "https://github.com/ISuuuu/KiteMail/issues";
    let link_row = |cx: &mut Context<HylkiApp>,
                    id: &'static str,
                    label: &'static str,
                    subtitle: &'static str,
                    url: &'static str| {
        h_flex()
            .w_full()
            .px_3p5()
            .py_2p5()
            .gap_3()
            .justify_between()
            .items_center()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .truncate()
                            .text_color(p.text)
                            .child(SharedString::from(label)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(muted_fg)
                            .child(SharedString::from(subtitle)),
                    ),
            )
            .child(
                Button::new(id)
                    .outline()
                    .compact()
                    .icon(IconName::ExternalLink)
                    .label("打开")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_link(url, cx);
                    })),
            )
    };
    let row_divider = || {
        div()
            .flex_shrink_0()
            .w_full()
            .h(px(1.0))
            .bg(border.opacity(0.6))
    };
    let hero = v_flex()
        .flex_shrink_0()
        .w_full()
        .px_6()
        .pt_6()
        .pb_5()
        .bg(p.canvas)
        .border_b_1()
        .border_color(border.opacity(0.85))
        .items_center()
        .gap_2p5()
        .child(
            img(wordmark_path)
                .h(px(30.0))
                .object_fit(ObjectFit::Contain),
        )
        .child(
            div()
                .px_2p5()
                .py_0p5()
                .rounded_full()
                .bg(accent_soft)
                .border_1()
                .border_color(accent.opacity(0.22))
                .text_xs()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(accent)
                .child(SharedString::from(format!("版本 v{}", app_version()))),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .pt_0p5()
                .text_center()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(text)
                .child("快速、注重隐私的原生 Windows 桌面邮件客户端"),
        );

    let scroll_inner = v_flex()
        .w_full()
        .min_w_0()
        .gap_4()
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .gap_1p5()
                .child(
                    div()
                        .px_0p5()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .child("项目"),
                )
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .rounded(px(10.0))
                        .bg(p.canvas)
                        .border_1()
                        .border_color(border)
                        .overflow_hidden()
                        .child(link_row(
                            cx,
                            "about-link-repo",
                            "源代码",
                            "GitHub 仓库 · ISuuuu/KiteMail",
                            repo,
                        ))
                        .child(row_divider())
                        .child(link_row(
                            cx,
                            "about-link-issues",
                            "问题反馈",
                            "提交 Bug 报告或功能建议",
                            issues,
                        )),
                ),
        )
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .gap_1p5()
                .child(
                    div()
                        .px_0p5()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .child("更新"),
                )
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .rounded(px(10.0))
                        .bg(p.canvas)
                        .border_1()
                        .border_color(border)
                        .p_3p5()
                        .gap_3()
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .gap_3()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(update_title_color)
                                                .child(update_title),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(update_subtitle_color)
                                                .child(update_subtitle),
                                        ),
                                )
                                .child(
                                    Button::new("about-update")
                                        .outline()
                                        .compact()
                                        .disabled(busy)
                                        .label(update_button)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.update.info.is_some() {
                                                this.download_and_install_update(cx);
                                            } else {
                                                this.check_updates(true, cx);
                                            }
                                        })),
                                ),
                        )
                        .when_some(notes, |el, blocks| {
                            el.child(
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .rounded(px(8.0))
                                    .bg(p.surface)
                                    .border_1()
                                    .border_color(border)
                                    .overflow_hidden()
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .px_3()
                                            .py_1p5()
                                            .border_b_1()
                                            .border_color(border.opacity(0.7))
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(text)
                                                    .child("更新日志"),
                                            )
                                            .when_some(new_version_badge, |hdr, ver| {
                                                hdr.child(
                                                    div()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded(px(4.0))
                                                        .bg(accent_soft)
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(accent)
                                                        .child(ver),
                                                )
                                            }),
                                    )
                                    .child(
                                        v_flex()
                                            .id("about-changelog-scroll")
                                            .w_full()
                                            .min_w_0()
                                            .max_h(px(160.0))
                                            .overflow_y_scrollbar()
                                            .p_3()
                                            .gap_2()
                                            .children(blocks.into_iter().map(|block| {
                                                match block {
                                                    UpdateNoteBlock::Heading(heading) => div()
                                                        .w_full()
                                                        .min_w_0()
                                                        .pt_1()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(text)
                                                        .child(SharedString::from(heading))
                                                        .into_any_element(),
                                                    UpdateNoteBlock::Bullet(item) => h_flex()
                                                        .w_full()
                                                        .min_w_0()
                                                        .items_start()
                                                        .gap_1p5()
                                                        .child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .text_xs()
                                                                .text_color(accent)
                                                                .child("•"),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .text_xs()
                                                                .text_color(muted_fg)
                                                                .child(SharedString::from(item)),
                                                        )
                                                        .into_any_element(),
                                                    UpdateNoteBlock::Paragraph(para) => div()
                                                        .w_full()
                                                        .min_w_0()
                                                        .text_xs()
                                                        .text_color(muted_fg)
                                                        .child(SharedString::from(para))
                                                        .into_any_element(),
                                                }
                                            })),
                                    ),
                            )
                        }),
                ),
        )
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .pt_3()
                .border_t_1()
                .border_color(border.opacity(0.6))
                .gap_1()
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_center()
                        .text_xs()
                        .text_color(muted_fg.opacity(0.9))
                        .child("基于 Rust、GPUI 与 WebView2 构建 · GNU AGPL-3.0 开源协议"),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_center()
                        .text_xs()
                        .text_color(muted_fg.opacity(0.8))
                        .child("感谢上游 Hylki 及所有贡献者与翻译者"),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pt_0p5()
                        .text_center()
                        .text_xs()
                        .text_color(muted_fg.opacity(0.7))
                        .child("KiteMail © 2026 ISuuuu"),
                ),
        );
    let body = div()
        .id("about-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .px_6()
        .py_4()
        .child(scroll_inner);

    v_flex()
        .relative()
        .flex_1()
        .min_h_0()
        .child(hero)
        .child(body)
        .child(
            div().absolute().top(px(12.0)).right(px(12.0)).child(
                Button::new("about-close")
                    .ghost()
                    .compact()
                    .icon(IconName::X)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_modal(cx);
                    })),
            ),
        )
        .into_any_element()
}

/// 检测单个账号的收件箱未读增长量：首次出现仅建立基线返回 0，避免启动加载误报通知。
pub(crate) fn detect_new_unread(
    prev_by_account: &mut BTreeMap<u32, u32>,
    account_id: u32,
    current_inbox_unread: u32,
) -> u32 {
    let delta = match prev_by_account.get(&account_id).copied() {
        Some(prev) if current_inbox_unread > prev => current_inbox_unread - prev,
        _ => 0,
    };
    prev_by_account.insert(account_id, current_inbox_unread);
    delta
}

/// 该事件是否为「worker 已确认服务端接收」的发信终态。
///
/// 只有 `DraftSent` 在服务端受理（`SendOutcome::Accepted`）后发出；撤销
/// （`OutboxUndoResult`）、仅落盘排队（`OutboxEnqueued`）与投递失败
/// （`OutboxDeliveryFailed` / `OutboxEnqueueFailed`）都不算。
/// 已发副本保存失败（`SentCopySaveFailed`）虽同属一次成功投递，但它与
/// `DraftSent` 前后紧邻，据此判定会重复播放，故不触发。
fn is_delivery_confirmed(evt: &WorkerEvent) -> bool {
    matches!(evt, WorkerEvent::DraftSent { .. })
}

/// 当当前浏览的具体文件夹原属于该账号、但新的远端文件夹列表不再包含它时返回 `true`。
/// 通过校验旧列表归属，避免多账号场景下其他账号的 `FoldersLoaded` 误切当前视图。
fn folder_selection_removed(
    current_view: CurrentView,
    selected_folder_id: u32,
    old_folders: Option<&[FolderSummary]>,
    new_folders: &[FolderSummary],
) -> bool {
    current_view == CurrentView::AccountFolder
        && old_folders.is_some_and(|old| old.iter().any(|f| f.id == selected_folder_id))
        && !new_folders.iter().any(|f| f.id == selected_folder_id)
}

/// 账号是否在统一视图范围内：已启用且加入统一收件箱（任务四）。
/// 与 worker 端 `unified_account_ids` 语义一致；本地未知的账号按范围外处理。
pub(crate) fn account_in_unified_scope(accounts: &[AccountConfig], account_id: u32) -> bool {
    accounts
        .iter()
        .find(|a| a.id == account_id)
        .is_some_and(|a| a.enabled && a.in_unified)
}

/// 统一收件箱视图是否仍有更早的远端历史邮件（任务四纯逻辑抽出便于单测）。
/// 只统计 `enabled && in_unified` 账号的 INBOX，与列表、未读数、分页拉取同范围。
pub(crate) fn unified_view_has_more_remote(
    accounts: &[AccountConfig],
    folders_by_account: &BTreeMap<u32, Vec<FolderSummary>>,
) -> bool {
    folders_by_account
        .iter()
        .filter(|(&account_id, _)| account_in_unified_scope(accounts, account_id))
        .flat_map(|(_, folders)| folders.iter())
        .any(|f| {
            (f.path.eq_ignore_ascii_case("INBOX")
                || f.name.eq_ignore_ascii_case("INBOX")
                || f.name == "收件箱")
                && f.has_more_remote
        })
}

/// 任务四：后台历史索引驱动状态（纯逻辑抽出便于单测）。
/// 事件驱动排队——最多保留一个待处理批次，防止批次在队列里堆积；
/// worker 回「无待索引目标」后本轮停止，账号范围变化后重新允许探测。
#[derive(Default)]
pub(crate) struct BackfillDriveState {
    /// 已向 worker 排队但完成事件未到的批次。
    pub(crate) in_flight: bool,
    /// worker 已回无待索引目标：本轮结束，不再续排。
    pub(crate) exhausted: bool,
}

impl BackfillDriveState {
    /// 当前是否应向队列排下一个后台索引批次。
    pub(crate) fn should_queue(&self) -> bool {
        !self.in_flight && !self.exhausted
    }

    fn on_batch_queued(&mut self) {
        self.in_flight = true;
    }

    /// 批次完成事件到达：清除在途标志；无剩余候选时结束本轮。
    fn on_batch_done(&mut self, has_more_remote: bool) {
        self.in_flight = false;
        if !has_more_remote {
            self.exhausted = true;
        }
    }

    /// 账号范围可能变化（账号保存 / 启停 / 新文件夹出现）：重新允许探测。
    fn on_scope_refresh(&mut self) {
        self.exhausted = false;
    }
}

/// 将 GPUI `WindowBounds` 写入偏好中的窗口尺寸与最大化标记（忽略最小化时的退化尺寸）。
pub(crate) fn capture_window_geometry(prefs: &mut AppPreferences, bounds: WindowBounds) -> bool {
    let (maximized, rect) = match bounds {
        WindowBounds::Windowed(b) => (false, b),
        WindowBounds::Maximized(b) => (true, b),
        WindowBounds::Fullscreen(b) => (prefs.window_maximized, b),
    };
    let w: f32 = rect.size.width.into();
    let h: f32 = rect.size.height.into();
    let mut changed = false;
    if prefs.window_maximized != maximized {
        prefs.window_maximized = maximized;
        changed = true;
    }
    if w.is_finite() && h.is_finite() && w >= 320.0 && h >= 240.0 {
        if prefs.window_width != Some(w) || prefs.window_height != Some(h) {
            prefs.window_width = Some(w);
            prefs.window_height = Some(h);
            changed = true;
        }
    }
    changed
}

/// 将单封会话卡片投影为完整的 [`MessageDetail`]（供回复 / 转发与卡片更多菜单复用）。
pub(crate) fn build_thread_card_detail(
    detail: &MessageDetail,
    tm: &kitemail_mail_core::ThreadMessage,
) -> MessageDetail {
    let is_anchor = tm.id == detail.id;
    let card_subject = if tm.subject.trim().is_empty() {
        detail.subject.clone()
    } else {
        tm.subject.clone()
    };
    MessageDetail {
        id: tm.id,
        account_id: detail.account_id,
        folder_id: detail.folder_id,
        folder_path: if tm.folder_path.is_empty() {
            detail.folder_path.clone()
        } else {
            tm.folder_path.clone()
        },
        uid: if tm.uid > 0 { tm.uid } else { detail.uid },
        rfc_message_id: tm.rfc_message_id.clone(),
        sender: tm.sender.clone(),
        recipients: tm.recipients.clone(),
        cc: tm.cc.clone(),
        subject: card_subject,
        date_display: tm.date_display.clone(),
        date_ts: tm.date_ts,
        body_text: tm.body_text.clone(),
        body_html: tm.body_html.clone(),
        flagged: tm.flagged,
        attachments: tm.attachments.clone(),
        thread_messages: Vec::new(),
        unsubscribe_url: if is_anchor {
            detail.unsubscribe_url.clone()
        } else {
            None
        },
        unsubscribe_one_click: is_anchor && detail.unsubscribe_one_click,
        auth_results: if is_anchor {
            detail.auth_results.clone()
        } else {
            None
        },
        sender_check: if is_anchor {
            detail.sender_check.clone()
        } else {
            None
        },
        pgp_status: if is_anchor {
            detail.pgp_status.clone()
        } else {
            None
        },
        receipt: tm.receipt.clone(),
        receipt_answer: tm.receipt_answer,
    }
}

/// 收集当前会话处于折叠态且排好序的卡片 ID 列表（供与单 WebView2 DOM 增量同步）。
pub(crate) fn sorted_thread_collapsed_ids(
    detail: &MessageDetail,
    collapsed: &HashSet<u32>,
) -> Vec<u32> {
    let mut ids: Vec<u32> = detail
        .thread_messages
        .iter()
        .map(|m| m.id)
        .filter(|id| collapsed.contains(id))
        .collect();
    ids.sort_unstable();
    ids
}

/// 计算多封会话打开时默认折叠的卡片 ID 集合：
/// - `"never"`: 全部展开；
/// - `"read"`: 折叠已读非当前、非最新的历史邮件；
/// - `"all_but_newest"`: 折叠除最新一封与当前选中封之外的全部邮件。
fn compute_default_collapsed_cards(
    detail: &MessageDetail,
    thread_newest_first: bool,
    fold_mode: &str,
) -> HashSet<u32> {
    if fold_mode == "never" || detail.thread_messages.len() < 2 {
        return HashSet::new();
    }
    let newest_id = if thread_newest_first {
        detail.thread_messages.first().map(|m| m.id)
    } else {
        detail.thread_messages.last().map(|m| m.id)
    };
    detail
        .thread_messages
        .iter()
        .filter(|m| {
            let keep_open = m.id == detail.id || Some(m.id) == newest_id;
            if keep_open {
                return false;
            }
            if fold_mode == "read" {
                !m.unread
            } else {
                true
            }
        })
        .map(|m| m.id)
        .collect()
}

/// 拆分发件人字段为 (显示名, 邮箱)：`"Marcus Chen <marcus@x>"` →
/// `("Marcus Chen", "marcus@x")`；无尖括号时整体为显示名。
pub(crate) fn split_sender(sender: &str) -> (String, String) {
    if let (Some(open), Some(close)) = (sender.find('<'), sender.rfind('>')) {
        if close > open {
            let name = sender[..open].trim().to_string();
            let email = sender[open + 1..close].trim().to_string();
            return (name, email);
        }
    }
    (sender.trim().to_string(), String::new())
}

/// 若账号配置了非空签名，则按是否需要 `-- ` 分隔符格式化后插入正文末尾（新建草稿用）。
fn append_signature_with_dashes(
    body: &str,
    signature: &str,
    is_html: bool,
    with_dashes: bool,
    format: ComposeFormat,
) -> String {
    let block = signature::signature_for(format, signature, is_html, with_dashes);
    if block.is_empty() {
        return body.to_string();
    }
    if body.is_empty() {
        format!("\n\n{block}")
    } else {
        format!("{}\n\n{block}", body.trim_end_matches('\n'))
    }
}

/// 切换写信账号时把正文里原有的旧签名块替换为新账号的签名块。
fn swap_signature_in_body(
    body: &str,
    old_sig_block: &str,
    new_sig_block: &str,
    is_reply_or_forward: bool,
    above_quote: bool,
) -> String {
    if !old_sig_block.is_empty() {
        if let Some(pos) = body.rfind(old_sig_block) {
            let before = &body[..pos];
            let after = &body[pos + old_sig_block.len()..];
            if new_sig_block.is_empty() {
                let before_trimmed = before.trim_end_matches('\n');
                let after_trimmed = after.trim_start_matches('\n');
                return match (before_trimmed.is_empty(), after_trimmed.is_empty()) {
                    (true, true) => String::new(),
                    (true, false) => format!("\n\n{after_trimmed}"),
                    (false, true) => before_trimmed.to_string(),
                    (false, false) => format!("{before_trimmed}\n\n{after_trimmed}"),
                };
            }
            return format!("{before}{new_sig_block}{after}");
        }
    }
    if new_sig_block.is_empty() {
        return body.to_string();
    }
    if body.trim().is_empty() {
        return format!("\n\n{new_sig_block}");
    }
    if is_reply_or_forward && above_quote {
        return format!("\n\n{new_sig_block}\n\n{}", body.trim_start_matches('\n'));
    }
    format!("{}\n\n{new_sig_block}", body.trim_end_matches('\n'))
}

/// 若账号配置了非空签名，则使用标准 `-- \n` 分隔符将其插入正文末尾。
#[cfg(test)]
pub(crate) fn append_signature(body: &str, signature: &str) -> String {
    append_signature_with_dashes(body, signature, false, true, ComposeFormat::Rich)
}

/// 回复/转发时按设置决定将签名置于引用正文之前或邮件最末尾。
fn insert_signature_with_quote(
    quote_block: &str,
    signature: &str,
    is_html: bool,
    above_quote: bool,
    with_dashes: bool,
    format: ComposeFormat,
) -> String {
    let block = signature::signature_for(format, signature, is_html, with_dashes);
    if block.is_empty() {
        return quote_block.to_string();
    }
    if above_quote {
        format!("\n\n{block}\n\n{}", quote_block.trim_start_matches('\n'))
    } else {
        format!("{}\n\n{block}", quote_block.trim_end_matches('\n'))
    }
}

/// 判断写信表单是否存在未保存内容（任意地址/主题/正文非空或有附件）。
pub(crate) fn has_unsaved_compose_content(
    to: &str,
    cc: &str,
    bcc: &str,
    subject: &str,
    body: &str,
    attachment_count: usize,
) -> bool {
    !to.trim().is_empty()
        || !cc.trim().is_empty()
        || !bcc.trim().is_empty()
        || !subject.trim().is_empty()
        || !body.trim().is_empty()
        || attachment_count > 0
}

/// 根据收件人输入框最后一段（最后一个逗号后）过滤匹配的已知联系人，最多返回 `max_items` 条。
pub(crate) fn filter_contact_suggestions<'a>(
    input: &str,
    contacts: &'a [KnownContact],
    max_items: usize,
) -> Vec<&'a KnownContact> {
    if max_items == 0 {
        return Vec::new();
    }
    let parts: Vec<&str> = input.split(',').collect();
    let Some(last) = parts.last() else {
        return Vec::new();
    };
    let token = last.trim().to_lowercase();
    if token.is_empty() {
        return Vec::new();
    }
    // 排除前面已输入的邮箱，避免重复建议。
    let existing: HashSet<String> = parts[..parts.len().saturating_sub(1)]
        .iter()
        .map(|p| {
            let (_, email) = split_sender(p);
            if email.is_empty() {
                p.trim().to_lowercase()
            } else {
                email.to_lowercase()
            }
        })
        .filter(|s| !s.is_empty())
        .collect();

    contacts
        .iter()
        .filter(|c| !existing.contains(&c.email.to_lowercase()))
        .filter(|c| {
            c.name.to_lowercase().contains(&token) || c.email.to_lowercase().contains(&token)
        })
        .take(max_items)
        .collect()
}

/// 将选中的联系人补全到当前收件人输入字符串末尾，并追加 `, `。
pub(crate) fn apply_contact_completion(current: &str, contact: &KnownContact) -> String {
    let formatted = if contact.name.trim().is_empty() {
        contact.email.clone()
    } else {
        format!("{} <{}>", contact.name.trim(), contact.email)
    };
    let mut parts: Vec<String> = current.split(',').map(|p| p.trim().to_string()).collect();
    if !parts.is_empty() {
        parts.pop();
    }
    parts.retain(|p| !p.is_empty());
    parts.push(formatted);
    format!("{}, ", parts.join(", "))
}

/// 计算方向键切换上一封 / 下一封邮件的目标索引。
pub(crate) fn next_adjacent_index(
    current: Option<usize>,
    len: usize,
    delta: isize,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match current {
        None => {
            if delta >= 0 {
                Some(0)
            } else {
                Some(len - 1)
            }
        }
        Some(idx) => {
            let next = idx as isize + delta;
            if next < 0 || next >= len as isize {
                None
            } else {
                Some(next as usize)
            }
        }
    }
}

/// F-2：删除 / 归档后自动推进的目标下标——优先选中同位置的后一封（原 `removed + 1`，
/// 移除后即原位），已是最后一封则选上一封；列表只剩这一封时不选。
pub(crate) fn next_index_after_removal(removed: usize, len: usize) -> Option<usize> {
    if len <= 1 {
        return None;
    }
    if removed + 1 < len {
        Some(removed + 1)
    } else {
        Some(removed - 1)
    }
}

/// 判定文件夹是否为已删除 / 废纸篓（对齐 cache.rs 的 TRASH_FOLDER_MATCH）。
pub(crate) fn is_trash_folder(name: &str, path: &str) -> bool {
    let upper = path.to_ascii_uppercase();
    name == "已删除" || upper.contains("TRASH") || upper.contains("DELETED")
}

/// 判定文件夹是否为垃圾邮件（对齐 cache.rs 的 JUNK_FOLDER_MATCH）。
pub(crate) fn is_junk_folder(name: &str, path: &str) -> bool {
    let upper = path.to_ascii_uppercase();
    name == "垃圾邮件" || upper.contains("JUNK") || upper.contains("SPAM")
}

/// 判定文件夹是否为归档（对齐 cache.rs 的 ARCHIVE_FOLDER_MATCH）。
pub(crate) fn is_archive_folder(name: &str, path: &str) -> bool {
    name == "归档" || path.to_ascii_uppercase().contains("ARCHIVE")
}

/// B-2：判定文件夹是否为回收站 / 垃圾邮件（语义对齐 cache.rs 的
/// TRASH_FOLDER_MATCH / JUNK_FOLDER_MATCH 与原版 FolderKind::Trash / Junk）。
pub(crate) fn is_trash_or_junk_folder(name: &str, path: &str) -> bool {
    is_trash_folder(name, path) || is_junk_folder(name, path)
}

/// B-6：判定文件夹是否为已发送（语义对齐 cache.rs 的 SENT_FOLDER_MATCH）。
pub(crate) fn is_sent_folder(name: &str, path: &str) -> bool {
    name == "已发送" || path.to_ascii_uppercase().contains("SENT")
}

/// 判定文件夹是否为收件箱（兼容 IMAP `INBOX` 与 Graph 显示名「收件箱」）。
pub(crate) fn is_inbox_folder(name: &str, path: &str) -> bool {
    path.eq_ignore_ascii_case("INBOX") || name.eq_ignore_ascii_case("INBOX") || name == "收件箱"
}

fn matches_configured_or_fallback(
    configured_path: Option<&str>,
    folder_name: &str,
    folder_path: &str,
    fallback: impl FnOnce(&str, &str) -> bool,
) -> bool {
    if let Some(custom) = configured_path.map(str::trim).filter(|s| !s.is_empty()) {
        if folder_path.eq_ignore_ascii_case(custom) {
            return true;
        }
    }
    fallback(folder_name, folder_path)
}

fn is_account_sent_folder(
    name: &str,
    path: &str,
    special: Option<&config::SpecialFoldersConfig>,
) -> bool {
    matches_configured_or_fallback(special.map(|s| s.sent.as_str()), name, path, is_sent_folder)
}

fn folder_matches_current_view(
    current_view: CurrentView,
    selected_folder_id: u32,
    synced_folder_id: u32,
    folder_name: &str,
    folder_path: &str,
    special: Option<&config::SpecialFoldersConfig>,
) -> bool {
    match current_view {
        CurrentView::AccountFolder => selected_folder_id == synced_folder_id,
        CurrentView::UnifiedInbox | CurrentView::Unread => {
            is_inbox_folder(folder_name, folder_path)
        }
        CurrentView::Sent => is_account_sent_folder(folder_name, folder_path, special),
        CurrentView::Trash => matches_configured_or_fallback(
            special.map(|s| s.trash.as_str()),
            folder_name,
            folder_path,
            is_trash_folder,
        ),
        CurrentView::Junk => matches_configured_or_fallback(
            special.map(|s| s.junk.as_str()),
            folder_name,
            folder_path,
            is_junk_folder,
        ),
        CurrentView::Archive => matches_configured_or_fallback(
            special.map(|s| s.archive.as_str()),
            folder_name,
            folder_path,
            is_archive_folder,
        ),
        CurrentView::Starred | CurrentView::Snoozed | CurrentView::Drafts => false,
    }
}

/// 收集折叠会话中同文件夹内的其它未读成员 `(id, uid, folder_path)`，
/// 供点击/快捷键将整组收件箱代表行标为已读时一并同步。
fn collect_same_folder_unread_thread_targets(detail: &MessageDetail) -> Vec<(u32, u32, String)> {
    if detail.folder_path.is_empty() {
        return Vec::new();
    }
    detail
        .thread_messages
        .iter()
        .filter(|tm| {
            tm.id != detail.id
                && tm.unread
                && tm.folder_path.eq_ignore_ascii_case(&detail.folder_path)
        })
        .map(|tm| (tm.id, tm.uid, tm.folder_path.clone()))
        .collect()
}

/// 在列表页中定位当前选中详情对应的行下标；若停留在折叠会话的旧卡片上，
/// 则回退到所属折叠会话的代表行。
fn resolve_selected_list_index(
    items: &[MessageSummary],
    selected: &MessageDetail,
    collapsed_head_pred: impl Fn(u32) -> bool,
) -> Option<usize> {
    items.iter().position(|m| m.id == selected.id).or_else(|| {
        items.iter().position(|m| {
            collapsed_head_pred(m.id) && selected.thread_messages.iter().any(|tm| tm.id == m.id)
        })
    })
}

/// F-1：单键快捷键动作的共用守卫（纯函数，便于单测）。
///
/// 条件对齐 `DeleteSelectedMessage` 的既有守卫（Mail 阅读态 + 无浮层 +
/// 非文本输入聚焦），并额外要求单键开关开启。Ctrl 组合键动作不走此守卫
/// （不受单键偏好控制）。
fn single_key_guard_allows(
    active_modal: ActiveModal,
    main_view: MainContentView,
    right_mode: RightPaneMode,
    text_input_focused: bool,
    single_key_enabled: bool,
) -> bool {
    active_modal == ActiveModal::None
        && main_view == MainContentView::Mail
        && right_mode == RightPaneMode::Reader
        && !text_input_focused
        && single_key_enabled
}

pub(crate) fn compute_overlay_webview_clearance(
    ui_text_scale_percent: u32,
    bottom_status_visible: bool,
    has_send: bool,
    toast_has_detail: &[bool],
) -> f32 {
    if !has_send && toast_has_detail.is_empty() {
        return 0.0;
    }
    let scale = config::clamp_ui_text_scale(ui_text_scale_percent) as f32 / 100.0;
    let bottom_offset = if bottom_status_visible { 36.0 } else { 14.0 };
    let send_h = if has_send { 82.0 * scale } else { 0.0 };
    let toast_h: f32 = toast_has_detail
        .iter()
        .map(|&has_detail| {
            if has_detail {
                72.0 * scale
            } else {
                52.0 * scale
            }
        })
        .sum();
    let count = toast_has_detail.len() + usize::from(has_send);
    let gaps = if count > 1 {
        6.0 * (count - 1) as f32
    } else {
        0.0
    };
    bottom_offset + send_h + toast_h + gaps + 8.0
}

pub(crate) fn build_send_toast_model(
    pending_sends: &[PendingSend],
    outbox_by_account: &BTreeMap<u32, Vec<OutboxItem>>,
    demo_mode: bool,
) -> Option<SendToastViewModel> {
    let primary = pending_sends
        .iter()
        .find(|p| p.enqueue_failed.is_some())
        .or_else(|| {
            pending_sends
                .iter()
                .rev()
                .find(|p| p.scheduled_at.is_none())
        })?;
    let stage = if let Some(ref msg) = primary.enqueue_failed {
        SendToastStage::EnqueueFailedNeedsRecovery {
            message: msg.clone(),
        }
    } else if primary.undo_requested {
        SendToastStage::Undoing
    } else if primary.sending_now {
        SendToastStage::SendingNow
    } else if let Some(deadline) = primary.deadline_utc_secs {
        if primary.outbox_id.is_some() || demo_mode {
            SendToastStage::Countdown {
                deadline_utc_secs: deadline,
                total_delay_secs: primary.total_delay_secs,
            }
        } else {
            SendToastStage::Saving { cancellable: true }
        }
    } else {
        SendToastStage::Saving { cancellable: true }
    };

    let mut extra_waiting_count = 0usize;
    let mut first_extra_target = None;
    for other in pending_sends {
        if other.token == primary.token {
            continue;
        }
        extra_waiting_count += 1;
        if first_extra_target.is_none() {
            if let Some(oid) = other.outbox_id {
                first_extra_target = Some((other.account_id, oid));
            }
        }
    }
    for (&acc_id, items) in outbox_by_account {
        for item in items {
            let is_primary = primary.account_id == acc_id && primary.outbox_id == Some(item.id);
            let in_pending = pending_sends
                .iter()
                .any(|p| p.account_id == acc_id && p.outbox_id == Some(item.id));
            if !is_primary
                && !in_pending
                && matches!(
                    item.status,
                    kitemail_mail_core::OutboxStatus::Queued
                        | kitemail_mail_core::OutboxStatus::Sending
                )
            {
                extra_waiting_count += 1;
                if first_extra_target.is_none() {
                    first_extra_target = Some((acc_id, item.id));
                }
            }
        }
    }

    Some(SendToastViewModel {
        token: primary.token,
        account_id: primary.account_id,
        outbox_id: primary.outbox_id,
        subject: SharedString::from(primary.draft.subject.clone()),
        stage,
        extra_waiting_count,
        first_extra_target,
    })
}

/// B-2：演示模式合成 .eml 内容（信头 + 正文；非严格 RFC，仅用于演示导出链路）。
pub(crate) fn compose_demo_eml(detail: &MessageDetail) -> Vec<u8> {
    let eml = format!(
        "From: {}\r\nTo: {}\r\nSubject: {}\r\nDate: {}\r\nMessage-ID: {}\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\n{}",
        detail.sender,
        detail.recipients,
        detail.subject,
        detail.date_display,
        detail.rfc_message_id,
        detail.body_text,
    );
    eml.into_bytes()
}

/// 智能文件夹绑定账号的解析结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SmartAccountScope {
    /// 未绑定账号：搜索全部已启用账号。
    All,
    /// 绑定到某个启用中的账号（账号 ID）。
    Account(u32),
    /// 绑定的账号不存在或已停用：进入搜索前需提示用户重新绑定，
    /// 绝不回退为全部账号。
    Missing,
}

/// 将智能文件夹保存的绑定账号邮箱解析为当前账号列表中的作用域。
///
/// 邮箱比较大小写不敏感；只接受 `enabled == true` 的账号。
/// `account_email` 为空（未绑定）时返回 `All`。
pub(crate) fn resolve_smart_folder_account(
    account_email: &str,
    accounts: &[AccountConfig],
) -> SmartAccountScope {
    let email = account_email.trim();
    if email.is_empty() {
        return SmartAccountScope::All;
    }
    accounts
        .iter()
        .find(|acc| acc.enabled && acc.email.trim().eq_ignore_ascii_case(email))
        .map(|acc| SmartAccountScope::Account(acc.id))
        .unwrap_or(SmartAccountScope::Missing)
}

/// 按智能文件夹已保存的图标键返回侧栏图标（对应设置页 `SMART_ICON_OPTIONS`）。
///
/// 未知键（包括空串）统一回退为 `FolderSearch`。
pub(crate) fn smart_folder_icon(key: &str) -> gpui_kit::assets::IconName {
    use gpui_kit::assets::IconName;
    match key.trim() {
        "star" => IconName::Star,
        "inbox" => IconName::Inbox,
        "tag" => IconName::Tag,
        "filter" => IconName::ListFilter,
        _ => IconName::FolderSearch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- 审计第 6 项：按账号轮询周期 ----

    fn poll_account(id: u32, interval_minutes: Option<u32>) -> PollAccount {
        PollAccount {
            id,
            interval_minutes,
        }
    }

    /// `Some(正数)` 覆盖全局：账号 1 每 5 分钟，账号 2 继承全局 60 分钟。
    #[test]
    fn poll_due_honours_account_override() {
        let accounts = [
            poll_account(
                1,
                effective_poll_minutes(
                    &AccountConfig {
                        id: 1,
                        sync_interval_minutes: Some(5),
                        ..Default::default()
                    },
                    60,
                ),
            ),
            poll_account(
                2,
                effective_poll_minutes(
                    &AccountConfig {
                        id: 2,
                        sync_interval_minutes: None,
                        ..Default::default()
                    },
                    60,
                ),
            ),
        ];
        assert_eq!(accounts[0].interval_minutes, Some(5));
        assert_eq!(accounts[1].interval_minutes, Some(60));

        let t0 = Instant::now();
        let mut last = HashMap::new();
        last.insert(1u32, t0);
        last.insert(2u32, t0);

        // 6 分钟后只有 5 分钟周期的账号到期。
        assert_eq!(
            due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(360)),
            vec![1]
        );
        // 60 分钟后两个都到期。
        assert_eq!(
            due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(3600)),
            vec![1, 2]
        );
    }

    /// `Some(0)` 停止该账号的定时轮询；全局 0（仅手动）时继承者也不轮询。
    #[test]
    fn poll_due_stops_at_zero_and_manual_global() {
        let stopped = effective_poll_minutes(
            &AccountConfig {
                id: 1,
                sync_interval_minutes: Some(0),
                ..Default::default()
            },
            5,
        );
        assert_eq!(stopped, None);
        let inherited_manual = effective_poll_minutes(
            &AccountConfig {
                id: 2,
                sync_interval_minutes: None,
                ..Default::default()
            },
            0,
        );
        assert_eq!(inherited_manual, None);

        let accounts = [poll_account(1, stopped), poll_account(2, inherited_manual)];
        let t0 = Instant::now();
        // 没有同步记录也不再自动入列：只手动同步的账号不该被定时器叫醒。
        assert!(due_poll_accounts(&accounts, &HashMap::new(), t0).is_empty());
        assert!(
            due_poll_accounts(&accounts, &HashMap::new(), t0 + Duration::from_secs(86_400))
                .is_empty()
        );
    }

    /// 全局手动时不轮询，但账号级 `Some(正数)` 仍按自己的周期覆盖全局。
    #[test]
    fn poll_override_beats_manual_global() {
        let minutes = effective_poll_minutes(
            &AccountConfig {
                id: 3,
                sync_interval_minutes: Some(15),
                ..Default::default()
            },
            0,
        );
        assert_eq!(minutes, Some(15));
    }

    /// 禁用 / 删除的账号不进到期表；编辑过的账号从当前时刻重新起算。
    #[test]
    fn poll_schedule_drops_disabled_and_recomputes_edited() {
        let t0 = Instant::now();
        let mut prev = HashMap::new();
        prev.insert(1u32, t0);
        prev.insert(2u32, t0);
        prev.insert(3u32, t0);

        let before = [
            AccountConfig {
                id: 1,
                sync_interval_minutes: Some(30),
                ..Default::default()
            },
            AccountConfig {
                id: 2,
                sync_interval_minutes: None,
                enabled: false,
                ..Default::default()
            },
            AccountConfig {
                id: 3,
                sync_interval_minutes: None,
                ..Default::default()
            },
        ];
        // 1 改成每 5 分钟；2 被停用；3 保持不变；4 是新增账号。
        let after = [
            AccountConfig {
                id: 1,
                sync_interval_minutes: Some(5),
                ..Default::default()
            },
            AccountConfig {
                id: 2,
                enabled: false,
                ..Default::default()
            },
            AccountConfig {
                id: 3,
                sync_interval_minutes: None,
                ..Default::default()
            },
            AccountConfig {
                id: 4,
                ..Default::default()
            },
        ];
        let now = t0 + Duration::from_secs(60);
        let next = refresh_poll_schedule(&after, &before, &prev, now);
        assert!(!next.contains_key(&2), "停用账号不进到期表");
        assert_eq!(next.get(&1), Some(&now), "改过周期后重新起算");
        assert_eq!(next.get(&3), Some(&t0), "未变的账号沿用原记录");
        assert_eq!(next.get(&4), Some(&now), "新账号从此刻起算");

        // 停用账号对应的旧记录也一并清掉。
        assert_eq!(next.len(), 3);
    }

    /// 推送与定时同时到达：推送同步完成后本轮完成时间被刷新，定时器不再补一次。
    #[test]
    fn poll_tick_skips_account_synced_by_push() {
        let t0 = Instant::now();
        let accounts = [poll_account(1, Some(5))];
        let mut last = HashMap::new();
        last.insert(1u32, t0);
        // 5 分钟到点前，推送已经完成一次同步（`AccountSyncFinished` 刷新了时刻）。
        let pushed_at = t0 + Duration::from_secs(120);
        last.insert(1u32, pushed_at);
        assert!(due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(300)).is_empty());
        // 推送那次之后满一个周期才轮到定时轮询。
        assert_eq!(
            due_poll_accounts(&accounts, &last, pushed_at + Duration::from_secs(300)),
            vec![1]
        );
    }

    /// 两个账号不同频率：各自按时钟到期，互不牵连。
    #[test]
    fn poll_due_two_accounts_keep_their_own_clock() {
        let accounts = [poll_account(1, Some(1)), poll_account(2, Some(30))];
        let t0 = Instant::now();
        let mut last = HashMap::new();
        last.insert(1u32, t0);
        last.insert(2u32, t0);
        assert_eq!(
            due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(60)),
            vec![1]
        );
        assert_eq!(
            due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(120)),
            vec![1]
        );
        assert_eq!(
            due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(1800)),
            vec![1, 2]
        );
    }

    /// 同一条判定走账号配置入口：覆盖值、全局间隔与停用状态一起生效。
    #[test]
    fn poll_due_from_account_configs() {
        let accounts = [
            AccountConfig {
                id: 1,
                sync_interval_minutes: Some(1),
                ..Default::default()
            },
            AccountConfig {
                id: 2,
                sync_interval_minutes: Some(30),
                ..Default::default()
            },
            AccountConfig {
                id: 3,
                sync_interval_minutes: Some(1),
                enabled: false,
                ..Default::default()
            },
            AccountConfig {
                id: 4,
                sync_interval_minutes: Some(0),
                ..Default::default()
            },
        ];
        let t0 = Instant::now();
        let mut last = HashMap::new();
        for id in [1u32, 2, 3, 4] {
            last.insert(id, t0);
        }
        // 停用（3）与仅手动（4）都不入列；1 分钟周期的 1 先到期。
        assert_eq!(
            poll_due_accounts(&accounts, 5, &last, t0 + Duration::from_secs(60)),
            vec![1]
        );
        assert_eq!(
            poll_due_accounts(&accounts, 5, &last, t0 + Duration::from_secs(1800)),
            vec![1, 2]
        );
    }

    // ---- WP-10-3 正文格式与语法插入 ----

    /// 有选区时包裹选区，无选区时用占位文案。
    #[test]
    fn compose_markup_wraps_selection_or_uses_placeholder() {
        assert_eq!(ComposeMarkup::Bold.wrap("重点"), "**重点**");
        assert_eq!(ComposeMarkup::Bold.wrap(""), "**粗体**");
        assert_eq!(ComposeMarkup::Italic.wrap("斜"), "*斜*");
        assert_eq!(ComposeMarkup::Strike.wrap("删"), "~~删~~");
        assert_eq!(ComposeMarkup::InlineCode.wrap("a=1"), "`a=1`");
        assert_eq!(ComposeMarkup::Link.wrap("官网"), "[官网](https://)");
        assert_eq!(ComposeMarkup::CodeBlock.wrap("x=1"), "```\nx=1\n```");
    }

    /// 列表 / 引用按行加前缀，空行原样保留；有序列表逐行递增编号。
    #[test]
    fn compose_markup_prefixes_lines() {
        assert_eq!(ComposeMarkup::BulletList.wrap("a\nb"), "- a\n- b");
        assert_eq!(
            ComposeMarkup::Quote.wrap("一句\n\n两句"),
            "> 一句\n\n> 两句"
        );
        assert_eq!(ComposeMarkup::NumberedList.wrap("甲\n乙"), "1. 甲\n2. 乙");
    }

    /// 源码与纯文本模式直接编辑正文，格式化工具只显示在富文本模式。
    #[test]
    fn only_rich_offers_the_toolbar() {
        assert!(ComposeFormat::Rich.has_format_toolbar());
        assert!(!ComposeFormat::Markdown.has_format_toolbar());
        assert!(!ComposeFormat::Html.has_format_toolbar());
        assert!(!ComposeFormat::Plain.has_format_toolbar());
    }

    /// 格式标识的存入 / 读回是可逆的，未知值退回默认格式。
    #[test]
    fn compose_format_round_trips_through_storage_string() {
        for format in ComposeFormat::ALL {
            assert_eq!(ComposeFormat::from_str_lossy(format.as_str()), format);
        }
        assert_eq!(ComposeFormat::from_str_lossy(""), ComposeFormat::Rich);
        assert_eq!(ComposeFormat::from_str_lossy("md"), ComposeFormat::Markdown);
    }

    // ---- WP-10-1 收件人胶囊 ----

    /// 裸地址、`Name <addr>` 与半成品显示名三种输入的解析结果。
    #[test]
    fn recipient_pill_parses_addresses_and_display_names() {
        let bare = RecipientPill::parse("marcus@studio.dev").expect("裸地址应解析成功");
        assert_eq!(bare.label, "marcus@studio.dev");
        assert_eq!(bare.address, "marcus@studio.dev");
        assert!(bare.valid);

        let named =
            RecipientPill::parse(" 张三 <zhang@exmail.qq.com> ").expect("带显示名应解析成功");
        assert_eq!(named.label, "张三");
        assert_eq!(named.address, "zhang@exmail.qq.com");
        assert!(named.valid);
        assert_eq!(named.to_field_text(), "张三 <zhang@exmail.qq.com>");

        // 只写显示名：成胶囊但标红（valid = false），提示用户补全地址。
        let half = RecipientPill::parse("李四").expect("显示名也应成胶囊");
        assert!(!half.valid);
        assert_eq!(half.label, "李四");
        assert_eq!(half.address, "李四");

        assert!(RecipientPill::parse("   ").is_none());
    }

    /// 邮箱格式校验的边界值。
    #[test]
    fn looks_like_address_rejects_malformed_input() {
        assert!(looks_like_address("a@b.co"));
        assert!(looks_like_address("first.last+tag@mail.example.com"));
        assert!(!looks_like_address(""));
        assert!(!looks_like_address("张三"));
        assert!(!looks_like_address("no-at-sign.com"));
        assert!(!looks_like_address("a@b")); // 域名无点
        assert!(!looks_like_address("a@.com")); // 域名以点开头
        assert!(!looks_like_address("a@b.")); // 域名以点结尾
        assert!(!looks_like_address("@b.com")); // 本地段为空
        assert!(!looks_like_address("a b@c.com")); // 含空格
        assert!(!looks_like_address("a@b@c.com")); // 多个 @ 时域名段仍可解析，但本地段含 @
    }

    /// WP-10-2：From 身份文本的三种形态（有名字、只有地址、名字为空）。
    #[test]
    fn format_identity_covers_name_and_address_combinations() {
        assert_eq!(
            format_identity("Marcus Chen", "marcus@studio.dev"),
            "Marcus Chen <marcus@studio.dev>"
        );
        assert_eq!(
            format_identity("", "marcus@studio.dev"),
            "marcus@studio.dev"
        );
        assert_eq!(
            format_identity("  Marcus  ", "  marcus@studio.dev  "),
            "Marcus <marcus@studio.dev>"
        );
        // 地址为空时退化为只显示名字（账号未配置完的中间态）。
        assert_eq!(format_identity("Marcus", ""), "Marcus");
    }

    /// WP-10-2：Reply-To 允许逗号分隔多个地址，非法项必须被识别出来。
    #[test]
    fn reply_to_parts_validate_like_recipients() {
        let valid = |raw: &str| -> bool {
            split_recipient_parts(raw)
                .into_iter()
                .filter(|p| !p.trim().is_empty())
                .all(|p| RecipientPill::parse(p.trim()).is_some_and(|pill| pill.valid))
        };
        assert!(valid("reply@example.com"));
        assert!(valid("Support <support@example.com>, ops@example.com"));
        assert!(!valid("not-an-address"));
        assert!(!valid("ok@example.com, broken@"));
    }

    /// 逗号 / 分号切分：`<>` 内的分隔符不算分隔符，全角符号同样识别。
    #[test]
    fn split_recipient_parts_respects_angle_brackets() {
        assert_eq!(
            split_recipient_parts("a@x.com, b@y.com"),
            vec!["a@x.com", " b@y.com"]
        );
        // `<>` 内的分隔符不切分（地址本身含逗号的极端情形）。
        assert_eq!(
            split_recipient_parts("Name <a,b@x.com>, k@y.com"),
            vec!["Name <a,b@x.com>", " k@y.com"]
        );
        // 尖括号外的逗号一律视为分隔符：未加引号的显示名 `Doe, John` 无法与
        // 分隔符区分（RFC 5322 要求用 `"Doe, John" <..>`），按分隔符处理。
        assert_eq!(
            split_recipient_parts("Doe, John <j@x.com>"),
            vec!["Doe", " John <j@x.com>"]
        );
        assert_eq!(
            split_recipient_parts("a@x.com；b@y.com，c@z.com"),
            vec!["a@x.com", "b@y.com", "c@z.com"]
        );
        // 末尾分隔符切出一个空段，由调用方按空白丢弃。
        assert_eq!(split_recipient_parts("a@x.com,"), vec!["a@x.com", ""]);
    }

    /// 胶囊「移到下一个字段」按 To -> Cc -> Bcc -> To 循环。
    #[test]
    fn compose_address_field_cycles_forward() {
        assert_eq!(ComposeAddressField::To.next(), ComposeAddressField::Cc);
        assert_eq!(ComposeAddressField::Cc.next(), ComposeAddressField::Bcc);
        assert_eq!(ComposeAddressField::Bcc.next(), ComposeAddressField::To);
        assert_eq!(ComposeAddressField::To.index(), 0);
        assert_eq!(ComposeAddressField::Bcc.index(), 2);
    }

    #[test]
    fn split_sender_parses_display_name_and_email() {
        let (name, email) = split_sender("Marcus Chen <marcus@studio.dev>");
        assert_eq!(name, "Marcus Chen");
        assert_eq!(email, "marcus@studio.dev");
        let (name, email) = split_sender("marcus@studio.dev");
        assert_eq!(name, "marcus@studio.dev");
        assert_eq!(email, "");
        let (name, email) = split_sender(" 张三 <zhang@exmail.qq.com> ");
        assert_eq!(name, "张三");
        assert_eq!(email, "zhang@exmail.qq.com");
    }

    #[test]
    fn unified_inbox_constant_stays_zero() {
        assert_eq!(UNIFIED_INBOX_FOLDER_ID, 0);
    }

    /// 阶段 3：last_view 字符串 ↔ 统一视图映射（未知值回落 None）。
    #[test]
    fn last_view_strings_map_back_to_views() {
        assert_eq!(
            HylkiApp::current_view_from_last(Some("unified")),
            Some(CurrentView::UnifiedInbox)
        );
        assert_eq!(
            HylkiApp::current_view_from_last(Some("unread")),
            Some(CurrentView::Unread)
        );
        assert_eq!(
            HylkiApp::current_view_from_last(Some("starred")),
            Some(CurrentView::Starred)
        );
        assert_eq!(
            HylkiApp::current_view_from_last(Some("sent")),
            Some(CurrentView::Sent)
        );
        assert_eq!(
            HylkiApp::current_view_from_last(Some("drafts")),
            Some(CurrentView::Drafts)
        );
        assert_eq!(
            HylkiApp::current_view_from_last(Some("archive")),
            Some(CurrentView::Archive)
        );
        assert_eq!(HylkiApp::current_view_from_last(Some("bogus")), None);
        assert_eq!(HylkiApp::current_view_from_last(None), None);
    }

    #[test]
    fn detect_new_unread_skips_initial_load_and_reports_subsequent_growth() {
        let mut baseline = BTreeMap::new();
        // 首次启动加载缓存或初始同步：只记录基线，不触发新邮件通知。
        assert_eq!(detect_new_unread(&mut baseline, 1, 10), 0);
        // 未读数不变：不触发通知。
        assert_eq!(detect_new_unread(&mut baseline, 1, 10), 0);
        // 后台同步新增 3 封未读：返回增量 3。
        assert_eq!(detect_new_unread(&mut baseline, 1, 13), 3);
        // 用户阅读后未读下降：更新基线且不触发通知。
        assert_eq!(detect_new_unread(&mut baseline, 1, 8), 0);
        // 再次收到 1 封新邮件：基于最新基线 8 返回 1。
        assert_eq!(detect_new_unread(&mut baseline, 1, 9), 1);
    }

    /// 发信提示音只认 worker 确认投递成功这一终态：撤销、仅落盘排队、投递
    /// 失败与已发副本保存失败都不发声（后者与成功事件紧邻，会重复响）。
    #[test]
    fn send_sound_fires_only_for_confirmed_delivery() {
        assert!(is_delivery_confirmed(&WorkerEvent::DraftSent {
            account_id: 1,
            outbox_id: 2,
            subject: "周报".to_string(),
        }));
        assert!(!is_delivery_confirmed(&WorkerEvent::OutboxEnqueued {
            token: 1,
            account_id: 1,
            outbox_id: 2,
            send_at: Some(0),
            scheduled: false,
        }));
        assert!(!is_delivery_confirmed(&WorkerEvent::OutboxUndoResult {
            token: 1,
            account_id: 1,
            outbox_id: 2,
            result: Ok(UndoOutboxOutcome::NotFound),
        }));
        assert!(!is_delivery_confirmed(&WorkerEvent::OutboxDeliveryFailed {
            account_id: 1,
            outbox_id: 2,
            status: kitemail_mail_core::OutboxStatus::Failed,
            subject: "周报".to_string(),
            message: "SMTP 拒绝".to_string(),
        }));
        assert!(!is_delivery_confirmed(&WorkerEvent::SentCopySaveFailed {
            account_id: 1,
            outbox_id: 2,
            subject: "周报".to_string(),
            message: "APPEND 失败".to_string(),
        }));
    }

    /// 任务四：统一视图历史可用性只统计 `enabled && in_unified` 账号的 INBOX，
    /// 与列表、未读数、分页拉取同范围（对齐 worker 端 unified_account_ids）。
    #[test]
    fn unified_view_has_more_remote_filters_account_scope() {
        let acc_a = AccountConfig {
            id: 1,
            email: "a@qq.com".into(),
            ..Default::default()
        };
        let mut acc_b = AccountConfig {
            id: 2,
            email: "b@qq.com".into(),
            ..Default::default()
        };
        acc_b.in_unified = false;
        let mut acc_c = AccountConfig {
            id: 3,
            email: "c@qq.com".into(),
            ..Default::default()
        };
        acc_c.enabled = false;
        let accounts = vec![acc_a.clone(), acc_b.clone(), acc_c];

        let folder = |id: u32, account_id: u32, more: bool| FolderSummary {
            id,
            account_id,
            name: "收件箱".into(),
            path: "INBOX".into(),
            unread_count: 0,
            total_count: 10,
            has_more_remote: more,
        };
        let mut folders_by_account = BTreeMap::new();
        folders_by_account.insert(1u32, vec![folder(11, 1, false)]);
        folders_by_account.insert(2u32, vec![folder(22, 2, true)]);
        folders_by_account.insert(3u32, vec![folder(33, 3, true)]);

        // 退出统一视图（B）与停用（C）账号的历史不计入统一视图可用性。
        assert!(!unified_view_has_more_remote(
            &accounts,
            &folders_by_account
        ));
        assert!(!account_in_unified_scope(&accounts, 2));
        assert!(!account_in_unified_scope(&accounts, 3));

        folders_by_account.insert(1u32, vec![folder(11, 1, true)]);
        assert!(unified_view_has_more_remote(&accounts, &folders_by_account));

        // 未知账号（本地列表中不存在）按范围外处理。
        assert!(!account_in_unified_scope(&accounts, 99));
    }

    /// 任务四：批次完成事件驱动的排队节制——同一索引任务最多一个在途批次，
    /// 批次按完成事件逐个排队（事件驱动而非循环连发）。
    #[test]
    fn backfill_drive_state_queues_one_batch_at_a_time() {
        let mut state = BackfillDriveState::default();
        let mut queued = 0usize;
        let drive = |state: &mut BackfillDriveState, queued: &mut usize| {
            if state.should_queue() {
                state.on_batch_queued();
                *queued += 1;
            }
        };

        // 首屏就绪：排第 1 批；在途期间任何再次驱动（FoldersLoaded / 页面刷新）都不排队。
        drive(&mut state, &mut queued);
        drive(&mut state, &mut queued);
        assert_eq!(queued, 1);

        // 批次完成（仍有候选）：清除在途并续排下一批——每个完成事件至多排队一次，
        // 单队列顺序消费保证前台读写信、搜索请求可在批次之间插队。
        state.on_batch_done(true);
        drive(&mut state, &mut queued);
        assert_eq!(queued, 2);
        assert!(state.in_flight);
        drive(&mut state, &mut queued);
        assert_eq!(queued, 2);

        // worker 回无待索引目标：本轮结束，空闲也不再排队。
        state.on_batch_done(false);
        assert!(!state.should_queue());
        drive(&mut state, &mut queued);
        assert_eq!(queued, 2);

        // 账号范围变化（保存 / 启停 / 新文件夹）重新允许探测。
        state.on_scope_refresh();
        drive(&mut state, &mut queued);
        assert_eq!(queued, 3);
        assert!(state.in_flight);
    }

    #[test]
    fn capture_window_geometry_updates_windowed_and_maximized_states() {
        use gpui_kit::{size, Bounds};
        let mut prefs = AppPreferences::default();

        let b1 = Bounds::new(point(px(10.0), px(20.0)), size(px(1400.0), px(860.0)));
        assert!(capture_window_geometry(
            &mut prefs,
            WindowBounds::Windowed(b1)
        ));
        assert_eq!(prefs.window_width, Some(1400.0));
        assert_eq!(prefs.window_height, Some(860.0));
        assert!(!prefs.window_maximized);

        // 相同尺寸再次保存应返回 false。
        assert!(!capture_window_geometry(
            &mut prefs,
            WindowBounds::Windowed(b1)
        ));

        // 最大化状态：更新 window_maximized 且保留 restore bounds。
        assert!(capture_window_geometry(
            &mut prefs,
            WindowBounds::Maximized(b1)
        ));
        assert!(prefs.window_maximized);
        assert_eq!(prefs.window_width, Some(1400.0));
        assert_eq!(prefs.window_height, Some(860.0));

        // 最小化退化尺寸 (0x0) 不应覆盖已记录的有效宽高。
        let degenerate = Bounds::new(point(px(0.0), px(0.0)), size(px(0.0), px(0.0)));
        assert!(!capture_window_geometry(
            &mut prefs,
            WindowBounds::Maximized(degenerate)
        ));
        assert_eq!(prefs.window_width, Some(1400.0));
        assert_eq!(prefs.window_height, Some(860.0));
    }

    #[test]
    fn compute_default_collapsed_cards_keeps_newest_and_current_expanded() {
        let make_tm = |id: u32, unread: bool| kitemail_mail_core::ThreadMessage {
            id,
            rfc_message_id: format!("<{id}@test>"),
            subject: "Test".to_string(),
            sender: "a@test".to_string(),
            recipients: "b@test".to_string(),
            cc: String::new(),
            date_display: "10:00".to_string(),
            date_ts: 0,
            unread,
            body_text: "body".to_string(),
            body_html: None,
            body_loaded: true,
            flagged: false,
            attachments: Vec::new(),
            uid: id,
            folder_path: "INBOX".to_string(),
            receipt: None,
            receipt_answer: None,
        };
        let detail = MessageDetail {
            id: 2,
            account_id: 1,
            folder_id: 1,
            folder_path: "INBOX".to_string(),
            uid: 2,
            rfc_message_id: "<2@test>".to_string(),
            sender: "a@test".to_string(),
            recipients: "b@test".to_string(),
            cc: String::new(),
            subject: "Test".to_string(),
            date_display: "10:00".to_string(),
            date_ts: 0,
            body_text: "body".to_string(),
            body_html: None,
            flagged: false,
            attachments: Vec::new(),
            // 降序：4 最新，3 未读，2 当前，1 已读最早。
            thread_messages: vec![
                make_tm(4, false),
                make_tm(3, true),
                make_tm(2, false),
                make_tm(1, false),
            ],
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            receipt: None,
            receipt_answer: None,
            sender_check: None,
            pgp_status: None,
        };

        let folded_all = compute_default_collapsed_cards(&detail, true, "all_but_newest");
        assert!(folded_all.contains(&1));
        assert!(folded_all.contains(&3));
        assert!(!folded_all.contains(&2));
        assert!(!folded_all.contains(&4));

        // 仅折叠已读模式应保留未读邮件 #3 展开。
        let folded_read = compute_default_collapsed_cards(&detail, true, "read");
        assert!(folded_read.contains(&1));
        assert!(!folded_read.contains(&3));
        assert!(!folded_read.contains(&2));
        assert!(!folded_read.contains(&4));

        let unfolded = compute_default_collapsed_cards(&detail, true, "never");
        assert!(unfolded.is_empty());
    }

    #[test]
    fn append_signature_inserts_standard_separator() {
        assert_eq!(append_signature("hello", ""), "hello");
        assert_eq!(append_signature("hello", "   \n "), "hello");
        assert_eq!(
            append_signature("", "张三\n研发部"),
            "\n\n-- \n张三\n研发部"
        );
        assert_eq!(
            append_signature("\n\n--- 原始邮件 ---\n正文\n", "Best,\nAlice  "),
            "\n\n--- 原始邮件 ---\n正文\n\n-- \nBest,\nAlice"
        );
        assert_eq!(
            append_signature_with_dashes("", "Alice", false, false, ComposeFormat::Rich),
            "\n\nAlice"
        );
        let above = insert_signature_with_quote(
            "\n\n--- 引用 ---\n原文",
            "Alice",
            false,
            true,
            true,
            ComposeFormat::Rich,
        );
        assert!(above.starts_with("\n\n-- \nAlice\n\n--- 引用 ---"));
        let below = insert_signature_with_quote(
            "\n\n--- 引用 ---\n原文",
            "Alice",
            false,
            false,
            false,
            ComposeFormat::Rich,
        );
        assert!(below.ends_with("--- 引用 ---\n原文\n\nAlice"));
    }

    /// HTML 签名在 HTML 正文里保留真实标签；在富文本 / 纯文本正文里先转成
    /// 对应表示，不能把标签当文字发出去。
    #[test]
    fn html_signature_follows_the_body_format() {
        assert_eq!(
            append_signature_with_dashes(
                "<p>hi</p>",
                "<p><b>Ada</b></p>",
                true,
                true,
                ComposeFormat::Html,
            ),
            "<p>hi</p>\n\n<div class=\"kitemail-sig\"><br>-- <br><p><b>Ada</b></p></div>"
        );

        let rich =
            append_signature_with_dashes("", "<p><b>Ada</b></p>", true, true, ComposeFormat::Rich);
        assert!(rich.contains("**Ada**"), "{rich}");
        assert!(!rich.contains("<p>"), "{rich}");

        let plain = append_signature_with_dashes(
            "",
            "<p><b>Ada</b></p>",
            true,
            false,
            ComposeFormat::Plain,
        );
        assert_eq!(plain.trim(), "Ada");
    }

    #[test]
    fn has_unsaved_compose_content_detects_any_non_empty_field_or_attachment() {
        assert!(!has_unsaved_compose_content("", " ", "", "\n", "  ", 0));
        assert!(has_unsaved_compose_content("a@b.com", "", "", "", "", 0));
        assert!(has_unsaved_compose_content("", "", "", "主题", "", 0));
        assert!(has_unsaved_compose_content("", "", "", "", "正文", 0));
        assert!(has_unsaved_compose_content("", "", "", "", "", 1));
    }

    #[test]
    fn contact_autocomplete_filters_limits_dedupes_and_applies() {
        let contacts = vec![
            KnownContact {
                name: "林晓明".to_string(),
                email: "xiaoming@example.com".to_string(),
                message_count: 10,
                ..KnownContact::default()
            },
            KnownContact {
                name: "陈思远".to_string(),
                email: "siyuan@example.org".to_string(),
                message_count: 8,
                ..KnownContact::default()
            },
            KnownContact {
                name: String::new(),
                email: "alice@example.com".to_string(),
                message_count: 6,
                ..KnownContact::default()
            },
            KnownContact {
                name: "Bob".to_string(),
                email: "bob@example.com".to_string(),
                message_count: 5,
                ..KnownContact::default()
            },
            KnownContact {
                name: "Carol".to_string(),
                email: "carol@example.com".to_string(),
                message_count: 4,
                ..KnownContact::default()
            },
            KnownContact {
                name: "Dave".to_string(),
                email: "dave@example.com".to_string(),
                message_count: 3,
                ..KnownContact::default()
            },
            KnownContact {
                name: "Eve".to_string(),
                email: "eve@example.com".to_string(),
                message_count: 2,
                ..KnownContact::default()
            },
        ];

        // 空输入不弹建议
        assert!(filter_contact_suggestions("", &contacts, 5).is_empty());
        assert!(filter_contact_suggestions("xiaoming@example.com, ", &contacts, 5).is_empty());

        // 最多返回 5 条
        let many = filter_contact_suggestions("example", &contacts, 5);
        assert_eq!(many.len(), 5);

        // 排除前面已经填过的联系人
        let after_first =
            filter_contact_suggestions("林晓明 <xiaoming@example.com>, xiao", &contacts, 5);
        assert!(after_first.is_empty());

        // 中文姓名匹配 + 补全追加逗号
        let matched = filter_contact_suggestions("思远", &contacts, 5);
        assert_eq!(matched.len(), 1);
        assert_eq!(
            apply_contact_completion("林晓明 <xiaoming@example.com>, 思远", matched[0]),
            "林晓明 <xiaoming@example.com>, 陈思远 <siyuan@example.org>, "
        );

        // 无姓名联系人直接补全邮箱并追加逗号
        assert_eq!(
            apply_contact_completion("ali", &contacts[2]),
            "alice@example.com, "
        );
    }

    #[test]
    fn next_adjacent_index_respects_bounds() {
        assert_eq!(next_adjacent_index(None, 0, 1), None);
        assert_eq!(next_adjacent_index(None, 3, 1), Some(0));
        assert_eq!(next_adjacent_index(None, 3, -1), Some(2));
        assert_eq!(next_adjacent_index(Some(0), 3, 1), Some(1));
        assert_eq!(next_adjacent_index(Some(0), 3, -1), None);
        assert_eq!(next_adjacent_index(Some(2), 3, 1), None);
        assert_eq!(next_adjacent_index(Some(2), 3, -1), Some(1));
    }

    /// F-2：删除 / 归档后自动推进的目标下标（优先后一封，末尾则上一封，单封不推进）。
    #[test]
    fn next_index_after_removal_advances_to_neighbor() {
        assert_eq!(next_index_after_removal(0, 0), None);
        assert_eq!(next_index_after_removal(0, 1), None);
        assert_eq!(next_index_after_removal(0, 2), Some(1));
        assert_eq!(next_index_after_removal(1, 2), Some(0));
        assert_eq!(next_index_after_removal(2, 5), Some(3));
        assert_eq!(next_index_after_removal(4, 5), Some(3));
    }

    /// F-1：单键动作共用守卫（Mail 阅读态 + 无浮层 + 非文本输入 + 偏好开关）。
    #[test]
    fn single_key_guard_requires_mail_reader_no_modal_and_pref() {
        let ok = |text_input_focused, single_key_enabled| {
            single_key_guard_allows(
                ActiveModal::None,
                MainContentView::Mail,
                RightPaneMode::Reader,
                text_input_focused,
                single_key_enabled,
            )
        };
        // 成功路径：阅读态、无浮层、无输入焦点、开关开启。
        assert!(ok(false, true));
        // 关闭单键偏好后不生效。
        assert!(!ok(false, false));
        // 文本输入聚焦（搜索框 / 写信输入）时不生效。
        assert!(!ok(true, true));
        // 浮层打开 / 非阅读态 / 非邮件视图均不生效。
        assert!(!single_key_guard_allows(
            ActiveModal::Shortcuts,
            MainContentView::Mail,
            RightPaneMode::Reader,
            false,
            true
        ));
        assert!(!single_key_guard_allows(
            ActiveModal::None,
            MainContentView::Mail,
            RightPaneMode::Compose,
            false,
            true
        ));
        assert!(!single_key_guard_allows(
            ActiveModal::None,
            MainContentView::Contacts,
            RightPaneMode::Reader,
            false,
            true
        ));
    }

    /// B-2：Trash / Junk 文件夹判定（对齐 cache.rs 匹配规则）。
    #[test]
    fn trash_or_junk_folder_detection_matches_cache_rules() {
        assert!(is_trash_or_junk_folder("已删除", "INBOX/Trash"));
        assert!(is_trash_or_junk_folder("", "Deleted Messages"));
        assert!(is_trash_or_junk_folder("垃圾邮件", "Junk"));
        assert!(is_trash_or_junk_folder("", "spam"));
        // 普通文件夹不误判。
        assert!(!is_trash_or_junk_folder("收件箱", "INBOX"));
        assert!(!is_trash_or_junk_folder("已发送", "Sent"));
        assert!(!is_trash_or_junk_folder("归档", "Archive"));
    }

    /// L-6：阅读器位置枚举与偏好字符串互转（未知值返回 None，加载侧回落 Right）。
    #[test]
    fn reader_position_key_roundtrip() {
        assert_eq!(ReaderPosition::default(), ReaderPosition::Right);
        for (key, expected) in [
            ("right", ReaderPosition::Right),
            ("below", ReaderPosition::Below),
            ("off", ReaderPosition::Hidden),
        ] {
            assert_eq!(ReaderPosition::from_key(key), Some(expected));
            assert_eq!(expected.key(), key);
        }
        // 未知 / 旧值不解析成功（加载端 unwrap_or_default 回落 Right）。
        assert_eq!(ReaderPosition::from_key("under"), None);
        assert_eq!(ReaderPosition::from_key(""), None);
        assert_eq!(ReaderPosition::from_key("true"), None);
    }

    /// L-2：单行表格模式迟滞阈值（进入 ≥600，退出 <560，区间内保持原状态）。
    #[test]
    fn list_wide_hysteresis_matches_original_thresholds() {
        // 未进入宽模式：≥600 才进入。
        assert!(!list_wide_next(false, 559.0));
        assert!(!list_wide_next(false, 599.0));
        assert!(list_wide_next(false, 600.0));
        assert!(list_wide_next(false, 900.0));
        // 已进入宽模式：<560 才退出，560~599 区间保持。
        assert!(list_wide_next(true, 600.0));
        assert!(list_wide_next(true, 560.0));
        assert!(list_wide_next(true, 599.0));
        assert!(!list_wide_next(true, 559.0));
    }

    /// P3：半屏自动窄轨断点（对齐 Linux adw::Breakpoint MaxWidth 1094px：
    /// ≤1094 进入窄轨，>1094 还原宽栏，无迟滞）。
    #[test]
    fn auto_rail_breakpoint_matches_linux_semantics() {
        // 半屏 1920/2 与验收边界：1094 及以下进入窄轨。
        assert!(auto_rail_next(960.0));
        assert!(auto_rail_next(1093.0));
        assert!(auto_rail_next(1094.0));
        // 1095 起恢复宽栏。
        assert!(!auto_rail_next(1095.0));
        assert!(!auto_rail_next(1280.0));
        assert!(!auto_rail_next(1440.0));
    }

    /// P3：浮层侧栏宽度夹取（沿用手动宽度偏好，上限再夹到窄轨右侧剩余空间）。
    #[test]
    fn peek_sidebar_width_clamps_to_preference_and_viewport() {
        // 常规半屏窗口：夹取到偏好宽度区间 180~280。
        assert_eq!(peek_sidebar_width(240.0, 1094.0), 240.0);
        assert_eq!(peek_sidebar_width(120.0, 1094.0), 180.0);
        assert_eq!(peek_sidebar_width(400.0, 1094.0), 280.0);
        // 极窄窗口：不超过窄轨右侧剩余空间，且不为负。
        assert_eq!(peek_sidebar_width(280.0, 700.0), 280.0);
        assert_eq!(peek_sidebar_width(280.0, 200.0), 120.0);
        assert_eq!(peek_sidebar_width(280.0, 60.0), 0.0);
    }

    /// L-2：布局常量自洽（侧栏范围、列表 / 阅读器最小值与顶栏收纳阈值关系）。
    #[test]
    fn layout_constants_are_self_consistent() {
        assert!(SIDEBAR_MIN_WIDTH < sidebar::SIDEBAR_WIDTH);
        assert!(sidebar::SIDEBAR_WIDTH < SIDEBAR_MAX_WIDTH);
        assert!(LIST_MIN_WIDTH < message_list::LIST_WIDTH);
        assert!(LIST_WIDE_OFF < LIST_WIDE_ON);
        // 第 10 项：折叠阈值改由阅读器窗格宽度（减掉左栏与列表）与配置按钮数
        // 共同决定，见 ui/reader_toolbar.rs 的 fold_threshold / pane_width 单测。
        assert!(BELOW_LIST_MIN_HEIGHT >= BELOW_PANE_MIN_HEIGHT);
    }

    /// B-6：已发送文件夹判定（对齐 cache.rs SENT_FOLDER_MATCH）。
    #[test]
    fn sent_folder_detection_matches_cache_rules() {
        assert!(is_sent_folder("已发送", "INBOX/Sent"));
        assert!(is_sent_folder("", "Sent Messages"));
        assert!(is_sent_folder("", "sentitems"));
        assert!(!is_sent_folder("收件箱", "INBOX"));
        assert!(!is_sent_folder("垃圾邮件", "Junk"));
    }

    /// B-2：演示模式合成 .eml 包含基本信头与正文。
    #[test]
    fn compose_demo_eml_includes_headers_and_body() {
        let detail = MessageDetail {
            id: 7,
            account_id: 1,
            folder_id: 1,
            folder_path: "INBOX".to_string(),
            uid: 7,
            rfc_message_id: "<demo-7@hylki.example>".to_string(),
            sender: "林晓明 <xiaoming@example.com>".to_string(),
            recipients: "demo@hylki.example".to_string(),
            cc: "陈思远 <siyuan@example.org>".to_string(),
            subject: "周报".to_string(),
            date_display: "11-21 09:30".to_string(),
            date_ts: 0,
            body_text: "正文第一行".to_string(),
            body_html: None,
            flagged: false,
            attachments: Vec::new(),
            thread_messages: Vec::new(),
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            receipt: None,
            receipt_answer: None,
            sender_check: None,
            pgp_status: None,
        };
        let bytes = compose_demo_eml(&detail);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("From: 林晓明 <xiaoming@example.com>\r\n"));
        assert!(text.contains("To: demo@hylki.example\r\n"));
        assert!(text.contains("Subject: 周报\r\n"));
        assert!(text.contains("Message-ID: <demo-7@hylki.example>\r\n"));
        assert!(text.contains("\r\n\r\n正文第一行"));
    }

    #[test]
    fn compose_session_and_split_preferences_respect_detached_and_reply_inline() {
        assert!(compose_session_active(RightPaneMode::Compose, false));
        assert!(compose_session_active(RightPaneMode::Reader, true));
        assert!(!compose_session_active(RightPaneMode::Reader, false));
        assert!(!compose_session_active(RightPaneMode::Welcome, false));

        // 新建邮件关闭内联（compose_inline=false）但回复内联开启（reply_inline=true）时仍应启用分屏。
        assert!(should_use_compose_split(true, true, true));
        assert!(!should_use_compose_split(true, false, true));
        assert!(!should_use_compose_split(false, true, true));
        assert!(!should_use_compose_split(true, true, false));
    }

    #[test]
    fn popout_readiness_and_main_reader_update_rules_work() {
        // 仅当不是占位详情、未在加载中且 ID 匹配时才允许直接用 selected_message 弹窗。
        assert!(is_selected_message_ready_for_popout(
            Some(42),
            42,
            None,
            false
        ));
        assert!(!is_selected_message_ready_for_popout(
            Some(42),
            42,
            None,
            true
        ));
        assert!(!is_selected_message_ready_for_popout(
            Some(42),
            42,
            Some(42),
            false
        ));
        assert!(!is_selected_message_ready_for_popout(
            Some(10),
            42,
            None,
            false
        ));
        assert!(!is_selected_message_ready_for_popout(None, 42, None, false));

        // 右键独立打开其他邮件：不改变主窗口当前邮件。
        assert!(!should_update_main_reader_on_body_loaded(
            20,
            None,
            true,
            Some(10)
        ));
        // 主窗口正在加载 10 时，独立弹出 20 返回不应更新主窗口。
        assert!(!should_update_main_reader_on_body_loaded(
            20,
            Some(10),
            true,
            Some(10)
        ));
        // 双击打开 10 且主窗口也在等待 10：主窗口同步更新。
        assert!(should_update_main_reader_on_body_loaded(
            10,
            Some(10),
            true,
            Some(10)
        ));
        // 主窗口无在途选中请求时，会话内卡片手动「加载完整正文」仍正常更新主窗口。
        assert!(should_update_main_reader_on_body_loaded(
            11,
            None,
            false,
            Some(10)
        ));
    }

    #[test]
    fn popout_cascade_offset_wraps_every_eight_windows() {
        assert_eq!(popout_cascade_offset(0), 0.0);
        assert_eq!(popout_cascade_offset(1), 28.0);
        assert_eq!(popout_cascade_offset(7), 196.0);
        assert_eq!(popout_cascade_offset(8), 0.0);
    }

    #[test]
    fn folder_selection_removed_only_fires_for_owning_account_missing_folder() {
        let mk = |id: u32, path: &str| FolderSummary {
            id,
            account_id: 1,
            name: path.into(),
            path: path.into(),
            unread_count: 0,
            total_count: 0,
            has_more_remote: false,
        };
        let old = vec![mk(11, "INBOX"), mk(12, "Trash")];
        let after_delete = vec![mk(11, "INBOX")];
        assert!(folder_selection_removed(
            CurrentView::AccountFolder,
            12,
            Some(&old),
            &after_delete
        ));
        assert!(!folder_selection_removed(
            CurrentView::AccountFolder,
            11,
            Some(&old),
            &after_delete
        ));
        assert!(!folder_selection_removed(
            CurrentView::AccountFolder,
            99,
            Some(&old),
            &after_delete
        ));
        assert!(!folder_selection_removed(
            CurrentView::AccountFolder,
            12,
            None,
            &after_delete
        ));
        assert!(!folder_selection_removed(
            CurrentView::UnifiedInbox,
            12,
            Some(&old),
            &after_delete
        ));
    }

    #[test]
    fn inbox_folder_detection_handles_imap_and_graph_names() {
        assert!(is_inbox_folder("收件箱", "INBOX"));
        assert!(is_inbox_folder("", "inbox"));
        assert!(is_inbox_folder("Inbox", "custom-graph-id"));
        assert!(is_inbox_folder("收件箱", "AAMkGraphInboxId"));
        assert!(!is_inbox_folder("已发送", "Sent"));
        assert!(!is_inbox_folder("已删除", "Trash"));
        assert!(!is_inbox_folder("Sub", "INBOX/Sub"));
    }

    #[test]
    fn same_folder_unread_thread_targets_filters_self_read_and_other_folders() {
        let mk_thread_msg = |id: u32, uid: u32, folder_path: &str, unread: bool| {
            kitemail_mail_core::ThreadMessage {
                id,
                rfc_message_id: format!("<m-{id}@example.com>"),
                subject: "项目讨论".to_string(),
                sender: "alice@example.com".to_string(),
                recipients: "me@example.com".to_string(),
                cc: String::new(),
                date_ts: i64::from(id) * 100,
                date_display: "10:00".to_string(),
                body_text: String::new(),
                body_html: None,
                body_loaded: false,
                unread,
                flagged: false,
                attachments: Vec::new(),
                uid,
                folder_path: folder_path.to_string(),
                receipt: None,
                receipt_answer: None,
            }
        };
        let detail = MessageDetail {
            id: 30,
            account_id: 1,
            folder_id: 1,
            folder_path: "INBOX".to_string(),
            uid: 300,
            rfc_message_id: "<m-30@example.com>".to_string(),
            sender: "alice@example.com".to_string(),
            recipients: "me@example.com".to_string(),
            cc: String::new(),
            subject: "Re: 项目讨论".to_string(),
            date_ts: 3000,
            date_display: "12:00".to_string(),
            body_text: "body".to_string(),
            body_html: None,
            flagged: false,
            attachments: Vec::new(),
            thread_messages: vec![
                mk_thread_msg(30, 300, "INBOX", true),
                mk_thread_msg(10, 100, "INBOX", true),
                mk_thread_msg(11, 101, "inbox", true),
                mk_thread_msg(12, 102, "INBOX", false),
                mk_thread_msg(20, 200, "Sent", true),
                mk_thread_msg(21, 201, "Archive", true),
            ],
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            receipt: None,
            receipt_answer: None,
            sender_check: None,
            pgp_status: None,
        };
        let targets = collect_same_folder_unread_thread_targets(&detail);
        assert_eq!(
            targets,
            vec![
                (10, 100, "INBOX".to_string()),
                (11, 101, "inbox".to_string()),
            ]
        );
    }

    #[test]
    fn resolve_selected_list_index_falls_back_to_collapsed_thread_head() {
        let mk_summary = |id: u32, thread_count: u32| MessageSummary {
            id,
            account_id: 1,
            folder_id: 1,
            folder_path: "INBOX".to_string(),
            uid: id,
            sender: "alice@example.com".to_string(),
            subject: "主题".to_string(),
            preview: String::new(),
            date_ts: i64::from(id),
            date_display: "10:00".to_string(),
            unread: false,
            flagged: false,
            has_attachment: false,
            recipients: String::new(),
            thread_count,
            importance: 0,
            tags: Vec::new(),
            answered: false,
            forwarded: false,
            snoozed_until_ts: 0,
        };
        let mk_card = |id: u32| kitemail_mail_core::ThreadMessage {
            id,
            rfc_message_id: String::new(),
            subject: "主题".to_string(),
            sender: "alice@example.com".to_string(),
            recipients: String::new(),
            cc: String::new(),
            date_ts: i64::from(id),
            date_display: "10:00".to_string(),
            body_text: String::new(),
            body_html: None,
            body_loaded: false,
            unread: false,
            flagged: false,
            attachments: Vec::new(),
            uid: id,
            folder_path: "INBOX".to_string(),
            receipt: None,
            receipt_answer: None,
        };
        let items = vec![mk_summary(100, 1), mk_summary(200, 3), mk_summary(300, 1)];
        let selected_old_card = MessageDetail {
            id: 150,
            account_id: 1,
            folder_id: 1,
            folder_path: "INBOX".to_string(),
            uid: 150,
            rfc_message_id: String::new(),
            sender: "alice@example.com".to_string(),
            recipients: String::new(),
            cc: String::new(),
            subject: "主题".to_string(),
            date_ts: 150,
            date_display: "10:00".to_string(),
            body_text: String::new(),
            body_html: None,
            flagged: false,
            attachments: Vec::new(),
            thread_messages: vec![mk_card(200), mk_card(150), mk_card(120)],
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            receipt: None,
            receipt_answer: None,
            sender_check: None,
            pgp_status: None,
        };
        let selected_direct = MessageDetail {
            id: 300,
            ..selected_old_card.clone()
        };

        assert_eq!(
            resolve_selected_list_index(&items, &selected_direct, |id| id == 200),
            Some(2)
        );
        assert_eq!(
            resolve_selected_list_index(&items, &selected_old_card, |id| id == 200),
            Some(1)
        );
        assert_eq!(
            resolve_selected_list_index(&items, &selected_old_card, |_| false),
            None
        );
    }

    #[test]
    fn send_toast_model_supports_multi_token_and_prioritizes_failed_recovery() {
        let mk_pending = |token: u64, outbox_id: Option<u32>, subject: &str| PendingSend {
            token,
            account_id: 1,
            draft: ComposeDraft {
                to: "a@example.com".to_string(),
                cc: String::new(),
                bcc: String::new(),
                subject: subject.to_string(),
                body: "hi".to_string(),
                in_reply_to: String::new(),
                from_addr: String::new(),
                reply_to: String::new(),
                body_format: "plain".to_string(),
                body_html: None,
                attachment_paths: Vec::new(),
            },
            local_draft_id: None,
            total_delay_secs: 5,
            deadline_utc_secs: Some(1_700_000_005),
            scheduled_at: None,
            origin: SendOrigin::MainWindow,
            outbox_id,
            undo_requested: false,
            commit_requested: false,
            sending_now: false,
            enqueue_failed: None,
        };

        // 连续两封进入倒计时：主 Toast 显示最新一封，附加等待计数为 1 且指向第一封 outbox_id。
        let list = vec![
            mk_pending(1, Some(10), "第一封"),
            mk_pending(2, Some(11), "第二封"),
        ];
        let outbox = BTreeMap::new();
        let vm = build_send_toast_model(&list, &outbox, false).expect("toast model");
        assert_eq!(vm.token, 2);
        assert_eq!(vm.extra_waiting_count, 1);
        assert_eq!(vm.first_extra_target, Some((1, 10)));
        assert!(matches!(vm.stage, SendToastStage::Countdown { .. }));

        // 回执尚未到达时处于 Saving { cancellable: true }。
        let pending_receipt = vec![mk_pending(3, None, "待落盘")];
        let vm_saving = build_send_toast_model(&pending_receipt, &outbox, false).expect("saving");
        assert!(matches!(
            vm_saving.stage,
            SendToastStage::Saving { cancellable: true }
        ));

        // 入队失败（无草稿兜底）时优先展示恢复入口。
        let mut failed = mk_pending(4, None, "失败邮件");
        failed.enqueue_failed = Some(SharedString::from("磁盘只读"));
        let mixed = vec![failed, mk_pending(5, Some(12), "正常倒计时")];
        let vm_fail = build_send_toast_model(&mixed, &outbox, false).expect("recovery");
        assert_eq!(vm_fail.token, 4);
        assert!(matches!(
            vm_fail.stage,
            SendToastStage::EnqueueFailedNeedsRecovery { .. }
        ));
    }

    #[test]
    fn persistent_worker_status_filters_one_off_completions() {
        assert!(HylkiApp::is_persistent_worker_status(
            "[a@b.com] 正在同步文件夹与邮件头..."
        ));
        assert!(HylkiApp::is_persistent_worker_status(
            "IMAP 连接已断开，准备重连"
        ));
        assert!(!HylkiApp::is_persistent_worker_status(
            "已创建文件夹「Work」"
        ));
        assert!(!HylkiApp::is_persistent_worker_status("正文缓存已清理"));
        assert!(!HylkiApp::is_persistent_worker_status(
            "[a@b.com] 已撤销：邮件已移回原文件夹"
        ));
    }

    #[test]
    fn settings_toast_queue_isolates_and_clears_independently_from_main() {
        let mut main_q = WindowToastQueue::default();
        let mut settings_q = WindowToastQueue::default();
        main_q.push_transient("main-only", ToastKind::Info, "主窗提示", None);
        settings_q.push_transient(
            "clear-body-cache",
            ToastKind::Info,
            "正在清理正文缓存...",
            None,
        );

        assert_eq!(main_q.visible().len(), 1);
        assert_eq!(settings_q.visible().len(), 1);
        assert_eq!(settings_q.visible()[0].key, "clear-body-cache");

        settings_q = WindowToastQueue::default();
        assert!(settings_q.visible().is_empty());
        assert_eq!(main_q.visible().len(), 1);
    }

    #[test]
    fn overlay_webview_clearance_is_zero_when_idle_and_scales_when_visible() {
        assert_eq!(
            compute_overlay_webview_clearance(100, false, false, &[]),
            0.0
        );
        let one_toast = compute_overlay_webview_clearance(100, false, false, &[false]);
        let with_status = compute_overlay_webview_clearance(100, true, false, &[false]);
        let scaled = compute_overlay_webview_clearance(150, false, true, &[true]);
        assert!(one_toast > 60.0);
        assert!(with_status > one_toast);
        assert!(scaled > with_status);
    }

    #[test]
    fn parse_update_notes_keeps_full_content_without_truncation() {
        let mut long_notes = String::from(
            "Hylki for Windows 架构升级\r\n\r\n### 存储架构与目录管理\r\n\r\n- **分账号分库存储**：每个账号独立目录，",
        );
        let tail_marker = "末尾校验条目：完整保留，不被 280 字符截断。";
        for i in 0..20 {
            long_notes.push_str(&format!(
                "\n- **条目 {i}**：包含 `hylki.exe` 与更多更新细节说明。"
            ));
        }
        long_notes.push_str("\n\n");
        long_notes.push_str(tail_marker);

        let blocks = parse_update_notes(&long_notes).expect("non-empty notes");
        assert!(matches!(
            &blocks[0],
            UpdateNoteBlock::Paragraph(s) if s == "Hylki for Windows 架构升级"
        ));
        assert!(matches!(
            &blocks[1],
            UpdateNoteBlock::Heading(s) if s == "存储架构与目录管理"
        ));
        assert!(matches!(
            &blocks[2],
            UpdateNoteBlock::Bullet(s) if s == "分账号分库存储：每个账号独立目录，"
        ));
        assert!(matches!(
            blocks.last(),
            Some(UpdateNoteBlock::Paragraph(s)) if s == tail_marker
        ));
        assert!(blocks.iter().any(|b| matches!(
            b,
            UpdateNoteBlock::Bullet(s) if s == "条目 19：包含 hylki.exe 与更多更新细节说明。"
        )));
    }

    #[test]
    fn parse_update_notes_returns_none_for_blank_input() {
        assert!(parse_update_notes("").is_none());
        assert!(parse_update_notes("  \r\n\t  ").is_none());
    }

    #[test]
    fn folder_matches_current_view_covers_unified_and_custom_special_folders() {
        let special = config::SpecialFoldersConfig {
            sent: "Custom/Outbox".to_string(),
            trash: "Custom/Bin".to_string(),
            junk: "Custom/Spam".to_string(),
            archive: "Custom/Vault".to_string(),
            ..Default::default()
        };

        // 统一视图精确按角色匹配（含自定义特殊文件夹）。
        assert!(folder_matches_current_view(
            CurrentView::Sent,
            0,
            10,
            "Outbox",
            "custom/outbox",
            Some(&special),
        ));
        assert!(folder_matches_current_view(
            CurrentView::Sent,
            0,
            11,
            "已发送",
            "Sent",
            None,
        ));
        assert!(folder_matches_current_view(
            CurrentView::Trash,
            0,
            12,
            "Bin",
            "Custom/Bin",
            Some(&special),
        ));
        // Trash 与 Junk 互不串台。
        assert!(!folder_matches_current_view(
            CurrentView::Trash,
            0,
            13,
            "垃圾邮件",
            "Junk",
            Some(&special),
        ));
        assert!(folder_matches_current_view(
            CurrentView::Junk,
            0,
            13,
            "Spam",
            "Custom/Spam",
            Some(&special),
        ));
        assert!(!folder_matches_current_view(
            CurrentView::Junk,
            0,
            12,
            "已删除",
            "Trash",
            Some(&special),
        ));
        assert!(folder_matches_current_view(
            CurrentView::Archive,
            0,
            14,
            "Vault",
            "Custom/Vault",
            Some(&special),
        ));
        assert!(folder_matches_current_view(
            CurrentView::UnifiedInbox,
            0,
            15,
            "收件箱",
            "INBOX",
            None,
        ));
        assert!(folder_matches_current_view(
            CurrentView::Unread,
            0,
            15,
            "INBOX",
            "INBOX",
            None,
        ));

        // Drafts / Starred / Snoozed 不由文件夹同步事件刷新。
        assert!(!folder_matches_current_view(
            CurrentView::Drafts,
            0,
            16,
            "草稿箱",
            "Drafts",
            None,
        ));
        assert!(!folder_matches_current_view(
            CurrentView::Starred,
            0,
            15,
            "INBOX",
            "INBOX",
            None,
        ));
        assert!(!folder_matches_current_view(
            CurrentView::Snoozed,
            0,
            15,
            "INBOX",
            "INBOX",
            None,
        ));

        // AccountFolder 按 folder_id 精确匹配。
        assert!(folder_matches_current_view(
            CurrentView::AccountFolder,
            42,
            42,
            "Work",
            "Work",
            None,
        ));
        assert!(!folder_matches_current_view(
            CurrentView::AccountFolder,
            42,
            43,
            "Work",
            "Work",
            None,
        ));
    }

    fn mdn_facts() -> kitemail_mail_core::receipt::ReceiptFacts {
        kitemail_mail_core::receipt::ReceiptFacts {
            policy: kitemail_mail_core::receipt::ReceiptPolicy::Always,
            card_visible: true,
            self_addressed: true,
            ..Default::default()
        }
    }

    /// 卡片状态映射：询问 / 重试 / 不显示三种结果互斥。
    #[test]
    fn receipt_card_state_maps_ask_retry_and_suppress() {
        use kitemail_mail_core::receipt::{ReceiptAction, ReceiptAnswer};
        let state = receipt_card_state(ReceiptAction::Ask, None, mdn_facts(), true);
        assert!(state.ask && !state.retry && state.visible());

        // 折叠卡片和隐藏的阅读器不显示任何回执 UI。
        let state = receipt_card_state(ReceiptAction::Ask, None, mdn_facts(), false);
        assert!(!state.visible());

        // 上次投递未确认：只给重试，不再自动重发。
        let state = receipt_card_state(
            ReceiptAction::Suppress,
            Some(ReceiptAnswer::Pending),
            mdn_facts(),
            true,
        );
        assert!(!state.ask && state.retry && state.visible());

        // 已发 / 已拒绝：卡片彻底消失。
        for answer in [ReceiptAnswer::Sent, ReceiptAnswer::Refused] {
            let state =
                receipt_card_state(ReceiptAction::Suppress, Some(answer), mdn_facts(), true);
            assert!(!state.visible(), "{answer:?} 之后不应再询问");
        }
    }

    /// 垃圾邮件、已发出、本人发信与缺稳定 ID 的邮件不给重试入口。
    #[test]
    fn receipt_card_state_never_offers_retry_for_untrusted_sources() {
        use kitemail_mail_core::receipt::ReceiptAnswer;
        for facts in [
            kitemail_mail_core::receipt::ReceiptFacts {
                junk: true,
                ..mdn_facts()
            },
            kitemail_mail_core::receipt::ReceiptFacts {
                outgoing: true,
                ..mdn_facts()
            },
            kitemail_mail_core::receipt::ReceiptFacts {
                from_self: true,
                ..mdn_facts()
            },
            kitemail_mail_core::receipt::ReceiptFacts {
                keyless: true,
                ..mdn_facts()
            },
            kitemail_mail_core::receipt::ReceiptFacts {
                policy: kitemail_mail_core::receipt::ReceiptPolicy::Never,
                ..mdn_facts()
            },
        ] {
            let state = receipt_card_state(
                kitemail_mail_core::receipt::ReceiptAction::Suppress,
                Some(ReceiptAnswer::Pending),
                facts,
                true,
            );
            assert!(!state.visible(), "{facts:?} 不应出现重试卡片");
        }
    }

    // ---- 审计第 11 项：智能文件夹按绑定账号与文件夹 ID 进入全局搜索 ----

    use crate::app::{resolve_smart_folder_account, smart_folder_icon, SmartAccountScope};
    use gpui_kit::assets::IconName;

    fn test_account(id: u32, email: &str, enabled: bool) -> AccountConfig {
        AccountConfig {
            id,
            email: email.into(),
            enabled,
            ..Default::default()
        }
    }

    #[test]
    fn resolve_smart_folder_account_unbound_maps_to_all() {
        assert_eq!(
            resolve_smart_folder_account("", &[test_account(1, "a@x.com", true)]),
            SmartAccountScope::All
        );
        assert_eq!(
            resolve_smart_folder_account("   ", &[test_account(1, "a@x.com", true)]),
            SmartAccountScope::All
        );
    }

    #[test]
    fn resolve_smart_folder_account_matches_email_case_insensitively() {
        let accounts = [test_account(7, "Alice@Example.COM", true)];
        assert_eq!(
            resolve_smart_folder_account("alice@example.com", &accounts),
            SmartAccountScope::Account(7)
        );
        assert_eq!(
            resolve_smart_folder_account("  ALICE@EXAMPLE.COM  ", &accounts),
            SmartAccountScope::Account(7)
        );
    }

    #[test]
    fn resolve_smart_folder_account_missing_for_unknown_email() {
        let accounts = [test_account(1, "a@x.com", true)];
        assert_eq!(
            resolve_smart_folder_account("other@x.com", &accounts),
            SmartAccountScope::Missing
        );
    }

    #[test]
    fn resolve_smart_folder_account_missing_for_disabled_account() {
        // 绑定账号已停用：解析失败，绝不回退成全部账号。
        let accounts = [test_account(2, "a@x.com", false)];
        assert_eq!(
            resolve_smart_folder_account("a@x.com", &accounts),
            SmartAccountScope::Missing
        );
    }

    #[test]
    fn smart_folder_icon_maps_saved_keys() {
        assert_eq!(smart_folder_icon("folder-search"), IconName::FolderSearch);
        assert_eq!(smart_folder_icon("star"), IconName::Star);
        assert_eq!(smart_folder_icon("inbox"), IconName::Inbox);
        assert_eq!(smart_folder_icon("tag"), IconName::Tag);
        assert_eq!(smart_folder_icon("filter"), IconName::ListFilter);
    }

    #[test]
    fn smart_folder_icon_falls_back_for_unknown_keys() {
        assert_eq!(smart_folder_icon(""), IconName::FolderSearch);
        assert_eq!(smart_folder_icon("no-such-key"), IconName::FolderSearch);
        assert_eq!(smart_folder_icon("  star  "), IconName::Star);
    }

    #[test]
    fn popup_occlusion_tracks_multiple_sources_independently() {
        use crate::app::{compute_reader_popup_occluded, PopupOcclusionSource};
        let mut sources = HashSet::new();
        assert!(!compute_reader_popup_occluded(&sources));

        sources.insert(PopupOcclusionSource::MainMenu);
        assert!(compute_reader_popup_occluded(&sources));

        // 幂等性：重复插入或移除同一来源不会产生计数漂移。
        sources.insert(PopupOcclusionSource::MainMenu);
        assert!(compute_reader_popup_occluded(&sources));
        sources.remove(&PopupOcclusionSource::MainMenu);
        assert!(!compute_reader_popup_occluded(&sources));

        // 某一个来源关闭时，只要还有其他来源打开就必须继续让位。
        sources.insert(PopupOcclusionSource::MainMenu);
        sources.insert(PopupOcclusionSource::RowMenu);
        sources.insert(PopupOcclusionSource::ReaderToolbarMenu);
        assert!(compute_reader_popup_occluded(&sources));
        sources.remove(&PopupOcclusionSource::MainMenu);
        assert!(compute_reader_popup_occluded(&sources));
        sources.remove(&PopupOcclusionSource::RowMenu);
        assert!(compute_reader_popup_occluded(&sources));
        sources.remove(&PopupOcclusionSource::ReaderToolbarMenu);
        assert!(!compute_reader_popup_occluded(&sources));
    }

    #[test]
    fn list_query_signature_detects_folder_query_filter_and_sort_changes() {
        use crate::app::{ListQuerySignature, PageViewSignature};
        use kitemail_mail_core::{MessageSort, QuickFilterSet, UnifiedView};

        let base = ListQuerySignature {
            view: PageViewSignature::AccountFolder { folder_id: 10 },
            query: "invoice".to_string(),
            quick_filters: QuickFilterSet::default(),
            sort: MessageSort::DateNewest,
        };
        let diff_folder = ListQuerySignature {
            view: PageViewSignature::AccountFolder { folder_id: 11 },
            ..base.clone()
        };
        let diff_query = ListQuerySignature {
            query: "receipt".to_string(),
            ..base.clone()
        };
        let diff_filter = ListQuerySignature {
            quick_filters: QuickFilterSet {
                unread: true,
                ..QuickFilterSet::default()
            },
            ..base.clone()
        };
        let diff_sort = ListQuerySignature {
            sort: MessageSort::SenderAsc,
            ..base.clone()
        };
        let unified = ListQuerySignature {
            view: PageViewSignature::UnifiedView {
                view: UnifiedView::Starred,
            },
            ..base.clone()
        };

        assert_ne!(base, diff_folder);
        assert_ne!(base, diff_query);
        assert_ne!(base, diff_filter);
        assert_ne!(base, diff_sort);
        assert_ne!(base, unified);
    }

    #[test]
    fn prefs_saver_serializes_async_and_sync_saves_in_order() {
        use crate::app::PrefsSaver;
        use kitemail_mail_core::config;

        let dir = std::env::temp_dir().join(format!(
            "kitemail-prefs-saver-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (err_tx, mut err_rx) = futures::channel::mpsc::channel(4);
        let saver = PrefsSaver::spawn(err_tx);

        let mut p1 = AppPreferences::default();
        p1.page_size = 50;
        saver.enqueue(1, dir.clone(), p1);

        let mut p2 = AppPreferences::default();
        p2.page_size = 120;
        saver.enqueue(2, dir.clone(), p2);
        saver.flush();

        let loaded = config::load_preferences_in(&dir).unwrap();
        assert_eq!(loaded.page_size, 120);

        let mut p3 = AppPreferences::default();
        p3.page_size = 200;
        saver.save_sync(dir.clone(), p3).unwrap();
        let loaded_sync = config::load_preferences_in(&dir).unwrap();
        assert_eq!(loaded_sync.page_size, 200);
        assert!(err_rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_receipt_card_blocks_infinite_auto_resend_when_worker_returns_none() {
        use crate::app::resolve_receipt_card;
        use kitemail_mail_core::receipt::ReceiptRequest;

        let req = ReceiptRequest {
            to: "alice@example.com".to_string(),
            matches_return_path: true,
            original_recipient: String::new(),
            message_id: "<msg-1@example.com>".to_string(),
        };
        let facts = mdn_facts();

        // 首次遇到 AutoSend：派发一次自动回执，且本次不画卡片。
        let (card, should_auto) = resolve_receipt_card(false, false, Some(&req), None, facts);
        assert!(should_auto);
        assert!(!card.visible());

        // 在途期间不画也不再派发。
        let (card, should_auto) = resolve_receipt_card(true, true, Some(&req), None, facts);
        assert!(!should_auto);
        assert!(!card.visible());

        // 若 worker 失败回传 answer=None：因 auto_attempted=true，不再自动重发，降级手动卡片。
        let (card, should_auto) = resolve_receipt_card(false, true, Some(&req), None, facts);
        assert!(!should_auto);
        assert!(card.ask && !card.retry && card.visible());
    }

    #[test]
    fn notification_reference_validation_requires_cached_detail_and_matching_folder() {
        use crate::app::notification_reference_valid;
        use crate::sysnotify::MailNotificationRef;
        use kitemail_mail_core::MessageDetail;

        let accounts = [test_account(1, "a@x.com", true)];
        let r = MailNotificationRef::new(1, 10, 42, 100);
        let detail = MessageDetail {
            id: 42,
            account_id: 1,
            folder_id: 10,
            folder_path: "INBOX".to_string(),
            uid: 100,
            rfc_message_id: String::new(),
            sender: String::new(),
            recipients: String::new(),
            cc: String::new(),
            subject: String::new(),
            date_ts: 0,
            date_display: String::new(),
            body_text: String::new(),
            body_html: None,
            flagged: false,
            attachments: Vec::new(),
            thread_messages: Vec::new(),
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            sender_check: None,
            pgp_status: None,
            receipt: None,
            receipt_answer: None,
        };

        assert!(notification_reference_valid(
            &r,
            &accounts,
            true,
            Some(&detail)
        ));
        // 缓存缺失（邮件已被删除/失效）绝不放行。
        assert!(!notification_reference_valid(&r, &accounts, true, None));
        // 文件夹被移动后 folder_id 不匹配，拒绝。
        let mut moved = detail.clone();
        moved.folder_id = 99;
        assert!(!notification_reference_valid(
            &r,
            &accounts,
            true,
            Some(&moved)
        ));
        // 账号不匹配，拒绝。
        let mut other_acc = detail;
        other_acc.account_id = 2;
        assert!(!notification_reference_valid(
            &r,
            &accounts,
            true,
            Some(&other_acc)
        ));
        // 文件夹不存在，拒绝。
        assert!(!notification_reference_valid(&r, &accounts, false, None));
    }

    #[test]
    fn clamp_calendar_month_bounds_years_to_1970_through_2100() {
        use crate::app::clamp_calendar_month;
        assert_eq!(clamp_calendar_month(1970, 1, -1), (1970, 1));
        assert_eq!(clamp_calendar_month(1970, 1, -1000), (1970, 1));
        assert_eq!(clamp_calendar_month(2100, 12, 1), (2100, 12));
        assert_eq!(clamp_calendar_month(2100, 12, 1000), (2100, 12));
        assert_eq!(clamp_calendar_month(2026, 12, 1), (2027, 1));
        assert_eq!(clamp_calendar_month(2026, 1, -1), (2025, 12));
        assert_eq!(clamp_calendar_month(2026, 6, i32::MAX), (2100, 12));
        assert_eq!(clamp_calendar_month(2026, 6, i32::MIN), (1970, 1));
    }

    #[test]
    fn swap_signature_in_body_handles_new_reply_and_empty_transitions() {
        use crate::app::swap_signature_in_body;

        // 新写信：旧签名替换为新签名。
        assert_eq!(
            swap_signature_in_body(
                "Hello\n\n-- \nAlice",
                "-- \nAlice",
                "-- \nBob",
                false,
                false
            ),
            "Hello\n\n-- \nBob"
        );
        // 新写信：旧签名移除后保留空正文或用户正文。
        assert_eq!(
            swap_signature_in_body("\n\n-- \nAlice", "-- \nAlice", "", false, false),
            ""
        );
        assert_eq!(
            swap_signature_in_body("Hello\n\n-- \nAlice", "-- \nAlice", "", false, false),
            "Hello"
        );
        // 回复在引用上方：精确替换引用块前的签名，不动引用正文。
        assert_eq!(
            swap_signature_in_body(
                "\n\n-- \nAlice\n\nOn Mon...\n> hi",
                "-- \nAlice",
                "-- \nBob",
                true,
                true,
            ),
            "\n\n-- \nBob\n\nOn Mon...\n> hi"
        );
        assert_eq!(
            swap_signature_in_body(
                "\n\n-- \nAlice\n\nOn Mon...\n> hi",
                "-- \nAlice",
                "",
                true,
                true,
            ),
            "\n\nOn Mon...\n> hi"
        );
        // 旧账号无签名 -> 新账号有签名。
        assert_eq!(
            swap_signature_in_body("On Mon...\n> hi", "", "-- \nBob", true, true),
            "\n\n-- \nBob\n\nOn Mon...\n> hi"
        );
    }
}
