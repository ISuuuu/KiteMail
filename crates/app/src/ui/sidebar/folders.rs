use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{ContextMenu, ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, Context, Div, Entity, InteractiveElement, IntoElement, ParentElement, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::config::{
    self, AccountConfig, AuthBackend, SidebarFolderRef, SidebarFolderRole,
};
use kitemail_mail_core::{ArchiveExportFormat, FolderSummary};

use crate::app::{CurrentView, FolderActionPrompt, HylkiApp};
use crate::theme;
use crate::ui::avatar;
use crate::ui::effective_state::EffectiveSidebar;
use crate::ui::message_list::MessageDragPayload;
use crate::ui::toast::ToastKind;

use super::state::{hidden_by_collapsed_ancestors, mutate_sidebar_ui_state, SidebarUiState};
use super::tree::{
    assigned_role_for_folder, classified_role, detect_delimiter, folder_depth, has_listed_children,
    order_custom_tree, partition_folders, unified_subrow_folder,
    update_account_special_folder_role, update_prefs_special_roles, FolderRole,
};
use super::{count_pill, folder_icon, NAV_ROW_HEIGHT};

/// WP-07 侧边栏文件夹右键操作内联确认条（新建子文件夹 / 重命名 / 删除确认）。
pub(super) fn folder_action_prompt_bar(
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
pub(super) const TREE_CHEVRON_WIDTH: f32 = 18.0;
/// 带折叠箭头行中箭头与文件夹行本体的水平间距。
pub(super) const TREE_CHEVRON_GAP: f32 = 2.0;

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

/// 文件夹右键菜单导出项可见性与可用性规格（供渲染与单元测试共用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FolderExportMenuSpec {
    pub(super) show_export_actions: bool,
    pub(super) export_actions_enabled: bool,
}

/// 根据文件夹 ID 与当前运行模式计算右键菜单导出项的可见性与可用性。
pub(super) fn folder_export_menu_spec(demo_mode: bool, folder_id: u32) -> FolderExportMenuSpec {
    let show_export_actions = folder_id > 0;
    FolderExportMenuSpec {
        show_export_actions,
        export_actions_enabled: show_export_actions && !demo_mode,
    }
}

/// 向文件夹右键菜单追加「导出为 .mbox 归档…」与「导出为 Maildir 文件夹…」。
pub(super) fn append_folder_export_menu_items(
    mut menu: PopupMenu,
    app_entity: Entity<HylkiApp>,
    demo_mode: bool,
    acc_id: u32,
    folder_id: u32,
    folder_name: String,
) -> PopupMenu {
    let spec = folder_export_menu_spec(demo_mode, folder_id);
    if !spec.show_export_actions {
        return menu;
    }
    menu = menu.separator();
    if !spec.export_actions_enabled {
        return menu
            .item(PopupMenuItem::new("导出为 .mbox 归档…").disabled(true))
            .item(PopupMenuItem::new("导出为 Maildir 文件夹…").disabled(true));
    }
    let name_mbox = folder_name.clone();
    let e_mbox = app_entity.clone();
    let name_maildir = folder_name;
    let e_maildir = app_entity;
    menu.item(
        PopupMenuItem::new("导出为 .mbox 归档…").on_click(move |_, _, cx| {
            e_mbox.update(cx, |this, cx| {
                this.export_folder_archive(
                    acc_id,
                    folder_id,
                    &name_mbox,
                    ArchiveExportFormat::Mbox,
                    cx,
                );
            });
        }),
    )
    .item(
        PopupMenuItem::new("导出为 Maildir 文件夹…").on_click(move |_, _, cx| {
            e_maildir.update(cx, |this, cx| {
                this.export_folder_archive(
                    acc_id,
                    folder_id,
                    &name_maildir,
                    ArchiveExportFormat::Maildir,
                    cx,
                );
            });
        }),
    )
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
        let menu = menu
            .item(PopupMenuItem::new("全部标为已读").disabled(true))
            .item(PopupMenuItem::new("刷新此文件夹").disabled(true))
            .item(PopupMenuItem::new(if favorite { "移出收藏" } else { "收藏" }).disabled(true));
        return append_folder_export_menu_items(
            menu,
            app_entity,
            true,
            acc_id,
            folder_id,
            folder_name,
        );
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
    menu = append_folder_export_menu_items(
        menu,
        app_entity.clone(),
        false,
        acc_id,
        folder_id,
        folder_name.clone(),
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
pub(super) fn folder_row_left_padding(depth: usize, has_leading_chevron: bool) -> f32 {
    if has_leading_chevron {
        4.0
    } else {
        28.0 + depth as f32 * 16.0
    }
}

/// 带前置折叠箭头父级行外层容器的左侧内边距：
/// `tree_parent_row_left_padding(d) + TREE_CHEVRON_WIDTH + TREE_CHEVRON_GAP + folder_row_left_padding(d, true)`
/// 与无箭头行的 `folder_row_left_padding(d, false)` 完全相等。
pub(super) fn tree_parent_row_left_padding(depth: usize) -> f32 {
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
    let drop_folder_path = folder_path.clone();
    h_flex()
        .id(("folder", folder_id))
        .min_h(px(NAV_ROW_HEIGHT))
        .py_1()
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
        .when(!demo_mode, |row| {
            let path_for_drop = drop_folder_path.clone();
            row.drag_over::<MessageDragPayload>(move |style, dragged, _, _| {
                if dragged.targets.iter().any(|(acc, _)| *acc == acc_id) {
                    style.bg(soft).border_1().border_color(accent)
                } else {
                    style
                }
            })
            .on_drop::<MessageDragPayload>(cx.listener(
                move |this, dragged: &MessageDragPayload, _, cx| {
                    for (target_acc, target_msg) in dragged.targets.clone() {
                        if target_acc != acc_id {
                            continue;
                        }
                        let same_folder = this
                            .find_list_summary(target_msg)
                            .map(|m| m.folder_path == path_for_drop)
                            .unwrap_or(false);
                        if same_folder {
                            continue;
                        }
                        this.move_message(target_acc, target_msg, path_for_drop.clone(), cx);
                    }
                },
            ))
        })
        .context_menu(move |menu, window, cx| {
            let menu_handle = cx.entity();
            menu_entity.update(cx, |app, cx| app.attach_row_menu_popup(menu_handle, cx));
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
pub(super) struct AccountContextMenuSpec {
    pub(super) account_id: u32,
    pub(super) account_label: String,
    pub(super) inbox_target: Option<(u32, String)>,
    pub(super) delimiter: char,
    pub(super) is_graph: bool,
    pub(super) hidden_count: usize,
    pub(super) demo_mode: bool,
}

/// 生成账号右键菜单所需的纯逻辑规格（对齐 Linux `attach_account_menu`）。
pub(super) fn account_context_menu_spec(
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
pub(super) fn account_context_menu(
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
pub(super) fn account_section(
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
                .context_menu(move |menu, _, cx| {
                    let menu_handle = cx.entity();
                    acc_menu_entity
                        .update(cx, |app, cx| app.attach_row_menu_popup(menu_handle, cx));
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
