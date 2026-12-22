use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::ContextMenuExt;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, Selectable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, rems, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled,
};
use kitemail_mail_core::config;
use kitemail_mail_core::{FolderSummary, OutboxStatus};

use crate::app::{CurrentView, HylkiApp, MainContentView};
use crate::i18n::{current_locale, tr, UiLocale};
use crate::theme;
use crate::ui::avatar;

use super::folders::{account_context_menu, account_context_menu_spec};
use super::menu::main_menu_button;
use super::tree::{classified_role, unified_subrow_folder, FolderRole};
use super::HEADER_HEIGHT;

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
    let (sidebar_bg, border, accent, accent_fg, danger, danger_fg) = (
        p.sidebar,
        p.border,
        p.accent,
        p.accent_fg,
        p.danger,
        p.danger_fg,
    );
    let demo_mode = app.demo_mode;
    let data_dir = config::data_dir();
    let unified_unread = app.unified_unread_count();
    let outbox_pending = app
        .outbox_by_account
        .values()
        .flat_map(|items| items.iter())
        .filter(|item| matches!(item.status, OutboxStatus::Uncertain | OutboxStatus::Failed))
        .count() as u32;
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
                    .tooltip(tr("写邮件", "Compose"))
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
                                .tooltip(tr("统一收件箱", "Unified Inbox"))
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
                                        .min_h(px(16.0))
                                        .bg(accent)
                                        .border_1()
                                        .border_color(sidebar_bg)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .px_0p5()
                                        .text_size(rems(0.625))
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
        // 发件箱待确认 / 失败告警入口：点击展开完整侧栏并定位到发件箱列表。
        .when(outbox_pending > 0, |el| {
            el.child(
                h_flex().flex_shrink_0().justify_center().pb_2().child(
                    div()
                        .relative()
                        .child(
                            Button::new("rail-outbox-pending")
                                .ghost()
                                .compact()
                                .icon(IconName::TriangleAlert)
                                .tooltip(if current_locale() == UiLocale::EnUs {
                                    format!("Outbox pending: {outbox_pending}")
                                } else {
                                    format!("发件箱待处理：{outbox_pending} 封")
                                })
                                .selected(app.outbox_expanded && app.sidebar_peek_open)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if this.auto_rail_active || this.focus_mode {
                                        this.sidebar_peek_open = true;
                                    } else {
                                        this.sidebar_hidden = false;
                                        this.mutate_preferences(cx, |prefs| {
                                            prefs.sidebar_collapsed = false;
                                        });
                                    }
                                    this.outbox_expanded = true;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .absolute()
                                .top(px(-4.0))
                                .right(px(-6.0))
                                .rounded_full()
                                .min_w(px(16.0))
                                .min_h(px(16.0))
                                .bg(danger)
                                .border_1()
                                .border_color(sidebar_bg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .px_0p5()
                                .text_size(rems(0.625))
                                .text_color(danger_fg)
                                .font_weight(gpui_kit::FontWeight::BOLD)
                                .child(SharedString::from(if outbox_pending > 99 {
                                    "99+".to_string()
                                } else {
                                    outbox_pending.to_string()
                                })),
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
                        let account_tooltip = if acc.display_label() == acc.email {
                            acc.email.clone()
                        } else {
                            format!("{} ({})", acc.display_label(), acc.email)
                        };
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
                            .tooltip(move |window, cx| {
                                Tooltip::new(account_tooltip.clone()).build(window, cx)
                            })
                            .context_menu(move |menu, _, cx| {
                                let menu_handle = cx.entity();
                                rail_menu_entity.update(cx, |app, cx| {
                                    app.attach_row_menu_popup(menu_handle, cx)
                                });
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
                                .tooltip(tr("联系人", "Contacts"))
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
                                .tooltip(tr("附件", "Attachments"))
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
