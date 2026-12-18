//! 附件总览页（方案文档第三节页面 7）：
//! - 顶部栏：附件图标 + 标题 + 搜索框（即时过滤，变更发 [`GalleryEvent::QueryChanged`]）
//!   + 账号筛选下拉（变更发 [`GalleryEvent::AccountFilterChanged`]）
//!   + F-6「网格 / 列表」视图切换（会话级记忆）。
//! - 下方紧凑表格 / 卡片网格：
//!   - 列表：文件图标、文件名、大小（人类可读）、发件人、所属邮件主题、日期，
//!     以及「保存」「定位到原邮件」按钮；文件名 / 大小 / 日期表头点击排序
//!     （升 ↔ 降循环，箭头指示方向），与账号筛选叠加。
//!   - 网格：卡片（类型图标 + 文件名 + 大小）；图片附件点击预览发
//!     [`GalleryEvent::PreviewImage`]，其余定位到原邮件。
//! - F-6 图片预览浮层：集成者回填附件字节后显示大图（`img` + ObjectFit），
//!   无字节（demo / 非缓存）显示占位说明与「打开所在邮件」。
//!
//! 自包含组件：数据由集成者通过 [`GalleryState::set_items`] /
//! [`GalleryState::set_accounts`] 注入，交互通过 [`GalleryEvent`] 通知集成者，
//! 组件内部同时对当前数据做客户端过滤以便即时反馈。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::Icon;
use gpui_kit::component::{h_flex, v_flex, Disableable, Selectable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    black, div, img, px, uniform_list, AppContext, Context, EventEmitter, ImageFormat,
    InteractiveElement, IntoElement, ListSizingBehavior, MouseButton, ObjectFit, ParentElement,
    Render, SharedString, Stateful, StatefulInteractiveElement, Styled, StyledImage,
    UniformListScrollHandle, WindowControlArea,
};
use kitemail_mail_core::cache::CachedAttachment;

/// 顶部栏高度。
const HEADER_HEIGHT: f32 = 48.0;
/// 底部 ActionBar 高度。
const FOOTER_HEIGHT: f32 = 40.0;
/// 附件行高度。
const ROW_HEIGHT: f32 = 44.0;
/// 表格列宽（与表头、数据行共用）。
const COL_SENDER_W: f32 = 150.0;
const COL_SUBJECT_W: f32 = 200.0;
const COL_SIZE_W: f32 = 80.0;
const COL_DATE_W: f32 = 120.0;
const COL_ACTIONS_W: f32 = 210.0;
/// F-6 网格卡片默认尺寸与缩略图滑块范围。
const THUMB_SIZE_DEFAULT: f32 = 150.0;
const THUMB_SIZE_MIN: f32 = 110.0;
const THUMB_SIZE_MAX: f32 = 230.0;
const THUMB_SIZE_STEP: f32 = 20.0;

/// WP-10 附件画廊 7 种文件类型筛选（对齐原版 `src/ui/attachments_gallery.rs:439-447`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GalleryTypeFilter {
    #[default]
    All,
    Images,
    Pdfs,
    Documents,
    Archives,
    AudioVideo,
    Other,
}

impl GalleryTypeFilter {
    pub const ALL: [Self; 7] = [
        Self::All,
        Self::Images,
        Self::Pdfs,
        Self::Documents,
        Self::Archives,
        Self::AudioVideo,
        Self::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部类型",
            Self::Images => "图片",
            Self::Pdfs => "PDF",
            Self::Documents => "文档",
            Self::Archives => "压缩包",
            Self::AudioVideo => "音视频",
            Self::Other => "其他",
        }
    }

    /// 判断附件是否匹配当前类型筛选。
    pub fn matches(self, mime_type: &str, filename: &str) -> bool {
        if self == Self::All {
            return true;
        }
        let mime = mime_type.to_ascii_lowercase();
        let ext = filename
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_image = mime.starts_with("image/")
            || matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg"
            );
        let is_pdf = mime == "application/pdf" || ext == "pdf";
        let is_archive = mime.contains("zip")
            || mime.contains("compressed")
            || mime.contains("tar")
            || mime.contains("rar")
            || mime.contains("7z")
            || matches!(
                ext.as_str(),
                "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz"
            );
        let is_av = mime.starts_with("audio/")
            || mime.starts_with("video/")
            || matches!(
                ext.as_str(),
                "mp3" | "wav" | "flac" | "ogg" | "mp4" | "mkv" | "mov" | "avi" | "webm"
            );
        let is_doc = !is_pdf
            && (mime.starts_with("text/")
                || mime.contains("word")
                || mime.contains("excel")
                || mime.contains("spreadsheet")
                || mime.contains("presentation")
                || mime.contains("opendocument")
                || matches!(
                    ext.as_str(),
                    "doc"
                        | "docx"
                        | "xls"
                        | "xlsx"
                        | "ppt"
                        | "pptx"
                        | "txt"
                        | "md"
                        | "csv"
                        | "rtf"
                        | "odt"
                        | "ods"
                        | "odp"
                ));

        match self {
            Self::All => true,
            Self::Images => is_image,
            Self::Pdfs => is_pdf,
            Self::Documents => is_doc,
            Self::Archives => is_archive,
            Self::AudioVideo => is_av,
            Self::Other => !is_image && !is_pdf && !is_doc && !is_archive && !is_av,
        }
    }
}

/// F-6 可排序的表头列。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GallerySortColumn {
    Filename,
    Size,
    Date,
}

impl GallerySortColumn {
    /// 表头展示名。
    fn label(self) -> &'static str {
        match self {
            Self::Filename => "文件名",
            Self::Size => "大小",
            Self::Date => "日期",
        }
    }
}

const MAX_THUMBNAILS: usize = 128;

#[derive(Clone)]
enum GalleryPreviewStatus {
    Loading,
    Loaded(Arc<gpui_kit::Image>),
    Unsupported,
    Failed(SharedString),
}

/// F-6 图片预览浮层状态。
struct GalleryPreview {
    attachment_id: u32,
    filename: String,
    status: GalleryPreviewStatus,
}

/// 附件总览事件：由集成者订阅并转换为缓存查询 / 文件保存 / 视图跳转。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GalleryEvent {
    /// 搜索框文本变化（完整当前值）。
    QueryChanged(String),
    /// 账号筛选变化（`None` 表示全部账号）。
    AccountFilterChanged(Option<u32>),
    /// 请求保存附件（参数为附件 id）。
    SaveAttachment(u32),
    /// 请求定位到附件所属原邮件（参数为邮件 id）。
    LocateMessage(u32),
    /// F-6 请求预览图片附件（参数为附件 id；字节由集成者回传）。
    PreviewImage(u32),
    /// WP-10 请求加载网格图片缩略图（参数为附件 id）。
    RequestThumbnail(u32),
}

/// 预计算的附件列表/网格项视图模型。
#[derive(Clone, Debug)]
struct GalleryItemViewModel {
    attachment_id: u32,
    message_id: u32,
    filename: SharedString,
    sender: SharedString,
    subject: SharedString,
    size_text: SharedString,
    date_ts: i64,
    date_display: SharedString,
    icon: IconName,
    is_image: bool,
    downloaded: bool,
}

/// 附件总览视图状态（独立 Entity，由 HylkiApp 挂载）。
pub struct GalleryState {
    search_input: gpui_kit::Entity<InputState>,
    list_scroll_handle: UniformListScrollHandle,
    grid_scroll_handle: UniformListScrollHandle,
    /// 当前搜索词（客户端过滤 + 供集成者展示）。
    query: String,
    /// 当前账号筛选。
    account_filter: Option<u32>,
    /// WP-10 7 种文件类型筛选。
    type_filter: GalleryTypeFilter,
    /// WP-10 文件夹范围：包含归档 / 包含其他文件夹（收件箱始终包含）。
    include_archive: bool,
    include_other: bool,
    /// WP-10 文件夹范围 Popover 开关。
    folders_popover_open: bool,
    /// WP-10 网格缩略图尺寸（px）。
    thumb_size: f32,
    /// F-6 表头排序（`None` = 默认按日期倒序的服务端次序）。
    sort_column: Option<GallerySortColumn>,
    /// F-6 当前排序方向。
    sort_asc: bool,
    /// F-6 视图模式（`true` = 网格，`false` = 列表；会话级记忆）。
    view_grid: bool,
    /// F-6 当前打开的图片预览浮层。
    preview: Option<GalleryPreview>,
    /// WP-10 网格图片真实缩略图缓存（有界 LRU/FIFO 淘汰，上限 `MAX_THUMBNAILS`）。
    thumbnails: HashMap<u32, Arc<gpui_kit::Image>>,
    thumbnail_order: VecDeque<u32>,
    /// WP-10 已请求过缩略图的附件 ID（避免重复请求）。
    requested_thumbnails: HashSet<u32>,
    /// 集成者注入的账号列表 `(account_id, 显示名)`。
    accounts: Vec<(u32, String)>,
    /// 集成者注入的附件列表。
    items: Vec<CachedAttachment>,
    /// 预计算筛选/排序后的扁平视图模型（在数据/筛选/排序变化时重建）。
    cached_items: Vec<GalleryItemViewModel>,
    /// 网格模式当前分块列数与虚拟行索引（指向 `cached_items`）。
    cached_grid_cols: usize,
    cached_grid_rows: Vec<Vec<usize>>,
    demo_mode: bool,
    saving_ids: HashSet<u32>,
    item_errors: HashMap<u32, SharedString>,
    /// 已发往后台的保存目标路径 → 附件 ID（回执精确清理对应保存中状态）。
    pending_save_paths: HashMap<PathBuf, u32>,
}

impl EventEmitter<GalleryEvent> for GalleryState {}

impl GalleryState {
    pub fn new(window: &mut gpui_kit::Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("搜索文件名 / 发件人 / 邮件主题..."));
        cx.subscribe(&search_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let query = input.read(cx).value().to_string();
                this.query = query.clone();
                this.rebuild_view_model();
                this.request_visible_thumbnails(cx);
                cx.emit(GalleryEvent::QueryChanged(query));
                cx.notify();
            }
        })
        .detach();
        Self {
            search_input,
            list_scroll_handle: UniformListScrollHandle::new(),
            grid_scroll_handle: UniformListScrollHandle::new(),
            query: String::new(),
            account_filter: None,
            type_filter: GalleryTypeFilter::All,
            include_archive: true,
            include_other: true,
            folders_popover_open: false,
            thumb_size: THUMB_SIZE_DEFAULT,
            sort_column: None,
            sort_asc: true,
            view_grid: false,
            preview: None,
            thumbnails: HashMap::new(),
            thumbnail_order: VecDeque::new(),
            requested_thumbnails: HashSet::new(),
            accounts: Vec::new(),
            items: Vec::new(),
            cached_items: Vec::new(),
            cached_grid_cols: 4,
            cached_grid_rows: Vec::new(),
            demo_mode: false,
            saving_ids: HashSet::new(),
            item_errors: HashMap::new(),
            pending_save_paths: HashMap::new(),
        }
    }

    pub fn set_demo_mode(&mut self, demo: bool) {
        self.demo_mode = demo;
    }

    pub fn set_saving(&mut self, attachment_id: u32, saving: bool) {
        if saving {
            self.saving_ids.insert(attachment_id);
            self.item_errors.remove(&attachment_id);
        } else {
            self.saving_ids.remove(&attachment_id);
            self.pending_save_paths.retain(|_, id| *id != attachment_id);
        }
    }

    pub fn set_item_error(&mut self, attachment_id: u32, error: impl Into<SharedString>) {
        self.saving_ids.remove(&attachment_id);
        self.item_errors.insert(attachment_id, error.into());
    }

    /// 记录某附件已确定保存目标路径，等待 AttachmentSaved 回执精确清理。
    pub fn register_pending_save(&mut self, path: PathBuf, attachment_id: u32) {
        self.pending_save_paths.insert(path, attachment_id);
    }

    /// 处理 AttachmentSaved 回执：按保存路径定位附件 ID 并清理对应状态。
    pub fn finish_saved_path(&mut self, path: &Path) -> Option<u32> {
        let attachment_id = self.pending_save_paths.remove(path)?;
        self.saving_ids.remove(&attachment_id);
        self.item_errors.remove(&attachment_id);
        Some(attachment_id)
    }

    /// 取出全部在途保存附件 ID（用于批量错误回执清理）。
    pub fn take_pending_save_ids(&mut self) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .pending_save_paths
            .drain()
            .map(|(_, attachment_id)| attachment_id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    pub fn clear_item_error(&mut self, attachment_id: u32) {
        self.item_errors.remove(&attachment_id);
    }

    /// 移除指定附件（服务端剥离成功后同步总览数据与预览状态）。
    pub fn remove_item(&mut self, attachment_id: u32) {
        self.items.retain(|item| item.id != attachment_id);
        self.saving_ids.remove(&attachment_id);
        self.item_errors.remove(&attachment_id);
        self.pending_save_paths.retain(|_, id| *id != attachment_id);
        self.thumbnails.remove(&attachment_id);
        self.thumbnail_order.retain(|id| *id != attachment_id);
        self.requested_thumbnails.remove(&attachment_id);
        if self
            .preview
            .as_ref()
            .is_some_and(|preview| preview.attachment_id == attachment_id)
        {
            self.preview = None;
        }
        self.rebuild_view_model();
    }

    /// 打开图片预览（优先复用已缓存缩略图，否则进入加载并请求字节）。
    pub fn open_preview(&mut self, attachment_id: u32, cx: &mut Context<Self>) {
        let Some((filename, status)) = self
            .cached_items
            .iter()
            .find(|item| item.attachment_id == attachment_id)
            .map(|item| {
                let status = if let Some(image) = self.thumbnails.get(&attachment_id).cloned() {
                    GalleryPreviewStatus::Loaded(image)
                } else {
                    GalleryPreviewStatus::Loading
                };
                (item.filename.to_string(), status)
            })
        else {
            return;
        };
        self.preview = Some(GalleryPreview {
            attachment_id,
            filename,
            status,
        });
        cx.emit(GalleryEvent::PreviewImage(attachment_id));
        cx.notify();
    }

    /// 图片预览灯箱内左右翻图（仅在当前过滤结果中的图片附件间循环）。
    pub fn step_preview_image(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(current_id) = self.preview.as_ref().map(|p| p.attachment_id) else {
            return;
        };
        let ids: Vec<u32> = self
            .cached_items
            .iter()
            .filter(|item| item.is_image)
            .map(|item| item.attachment_id)
            .collect();
        if ids.len() < 2 {
            return;
        }
        let Some(index) = ids.iter().position(|id| *id == current_id) else {
            return;
        };
        let Some(next) = cycle_index(index, ids.len(), delta) else {
            return;
        };
        self.open_preview(ids[next], cx);
    }

    pub fn dismiss_overlay(&mut self) -> bool {
        self.preview.take().is_some() || std::mem::take(&mut self.folders_popover_open)
    }

    /// 注入附件数据（集成者在收到缓存查询结果后调用）。
    pub fn set_items(&mut self, items: Vec<CachedAttachment>) {
        self.items = items;
        self.rebuild_view_model();
    }

    /// 标记指定附件已完成按需下载，并更新展示大小。
    pub fn mark_downloaded(&mut self, attachment_id: u32, size_bytes: usize) {
        for item in &mut self.items {
            if item.id == attachment_id {
                item.downloaded = true;
                item.size_bytes = size_bytes;
            }
        }
        self.rebuild_view_model();
    }

    /// 注入账号列表（`(account_id, 显示名)`，供筛选下拉展示）。
    pub fn set_accounts(&mut self, accounts: Vec<(u32, String)>) {
        self.accounts = accounts;
    }

    fn cache_thumbnail(&mut self, attachment_id: u32, image: Arc<gpui_kit::Image>) {
        if self.thumbnails.contains_key(&attachment_id) {
            if let Some(pos) = self
                .thumbnail_order
                .iter()
                .position(|&id| id == attachment_id)
            {
                self.thumbnail_order.remove(pos);
            }
            self.thumbnail_order.push_back(attachment_id);
            self.thumbnails.insert(attachment_id, image);
            self.requested_thumbnails.remove(&attachment_id);
            return;
        }
        while self.thumbnails.len() >= MAX_THUMBNAILS {
            if let Some(evicted_id) = self.thumbnail_order.pop_front() {
                self.thumbnails.remove(&evicted_id);
                self.requested_thumbnails.remove(&evicted_id);
            } else {
                break;
            }
        }
        self.thumbnail_order.push_back(attachment_id);
        self.thumbnails.insert(attachment_id, image);
        self.requested_thumbnails.remove(&attachment_id);
    }

    /// WP-10 回填网格图片缩略图。
    pub fn set_thumbnail(&mut self, attachment_id: u32, mime_type: &str, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if let Some(format) = image_format_for_mime(mime_type) {
            self.cache_thumbnail(
                attachment_id,
                Arc::new(gpui_kit::Image::from_bytes(format, bytes)),
            );
        }
    }

    /// F-6 回填图片预览字节：MIME 非图片或字节为空时标明对应状态。
    pub fn set_preview_image(&mut self, filename: &str, mime_type: &str, bytes: Vec<u8>) {
        let format = image_format_for_mime(mime_type);
        let attachment_id = self.preview.as_ref().map(|p| p.attachment_id);
        let next_status = match format {
            None => Some(GalleryPreviewStatus::Unsupported),
            Some(_) if bytes.is_empty() => Some(GalleryPreviewStatus::Failed(SharedString::from(
                "图片数据为空",
            ))),
            Some(fmt) => {
                let image = Arc::new(gpui_kit::Image::from_bytes(fmt, bytes));
                if let Some(id) = attachment_id {
                    self.cache_thumbnail(id, Arc::clone(&image));
                }
                Some(GalleryPreviewStatus::Loaded(image))
            }
        };
        if let (Some(preview), Some(status)) = (self.preview.as_mut(), next_status) {
            preview.filename = filename.to_string();
            preview.status = status;
        }
    }

    /// F-6 预览字节不可用（demo / 抓取失败）：显示占位说明。
    pub fn set_preview_unavailable(&mut self) {
        if let Some(preview) = self.preview.as_mut() {
            preview.status = if self.demo_mode {
                GalleryPreviewStatus::Unsupported
            } else {
                GalleryPreviewStatus::Failed(SharedString::from(
                    "未能加载图片数据，请重试或打开所在邮件",
                ))
            };
        }
    }

    pub fn set_preview_failed(&mut self, attachment_id: u32, reason: impl Into<SharedString>) {
        if let Some(preview) = self
            .preview
            .as_mut()
            .filter(|p| p.attachment_id == attachment_id)
        {
            preview.status = GalleryPreviewStatus::Failed(reason.into());
        }
    }

    /// WP-10 为当前可见图片附件请求缩略图（避免重复请求）。
    fn request_visible_thumbnails(&mut self, cx: &mut Context<Self>) {
        if !self.view_grid {
            return;
        }
        let ids: Vec<u32> = self
            .cached_items
            .iter()
            .filter(|item| item.downloaded && item.is_image)
            .map(|item| item.attachment_id)
            .filter(|id| {
                !self.thumbnails.contains_key(id) && !self.requested_thumbnails.contains(id)
            })
            .take(40)
            .collect();
        for id in ids {
            self.requested_thumbnails.insert(id);
            cx.emit(GalleryEvent::RequestThumbnail(id));
        }
    }

    /// F-6 表头点击循环排序：切列默认升序，再点同列反转方向。
    fn cycle_sort(&mut self, column: GallerySortColumn) {
        if self.sort_column == Some(column) {
            if self.sort_asc {
                self.sort_asc = false;
            } else {
                // 第三次点击恢复默认次序。
                self.sort_column = None;
                self.sort_asc = true;
            }
        } else {
            self.sort_column = Some(column);
            self.sort_asc = true;
        }
        self.rebuild_view_model();
    }

    /// 预计算筛选/排序后的扁平视图模型及网格行分块。
    fn rebuild_view_model(&mut self) {
        self.cached_items = build_gallery_view_models(
            &self.items,
            self.account_filter,
            self.type_filter,
            self.include_archive,
            self.include_other,
            &self.query,
            self.sort_column,
            self.sort_asc,
        );
        self.rebuild_grid_rows(self.cached_grid_cols.max(1));
    }

    fn rebuild_grid_rows(&mut self, cols: usize) {
        let cols = cols.max(1);
        self.cached_grid_cols = cols;
        self.cached_grid_rows = chunk_indices(self.cached_items.len(), cols);
    }
}

/// 依据 `folder_role` 与 `folder_path` 判断附件是否命中当前文件夹范围。
///
/// 收件箱始终包含；归档文件夹由 `include_archive` 控制；其余文件夹（已发送、草稿、垃圾箱、自定义等）由 `include_other` 控制。
fn attachment_matches_folder_scope(
    folder_role: Option<&str>,
    folder_path: &str,
    include_archive: bool,
    include_other: bool,
) -> bool {
    if let Some(role) = folder_role.map(str::trim).filter(|s| !s.is_empty()) {
        if role.eq_ignore_ascii_case("inbox") {
            return true;
        }
        if role.eq_ignore_ascii_case("archive") {
            return include_archive;
        }
        return include_other;
    }
    let path = folder_path.trim();
    if path.eq_ignore_ascii_case("INBOX") {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    if lower == "archive"
        || lower.ends_with("/archive")
        || lower.ends_with(".archive")
        || lower == "[gmail]/all mail"
        || lower == "[gmail]/所有邮件"
        || path.contains("归档")
    {
        return include_archive;
    }
    include_other
}

fn compute_grid_columns(avail_width: f32, thumb_size: f32) -> usize {
    let card_w = thumb_size.max(1.0);
    let gap = 8.0;
    let horizontal_padding = 16.0;
    let usable = (avail_width - horizontal_padding).max(card_w);
    ((usable + gap) / (card_w + gap)).floor().max(1.0) as usize
}

fn chunk_indices(len: usize, cols: usize) -> Vec<Vec<usize>> {
    if len == 0 {
        return Vec::new();
    }
    let cols = cols.max(1);
    (0..len)
        .collect::<Vec<usize>>()
        .chunks(cols)
        .map(|chunk| chunk.to_vec())
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_gallery_view_models(
    items: &[CachedAttachment],
    account_filter: Option<u32>,
    type_filter: GalleryTypeFilter,
    include_archive: bool,
    include_other: bool,
    query: &str,
    sort_column: Option<GallerySortColumn>,
    sort_asc: bool,
) -> Vec<GalleryItemViewModel> {
    let query = query.trim().to_lowercase();
    let mut filtered: Vec<&CachedAttachment> = items
        .iter()
        .filter(|item| {
            account_filter.is_none_or(|id| item.account_id == id)
                && attachment_matches_folder_scope(
                    item.folder_role.as_deref(),
                    &item.folder_path,
                    include_archive,
                    include_other,
                )
                && type_filter.matches(&item.mime_type, &item.filename)
                && (query.is_empty()
                    || item.filename.to_lowercase().contains(&query)
                    || item.sender.to_lowercase().contains(&query)
                    || item.subject.to_lowercase().contains(&query))
        })
        .collect();
    match sort_column {
        Some(GallerySortColumn::Filename) => {
            filtered.sort_by(|a, b| {
                let ord = a.filename.to_lowercase().cmp(&b.filename.to_lowercase());
                if sort_asc {
                    ord
                } else {
                    ord.reverse()
                }
            });
        }
        Some(GallerySortColumn::Size) => {
            filtered.sort_by(|a, b| {
                let ord = a.size_bytes.cmp(&b.size_bytes);
                if sort_asc {
                    ord
                } else {
                    ord.reverse()
                }
            });
        }
        Some(GallerySortColumn::Date) => {
            filtered.sort_by(|a, b| {
                let ord = a.date_ts.cmp(&b.date_ts).then_with(|| a.id.cmp(&b.id));
                if sort_asc {
                    ord
                } else {
                    ord.reverse()
                }
            });
        }
        None => {}
    }
    filtered
        .into_iter()
        .map(|item| {
            let size_text = if item.downloaded {
                format_size(item.size_bytes)
            } else {
                format!("约 {} · 未下载", format_size(item.size_bytes))
            };
            let (date_style, clock_style) = crate::compose_schedule::current_datetime_style();
            let now_ts = chrono::Utc::now().timestamp();
            let date_display = kitemail_mail_core::format_message_date(
                item.date_ts,
                &item.date_display,
                &date_style,
                &clock_style,
                now_ts,
            );
            GalleryItemViewModel {
                attachment_id: item.id,
                message_id: item.message_id,
                filename: SharedString::from(item.filename.clone()),
                sender: SharedString::from(item.sender.clone()),
                subject: SharedString::from(item.subject.clone()),
                size_text: SharedString::from(size_text),
                date_ts: item.date_ts,
                date_display: SharedString::from(date_display),
                icon: icon_for_mime(&item.mime_type),
                is_image: item.mime_type.to_ascii_lowercase().starts_with("image/"),
                downloaded: item.downloaded,
            }
        })
        .collect()
}

fn gallery_list_row(
    item: &GalleryItemViewModel,
    saving: bool,
    error: Option<SharedString>,
    p: &crate::theme::HylkiPalette,
    cx: &mut Context<GalleryState>,
) -> Stateful<gpui_kit::Div> {
    let (text, muted_fg, accent_soft) = (p.text, p.text_muted, p.accent_soft());
    let attachment_id = item.attachment_id;
    let message_id = item.message_id;
    h_flex()
        .id(("gallery-row", attachment_id))
        .h(px(ROW_HEIGHT))
        .mx_2()
        .px_3()
        .gap_2()
        .items_center()
        .rounded(px(8.0))
        .cursor_pointer()
        .hover(move |s| s.bg(accent_soft))
        .on_click(cx.listener(move |_, _, _, cx| {
            cx.emit(GalleryEvent::LocateMessage(message_id));
            cx.notify();
        }))
        // 文件图标。
        .child(
            Icon::new(item.icon)
                .with_size(px(18.0))
                .text_color(muted_fg),
        )
        // 文件名（弹性列）+ 局部保存错误提示。
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_sm()
                        .text_color(text)
                        .truncate()
                        .child(item.filename.clone()),
                )
                .when_some(error, |col, err| {
                    col.child(div().text_xs().text_color(p.danger).truncate().child(err))
                }),
        )
        // 发件人。
        .child(
            div()
                .w(px(COL_SENDER_W))
                .flex_shrink_0()
                .text_xs()
                .text_color(muted_fg)
                .truncate()
                .child(item.sender.clone()),
        )
        // 所属邮件主题。
        .child(
            div()
                .w(px(COL_SUBJECT_W))
                .flex_shrink_0()
                .text_xs()
                .text_color(muted_fg)
                .truncate()
                .child(item.subject.clone()),
        )
        // 大小。
        .child(
            div()
                .w(px(COL_SIZE_W))
                .flex_shrink_0()
                .text_xs()
                .text_color(muted_fg)
                .child(item.size_text.clone()),
        )
        // 日期。
        .child(
            div()
                .w(px(COL_DATE_W))
                .flex_shrink_0()
                .text_xs()
                .text_color(muted_fg)
                .truncate()
                .child({
                    let (date_style, clock_style) =
                        crate::compose_schedule::current_datetime_style();
                    let now_ts = chrono::Utc::now().timestamp();
                    kitemail_mail_core::format_message_date(
                        item.date_ts,
                        item.date_display.as_ref(),
                        &date_style,
                        &clock_style,
                        now_ts,
                    )
                }),
        )
        // 操作按钮（图片提供快速预览；保存中禁用并显示进度）。
        .child(
            h_flex()
                .w(px(COL_ACTIONS_W))
                .flex_shrink_0()
                .justify_end()
                .gap_1()
                .when(item.is_image, |row| {
                    row.child(
                        Button::new(("gallery-row-preview", attachment_id))
                            .ghost()
                            .compact()
                            .icon(IconName::Eye)
                            .tooltip("快速预览")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_preview(attachment_id, cx);
                            })),
                    )
                })
                .child(
                    Button::new(("gallery-save", attachment_id))
                        .ghost()
                        .compact()
                        .disabled(saving)
                        .label(if saving { "保存中…" } else { "保存" })
                        .icon(IconName::Download)
                        .tooltip(if saving {
                            "正在保存附件…"
                        } else if item.downloaded {
                            "保存附件"
                        } else {
                            "下载并保存附件"
                        })
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(GalleryEvent::SaveAttachment(attachment_id));
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(("gallery-locate", attachment_id))
                        .ghost()
                        .compact()
                        .label("定位到原邮件")
                        .icon(IconName::ExternalLink)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(GalleryEvent::LocateMessage(message_id));
                            cx.notify();
                        })),
                ),
        )
}

fn gallery_grid_row(
    row_ix: usize,
    item_indices: &[usize],
    state: &GalleryState,
    p: &crate::theme::HylkiPalette,
    cx: &mut Context<GalleryState>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let (surface, border, text, muted_fg, accent_soft) =
        (p.surface, p.border, p.text, p.text_muted, p.accent_soft());
    let card_w = state.thumb_size;
    let card_h = (state.thumb_size * 0.82).max(96.0);
    let thumb_h = (card_h - 46.0).max(44.0);
    h_flex()
        .id(("gallery-grid-row", row_ix))
        .gap_2()
        .pb_2()
        .items_start()
        .children(item_indices.iter().filter_map(|&item_ix| {
            let item = state.cached_items.get(item_ix)?;
            let attachment_id = item.attachment_id;
            let message_id = item.message_id;
            let is_image = item.is_image;
            let saving = state.saving_ids.contains(&attachment_id);
            let error = state.item_errors.get(&attachment_id).cloned();
            let thumb = state.thumbnails.get(&attachment_id).cloned();
            Some(
                h_flex()
                    .id(("gallery-card", attachment_id))
                    .flex_col()
                    .w(px(card_w))
                    .h(px(card_h))
                    .p_2()
                    .gap_1()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(if error.is_some() {
                        p.danger.opacity(0.55)
                    } else {
                        border
                    })
                    .bg(surface)
                    .cursor_pointer()
                    .hover(move |s| s.bg(accent_soft))
                    .items_center()
                    .justify_between()
                    .overflow_hidden()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_image {
                            // F-6：优先显示缓存，否则进入加载中并请求字节。
                            this.open_preview(attachment_id, cx);
                        } else {
                            cx.emit(GalleryEvent::LocateMessage(message_id));
                        }
                        cx.notify();
                    }))
                    .child(if let Some(img_arc) = thumb {
                        div()
                            .w_full()
                            .h(px(thumb_h))
                            .rounded(px(6.0))
                            .overflow_hidden()
                            .child(img(img_arc).size_full().object_fit(ObjectFit::Cover))
                            .into_any_element()
                    } else {
                        h_flex()
                            .w_full()
                            .h(px(thumb_h))
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(item.icon)
                                    .with_size(px((thumb_h * 0.55).clamp(24.0, 44.0)))
                                    .text_color(muted_fg),
                            )
                            .into_any_element()
                    })
                    .child(
                        v_flex()
                            .w_full()
                            .items_center()
                            .child(
                                div()
                                    .w_full()
                                    .text_xs()
                                    .text_color(text)
                                    .text_center()
                                    .truncate()
                                    .child(item.filename.clone()),
                            )
                            .child(if let Some(err) = error {
                                div()
                                    .w_full()
                                    .text_xs()
                                    .text_color(p.danger)
                                    .truncate()
                                    .child(err)
                                    .into_any_element()
                            } else if saving {
                                div()
                                    .text_xs()
                                    .text_color(p.accent)
                                    .child("保存中…")
                                    .into_any_element()
                            } else {
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child(item.size_text.clone())
                                    .into_any_element()
                            }),
                    ),
            )
        }))
}

/// 在固定长度序列中循环移动索引（预览灯箱左右翻图）。
fn cycle_index(index: usize, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some((index as isize + delta).rem_euclid(len as isize) as usize)
}

/// F-6 MIME 类型 → gpui 可渲染的图片格式（仅常见位图；SVG 不支持预览）。
fn image_format_for_mime(mime_type: &str) -> Option<ImageFormat> {
    let mime = mime_type.to_ascii_lowercase();
    if mime.starts_with("image/png") {
        Some(ImageFormat::Png)
    } else if mime.starts_with("image/jpeg") {
        Some(ImageFormat::Jpeg)
    } else if mime.starts_with("image/webp") {
        Some(ImageFormat::Webp)
    } else if mime.starts_with("image/gif") {
        Some(ImageFormat::Gif)
    } else if mime.starts_with("image/bmp") {
        Some(ImageFormat::Bmp)
    } else {
        None
    }
}

/// 按附件 MIME 类型挑选文件图标。
fn icon_for_mime(mime_type: &str) -> IconName {
    let mime = mime_type.to_lowercase();
    if mime.starts_with("image/") {
        IconName::Image
    } else if mime.contains("pdf") || mime.contains("text") {
        IconName::FileText
    } else if mime.contains("zip") || mime.contains("compressed") || mime.contains("tar") {
        IconName::FileArchive
    } else {
        IconName::File
    }
}

/// 字节数 → 人类可读大小（B / KB / MB，进率 1024）。
pub fn format_size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let value = bytes as f64;
    if value < KB {
        format!("{bytes} B")
    } else if value < MB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{:.1} MB", value / MB)
    }
}

impl Render for GalleryState {
    fn render(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // 避坑清单第 4 条：render 开头先把语义色 Copy 成局部变量。
        let p = crate::theme::current(cx);
        let (canvas, surface, border, text, muted_fg) =
            (p.canvas, p.surface, p.border, p.text, p.text_muted);

        if self.view_grid {
            let measured_w = f32::from(
                self.grid_scroll_handle
                    .0
                    .borrow()
                    .base_handle
                    .bounds()
                    .size
                    .width,
            );
            let avail_w = if measured_w > 1.0 {
                measured_w
            } else {
                (f32::from(window.viewport_size().width) - 240.0).max(320.0)
            };
            let cols = compute_grid_columns(avail_w, self.thumb_size);
            if cols != self.cached_grid_cols
                || (!self.cached_items.is_empty() && self.cached_grid_rows.is_empty())
            {
                self.rebuild_grid_rows(cols);
            }
        }

        let visible_len = self.cached_items.len();
        let grid_row_len = self.cached_grid_rows.len();
        let total = self.items.len();
        let account_filter = self.account_filter;
        let accounts = self.accounts.clone();
        let entity = cx.entity();

        // 账号筛选下拉：全部账号 + 各账号。
        let filter_button = {
            let filter_label = match account_filter {
                None => "全部账号".to_string(),
                Some(id) => accounts
                    .iter()
                    .find(|(acc_id, _)| *acc_id == id)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| format!("账号 #{id}")),
            };
            let accounts_for_menu = accounts.clone();
            let entity_for_menu = entity.clone();
            Button::new("gallery-account-filter")
                .ghost()
                .label(filter_label)
                .icon(IconName::ChevronDown)
                .dropdown_menu(move |menu, _, _| {
                    let entity_none = entity_for_menu.clone();
                    let mut menu = menu.item(
                        PopupMenuItem::new("全部账号")
                            .when(account_filter.is_none(), |item| {
                                item.icon(Icon::new(IconName::Check))
                            })
                            .on_click(move |_, _, cx| {
                                entity_none.update(cx, |this, cx| {
                                    this.account_filter = None;
                                    this.rebuild_view_model();
                                    this.request_visible_thumbnails(cx);
                                    cx.emit(GalleryEvent::AccountFilterChanged(None));
                                    cx.notify();
                                });
                            }),
                    );
                    for (acc_id, acc_name) in accounts_for_menu.iter() {
                        let acc_id = *acc_id;
                        let entity_acc = entity_for_menu.clone();
                        let is_selected = account_filter == Some(acc_id);
                        menu = menu.item(
                            PopupMenuItem::new(acc_name.clone())
                                .when(is_selected, |item| item.icon(Icon::new(IconName::Check)))
                                .on_click(move |_, _, cx| {
                                    entity_acc.update(cx, |this, cx| {
                                        this.account_filter = Some(acc_id);
                                        this.rebuild_view_model();
                                        this.request_visible_thumbnails(cx);
                                        cx.emit(GalleryEvent::AccountFilterChanged(Some(acc_id)));
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    menu
                })
        };

        // F-6：「网格 / 列表」视图切换（会话级记忆，默认列表）。
        let entity_for_views = entity.clone();
        let grid_btn = Button::new("gallery-view-grid")
            .ghost()
            .compact()
            .icon(IconName::LayoutGrid)
            .tooltip("网格视图")
            .selected(self.view_grid)
            .on_click(cx.listener(|this, _, _, cx| {
                this.view_grid = true;
                this.request_visible_thumbnails(cx);
                cx.notify();
            }));
        let list_btn = Button::new("gallery-view-list")
            .ghost()
            .compact()
            .icon(IconName::List)
            .tooltip("列表视图")
            .selected(!self.view_grid)
            .on_click(move |_, _, cx| {
                entity_for_views.update(cx, |this, cx| {
                    this.view_grid = false;
                    cx.notify();
                });
            });

        // F-6：表头单元格（文件名 / 大小 / 日期）点击循环排序，箭头指示方向。
        let sort_header = |column: GallerySortColumn| -> gpui_kit::Stateful<gpui_kit::Div> {
            let active = self.sort_column == Some(column);
            let (label, width) = match column {
                GallerySortColumn::Filename => (column.label(), 0.0),
                GallerySortColumn::Size => (column.label(), COL_SIZE_W),
                GallerySortColumn::Date => (column.label(), COL_DATE_W),
            };
            let arrow = if active {
                Some(if self.sort_asc {
                    IconName::SortAscending
                } else {
                    IconName::SortDescending
                })
            } else {
                None
            };
            let mut cell = h_flex()
                .id(("gallery-sort", column as u32))
                .items_center()
                .gap_0p5()
                .cursor_pointer();
            if width > 0.0 {
                cell = cell.w(px(width)).flex_shrink_0();
            } else {
                cell = cell.flex_1().min_w_0();
            }
            let entity_for_sort = entity.clone();
            cell.child(div().child(label))
                .when_some(arrow, |el, icon| {
                    el.child(Icon::new(icon).with_size(px(12.0)).text_color(if active {
                        text
                    } else {
                        muted_fg
                    }))
                })
                .when(active, |el| el.text_color(text))
                .on_click(move |_, _, cx| {
                    entity_for_sort.update(cx, |this, cx| {
                        this.cycle_sort(column);
                        cx.notify();
                    });
                })
        };

        // F-6：图片预览浮层（遮罩 + 居中卡片）。
        // 已回传图片字节时显示大图（ObjectFit::Contain 等比缩放），
        // 否则显示占位说明与「打开所在邮件」跳转。
        let preview_overlay = if let Some(preview) = self.preview.as_ref() {
            let attachment_id = preview.attachment_id;
            let message_id = self
                .items
                .iter()
                .find(|item| item.id == attachment_id)
                .map(|item| item.message_id);
            let filename = preview.filename.clone();
            let status = preview.status.clone();
            let image_ids: Vec<u32> = self
                .cached_items
                .iter()
                .filter(|item| item.is_image)
                .map(|item| item.attachment_id)
                .collect();
            let position = image_ids.iter().position(|id| *id == attachment_id);
            let can_nav = image_ids.len() > 1 && position.is_some();
            let nav_label = position.map(|idx| format!("{} / {}", idx + 1, image_ids.len()));
            let saving = self.saving_ids.contains(&attachment_id);
            let error = self.item_errors.get(&attachment_id).cloned();
            let demo_mode = self.demo_mode;
            div()
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .size_full()
                .bg(black().opacity(0.5))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.preview = None;
                        cx.notify();
                    }),
                )
                .child(
                    h_flex().size_full().items_center().justify_center().child(
                        v_flex()
                            .bg(p.surface)
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(p.border)
                            .shadow_xl()
                            .p_3()
                            .gap_2()
                            .w(px(720.0))
                            .max_w_full()
                            .max_h(px(560.0))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(text)
                                                    .truncate()
                                                    .child(SharedString::from(filename)),
                                            )
                                            .when_some(nav_label, |row, label| {
                                                row.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(muted_fg)
                                                        .child(SharedString::from(label)),
                                                )
                                            }),
                                    )
                                    .child(
                                        Button::new("gallery-preview-close")
                                            .ghost()
                                            .compact()
                                            .icon(IconName::Close)
                                            .tooltip("关闭预览")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.preview = None;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(match status {
                                GalleryPreviewStatus::Loaded(image) => img(image)
                                    .object_fit(ObjectFit::Contain)
                                    .flex_1()
                                    .min_h_0()
                                    .rounded(px(6.0))
                                    .into_any_element(),
                                GalleryPreviewStatus::Loading => v_flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .py_8()
                                    .child(
                                        Icon::new(IconName::Image)
                                            .with_size(px(32.0))
                                            .text_color(muted_fg),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .child("正在加载图片预览…"),
                                    )
                                    .into_any_element(),
                                GalleryPreviewStatus::Unsupported => v_flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .py_8()
                                    .child(
                                        Icon::new(IconName::Image)
                                            .with_size(px(32.0))
                                            .text_color(muted_fg),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .child("当前格式或演示模式暂不支持内联预览"),
                                    )
                                    .into_any_element(),
                                GalleryPreviewStatus::Failed(reason) => v_flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .py_8()
                                    .child(
                                        Icon::new(IconName::TriangleAlert)
                                            .with_size(px(28.0))
                                            .text_color(p.danger),
                                    )
                                    .child(div().text_xs().text_color(p.danger).child(reason))
                                    .when(!demo_mode, |el| {
                                        el.child(
                                            Button::new("gallery-preview-retry")
                                                .primary()
                                                .compact()
                                                .label("重试")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(ref mut pr) = this.preview {
                                                        pr.status = GalleryPreviewStatus::Loading;
                                                    }
                                                    cx.emit(GalleryEvent::PreviewImage(
                                                        attachment_id,
                                                    ));
                                                    cx.notify();
                                                })),
                                        )
                                    })
                                    .into_any_element(),
                            })
                            .when_some(error, |card, err| {
                                card.child(
                                    div()
                                        .w_full()
                                        .text_xs()
                                        .text_color(p.danger)
                                        .truncate()
                                        .child(err),
                                )
                            })
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(h_flex().items_center().gap_1().when(can_nav, |row| {
                                        row.child(
                                            Button::new("gallery-preview-prev")
                                                .ghost()
                                                .compact()
                                                .icon(IconName::ArrowLeft)
                                                .tooltip("上一张图片")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.step_preview_image(-1, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("gallery-preview-next")
                                                .ghost()
                                                .compact()
                                                .icon(IconName::ArrowRight)
                                                .tooltip("下一张图片")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.step_preview_image(1, cx);
                                                })),
                                        )
                                    }))
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new("gallery-preview-save")
                                                    .outline()
                                                    .compact()
                                                    .disabled(demo_mode || saving)
                                                    .icon(IconName::Download)
                                                    .label(if saving {
                                                        "保存中…"
                                                    } else {
                                                        "保存"
                                                    })
                                                    .tooltip(if demo_mode {
                                                        "演示模式下不支持导出真实附件"
                                                    } else if saving {
                                                        "正在保存附件…"
                                                    } else {
                                                        "保存附件"
                                                    })
                                                    .on_click(cx.listener(move |_, _, _, cx| {
                                                        cx.emit(GalleryEvent::SaveAttachment(
                                                            attachment_id,
                                                        ));
                                                        cx.notify();
                                                    })),
                                            )
                                            .when_some(message_id, |row, msg_id| {
                                                row.child(
                                                    Button::new("gallery-preview-locate")
                                                        .outline()
                                                        .compact()
                                                        .label("打开所在邮件")
                                                        .icon(IconName::ExternalLink)
                                                        .on_click(cx.listener(
                                                            move |_, _, _, cx| {
                                                                cx.emit(
                                                                    GalleryEvent::LocateMessage(
                                                                        msg_id,
                                                                    ),
                                                                );
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                            }),
                                    ),
                            ),
                    ),
                )
        } else {
            div()
        };

        v_flex()
            .size_full()
            .bg(canvas)
            // 顶部栏 48px：图标 + 标题 + 搜索框 + 账号筛选 + 计数。
            .child(
                h_flex()
                    .h(px(HEADER_HEIGHT))
                    .flex_shrink_0()
                    .px_3()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(border)
                    .bg(surface)
                    .child(
                        Icon::new(IconName::Paperclip)
                            .with_size(px(16.0))
                            .text_color(muted_fg),
                    )
                    .child(
                        div()
                            .text_base()
                            .font_weight(gpui_kit::FontWeight::BOLD)
                            .text_color(text)
                            .child("附件总览"),
                    )
                    .child(
                        div()
                            .w(px(280.0))
                            .flex_shrink_0()
                            .child(Input::new(&self.search_input)),
                    )
                    .child(filter_button)
                    // F-6：网格 / 列表视图切换。
                    .child(grid_btn)
                    .child(list_btn)
                    .child(
                        h_flex()
                            .flex_1()
                            .h_full()
                            .pr(px(144.0))
                            .items_center()
                            .window_control_area(WindowControlArea::Drag)
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child(SharedString::from(format!(
                                        "共 {total} 个附件，当前显示 {visible_len} 个"
                                    ))),
                            ),
                    ),
            )
            // 表头（列表视图）：文件名 / 大小 / 日期可点击排序。
            .when(!self.view_grid, |el| {
                el.child(
                    h_flex()
                        .h(px(30.0))
                        .flex_shrink_0()
                        .mx_2()
                        .px_3()
                        .gap_2()
                        .items_center()
                        .border_b_1()
                        .border_color(border)
                        .text_xs()
                        .text_color(muted_fg)
                        .child(div().w(px(18.0)).flex_shrink_0())
                        .child(sort_header(GallerySortColumn::Filename))
                        .child(div().w(px(COL_SENDER_W)).flex_shrink_0().child("发件人"))
                        .child(div().w(px(COL_SUBJECT_W)).flex_shrink_0().child("邮件主题"))
                        .child(sort_header(GallerySortColumn::Size))
                        .child(sort_header(GallerySortColumn::Date))
                        .child(div().w(px(COL_ACTIONS_W)).flex_shrink_0().child("操作")),
                )
            })
            // 附件行 / 卡片网格（virtualized `uniform_list`）。列表行点击即「定位到原邮件」；
            // 网格卡片：图片附件点击预览，其余定位到原邮件。
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .when(visible_len == 0, |el| {
                        el.child(
                            v_flex()
                                .size_full()
                                .items_center()
                                .justify_center()
                                .gap_2()
                                .child(
                                    Icon::new(IconName::Paperclip)
                                        .with_size(px(28.0))
                                        .text_color(muted_fg),
                                )
                                .child(div().text_sm().text_color(muted_fg).child(if total == 0 {
                                    "暂无附件"
                                } else {
                                    "无匹配的附件"
                                })),
                        )
                    })
                    .when(visible_len > 0 && self.view_grid, |el| {
                        el.child(
                            uniform_list(
                                "gallery-grid-uniform",
                                grid_row_len,
                                cx.processor(
                                    move |this, range: std::ops::Range<usize>, _window, cx| {
                                        let p = crate::theme::current(cx);
                                        let mut missing_ids = Vec::new();
                                        let rows = range
                                            .filter_map(|row_ix| {
                                                let item_indices =
                                                    this.cached_grid_rows.get(row_ix)?;
                                                for &item_ix in item_indices {
                                                    if let Some(item) =
                                                        this.cached_items.get(item_ix)
                                                    {
                                                        if item.downloaded
                                                            && item.is_image
                                                            && !this
                                                                .thumbnails
                                                                .contains_key(&item.attachment_id)
                                                            && !this
                                                                .requested_thumbnails
                                                                .contains(&item.attachment_id)
                                                            && !missing_ids
                                                                .contains(&item.attachment_id)
                                                        {
                                                            missing_ids.push(item.attachment_id);
                                                        }
                                                    }
                                                }
                                                Some(gallery_grid_row(
                                                    row_ix,
                                                    item_indices,
                                                    this,
                                                    &p,
                                                    cx,
                                                ))
                                            })
                                            .collect();
                                        if !missing_ids.is_empty() {
                                            let entity = cx.entity();
                                            cx.defer(move |cx| {
                                                entity.update(cx, |this, cx| {
                                                    for id in missing_ids {
                                                        if !this.thumbnails.contains_key(&id)
                                                            && this.requested_thumbnails.insert(id)
                                                        {
                                                            cx.emit(
                                                                GalleryEvent::RequestThumbnail(id),
                                                            );
                                                        }
                                                    }
                                                });
                                            });
                                        }
                                        rows
                                    },
                                ),
                            )
                            .size_full()
                            .p_2()
                            .with_sizing_behavior(ListSizingBehavior::Auto)
                            .track_scroll(&self.grid_scroll_handle),
                        )
                        .child(Scrollbar::vertical(&self.grid_scroll_handle))
                    })
                    .when(visible_len > 0 && !self.view_grid, |el| {
                        el.child(
                            uniform_list(
                                "gallery-list-uniform",
                                visible_len,
                                cx.processor(
                                    move |this, range: std::ops::Range<usize>, _window, cx| {
                                        let p = crate::theme::current(cx);
                                        range
                                            .filter_map(|ix| {
                                                let item = this.cached_items.get(ix)?;
                                                let saving =
                                                    this.saving_ids.contains(&item.attachment_id);
                                                let error = this
                                                    .item_errors
                                                    .get(&item.attachment_id)
                                                    .cloned();
                                                Some(gallery_list_row(item, saving, error, &p, cx))
                                            })
                                            .collect()
                                    },
                                ),
                            )
                            .size_full()
                            .py_1()
                            .with_sizing_behavior(ListSizingBehavior::Auto)
                            .track_scroll(&self.list_scroll_handle),
                        )
                        .child(Scrollbar::vertical(&self.list_scroll_handle))
                    }),
            )
            // WP-10：底部 ActionBar（对齐原版 `src/ui/attachments_gallery.rs:329-485`）：
            // 视图切换 + 账号筛选 + 文件夹范围 Popover + 7 种文件类型筛选 + 缩略图尺寸滑块 + 数量统计。
            .child(
                h_flex()
                    .h(px(FOOTER_HEIGHT))
                    .flex_shrink_0()
                    .px_3()
                    .gap_2()
                    .items_center()
                    .border_t_1()
                    .border_color(border)
                    .bg(surface)
                    .child(
                        Button::new("gallery-folders-scope")
                            .outline()
                            .compact()
                            .icon(IconName::Folder)
                            .label(match (self.include_archive, self.include_other) {
                                (true, true) => "全部文件夹",
                                (true, false) => "收件箱 + 归档",
                                (false, true) => "收件箱 + 其他",
                                (false, false) => "仅收件箱",
                            })
                            .selected(self.folders_popover_open)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.folders_popover_open = !this.folders_popover_open;
                                cx.notify();
                            })),
                    )
                    .child({
                        let current_type = self.type_filter;
                        let entity_type = entity.clone();
                        Button::new("gallery-type-filter")
                            .outline()
                            .compact()
                            .label(current_type.label())
                            .icon(IconName::ChevronDown)
                            .dropdown_menu(move |mut menu, _, _| {
                                for kind in GalleryTypeFilter::ALL {
                                    let entity_item = entity_type.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(kind.label())
                                            .when(current_type == kind, |item| {
                                                item.icon(Icon::new(IconName::Check))
                                            })
                                            .on_click(move |_, _, cx| {
                                                entity_item.update(cx, |this, cx| {
                                                    this.type_filter = kind;
                                                    this.rebuild_view_model();
                                                    this.request_visible_thumbnails(cx);
                                                    cx.notify();
                                                });
                                            }),
                                    );
                                }
                                menu
                            })
                    })
                    .when(self.view_grid, |bar| {
                        let ratio = ((self.thumb_size - THUMB_SIZE_MIN)
                            / (THUMB_SIZE_MAX - THUMB_SIZE_MIN))
                            .clamp(0.0, 1.0);
                        bar.child(
                            h_flex()
                                .ml_2()
                                .gap_1()
                                .items_center()
                                .child(
                                    Button::new("gallery-thumb-smaller")
                                        .ghost()
                                        .compact()
                                        .label("－")
                                        .tooltip("缩小缩略图")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.thumb_size = (this.thumb_size - THUMB_SIZE_STEP)
                                                .clamp(THUMB_SIZE_MIN, THUMB_SIZE_MAX);
                                            this.cached_grid_cols = 0;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .w(px(72.0))
                                        .h(px(6.0))
                                        .rounded(px(9999.0))
                                        .bg(border)
                                        .overflow_hidden()
                                        .child(div().w(px(72.0 * ratio)).h_full().bg(p.accent)),
                                )
                                .child(
                                    Button::new("gallery-thumb-larger")
                                        .ghost()
                                        .compact()
                                        .label("＋")
                                        .tooltip("放大缩略图")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.thumb_size = (this.thumb_size + THUMB_SIZE_STEP)
                                                .clamp(THUMB_SIZE_MIN, THUMB_SIZE_MAX);
                                            this.cached_grid_cols = 0;
                                            cx.notify();
                                        })),
                                )
                                .child(div().text_xs().text_color(muted_fg).child(
                                    SharedString::from(format!("{:.0}px", self.thumb_size)),
                                )),
                        )
                    }),
            )
            // WP-10 文件夹范围 Popover（位于左下角 ActionBar 上方）。
            .when(self.folders_popover_open, |root| {
                root.child(
                    v_flex()
                        .absolute()
                        .bottom(px(FOOTER_HEIGHT + 8.0))
                        .left(px(96.0))
                        .w(px(260.0))
                        .p_3()
                        .gap_2()
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(border)
                        .bg(p.surface_raised)
                        .shadow_lg()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(text)
                                        .child("附件扫描文件夹范围"),
                                )
                                .child(
                                    Button::new("gallery-folders-close")
                                        .ghost()
                                        .compact()
                                        .icon(IconName::Close)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.folders_popover_open = false;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            Button::new("gallery-scope-archive")
                                .outline()
                                .compact()
                                .w_full()
                                .selected(self.include_archive)
                                .label(if self.include_archive {
                                    "✓ 包含「归档」文件夹"
                                } else {
                                    "包含「归档」文件夹"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.include_archive = !this.include_archive;
                                    this.rebuild_view_model();
                                    this.request_visible_thumbnails(cx);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("gallery-scope-other")
                                .outline()
                                .compact()
                                .w_full()
                                .selected(self.include_other)
                                .label(if self.include_other {
                                    "✓ 包含其他自定义文件夹"
                                } else {
                                    "包含其他自定义文件夹"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.include_other = !this.include_other;
                                    this.rebuild_view_model();
                                    this.request_visible_thumbnails(cx);
                                    cx.notify();
                                })),
                        ),
                )
            })
            // F-6 图片预览浮层（页内居中，遮罩点击关闭）。
            .relative()
            .when(self.preview.is_some(), |root| root.child(preview_overlay))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycle_index_wraps_both_directions() {
        assert_eq!(cycle_index(0, 3, -1), Some(2));
        assert_eq!(cycle_index(2, 3, 1), Some(0));
        assert_eq!(cycle_index(1, 3, 1), Some(2));
        assert_eq!(cycle_index(0, 0, 1), None);
    }

    #[test]
    fn format_size_uses_b_kb_mb() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1024 * 1024), "1.0 MB");
        assert_eq!(format_size(1024 * 1024 + 512 * 1024), "1.5 MB");
    }

    #[test]
    fn icon_for_mime_covers_common_types() {
        assert!(matches!(icon_for_mime("image/png"), IconName::Image));
        assert!(matches!(
            icon_for_mime("application/pdf"),
            IconName::FileText
        ));
        assert!(matches!(
            icon_for_mime("application/zip"),
            IconName::FileArchive
        ));
        assert!(matches!(
            icon_for_mime("application/octet-stream"),
            IconName::File
        ));
    }

    #[test]
    fn image_format_for_mime_maps_common_bitmaps() {
        assert_eq!(image_format_for_mime("image/png"), Some(ImageFormat::Png));
        assert_eq!(image_format_for_mime("IMAGE/JPEG"), Some(ImageFormat::Jpeg));
        assert_eq!(image_format_for_mime("image/gif"), Some(ImageFormat::Gif));
        assert_eq!(image_format_for_mime("image/webp"), Some(ImageFormat::Webp));
        // SVG 不支持预览渲染，回退占位说明。
        assert_eq!(image_format_for_mime("image/svg+xml"), None);
        assert_eq!(image_format_for_mime("application/pdf"), None);
    }

    #[test]
    fn type_filter_categorizes_seven_types() {
        assert!(GalleryTypeFilter::Images.matches("image/png", "photo.png"));
        assert!(GalleryTypeFilter::Pdfs.matches("application/pdf", "doc.pdf"));
        assert!(GalleryTypeFilter::Documents.matches("text/plain", "notes.txt"));
        assert!(GalleryTypeFilter::Archives.matches("application/zip", "bundle.zip"));
        assert!(GalleryTypeFilter::AudioVideo.matches("video/mp4", "clip.mp4"));
        assert!(GalleryTypeFilter::Other.matches("application/octet-stream", "data.bin"));
        assert!(!GalleryTypeFilter::Images.matches("application/pdf", "doc.pdf"));
    }

    fn sample_attachment(
        id: u32,
        folder_role: Option<&str>,
        folder_path: &str,
        filename: &str,
        size_bytes: usize,
    ) -> CachedAttachment {
        CachedAttachment {
            id,
            message_id: id * 10,
            account_id: 1,
            folder_path: folder_path.to_string(),
            folder_role: folder_role.map(str::to_string),
            filename: filename.to_string(),
            mime_type: "application/pdf".to_string(),
            size_bytes,
            downloaded: true,
            sender: "alice@example.com".to_string(),
            subject: "Subject".to_string(),
            date_ts: id as i64,
            date_display: "2026-12-01".to_string(),
        }
    }

    #[test]
    fn folder_scope_filters_inbox_archive_and_other_roles() {
        // 收件箱始终保留（含仅收件箱模式）。
        assert!(attachment_matches_folder_scope(
            Some("inbox"),
            "INBOX",
            false,
            false
        ));
        assert!(attachment_matches_folder_scope(None, "INBOX", false, false));

        // 归档由 include_archive 控制。
        assert!(attachment_matches_folder_scope(
            Some("archive"),
            "Archive",
            true,
            false
        ));
        assert!(!attachment_matches_folder_scope(
            Some("archive"),
            "Archive",
            false,
            true
        ));
        assert!(!attachment_matches_folder_scope(
            None,
            "已归档",
            false,
            true
        ));
        assert!(attachment_matches_folder_scope(
            None,
            "INBOX.Archive",
            true,
            false
        ));
        assert!(!attachment_matches_folder_scope(
            None,
            "INBOX.Archive",
            false,
            true
        ));
        assert!(attachment_matches_folder_scope(
            None,
            "[Gmail]/All Mail",
            true,
            false
        ));
        assert!(!attachment_matches_folder_scope(
            None,
            "[Gmail]/All Mail",
            false,
            true
        ));
        assert!(attachment_matches_folder_scope(
            None,
            "[Gmail]/所有邮件",
            true,
            false
        ));
        assert!(!attachment_matches_folder_scope(
            None,
            "[Gmail]/所有邮件",
            false,
            true
        ));

        // 已发送 / 自定义文件夹等由 include_other 控制。
        assert!(attachment_matches_folder_scope(
            Some("sent"),
            "Sent",
            false,
            true
        ));
        assert!(!attachment_matches_folder_scope(
            Some("sent"),
            "Sent",
            true,
            false
        ));
        assert!(!attachment_matches_folder_scope(
            None,
            "Work/Projects",
            true,
            false
        ));
        assert!(attachment_matches_folder_scope(
            None,
            "Work/Projects",
            false,
            true
        ));
    }

    #[test]
    fn build_gallery_view_models_applies_scope_and_sorting() {
        let items = vec![
            sample_attachment(1, Some("inbox"), "INBOX", "b.pdf", 200),
            sample_attachment(2, Some("archive"), "Archive", "a.pdf", 100),
            sample_attachment(3, None, "Work/Projects", "c.pdf", 300),
        ];

        // 仅收件箱：只留 inbox。
        let inbox_only = build_gallery_view_models(
            &items,
            None,
            GalleryTypeFilter::All,
            false,
            false,
            "",
            None,
            true,
        );
        assert_eq!(inbox_only.len(), 1);
        assert_eq!(inbox_only[0].attachment_id, 1);

        // 收件箱 + 归档：按文件名升序排列。
        let inbox_archive = build_gallery_view_models(
            &items,
            None,
            GalleryTypeFilter::All,
            true,
            false,
            "",
            Some(GallerySortColumn::Filename),
            true,
        );
        let ids: Vec<u32> = inbox_archive.iter().map(|i| i.attachment_id).collect();
        assert_eq!(ids, vec![2, 1]);
    }

    #[test]
    fn grid_chunking_groups_items_by_column_count() {
        assert_eq!(compute_grid_columns(500.0, 140.0), 3);
        assert_eq!(compute_grid_columns(100.0, 140.0), 1);
        assert!(chunk_indices(0, 3).is_empty());
        assert_eq!(chunk_indices(5, 2), vec![vec![0, 1], vec![2, 3], vec![4]]);
    }
}
