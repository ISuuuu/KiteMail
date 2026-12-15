//! 左栏（方案文档第三节 1.1）：
//! - 顶部栏 48px：居中 `KiteMail` 粗体标题 + 菜单按钮（同步按钮在列表顶栏）
//!   （账号管理 / 显示隐藏账号列表 / 全屏 / 切换亮暗主题 / 偏好设置 /
//!   命令面板 Ctrl+K / 键盘快捷键 F1 / 关于，分组顺序对齐原版主菜单）。
//! - 「写邮件」分割按钮：全宽蓝色主按钮（38px 高、圆角 8px、accent 色），
//!   存在草稿模板时右侧紧贴 28px 下拉小箭头（从模板新建，见 [`compose_templates`]）。
//! - 统一导航区（34px 高、圆角 8、左图标 + 名称 + 右侧未读数胶囊）：
//!   收件箱 / 已加星标 / 已发送 / 草稿箱 / 归档 / 发件箱待处理。
//!   WP-07：≥2 个启用账号时，收件箱 / 已发送 / 草稿箱 / 归档行左侧显示
//!   旋转小箭头，点击展开各账号对应文件夹的子行（账号彩色圆点 + 未读数）。
//! - 收藏分区（WP-07 Favorites）：收藏的文件夹列表，右键「收藏」添加。
//! - 账号折叠分组：彩色头像（角上未读小蓝圈）+ 账号名 + 邮箱小字 +
//!   折叠箭头（刷新 / 设置 / 新建文件夹 / 移除账号等操作收口至账号右键菜单，
//!   对齐 Linux 版）；展开先列标准角色文件夹，随后直接平级列出自定义文件夹
//!   并按 IMAP 分隔符构建多级树（WP-07），每行带完整右键菜单。
//! - 底部固定区：联系人、附件入口。

use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::base::{transition, ResizeHandleRenderer, ResizeHandleState, Transition};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{
    ContextMenu, ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem,
};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::resizable::{resize_handle, HandleEdge};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::Icon;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable, Selectable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, Anchor, AnyElement, App, AppContext, Axis, Context, Div, DragMoveEvent, Entity,
    Global, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, WindowControlArea,
};
use kitemail_mail_core::config::{
    self, AccountConfig, AuthBackend, SidebarFolderRef, SidebarFolderRole, SpecialFoldersConfig,
};
use kitemail_mail_core::{FolderSummary, OutboxItem, OutboxStatus};

use crate::app::{
    CurrentView, FolderActionPrompt, HylkiApp, MainContentView, PopupOcclusionSource,
    ReaderPosition, SidebarDrag, SidebarSplitDrag,
};
use crate::theme;
use crate::ui::avatar;
use crate::ui::effective_state::EffectiveSidebar;
use crate::ui::toast::ToastKind;

/// 左栏默认宽度（方案文档：230 ~ 250px；L-2 起可拖拽调整为 180~280，持久化到偏好）。
pub(crate) const SIDEBAR_WIDTH: f32 = 240.0;
/// 顶部栏高度。
const HEADER_HEIGHT: f32 = 48.0;
/// 导航行高度。
const NAV_ROW_HEIGHT: f32 = 34.0;

/// 未读 / 计数胶囊（柔和区分普通与告警状态）。
fn count_pill(
    n: u32,
    selected: bool,
    danger: bool,
    palette: &theme::HylkiPalette,
) -> gpui_kit::Div {
    div()
        .rounded_full()
        .px_1p5()
        .min_w(px(20.0))
        .h(px(18.0))
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .font_weight(gpui_kit::FontWeight::BOLD)
        .child(SharedString::from(if n > 999 {
            "999+".to_string()
        } else {
            n.to_string()
        }))
        .when(danger, |pill| {
            pill.bg(palette.danger).text_color(palette.accent_fg)
        })
        .when(!danger && selected, |pill| {
            pill.bg(palette.accent).text_color(palette.accent_fg)
        })
        .when(!danger && !selected, |pill| {
            pill.bg(palette.accent).text_color(palette.accent_fg)
        })
}

/// 根据文件夹路径或中文名挑选语义图标。
fn folder_icon(path: &str, name: &str) -> IconName {
    let p = path.to_ascii_uppercase();
    if p == "INBOX" || name.contains("收件箱") {
        IconName::Inbox
    } else if p.contains("SENT") || name.contains("已发送") {
        IconName::Send
    } else if p.contains("DRAFT") || name.contains("草稿") {
        IconName::FilePen
    } else if p.contains("ARCHIVE") || name.contains("归档") {
        IconName::Archive
    } else if p.contains("TRASH") || p.contains("DELETED") || name.contains("已删除") {
        IconName::Trash
    } else if p.contains("JUNK") || p.contains("SPAM") || name.contains("垃圾") {
        IconName::TriangleAlert
    } else {
        IconName::Folder
    }
}

// ---------------------------------------------------------------------------
// WP-07：文件夹角色分类与多级树纯逻辑（对齐 Linux `src/ui/sidebar/tree.rs`
// 的语义：按已列出祖先计算父子，分隔符严格后代判定）。
// ---------------------------------------------------------------------------

/// 标准角色文件夹（含用户右键「指定特殊角色」指派的角色）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FolderRole {
    Inbox,
    Drafts,
    Sent,
    Archive,
    Junk,
    Trash,
}

impl FolderRole {
    /// 偏好持久化的角色键（`sidebar_special_roles.role`）。
    fn from_key(key: &str) -> Option<Self> {
        match key {
            "inbox" => Some(Self::Inbox),
            "drafts" => Some(Self::Drafts),
            "sent" => Some(Self::Sent),
            "archive" => Some(Self::Archive),
            "junk" => Some(Self::Junk),
            "trash" => Some(Self::Trash),
            _ => None,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Drafts => "drafts",
            Self::Sent => "sent",
            Self::Archive => "archive",
            Self::Junk => "junk",
            Self::Trash => "trash",
        }
    }

    /// 右键「指定特殊角色」子菜单的展示名。
    fn label(self) -> &'static str {
        match self {
            Self::Inbox => "收件箱",
            Self::Drafts => "草稿箱",
            Self::Sent => "已发送",
            Self::Archive => "归档",
            Self::Junk => "垃圾邮件",
            Self::Trash => "已删除",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Inbox => IconName::Inbox,
            Self::Drafts => IconName::FilePen,
            Self::Sent => IconName::Send,
            Self::Archive => IconName::Archive,
            Self::Junk => IconName::TriangleAlert,
            Self::Trash => IconName::Trash,
        }
    }
}

fn special_folder_path_for_role(sf: &SpecialFoldersConfig, role: FolderRole) -> Option<&str> {
    let raw = match role {
        FolderRole::Inbox => return None,
        FolderRole::Drafts => sf.drafts.trim(),
        FolderRole::Sent => sf.sent.trim(),
        FolderRole::Archive => sf.archive.trim(),
        FolderRole::Junk => sf.junk.trim(),
        FolderRole::Trash => sf.trash.trim(),
    };
    (!raw.is_empty()).then_some(raw)
}

fn clear_special_folder_role_for_path(sf: &mut SpecialFoldersConfig, path: &str) -> bool {
    let mut changed = false;
    for slot in [
        &mut sf.sent,
        &mut sf.drafts,
        &mut sf.trash,
        &mut sf.junk,
        &mut sf.archive,
    ] {
        if !slot.trim().is_empty() && slot.trim().eq_ignore_ascii_case(path.trim()) {
            slot.clear();
            changed = true;
        }
    }
    changed
}

fn set_special_folder_role(sf: &mut SpecialFoldersConfig, role: FolderRole, path: &str) -> bool {
    let mut changed = clear_special_folder_role_for_path(sf, path);
    let target = match role {
        FolderRole::Inbox => return changed,
        FolderRole::Drafts => &mut sf.drafts,
        FolderRole::Sent => &mut sf.sent,
        FolderRole::Archive => &mut sf.archive,
        FolderRole::Junk => &mut sf.junk,
        FolderRole::Trash => &mut sf.trash,
    };
    if target != path {
        *target = path.to_string();
        changed = true;
    }
    changed
}

fn update_account_special_folder_role(
    accounts: &mut [AccountConfig],
    account_id: u32,
    path: &str,
    role: Option<FolderRole>,
) -> Option<AccountConfig> {
    let acc = accounts.iter_mut().find(|a| a.id == account_id)?;
    let changed = match role {
        Some(target) => set_special_folder_role(&mut acc.special_folders, target, path),
        None => clear_special_folder_role_for_path(&mut acc.special_folders, path),
    };
    changed.then(|| acc.clone())
}

fn update_prefs_special_roles(
    special_roles: &mut Vec<SidebarFolderRole>,
    account_id: u32,
    path: &str,
    role: Option<FolderRole>,
) {
    let target_key = role.map(FolderRole::key);
    special_roles.retain(|r| {
        !(r.account_id == account_id
            && (r.path.eq_ignore_ascii_case(path) || target_key == Some(r.role.as_str())))
    });
    if let Some(target) = role {
        special_roles.push(SidebarFolderRole {
            account_id,
            path: path.to_string(),
            role: target.key().to_string(),
        });
    }
}

/// 显式指派的角色：优先读取账号级 `AccountConfig.special_folders`（单一真相源），
/// 其次回落 `prefs.sidebar_special_roles`（支持 `Inbox` 及历史偏好记录）。
fn assigned_role_for_folder(
    account_id: u32,
    path: &str,
    special_folders: Option<&SpecialFoldersConfig>,
    special_roles: &[SidebarFolderRole],
) -> Option<FolderRole> {
    if let Some(sf) = special_folders {
        for role in [
            FolderRole::Sent,
            FolderRole::Drafts,
            FolderRole::Archive,
            FolderRole::Junk,
            FolderRole::Trash,
        ] {
            if special_folder_path_for_role(sf, role)
                .is_some_and(|configured| path.eq_ignore_ascii_case(configured))
            {
                return Some(role);
            }
        }
    }
    if let Some(role) = special_roles
        .iter()
        .find(|r| r.account_id == account_id && r.path.eq_ignore_ascii_case(path))
        .and_then(|r| FolderRole::from_key(&r.role))
    {
        let overridden_elsewhere = special_folders
            .and_then(|sf| special_folder_path_for_role(sf, role))
            .is_some_and(|configured| !configured.eq_ignore_ascii_case(path));
        if !overridden_elsewhere {
            return Some(role);
        }
    }
    None
}

/// 文件夹角色分类：先看显式覆盖映射（`AccountConfig.special_folders` / 右键指派），
/// 再按 IMAP 路径 / 显示名推断（匹配规则与 [`folder_icon`] 一致）。
fn classified_role(
    account_id: u32,
    path: &str,
    name: &str,
    special_folders: Option<&SpecialFoldersConfig>,
    special_roles: &[SidebarFolderRole],
) -> Option<FolderRole> {
    if let Some(role) = assigned_role_for_folder(account_id, path, special_folders, special_roles) {
        return Some(role);
    }
    intrinsic_role(path, name)
}

/// 按 IMAP 路径 / 显示名推断标准角色（未指定特殊角色时使用）。
fn intrinsic_role(path: &str, name: &str) -> Option<FolderRole> {
    let p = path.to_ascii_uppercase();
    if p == "INBOX" || name.contains("收件箱") {
        Some(FolderRole::Inbox)
    } else if p.contains("DRAFT") || name.contains("草稿") {
        Some(FolderRole::Drafts)
    } else if p.contains("SENT") || name.contains("已发送") {
        Some(FolderRole::Sent)
    } else if p.contains("ARCHIVE") || name.contains("归档") {
        Some(FolderRole::Archive)
    } else if p.contains("TRASH") || p.contains("DELETED") || name.contains("已删除") {
        Some(FolderRole::Trash)
    } else if p.contains("JUNK") || p.contains("SPAM") || name.contains("垃圾") {
        Some(FolderRole::Junk)
    } else {
        None
    }
}

/// 推断 IMAP 层级分隔符：任一路径含 `/` 优先取 `/`，其次 `.`（Dovecot 风格
/// `INBOX.Sub`），都没有则视为平铺。
fn detect_delimiter(paths: &[&str]) -> Option<char> {
    if paths.iter().any(|p| p.contains('/')) {
        Some('/')
    } else if paths.iter().any(|p| p.contains('.')) {
        Some('.')
    } else {
        None
    }
}

/// `child` 是否为 `parent` 在服务器分隔符下的严格后代（对齐 Linux
/// `path_is_under`：按字节比较分隔符边界，`v1.2` 在 `/` 服务器上不是
/// `v1` 的子级）。
fn path_is_under(child: &str, parent: &str, delim: char) -> bool {
    let (c, p) = (child.as_bytes(), parent.as_bytes());
    c.len() > p.len() && c[p.len()] == delim as u8 && c[..p.len()].eq_ignore_ascii_case(p)
}

/// 自定义文件夹的最近已列出祖先（对齐 Linux `custom_parent`：父子关系按
/// 「已列出文件夹」计算，保持命名空间前缀诚实——`INBOX.Clients` 在未列出
/// `INBOX` 自定义项的账号上是顶层文件夹）。
fn custom_tree_parent(path: &str, listed: &[&str], delim: Option<char>) -> Option<String> {
    let d = delim?;
    listed
        .iter()
        .filter(|g| **g != path && path_is_under(path, g, d))
        .max_by_key(|g| g.len())
        .map(|g| (*g).to_string())
}

/// 树深度：其他已列出文件夹中多少个是其祖先（对齐 Linux `folder_depth`）。
fn folder_depth(path: &str, listed: &[&str], delim: Option<char>) -> usize {
    let Some(d) = delim else { return 0 };
    listed
        .iter()
        .filter(|g| **g != path && path_is_under(path, g, d))
        .count()
}

/// 是否存在已列出的子文件夹（决定渲染折叠箭头）。
fn has_listed_children(path: &str, listed: &[&str], delim: Option<char>) -> bool {
    let Some(d) = delim else { return false };
    listed
        .iter()
        .any(|g| *g != path && path_is_under(g, path, d))
}

/// 自定义文件夹的树序（深度优先；同级按叶子显示名排序，对齐 Linux 默认
/// NameAsc）。父节点未列出的文件夹按名次序原地保留。
fn order_custom_tree(customs: &[&str], delim: Option<char>) -> Vec<String> {
    let leaf = |p: &str| -> String {
        match delim {
            Some(d) if p.contains(d) => p.rsplit(d).next().unwrap_or(p).to_string(),
            _ => p.to_string(),
        }
    };
    let mut sorted: Vec<&str> = customs.to_vec();
    sorted.sort_by(|a, b| {
        leaf(a)
            .to_lowercase()
            .cmp(&leaf(b).to_lowercase())
            .then_with(|| (*a).cmp(*b))
    });
    let mut emitted: Vec<String> = Vec::with_capacity(sorted.len());
    let mut remaining: Vec<&str> = sorted;
    while !remaining.is_empty() {
        // 依次取「父节点已输出（或无父）」的最靠前项，得到深度优先顺序。
        let at = remaining
            .iter()
            .position(|p| match custom_tree_parent(p, customs, delim) {
                None => true,
                Some(parent) => emitted.iter().any(|e| e == &parent),
            });
        match at {
            Some(i) => emitted.push(remaining.remove(i).to_string()),
            // 父链成环（不应发生）时兜底按名次序追加，保证不丢文件夹。
            None => emitted.extend(remaining.drain(..).map(String::from)),
        }
    }
    emitted
}

/// 账号文件夹分区：标准角色文件夹（含用户指定角色）在前，其余为自定义
/// 文件夹；两组均保持服务端列出顺序。`hidden`（账号 + 路径）中的文件夹整行
/// 剔除（其子级在树计算时重新挂到最近可见祖先下，对齐 Linux 隐藏语义）。
fn partition_folders<'a>(
    account_id: u32,
    folders: &'a [FolderSummary],
    special_folders: Option<&SpecialFoldersConfig>,
    special_roles: &[SidebarFolderRole],
    hidden: &[String],
) -> (Vec<(&'a FolderSummary, FolderRole)>, Vec<&'a FolderSummary>) {
    // 审计第 7 项：隐藏列表取自该账号的 `AccountConfig.hidden_folders`（键为远端完整路径），
    // 与文件夹显示名无关，因此不同账号下的同名文件夹互不影响。
    let is_hidden = |path: &str| hidden.iter().any(|h| h == path);
    let mut roles = Vec::new();
    let mut customs = Vec::new();
    for f in folders {
        if is_hidden(&f.path) {
            continue;
        }
        match classified_role(account_id, &f.path, &f.name, special_folders, special_roles) {
            Some(role) => roles.push((f, role)),
            None => customs.push(f),
        }
    }
    (roles, customs)
}

/// 统一视图子行对应的账号角色文件夹（该账号没有对应文件夹时不出现在子行中）。
/// 已加星标（Starred）无对应服务器文件夹且 Windows 端暂无按账号的统一星标
/// 查询，因此该行不提供子行（数据源不存在时优雅降级）。
fn unified_subrow_folder(
    view: FolderRole,
    account_id: u32,
    folders: &[FolderSummary],
    special_folders: Option<&SpecialFoldersConfig>,
    special_roles: &[SidebarFolderRole],
) -> Option<FolderSummary> {
    folders
        .iter()
        .find(|f| {
            assigned_role_for_folder(account_id, &f.path, special_folders, special_roles)
                == Some(view)
        })
        .or_else(|| {
            folders.iter().find(|f| {
                classified_role(account_id, &f.path, &f.name, special_folders, special_roles)
                    == Some(view)
            })
        })
        .cloned()
}

// ---------------------------------------------------------------------------
// WP-07：侧边栏会话级展开状态（统一子行 / 收藏分区 / 自定义文件夹树）。
// 对齐原版「折叠状态由应用层保存」的语义；本工作包落在进程内全局状态、
// 不持久化（重启后全部展开），避免触碰 app.rs 的 HylkiApp 字段（WP-03
// 并行实施期间冻结）。
// ---------------------------------------------------------------------------

/// 侧边栏会话级 UI 状态（gpui 全局；缺省即全部展开、统一子行收起）。
#[derive(Clone, Debug, Default)]
pub(crate) struct SidebarUiState {
    /// 用户手动展开过的统一行（nav row id，如 `"nav-inbox"`）。
    unified_expanded: HashSet<&'static str>,
    /// 用户手动收起过的统一行（专注「折叠统一视图行」关闭时的默认展开态）。
    unified_collapsed: HashSet<&'static str>,
    /// 收藏分区是否折叠（默认展开）。
    favorites_collapsed: bool,
    /// 筛选文件夹分区是否折叠（默认展开）。
    filtered_collapsed: bool,
    /// 智能文件夹分区是否折叠（默认展开）。
    smart_collapsed: bool,
    /// 标签分区是否折叠（默认展开）。
    tags_collapsed: bool,
    /// 折叠的自定义文件夹树节点（账号 id, IMAP 路径；默认展开）。
    tree_collapsed: HashSet<(u32, String)>,
}

impl SidebarUiState {
    /// 统一行的账号子行是否展开：手动改过就以手动为准，否则跟随有效状态的
    /// 「折叠统一视图行」（专注模式默认折叠）。
    fn unified_row_expanded(&self, row_id: &'static str, fold_unified: bool) -> bool {
        if self.unified_expanded.contains(row_id) {
            true
        } else if self.unified_collapsed.contains(row_id) {
            false
        } else {
            !fold_unified
        }
    }
}

impl Global for SidebarUiState {}

/// 读取侧边栏会话级状态（缺失时返回默认值）。
fn sidebar_ui_state(cx: &App) -> SidebarUiState {
    cx.try_global::<SidebarUiState>()
        .cloned()
        .unwrap_or_default()
}

/// 原地修改侧边栏会话级状态（读出-修改-写回；调用方需随后 `cx.notify()`）。
fn mutate_sidebar_ui_state(cx: &mut App, f: impl FnOnce(&mut SidebarUiState)) {
    let mut state = cx
        .try_global::<SidebarUiState>()
        .cloned()
        .unwrap_or_default();
    f(&mut state);
    cx.set_global(state);
}

/// 节点是否因某个已列出祖先被折叠而隐藏（对齐 Linux `hidden_by_collapse`）。
fn hidden_by_collapsed_ancestors(
    account_id: u32,
    path: &str,
    listed: &[&str],
    delim: Option<char>,
    collapsed: &HashSet<(u32, String)>,
) -> bool {
    let mut current = Some(path.to_string());
    while let Some(p) = current {
        let parent = match custom_tree_parent(&p, listed, delim) {
            Some(parent) => parent,
            None => return false,
        };
        if collapsed.contains(&(account_id, parent.clone())) {
            return true;
        }
        current = Some(parent);
    }
    false
}

/// 写信模板列表（Split Compose Button 的数据源，按钮仅在非空时渲染）。
fn compose_templates(app: &HylkiApp) -> &[kitemail_mail_core::MailTemplate] {
    &app.templates
}

const OUTBOX_ERROR_COLLAPSE_CHARS: usize = 48;

/// 判断发件箱失败原因是否属于必须修改内容才能重发的错误（如收件人格式无效、缺附件等）。
pub(crate) fn outbox_error_needs_edit(last_error: &str) -> bool {
    last_error.contains("地址格式无效")
        || last_error.contains("地址不能为空")
        || last_error.contains("Recipient address is empty")
        || last_error.contains("读取附件失败")
        || last_error.contains("缺少公钥")
}

/// 统一导航行：图标 + 名称 + 右侧胶囊（34px 高、圆角 8px，柔和选中态避免与中栏撞色）。
fn nav_row(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    count: Option<(u32, bool)>,
    selected: bool,
    palette: &theme::HylkiPalette,
) -> Stateful<Div> {
    let mut row = h_flex()
        .id(id)
        .h(px(NAV_ROW_HEIGHT))
        .px_2()
        .gap_2()
        .items_center()
        .rounded(px(8.0))
        .cursor_pointer()
        .hover(|s| s.bg(palette.accent_soft()))
        .when(selected, |el| el.bg(palette.accent_soft()));

    row = row.child(Icon::new(icon).with_size(px(16.0)).text_color(if selected {
        palette.accent
    } else {
        palette.text_muted
    }));
    row = row.child(
        div()
            .flex_1()
            .text_sm()
            .truncate()
            .font_weight(if selected {
                gpui_kit::FontWeight::SEMIBOLD
            } else {
                gpui_kit::FontWeight::NORMAL
            })
            .text_color(if selected {
                palette.accent
            } else {
                palette.text
            })
            .child(SharedString::from(label)),
    );
    if let Some((n, danger)) = count {
        if n > 0 {
            row = row.child(count_pill(n, selected, danger, palette));
        }
    }
    row
}

// ---------------------------------------------------------------------------
// WP-07：统一行账号子行、收藏分区与文件夹树的渲染辅助。
// ---------------------------------------------------------------------------

/// 统一行左侧的展开小箭头（独立点击目标，不触发行选中；`▸`/`▾` 旋转切换）。
fn subrow_expander(
    row_id: &'static str,
    expanded: bool,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> Stateful<Div> {
    let muted = p.text_muted;
    let soft = p.accent_soft();
    div()
        .id(SharedString::from(format!("exp-{row_id}")))
        .w(px(18.0))
        .h(px(NAV_ROW_HEIGHT))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(soft))
        .child(
            Icon::new(if expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .with_size(px(13.0))
            .text_color(muted),
        )
        .on_click(cx.listener(move |_, _, _, cx| {
            // 手动切换优先于「折叠统一视图行」给出的默认态，因此两个集合互斥。
            mutate_sidebar_ui_state(cx, |s| {
                if expanded {
                    s.unified_expanded.remove(row_id);
                    s.unified_collapsed.insert(row_id);
                } else {
                    s.unified_collapsed.remove(row_id);
                    s.unified_expanded.insert(row_id);
                }
            });
            cx.notify();
        }))
}

/// 无子行的统一行的箭头占位（保持图标列对齐，对齐 Linux `TREE_EXPANDER_WIDTH`
/// 叶子占位的做法）。
fn expander_spacer() -> Div {
    div().w(px(18.0)).h(px(NAV_ROW_HEIGHT)).flex_shrink_0()
}

/// 统一行的账号子行（账号彩色圆点 + 名称 + 未读数；点击选中该账号对应文件夹）。
fn unified_subrow(
    app: &HylkiApp,
    acc: &AccountConfig,
    folder: &FolderSummary,
    show_unread: bool,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> Stateful<Div> {
    let acc_id = acc.id;
    let folder_id = folder.id;
    let path = folder.path.clone();
    let unread = folder.unread_count;
    let dot = avatar::account_accent_color(&acc.email, acc.color.as_deref());
    let is_selected =
        app.current_view == CurrentView::AccountFolder && app.selected_folder_id == folder_id;
    let (text, accent, soft) = (p.text, p.accent, p.accent_soft());
    h_flex()
        .id(SharedString::from(format!(
            "unified-subrow-{acc_id}-{folder_id}"
        )))
        .h(px(26.0))
        .pl(px(34.0))
        .pr_2()
        .gap_2()
        .items_center()
        .rounded(px(8.0))
        .cursor_pointer()
        .hover(move |s| s.bg(soft))
        .when(is_selected, |row| row.bg(soft))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.select_folder(acc_id, folder_id, path.clone(), cx);
        }))
        .child(div().rounded_full().size(px(8.0)).flex_shrink_0().bg(dot))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .truncate()
                .text_color(if is_selected { accent } else { text })
                .font_weight(if is_selected {
                    gpui_kit::FontWeight::SEMIBOLD
                } else {
                    gpui_kit::FontWeight::NORMAL
                })
                .child(SharedString::from(acc.display_label())),
        )
        .when(unread > 0 && show_unread, |row| {
            row.child(count_pill(unread, is_selected, false, p))
        })
}

/// 统一行整块：左侧展开箭头（≥2 启用账号时）+ 行本体 + 账号子行列表。
#[allow(clippy::too_many_arguments)]
fn unified_row_with_subrows(
    app: &HylkiApp,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
    row_id: &'static str,
    icon: IconName,
    label: &'static str,
    count: Option<(u32, bool)>,
    show_unread: bool,
    selected: bool,
    multi_account: bool,
    expanded: bool,
    subrows: &[(&AccountConfig, FolderSummary)],
    on_select: impl Fn(&mut HylkiApp, &mut Context<HylkiApp>) + Copy + 'static,
    context_menu: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
) -> gpui_kit::AnyElement {
    let has_subrows = multi_account && !subrows.is_empty();
    v_flex()
        .gap_0p5()
        .child(
            h_flex()
                .gap_0p5()
                .items_center()
                .when(has_subrows, |row| {
                    row.child(subrow_expander(row_id, expanded, p, cx))
                })
                .when(!has_subrows && multi_account, |row| {
                    row.child(expander_spacer())
                })
                .child(
                    nav_row(
                        row_id,
                        icon,
                        label,
                        if expanded && has_subrows { None } else { count },
                        selected,
                        p,
                    )
                    .flex_1()
                    .on_click(cx.listener(move |this, _, _, cx| on_select(this, cx)))
                    .context_menu(context_menu),
                ),
        )
        .when(expanded && has_subrows, |col| {
            col.children(
                subrows
                    .iter()
                    .map(|(acc, folder)| unified_subrow(app, acc, folder, show_unread, p, cx)),
            )
        })
        .into_any_element()
}

/// 收藏分区（WP-07 Favorites）：分区头（星标 + 名称 + 折叠箭头）+ 收藏文件夹行。
/// 收藏数据来自偏好 `sidebar_favorite_folders`（右键「收藏」写入），行右侧
/// 显示该文件夹未读数；无收藏时整个分区由调用方隐藏（空态降级）。
fn favorites_section(
    app: &HylkiApp,
    favorites: &[(AccountConfig, FolderSummary)],
    p: &theme::HylkiPalette,
    ui: &SidebarUiState,
    cx: &mut Context<HylkiApp>,
) -> Div {
    let collapsed = ui.favorites_collapsed;
    let (text, accent, muted, soft, gold) = (
        p.text,
        p.accent,
        p.text_muted,
        p.accent_soft(),
        theme::star_gold(),
    );
    let entity = cx.entity();
    let demo_mode = app.demo_mode;
    v_flex()
        .gap_0p5()
        .child(
            h_flex()
                .id("fav-header")
                .h(px(NAV_ROW_HEIGHT))
                .px_2()
                .gap_2()
                .items_center()
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(soft))
                .on_click(cx.listener(|_, _, _, cx| {
                    mutate_sidebar_ui_state(cx, |s| s.favorites_collapsed = !s.favorites_collapsed);
                    cx.notify();
                }))
                .child(
                    Icon::new(IconName::Star)
                        .with_size(px(15.0))
                        .text_color(gold),
                )
                .child(
                    div()
                        .flex_1()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(text)
                        .child("收藏"),
                )
                .child(
                    Icon::new(if collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .with_size(px(14.0))
                    .text_color(muted),
                ),
        )
        .when(!collapsed, |col| {
            col.children(favorites.iter().map(|(acc, folder)| {
                let acc_id = acc.id;
                let folder_id = folder.id;
                let path = folder.path.clone();
                let name = folder.name.clone();
                let unread = folder.unread_count;
                let dot = avatar::account_accent_color(&acc.email, acc.color.as_deref());
                let is_selected = app.current_view == CurrentView::AccountFolder
                    && app.selected_folder_id == folder_id;
                let menu_entity = entity.clone();
                h_flex()
                    .id(SharedString::from(format!("fav-{acc_id}-{folder_id}")))
                    .h(px(NAV_ROW_HEIGHT))
                    .pl(px(24.0))
                    .pr_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(soft))
                    .when(is_selected, |row| row.bg(soft))
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, _, _, cx| {
                            this.select_folder(acc_id, folder_id, path.clone(), cx);
                        }
                    }))
                    .child(div().rounded_full().size(px(8.0)).flex_shrink_0().bg(dot))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .truncate()
                            .text_color(if is_selected { accent } else { text })
                            .font_weight(if is_selected {
                                gpui_kit::FontWeight::SEMIBOLD
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .child(SharedString::from(name)),
                    )
                    .when(unread > 0, |row| {
                        row.child(count_pill(unread, is_selected, false, p))
                    })
                    .context_menu(move |menu, _, _| {
                        let menu_entity = menu_entity.clone();
                        if demo_mode {
                            return menu
                                .item(PopupMenuItem::new("全部标为已读").disabled(true))
                                .item(PopupMenuItem::new("刷新此文件夹").disabled(true))
                                .item(PopupMenuItem::new("移出收藏").disabled(true));
                        }
                        menu.item(PopupMenuItem::new("全部标为已读").on_click({
                            let e = menu_entity.clone();
                            let path = path.clone();
                            move |_, _, cx| {
                                e.update(cx, |this, cx| {
                                    this.mark_folder_all_read(acc_id, folder_id, path.clone(), cx);
                                });
                            }
                        }))
                        .item(PopupMenuItem::new("刷新此文件夹").on_click({
                            let e = menu_entity.clone();
                            let path = path.clone();
                            move |_, _, cx| {
                                e.update(cx, |this, cx| {
                                    this.refresh_folder(acc_id, folder_id, path.clone(), cx);
                                });
                            }
                        }))
                        .item(PopupMenuItem::new("移出收藏").on_click({
                            let e = menu_entity.clone();
                            let path = path.clone();
                            move |_, _, cx| {
                                e.update(cx, |this, cx| {
                                    this.mutate_preferences(cx, |prefs| {
                                        prefs.sidebar_favorite_folders.retain(|r| {
                                            !(r.account_id == acc_id && r.path == path)
                                        });
                                    });
                                });
                            }
                        }))
                    })
            }))
        })
}

/// 筛选文件夹分区（WP-07 Filtered Folders）：快捷筛选入口（未读 / 带附件 / 已加星标）。
fn filtered_section(
    app: &HylkiApp,
    p: &theme::HylkiPalette,
    ui: &SidebarUiState,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::Div {
    let collapsed = ui.filtered_collapsed;
    let soft = p.accent_soft();
    let text = p.text;
    let muted = p.text_muted;
    let accent = p.accent;
    let items: [(&'static str, IconName, &'static str, &'static str); 3] = [
        ("filt-unread", IconName::Mail, "未读邮件", "is:unread"),
        (
            "filt-attachment",
            IconName::Paperclip,
            "带附件",
            "has:attachment",
        ),
        ("filt-starred", IconName::Star, "已加星标", "is:starred"),
    ];
    let current_q = app.search_query.trim();
    v_flex()
        .pb_1()
        .gap_0p5()
        .child(
            h_flex()
                .id("filtered-section-header")
                .h(px(30.0))
                .px_2()
                .gap_2()
                .items_center()
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(soft))
                .on_click(cx.listener(|_, _, _, cx| {
                    mutate_sidebar_ui_state(cx, |s| s.filtered_collapsed = !s.filtered_collapsed);
                    cx.notify();
                }))
                .child(
                    Icon::new(IconName::Search)
                        .with_size(px(14.0))
                        .text_color(muted),
                )
                .child(
                    div()
                        .flex_1()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(text)
                        .child("筛选文件夹"),
                )
                .child(
                    Icon::new(if collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .with_size(px(14.0))
                    .text_color(muted),
                ),
        )
        .when(!collapsed, |col| {
            col.children(items.into_iter().map(|(id, icon, label, query)| {
                let selected = current_q.eq_ignore_ascii_case(query);
                h_flex()
                    .id(id)
                    .h(px(NAV_ROW_HEIGHT))
                    .pl(px(24.0))
                    .pr_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(soft))
                    .when(selected, |r| r.bg(soft))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_sidebar_query_shortcut(
                            query.to_string(),
                            None,
                            None,
                            window,
                            cx,
                        );
                    }))
                    .child(Icon::new(icon).with_size(px(14.0)).text_color(if selected {
                        accent
                    } else {
                        muted
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .truncate()
                            .text_color(if selected { accent } else { text })
                            .child(label),
                    )
            }))
        })
}

/// 智能文件夹分区（WP-07 Smart Folders）：基于保存的搜索表达式一键过滤。
fn smart_folders_section(
    app: &HylkiApp,
    p: &theme::HylkiPalette,
    ui: &SidebarUiState,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::Div {
    let collapsed = ui.smart_collapsed;
    let soft = p.accent_soft();
    let text = p.text;
    let muted = p.text_muted;
    let accent = p.accent;
    v_flex()
        .pb_1()
        .gap_0p5()
        .child(
            h_flex()
                .id("smart-section-header")
                .h(px(30.0))
                .px_2()
                .gap_2()
                .items_center()
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(soft))
                .on_click(cx.listener(|_, _, _, cx| {
                    mutate_sidebar_ui_state(cx, |s| s.smart_collapsed = !s.smart_collapsed);
                    cx.notify();
                }))
                .child(
                    Icon::new(IconName::Folder)
                        .with_size(px(14.0))
                        .text_color(muted),
                )
                .child(
                    div()
                        .flex_1()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(text)
                        .child("智能文件夹"),
                )
                .child(
                    Icon::new(if collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .with_size(px(14.0))
                    .text_color(muted),
                ),
        )
        .when(!collapsed, |col| {
            col.children(app.prefs.smart_folders.iter().map(|sf| {
                let folder_id = sf.id;
                let name = sf.name.clone();
                let icon = crate::app::smart_folder_icon(&sf.icon);
                // 选中态按智能文件夹 ID 比较（不再比较查询文本）。
                let selected = app.active_smart_folder_id == Some(folder_id);
                h_flex()
                    .id(("smart-folder", folder_id))
                    .h(px(NAV_ROW_HEIGHT))
                    .pl(px(24.0))
                    .pr_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(soft))
                    .when(selected, |r| r.bg(soft))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_smart_folder(folder_id, window, cx);
                    }))
                    .child(Icon::new(icon).with_size(px(14.0)).text_color(if selected {
                        accent
                    } else {
                        muted
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .truncate()
                            .text_color(if selected { accent } else { text })
                            .child(SharedString::from(name)),
                    )
            }))
        })
}

/// 标签分区（WP-07 Tags）：彩色圆点 + 标签名，点一下选中过滤，再点一下取消选中。
fn tags_section(
    app: &HylkiApp,
    p: &theme::HylkiPalette,
    ui: &SidebarUiState,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::Div {
    let collapsed = ui.tags_collapsed;
    let soft = p.accent_soft();
    let text = p.text;
    let muted = p.text_muted;
    let accent = p.accent;
    let active_tag = app.active_tag_filter.as_deref();
    v_flex()
        .pb_1()
        .gap_0p5()
        .child(
            h_flex()
                .id("tags-section-header")
                .h(px(30.0))
                .px_2()
                .gap_2()
                .items_center()
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(soft))
                .on_click(cx.listener(|_, _, _, cx| {
                    mutate_sidebar_ui_state(cx, |s| s.tags_collapsed = !s.tags_collapsed);
                    cx.notify();
                }))
                .child(
                    Icon::new(IconName::Tag)
                        .with_size(px(14.0))
                        .text_color(muted),
                )
                .child(
                    div()
                        .flex_1()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(text)
                        .child("标签"),
                )
                .child(
                    Icon::new(if collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .with_size(px(14.0))
                    .text_color(muted),
                ),
        )
        .when(!collapsed, |col| {
            col.children(app.available_tags.iter().map(|tag| {
                let selected =
                    active_tag.is_some_and(|active| active.eq_ignore_ascii_case(&tag.name));
                let dot = avatar::parse_hex_color(&tag.color).unwrap_or(accent);
                let name = tag.name.clone();
                let click_name = name.clone();
                h_flex()
                    .id(("sidebar-tag", tag.id))
                    .h(px(NAV_ROW_HEIGHT))
                    .pl(px(24.0))
                    .pr_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(soft))
                    .when(selected, |r| r.bg(soft))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_sidebar_tag_filter(click_name.clone(), cx);
                    }))
                    .child(div().rounded_full().size(px(8.0)).flex_shrink_0().bg(dot))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .truncate()
                            .text_color(if selected { accent } else { text })
                            .child(SharedString::from(name)),
                    )
            }))
        })
}

/// WP-07 侧边栏文件夹右键操作内联确认条（新建子文件夹 / 重命名 / 删除确认）。
fn folder_action_prompt_bar(
    app: &HylkiApp,
    action: &FolderActionPrompt,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::Div {
    let (title, needs_input, is_danger) = match action {
        FolderActionPrompt::CreateSubfolder { parent_path, .. } => (
            if parent_path.is_empty() {
                "新建文件夹".to_string()
            } else {
                format!("在「{parent_path}」下新建")
            },
            true,
            false,
        ),
        FolderActionPrompt::RenameFolder { current_name, .. } => {
            (format!("重命名「{current_name}」"), true, false)
        }
        FolderActionPrompt::DeleteFolder { folder_name, .. } => {
            (format!("确认删除「{folder_name}」？"), false, true)
        }
    };
    v_flex()
        .mx_2()
        .my_1()
        .p_2()
        .gap_1p5()
        .rounded(px(8.0))
        .border_1()
        .border_color(if is_danger { p.danger } else { p.border })
        .bg(p.surface_raised)
        .child(
            div()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(if is_danger { p.danger } else { p.text })
                .truncate()
                .child(SharedString::from(title)),
        )
        .when(needs_input, |el| {
            el.child(Input::new(&app.folder_action_input))
        })
        .when_some(app.folder_action_error.as_ref(), |el, err| {
            el.child(div().text_xs().text_color(p.danger).child(err.clone()))
        })
        .child(
            h_flex()
                .justify_end()
                .gap_1()
                .child(
                    Button::new("folder-action-cancel")
                        .ghost()
                        .compact()
                        .label("取消")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_folder_action(cx);
                        })),
                )
                .child(
                    Button::new("folder-action-confirm")
                        .primary()
                        .compact()
                        .disabled(app.folder_action_busy)
                        .label(if app.folder_action_busy {
                            "处理中…"
                        } else if is_danger {
                            "删除"
                        } else {
                            "确定"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_folder_action(cx);
                        })),
                ),
        )
}

/// 树折叠箭头槽宽度（与 `tree_chevron` 保持一致）。
const TREE_CHEVRON_WIDTH: f32 = 18.0;
/// 带折叠箭头行中箭头与文件夹行本体的水平间距。
const TREE_CHEVRON_GAP: f32 = 2.0;

/// 自定义文件夹树节点的折叠箭头（独立点击目标；行本体负责选中）。
fn tree_chevron(
    acc_id: u32,
    folder: &FolderSummary,
    expanded: bool,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> Stateful<Div> {
    let path = folder.path.clone();
    let muted = p.text_muted;
    let soft = p.accent_soft();
    div()
        .id(SharedString::from(format!(
            "tree-chev-{acc_id}-{}",
            folder.id
        )))
        .w(px(TREE_CHEVRON_WIDTH))
        .h(px(NAV_ROW_HEIGHT))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(soft))
        .child(
            Icon::new(if expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .with_size(px(13.0))
            .text_color(muted),
        )
        .on_click(cx.listener(move |_, _, _, cx| {
            mutate_sidebar_ui_state(cx, |s| {
                if !s.tree_collapsed.remove(&(acc_id, path.clone())) {
                    s.tree_collapsed.insert((acc_id, path.clone()));
                }
            });
            cx.notify();
        }))
}

/// 文件夹右键菜单（对齐 Linux `folder_menu_items` 的 Windows 可用集）：
/// 全部标为已读 / 刷新 / 收藏；自定义文件夹另有 新建子文件夹 / 重命名 /
/// 删除（后端待接线，先禁用占位）/ 隐藏文件夹 / 指定特殊角色；
/// 垃圾与已删除可清空。
fn assign_sidebar_special_role(
    app: &mut HylkiApp,
    account_id: u32,
    path: &str,
    role: Option<FolderRole>,
    cx: &mut Context<HylkiApp>,
) {
    if let Some(updated_account) =
        update_account_special_folder_role(&mut app.accounts, account_id, path, role)
    {
        if !app.demo_mode {
            if let Err(e) = config::upsert_account_in(&config::data_dir(), updated_account) {
                app.push_settings_or_main_toast(
                    "special-folders-save-fail",
                    ToastKind::Error,
                    e,
                    None,
                    cx,
                );
            }
        }
    }
    app.mutate_preferences(cx, |prefs| {
        update_prefs_special_roles(&mut prefs.sidebar_special_roles, account_id, path, role);
    });
    if matches!(
        app.current_view,
        CurrentView::Unread
            | CurrentView::Sent
            | CurrentView::Archive
            | CurrentView::Junk
            | CurrentView::Trash
    ) {
        app.reload_current_page(cx);
    }
}

#[allow(clippy::too_many_arguments)]
fn folder_context_menu(
    menu: PopupMenu,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
    app_entity: Entity<HylkiApp>,
    demo_mode: bool,
    acc_id: u32,
    folder_id: u32,
    folder_path: String,
    folder_name: String,
    favorite: bool,
    is_custom: bool,
    is_trash_or_junk: bool,
    is_graph: bool,
    assigned_role: Option<FolderRole>,
) -> PopupMenu {
    if demo_mode {
        // 演示模式：均为真实账号动作，全部禁用（与行内按钮惯例一致）。
        return menu
            .item(PopupMenuItem::new("全部标为已读").disabled(true))
            .item(PopupMenuItem::new("刷新此文件夹").disabled(true))
            .item(PopupMenuItem::new(if favorite { "移出收藏" } else { "收藏" }).disabled(true));
    }
    let mut menu = menu
        .item(PopupMenuItem::new("全部标为已读").on_click({
            let e = app_entity.clone();
            let path = folder_path.clone();
            move |_, _, cx| {
                e.update(cx, |this, cx| {
                    this.mark_folder_all_read(acc_id, folder_id, path.clone(), cx);
                });
            }
        }))
        .item(PopupMenuItem::new("刷新此文件夹").on_click({
            let e = app_entity.clone();
            let path = folder_path.clone();
            move |_, _, cx| {
                e.update(cx, |this, cx| {
                    this.refresh_folder(acc_id, folder_id, path.clone(), cx);
                });
            }
        }))
        .item(
            PopupMenuItem::new(if favorite { "移出收藏" } else { "收藏" }).on_click({
                let e = app_entity.clone();
                let path = folder_path.clone();
                move |_, _, cx| {
                    e.update(cx, |this, cx| {
                        this.mutate_preferences(cx, |prefs| {
                            prefs
                                .sidebar_favorite_folders
                                .retain(|r| !(r.account_id == acc_id && r.path == path));
                            if !favorite {
                                prefs.sidebar_favorite_folders.push(SidebarFolderRef {
                                    account_id: acc_id,
                                    path: path.clone(),
                                });
                            }
                        });
                    });
                }
            }),
        );
    if is_custom {
        let delimiter = if folder_path.contains('.') && !folder_path.contains('/') {
            '.'
        } else {
            '/'
        };
        menu = menu
            .separator()
            .item(
                PopupMenuItem::new("新建子文件夹…")
                    .disabled(is_graph)
                    .on_click({
                        let e = app_entity.clone();
                        let path = folder_path.clone();
                        move |_, window, cx| {
                            e.update(cx, |this, cx| {
                                this.begin_create_subfolder(
                                    acc_id,
                                    path.clone(),
                                    delimiter,
                                    window,
                                    cx,
                                );
                            });
                        }
                    }),
            )
            .item(PopupMenuItem::new("重命名…").disabled(is_graph).on_click({
                let e = app_entity.clone();
                let path = folder_path.clone();
                let name = folder_name.clone();
                move |_, window, cx| {
                    e.update(cx, |this, cx| {
                        this.begin_rename_folder(
                            acc_id,
                            folder_id,
                            path.clone(),
                            name.clone(),
                            window,
                            cx,
                        );
                    });
                }
            }))
            .item(PopupMenuItem::new("删除…").disabled(is_graph).on_click({
                let e = app_entity.clone();
                let path = folder_path.clone();
                let name = folder_name.clone();
                move |_, _, cx| {
                    e.update(cx, |this, cx| {
                        this.begin_delete_folder(acc_id, folder_id, path.clone(), name.clone(), cx);
                    });
                }
            }))
            .item(PopupMenuItem::new("隐藏文件夹").on_click({
                let e = app_entity.clone();
                let path = folder_path.clone();
                move |_, _, cx| {
                    e.update(cx, |this, cx| {
                        // 审计第 7 项：右键隐藏与账号表单、恢复入口共用同一个保存操作，
                        // 写入账号配置后两条侧栏渲染路径立即刷新。
                        this.set_folder_hidden(acc_id, &path, true, cx);
                    });
                }
            }))
            .submenu("指定特殊角色", window, cx, {
                let e = app_entity.clone();
                let path = folder_path.clone();
                move |sub, _, _| {
                    let mut sub = sub;
                    for role in [
                        FolderRole::Inbox,
                        FolderRole::Drafts,
                        FolderRole::Sent,
                        FolderRole::Archive,
                        FolderRole::Junk,
                        FolderRole::Trash,
                    ] {
                        let e = e.clone();
                        let path = path.clone();
                        sub = sub.item(
                            PopupMenuItem::new(role.label())
                                .checked(assigned_role == Some(role))
                                .on_click(move |_, _, cx| {
                                    e.update(cx, |this, cx| {
                                        assign_sidebar_special_role(
                                            this,
                                            acc_id,
                                            &path,
                                            Some(role),
                                            cx,
                                        );
                                    });
                                }),
                        );
                    }
                    if assigned_role.is_some() {
                        let e = e.clone();
                        let path = path.clone();
                        sub = sub.item(PopupMenuItem::new("清除指定角色").on_click(
                            move |_, _, cx| {
                                e.update(cx, |this, cx| {
                                    assign_sidebar_special_role(this, acc_id, &path, None, cx);
                                });
                            },
                        ));
                    }
                    sub
                }
            });
    }
    if is_trash_or_junk {
        menu = menu.separator().item(
            // Graph（Outlook OAuth）账号暂无批量清空能力，禁用「清空文件夹」。
            PopupMenuItem::new("清空文件夹…")
                .disabled(is_graph)
                .on_click({
                    let e = app_entity.clone();
                    let name = folder_name.clone();
                    move |_, _, cx| {
                        e.update(cx, |this, cx| {
                            this.request_empty_folder(
                                acc_id,
                                folder_id,
                                folder_path.clone(),
                                name.clone(),
                                cx,
                            );
                        });
                    }
                }),
        );
    }
    menu
}

/// 文件夹行本体左侧内边距（保证有无折叠箭头时图标左起点严格对齐）。
fn folder_row_left_padding(depth: usize, has_leading_chevron: bool) -> f32 {
    if has_leading_chevron {
        4.0
    } else {
        28.0 + depth as f32 * 16.0
    }
}

/// 带前置折叠箭头父级行外层容器的左侧内边距：
/// `tree_parent_row_left_padding(d) + TREE_CHEVRON_WIDTH + TREE_CHEVRON_GAP + folder_row_left_padding(d, true)`
/// 与无箭头行的 `folder_row_left_padding(d, false)` 完全相等。
fn tree_parent_row_left_padding(depth: usize) -> f32 {
    4.0 + depth as f32 * 16.0
}

/// 账号内文件夹行（角色与自定义共用）：图标 + 名称 + 计数 + 完整右键菜单。
/// `role` 为 `Some` 时按角色图标渲染（含右键「指定特殊角色」指派的角色）；
/// `depth` 为多级树缩进层级（自定义文件夹）；`has_leading_chevron` 表示行前是否
/// 挂有 `tree_chevron` 折叠箭头（此时由外层容器承担深度缩进）。
#[allow(clippy::too_many_arguments)]
fn account_folder_row(
    app: &HylkiApp,
    acc_id: u32,
    folder: &FolderSummary,
    role: Option<FolderRole>,
    depth: usize,
    has_leading_chevron: bool,
    p: &theme::HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> ContextMenu<Stateful<Div>> {
    let folder_id = folder.id;
    let folder_path = folder.path.clone();
    let folder_name = folder.name.clone();
    // 仅在「账号文件夹」视图下高亮具体文件夹行。
    let is_selected =
        folder_id == app.selected_folder_id && app.current_view == CurrentView::AccountFolder;
    let unread = folder.unread_count;
    let total = folder.total_count as u32;
    let icon = role
        .map(FolderRole::icon)
        .unwrap_or_else(|| folder_icon(&folder.path, &folder.name));
    let is_trash_or_junk = matches!(role, Some(FolderRole::Trash | FolderRole::Junk)) || {
        let up = folder.path.to_ascii_uppercase();
        up.contains("TRASH")
            || up.contains("DELETED")
            || folder.name.contains("已删除")
            || up.contains("JUNK")
            || up.contains("SPAM")
            || folder.name.contains("垃圾")
    };
    let acc_cfg = app.accounts.iter().find(|a| a.id == acc_id);
    // Graph（Outlook OAuth）账号暂无批量清空能力，禁用「清空文件夹」。
    let is_graph = acc_cfg
        .map(|a| a.auth_backend == AuthBackend::MicrosoftGraphOAuth2)
        .unwrap_or(false);
    let favorite = app
        .prefs
        .sidebar_favorite_folders
        .iter()
        .any(|r| r.account_id == acc_id && r.path == folder.path);
    // 显式指定的角色（AccountConfig.special_folders 为主，兼容旧偏好 sidebar_special_roles）。
    let assigned_role = assigned_role_for_folder(
        acc_id,
        &folder.path,
        acc_cfg.map(|a| &a.special_folders),
        &app.prefs.sidebar_special_roles,
    );
    let menu_entity = cx.entity();
    let (text, accent, muted_fg, soft) = (p.text, p.accent, p.text_muted, p.accent_soft());
    let demo_mode = app.demo_mode;
    h_flex()
        .id(("folder", folder_id))
        .h(px(NAV_ROW_HEIGHT))
        .pl(px(folder_row_left_padding(depth, has_leading_chevron)))
        .pr_2()
        .gap_2()
        .items_center()
        .rounded(px(8.0))
        .cursor_pointer()
        .hover(move |s| s.bg(soft))
        .when(is_selected, |row| row.bg(soft))
        .on_click(cx.listener({
            let folder_path = folder_path.clone();
            move |this, _, _, cx| {
                this.select_folder(acc_id, folder_id, folder_path.clone(), cx);
            }
        }))
        .child(
            Icon::new(icon)
                .with_size(px(15.0))
                .text_color(if is_selected { accent } else { muted_fg }),
        )
        .child(
            div()
                .flex_1()
                .text_sm()
                .truncate()
                .font_weight(if is_selected {
                    gpui_kit::FontWeight::SEMIBOLD
                } else {
                    gpui_kit::FontWeight::NORMAL
                })
                .text_color(if is_selected { accent } else { text })
                .child(SharedString::from(folder_name.clone())),
        )
        .when(unread > 0, |row| {
            row.child(count_pill(unread, is_selected, false, p))
        })
        .when(unread == 0 && total > 0, |row| {
            row.child(
                div()
                    .text_xs()
                    .text_color(if is_selected { accent } else { muted_fg })
                    .child(SharedString::from(total.to_string())),
            )
        })
        .context_menu(move |menu, window, cx| {
            folder_context_menu(
                menu,
                window,
                cx,
                menu_entity.clone(),
                demo_mode,
                acc_id,
                folder_id,
                folder_path.clone(),
                folder_name.clone(),
                favorite,
                role.is_none(),
                is_trash_or_junk,
                is_graph,
                assigned_role,
            )
        })
}

/// 账号头右键菜单规格（由账号配置与文件夹状态派生，便于单测）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct AccountContextMenuSpec {
    account_id: u32,
    account_label: String,
    inbox_target: Option<(u32, String)>,
    delimiter: char,
    is_graph: bool,
    hidden_count: usize,
    demo_mode: bool,
}

/// 生成账号右键菜单所需的纯逻辑规格（对齐 Linux `attach_account_menu`）。
fn account_context_menu_spec(
    acc: &AccountConfig,
    folders: &[FolderSummary],
    special_roles: &[SidebarFolderRole],
    hidden_folders: &[String],
    demo_mode: bool,
) -> AccountContextMenuSpec {
    let paths: Vec<&str> = folders.iter().map(|f| f.path.as_str()).collect();
    let inbox_target = unified_subrow_folder(
        FolderRole::Inbox,
        acc.id,
        folders,
        Some(&acc.special_folders),
        special_roles,
    )
    .map(|f| (f.id, f.path));
    let delimiter = detect_delimiter(&paths).unwrap_or('/');
    let is_graph = acc.auth_backend == AuthBackend::MicrosoftGraphOAuth2;
    // 审计第 7 项：隐藏数量直接取该账号的 `AccountConfig.hidden_folders`。
    let hidden_count = hidden_folders.len();
    AccountContextMenuSpec {
        account_id: acc.id,
        account_label: acc.display_label(),
        inbox_target,
        delimiter,
        is_graph,
        hidden_count,
        demo_mode,
    }
}

/// 构造账号右键菜单（宽栏账号头与折叠窄轨头像共用）。
fn account_context_menu(
    menu: PopupMenu,
    app_entity: Entity<HylkiApp>,
    spec: AccountContextMenuSpec,
) -> PopupMenu {
    let acc_id = spec.account_id;
    if spec.demo_mode {
        let mut menu = menu;
        if spec.inbox_target.is_some() {
            menu = menu.item(PopupMenuItem::new("收件箱全部标为已读").disabled(true));
        }
        return menu
            .item(PopupMenuItem::new("刷新此账号").disabled(true))
            .separator()
            .item(PopupMenuItem::new("账号设置…").disabled(true))
            .item(PopupMenuItem::new("移除账号…").disabled(true));
    }

    let mut menu = menu;
    if let Some((inbox_id, inbox_path)) = spec.inbox_target.clone() {
        let e_read = app_entity.clone();
        menu = menu.item(
            PopupMenuItem::new("收件箱全部标为已读").on_click(move |_, _, cx| {
                let path = inbox_path.clone();
                e_read.update(cx, |this, cx| {
                    this.mark_folder_all_read(acc_id, inbox_id, path, cx);
                });
            }),
        );
    }
    let e_sync = app_entity.clone();
    let e_new = app_entity.clone();
    let e_cfg = app_entity.clone();
    let e_remove = app_entity.clone();
    let delimiter = spec.delimiter;
    let label_for_remove = spec.account_label.clone();

    menu = menu
        .item(PopupMenuItem::new("刷新此账号").on_click(move |_, _, cx| {
            e_sync.update(cx, |this, cx| {
                this.sync_account(acc_id, cx);
            });
        }))
        .item(
            PopupMenuItem::new("新建文件夹…")
                .disabled(spec.is_graph)
                .on_click(move |_, window, cx| {
                    e_new.update(cx, |this, cx| {
                        if this.auto_rail_active {
                            this.sidebar_peek_open = true;
                        } else if this.sidebar_hidden {
                            this.sidebar_hidden = false;
                        }
                        this.begin_create_subfolder(acc_id, String::new(), delimiter, window, cx);
                    });
                }),
        );
    if spec.hidden_count > 0 {
        let e_unhide = app_entity.clone();
        menu = menu.item(
            PopupMenuItem::new(format!("显示全部隐藏文件夹 ({})", spec.hidden_count)).on_click(
                move |_, _, cx| {
                    e_unhide.update(cx, |this, cx| {
                        // 审计第 7 项：恢复与隐藏共用同一个保存操作（写账号配置）。
                        this.show_all_hidden_folders(acc_id, cx);
                    });
                },
            ),
        );
    }
    menu.separator()
        .item(PopupMenuItem::new("账号设置…").on_click(move |_, _, cx| {
            e_cfg.update(cx, |this, cx| {
                let cfg = this.accounts.iter().find(|a| a.id == acc_id).cloned();
                this.open_settings_edit_account(cfg, cx);
            });
        }))
        .item(PopupMenuItem::new("移除账号…").on_click(move |_, _, cx| {
            let label = label_for_remove.clone();
            e_remove.update(cx, |this, cx| {
                this.request_remove_account(acc_id, label, cx);
            });
        }))
}

/// 账号折叠分组（头像 + 名称 + 邮箱 + 折叠箭头 + 文件夹列表；操作项在右键菜单）。
#[allow(clippy::too_many_arguments)]
fn account_section(
    app: &HylkiApp,
    acc: &AccountConfig,
    folders: &[FolderSummary],
    data_dir: &std::path::Path,
    p: &theme::HylkiPalette,
    ui: &SidebarUiState,
    sb: &EffectiveSidebar,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let acc_id = acc.id;
    let primary_label = acc.display_label();
    let secondary_label = if primary_label == acc.email {
        acc.display_name.trim().to_string()
    } else {
        acc.email.clone()
    };
    let (sidebar_bg, text, muted_fg, accent) = (p.sidebar, p.text, p.text_muted, p.accent);
    // 审计第 9 项：专注「折叠账号为头像」时按本次专注内的手动展开态决定，
    // 用户的持久折叠状态不受影响。
    let expanded = if sb.fold_accounts {
        app.focus_account_expanded(acc_id)
    } else {
        app.account_expanded(acc_id)
    };
    let account_unread: u32 = folders
        .iter()
        .filter(|f| {
            classified_role(
                acc_id,
                &f.path,
                &f.name,
                Some(&acc.special_folders),
                &app.prefs.sidebar_special_roles,
            ) == Some(FolderRole::Inbox)
        })
        .map(|f| f.unread_count)
        .sum();
    let menu_spec = account_context_menu_spec(
        acc,
        folders,
        &app.prefs.sidebar_special_roles,
        &acc.hidden_folders,
        app.demo_mode,
    );
    let acc_menu_entity = cx.entity();

    let is_syncing = app.syncing_accounts.contains(&acc_id);
    let sync_error = app.account_sync_errors.get(&acc_id).cloned();
    let sync_err_expanded = app.expanded_account_errors.contains(&acc_id);
    let fold_accounts = sb.fold_accounts;
    let open_inbox_on_click = sb.focused && !sb.click_folds;
    let header_inbox_target = menu_spec.inbox_target.clone();

    v_flex()
        .gap_0p5()
        .child(
            h_flex()
                .id(("acc-header", acc_id))
                .h(px(40.0))
                .pl_1()
                .pr_2()
                .gap_2()
                .items_center()
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(|s| s.bg(p.accent_soft()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    // 专注「单击账号即折叠」关闭时，单击账号行直接进入该账号收件箱（对齐窄轨语义）。
                    if open_inbox_on_click {
                        if let Some((folder_id, folder_path)) = header_inbox_target.clone() {
                            this.select_folder(acc_id, folder_id, folder_path, cx);
                            return;
                        }
                    }
                    // 审计第 9 项：专注「折叠账号为头像」时只切换本次专注的展开，
                    // 不写持久折叠状态；其余情况沿用原有的折叠切换。
                    if fold_accounts {
                        this.toggle_focus_account_expanded(acc_id);
                        cx.notify();
                    } else {
                        this.toggle_account_expanded(acc_id, cx);
                    }
                }))
                .child(avatar::account_circle_with_badge(
                    acc,
                    data_dir,
                    28.0,
                    // 展开时「收件箱」行已有未读胶囊，头像角标去重；窄轨模式始终显示角标。
                    if expanded { 0 } else { account_unread },
                    accent,
                    sidebar_bg,
                ))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(text)
                                .truncate()
                                .child(SharedString::from(primary_label)),
                        )
                        .when(is_syncing, |col| {
                            col.child(
                                div()
                                    .text_xs()
                                    .text_color(accent)
                                    .truncate()
                                    .child("正在同步…"),
                            )
                        })
                        .when(!is_syncing && !secondary_label.is_empty(), |col| {
                            col.child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .truncate()
                                    .child(SharedString::from(secondary_label)),
                            )
                        }),
                )
                .when(sync_error.is_some(), |row| {
                    row.child(
                        Button::new(("acc-sync-err-btn", acc_id))
                            .ghost()
                            .compact()
                            .icon(IconName::TriangleAlert)
                            .tooltip("同步异常（点击查看详情）")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_account_sync_error_detail(acc_id, cx);
                            })),
                    )
                })
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .with_size(px(14.0))
                    .text_color(muted_fg),
                )
                .context_menu(move |menu, _, _| {
                    account_context_menu(menu, acc_menu_entity.clone(), menu_spec.clone())
                }),
        )
        .when(sync_err_expanded, |section| {
            section.when_some(sync_error.clone(), |section, err| {
                section.child(
                    v_flex()
                        .mx_2()
                        .px_2()
                        .py_1p5()
                        .gap_1()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(p.danger.opacity(0.4))
                        .bg(p.danger.opacity(0.08))
                        .child(div().text_xs().text_color(p.danger).child(err))
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_1()
                                .child(
                                    Button::new(("acc-sync-err-dismiss", acc_id))
                                        .ghost()
                                        .compact()
                                        .label("忽略")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.dismiss_account_sync_error(acc_id, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("acc-sync-err-retry", acc_id))
                                        .outline()
                                        .compact()
                                        .label("重试同步")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.sync_account(acc_id, cx);
                                        })),
                                ),
                        ),
                )
            })
        })
        .when(expanded, |section| {
            // WP-07：标准角色文件夹置顶（服务端顺序），随后直接平级列出
            // 自定义文件夹，并按 IMAP 分隔符构建多级树（带折叠箭头）。
            let (roles, customs) = partition_folders(
                acc_id,
                folders,
                Some(&acc.special_folders),
                &app.prefs.sidebar_special_roles,
                &acc.hidden_folders,
            );
            let mut section = section.children(roles.iter().map(|(folder, role)| {
                account_folder_row(app, acc_id, folder, Some(*role), 0, false, p, cx)
                    .into_any_element()
            }));
            let paths: Vec<&str> = customs.iter().map(|f| f.path.as_str()).collect();
            let delim = detect_delimiter(&paths);
            let tree_order = order_custom_tree(&paths, delim);
            let visible: Vec<&String> = tree_order
                .iter()
                .filter(|path| {
                    !hidden_by_collapsed_ancestors(acc_id, path, &paths, delim, &ui.tree_collapsed)
                })
                .collect();
            section = section.children(visible.iter().map(|path| {
                let folder = customs
                    .iter()
                    .find(|f| &f.path == *path)
                    .expect("树序路径必然来自自定义文件夹集合");
                let depth = folder_depth(path, &paths, delim);
                let has_children = has_listed_children(path, &paths, delim);
                if has_children {
                    let children_expanded = !ui.tree_collapsed.contains(&(acc_id, (*path).clone()));
                    let row = account_folder_row(app, acc_id, folder, None, depth, true, p, cx);
                    h_flex()
                        .pl(px(tree_parent_row_left_padding(depth)))
                        .gap(px(TREE_CHEVRON_GAP))
                        .items_center()
                        .child(tree_chevron(acc_id, folder, children_expanded, p, cx))
                        .child(row.flex_1())
                        .into_any_element()
                } else {
                    account_folder_row(app, acc_id, folder, None, depth, false, p, cx)
                        .into_any_element()
                }
            }));
            section
        })
        .into_any_element()
}

/// 侧边栏上下分区的水平分隔把手外观：常态保持清晰可见的细线与居中抓手胶囊，
/// 悬停、按下和拖拽时平滑放大并高亮，提示用户可上下拖拽调整高度。
fn sidebar_split_handle_appearance() -> ResizeHandleRenderer {
    const PILL_THICKNESS: f32 = 4.0;
    Rc::new(|handle, window, cx| {
        let state = handle.state();
        let (target_length, target_opacity, line_opacity, active) = match state {
            ResizeHandleState::Idle => (px(36.0), 0.50, 0.28, false),
            ResizeHandleState::Hovered => (px(48.0), 0.85, 0.48, false),
            ResizeHandleState::Pressed => (px(56.0), 0.95, 0.65, true),
            ResizeHandleState::Dragging => (px(64.0), 1.00, 0.75, true),
        };
        let motion = cx.theme().motion_tokens();
        let policy = Transition::new(motion.duration_fast).easing(motion.easing_move.clone());
        let length = transition(
            "sidebar-split-indicator-length",
            target_length,
            policy.clone(),
            window,
            cx,
        );
        let opacity = transition(
            "sidebar-split-indicator-opacity",
            target_opacity,
            policy,
            window,
            cx,
        )
        .clamp(0.0, 1.0);

        let base_color = if active {
            cx.theme().primary
        } else {
            cx.theme().muted_foreground
        };
        let pill = div()
            .flex_none()
            .rounded(cx.theme().radius_full())
            .bg(base_color)
            .opacity(opacity)
            .h(px(PILL_THICKNESS))
            .w(length)
            .mt(px((PILL_THICKNESS - 1.0) * -0.5));

        Some(
            div()
                .flex_none()
                .flex()
                .h(px(1.0))
                .w_full()
                .items_start()
                .justify_center()
                .bg(base_color.opacity(line_opacity))
                .child(pill)
                .into_any_element(),
        )
    })
}

pub(crate) fn render(app: &HylkiApp, cx: &mut Context<HylkiApp>) -> gpui_kit::AnyElement {
    // 避坑清单第 4 条：render 开头先把语义色 Copy 出来。
    let p = theme::current(cx);
    let (sidebar_bg, border, text, muted_fg, danger) =
        (p.sidebar, p.border, p.text, p.text_muted, p.danger);
    let unified_unread = app.unified_unread_count();
    let primary_outbox_key = app.primary_send_toast_outbox_key();
    let outbox_items: Vec<OutboxItem> = app
        .outbox_by_account
        .values()
        .flat_map(|v| v.iter().cloned())
        // 仅当发件箱面板未手动展开且非定位目标时隐藏主发送 Toast 正展示的那一封；
        // 其余排队件、定时件、失败件和待确认件始终可从发件箱访问。
        .filter(|item| {
            app.outbox_expanded
                || app.focused_outbox_item == Some((item.account_id, item.id))
                || primary_outbox_key != Some((item.account_id, item.id))
        })
        .collect();
    let outbox_pending = outbox_items
        .iter()
        .filter(|i| matches!(i.status, OutboxStatus::Uncertain | OutboxStatus::Failed))
        .count() as u32;
    let demo_mode = app.demo_mode;
    let current_view = app.current_view;
    // 统一视图行选中态由 `current_view` 决定（演示模式同样映射）。
    let is_unified_selected = current_view == CurrentView::UnifiedInbox;
    let is_unread_selected = current_view == CurrentView::Unread;
    let is_starred_selected = current_view == CurrentView::Starred;
    let is_sent_selected = current_view == CurrentView::Sent;
    let is_drafts_selected = current_view == CurrentView::Drafts;
    let is_archive_selected = current_view == CurrentView::Archive;
    let is_junk_selected = current_view == CurrentView::Junk;
    let is_trash_selected = current_view == CurrentView::Trash;
    let is_snoozed_selected = current_view == CurrentView::Snoozed;
    // 草稿计数：真实账号取本地草稿数，演示模式取演示草稿箱邮件总数。
    let drafts_count = if demo_mode {
        app.demo_store
            .folders
            .iter()
            .find(|f| f.id == kitemail_mail_core::demo::DEMO_DRAFTS_ID)
            .map(|f| f.total_count as u32)
            .unwrap_or(0)
    } else {
        app.drafts.len() as u32
    };

    let data_dir = config::data_dir();
    let ui = sidebar_ui_state(cx);
    // 审计第 9 项：分区 / 统一行 / 计数 / 图标轨等细项都读同一份有效状态，
    // 完整侧栏、图标窄轨与悬浮侧栏共用（不再各自读 `focus_*`）。
    let sb = app.effective_state().sidebar;
    let special_roles = app.prefs.sidebar_special_roles.clone();
    // WP-07：≥2 个启用账号时统一行可展开各账号子行（收件箱 / 已发送 /
    // 草稿箱 / 归档；已加星标无对应服务器文件夹，不提供子行）。
    let enabled_accounts: Vec<&AccountConfig> =
        app.accounts.iter().filter(|acc| acc.enabled).collect();
    let multi_account = enabled_accounts.len() >= 2;
    let subrow_targets = |view: FolderRole| -> Vec<(&AccountConfig, FolderSummary)> {
        if !multi_account {
            return Vec::new();
        }
        enabled_accounts
            .iter()
            .filter_map(|acc| {
                let folders = app.folders_by_account.get(&acc.id)?;
                Some((
                    *acc,
                    unified_subrow_folder(
                        view,
                        acc.id,
                        folders,
                        Some(&acc.special_folders),
                        &special_roles,
                    )?,
                ))
            })
            .collect()
    };
    let inbox_subrows = subrow_targets(FolderRole::Inbox);
    let sent_subrows = subrow_targets(FolderRole::Sent);
    let drafts_subrows = subrow_targets(FolderRole::Drafts);
    let archive_subrows = subrow_targets(FolderRole::Archive);
    let junk_subrows = subrow_targets(FolderRole::Junk);
    let trash_subrows = subrow_targets(FolderRole::Trash);
    // WP-07 Favorites 分区：收藏文件夹（按账号 + 路径解析到当前文件夹列表，
    // 解析不到的条目跳过）。
    let favorites: Vec<(AccountConfig, FolderSummary)> = app
        .prefs
        .sidebar_favorite_folders
        .iter()
        .filter_map(|fav| {
            let acc = app
                .accounts
                .iter()
                .find(|a| a.id == fav.account_id && a.enabled)?;
            let folder = app
                .folders_by_account
                .get(&fav.account_id)?
                .iter()
                .find(|f| f.path == fav.path)
                .cloned()?;
            Some((acc.clone(), folder))
        })
        .collect();
    let account_sections: Vec<gpui_kit::AnyElement> = app
        .accounts
        .iter()
        .filter(|acc| acc.enabled)
        .map(|acc| {
            let folders = app
                .folders_by_account
                .get(&acc.id)
                .cloned()
                .unwrap_or_default();
            account_section(app, acc, &folders, &data_dir, &p, &ui, &sb, cx)
        })
        .collect();

    // 菜单按钮的弹出菜单（账号管理 / 切换亮暗主题 / 偏好设置 / 命令面板 / 退出）。
    let menu_button = main_menu_button(app, "sb", cx);
    let has_lower_section = sb.show_accounts
        || (sb.show_favorites && !favorites.is_empty())
        || sb.show_filters
        || (sb.show_smart && !app.prefs.smart_folders.is_empty())
        || (sb.show_tags && !app.available_tags.is_empty());

    v_flex()
        .w(px(app.sidebar_width))
        .min_w(px(crate::app::SIDEBAR_MIN_WIDTH))
        .max_w(px(crate::app::SIDEBAR_MAX_WIDTH))
        .h_full()
        .flex_shrink_0()
        .relative()
        .bg(sidebar_bg)
        .border_r_1()
        .border_color(border)
        // L-2：右缘拖拽把手（180~280 调宽，移动监听与持久化在 app.rs 根节点）；
        // 窄轨模式（render_collapsed）不挂把手。WP-01：断点自动窄轨下完整侧栏
        // 只会出现在半屏抽屉浮层里（对齐 Linux OverlaySplitView 抽屉模式宽度
        // 固定不可拖拽），此时也不挂把手。
        .when(!app.auto_rail_active, |sidebar| {
            sidebar.child(
                resize_handle::<SidebarDrag, SidebarDrag>(
                    "sidebar-resize-handle",
                    Axis::Horizontal,
                )
                .inside(HandleEdge::Trailing)
                .on_drag(SidebarDrag, |_, _, _, cx| cx.new(|_| SidebarDrag)),
            )
        })
        // 顶部栏 48px：Hylki 标题 + 菜单（同步按钮已移入列表顶栏）。
        .child(
            h_flex()
                .h(px(HEADER_HEIGHT))
                .flex_shrink_0()
                .px_2()
                .gap_1()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .flex_1()
                        .h_full()
                        .items_center()
                        .justify_center()
                        .window_control_area(WindowControlArea::Drag)
                        .child(
                            div()
                                .text_base()
                                .font_weight(gpui_kit::FontWeight::BOLD)
                                .text_color(text)
                                .child("KiteMail"),
                        ),
                )
                .child(menu_button),
        )
        // 全宽蓝色「写邮件」按钮（38px、圆角 8px）；存在写信模板时右侧紧贴
        // 28px 下拉小箭头，弹出模板列表从模板新建（WP-07 / WP-10-5 Split Compose Button）。
        .child(div().px_3().pb_2().flex_shrink_0().child({
            let templates = compose_templates(app);
            let entity_for_templates = cx.entity();
            h_flex()
                .gap_1()
                .child(
                    div().flex_1().child(
                        Button::new("sb-compose")
                            .primary()
                            .label("写邮件")
                            .icon(IconName::Plus)
                            .rounded(px(8.0))
                            .h(px(38.0))
                            .w_full()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_new_compose(window, cx);
                            })),
                    ),
                )
                .when(!templates.is_empty(), |el| {
                    let templates = templates.to_vec();
                    let entity_for_tpl_popup = entity_for_templates.clone();
                    el.child(
                        Button::new("sb-compose-templates")
                            .primary()
                            .icon(IconName::ChevronDown)
                            .rounded(px(8.0))
                            .h(px(38.0))
                            .w(px(28.0))
                            .dropdown_menu(move |menu, _, _| {
                                let entity_for_templates = entity_for_templates.clone();
                                let mut menu = menu;
                                for tpl in templates.iter() {
                                    let tpl_item = tpl.clone();
                                    let entity = entity_for_templates.clone();
                                    menu =
                                        menu.item(PopupMenuItem::new(tpl.name.clone()).on_click(
                                            move |_, window, cx| {
                                                entity.update(cx, |this, cx| {
                                                    this.start_new_compose(window, cx);
                                                    this.apply_compose_template(
                                                        &tpl_item, window, cx,
                                                    );
                                                });
                                            },
                                        ));
                                }
                                menu
                            })
                            .on_open_change(move |open, _, cx| {
                                entity_for_tpl_popup.update(cx, |app, cx| {
                                    app.set_popup_occlusion(
                                        PopupOcclusionSource::SidebarTemplateMenu,
                                        *open,
                                    );
                                    cx.notify();
                                });
                            }),
                    )
                })
        }))
        // 统一导航区 + 账号/智能文件夹分区：支持拖拽中间分隔线上下分配高度，双击恢复自适应。
        .child(
            v_flex()
                .flex_1()
                .min_h_0()
                .on_drag_move(cx.listener(
                    |this, event: &DragMoveEvent<SidebarSplitDrag>, _, cx| {
                        this.on_sidebar_split_drag_move(event, cx);
                    },
                ))
                .child({
                    let unified_section =
                        v_flex()
                            .px_2()
                            .gap_0p5()
                            .when(sb.unified.inbox, |el| {
                                let expanded = multi_account
                                    && ui.unified_row_expanded("nav-inbox", sb.fold_unified);
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-inbox",
                                    IconName::Inbox,
                                    "收件箱",
                                    sb.unread_counts.then_some((unified_unread, false)),
                                    sb.unread_counts,
                                    is_unified_selected,
                                    multi_account,
                                    expanded,
                                    &inbox_subrows,
                                    |this, cx| {
                                        this.select_unified_view(CurrentView::UnifiedInbox, cx)
                                    },
                                    // 统一视图行右键：仅「全部标为已读」（对所有账号收件箱批量）。
                                    {
                                        let menu_entity = cx.entity();
                                        move |menu, _, _| {
                                            let menu_entity = menu_entity.clone();
                                            menu.item(
                                                PopupMenuItem::new(
                                                    "全部标为已读（所有账号收件箱）",
                                                )
                                                .disabled(demo_mode)
                                                .on_click(move |_, _, cx| {
                                                    menu_entity.update(cx, |this, cx| {
                                                        this.mark_all_inboxes_read(cx);
                                                    });
                                                }),
                                            )
                                        }
                                    },
                                ))
                            })
                            // 迭代 2：未读 / 已加星标 / 已发送 / 归档接入 mail-core 统一视图查询。
                            .when(sb.unified.unread, |el| {
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-unread",
                                    IconName::Mail,
                                    "未读",
                                    None,
                                    sb.unread_counts,
                                    is_unread_selected,
                                    multi_account,
                                    false,
                                    &[],
                                    |this, cx| this.select_unified_view(CurrentView::Unread, cx),
                                    |menu, _, _| menu,
                                ))
                            })
                            .when(sb.unified.starred, |el| {
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-starred",
                                    IconName::Star,
                                    "已加星标",
                                    None,
                                    sb.unread_counts,
                                    is_starred_selected,
                                    multi_account,
                                    false,
                                    &[],
                                    |this, cx| this.select_unified_view(CurrentView::Starred, cx),
                                    |menu, _, _| menu,
                                ))
                            })
                            .when(sb.unified.sent, |el| {
                                let expanded = multi_account
                                    && ui.unified_row_expanded("nav-sent", sb.fold_unified);
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-sent",
                                    IconName::Send,
                                    "已发送",
                                    None,
                                    sb.unread_counts,
                                    is_sent_selected,
                                    multi_account,
                                    expanded,
                                    &sent_subrows,
                                    |this, cx| this.select_unified_view(CurrentView::Sent, cx),
                                    |menu, _, _| menu,
                                ))
                            })
                            // 草稿箱：真实账号展示本地草稿（中栏列表 + 侧栏条目），
                            // 演示模式映射到演示草稿箱文件夹。
                            .when(sb.unified.drafts, |el| {
                                let expanded = multi_account
                                    && ui.unified_row_expanded("nav-drafts", sb.fold_unified);
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-drafts",
                                    IconName::FilePen,
                                    "草稿箱",
                                    sb.unread_counts.then_some((drafts_count, false)),
                                    sb.unread_counts,
                                    is_drafts_selected,
                                    multi_account,
                                    expanded,
                                    &drafts_subrows,
                                    |this, cx| this.select_unified_view(CurrentView::Drafts, cx),
                                    |menu, _, _| menu,
                                ))
                            })
                            .when(sb.unified.archive, |el| {
                                let expanded = multi_account
                                    && ui.unified_row_expanded("nav-archive", sb.fold_unified);
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-archive",
                                    IconName::Archive,
                                    "归档",
                                    None,
                                    sb.unread_counts,
                                    is_archive_selected,
                                    multi_account,
                                    expanded,
                                    &archive_subrows,
                                    |this, cx| this.select_unified_view(CurrentView::Archive, cx),
                                    |menu, _, _| menu,
                                ))
                            })
                            .when(sb.unified.junk, |el| {
                                let expanded = multi_account
                                    && ui.unified_row_expanded("nav-junk", sb.fold_unified);
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-junk",
                                    IconName::TriangleAlert,
                                    "垃圾邮件",
                                    None,
                                    sb.unread_counts,
                                    is_junk_selected,
                                    multi_account,
                                    expanded,
                                    &junk_subrows,
                                    |this, cx| this.select_unified_view(CurrentView::Junk, cx),
                                    |menu, _, _| menu,
                                ))
                            })
                            .when(sb.unified.trash, |el| {
                                let expanded = multi_account
                                    && ui.unified_row_expanded("nav-trash", sb.fold_unified);
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-trash",
                                    IconName::Trash,
                                    "已删除",
                                    None,
                                    sb.unread_counts,
                                    is_trash_selected,
                                    multi_account,
                                    expanded,
                                    &trash_subrows,
                                    |this, cx| this.select_unified_view(CurrentView::Trash, cx),
                                    |menu, _, _| menu,
                                ))
                            })
                            .when(sb.unified.snoozed, |el| {
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-snoozed",
                                    IconName::AlarmClock,
                                    "稍后处理",
                                    None,
                                    sb.unread_counts,
                                    is_snoozed_selected,
                                    multi_account,
                                    false,
                                    &[],
                                    |this, cx| this.select_unified_view(CurrentView::Snoozed, cx),
                                    |menu, _, _| menu,
                                ))
                            })
                            .when(!outbox_items.is_empty(), |el| {
                                let now_utc = chrono::Utc::now().timestamp();
                                el.child(
                                    nav_row(
                                        "nav-outbox",
                                        IconName::TriangleAlert,
                                        "发件箱待处理",
                                        Some((outbox_pending.max(outbox_items.len() as u32), true)),
                                        app.outbox_expanded,
                                        &p,
                                    )
                                    .child(
                                        Icon::new(if app.outbox_expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .with_size(px(14.0))
                                        .text_color(muted_fg),
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.outbox_expanded = !this.outbox_expanded;
                                            if !this.outbox_expanded {
                                                this.focused_outbox_item = None;
                                            }
                                            cx.notify();
                                        },
                                    )),
                                )
                                .when(app.outbox_expanded, |el| {
                                    el.children(outbox_items.iter().map(|item| {
                                        let outbox_id = item.id;
                                        let account_id = item.account_id;
                                        let in_active_undo =
                                            app.is_active_undo_outbox(account_id, outbox_id);
                                        let is_focused = app.focused_outbox_item
                                            == Some((account_id, outbox_id));
                                        let is_detail_open = app
                                            .expanded_outbox_errors
                                            .contains(&(account_id, outbox_id));
                                        let is_long_error = item.last_error.chars().count()
                                            > OUTBOX_ERROR_COLLAPSE_CHARS;
                                        let needs_edit = outbox_error_needs_edit(&item.last_error);
                                        let can_dismiss = matches!(
                                            item.status,
                                            OutboxStatus::Failed | OutboxStatus::Uncertain
                                        );
                                        let (label, subline) = match item.status {
                                            OutboxStatus::Uncertain => (
                                                "发送结果待确认".to_string(),
                                                Some(
                                                    "请先核对已发送文件夹或收件人，避免重复发送"
                                                        .to_string(),
                                                ),
                                            ),
                                            OutboxStatus::Failed => ("发送失败".to_string(), None),
                                            OutboxStatus::Sending => ("正在发送".to_string(), None),
                                            OutboxStatus::Queued => match item.send_at {
                                                Some(ts) if !in_active_undo && ts > now_utc => (
                                                    "已定时".to_string(),
                                                    Some(format!(
                                                        "计划于 {} 发送",
                                                        crate::compose_schedule::schedule_label(ts)
                                                    )),
                                                ),
                                                Some(ts) if in_active_undo && ts > now_utc => (
                                                    "等待发送".to_string(),
                                                    Some(format!("剩余 {} 秒", ts - now_utc)),
                                                ),
                                                _ => (
                                                    "等待发送".to_string(),
                                                    Some("已到投递时刻，等待后台处理".to_string()),
                                                ),
                                            },
                                        };
                                        let label_color = match item.status {
                                            OutboxStatus::Failed | OutboxStatus::Uncertain => {
                                                danger
                                            }
                                            OutboxStatus::Sending => muted_fg,
                                            OutboxStatus::Queued => p.accent,
                                        };
                                        let subj_text = if item.subject.trim().is_empty() {
                                            "(无主题)".to_string()
                                        } else {
                                            item.subject.clone()
                                        };
                                        let to_text = item.to_addr.trim().to_string();
                                        v_flex()
                                            .ml_2()
                                            .mr_1()
                                            .my_0p5()
                                            .p_2()
                                            .gap_1()
                                            .rounded(px(8.0))
                                            .border_1()
                                            .border_color(if is_focused {
                                                p.accent
                                            } else if matches!(
                                                item.status,
                                                OutboxStatus::Failed | OutboxStatus::Uncertain
                                            ) {
                                                danger.opacity(0.35)
                                            } else {
                                                p.border
                                            })
                                            .bg(if is_focused {
                                                p.accent_soft()
                                            } else {
                                                p.canvas
                                            })
                                            .child(
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui_kit::FontWeight::BOLD)
                                                            .text_color(label_color)
                                                            .child(SharedString::from(label)),
                                                    )
                                                    .when(can_dismiss, |row| {
                                                        row.child(
                                                Button::new(("dismiss-outbox-x", outbox_id))
                                                    .ghost()
                                                    .compact()
                                                    .icon(IconName::X)
                                                    .tooltip("移除此记录")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.delete_outbox_item_from_sidebar(
                                                                account_id, outbox_id, cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.text)
                                                    .truncate()
                                                    .child(SharedString::from(subj_text)),
                                            )
                                            .when(!to_text.is_empty(), |col| {
                                                col.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(muted_fg)
                                                        .truncate()
                                                        .child(SharedString::from(format!(
                                                            "致：{to_text}"
                                                        ))),
                                                )
                                            })
                                            .when_some(subline, |col, s| {
                                                col.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(muted_fg)
                                                        .child(SharedString::from(s)),
                                                )
                                            })
                                            .when(!item.last_error.is_empty(), |col| {
                                                col.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(danger)
                                                        .when(
                                                            is_long_error && !is_detail_open,
                                                            |d| d.truncate(),
                                                        )
                                                        .child(SharedString::from(
                                                            item.last_error.clone(),
                                                        )),
                                                )
                                                .when(is_long_error, |col| {
                                                    col.child(
                                                        h_flex().justify_end().child(
                                                            Button::new((
                                                                "outbox-detail-toggle",
                                                                outbox_id,
                                                            ))
                                                            .ghost()
                                                            .compact()
                                                            .text_size(px(11.0))
                                                            .label(if is_detail_open {
                                                                "收起"
                                                            } else {
                                                                "展开错误"
                                                            })
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.toggle_outbox_error_detail(
                                                            account_id, outbox_id, cx,
                                                        );
                                                                },
                                                            )),
                                                        ),
                                                    )
                                                })
                                            })
                                            .when(item.status == OutboxStatus::Queued, |col| {
                                                col.child(
                                        h_flex()
                                            .gap_1()
                                            .flex_wrap()
                                            .child(
                                                Button::new(("undo-outbox-sidebar", outbox_id))
                                                    .outline()
                                                    .compact()
                                                    .label(if in_active_undo {
                                                        "撤销发送"
                                                    } else {
                                                        "恢复草稿"
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.undo_outbox_item_from_sidebar(
                                                                account_id, outbox_id, window, cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("send-now-outbox-sidebar", outbox_id))
                                                    .ghost()
                                                    .compact()
                                                    .label("立即发送")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.retry_outbox_item_from_sidebar(
                                                                account_id, outbox_id, cx,
                                                            );
                                                        },
                                                    )),
                                            ),
                                    )
                                            })
                                            .when(item.status == OutboxStatus::Failed, |col| {
                                                col.child(
                                                    h_flex()
                                                        .gap_1()
                                                        .flex_wrap()
                                                        .when(needs_edit, |row| {
                                                            row.child(
                                                    Button::new(("edit-failed-outbox", outbox_id))
                                                        .primary()
                                                        .compact()
                                                        .label("编辑重发")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.undo_outbox_item_from_sidebar(
                                                                    account_id, outbox_id, window,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new((
                                                        "discard-failed-outbox",
                                                        outbox_id,
                                                    ))
                                                    .ghost()
                                                    .compact()
                                                    .label("移除")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.delete_outbox_item_from_sidebar(
                                                            account_id, outbox_id, cx,
                                                        );
                                                    })),
                                                )
                                                        })
                                                        .when(!needs_edit, |row| {
                                                            row.child(
                                                    Button::new(("retry-outbox", outbox_id))
                                                        .primary()
                                                        .compact()
                                                        .label("重试")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.retry_outbox_item_from_sidebar(
                                                            account_id, outbox_id, cx,
                                                        );
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new(("edit-failed-outbox", outbox_id))
                                                        .outline()
                                                        .compact()
                                                        .label("编辑")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.undo_outbox_item_from_sidebar(
                                                                    account_id, outbox_id, window,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                                        }),
                                                )
                                            })
                                            .when(item.status == OutboxStatus::Uncertain, |col| {
                                                col.child(
                                        h_flex()
                                            .gap_1()
                                            .flex_wrap()
                                            .child(
                                                Button::new(("view-sent-uncertain", outbox_id))
                                                    .outline()
                                                    .compact()
                                                    .label("核对已发送")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.select_unified_view(
                                                                crate::app::CurrentView::Sent,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new((
                                                    "dismiss-uncertain-outbox",
                                                    outbox_id,
                                                ))
                                                .ghost()
                                                .compact()
                                                .label("已核对移除")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.delete_outbox_item_from_sidebar(
                                                        account_id, outbox_id, cx,
                                                    );
                                                })),
                                            ),
                                    )
                                            })
                                    }))
                                })
                            });
                    if has_lower_section {
                        if let Some(unified_h) = app.sidebar_unified_height {
                            unified_section
                                .w_full()
                                .h(px(unified_h))
                                .min_h(px(crate::app::SIDEBAR_UNIFIED_MIN_HEIGHT))
                                .flex_shrink(1.0)
                                .overflow_y_scrollbar()
                                .id("sidebar-unified-scroll")
                                .into_any_element()
                        } else {
                            unified_section.flex_shrink_0().into_any_element()
                        }
                    } else {
                        unified_section.flex_shrink_0().into_any_element()
                    }
                })
                .when(has_lower_section, |el| {
                    el.child(
                        // 可上下拖拽的分隔线（不调用 `.inside(...)` 以跨越边界提供 9px 易抓热区，
                        // 常态显示细线 + 居中抓手胶囊，悬停/拖拽时高亮放大；双击恢复自适应高度）。
                        div()
                            .relative()
                            .mx_2()
                            .my(px(6.0))
                            .h(px(1.0))
                            .flex_shrink_0()
                            .child(
                                resize_handle::<SidebarSplitDrag, SidebarSplitDrag>(
                                    "sidebar-split-handle",
                                    Axis::Vertical,
                                )
                                .with_appearance(sidebar_split_handle_appearance())
                                .on_drag(SidebarSplitDrag, |_, _, _, cx| {
                                    cx.new(|_| SidebarSplitDrag)
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                        if event.click_count >= 2 {
                                            this.reset_sidebar_unified_height(cx);
                                        }
                                    }),
                                ),
                            ),
                    )
                })
                .when_some(app.folder_action.as_ref(), |el, action| {
                    el.child(folder_action_prompt_bar(app, action, &p, cx))
                })
                // 账号区段：可滚动区（WP-07 收藏 / 筛选 / 智能文件夹 / 标签 / 账号分组树）。
                // Ctrl+Shift+A / 主菜单「显示 / 隐藏账号列表」（show_accounts，对齐
                // 原版 Show Accounts）只隐藏账号分组；其余分区有内容时保持可见。
                .when(has_lower_section, |el| {
                    el.child(
                        v_flex()
                            .id("sidebar-scroll")
                            .flex_1()
                            .when(app.sidebar_unified_height.is_some(), |s| {
                                s.min_h(px(crate::app::SIDEBAR_LOWER_MIN_HEIGHT))
                            })
                            .when(app.sidebar_unified_height.is_none(), |s| s.min_h_0())
                            .overflow_y_scrollbar()
                            .px_2()
                            .py_1()
                            .gap_0p5()
                            .when(sb.show_favorites && !favorites.is_empty(), |el| {
                                el.child(favorites_section(app, &favorites, &p, &ui, cx))
                            })
                            .when(sb.show_filters, |el| {
                                el.child(filtered_section(app, &p, &ui, cx))
                            })
                            .when(sb.show_smart && !app.prefs.smart_folders.is_empty(), |el| {
                                el.child(smart_folders_section(app, &p, &ui, cx))
                            })
                            .when(sb.show_tags && !app.available_tags.is_empty(), |el| {
                                el.child(tags_section(app, &p, &ui, cx))
                            })
                            .when(sb.show_accounts, |el| {
                                el.when(app.accounts.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .pt_1()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .child("尚未配置邮箱，请在右侧添加账号。"),
                                    )
                                })
                                .children(account_sections)
                            }),
                    )
                }),
        )
        // 底部固定区：联系人 / 附件入口。
        .when(sb.show_contacts || sb.show_attachments, |el| {
            el.child(
                v_flex()
                    .flex_shrink_0()
                    .px_2()
                    .py_2()
                    .gap_0p5()
                    .border_t_1()
                    .border_color(border)
                    // 联系人 / 附件总览主内容视图入口（阶段 3，保留左栏切换）。
                    .when(sb.show_contacts, |el| {
                        el.child(
                            nav_row(
                                "nav-contacts",
                                IconName::CircleUser,
                                "联系人",
                                None,
                                app.main_view == MainContentView::Contacts,
                                &p,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.open_contacts(window, cx);
                                },
                            )),
                        )
                    })
                    .when(sb.show_attachments, |el| {
                        el.child(
                            nav_row(
                                "nav-attachments",
                                IconName::Paperclip,
                                "附件",
                                None,
                                app.main_view == MainContentView::Gallery,
                                &p,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.open_gallery(window, cx);
                                },
                            )),
                        )
                    }),
            )
        })
        .into_any_element()
}

fn main_menu_button_ids(id_prefix: &str) -> (String, String) {
    (
        format!("{id_prefix}-menu-popover"),
        format!("{id_prefix}-menu"),
    )
}

/// 主菜单按钮（宽栏顶栏与窄轨共用）。弹层移植 Tauri + Vue 分支的整块主菜单
/// （docs/gpui-linux-settings-parity-audit.md 第 22 项）：紧凑圆角面板、动作与
/// 快捷键分列，阅读布局「右侧 / 下方 / 关闭」与主题「跟随系统 / 浅色 / 深色」
/// 三段式控件 + 双列配色色块；分区与 Tauri 版 `FolderSidebar.vue` 对齐。
fn main_menu_button(
    app: &HylkiApp,
    id_prefix: &'static str,
    cx: &mut Context<HylkiApp>,
) -> impl IntoElement {
    let p = theme::current(cx);
    let demo_mode = app.demo_mode;
    let show_accounts = app.show_accounts;
    let reader_position = app.reader_position;
    let focus_mode = app.focus_mode;
    let lock_enabled = app.has_app_lock_passcode();
    let theme_id = app.theme_id;
    let dark_pref = app.prefs.dark_mode;
    let dark = app.dark_mode;
    let entity = cx.entity();
    let entity_for_open = entity.clone();
    let (popover_id, button_id) = main_menu_button_ids(id_prefix);
    Popover::new(SharedString::from(popover_id))
        .anchor(Anchor::TopLeft)
        .open(app.main_menu_open)
        .trigger(
            Button::new(SharedString::from(button_id))
                .ghost()
                .compact()
                .icon(IconName::Menu),
        )
        .content(move |_, window, _| {
            main_menu_panel(
                MenuPanelState {
                    p,
                    demo_mode,
                    show_accounts,
                    reader_position,
                    focus_mode,
                    lock_enabled,
                    theme_id,
                    dark_pref,
                    dark,
                },
                entity.clone(),
                window,
            )
        })
        .on_open_change(move |open, _, cx| {
            entity_for_open.update(cx, |app, cx| {
                app.main_menu_open = *open;
                app.sync_reader_popup_occlusion();
                cx.notify();
            });
        })
}

/// 弹层内容构建所需的会话状态快照（弹层随主窗口每帧重建，直接捕获值即可）。
struct MenuPanelState {
    p: theme::HylkiPalette,
    demo_mode: bool,
    show_accounts: bool,
    reader_position: ReaderPosition,
    focus_mode: bool,
    lock_enabled: bool,
    theme_id: &'static str,
    dark_pref: Option<bool>,
    dark: bool,
}

/// 弹层面板：区块与 Tauri 版对齐 —— 账号区 → 阅读布局（分段 + 专注 / 全屏）
/// → 应用主题（分段 + 双列色块）→ 工具区 → 退出区；超高时面板内滚动。
fn main_menu_panel(s: MenuPanelState, entity: Entity<HylkiApp>, window: &mut Window) -> AnyElement {
    let max_h = (window.viewport_size().height - px(56.0)).max(px(240.0));
    let menu = v_flex()
        .id("main-menu-scroll")
        .w(px(226.0))
        .max_h(max_h)
        .overflow_y_scrollbar()
        .gap(px(1.0))
        .text_sm()
        .text_color(s.p.text)
        .child(menu_row(
            &s,
            &entity,
            "mm-accounts",
            "账号管理",
            None,
            if s.demo_mode { None } else { Some(()) },
            Some(IconName::Settings),
            move |app, _, cx| app.open_account_manager(cx),
        ))
        .child(menu_row(
            &s,
            &entity,
            "mm-show-accounts",
            if s.show_accounts {
                "隐藏账号列表"
            } else {
                "显示账号列表"
            },
            Some("Ctrl+Shift+A"),
            Some(()),
            Some(IconName::PanelLeft),
            move |app, _, cx| app.toggle_accounts_list(cx),
        ))
        .child(menu_row(
            &s,
            &entity,
            "mm-preferences",
            "设置",
            Some("Ctrl+,"),
            Some(()),
            Some(IconName::Settings2),
            move |app, window, cx| app.open_preferences(window, cx),
        ))
        .child(menu_divider(&s.p))
        .child(menu_section_label(&s.p, "阅读布局"))
        .child(menu_segmented(
            &entity,
            "mm-reader-pos",
            &[
                ("右侧", ReaderPosition::Right),
                ("下方", ReaderPosition::Below),
                ("关闭", ReaderPosition::Hidden),
            ],
            s.reader_position,
            &s.p,
            move |app, _, cx, position| app.set_reader_position(position, cx),
        ))
        .child(menu_row(
            &s,
            &entity,
            "mm-focus",
            if s.focus_mode {
                "关闭专注模式"
            } else {
                "专注模式"
            },
            Some("Ctrl+Shift+F"),
            Some(()),
            Some(IconName::Eye),
            move |app, _, cx| app.toggle_focus_mode(cx),
        ))
        .child(menu_row(
            &s,
            &entity,
            "mm-fullscreen",
            "全屏切换",
            Some("F11"),
            Some(()),
            Some(IconName::Maximize),
            move |app, window, cx| app.toggle_fullscreen(window, cx),
        ))
        .child(menu_divider(&s.p))
        .child(menu_section_label(&s.p, "应用主题"))
        .child(menu_segmented(
            &entity,
            "mm-dark-mode",
            &[
                ("跟随系统", None),
                ("浅色", Some(false)),
                ("深色", Some(true)),
            ],
            s.dark_pref,
            &s.p,
            move |app, _, cx, mode| app.mutate_preferences(cx, |prefs| prefs.dark_mode = mode),
        ))
        .child(menu_theme_grid(&s, &entity))
        .child(menu_divider(&s.p))
        .child(menu_row(
            &s,
            &entity,
            "mm-palette",
            "命令面板",
            Some("Ctrl+K"),
            Some(()),
            Some(IconName::Command),
            move |app, window, cx| app.open_command_palette(window, cx, false),
        ))
        .child(menu_row(
            &s,
            &entity,
            "mm-shortcuts",
            "键盘快捷键",
            Some("F1"),
            Some(()),
            Some(IconName::Keyboard),
            move |app, _, cx| app.open_shortcuts(cx),
        ))
        .child(menu_row(
            &s,
            &entity,
            "mm-about",
            "关于 KiteMail",
            None,
            Some(()),
            Some(IconName::Info),
            move |app, _, cx| app.open_about(cx),
        ))
        .child(menu_divider(&s.p));
    let menu = if s.lock_enabled {
        menu.child(menu_row(
            &s,
            &entity,
            "mm-lock",
            "立即锁定",
            Some("Ctrl+Shift+L"),
            Some(()),
            Some(IconName::Ban),
            move |app, _, cx| app.lock_app(cx),
        ))
    } else {
        menu
    };
    menu.child(
        menu_row(
            &s,
            &entity,
            "mm-quit",
            "退出 KiteMail",
            None,
            Some(()),
            Some(IconName::LogOut),
            move |app, _, cx| app.quit_app(cx),
        )
        .text_color(s.p.danger),
    )
    .into_any_element()
}

/// 弹层内分隔线（对齐 Tauri `km-menu-divider`）。
fn menu_divider(p: &theme::HylkiPalette) -> Div {
    div().h(px(1.0)).my(px(4.0)).bg(p.border)
}

/// 弹层分区小标题（对齐 Tauri `km-menu-section-label`）。
fn menu_section_label(p: &theme::HylkiPalette, label: &'static str) -> Div {
    div()
        .px(px(8.0))
        .pt(px(4.0))
        .pb(px(2.0))
        .text_xs()
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(p.text_muted)
        .child(label)
}

/// 三段式分段控件（对齐 Tauri `km-menu-segmented` / `km-seg-btn`）：
/// 当前项 accent 底色白字加粗，其余描边样式。
fn menu_segmented<T: Copy + PartialEq + 'static>(
    entity: &Entity<HylkiApp>,
    id: &'static str,
    options: &[(&'static str, T)],
    current: T,
    p: &theme::HylkiPalette,
    on_select: impl Fn(&mut HylkiApp, &mut Window, &mut Context<HylkiApp>, T) + Copy + 'static,
) -> Div {
    let mut row = h_flex().gap(px(4.0)).px(px(4.0)).pb(px(4.0));
    for (idx, (label, value)) in options.iter().enumerate() {
        let active = *value == current;
        let entity = entity.clone();
        let value = *value;
        row = row.child(
            Button::new((id, idx))
                .compact()
                .label(*label)
                .flex_1()
                .h(px(26.0))
                .text_xs()
                .when(active, |btn| btn.primary())
                .when(!active, |btn| {
                    btn.outline()
                        .text_color(p.text)
                        .on_click(move |_, window, cx| {
                            entity.update(cx, |app, cx| {
                                on_select(app, window, cx, value);
                                cx.notify();
                            });
                        })
                }),
        );
    }
    row
}

/// 双列配色色块（对齐 Tauri `km-theme-grid` / `km-theme-swatch-btn`）：
/// 每项圆形 accent 色点 + 名称，选中态 accent 描边、软底、加粗与对勾。
fn menu_theme_grid(s: &MenuPanelState, entity: &Entity<HylkiApp>) -> Div {
    let mut grid = div()
        .grid()
        .grid_cols(2)
        .gap(px(4.0))
        .px(px(4.0))
        .pb(px(4.0));
    for (idx, (id, label)) in theme::THEME_LIST.iter().enumerate() {
        let active = *id == s.theme_id;
        let swatch_accent = theme::palette_for(id, s.dark).accent;
        let entity = entity.clone();
        let theme_id = *id;
        grid = grid.child(
            h_flex()
                .id(("mm-theme-swatch", idx))
                .h(px(26.0))
                .px(px(7.0))
                .gap(px(5.0))
                .items_center()
                .rounded(px(6.0))
                .border_1()
                .border_color(if active { s.p.accent } else { s.p.border })
                .when(active, |el| el.bg(s.p.accent_soft()))
                .cursor_pointer()
                .text_xs()
                .font_weight(if active {
                    gpui_kit::FontWeight::SEMIBOLD
                } else {
                    gpui_kit::FontWeight::NORMAL
                })
                .text_color(if active { s.p.accent } else { s.p.text })
                .child(
                    div()
                        .rounded_full()
                        .w(px(9.0))
                        .h(px(9.0))
                        .flex_shrink_0()
                        .bg(swatch_accent),
                )
                .child(div().flex_1().truncate().child(*label))
                .when(active, |el| el.child(Icon::new(IconName::Check).size_3()))
                .on_click(move |_, _, cx| {
                    entity.update(cx, |app, cx| {
                        app.main_menu_open = false;
                        app.mutate_preferences(cx, |prefs| prefs.theme_id = theme_id.to_string());
                        app.sync_reader_popup_occlusion();
                        cx.notify();
                    });
                }),
        );
    }
    grid
}

/// 弹层动作行：先收起弹层并执行动作，再统一重算正文 WebView2 让位态，
/// 避免打开弹窗时先恢复 WebView 造成闪现、或与 `on_open_change` 重复修改计数。
/// `enabled` 为 `None` 时行置灰不可点。
#[allow(clippy::too_many_arguments)]
fn menu_row(
    s: &MenuPanelState,
    entity: &Entity<HylkiApp>,
    id: &'static str,
    label: &'static str,
    shortcut: Option<&'static str>,
    enabled: Option<()>,
    icon: Option<IconName>,
    on_action: impl Fn(&mut HylkiApp, &mut Window, &mut Context<HylkiApp>) + 'static,
) -> Stateful<Div> {
    let text_color = if enabled.is_some() {
        s.p.text
    } else {
        s.p.text_muted
    };
    let mut row = h_flex()
        .id(id)
        .h(px(30.0))
        .px(px(8.0))
        .gap(px(8.0))
        .items_center()
        .rounded(px(6.0))
        .text_color(text_color);
    if enabled.is_some() {
        let entity = entity.clone();
        row = row
            .cursor_pointer()
            .hover(move |style| style.bg(s.p.accent_soft()))
            .on_click(move |_, window, cx| {
                entity.update(cx, |app, cx| {
                    app.main_menu_open = false;
                    on_action(app, window, cx);
                    app.sync_reader_popup_occlusion();
                    cx.notify();
                });
            });
    }
    if let Some(icon) = icon {
        row = row.child(Icon::new(icon).size_4().text_color(s.p.text_muted));
    }
    row = row.child(div().truncate().child(label));
    if let Some(shortcut) = shortcut {
        row = row.child(
            div()
                .ml_auto()
                .flex_shrink_0()
                .text_xs()
                .text_color(s.p.text_muted)
                .child(shortcut),
        );
    }
    row
}

/// 折叠窄轨宽度（对齐原版 `SIDEBAR_RAIL_WIDTH` = 80px）。
pub(crate) const RAIL_WIDTH: f32 = 80.0;

/// 左栏折叠窄轨（`sidebar_hidden` 时替代宽栏，对齐原版图标窄轨）：
/// - 顶部固定：主菜单 + 刷新；下方写邮件图标按钮（触发现有写信动作）。
/// - 固定统一收件箱图标按钮，右上角迷你角标显示全账号未读总数。
/// - 中部滚动区：各账号圆形头像（28px，右上角该账号未读数角标始终显示），
///   点击恢复宽栏并展开该账号分组。
/// - 底部固定：联系人 / 附件入口。
/// - 无账号（欢迎向导阶段）时仅显示固定按钮（账号区为空即降级）。
pub(crate) fn render_collapsed(app: &HylkiApp, cx: &mut Context<HylkiApp>) -> gpui_kit::AnyElement {
    // 避坑清单第 4 条：render 开头先把语义色 Copy 出来。
    let p = theme::current(cx);
    let (sidebar_bg, border, accent, accent_fg) = (p.sidebar, p.border, p.accent, p.accent_fg);
    let demo_mode = app.demo_mode;
    let data_dir = config::data_dir();
    let unified_unread = app.unified_unread_count();
    let is_unified_selected = app.current_view == CurrentView::UnifiedInbox;
    // 审计第 9 项：窄轨同样只读有效状态（圆点 / 计数 / 分区 / 隐藏账号）
    // 与完整侧栏共用，不再各自读 `focus_*`。
    let sb = app.effective_state().sidebar;

    v_flex()
        // 专注「悬停图标栏时滑出完整侧边栏」：指针扫过窄轨即打开浮层侧栏。
        .when(sb.hover_expand, |el| {
            el.on_mouse_move(cx.listener(|this, _, _, cx| {
                this.hover_expand_sidebar(cx);
            }))
        })
        .w(px(RAIL_WIDTH))
        .h_full()
        .flex_shrink_0()
        .bg(sidebar_bg)
        .border_r_1()
        .border_color(border)
        // 顶部固定：主菜单（与宽栏 48px 顶栏同高；同步按钮已移入列表顶栏）。
        .child(
            h_flex()
                .h(px(HEADER_HEIGHT))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .gap_0p5()
                .child(main_menu_button(app, "rail", cx)),
        )
        // 写邮件图标按钮（触发现有 NewCompose 写信动作）。
        .child(
            div().px_3().pb_2().flex_shrink_0().child(
                Button::new("rail-compose")
                    .primary()
                    .icon(IconName::Plus)
                    .tooltip("写邮件")
                    .rounded(px(8.0))
                    .h(px(38.0))
                    .w_full()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start_new_compose(window, cx);
                    })),
            ),
        )
        // 统一收件箱图标按钮 + 右上角全账号未读迷你角标（固定不随账号区滚动；遵循 sb.unified.inbox）。
        .when(sb.unified.inbox, |el| {
            el.child(
                h_flex().flex_shrink_0().justify_center().pb_2().child(
                    div()
                        .relative()
                        .child(
                            Button::new("rail-unified")
                                .ghost()
                                .compact()
                                .icon(IconName::Inbox)
                                .tooltip("统一收件箱")
                                .selected(is_unified_selected)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.select_unified_view(CurrentView::UnifiedInbox, cx);
                                })),
                        )
                        .when(unified_unread > 0 && sb.rail_dots, |el| {
                            el.child(
                                div()
                                    .absolute()
                                    .top(px(-2.0))
                                    .right(px(-2.0))
                                    .rounded_full()
                                    .w(px(8.0))
                                    .h(px(8.0))
                                    .bg(accent)
                                    .border_1()
                                    .border_color(sidebar_bg),
                            )
                        })
                        .when(
                            unified_unread > 0 && !sb.rail_dots && sb.unread_counts,
                            |el| {
                                el.child(
                                    div()
                                        .absolute()
                                        .top(px(-4.0))
                                        .right(px(-6.0))
                                        .rounded_full()
                                        .min_w(px(16.0))
                                        .h(px(16.0))
                                        .bg(accent)
                                        .border_1()
                                        .border_color(sidebar_bg)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .px_0p5()
                                        .text_size(px(10.0))
                                        .text_color(accent_fg)
                                        .font_weight(gpui_kit::FontWeight::BOLD)
                                        .child(SharedString::from(if unified_unread > 99 {
                                            "99+".to_string()
                                        } else {
                                            unified_unread.to_string()
                                        })),
                                )
                            },
                        ),
                ),
            )
        })
        // 账号头像滚动区（窄轨模式头像右上角未读角标始终显示）；
        // show_accounts 关闭时随宽栏一并隐藏（对齐原版 Show Accounts）。
        .when(sb.show_accounts, |el| {
            // 专注「单击账号即折叠」关闭时，窄轨头像单击直接进入收件箱；
            // 普通模式维持原有「打开侧栏」语义。
            let open_inbox_on_click = sb.focused && !sb.click_folds;
            let (rail_dots, unread_counts) = (sb.rail_dots, sb.unread_counts);
            el.child(
                v_flex()
                    .id("rail-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .items_center()
                    .py_1()
                    .gap_1()
                    .children(app.accounts.iter().filter(|acc| acc.enabled).map(|acc| {
                        let acc_id = acc.id;
                        let empty_folders: Vec<FolderSummary> = Vec::new();
                        let acc_folders = app
                            .folders_by_account
                            .get(&acc.id)
                            .unwrap_or(&empty_folders);
                        let account_unread: u32 = acc_folders
                            .iter()
                            .filter(|f| {
                                classified_role(
                                    acc_id,
                                    &f.path,
                                    &f.name,
                                    Some(&acc.special_folders),
                                    &app.prefs.sidebar_special_roles,
                                ) == Some(FolderRole::Inbox)
                            })
                            .map(|f| f.unread_count)
                            .sum();
                        let menu_spec = account_context_menu_spec(
                            acc,
                            acc_folders,
                            &app.prefs.sidebar_special_roles,
                            &acc.hidden_folders,
                            demo_mode,
                        );
                        let rail_menu_entity = cx.entity();
                        // 专注「单击账号即折叠」：关闭时单击头像进入该账号收件箱。
                        let rail_inbox = unified_subrow_folder(
                            FolderRole::Inbox,
                            acc_id,
                            acc_folders,
                            Some(&acc.special_folders),
                            &app.prefs.sidebar_special_roles,
                        )
                        .map(|f| (f.id, f.path.clone()));
                        div()
                            .id(("rail-acc", acc_id))
                            .relative()
                            .cursor_pointer()
                            .p(px(2.0))
                            .rounded(px(8.0))
                            .hover(|s| s.bg(p.accent_soft()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                // 审计第 9 项：专注「单击账号即折叠」关闭时，窄轨上
                                // 单击头像直接进入该账号收件箱（对齐 Linux rail 默认
                                // 交互）；开着时仍是展开侧栏再折叠 / 展开账号。
                                if open_inbox_on_click {
                                    if let Some((folder_id, folder_path)) = rail_inbox.clone() {
                                        this.select_folder(acc_id, folder_id, folder_path, cx);
                                        return;
                                    }
                                }
                                // P3：断点窄轨下点击头像改为打开浮层侧栏（窄轨本身
                                // 不原地展开，对齐 Linux rail 交互）；宽窗口 / 手动
                                // 折叠时维持原行为：恢复宽栏并展开该账号分组。
                                if this.auto_rail_active || this.focus_mode {
                                    this.sidebar_peek_open = true;
                                } else {
                                    this.sidebar_hidden = false;
                                    this.mutate_preferences(cx, |prefs| {
                                        prefs.sidebar_collapsed = false;
                                    });
                                }
                                // 专注模式下仅切换本次专注的临时展开态，不改动持久 collapsed_accounts。
                                if this.focus_mode {
                                    if !this.focus_account_expanded(acc_id) {
                                        this.toggle_focus_account_expanded(acc_id);
                                    }
                                } else {
                                    this.collapsed_accounts.remove(&acc_id);
                                }
                                cx.notify();
                            }))
                            .child(avatar::account_circle_with_badge(
                                acc,
                                &data_dir,
                                28.0,
                                // 专注「统一视图行显示未读计数」关闭时，窄轨的
                                // 数字角标同样不画（圆点由 `rail_dots` 单独决定）。
                                if rail_dots || !unread_counts {
                                    0
                                } else {
                                    account_unread
                                },
                                accent,
                                sidebar_bg,
                            ))
                            .when(rail_dots && account_unread > 0, |el| {
                                el.child(
                                    div()
                                        .absolute()
                                        .top(px(0.0))
                                        .right(px(0.0))
                                        .rounded_full()
                                        .w(px(8.0))
                                        .h(px(8.0))
                                        .bg(accent)
                                        .border_1()
                                        .border_color(sidebar_bg),
                                )
                            })
                            .context_menu(move |menu, _, _| {
                                account_context_menu(
                                    menu,
                                    rail_menu_entity.clone(),
                                    menu_spec.clone(),
                                )
                            })
                    })),
            )
        })
        // 底部固定：联系人 / 附件图标入口（现有入口的窄轨形态）。
        .when(sb.show_contacts || sb.show_attachments, |el| {
            el.child(
                v_flex()
                    .flex_shrink_0()
                    .py_2()
                    .items_center()
                    .gap_1()
                    .border_t_1()
                    .border_color(border)
                    .when(sb.show_contacts, |el| {
                        el.child(
                            Button::new("rail-contacts")
                                .ghost()
                                .compact()
                                .icon(IconName::CircleUser)
                                .tooltip("联系人")
                                .selected(app.main_view == MainContentView::Contacts)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_contacts(window, cx);
                                })),
                        )
                    })
                    .when(sb.show_attachments, |el| {
                        el.child(
                            Button::new("rail-attachments")
                                .ghost()
                                .compact()
                                .icon(IconName::Paperclip)
                                .tooltip("附件")
                                .selected(app.main_view == MainContentView::Gallery)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_gallery(window, cx);
                                })),
                        )
                    }),
            )
        })
        .into_any_element()
}

// ---------------------------------------------------------------------------
// WP-07：文件夹分类与多级树纯逻辑的单元测试（不依赖 gpui App 上下文）。
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn detect_delimiter_prefers_slash_then_dot() {
        assert_eq!(detect_delimiter(&["INBOX", "INBOX/Sent"]), Some('/'));
        assert_eq!(detect_delimiter(&["INBOX", "INBOX.Sent"]), Some('.'));
        assert_eq!(detect_delimiter(&["INBOX", "Sent", "Trash"]), None);
        // '/' 服务器上的含点路径仍按 '/' 处理。
        assert_eq!(detect_delimiter(&["a/b", "user.dom"]), Some('/'));
        assert_eq!(detect_delimiter(&[]), None);
    }

    #[test]
    fn path_is_under_is_strict_delimiter_descendant() {
        assert!(path_is_under("INBOX/Sub", "INBOX", '/'));
        assert!(path_is_under("inbox/sub/deep", "INBOX", '/'));
        assert!(!path_is_under("INBOX", "INBOX", '/'));
        // 「v1.2」在 '/' 服务器上不是「v1」的子级（对齐 Linux #554 规则）。
        assert!(!path_is_under("v1.2", "v1", '/'));
        assert!(path_is_under("v1.2", "v1", '.'));
    }

    #[test]
    fn custom_parent_and_depth_use_listed_ancestors_only() {
        // 「INBOX.Clients」在未列出 INBOX 自定义项时是顶层文件夹。
        let listed = ["INBOX.Clients", "INBOX.Clients.Acme"];
        assert_eq!(
            custom_tree_parent("INBOX.Clients", &listed, Some('.')),
            None
        );
        assert_eq!(
            custom_tree_parent("INBOX.Clients.Acme", &listed, Some('.')).as_deref(),
            Some("INBOX.Clients")
        );
        assert_eq!(folder_depth("INBOX.Clients", &listed, Some('.')), 0);
        assert_eq!(folder_depth("INBOX.Clients.Acme", &listed, Some('.')), 1);
        assert!(has_listed_children("INBOX.Clients", &listed, Some('.')));
        assert!(!has_listed_children(
            "INBOX.Clients.Acme",
            &listed,
            Some('.')
        ));
        assert_eq!(folder_depth("anything", &listed, None), 0);
    }

    #[test]
    fn order_custom_tree_is_depth_first_by_leaf_name() {
        let customs = ["Z", "Z/aaaa", "Zb", "A", "A/x", "A/x/y"];
        let out = order_custom_tree(&customs, Some('/'));
        assert_eq!(out, vec!["A", "A/x", "A/x/y", "Z", "Z/aaaa", "Zb"]);
        // 无分隔符时按名次序平铺。
        let flat = order_custom_tree(&["b", "a"], None);
        assert_eq!(flat, vec!["a", "b"]);
    }

    #[test]
    fn classified_role_prefers_assigned_over_intrinsic() {
        let assigned = vec![SidebarFolderRole {
            account_id: 1,
            path: "Mail/Outbox mirror".to_string(),
            role: "sent".to_string(),
        }];
        assert_eq!(
            classified_role(1, "Mail/Outbox mirror", "Outbox mirror", None, &assigned),
            Some(FolderRole::Sent)
        );
        // 其他账号的同名路径不受影响。
        assert_eq!(
            classified_role(2, "Mail/Outbox mirror", "Outbox mirror", None, &assigned),
            None
        );
        // AccountConfig.special_folders 覆盖路径优先且覆盖旧偏好条目。
        let special = SpecialFoldersConfig {
            archive: "Custom/Vault".to_string(),
            sent: "Custom/Outbox".to_string(),
            ..Default::default()
        };
        assert_eq!(
            classified_role(1, "Custom/Vault", "Vault", Some(&special), &assigned),
            Some(FolderRole::Archive)
        );
        // special_folders.sent 指向 Custom/Outbox 时，旧偏好里的 Mail/Outbox mirror 不再生效。
        assert_eq!(
            classified_role(
                1,
                "Mail/Outbox mirror",
                "Outbox mirror",
                Some(&special),
                &assigned
            ),
            None
        );
        // 未指派时按路径推断。
        assert_eq!(
            classified_role(1, "INBOX", "收件箱", None, &[]),
            Some(FolderRole::Inbox)
        );
        assert_eq!(
            classified_role(1, "Folders/Junk", "Junk", None, &[]),
            Some(FolderRole::Junk)
        );
        assert_eq!(classified_role(1, "Notes", "Notes", None, &[]), None);
    }

    #[test]
    fn special_role_assignment_syncs_account_config_and_prefs() {
        let mut accounts = vec![AccountConfig {
            id: 1,
            email: "u@example.com".to_string(),
            ..Default::default()
        }];
        let mut prefs = config::AppPreferences::default();

        let updated = update_account_special_folder_role(
            &mut accounts,
            1,
            "Custom/Vault",
            Some(FolderRole::Archive),
        )
        .expect("should update account special_folders.archive");
        update_prefs_special_roles(
            &mut prefs.sidebar_special_roles,
            1,
            "Custom/Vault",
            Some(FolderRole::Archive),
        );
        assert_eq!(updated.special_folders.archive, "Custom/Vault");
        assert_eq!(
            assigned_role_for_folder(
                1,
                "Custom/Vault",
                Some(&accounts[0].special_folders),
                &prefs.sidebar_special_roles
            ),
            Some(FolderRole::Archive)
        );

        // 将同一目录改为 Sent，应清除旧的 archive 并写入 sent。
        let updated = update_account_special_folder_role(
            &mut accounts,
            1,
            "Custom/Vault",
            Some(FolderRole::Sent),
        )
        .expect("should reassign role");
        update_prefs_special_roles(
            &mut prefs.sidebar_special_roles,
            1,
            "Custom/Vault",
            Some(FolderRole::Sent),
        );
        assert_eq!(updated.special_folders.archive, "");
        assert_eq!(updated.special_folders.sent, "Custom/Vault");

        // 清除指定角色应同步清空 account.special_folders 与 prefs。
        let cleared = update_account_special_folder_role(&mut accounts, 1, "Custom/Vault", None)
            .expect("should clear role");
        update_prefs_special_roles(&mut prefs.sidebar_special_roles, 1, "Custom/Vault", None);
        assert_eq!(cleared.special_folders.sent, "");
        assert!(prefs.sidebar_special_roles.is_empty());
    }

    #[test]
    fn partition_folders_keeps_roles_first_and_hides_marked() {
        let folders = vec![
            folder(1, "INBOX", "INBOX"),
            folder(2, "Projects", "Projects"),
            folder(3, "Sent", "Sent"),
            folder(4, "Archive", "Archive"),
            folder(5, "Trash", "Trash"),
            folder(6, "Archived 2024", "Archive/2024"),
        ];
        // 审计第 7 项：隐藏列表按账号已过滤，元素是远端完整路径。
        let hidden = vec!["Archive/2024".to_string()];
        let (roles, customs) = partition_folders(1, &folders, None, &[], &hidden);
        let role_paths: Vec<&str> = roles.iter().map(|(f, _)| f.path.as_str()).collect();
        assert_eq!(role_paths, vec!["INBOX", "Sent", "Archive", "Trash"]);
        // 隐藏文件夹整行剔除，剩余自定义只有 Projects。
        let custom_paths: Vec<&str> = customs.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(custom_paths, vec!["Projects"]);
    }

    /// 审计第 7 项：完整侧栏（`partition_folders`）与图标窄轨的账号菜单
    /// （`account_context_menu_spec`）读同一份 `AccountConfig.hidden_folders`，
    /// 同名不同路径的文件夹互不影响。
    #[test]
    fn account_hidden_paths_drive_both_sidebar_paths() {
        let folders = vec![
            folder(1, "INBOX", "INBOX"),
            folder(2, "2024", "Work/2024"),
            folder(3, "2024", "Clients/2024"),
        ];
        let acc = AccountConfig {
            id: 1,
            email: "work@example.com".to_string(),
            hidden_folders: vec!["Work/2024".to_string()],
            ..Default::default()
        };

        let (roles, customs) = partition_folders(
            1,
            &folders,
            Some(&acc.special_folders),
            &[],
            &acc.hidden_folders,
        );
        assert_eq!(
            roles
                .iter()
                .map(|(f, _)| f.path.as_str())
                .collect::<Vec<_>>(),
            vec!["INBOX"]
        );
        // 只隐藏 Work/2024，另一个路径下同名的 2024 文件夹仍在。
        assert_eq!(
            customs.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            vec!["Clients/2024"]
        );

        let spec = account_context_menu_spec(&acc, &folders, &[], &acc.hidden_folders, false);
        assert_eq!(spec.hidden_count, acc.hidden_folders.len());
        assert_eq!(spec.hidden_count, 1);
    }

    #[test]
    fn unified_subrow_targets_map_role_folders() {
        let folders = vec![
            folder(1, "INBOX", "INBOX"),
            folder(2, "Sent Items", "Sent Items"),
            folder(3, "Notes", "Notes"),
            folder(4, "CustomSent", "CustomSent"),
        ];
        let inbox = unified_subrow_folder(FolderRole::Inbox, 1, &folders, None, &[]);
        let sent = unified_subrow_folder(FolderRole::Sent, 1, &folders, None, &[]);
        assert_eq!(inbox.map(|f| f.id), Some(1));
        assert_eq!(sent.map(|f| f.id), Some(2));
        // 配置 special_folders.sent 时优先命中指定目录而非前面的 Sent Items。
        let special = SpecialFoldersConfig {
            sent: "CustomSent".to_string(),
            ..Default::default()
        };
        let custom_sent = unified_subrow_folder(FolderRole::Sent, 1, &folders, Some(&special), &[]);
        assert_eq!(custom_sent.map(|f| f.id), Some(4));
        // 已加星标没有对应服务器文件夹 → 无子行。
        assert_eq!(
            unified_subrow_folder(FolderRole::Trash, 1, &folders, None, &[]),
            None
        );
    }

    #[test]
    fn hidden_by_collapsed_ancestors_walks_parent_chain() {
        let listed = ["Work", "Work/2024", "Work/2024/Q1"];
        let collapsed: HashSet<(u32, String)> = HashSet::from([(1, "Work".to_string())]);
        assert!(hidden_by_collapsed_ancestors(
            1,
            "Work/2024/Q1",
            &listed,
            Some('/'),
            &collapsed
        ));
        assert!(hidden_by_collapsed_ancestors(
            1,
            "Work/2024",
            &listed,
            Some('/'),
            &collapsed
        ));
        assert!(!hidden_by_collapsed_ancestors(
            1,
            "Work",
            &listed,
            Some('/'),
            &collapsed
        ));
        // 其他账号的同名折叠不影响。
        let other: HashSet<(u32, String)> = HashSet::from([(2, "Work".to_string())]);
        assert!(!hidden_by_collapsed_ancestors(
            1,
            "Work/2024",
            &listed,
            Some('/'),
            &other
        ));
    }

    #[test]
    fn folder_row_padding_aligns_icons_with_and_without_chevron() {
        assert_eq!(folder_row_left_padding(0, false), 28.0);
        for depth in 0..=2 {
            let plain_icon_x = folder_row_left_padding(depth, false);
            let parent_icon_x = tree_parent_row_left_padding(depth)
                + TREE_CHEVRON_WIDTH
                + TREE_CHEVRON_GAP
                + folder_row_left_padding(depth, true);
            assert_eq!(
                parent_icon_x, plain_icon_x,
                "depth={depth} 时带折叠箭头与普通文件夹行的图标左起点必须对齐"
            );
        }
    }

    #[test]
    fn account_context_menu_spec_covers_imap_special_role_graph_and_demo() {
        let mut imap_acc = AccountConfig {
            id: 7,
            email: "work@example.com".to_string(),
            label: Some("工作邮箱".to_string()),
            ..Default::default()
        };
        let folders = vec![
            folder(10, "收件箱", "INBOX"),
            folder(11, "Projects", "INBOX.Projects"),
        ];
        let hidden = vec!["INBOX.Projects".to_string()];
        let spec = account_context_menu_spec(&imap_acc, &folders, &[], &hidden, false);
        assert_eq!(spec.account_id, 7);
        assert_eq!(spec.account_label, "工作邮箱");
        assert_eq!(spec.inbox_target, Some((10, "INBOX".to_string())));
        assert_eq!(spec.delimiter, '.');
        assert!(!spec.is_graph);
        assert_eq!(spec.hidden_count, 1);
        assert!(!spec.demo_mode);

        // 通过 sidebar_special_roles 手动指定收件箱时优先匹配指定角色文件夹。
        let custom_folders = vec![folder(20, "Mail", "CustomMail")];
        let special_roles = vec![SidebarFolderRole {
            account_id: 7,
            path: "CustomMail".to_string(),
            role: "inbox".to_string(),
        }];
        let assigned_spec =
            account_context_menu_spec(&imap_acc, &custom_folders, &special_roles, &[], false);
        assert_eq!(
            assigned_spec.inbox_target,
            Some((20, "CustomMail".to_string()))
        );
        assert_eq!(assigned_spec.delimiter, '/');

        // 尚未同步出文件夹时 inbox_target 为 None，默认分隔符为 '/'。
        let empty_spec = account_context_menu_spec(&imap_acc, &[], &[], &[], false);
        assert_eq!(empty_spec.inbox_target, None);
        assert_eq!(empty_spec.delimiter, '/');

        // Microsoft Graph OAuth 账号禁用新建文件夹；demo 模式标记 demo_mode。
        imap_acc.auth_backend = AuthBackend::MicrosoftGraphOAuth2;
        let graph_spec = account_context_menu_spec(&imap_acc, &folders, &[], &[], true);
        assert!(graph_spec.is_graph);
        assert!(graph_spec.demo_mode);
    }

    #[test]
    fn main_menu_button_ids_distinguish_sidebar_and_rail() {
        let (sb_pop, sb_btn) = main_menu_button_ids("sb");
        let (rail_pop, rail_btn) = main_menu_button_ids("rail");
        assert_eq!(sb_pop, "sb-menu-popover");
        assert_eq!(sb_btn, "sb-menu");
        assert_eq!(rail_pop, "rail-menu-popover");
        assert_eq!(rail_btn, "rail-menu");
        assert_ne!(sb_pop, rail_pop);
        assert_ne!(sb_btn, rail_btn);
    }

    #[test]
    fn outbox_error_needs_edit_distinguishes_content_errors_from_transient_errors() {
        assert!(outbox_error_needs_edit(
            "收件人地址格式无效 (随便写): invalid"
        ));
        assert!(outbox_error_needs_edit("收件人地址不能为空"));
        assert!(outbox_error_needs_edit("Recipient address is empty"));
        assert!(outbox_error_needs_edit("读取附件失败 (a.txt): not found"));
        assert!(outbox_error_needs_edit("以下收件人缺少公钥，已按策略拦截"));

        assert!(!outbox_error_needs_edit(
            "SMTP 连接失败: connection timed out"
        ));
        assert!(!outbox_error_needs_edit("SMTP 认证失败: temporary error"));
    }
}
