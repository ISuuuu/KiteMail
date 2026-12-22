use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{h_flex, v_flex, Icon};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, Anchor, AnyElement, Context, Div, Entity, InteractiveElement, IntoElement,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window,
};

use crate::app::{CurrentView, HylkiApp, ReaderPosition};
use crate::i18n::tr;
use crate::theme;

pub(super) fn main_menu_button_ids(id_prefix: &str) -> (String, String) {
    (
        format!("{id_prefix}-menu-popover"),
        format!("{id_prefix}-menu"),
    )
}

/// 主菜单按钮（宽栏顶栏与窄轨共用）。弹层移植 Tauri + Vue 分支的整块主菜单
/// （docs/gpui-linux-settings-parity-audit.md 第 22 项）：紧凑圆角面板、动作与
/// 快捷键分列，阅读布局「右侧 / 下方 / 关闭」与主题「跟随系统 / 浅色 / 深色」
/// 三段式控件 + 双列配色色块；分区与 Tauri 版 `FolderSidebar.vue` 对齐。
pub(super) fn main_menu_button(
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
    let selected_export_count = if app.current_view == CurrentView::Drafts && !demo_mode {
        0
    } else if !app.selected_message_ids.is_empty() {
        app.selected_message_ids.len()
    } else if app.selected_message.is_some() {
        1
    } else {
        0
    };
    // 窄轨与悬浮抽屉同时挂载时，由抽屉里的完整侧栏菜单独占 main_menu_open，
    // 避免两套 Popover 同时响应同一个受控开关。
    let menu_open = app.main_menu_open && !(id_prefix == "rail" && app.sidebar_peek_open);
    let entity = cx.entity();
    let entity_for_open = entity.clone();
    let (popover_id, button_id) = main_menu_button_ids(id_prefix);
    Popover::new(SharedString::from(popover_id))
        .anchor(Anchor::TopLeft)
        .open(menu_open)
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
                    selected_export_count,
                },
                entity.clone(),
                window,
            )
        })
        .on_open_change(move |open, _, cx| {
            entity_for_open.update(cx, |app, cx| {
                if id_prefix == "rail" && app.sidebar_peek_open {
                    return;
                }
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
    selected_export_count: usize,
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
            tr("账号管理", "Manage Accounts"),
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
                tr("隐藏账号列表", "Hide Accounts")
            } else {
                tr("显示账号列表", "Show Accounts")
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
            tr("设置", "Settings"),
            Some("Ctrl+,"),
            Some(()),
            Some(IconName::Settings2),
            move |app, window, cx| app.open_preferences(window, cx),
        ))
        .when(s.selected_export_count > 0, |col| {
            col.child(menu_row(
                &s,
                &entity,
                "mm-export-selected-mbox",
                tr("导出选中邮件为 .mbox…", "Export selected as .mbox…"),
                None,
                if s.demo_mode { None } else { Some(()) },
                Some(IconName::Download),
                move |app, _, cx| app.export_selected_messages_as_mbox(cx),
            ))
        })
        .child(menu_divider(&s.p))
        .child(menu_section_label(&s.p, tr("阅读布局", "Reading Layout")))
        .child(menu_segmented(
            &entity,
            "mm-reader-pos",
            &[
                (tr("右侧", "Right"), ReaderPosition::Right),
                (tr("下方", "Below"), ReaderPosition::Below),
                (tr("关闭", "Off"), ReaderPosition::Hidden),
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
                tr("关闭专注模式", "Exit Focus Mode")
            } else {
                tr("专注模式", "Focus Mode")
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
            tr("全屏切换", "Toggle Fullscreen"),
            Some("F11"),
            Some(()),
            Some(IconName::Maximize),
            move |app, window, cx| app.toggle_fullscreen(window, cx),
        ))
        .child(menu_divider(&s.p))
        .child(menu_section_label(&s.p, tr("应用主题", "Theme")))
        .child(menu_segmented(
            &entity,
            "mm-dark-mode",
            &[
                (tr("跟随系统", "System"), None),
                (tr("浅色", "Light"), Some(false)),
                (tr("深色", "Dark"), Some(true)),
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
            tr("命令面板", "Command Palette"),
            Some("Ctrl+K"),
            Some(()),
            Some(IconName::Command),
            move |app, window, cx| app.open_command_palette(window, cx, false),
        ))
        .child(menu_row(
            &s,
            &entity,
            "mm-shortcuts",
            tr("键盘快捷键", "Keyboard Shortcuts"),
            Some("F1"),
            Some(()),
            Some(IconName::Keyboard),
            move |app, _, cx| app.open_shortcuts(cx),
        ))
        .child(menu_row(
            &s,
            &entity,
            "mm-about",
            tr("关于 KiteMail", "About KiteMail"),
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
            tr("立即锁定", "Lock Now"),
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
            tr("退出 KiteMail", "Quit KiteMail"),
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
                .min_h(px(26.0))
                .py_0p5()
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

fn theme_display_label(id: &'static str, fallback: &'static str) -> &'static str {
    match id {
        "system" => tr("系统", "System"),
        "default" => tr("经典蓝", "Classic Blue"),
        "midnight" => tr("子夜", "Midnight"),
        "tidal" => tr("海潮", "Tidal"),
        "rose" => tr("玫瑰", "Rose"),
        "earth" => tr("大地", "Earth"),
        "forest" => tr("森林", "Forest"),
        _ => fallback,
    }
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
        let display_label = theme_display_label(id, label);
        grid = grid.child(
            h_flex()
                .id(("mm-theme-swatch", idx))
                .min_h(px(26.0))
                .py_0p5()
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
                .child(div().flex_1().truncate().child(display_label))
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
        .min_h(px(30.0))
        .py_0p5()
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
