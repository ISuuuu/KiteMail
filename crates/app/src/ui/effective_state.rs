//! 审计第 9 项：专注模式的「有效状态」解析。
//!
//! 专注模式（Ctrl+Shift+F / 主菜单 / 设置页）会把侧栏与列表的一批细项交给
//! `prefs.focus_*` 覆盖。此前这些细项只在设置页自读写：完整侧栏、图标窄轨、
//! 悬浮侧栏与列表行各读各的偏好字段，普通偏好也会被宽度产生的 `list_wide`
//! 覆盖。这里用一个纯函数把「普通偏好 + 专注覆盖 + 是否处于专注 + 实际窗格
//! 宽度」解析成侧栏与列表的有效状态，各渲染入口只读这一份结果。
//!
//! 对齐 Linux `src/app/focus.rs:30`、`:96`、`:120` 与 `src/app/prefs_list.rs:18`
//! 的做法：进入 / 退出专注时把有效状态分别推给侧栏、列表与阅读器。

use crate::app::{LIST_WIDE_OFF, LIST_WIDE_ON};

/// 专注覆盖来源中的列表布局（对齐 Linux `config::ListLayout` 三态）。
///
/// `卡片` 与 `单行` 是明确选择，只有 `自动` 才看中栏实际宽度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusListLayout {
    Cards,
    SingleLine,
    Automatic,
}

impl FocusListLayout {
    /// `prefs.focus_layout` 键（`"cards"` / `"single_line"` / `"automatic"`）。
    pub(crate) fn from_key(key: &str) -> Self {
        match key {
            "single_line" => Self::SingleLine,
            "automatic" => Self::Automatic,
            _ => Self::Cards,
        }
    }
}

/// 列表最终使用的布局（卡片 / 单行宽表）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffectiveListLayout {
    Cards,
    SingleLine,
}

impl EffectiveListLayout {
    pub(crate) fn is_single_line(self) -> bool {
        self == Self::SingleLine
    }
}

/// 专注覆盖（`prefs.focus_*` 的拷入副本）。
///
/// 只装「覆盖类」细项；`focus_start_enabled`（启动开关）、`focus_reader_view`
/// 与 `focus_fold_toolbar` 不属于侧栏 / 列表布局，仍由各自入口读取。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FocusOverrides {
    pub hide_sidebar: bool,
    pub hide_list: bool,
    pub rail_sidebar: bool,
    pub rail_dots: bool,
    pub unread_counts: bool,
    pub hover_expand: bool,
    pub hide_accounts: bool,
    pub fold_accounts: bool,
    pub click_folds: bool,
    pub fold_unified: bool,
    pub show_favorites: bool,
    pub show_filters: bool,
    pub show_tags: bool,
    pub show_contacts: bool,
    pub show_attachments: bool,
    pub show_inboxes: bool,
    pub unified_starred: bool,
    pub unified_sent: bool,
    pub unified_drafts: bool,
    pub unified_archive: bool,
    pub unified_junk: bool,
    pub unified_trash: bool,
    pub unified_snoozed: bool,
    pub list_header: bool,
    pub hide_avatars: bool,
    pub hide_subject: bool,
    pub column_headings: bool,
    pub hide_stars: bool,
    pub hide_attachment_icons: bool,
    pub preview_lines: u32,
    pub layout: FocusListLayout,
    pub tags_below: bool,
}

impl Default for FocusOverrides {
    /// 与 `AppPreferences` 的 `focus_*` 默认值一致（专注模式默认全开）。
    fn default() -> Self {
        Self {
            hide_sidebar: true,
            hide_list: true,
            rail_sidebar: true,
            rail_dots: true,
            unread_counts: true,
            hover_expand: false,
            hide_accounts: true,
            fold_accounts: true,
            click_folds: false,
            fold_unified: true,
            show_favorites: true,
            show_filters: true,
            show_tags: true,
            show_contacts: true,
            show_attachments: true,
            show_inboxes: true,
            unified_starred: true,
            unified_sent: true,
            unified_drafts: true,
            unified_archive: true,
            unified_junk: true,
            unified_trash: true,
            unified_snoozed: true,
            list_header: true,
            hide_avatars: true,
            hide_subject: false,
            column_headings: false,
            hide_stars: true,
            hide_attachment_icons: true,
            preview_lines: 0,
            layout: FocusListLayout::Cards,
            tags_below: false,
        }
    }
}

/// 普通偏好里参与解析的字段（非专注模式下的同一批细项）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NormalLayout {
    /// `prefs.sidebar_collapsed`：用户自己折叠成的图标窄轨（唯一会被保存的一项）。
    pub sidebar_collapsed: bool,
    /// 断点自动窄轨（窗口太窄），不覆盖上面那项手动状态。
    pub auto_rail: bool,
    /// `prefs.show_accounts`（Ctrl+Shift+A 显示 / 隐藏账号列表）。
    pub show_accounts: bool,
    /// `prefs.rail_unread_dots`：窄轨用未读圆点代替计数。
    pub rail_dots: bool,
    pub show_filters: bool,
    pub show_smart: bool,
    pub show_tags: bool,
    pub show_contacts: bool,
    pub show_attachments: bool,
    pub unified_inbox: bool,
    pub unified_unread: bool,
    pub unified_starred: bool,
    pub unified_sent: bool,
    pub unified_drafts: bool,
    pub unified_archive: bool,
    pub unified_junk: bool,
    pub unified_trash: bool,
    pub unified_snoozed: bool,
    /// `prefs.list_layout == "wide"`：普通模式的单行宽表是明确选择。
    pub list_wide_layout: bool,
    /// 中栏宽度迟滞状态（`app.list_wide`），只服务于 `自动` 布局。
    pub list_wide_now: bool,
    pub list_show_headings: bool,
    pub list_preview_lines: u32,
    pub show_avatars: bool,
    /// `prefs.compact_list`：普通列表的紧凑密度。
    pub compact_list: bool,
}

impl Default for NormalLayout {
    fn default() -> Self {
        Self {
            sidebar_collapsed: false,
            auto_rail: false,
            show_accounts: true,
            rail_dots: true,
            show_filters: false,
            show_smart: true,
            show_tags: true,
            show_contacts: true,
            show_attachments: true,
            unified_inbox: true,
            unified_unread: true,
            unified_starred: true,
            unified_sent: true,
            unified_drafts: true,
            unified_archive: true,
            unified_junk: true,
            unified_trash: true,
            unified_snoozed: true,
            list_wide_layout: false,
            list_wide_now: false,
            list_show_headings: true,
            list_preview_lines: 1,
            show_avatars: true,
            compact_list: false,
        }
    }
}

/// 统一视图各行的显隐。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnifiedRows {
    pub inbox: bool,
    pub unread: bool,
    pub starred: bool,
    pub sent: bool,
    pub drafts: bool,
    pub archive: bool,
    pub junk: bool,
    pub trash: bool,
    pub snoozed: bool,
}

/// 侧栏有效状态（完整侧栏、图标窄轨、悬浮侧栏共用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveSidebar {
    /// 当前是否处于专注模式（决定本次解析用了谁的覆盖）。
    pub focused: bool,
    /// 整栏是否显示（专注模式「隐藏整个侧边栏」优先于其余所有细项）。
    pub visible: bool,
    /// 是否以 80px 图标窄轨呈现。
    pub rail: bool,
    /// 悬停窄轨时滑出完整侧栏。
    pub hover_expand: bool,
    /// 是否显示账号分区（先判隐藏，再判折叠）。
    pub show_accounts: bool,
    /// 账号分区是否默认折叠（专注「折叠账号为头像」）。
    pub fold_accounts: bool,
    /// 单击账号即折叠（否则单击进入该账号收件箱）。
    pub click_folds: bool,
    /// 统一视图行是否折叠（专注「折叠统一视图行」）。
    pub fold_unified: bool,
    /// 统一视图行是否显示未读计数。
    pub unread_counts: bool,
    /// 窄轨用未读圆点代替计数。
    pub rail_dots: bool,
    pub show_favorites: bool,
    pub show_filters: bool,
    pub show_smart: bool,
    pub show_tags: bool,
    pub show_contacts: bool,
    pub show_attachments: bool,
    pub unified: UnifiedRows,
}

/// 列表有效状态（行、列头、摘要区域共用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveList {
    pub focused: bool,
    /// 列表窗格是否显示（专注模式「隐藏中间邮件列表」）。
    pub visible: bool,
    pub layout: EffectiveListLayout,
    /// 单行布局是否显示列标题栏（专注「显示列标题」）。
    pub show_headings: bool,
    /// 列表头部是否折叠（搜索 / 计数收进 ⋯）；侧栏开关始终保留。
    pub header_collapsed: bool,
    pub show_avatars: bool,
    /// 卡片行是否显示主题行（专注「隐藏主题」）。
    pub show_subject: bool,
    /// 摘要行数；`0` 表示整行不渲染。
    pub preview_lines: u8,
    /// 行是否显示星标 / 单行是否保留星标列。
    pub show_stars: bool,
    /// 行是否显示附件图标 / 单行是否保留附件列。
    pub show_attachment_icons: bool,
    /// 行内标签：卡片行是否显示（跟随主题，主题隐藏时一并隐藏）。
    pub show_tags: bool,
    /// 标签是否置于文本下方（普通模式随普通布局，专注模式随其开关）。
    pub tags_below: bool,
    /// 普通列表的紧凑密度（专注模式不参与）。
    pub compact: bool,
}

/// 解析结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveState {
    pub sidebar: EffectiveSidebar,
    pub list: EffectiveList,
}

/// 中栏宽度迟滞判定（对齐 Linux `list_header.rs`：进入 ≥600、退出 <560，
/// 两侧留余量防拖拽在阈值附近来回抖动）。只用于 `自动` 布局。
pub(crate) fn automatic_single_line(current_single_line: bool, width: f32) -> bool {
    if current_single_line {
        width >= LIST_WIDE_OFF
    } else {
        width >= LIST_WIDE_ON
    }
}

/// 列表布局：`卡片` / `单行` 是明确选择，不受宽度影响；只有专注模式的
/// `自动` 才按中栏实际宽度（带迟滞）决定。普通模式的「经典双行」不再被
/// 宽度产生的 `list_wide` 覆盖。
fn resolve_list_layout(
    normal: &NormalLayout,
    focus: &FocusOverrides,
    focused: bool,
    list_width: f32,
) -> EffectiveListLayout {
    if focused {
        match focus.layout {
            FocusListLayout::Cards => EffectiveListLayout::Cards,
            FocusListLayout::SingleLine => EffectiveListLayout::SingleLine,
            FocusListLayout::Automatic => {
                if automatic_single_line(normal.list_wide_now, list_width) {
                    EffectiveListLayout::SingleLine
                } else {
                    EffectiveListLayout::Cards
                }
            }
        }
    } else if normal.list_wide_layout {
        EffectiveListLayout::SingleLine
    } else {
        EffectiveListLayout::Cards
    }
}

/// 把「普通偏好 + 专注覆盖 + 是否专注 + 中栏实际宽度」解析为有效状态。
pub(crate) fn resolve(
    normal: &NormalLayout,
    focus: &FocusOverrides,
    focused: bool,
    list_width: f32,
) -> EffectiveState {
    let layout = resolve_list_layout(normal, focus, focused, list_width);
    let sidebar_visible = !(focused && focus.hide_sidebar);
    // 整栏隐藏优先；窄轨本身仍由「自动窄轨 / 专注图标轨 / 手动折叠」决定，
    // 专注模式借用图标轨不会改写用户手动折叠偏好。
    let rail = normal.auto_rail
        || if focused {
            focus.rail_sidebar
        } else {
            normal.sidebar_collapsed
        };
    // 账号分区：先判「隐藏账号分区」（优先于折叠），再判是否折叠。
    let show_accounts = normal.show_accounts && !(focused && focus.hide_accounts);
    let sidebar = EffectiveSidebar {
        focused,
        visible: sidebar_visible,
        rail,
        hover_expand: focused && focus.hover_expand,
        show_accounts,
        fold_accounts: focused && focus.fold_accounts,
        click_folds: focused && focus.click_folds,
        // 普通模式没有「折叠统一视图行」开关，沿用现状：默认折叠。
        fold_unified: !focused || focus.fold_unified,
        unread_counts: !focused || focus.unread_counts,
        rail_dots: if focused {
            focus.rail_dots
        } else {
            normal.rail_dots
        },
        show_favorites: !focused || focus.show_favorites,
        show_filters: if focused {
            focus.show_filters
        } else {
            normal.show_filters
        },
        show_smart: normal.show_smart,
        show_tags: if focused {
            focus.show_tags
        } else {
            normal.show_tags
        },
        show_contacts: if focused {
            focus.show_contacts
        } else {
            normal.show_contacts
        },
        show_attachments: if focused {
            focus.show_attachments
        } else {
            normal.show_attachments
        },
        unified: UnifiedRows {
            inbox: if focused {
                focus.show_inboxes
            } else {
                normal.unified_inbox
            },
            // 未读行没有对应专注细项：两种模式都跟普通偏好。
            unread: normal.unified_unread,
            starred: if focused {
                focus.unified_starred
            } else {
                normal.unified_starred
            },
            sent: if focused {
                focus.unified_sent
            } else {
                normal.unified_sent
            },
            drafts: if focused {
                focus.unified_drafts
            } else {
                normal.unified_drafts
            },
            archive: if focused {
                focus.unified_archive
            } else {
                normal.unified_archive
            },
            junk: if focused {
                focus.unified_junk
            } else {
                normal.unified_junk
            },
            trash: if focused {
                focus.unified_trash
            } else {
                normal.unified_trash
            },
            snoozed: if focused {
                focus.unified_snoozed
            } else {
                normal.unified_snoozed
            },
        },
    };

    // 单行布局才有列标题栏；卡片布局的摘要行数取普通偏好（至少 1 行），
    // 专注模式按其自身条数（`0` 直接不渲染）。
    let single_line = layout.is_single_line();
    let preview_lines = if focused {
        focus.preview_lines.min(3) as u8
    } else {
        normal.list_preview_lines.clamp(1, 3) as u8
    };
    let hide_subject = focused && focus.hide_subject;
    let list = EffectiveList {
        focused,
        visible: !(focused && focus.hide_list),
        layout,
        show_headings: single_line
            && if focused {
                focus.column_headings
            } else {
                normal.list_show_headings
            },
        // 折叠列表头部时只留下侧栏开关与窗口控制，搜索 / 计数收进 ⋯。
        header_collapsed: focused && focus.list_header,
        show_avatars: if focused {
            !focus.hide_avatars
        } else {
            normal.show_avatars
        },
        show_subject: !hide_subject,
        preview_lines,
        show_stars: !(focused && focus.hide_stars),
        show_attachment_icons: !(focused && focus.hide_attachment_icons),
        // 隐藏主题时标签胶囊随之隐藏（与设置页文案一致）。
        show_tags: !hide_subject,
        // 普通列表没有「标签置于文本下方」设置（行内同行显示）；专注模式按自身开关。
        tags_below: focused && focus.tags_below,
        compact: !focused && normal.compact_list,
    };

    EffectiveState { sidebar, list }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn focused_state(normal: &NormalLayout, focus: &FocusOverrides, width: f32) -> EffectiveState {
        resolve(normal, focus, true, width)
    }

    /// 普通模式默认值：所有细项取普通偏好，专注细项一概不参与。
    #[test]
    fn normal_mode_uses_plain_prefs_only() {
        let normal = NormalLayout::default();
        let mut focus = FocusOverrides::default();
        // 故意把专注覆盖全部反向，普通模式不应该受任何影响。
        focus.hide_sidebar = true;
        focus.hide_list = true;
        focus.rail_sidebar = true;
        focus.show_tags = false;
        focus.show_contacts = false;
        focus.hide_stars = true;
        focus.preview_lines = 0;
        let s = resolve(&normal, &focus, false, 900.0);
        assert!(!s.sidebar.focused);
        assert!(s.sidebar.visible);
        assert!(!s.sidebar.rail);
        assert!(s.sidebar.show_tags && s.sidebar.show_contacts);
        // 普通模式没有这些专注开关：统一视图沿用默认折叠、单击仍打开侧栏。
        assert!(s.sidebar.fold_unified && !s.sidebar.click_folds && !s.sidebar.fold_accounts);
        assert_eq!(s.list.layout, EffectiveListLayout::Cards);
        assert!(s.list.show_stars && s.list.show_attachment_icons);
        assert_eq!(s.list.preview_lines, 1);
        assert!(s.list.visible);
    }

    /// 专注覆盖生效：图标轨、圆点、计数、悬停展开、分区与列表细项都改为专注值。
    #[test]
    fn focus_overrides_take_effect() {
        let normal = NormalLayout::default();
        // 专注默认是「隐藏整栏 + 隐藏列表」，这里显式关掉以便看清其余细项。
        let focus = FocusOverrides {
            hide_sidebar: false,
            hide_list: false,
            ..FocusOverrides::default()
        };
        let s = focused_state(&normal, &focus, 900.0);
        assert!(s.sidebar.focused);
        assert!(s.sidebar.visible && s.list.visible);
        assert!(s.sidebar.rail && s.sidebar.rail_dots && s.sidebar.unread_counts);
        assert!(!s.sidebar.hover_expand);
        assert!(s.sidebar.fold_unified);
        // 专注默认隐藏头像、星标与附件图标，摘要 0 行。
        assert!(!s.list.show_avatars);
        assert!(!s.list.show_stars && !s.list.show_attachment_icons);
        assert_eq!(s.list.preview_lines, 0);
        assert!(s.list.header_collapsed);

        let quiet = FocusOverrides {
            rail_sidebar: false,
            rail_dots: false,
            unread_counts: false,
            hover_expand: true,
            hide_avatars: false,
            hide_stars: false,
            preview_lines: 2,
            layout: FocusListLayout::SingleLine,
            column_headings: true,
            ..FocusOverrides::default()
        };
        let s = focused_state(&normal, &quiet, 900.0);
        assert!(!s.sidebar.rail && !s.sidebar.rail_dots && !s.sidebar.unread_counts);
        assert!(s.sidebar.hover_expand);
        assert!(s.list.show_avatars && s.list.show_stars);
        assert_eq!(s.list.preview_lines, 2);
        assert_eq!(s.list.layout, EffectiveListLayout::SingleLine);
        assert!(s.list.show_headings, "专注单行布局按其列标题开关显示");
    }

    /// 整栏隐藏优先于账号分区隐藏 / 折叠等其余细项。
    #[test]
    fn hiding_the_whole_sidebar_wins_over_parts() {
        let normal = NormalLayout::default();
        let focus = FocusOverrides {
            hide_sidebar: true,
            hide_accounts: false,
            rail_sidebar: false,
            ..FocusOverrides::default()
        };
        let s = focused_state(&normal, &focus, 900.0);
        assert!(!s.sidebar.visible);
        // 其余细项仍如实解析（供退出专注后恢复），只是不渲染整栏。
        assert!(s.sidebar.show_accounts);
    }

    /// 账号分区隐藏优先于折叠：隐藏时不再渲染账号树，也不存在折叠。
    #[test]
    fn hiding_accounts_wins_over_folding_them() {
        let normal = NormalLayout::default();
        let focus = FocusOverrides {
            hide_accounts: true,
            fold_accounts: true,
            ..FocusOverrides::default()
        };
        let s = focused_state(&normal, &focus, 900.0);
        assert!(!s.sidebar.show_accounts);

        let unfolded = FocusOverrides {
            hide_accounts: false,
            fold_accounts: false,
            ..FocusOverrides::default()
        };
        let s = focused_state(&normal, &unfolded, 900.0);
        assert!(s.sidebar.show_accounts && !s.sidebar.fold_accounts);

        // 普通模式下 Ctrl+Shift+A 关闭账号列表同样优先。
        let hidden = NormalLayout {
            show_accounts: false,
            ..NormalLayout::default()
        };
        let s = resolve(&hidden, &FocusOverrides::default(), false, 900.0);
        assert!(!s.sidebar.show_accounts);
    }

    /// `自动` 布局在宽度滞回区间内不抖动；`卡片` / `单行` 不受宽度影响。
    #[test]
    fn automatic_layout_hysteresis_only_applies_to_automatic() {
        let normal = NormalLayout::default();
        let auto = FocusOverrides {
            layout: FocusListLayout::Automatic,
            ..FocusOverrides::default()
        };
        // 未处于单行：580（≥560 但 <600）仍是卡片。
        let s = focused_state(&normal, &auto, 580.0);
        assert_eq!(s.list.layout, EffectiveListLayout::Cards);
        // 已处于单行：580 仍是单行（迟滞区间）。
        let was_wide = NormalLayout {
            list_wide_now: true,
            ..NormalLayout::default()
        };
        let s = focused_state(&was_wide, &auto, 580.0);
        assert_eq!(s.list.layout, EffectiveListLayout::SingleLine);
        // 退出阈值以下才回落。
        let s = focused_state(&was_wide, &auto, 559.0);
        assert_eq!(s.list.layout, EffectiveListLayout::Cards);

        // 明确选择不看宽度。
        let cards = FocusOverrides {
            layout: FocusListLayout::Cards,
            ..FocusOverrides::default()
        };
        let wide = NormalLayout {
            list_wide_now: true,
            ..NormalLayout::default()
        };
        assert_eq!(
            focused_state(&wide, &cards, 1600.0).list.layout,
            EffectiveListLayout::Cards
        );
        let single = FocusOverrides {
            layout: FocusListLayout::SingleLine,
            ..FocusOverrides::default()
        };
        assert_eq!(
            focused_state(&normal, &single, 280.0).list.layout,
            EffectiveListLayout::SingleLine
        );
    }

    /// 普通列表的「经典双行」不再被宽度产生的 `list_wide` 覆盖；
    /// 只有显式选择宽表时才用单行。
    #[test]
    fn plain_cards_layout_ignores_width() {
        let wide_now = NormalLayout {
            list_wide_now: true,
            ..NormalLayout::default()
        };
        let s = resolve(&wide_now, &FocusOverrides::default(), false, 900.0);
        assert_eq!(s.list.layout, EffectiveListLayout::Cards);
        assert!(s.list.show_stars, "普通模式的行标记不受专注细项影响");

        let wide_layout = NormalLayout {
            list_wide_layout: true,
            ..NormalLayout::default()
        };
        let s = resolve(&wide_layout, &FocusOverrides::default(), false, 300.0);
        assert_eq!(s.list.layout, EffectiveListLayout::SingleLine);
        assert!(s.list.show_headings);
    }

    /// 摘要 `0` 时整行不渲染（信息交给 `preview_lines` 为 0 判断）。
    #[test]
    fn zero_preview_lines_skip_the_summary_row() {
        let focus = FocusOverrides {
            preview_lines: 0,
            ..FocusOverrides::default()
        };
        let s = focused_state(&NormalLayout::default(), &focus, 900.0);
        assert_eq!(s.list.preview_lines, 0);
        let focus = FocusOverrides {
            preview_lines: 9,
            ..FocusOverrides::default()
        };
        let s = focused_state(&NormalLayout::default(), &focus, 900.0);
        assert_eq!(s.list.preview_lines, 3, "多于列表行数上限时截到 3");
    }

    /// 隐藏主题时标签胶囊随之隐藏；标签位置按专注开关。
    #[test]
    fn tags_follow_the_subject_and_the_focus_tag_split() {
        let normal = NormalLayout::default();
        let hidden = FocusOverrides {
            hide_subject: true,
            show_tags: false,
            tags_below: true,
            ..FocusOverrides::default()
        };
        let s = focused_state(&normal, &hidden, 900.0);
        assert!(!s.list.show_subject && !s.list.show_tags);
        // 专注「标签分区」只管侧栏，不再影响列表行。
        assert!(!s.sidebar.show_tags);
        assert!(s.list.tags_below);

        let inline = FocusOverrides::default();
        let s = focused_state(&normal, &inline, 900.0);
        assert!(s.list.show_subject && s.list.show_tags);
        assert!(!s.list.tags_below, "普通 / 专注各自的标签布局规则");

        // 普通模式：标签同行显示，不受专注标签位置影响。
        let s = resolve(
            &normal,
            &FocusOverrides {
                tags_below: true,
                ..FocusOverrides::default()
            },
            false,
            900.0,
        );
        assert!(s.list.show_tags && !s.list.tags_below);
    }

    /// 退出专注后恢复普通状态（含手动折叠独立保存、列表布局回到普通选择）。
    #[test]
    fn leaving_focus_restores_the_plain_state() {
        let plain_collapsed = NormalLayout {
            sidebar_collapsed: true,
            list_wide_layout: true,
            ..NormalLayout::default()
        };
        let focus = FocusOverrides {
            rail_sidebar: false,
            preview_lines: 0,
            layout: FocusListLayout::Cards,
            ..FocusOverrides::default()
        };
        let in_focus = focused_state(&plain_collapsed, &focus, 900.0);
        assert!(!in_focus.sidebar.rail, "专注期间由专注图标轨决定");
        assert_eq!(in_focus.list.layout, EffectiveListLayout::Cards);
        assert_eq!(in_focus.list.preview_lines, 0);

        let after = resolve(&plain_collapsed, &focus, false, 900.0);
        assert!(after.sidebar.rail, "退出专注后回到用户自己的折叠状态");
        assert_eq!(after.list.layout, EffectiveListLayout::SingleLine);
        assert_eq!(after.list.preview_lines, 1);
        assert!(after.list.show_avatars && after.list.show_stars);
        assert!(!after.list.header_collapsed);
    }

    /// 悬停展开只在专注模式且开关打开时成立。
    #[test]
    fn hover_expand_needs_focus_and_its_switch() {
        let on = FocusOverrides {
            hover_expand: true,
            ..FocusOverrides::default()
        };
        assert!(
            focused_state(&NormalLayout::default(), &on, 900.0)
                .sidebar
                .hover_expand
        );
        assert!(
            !resolve(&NormalLayout::default(), &on, false, 900.0)
                .sidebar
                .hover_expand
        );
        assert!(
            !focused_state(&NormalLayout::default(), &FocusOverrides::default(), 900.0)
                .sidebar
                .hover_expand
        );
    }
}
