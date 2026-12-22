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

mod folders;
mod menu;
mod rail;
mod state;
#[cfg(test)]
mod tests;
mod tree;
mod unified;

pub(crate) use rail::{render_collapsed, RAIL_WIDTH};

use folders::{account_section, folder_action_prompt_bar};
use menu::main_menu_button;
use state::sidebar_ui_state;
use tree::{unified_subrow_folder, FolderRole};
use unified::{
    favorites_section, filtered_section, smart_folders_section, tags_section,
    unified_row_with_subrows, UnifiedDropTarget,
};

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::base::{transition, ResizeHandleRenderer, ResizeHandleState, Transition};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::resizable::{resize_handle, HandleEdge};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::Icon;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AppContext, Axis, Context, Div, DragMoveEvent, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, SharedString, Stateful, StatefulInteractiveElement,
    Styled, WindowControlArea,
};
use kitemail_mail_core::config::{self, AccountConfig};
use kitemail_mail_core::{FolderSummary, OutboxItem, OutboxStatus};

use crate::app::{
    CurrentView, HylkiApp, MainContentView, PopupOcclusionSource, SidebarDrag, SidebarSplitDrag,
};
use crate::i18n::{current_locale, tr, UiLocale};
use crate::theme;

/// 左栏默认宽度（方案文档：230 ~ 250px；L-2 起可拖拽调整为 180~280，持久化到偏好）。
pub(crate) const SIDEBAR_WIDTH: f32 = 240.0;
/// 顶部栏高度。
pub(super) const HEADER_HEIGHT: f32 = 48.0;
/// 导航行高度。
pub(super) const NAV_ROW_HEIGHT: f32 = 34.0;

/// 未读 / 计数胶囊（柔和区分普通与告警状态）。
pub(super) fn count_pill(
    n: u32,
    _selected: bool,
    danger: bool,
    palette: &theme::HylkiPalette,
) -> gpui_kit::Div {
    div()
        .rounded_full()
        .px_1p5()
        .min_w(px(20.0))
        .min_h(px(18.0))
        .py(px(1.0))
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
            pill.bg(palette.danger).text_color(palette.danger_fg)
        })
        .when(!danger, |pill| {
            pill.bg(palette.accent).text_color(palette.accent_fg)
        })
}

/// 根据文件夹路径或中文名挑选语义图标。
pub(super) fn folder_icon(path: &str, name: &str) -> IconName {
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

pub(super) fn compose_templates(app: &HylkiApp) -> &[kitemail_mail_core::MailTemplate] {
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
pub(super) fn nav_row(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    count: Option<(u32, bool)>,
    selected: bool,
    palette: &theme::HylkiPalette,
) -> Stateful<Div> {
    let mut row = h_flex()
        .id(id)
        .min_h(px(NAV_ROW_HEIGHT))
        .py_1()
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
                            .label(tr("写邮件", "Compose"))
                            .icon(IconName::Plus)
                            .rounded(px(8.0))
                            .min_h(px(38.0))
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
                            .min_h(px(38.0))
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
                                    tr("收件箱", "Inbox"),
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
                                    Some(Box::new({
                                        let menu_entity = cx.entity();
                                        move |menu, _, cx| {
                                            let menu_handle = cx.entity();
                                            menu_entity.update(cx, |app, cx| {
                                                app.attach_row_menu_popup(menu_handle, cx)
                                            });
                                            let menu_entity = menu_entity.clone();
                                            menu.item(
                                                PopupMenuItem::new(tr(
                                                    "全部标为已读（所有账号收件箱）",
                                                    "Mark all as read (all inboxes)",
                                                ))
                                                .disabled(demo_mode)
                                                .on_click(move |_, _, cx| {
                                                    menu_entity.update(cx, |this, cx| {
                                                        this.mark_all_inboxes_read(cx);
                                                    });
                                                }),
                                            )
                                        }
                                    })),
                                    None,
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
                                    tr("未读", "Unread"),
                                    None,
                                    sb.unread_counts,
                                    is_unread_selected,
                                    multi_account,
                                    false,
                                    &[],
                                    |this, cx| this.select_unified_view(CurrentView::Unread, cx),
                                    None,
                                    None,
                                ))
                            })
                            .when(sb.unified.starred, |el| {
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-starred",
                                    IconName::Star,
                                    tr("已加星标", "Starred"),
                                    None,
                                    sb.unread_counts,
                                    is_starred_selected,
                                    multi_account,
                                    false,
                                    &[],
                                    |this, cx| this.select_unified_view(CurrentView::Starred, cx),
                                    None,
                                    None,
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
                                    tr("已发送", "Sent"),
                                    None,
                                    sb.unread_counts,
                                    is_sent_selected,
                                    multi_account,
                                    expanded,
                                    &sent_subrows,
                                    |this, cx| this.select_unified_view(CurrentView::Sent, cx),
                                    None,
                                    None,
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
                                    tr("草稿箱", "Drafts"),
                                    sb.unread_counts.then_some((drafts_count, false)),
                                    sb.unread_counts,
                                    is_drafts_selected,
                                    multi_account,
                                    expanded,
                                    &drafts_subrows,
                                    |this, cx| this.select_unified_view(CurrentView::Drafts, cx),
                                    None,
                                    None,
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
                                    tr("归档", "Archive"),
                                    None,
                                    sb.unread_counts,
                                    is_archive_selected,
                                    multi_account,
                                    expanded,
                                    &archive_subrows,
                                    |this, cx| this.select_unified_view(CurrentView::Archive, cx),
                                    None,
                                    (!demo_mode).then_some(UnifiedDropTarget::Archive),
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
                                    tr("垃圾邮件", "Spam"),
                                    None,
                                    sb.unread_counts,
                                    is_junk_selected,
                                    multi_account,
                                    expanded,
                                    &junk_subrows,
                                    |this, cx| this.select_unified_view(CurrentView::Junk, cx),
                                    None,
                                    (!demo_mode).then_some(UnifiedDropTarget::Junk),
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
                                    tr("已删除", "Trash"),
                                    None,
                                    sb.unread_counts,
                                    is_trash_selected,
                                    multi_account,
                                    expanded,
                                    &trash_subrows,
                                    |this, cx| this.select_unified_view(CurrentView::Trash, cx),
                                    None,
                                    (!demo_mode).then_some(UnifiedDropTarget::Trash),
                                ))
                            })
                            .when(sb.unified.snoozed, |el| {
                                el.child(unified_row_with_subrows(
                                    app,
                                    &p,
                                    cx,
                                    "nav-snoozed",
                                    IconName::AlarmClock,
                                    tr("稍后处理", "Snoozed"),
                                    None,
                                    sb.unread_counts,
                                    is_snoozed_selected,
                                    multi_account,
                                    false,
                                    &[],
                                    |this, cx| this.select_unified_view(CurrentView::Snoozed, cx),
                                    None,
                                    None,
                                ))
                            })
                            .when(!outbox_items.is_empty(), |el| {
                                let now_utc = chrono::Utc::now().timestamp();
                                el.child(
                                    nav_row(
                                        "nav-outbox",
                                        IconName::TriangleAlert,
                                        tr("发件箱待处理", "Outbox"),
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
                                                tr("发送结果待确认", "Delivery uncertain")
                                                    .to_string(),
                                                Some(
                                                    tr(
                                                        "请先核对已发送文件夹或收件人，避免重复发送",
                                                        "Check Sent folder or recipient first to avoid duplicate sends",
                                                    )
                                                    .to_string(),
                                                ),
                                            ),
                                            OutboxStatus::Failed => (
                                                tr("发送失败", "Failed to send").to_string(),
                                                None,
                                            ),
                                            OutboxStatus::Sending => {
                                                (tr("正在发送", "Sending").to_string(), None)
                                            }
                                            OutboxStatus::Queued => match item.send_at {
                                                Some(ts) if !in_active_undo && ts > now_utc => {
                                                    let scheduled =
                                                        crate::compose_schedule::schedule_label(ts);
                                                    let detail =
                                                        if current_locale() == UiLocale::EnUs {
                                                            format!("Scheduled for {scheduled}")
                                                        } else {
                                                            format!("计划于 {scheduled} 发送")
                                                        };
                                                    (
                                                        tr("已定时", "Scheduled").to_string(),
                                                        Some(detail),
                                                    )
                                                }
                                                Some(ts) if in_active_undo && ts > now_utc => {
                                                    let secs = ts - now_utc;
                                                    let detail =
                                                        if current_locale() == UiLocale::EnUs {
                                                            format!("Sending in {secs}s")
                                                        } else {
                                                            format!("剩余 {secs} 秒")
                                                        };
                                                    (
                                                        tr("等待发送", "Queued").to_string(),
                                                        Some(detail),
                                                    )
                                                }
                                                _ => (
                                                    tr("等待发送", "Queued").to_string(),
                                                    Some(
                                                        tr(
                                                            "已到投递时刻，等待后台处理",
                                                            "Due now, waiting for background delivery",
                                                        )
                                                        .to_string(),
                                                    ),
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
                                            tr("(无主题)", "(No subject)").to_string()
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
                                                    .tooltip(tr("移除此记录", "Dismiss"))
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
                                                        .child(SharedString::from(
                                                            if current_locale() == UiLocale::EnUs {
                                                                format!("To: {to_text}")
                                                            } else {
                                                                format!("致：{to_text}")
                                                            },
                                                        )),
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
                                                            .text_xs()
                                                            .label(if is_detail_open {
                                                                tr("收起", "Collapse")
                                                            } else {
                                                                tr("展开错误", "Show error")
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
                                                        tr("撤销发送", "Undo send")
                                                    } else {
                                                        tr("恢复草稿", "Restore draft")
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
                                                    .label(tr("立即发送", "Send now"))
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
                                                        .label(tr("编辑重发", "Edit & resend"))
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
                                                    .label(tr("移除", "Remove"))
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
                                                        .label(tr("重试", "Retry"))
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
                                                        .label(tr("编辑", "Edit"))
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
                                                    .label(tr("核对已发送", "Check Sent"))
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
                                                .label(tr("已核对移除", "Dismiss"))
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
                                            .child(tr(
                                                "尚未配置邮箱，请在右侧添加账号。",
                                                "No email accounts yet. Add an account on the right.",
                                            )),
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
                                tr("联系人", "Contacts"),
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
                                tr("附件", "Attachments"),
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
