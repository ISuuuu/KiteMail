use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, Context, Div, InteractiveElement, IntoElement, ParentElement, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::config::AccountConfig;
use kitemail_mail_core::FolderSummary;

use crate::app::{CurrentView, HylkiApp};
use crate::i18n::tr;
use crate::theme;
use crate::ui::avatar;

use super::folders::append_folder_export_menu_items;
use super::state::{mutate_sidebar_ui_state, SidebarUiState};
use super::{count_pill, nav_row, NAV_ROW_HEIGHT};
use crate::ui::message_list::MessageDragPayload;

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
        .min_h(px(NAV_ROW_HEIGHT))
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
    div().w(px(18.0)).min_h(px(NAV_ROW_HEIGHT)).flex_shrink_0()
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
        .min_h(px(26.0))
        .py_0p5()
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

/// 统一导航行拖放动作：归档 / 垃圾邮件 / 已删除。
#[derive(Clone, Copy)]
pub(super) enum UnifiedDropTarget {
    Archive,
    Junk,
    Trash,
}

type UnifiedRowContextMenuBuilder =
    Box<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static>;

/// 统一行整块：左侧展开箭头（≥2 启用账号时）+ 行本体 + 账号子行列表。
#[allow(clippy::too_many_arguments)]
pub(super) fn unified_row_with_subrows(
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
    context_menu: Option<UnifiedRowContextMenuBuilder>,
    drop_target: Option<UnifiedDropTarget>,
) -> gpui_kit::AnyElement {
    let has_subrows = multi_account && !subrows.is_empty();
    let accent = p.accent;
    let soft = p.accent_soft();
    let row_el = nav_row(
        row_id,
        icon,
        label,
        if expanded && has_subrows { None } else { count },
        selected,
        p,
    )
    .flex_1()
    .on_click(cx.listener(move |this, _, _, cx| on_select(this, cx)))
    .when_some(drop_target, |row, target| {
        row.drag_over::<MessageDragPayload>(move |style, _, _, _| {
            style.bg(soft).border_1().border_color(accent)
        })
        .on_drop::<MessageDragPayload>(cx.listener(
            move |this, dragged: &MessageDragPayload, _, cx| {
                let targets = dragged.targets.clone();
                if targets.is_empty() {
                    return;
                }
                let selection_matches = targets.len() > 1
                    && this.selected_message_ids.len() == targets.len()
                    && targets
                        .iter()
                        .all(|(_, id)| this.selected_message_ids.contains(id));
                if selection_matches {
                    match target {
                        UnifiedDropTarget::Archive => this.batch_archive(cx),
                        UnifiedDropTarget::Junk => this.batch_mark_spam(cx),
                        UnifiedDropTarget::Trash => this.batch_delete(cx),
                    }
                } else {
                    for (acc_id, msg_id) in targets {
                        match target {
                            UnifiedDropTarget::Archive => this.archive_message(acc_id, msg_id, cx),
                            UnifiedDropTarget::Junk => this.mark_spam_message(acc_id, msg_id, cx),
                            UnifiedDropTarget::Trash => this.delete_message(acc_id, msg_id, cx),
                        }
                    }
                }
            },
        ))
    });
    let row_el: gpui_kit::AnyElement = match context_menu {
        Some(menu_builder) => row_el
            .context_menu(move |menu, window, cx| menu_builder(menu, window, cx))
            .into_any_element(),
        None => row_el.into_any_element(),
    };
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
                .child(row_el),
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
pub(super) fn favorites_section(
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
                .min_h(px(NAV_ROW_HEIGHT))
                .py_0p5()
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
                        .child(tr("收藏", "Favorites")),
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
                let folder_name = name.clone();
                h_flex()
                    .id(SharedString::from(format!("fav-{acc_id}-{folder_id}")))
                    .min_h(px(NAV_ROW_HEIGHT))
                    .py_0p5()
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
                    .context_menu(move |menu, _, cx| {
                        let menu_handle = cx.entity();
                        menu_entity
                            .update(cx, |app, cx| app.attach_row_menu_popup(menu_handle, cx));
                        let menu_entity = menu_entity.clone();
                        if demo_mode {
                            let menu = menu
                                .item(
                                    PopupMenuItem::new(tr("全部标为已读", "Mark all as read"))
                                        .disabled(true),
                                )
                                .item(
                                    PopupMenuItem::new(tr("刷新此文件夹", "Refresh folder"))
                                        .disabled(true),
                                )
                                .item(
                                    PopupMenuItem::new(tr("移出收藏", "Remove from Favorites"))
                                        .disabled(true),
                                );
                            return append_folder_export_menu_items(
                                menu,
                                menu_entity,
                                true,
                                acc_id,
                                folder_id,
                                folder_name.clone(),
                            );
                        }
                        let menu = menu
                            .item(
                                PopupMenuItem::new(tr("全部标为已读", "Mark all as read"))
                                    .on_click({
                                        let e = menu_entity.clone();
                                        let path = path.clone();
                                        move |_, _, cx| {
                                            e.update(cx, |this, cx| {
                                                this.mark_folder_all_read(
                                                    acc_id,
                                                    folder_id,
                                                    path.clone(),
                                                    cx,
                                                );
                                            });
                                        }
                                    }),
                            )
                            .item(
                                PopupMenuItem::new(tr("刷新此文件夹", "Refresh folder")).on_click(
                                    {
                                        let e = menu_entity.clone();
                                        let path = path.clone();
                                        move |_, _, cx| {
                                            e.update(cx, |this, cx| {
                                                this.refresh_folder(
                                                    acc_id,
                                                    folder_id,
                                                    path.clone(),
                                                    cx,
                                                );
                                            });
                                        }
                                    },
                                ),
                            )
                            .item(
                                PopupMenuItem::new(tr("移出收藏", "Remove from Favorites"))
                                    .on_click({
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
                                    }),
                            );
                        append_folder_export_menu_items(
                            menu,
                            menu_entity,
                            false,
                            acc_id,
                            folder_id,
                            folder_name.clone(),
                        )
                    })
            }))
        })
}

/// 筛选文件夹分区（WP-07 Filtered Folders）：快捷筛选入口（未读 / 带附件 / 已加星标）。
pub(super) fn filtered_section(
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
        (
            "filt-unread",
            IconName::Mail,
            tr("未读邮件", "Unread"),
            "is:unread",
        ),
        (
            "filt-attachment",
            IconName::Paperclip,
            tr("带附件", "Has attachments"),
            "has:attachment",
        ),
        (
            "filt-starred",
            IconName::Star,
            tr("已加星标", "Starred"),
            "is:starred",
        ),
    ];
    let current_q = app.search_query.trim();
    v_flex()
        .pb_1()
        .gap_0p5()
        .child(
            h_flex()
                .id("filtered-section-header")
                .min_h(px(30.0))
                .py_0p5()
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
                        .child(tr("筛选文件夹", "Filters")),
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
                    .min_h(px(NAV_ROW_HEIGHT))
                    .py_0p5()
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
pub(super) fn smart_folders_section(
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
                .min_h(px(30.0))
                .py_0p5()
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
                        .child(tr("智能文件夹", "Smart Folders")),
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
                    .min_h(px(NAV_ROW_HEIGHT))
                    .py_0p5()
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
pub(super) fn tags_section(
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
                .min_h(px(30.0))
                .py_0p5()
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
                        .child(tr("标签", "Tags")),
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
                    .min_h(px(NAV_ROW_HEIGHT))
                    .py_0p5()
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
