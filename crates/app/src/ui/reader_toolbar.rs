//! 阅读器工具栏（第 10 项）：按 `prefs.reader_toolbar()` 生成左组、右组与溢出菜单，
//! 主阅读器（`ui/reader.rs`）与独立阅读窗（`ui/message_window.rs`）共用同一套解析
//! 与渲染。折叠按阅读器窗格可用宽度判定，左组始终保留，右组按配置顺序进入 ⋯。

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu};
use gpui_kit::component::{Disableable, Selectable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{AnyElement, App, Context, IntoElement, SharedString, Styled, Window};
use kitemail_mail_core::config::{ReaderToolbarLayout, ToolbarItem};

use crate::i18n::tr;

/// 单个紧凑图标按钮（含间距）在顶栏里占的宽度估算。
const ITEM_PITCH: f32 = 34.0;
/// 顶栏固定开销：内边距、拖拽空白与窗口控制按钮。
const BAR_CHROME: f32 = 170.0;

/// 折叠后的分组结果（纯数据，便于单测）。
///
/// - `left`：始终平铺在顶栏左侧的一组，顺序即配置顺序。
/// - `right`：未折叠时平铺在右侧的一组。
/// - `overflow`：折叠时右组的同一份顺序，作为 ⋯ 菜单项。
///
/// 不在布局任何一组里的按钮（隐藏项）不会出现在这三个列表中。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReaderToolbarPlan {
    pub left: Vec<ToolbarItem>,
    pub right: Vec<ToolbarItem>,
    pub overflow: Vec<ToolbarItem>,
}

/// 按布局与折叠状态生成左组 / 右组 / 溢出菜单项；顺序严格按配置。
pub(crate) fn plan(layout: &ReaderToolbarLayout, folded: bool) -> ReaderToolbarPlan {
    if folded {
        ReaderToolbarPlan {
            left: layout.left.clone(),
            right: Vec::new(),
            overflow: layout.right.clone(),
        }
    } else {
        ReaderToolbarPlan {
            left: layout.left.clone(),
            right: layout.right.clone(),
            overflow: Vec::new(),
        }
    }
}

/// 渐进溢出规划结果：左组始终保留；右组与固定右侧按钮按可用宽度从右往左逐项收入 ⋯。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProgressiveToolbarPlan {
    pub plan: ReaderToolbarPlan,
    /// 右侧固定按钮（复制正文、新窗口打开、翻译等）保留平铺的个数（从左到右前 `extra_kept` 个）。
    pub extra_kept: usize,
    /// 是否需要展示「⋯」溢出按钮。
    pub has_overflow: bool,
}

/// 按阅读器窗格可用宽度渐进规划右组与固定按钮的溢出：
/// - `force_fold_all` 为 `true`（如「始终折叠」或专注模式折叠）时，右组与固定按钮全部收入 ⋯；
/// - 否则仅当总宽度不足时才出现 ⋯（预留 1 个槽位），并将超出的按钮从右往左逐项收入 ⋯。
pub(crate) fn plan_progressive(
    layout: &ReaderToolbarLayout,
    context: &ToolbarContext,
    extra: usize,
    available_width: f32,
    force_fold_all: bool,
) -> ProgressiveToolbarPlan {
    let left_rendered = layout
        .left
        .iter()
        .filter(|item| item_spec(**item, context).is_some())
        .count();
    let right_rendered_count = layout
        .right
        .iter()
        .filter(|item| item_spec(**item, context).is_some())
        .count();
    let total_slots = if available_width.is_finite() {
        ((available_width - BAR_CHROME) / ITEM_PITCH)
            .floor()
            .max(0.0) as usize
    } else {
        usize::MAX
    };
    let right_budget = total_slots.saturating_sub(left_rendered);
    let needed_right = right_rendered_count + extra;

    if !force_fold_all && needed_right <= right_budget {
        return ProgressiveToolbarPlan {
            plan: ReaderToolbarPlan {
                left: layout.left.clone(),
                right: layout.right.clone(),
                overflow: Vec::new(),
            },
            extra_kept: extra,
            has_overflow: false,
        };
    }

    let keep_slots = if force_fold_all {
        0
    } else {
        right_budget.saturating_sub(1)
    };
    let keep_right_rendered = keep_slots.min(right_rendered_count);
    let extra_kept = keep_slots.saturating_sub(keep_right_rendered).min(extra);

    let mut right = Vec::with_capacity(keep_right_rendered);
    let mut overflow = Vec::with_capacity(layout.right.len());
    let mut kept_rendered = 0usize;
    for item in &layout.right {
        if item_spec(*item, context).is_some() {
            if kept_rendered < keep_right_rendered {
                right.push(*item);
                kept_rendered += 1;
            } else {
                overflow.push(*item);
            }
        }
    }

    let has_overflow = !overflow.is_empty() || extra_kept < extra;
    ProgressiveToolbarPlan {
        plan: ReaderToolbarPlan {
            left: layout.left.clone(),
            right,
            overflow,
        },
        extra_kept,
        has_overflow,
    }
}

/// 平铺当前布局所需的阅读器窗格最小宽度。`extra` 是配置之外的固定工具按钮
/// （复制正文、新窗口等）数量；跳过当前上下文下实际不渲染的项（如
/// 缺标签时的 `Tags`、无文件夹或演示模式下的 `MoveTo`）。
pub(crate) fn fold_threshold(
    layout: &ReaderToolbarLayout,
    context: &ToolbarContext,
    extra: usize,
) -> f32 {
    let rendered = layout
        .left
        .iter()
        .chain(layout.right.iter())
        .filter(|item| item_spec(**item, context).is_some())
        .count();
    let count = (rendered + extra) as f32;
    BAR_CHROME + count * ITEM_PITCH
}

/// 阅读器窗格可用宽度（不是整个窗口宽度）：右侧分栏要减掉左栏与列表，
/// 阅读器在下方时只减左栏（列表与阅读器等宽）。
pub(crate) fn pane_width(
    window_width: f32,
    sidebar_width: f32,
    list_width: f32,
    reader_below: bool,
) -> f32 {
    let rest = (window_width - sidebar_width).max(0.0);
    if reader_below {
        rest
    } else {
        (rest - list_width).max(0.0)
    }
}

/// 当前邮件对象与各动作的可用条件。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ToolbarContext {
    /// 有当前邮件（阅读器已选中、独立窗有详情）。
    pub has_message: bool,
    pub flagged: bool,
    pub unread: bool,
    /// 演示模式不支持服务端归档 / 删除 / 移动。
    pub demo_mode: bool,
    /// 页内查找是否打开（用于按钮选中态）。
    pub find_open: bool,
    /// 有自定义标签可打。
    pub has_tags: bool,
    /// 有可移动的目标文件夹。
    pub has_folders: bool,
}

/// 单个按钮的解析结果：图标、标签、可用条件、是否带子菜单与选中态。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ToolbarItemSpec {
    pub icon: IconName,
    pub label: &'static str,
    pub enabled: bool,
    pub selected: bool,
    /// 「移动到」「标签」「稍后处理」走子菜单，其余直接触发动作。
    pub menu: bool,
}

/// 按 `ToolbarItem` 解析动作、可用条件与当前邮件对象；`None` 表示当前渲染不出来
/// （例如没有标签或没有可移动的目标文件夹），该项在工具栏与溢出菜单都不出现。
pub(crate) fn item_spec(item: ToolbarItem, ctx: &ToolbarContext) -> Option<ToolbarItemSpec> {
    use ToolbarItem as T;
    let spec = |icon, label, enabled, menu, selected| ToolbarItemSpec {
        icon,
        label,
        enabled,
        selected,
        menu,
    };
    let has_message = ctx.has_message;
    Some(match item {
        T::Reply => spec(
            IconName::Reply,
            tr("回复", "Reply"),
            has_message,
            false,
            false,
        ),
        T::ReplyAll => spec(
            IconName::ReplyAll,
            tr("回复全部", "Reply All"),
            has_message,
            false,
            false,
        ),
        T::Forward => spec(
            IconName::Forward,
            tr("转发", "Forward"),
            has_message,
            false,
            false,
        ),
        T::Star => spec(
            if ctx.flagged {
                IconName::StarFill
            } else {
                IconName::Star
            },
            if ctx.flagged {
                tr("取消星标", "Unstar")
            } else {
                tr("加星标", "Star")
            },
            has_message,
            false,
            ctx.flagged,
        ),
        T::Archive => spec(
            IconName::Archive,
            tr("归档", "Archive"),
            has_message && !ctx.demo_mode,
            false,
            false,
        ),
        T::Snooze => spec(
            IconName::AlarmClock,
            tr("稍后处理", "Snooze"),
            has_message,
            true,
            false,
        ),
        T::Delete => spec(
            IconName::Trash,
            tr("删除", "Delete"),
            has_message && !ctx.demo_mode,
            false,
            false,
        ),
        T::Spam => spec(
            IconName::Ban,
            tr("标记为垃圾邮件", "Mark as Spam"),
            has_message && !ctx.demo_mode,
            false,
            false,
        ),
        T::ReadUnread => spec(
            if ctx.unread {
                IconName::MailOpen
            } else {
                IconName::Mail
            },
            if ctx.unread {
                tr("标记为已读", "Mark as Read")
            } else {
                tr("标记为未读", "Mark as Unread")
            },
            has_message,
            false,
            false,
        ),
        // 没有标签 / 没有目标文件夹时与 Linux 一致：不显示这一项。
        T::Tags => {
            if !ctx.has_tags {
                return None;
            }
            spec(IconName::Tag, tr("标签", "Tags"), has_message, true, false)
        }
        T::MoveTo => {
            if !ctx.has_folders || ctx.demo_mode {
                return None;
            }
            spec(
                IconName::FolderClosed,
                tr("移动到文件夹...", "Move to Folder..."),
                has_message,
                true,
                false,
            )
        }
        T::Find => spec(
            IconName::Search,
            tr("页内查找 (Ctrl+F)", "Find in Message (Ctrl+F)"),
            has_message || ctx.find_open,
            false,
            ctx.find_open,
        ),
        T::Print => spec(
            IconName::FileText,
            tr("打印 / 导出 PDF", "Print / Export PDF"),
            has_message,
            false,
            false,
        ),
    })
}

/// 按钮被按下时宿主执行的动作（主阅读器 / 独立阅读窗各自实现）。
pub(crate) type ToolbarPress = Rc<dyn Fn(ToolbarItem, &mut Window, &mut App)>;

/// 「移动到」「标签」这类带子菜单的按钮由宿主构建菜单内容。
pub(crate) type ToolbarMenuBuilder =
    Rc<dyn Fn(ToolbarItem, PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

/// 子菜单开合回调类型（透传工具栏项，阅读器据此区分相邻子菜单并暂停快捷键处理）。
pub(crate) type ToolbarMenuOpen = Rc<dyn Fn(ToolbarItem, bool, &mut Window, &mut App)>;

/// 一组按钮的渲染参数。
pub(crate) struct ToolbarRender {
    pub context: ToolbarContext,
    pub id_prefix: &'static str,
    pub press: ToolbarPress,
    pub menu: Option<ToolbarMenuBuilder>,
    /// 子菜单开合回调（阅读器据此暂停快捷键处理）。
    pub on_menu_open: Option<ToolbarMenuOpen>,
}

/// 按给定顺序渲染一组按钮；隐藏项与宿主不支持的项跳过。
pub(crate) fn render_items(items: &[ToolbarItem], r: &ToolbarRender) -> Vec<AnyElement> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(spec) = item_spec(*item, &r.context) else {
            continue;
        };
        let id = format!("{}-{}", r.id_prefix, item.key());
        let button = Button::new(SharedString::from(id))
            .ghost()
            .compact()
            .icon(spec.icon)
            .tooltip(spec.label)
            .disabled(!spec.enabled)
            .when(spec.selected, |b| b.selected(true))
            .when(*item == ToolbarItem::Star && spec.selected, |b| {
                b.text_color(crate::theme::star_gold())
            });
        let element: AnyElement = match (spec.menu, r.menu.as_ref()) {
            (true, Some(builder)) => {
                let builder = builder.clone();
                let open = r.on_menu_open.clone();
                let it = *item;
                let button =
                    button.dropdown_menu(move |menu, window, cx| builder(it, menu, window, cx));
                match open {
                    Some(open) => button
                        .on_open_change(move |is_open, window, cx| open(it, *is_open, window, cx))
                        .into_any_element(),
                    None => button.into_any_element(),
                }
            }
            _ => {
                let press = r.press.clone();
                let it = *item;
                button
                    .on_click(move |_, window, cx| press(it, window, cx))
                    .into_any_element()
            }
        };
        out.push(element);
    }
    out
}

/// 溢出菜单单条目构建方式（供渲染与单测共用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverflowEntryKind {
    Action,
    Submenu,
    Disabled,
}

/// 决定溢出菜单条目的分支：禁用态走置灰条目，启用的子菜单项且宿主提供构建器时走二级子菜单。
pub(crate) fn overflow_entry_kind(
    spec: &ToolbarItemSpec,
    has_menu_builder: bool,
) -> OverflowEntryKind {
    if !spec.enabled {
        OverflowEntryKind::Disabled
    } else if spec.menu && has_menu_builder {
        OverflowEntryKind::Submenu
    } else {
        OverflowEntryKind::Action
    }
}

/// 把折叠后的右组按配置顺序追加到 ⋯ 菜单；隐藏项与不支持的项同样不出现。
/// `Tags` / `MoveTo` 等 `spec.menu == true` 的项构建二级子菜单。
pub(crate) fn append_overflow(
    menu: PopupMenu,
    plan: &ReaderToolbarPlan,
    context: &ToolbarContext,
    press: &ToolbarPress,
    menu_builder: Option<&ToolbarMenuBuilder>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let mut menu = menu;
    for item in &plan.overflow {
        let Some(spec) = item_spec(*item, context) else {
            continue;
        };
        if overflow_entry_kind(&spec, menu_builder.is_some()) == OverflowEntryKind::Submenu {
            if let Some(builder) = menu_builder {
                let builder = builder.clone();
                let it = *item;
                menu = menu.submenu_with_icon(
                    Some(gpui_kit::component::Icon::new(spec.icon)),
                    spec.label,
                    window,
                    cx,
                    move |sub, window, cx| builder(it, sub, window, cx),
                );
                continue;
            }
        }
        let press = press.clone();
        let it = *item;
        let icon = if *item == ToolbarItem::Star && spec.selected {
            gpui_kit::component::Icon::new(spec.icon).text_color(crate::theme::star_gold())
        } else {
            gpui_kit::component::Icon::new(spec.icon)
        };
        menu = menu.item(
            gpui_kit::component::menu::PopupMenuItem::new(spec.label)
                .icon(icon)
                .disabled(!spec.enabled)
                .on_click(move |_, window, cx| press(it, window, cx)),
        );
    }
    menu
}

#[cfg(test)]
mod tests {
    use super::*;
    use kitemail_mail_core::config::ToolbarSide;

    fn default_layout() -> ReaderToolbarLayout {
        ReaderToolbarLayout::default()
    }

    /// 移组：右组按钮放到左组指定位置后，左组按新顺序平铺，右组不再包含它；
    /// 左组满员时先腾一个位置再放入。
    #[test]
    fn moving_item_between_groups_follows_layout() {
        let mut layout = default_layout();
        // 左组默认已满（LEFT_MAX）：先把「回复」隐藏腾出位置。
        layout.place(ToolbarItem::Reply, None, 0);
        layout.place(ToolbarItem::Find, Some(ToolbarSide::Left), 0);
        let p = plan(&layout, false);
        assert_eq!(p.left.first(), Some(&ToolbarItem::Find));
        assert!(!p.right.contains(&ToolbarItem::Find));
        assert!(p.overflow.is_empty());

        // 反向：左组的星标移到右组末尾。
        let mut layout = default_layout();
        let end = layout.right.len();
        layout.place(ToolbarItem::Star, Some(ToolbarSide::Right), end);
        let p = plan(&layout, false);
        assert_eq!(p.right.last(), Some(&ToolbarItem::Star));
        assert!(!p.left.contains(&ToolbarItem::Star));
    }

    /// 上移 / 下移只在所属组内换位，并原样反映到平铺顺序。
    #[test]
    fn moving_item_within_group_keeps_order() {
        let mut layout = default_layout();
        layout.move_within(ToolbarItem::Archive, -1);
        let p = plan(&layout, false);
        assert_eq!(
            p.left.iter().position(|i| *i == ToolbarItem::Archive),
            Some(3) // 原本在下标 4，上移一位
        );
        assert_eq!(p.left.get(2), Some(&ToolbarItem::Forward));

        let mut layout = default_layout();
        layout.move_within(ToolbarItem::Snooze, 1);
        let p = plan(&layout, false);
        assert_eq!(p.right.first(), Some(&ToolbarItem::Tags));
        assert_eq!(p.right.get(1), Some(&ToolbarItem::Snooze));
    }

    /// 隐藏项（两组都不含）既不在正常工具栏，也不在溢出菜单。
    #[test]
    fn hidden_item_never_rendered() {
        let mut layout = default_layout();
        layout.place(ToolbarItem::Print, None, 0);
        let p = plan(&layout, true);
        assert!(!p.left.contains(&ToolbarItem::Print));
        assert!(!p.right.contains(&ToolbarItem::Print));
        assert!(!p.overflow.contains(&ToolbarItem::Print));
        // 折叠后 ⋯ 里的项都能解析到动作，隐藏项一个都不出现。
        let ctx = ToolbarContext {
            has_message: true,
            has_folders: true,
            has_tags: true,
            ..ToolbarContext::default()
        };
        let labels: Vec<_> = p
            .overflow
            .iter()
            .filter_map(|i| item_spec(*i, &ctx))
            .map(|s| s.label)
            .collect();
        assert!(!labels.contains(&"打印 / 导出 PDF"));
    }

    /// 恢复默认：默认布局分组与顺序固定，折叠后右组顺序不变地进入 ⋯。
    #[test]
    fn default_layout_and_fold_keep_right_order() {
        let layout = default_layout();
        let flat = plan(&layout, false);
        let folded = plan(&layout, true);
        assert_eq!(flat.left, layout.left);
        assert_eq!(flat.right, layout.right);
        assert_eq!(folded.left, layout.left);
        assert!(folded.right.is_empty());
        assert_eq!(folded.overflow, flat.right);
    }

    /// 按窗格宽度折叠：阈值之内右组平铺，低于阈值时右组整组进 ⋯。
    #[test]
    fn fold_by_pane_width_keeps_group_order() {
        let layout = default_layout();
        let ctx = ToolbarContext {
            has_message: true,
            has_tags: true,
            has_folders: true,
            ..ToolbarContext::default()
        };
        let needed = fold_threshold(&layout, &ctx, 2);
        let wide = pane_width(1400.0, 240.0, 360.0, false);
        let narrow = pane_width(900.0, 240.0, 360.0, false);
        assert!(wide >= needed);
        assert!(narrow < needed);
        assert_eq!(plan(&layout, narrow < needed).overflow, layout.right);
        // 阅读器在下方时列表与阅读器等宽，宽度只减左栏。
        assert_eq!(pane_width(900.0, 240.0, 360.0, true), 660.0);
    }

    /// 折叠阈值跳过实际不渲染的项（如无标签时的 Tags、演示模式下的 MoveTo）。
    #[test]
    fn fold_threshold_skips_unrendered_items() {
        let layout = default_layout();
        let full_ctx = ToolbarContext {
            has_message: true,
            has_tags: true,
            has_folders: true,
            demo_mode: false,
            ..ToolbarContext::default()
        };
        let sparse_ctx = ToolbarContext {
            has_message: true,
            has_tags: false,
            has_folders: false,
            demo_mode: true,
            ..ToolbarContext::default()
        };
        // `sparse_ctx` 下 `Tags` / `MoveTo` 不渲染，计入阈值的项数应少于完整上下文。
        let full_rendered = layout
            .left
            .iter()
            .chain(layout.right.iter())
            .filter(|i| item_spec(**i, &full_ctx).is_some())
            .count();
        assert_eq!(
            fold_threshold(&layout, &full_ctx, 2),
            BAR_CHROME + (full_rendered + 2) as f32 * ITEM_PITCH
        );
        assert!(fold_threshold(&layout, &sparse_ctx, 2) < fold_threshold(&layout, &full_ctx, 2));
    }

    /// 溢出菜单对 `Tags` / `MoveTo`（`spec.menu == true`）走二级子菜单分支，其余走普通动作分支。
    #[test]
    fn overflow_entry_kind_routes_tags_and_move_to_submenu() {
        let ctx = ToolbarContext {
            has_message: true,
            has_tags: true,
            has_folders: true,
            flagged: true,
            ..ToolbarContext::default()
        };
        let tags_spec = item_spec(ToolbarItem::Tags, &ctx).unwrap();
        let move_spec = item_spec(ToolbarItem::MoveTo, &ctx).unwrap();
        let star_spec = item_spec(ToolbarItem::Star, &ctx).unwrap();
        assert!(tags_spec.menu);
        assert!(move_spec.menu);
        assert!(star_spec.selected);
        assert_eq!(
            overflow_entry_kind(&tags_spec, true),
            OverflowEntryKind::Submenu
        );
        assert_eq!(
            overflow_entry_kind(&move_spec, true),
            OverflowEntryKind::Submenu
        );
        assert_eq!(
            overflow_entry_kind(&tags_spec, false),
            OverflowEntryKind::Action
        );
        assert_eq!(
            overflow_entry_kind(&star_spec, true),
            OverflowEntryKind::Action
        );

        let idle_ctx = ToolbarContext {
            has_message: false,
            has_tags: true,
            has_folders: true,
            ..ToolbarContext::default()
        };
        let idle_tags = item_spec(ToolbarItem::Tags, &idle_ctx).unwrap();
        assert_eq!(
            overflow_entry_kind(&idle_tags, true),
            OverflowEntryKind::Disabled
        );
    }

    /// `Snooze` 已接通并走子菜单；缺少标签 / 目标文件夹的项解析为空，宿主不生成按钮。
    #[test]
    fn snooze_enabled_and_missing_context_items_not_rendered() {
        let ctx = ToolbarContext {
            has_message: true,
            ..ToolbarContext::default()
        };
        let snooze = item_spec(ToolbarItem::Snooze, &ctx).expect("稍后处理按钮应可渲染");
        assert!(snooze.enabled);
        assert!(snooze.menu);
        assert_eq!(snooze.icon, IconName::AlarmClock);
        assert_eq!(
            overflow_entry_kind(&snooze, true),
            OverflowEntryKind::Submenu
        );
        // 没有标签 / 目标文件夹时同样不出现。
        assert!(item_spec(ToolbarItem::Tags, &ctx).is_none());
        assert!(item_spec(ToolbarItem::MoveTo, &ctx).is_none());
        // 没有当前邮件时动作置灰但仍占位（保持配置顺序）。
        let idle = ToolbarContext::default();
        let reply = item_spec(ToolbarItem::Reply, &idle).expect("回复按钮仍占位");
        assert!(!reply.enabled);
        let idle_snooze = item_spec(ToolbarItem::Snooze, &idle).expect("无邮件时稍后处理置灰占位");
        assert!(!idle_snooze.enabled);
    }

    #[test]
    fn find_button_tooltip_and_enabled_state_align_with_reader_shortcut() {
        let idle = ToolbarContext::default();
        let idle_find = item_spec(ToolbarItem::Find, &idle).expect("无邮件时查找按钮占位");
        assert_eq!(idle_find.label, "页内查找 (Ctrl+F)");
        assert!(!idle_find.enabled);
        assert!(!idle_find.selected);

        let active = ToolbarContext {
            has_message: true,
            find_open: true,
            ..ToolbarContext::default()
        };
        let active_find = item_spec(ToolbarItem::Find, &active).unwrap();
        assert_eq!(active_find.label, "页内查找 (Ctrl+F)");
        assert!(active_find.enabled);
        assert!(active_find.selected);
    }

    #[test]
    fn progressive_overflow_spills_right_to_left_as_width_shrinks() {
        let layout = default_layout();
        let ctx = ToolbarContext {
            has_message: true,
            has_tags: true,
            has_folders: true,
            ..ToolbarContext::default()
        };
        let extra = 2;
        let left_count = layout
            .left
            .iter()
            .filter(|i| item_spec(**i, &ctx).is_some())
            .count();
        let right_items: Vec<_> = layout
            .right
            .iter()
            .copied()
            .filter(|i| item_spec(*i, &ctx).is_some())
            .collect();
        let right_count = right_items.len();

        // 1. 宽度足够时全部平铺，不显示 ⋯
        let full_width = BAR_CHROME + (left_count + right_count + extra) as f32 * ITEM_PITCH;
        let full = plan_progressive(&layout, &ctx, extra, full_width, false);
        assert!(!full.has_overflow);
        assert_eq!(full.extra_kept, extra);
        assert_eq!(full.plan.right, right_items);
        assert!(full.plan.overflow.is_empty());

        // 2. 少 1 个槽位：由于必须给 ⋯ 预留 1 槽，实际保留槽位为 right_count + extra - 2
        //    即先溢出全部 2 个 extra 固定按钮（复制/新窗口），右组配置项仍全部留在外面。
        let step1 = plan_progressive(&layout, &ctx, extra, full_width - ITEM_PITCH, false);
        assert!(step1.has_overflow);
        assert_eq!(step1.extra_kept, 0);
        assert_eq!(step1.plan.right, right_items);
        assert!(step1.plan.overflow.is_empty());

        // 3. 再少 1 个槽位：右组最后一项进入 overflow，其余仍平铺且保持配置顺序。
        let step2 = plan_progressive(&layout, &ctx, extra, full_width - 2.0 * ITEM_PITCH, false);
        assert!(step2.has_overflow);
        assert_eq!(step2.extra_kept, 0);
        assert_eq!(step2.plan.right, right_items[..right_count - 1]);
        assert_eq!(step2.plan.overflow, right_items[right_count - 1..]);

        // 4. 强制全折叠：左组保留，右组全部按原顺序进入 overflow，extra 全部进入菜单。
        let forced = plan_progressive(&layout, &ctx, extra, full_width * 2.0, true);
        assert!(forced.has_overflow);
        assert_eq!(forced.extra_kept, 0);
        assert!(forced.plan.right.is_empty());
        assert_eq!(forced.plan.overflow, right_items);

        // 5. 极窄宽度不出现负溢出或 panic。
        let tiny = plan_progressive(&layout, &ctx, extra, 10.0, false);
        assert!(tiny.has_overflow);
        assert_eq!(tiny.extra_kept, 0);
        assert!(tiny.plan.right.is_empty());
        assert_eq!(tiny.plan.overflow, right_items);
    }
}
