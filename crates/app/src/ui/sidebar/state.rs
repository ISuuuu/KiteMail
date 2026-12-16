use std::collections::HashSet;

use gpui_kit::{App, Global};

use super::tree::custom_tree_parent;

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
    pub(super) unified_expanded: HashSet<&'static str>,
    /// 用户手动收起过的统一行（专注「折叠统一视图行」关闭时的默认展开态）。
    pub(super) unified_collapsed: HashSet<&'static str>,
    /// 收藏分区是否折叠（默认展开）。
    pub(super) favorites_collapsed: bool,
    /// 筛选文件夹分区是否折叠（默认展开）。
    pub(super) filtered_collapsed: bool,
    /// 智能文件夹分区是否折叠（默认展开）。
    pub(super) smart_collapsed: bool,
    /// 标签分区是否折叠（默认展开）。
    pub(super) tags_collapsed: bool,
    /// 折叠的自定义文件夹树节点（账号 id, IMAP 路径；默认展开）。
    pub(super) tree_collapsed: HashSet<(u32, String)>,
}

impl SidebarUiState {
    /// 统一行的账号子行是否展开：手动改过就以手动为准，否则跟随有效状态的
    /// 「折叠统一视图行」（专注模式默认折叠）。
    pub(super) fn unified_row_expanded(&self, row_id: &'static str, fold_unified: bool) -> bool {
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
pub(super) fn sidebar_ui_state(cx: &App) -> SidebarUiState {
    cx.try_global::<SidebarUiState>()
        .cloned()
        .unwrap_or_default()
}

/// 原地修改侧边栏会话级状态（读出-修改-写回；调用方需随后 `cx.notify()`）。
pub(super) fn mutate_sidebar_ui_state(cx: &mut App, f: impl FnOnce(&mut SidebarUiState)) {
    let mut state = cx
        .try_global::<SidebarUiState>()
        .cloned()
        .unwrap_or_default();
    f(&mut state);
    cx.set_global(state);
}

/// 节点是否因某个已列出祖先被折叠而隐藏（对齐 Linux `hidden_by_collapse`）。
pub(super) fn hidden_by_collapsed_ancestors(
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
