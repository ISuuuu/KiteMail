use gpui_kit::assets::IconName;
use kitemail_mail_core::config::{AccountConfig, SidebarFolderRole, SpecialFoldersConfig};
use kitemail_mail_core::FolderSummary;

// ---------------------------------------------------------------------------
// WP-07：文件夹角色分类与多级树纯逻辑（对齐 Linux `src/ui/sidebar/tree.rs`
// 的语义：按已列出祖先计算父子，分隔符严格后代判定）。
// ---------------------------------------------------------------------------

/// 标准角色文件夹（含用户右键「指定特殊角色」指派的角色）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FolderRole {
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

    pub(super) fn key(self) -> &'static str {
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
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Inbox => "收件箱",
            Self::Drafts => "草稿箱",
            Self::Sent => "已发送",
            Self::Archive => "归档",
            Self::Junk => "垃圾邮件",
            Self::Trash => "已删除",
        }
    }

    pub(super) fn icon(self) -> IconName {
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

pub(super) fn special_folder_path_for_role(
    sf: &SpecialFoldersConfig,
    role: FolderRole,
) -> Option<&str> {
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

pub(super) fn clear_special_folder_role_for_path(
    sf: &mut SpecialFoldersConfig,
    path: &str,
) -> bool {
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

pub(super) fn set_special_folder_role(
    sf: &mut SpecialFoldersConfig,
    role: FolderRole,
    path: &str,
) -> bool {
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

pub(super) fn update_account_special_folder_role(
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

pub(super) fn update_prefs_special_roles(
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
pub(super) fn assigned_role_for_folder(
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
pub(super) fn classified_role(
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
pub(super) fn intrinsic_role(path: &str, name: &str) -> Option<FolderRole> {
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
pub(super) fn detect_delimiter(paths: &[&str]) -> Option<char> {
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
pub(super) fn path_is_under(child: &str, parent: &str, delim: char) -> bool {
    let (c, p) = (child.as_bytes(), parent.as_bytes());
    c.len() > p.len() && c[p.len()] == delim as u8 && c[..p.len()].eq_ignore_ascii_case(p)
}

/// 自定义文件夹的最近已列出祖先（对齐 Linux `custom_parent`：父子关系按
/// 「已列出文件夹」计算，保持命名空间前缀诚实——`INBOX.Clients` 在未列出
/// `INBOX` 自定义项的账号上是顶层文件夹）。
pub(super) fn custom_tree_parent(
    path: &str,
    listed: &[&str],
    delim: Option<char>,
) -> Option<String> {
    let d = delim?;
    listed
        .iter()
        .filter(|g| **g != path && path_is_under(path, g, d))
        .max_by_key(|g| g.len())
        .map(|g| (*g).to_string())
}

/// 树深度：其他已列出文件夹中多少个是其祖先（对齐 Linux `folder_depth`）。
pub(super) fn folder_depth(path: &str, listed: &[&str], delim: Option<char>) -> usize {
    let Some(d) = delim else { return 0 };
    listed
        .iter()
        .filter(|g| **g != path && path_is_under(path, g, d))
        .count()
}

/// 是否存在已列出的子文件夹（决定渲染折叠箭头）。
pub(super) fn has_listed_children(path: &str, listed: &[&str], delim: Option<char>) -> bool {
    let Some(d) = delim else { return false };
    listed
        .iter()
        .any(|g| *g != path && path_is_under(g, path, d))
}

/// 自定义文件夹的树序（深度优先；同级按叶子显示名排序，对齐 Linux 默认
/// NameAsc）。父节点未列出的文件夹按名次序原地保留。
pub(super) fn order_custom_tree(customs: &[&str], delim: Option<char>) -> Vec<String> {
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
pub(super) fn partition_folders<'a>(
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
pub(super) fn unified_subrow_folder(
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
