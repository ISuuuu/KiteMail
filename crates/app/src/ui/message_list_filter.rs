//! 收件箱「排序与筛选」弹层（对齐 Linux 原版，见
//! docs/gpui-linux-settings-parity-audit.md 第 23 项）。
//!
//! 同一弹层并排三块：
//! 1. **显示与排序** —— 发件人／收件人单选、六种排序、「应用于所有文件夹」；
//! 2. **仅显示** —— 八个复选条件与「清除筛选」；
//! 3. **日期** —— 起始／结束日切换、月历、清除日期。
//!
//! 宽窗三列、窄窗按同一顺序堆叠并在弹层内滚动。点击任一项只改应用状态，
//! 弹层保持打开（可连续调整），由偏好与分页查询立即驱动列表刷新。

use chrono::{Datelike, NaiveDate};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::Icon;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, Anchor, AnyElement, Context, Div, ElementId, Entity, InteractiveElement, IntoElement,
    ParentElement, Stateful, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::{MessageSort, QuickFilterSet};

use crate::app::{DateEnd, HylkiApp, PopupOcclusionSource};
use crate::i18n::{current_locale, tr, UiLocale};
use crate::theme;

/// 三列并排所需的最小窗口宽度（低于此值按同一顺序纵向堆叠）。
const WIDE_PANEL_MIN_WIDTH: f32 = 720.0;
/// 弹层内日历格边长。
const CAL_CELL: f32 = 26.0;

/// 弹层内容构建所需的会话状态快照（全部为可 Copy 的纯值，便于回调捕获）。
#[derive(Clone, Copy)]
struct PanelState {
    p: theme::HylkiPalette,
    sort: MessageSort,
    sorts_active: bool,
    show_recipients: bool,
    filters: QuickFilterSet,
    days: [Option<NaiveDate>; 2],
    editing: Option<DateEnd>,
    cal_year: i32,
    cal_month: u8,
    wide: bool,
    header_collapsed: bool,
    search_open: bool,
}

/// 漏斗按钮是否处于激活态（含快捷筛选与侧栏标签筛选）。
pub(crate) fn is_filter_funnel_active(
    filters: &QuickFilterSet,
    active_tag_filter: Option<&str>,
) -> bool {
    !filters.is_empty() || active_tag_filter.is_some()
}

fn sort_display_label(sort: MessageSort) -> &'static str {
    match sort {
        MessageSort::DateNewest => tr("日期（最新优先）", "Date (newest first)"),
        MessageSort::DateOldest => tr("日期（最早优先）", "Date (oldest first)"),
        MessageSort::SenderAsc => tr("发件人（A-Z）", "Sender (A-Z)"),
        MessageSort::SenderDesc => tr("发件人（Z-A）", "Sender (Z-A)"),
        MessageSort::SubjectAsc => tr("主题（A-Z）", "Subject (A-Z)"),
        MessageSort::SubjectDesc => tr("主题（Z-A）", "Subject (Z-A)"),
        MessageSort::UnreadFirst => tr("未读优先", "Unread first"),
        MessageSort::StarredFirst => tr("星标优先", "Starred first"),
        MessageSort::AccountAsc => tr("账号（A-Z）", "Account (A-Z)"),
        MessageSort::AccountDesc => tr("账号（Z-A）", "Account (Z-A)"),
        MessageSort::AttachmentFirst => tr("含附件优先", "With attachments first"),
        MessageSort::ImportanceFirst => tr("高优先级优先", "High priority first"),
        MessageSort::TagsAsc => tr("标签（A-Z）", "Tags (A-Z)"),
        MessageSort::DueAsc => tr("截止日期（较早优先）", "Due date (earliest first)"),
        MessageSort::DueDesc => tr("截止日期（较晚优先）", "Due date (latest first)"),
        MessageSort::RecipientsAsc => tr("收件人（A-Z）", "Recipients (A-Z)"),
        MessageSort::RecipientsDesc => tr("收件人（Z-A）", "Recipients (Z-A)"),
        MessageSort::RepliedFirst => tr("已回复优先", "Replied first"),
    }
}

fn quick_filter_display_labels(filters: QuickFilterSet) -> Vec<&'static str> {
    let mut out = Vec::new();
    if filters.unread {
        out.push(tr("仅未读", "Unread only"));
    }
    if filters.starred {
        out.push(tr("仅星标", "Starred only"));
    }
    if filters.has_attachment {
        out.push(tr("含附件", "Has attachments"));
    }
    if filters.to_me {
        out.push(tr("直接发给我", "To me"));
    }
    if filters.from_contacts {
        out.push(tr("来自联系人", "From contacts"));
    }
    if filters.high_importance {
        out.push(tr("高优先级", "High priority"));
    }
    if filters.tagged {
        out.push(tr("含标签", "Tagged"));
    }
    if filters.today {
        out.push(tr("今天", "Today"));
    }
    out
}

fn en_month_name(month: u32) -> &'static str {
    match month {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        12 => "Dec",
        _ => "",
    }
}

/// 漏斗按钮悬停提示文案（包含排序与已激活筛选/标签条件）。
pub(crate) fn filter_funnel_tooltip(
    sort: MessageSort,
    filters: &QuickFilterSet,
    active_tag_filter: Option<&str>,
) -> String {
    let is_en = current_locale() == UiLocale::EnUs;
    let sort_label = sort_display_label(sort);
    let mut labels: Vec<String> = quick_filter_display_labels(*filters)
        .into_iter()
        .map(str::to_string)
        .collect();
    if let Some(tag) = active_tag_filter.filter(|t| !t.trim().is_empty()) {
        labels.push(if is_en {
            format!("Tag: {tag}")
        } else {
            format!("标签：{tag}")
        });
    }
    if labels.is_empty() {
        if is_en {
            format!("Sort & Filter ({sort_label})")
        } else {
            format!("排序与筛选（{sort_label}）")
        }
    } else if is_en {
        format!("Sort: {sort_label} | Filtered: {}", labels.join(", "))
    } else {
        format!("排序：{sort_label}｜已筛选：{}", labels.join("、"))
    }
}

/// 顶部栏「排序与筛选」按钮 + 三块式弹层。统一收件箱与账号收件箱共用。
pub(crate) fn filter_button(
    app: &HylkiApp,
    window: &Window,
    cx: &mut Context<HylkiApp>,
) -> impl IntoElement {
    let p = theme::current(cx);
    let filters = app.quick_filters;
    let sort = app.list_sort;
    let open = app.list_filter_open;
    let active_tag = app.active_tag_filter.as_deref();
    let active = is_filter_funnel_active(&filters, active_tag);
    let tooltip = filter_funnel_tooltip(sort, &filters, active_tag);
    let state = PanelState {
        p,
        sort,
        sorts_active: app.list_sort_overrides_active(),
        show_recipients: app.list_view_shows_recipients(),
        filters,
        days: app.filter_range_days(),
        editing: app.filter_date_editing,
        cal_year: app.filter_cal_year,
        cal_month: app.filter_cal_month,
        wide: window.viewport_size().width >= px(WIDE_PANEL_MIN_WIDTH),
        header_collapsed: app.effective_state().list.header_collapsed,
        search_open: app.search_open,
    };
    let entity = cx.entity();
    let entity_for_open = entity.clone();
    Popover::new("list-filter-popover")
        .anchor(Anchor::TopRight)
        .open(open)
        .overlay_closable(true)
        .trigger(
            Button::new("list-filter-menu")
                .ghost()
                .compact()
                .icon(IconName::ListFilter)
                .when(active, |btn| btn.text_color(p.accent))
                .tooltip(tooltip),
        )
        .content(move |_, _, _| panel(state, entity.clone()))
        .on_open_change(move |is_open, _, cx| {
            entity_for_open.update(cx, |app, cx| {
                app.list_filter_open = *is_open;
                // 弹层打开时正文 WebView2 让位，关闭后恢复，避免 HTML 盖住弹层。
                app.set_popup_occlusion(PopupOcclusionSource::ListFilter, *is_open);
                cx.notify();
            });
        })
}

/// 弹层主体：宽窗三列、窄窗纵向堆叠；超高时内部滚动。
fn panel(s: PanelState, entity: Entity<HylkiApp>) -> AnyElement {
    let body = if s.wide {
        h_flex().items_start().w(px(628.0)).max_h(px(480.0))
    } else {
        v_flex().w(px(236.0)).max_h(px(520.0))
    };
    let grid = body
        .id("list-filter-panel")
        .overflow_y_scrollbar()
        .text_sm()
        .text_color(s.p.text)
        .child(block_sort(&s, &entity))
        .child(column_divider(&s))
        .child(block_filters(&s, &entity))
        .child(column_divider(&s))
        .child(block_dates(&s, &entity));

    if !s.header_collapsed {
        return grid.into_any_element();
    }

    let search_entity = entity.clone();
    v_flex()
        .gap_1p5()
        .child(
            h_flex()
                .w_full()
                .pb_1p5()
                .border_b_1()
                .border_color(s.p.border)
                .items_center()
                .justify_between()
                .child(
                    Button::new("list-filter-search-toggle")
                        .ghost()
                        .compact()
                        .icon(IconName::Search)
                        .label(if s.search_open {
                            tr("收起搜索栏", "Hide search bar")
                        } else {
                            tr("搜索邮件（Ctrl+F）", "Search mail (Ctrl+F)")
                        })
                        .on_click(move |_, window, cx| {
                            search_entity.update(cx, |app, cx| {
                                if app.search_open {
                                    app.clear_and_close_search(window, cx);
                                } else {
                                    app.open_search(window, cx);
                                }
                                app.list_filter_open = false;
                                app.set_popup_occlusion(PopupOcclusionSource::ListFilter, false);
                            });
                        }),
                ),
        )
        .child(grid)
        .into_any_element()
}

fn column_divider(s: &PanelState) -> Div {
    if s.wide {
        div().w(px(1.0)).self_stretch().bg(s.p.border).mx(px(6.0))
    } else {
        div().h(px(1.0)).my(px(6.0)).bg(s.p.border)
    }
}

fn section_title(s: &PanelState, label: &'static str) -> Div {
    div()
        .px(px(6.0))
        .pt(px(2.0))
        .pb(px(3.0))
        .text_xs()
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(s.p.text_muted)
        .child(label)
}

/// 单一勾选行：左侧固定 14px 图标槽（选中显示对勾），`checked` 行不再响应点击。
fn check_row(
    p: theme::HylkiPalette,
    entity: Entity<HylkiApp>,
    id: impl Into<ElementId>,
    label: &'static str,
    checked: bool,
    enabled: bool,
    on_click: impl Fn(&mut HylkiApp, &mut Context<HylkiApp>) + 'static,
) -> Stateful<Div> {
    // 选中项本身不可再点（避免无意义的重载），但文字仍按正文色展示。
    let text_color = if enabled || checked {
        p.text
    } else {
        p.text_muted
    };
    let mut row = h_flex()
        .id(id)
        .min_h(px(26.0))
        .py_0p5()
        .px(px(6.0))
        .gap(px(5.0))
        .items_center()
        .rounded(px(5.0))
        .text_color(text_color)
        .child(div().w(px(14.0)).flex_shrink_0().when(checked, |el| {
            el.child(Icon::new(IconName::Check).size_3().text_color(p.accent))
        }))
        .child(div().flex_1().min_w_0().truncate().child(label));
    if enabled {
        row = row
            .cursor_pointer()
            .hover(move |style| style.bg(p.accent_soft()))
            .on_click(move |_, _, cx| {
                entity.update(cx, |app, cx| {
                    on_click(app, cx);
                    cx.notify();
                });
            });
    }
    row
}

/// 第一块：发件人／收件人单选 + 六种排序 + 应用于所有文件夹。
fn block_sort(s: &PanelState, entity: &Entity<HylkiApp>) -> Div {
    let p = s.p;
    let mut col = v_flex()
        .w(px(204.0))
        .flex_shrink_0()
        .gap(px(1.0))
        .child(section_title(s, tr("显示", "Show")));
    for (idx, (label, want_recipients)) in [
        (tr("发件人", "Senders"), false),
        (tr("收件人", "Recipients"), true),
    ]
    .into_iter()
    .enumerate()
    {
        let checked = s.show_recipients == want_recipients;
        col = col.child(check_row(
            p,
            entity.clone(),
            ("filter-names", idx),
            label,
            checked,
            !checked,
            move |app, cx| app.set_list_show_recipients(want_recipients, cx),
        ));
    }
    col = col.child(div().h(px(1.0)).my(px(4.0)).mx(px(6.0)).bg(p.border));
    col = col.child(section_title(s, tr("排序", "Sort by")));
    for (idx, sort) in MessageSort::ALL.into_iter().enumerate() {
        let checked = s.sort == sort;
        col = col.child(check_row(
            p,
            entity.clone(),
            ("filter-sort", idx),
            sort_display_label(sort),
            checked,
            !checked,
            move |app, cx| app.set_list_sort(sort, cx),
        ));
    }
    let sorts_active = s.sorts_active;
    let text_color = if sorts_active { p.accent } else { p.text_muted };
    let entity_apply = entity.clone();
    col.child(
        h_flex()
            .id("filter-apply-all")
            .mt(px(3.0))
            .min_h(px(26.0))
            .py_0p5()
            .px(px(6.0))
            .items_center()
            .rounded(px(5.0))
            .text_xs()
            .text_color(text_color)
            .when(sorts_active, |el| {
                el.cursor_pointer()
                    .hover(move |style| style.bg(p.accent_soft()))
                    .on_click(move |_, _, cx| {
                        entity_apply.update(cx, |app, cx| {
                            app.apply_list_sort_to_all_folders(cx);
                            cx.notify();
                        });
                    })
            })
            .child(tr("应用于所有文件夹", "Apply to all folders")),
    )
}

/// 第二块：八个复选条件 + 清除筛选。
fn block_filters(s: &PanelState, entity: &Entity<HylkiApp>) -> Div {
    let p = s.p;
    let f = s.filters;
    let items: [(&'static str, bool); 8] = [
        (tr("未读", "Unread"), f.unread),
        (tr("星标", "Starred"), f.starred),
        (tr("含附件", "Has attachments"), f.has_attachment),
        (tr("发给我", "To me"), f.to_me),
        (tr("来自联系人", "From contacts"), f.from_contacts),
        (tr("高优先级", "High priority"), f.high_importance),
        (tr("含标签", "Tagged"), f.tagged),
        (tr("今天", "Today"), f.today),
    ];
    let mut col = v_flex()
        .w(px(172.0))
        .flex_shrink_0()
        .gap(px(1.0))
        .child(section_title(s, tr("仅显示", "Show only")));
    for (idx, (label, checked)) in items.into_iter().enumerate() {
        col = col.child(check_row(
            p,
            entity.clone(),
            ("filter-flag", idx),
            label,
            checked,
            true,
            move |app, cx| match idx {
                0 => app.toggle_quick_filter_unread(cx),
                1 => app.toggle_quick_filter_starred(cx),
                2 => app.toggle_quick_filter_attachment(cx),
                3 => app.toggle_quick_filter_to_me(cx),
                4 => app.toggle_quick_filter_from_contacts(cx),
                5 => app.toggle_quick_filter_high_importance(cx),
                6 => app.toggle_quick_filter_tagged(cx),
                _ => app.toggle_quick_filter_today(cx),
            },
        ));
    }
    let can_clear = !f.is_empty();
    let text_color = if can_clear { p.accent } else { p.text_muted };
    let entity_clear = entity.clone();
    col.child(
        h_flex()
            .id("filter-clear")
            .mt(px(3.0))
            .min_h(px(26.0))
            .py_0p5()
            .px(px(6.0))
            .items_center()
            .rounded(px(5.0))
            .text_xs()
            .text_color(text_color)
            .when(can_clear, |el| {
                el.cursor_pointer()
                    .hover(move |style| style.bg(p.accent_soft()))
                    .on_click(move |_, _, cx| {
                        entity_clear.update(cx, |app, cx| {
                            app.clear_quick_filters(cx);
                            cx.notify();
                        });
                    })
            })
            .child(tr("清除筛选", "Clear filters")),
    )
}

/// 第三块：起始／结束日期切换 + 月历 + 清除日期。
fn block_dates(s: &PanelState, entity: &Entity<HylkiApp>) -> Div {
    let p = s.p;
    let [from, to] = s.days;
    let mut col = v_flex()
        .flex_1()
        .min_w_0()
        .gap(px(1.0))
        .child(section_title(s, tr("日期", "Date")));
    // 起始／结束两端：点击切换日历编辑端，当前编辑端描边高亮。
    let end_rows = [
        (tr("起始日期", "From"), from, DateEnd::From),
        (tr("结束日期", "To"), to, DateEnd::To),
    ];
    for (idx, (label, day, end)) in end_rows.into_iter().enumerate() {
        let active = s.editing == Some(end);
        let border = if active { p.accent } else { p.border };
        let value_color = if day.is_some() { p.text } else { p.text_muted };
        let value = match day {
            Some(d) => format!("{}/{:02}/{:02}", d.year(), d.month(), d.day()),
            None => tr("不限日期", "Any date").to_string(),
        };
        let entity_row = entity.clone();
        col = col.child(
            h_flex()
                .id(("filter-date-row", idx))
                .min_h(px(26.0))
                .py_0p5()
                .px(px(6.0))
                .items_center()
                .gap(px(6.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .border_1()
                .border_color(border)
                .hover(move |style| style.bg(p.accent_soft()))
                .text_xs()
                .child(div().text_color(p.text_muted).child(label))
                .child(div().ml_auto().text_color(value_color).child(value))
                .on_click(move |_, _, cx| {
                    entity_row.update(cx, |app, cx| {
                        app.set_filter_date_editing(Some(end));
                        // 未设置的一端先跳到今天所在月，便于直接点选。
                        if day.is_none() {
                            app.jump_filter_calendar_to_today();
                        }
                        cx.notify();
                    });
                }),
        );
    }
    col = col.child(calendar(s, entity));
    let has_dates = from.is_some() || to.is_some();
    let text_color = if has_dates { p.accent } else { p.text_muted };
    let entity_clear = entity.clone();
    col.child(
        h_flex()
            .id("filter-clear-dates")
            .mt(px(3.0))
            .min_h(px(26.0))
            .py_0p5()
            .px(px(6.0))
            .items_center()
            .rounded(px(5.0))
            .text_xs()
            .text_color(text_color)
            .when(has_dates, |el| {
                el.cursor_pointer()
                    .hover(move |style| style.bg(p.accent_soft()))
                    .on_click(move |_, _, cx| {
                        entity_clear.update(cx, |app, cx| {
                            app.clear_filter_dates(cx);
                            cx.notify();
                        });
                    })
            })
            .child(tr("清除日期", "Clear dates")),
    )
}

/// 月历：月份导航 + 周标题 + 日期格；区间内浅底、两端实底、今天描边。
fn calendar(s: &PanelState, entity: &Entity<HylkiApp>) -> Div {
    let p = s.p;
    let [from, to] = s.days;
    let year = s.cal_year;
    let month = s.cal_month as u32;
    let first = NaiveDate::from_ymd_opt(year, month, 1);
    let today = chrono::Local::now().date_naive();

    let header = h_flex()
        .min_h(px(26.0))
        .py_0p5()
        .px(px(2.0))
        .items_center()
        .gap(px(2.0))
        .child(nav_button(p, entity.clone(), ("cal-prev", 0), "‹", -1))
        .child(
            div()
                .flex_1()
                .text_center()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(if current_locale() == UiLocale::EnUs {
                    format!("{} {year}", en_month_name(month))
                } else {
                    format!("{year}年{month}月")
                }),
        )
        .child(nav_button(p, entity.clone(), ("cal-next", 1), "›", 1));

    let mut grid = div().grid().grid_cols(7).gap(px(1.0)).w_full();
    let weekdays = if current_locale() == UiLocale::EnUs {
        ["M", "T", "W", "T", "F", "S", "S"]
    } else {
        ["一", "二", "三", "四", "五", "六", "日"]
    };
    for w in weekdays {
        grid = grid.child(
            div()
                .min_h(px(20.0))
                .py_0p5()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(p.text_muted)
                .child(w),
        );
    }
    let offset = first
        .map(|d| d.weekday().num_days_from_monday() as usize)
        .unwrap_or(0);
    for _ in 0..offset {
        grid = grid.child(div().h(px(CAL_CELL)));
    }
    if let Some(first) = first {
        let total = days_in_month(year, month);
        for d in 1..=total {
            let Some(day) = NaiveDate::from_ymd_opt(year, month, d) else {
                continue;
            };
            let is_from = from == Some(day);
            let is_to = to == Some(day);
            let in_range = matches!((from, to), (Some(a), Some(b)) if day > a && day < b);
            let is_today = day == today;
            let text_color = if is_from || is_to {
                p.accent_fg
            } else if in_range {
                p.accent
            } else {
                p.text
            };
            let entity_day = entity.clone();
            grid = grid.child(
                div()
                    .id(cal_day_element_id(d))
                    .h(px(CAL_CELL))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.0))
                    .text_xs()
                    .cursor_pointer()
                    .text_color(text_color)
                    .when(is_from || is_to, |el| el.bg(p.accent))
                    .when(in_range, |el| el.bg(p.accent_soft()))
                    .when(is_today && !(is_from || is_to), |el| {
                        el.border_1().border_color(p.accent).text_color(p.accent)
                    })
                    .hover(move |style| style.bg(p.accent_soft()))
                    .child(d.to_string())
                    .on_click(move |_, _, cx| {
                        entity_day.update(cx, |app, cx| {
                            app.set_filter_date_day(day, cx);
                            cx.notify();
                        });
                    }),
            );
        }
        let _ = first;
    }

    v_flex()
        .w(px(CAL_CELL * 7.0 + 6.0))
        .flex_shrink_0()
        .mt(px(3.0))
        .gap(px(1.0))
        .child(header)
        .child(grid)
}

fn nav_button(
    p: theme::HylkiPalette,
    entity: Entity<HylkiApp>,
    id: (&'static str, usize),
    glyph: &'static str,
    delta: i32,
) -> Stateful<Div> {
    h_flex()
        .id(id)
        .w(px(20.0))
        .min_h(px(20.0))
        .py_0p5()
        .items_center()
        .justify_center()
        .rounded(px(5.0))
        .cursor_pointer()
        .text_color(p.text_muted)
        .hover(move |style| style.bg(p.accent_soft()))
        .child(glyph)
        .on_click(move |_, _, cx| {
            entity.update(cx, |app, cx| {
                app.shift_filter_calendar_month(delta);
                cx.notify();
            });
        })
}

/// 日历格元素 ID：仅使用非负日号索引，避免负年份下乘法溢出。
fn cal_day_element_id(day: u32) -> (&'static str, usize) {
    ("cal-day", day as usize)
}

/// 当月天数（下月一日回退一天，避免手写闰年判断）。
fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    match (
        NaiveDate::from_ymd_opt(ny, nm, 1),
        NaiveDate::from_ymd_opt(year, month, 1),
    ) {
        (Some(next), Some(cur)) => (next - cur).num_days() as u32,
        _ => 30,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_day_element_id_uses_safe_non_negative_index() {
        for d in 1..=31 {
            assert_eq!(cal_day_element_id(d), ("cal-day", d as usize));
        }
        // 即使日历翻到负年份也不应发生整数溢出。
        let neg_year = -5_i32;
        assert_eq!(days_in_month(neg_year, 1), 31);
        assert_eq!(cal_day_element_id(15), ("cal-day", 15));
    }

    #[test]
    fn funnel_active_and_tooltip_include_active_tag_filter() {
        let empty = QuickFilterSet::default();
        assert!(!is_filter_funnel_active(&empty, None));
        assert_eq!(
            filter_funnel_tooltip(MessageSort::DateNewest, &empty, None),
            "排序与筛选（日期（最新优先））"
        );

        assert!(is_filter_funnel_active(&empty, Some("重要")));
        assert_eq!(
            filter_funnel_tooltip(MessageSort::DateNewest, &empty, Some("重要")),
            "排序：日期（最新优先）｜已筛选：标签：重要"
        );

        let with_unread = QuickFilterSet {
            unread: true,
            ..QuickFilterSet::default()
        };
        assert!(is_filter_funnel_active(&with_unread, Some("待办")));
        assert_eq!(
            filter_funnel_tooltip(MessageSort::DateOldest, &with_unread, Some("待办")),
            "排序：日期（最早优先）｜已筛选：仅未读、标签：待办"
        );
    }
}
