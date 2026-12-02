//! 偏好设置 — 邮件列表页。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::{px, AnyElement, Context, Entity, IntoElement, ParentElement, SharedString, Styled};
use kitemail_mail_core::config::ListColumn;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, is_hit, lookup_label, prefs_switch_row, setting_group, setting_row,
    CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

/// 消息列表布局（宽表完整渲染随 WP-08 落地）。
const LIST_LAYOUT_OPTIONS: &[(&str, &str)] = &[("经典双行", "cards"), ("宽表列视图", "wide")];

/// 消息列表摘要行数。
const LIST_PREVIEW_OPTIONS: &[(&str, u32)] = &[("1 行", 1), ("2 行", 2), ("3 行", 3)];

/// WP-05：把编辑后的显示列写回偏好（key 顺序表）。
fn write_column_keys(
    prefs: &mut kitemail_mail_core::config::AppPreferences,
    columns: &[ListColumn],
) {
    prefs.list_columns = ListColumn::to_keys(columns);
}

pub(crate) fn render_message_list(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let prefs = app_entity.read(cx).prefs.clone();
    let a1 = app_entity.clone();
    let a2 = app_entity.clone();
    let a3 = app_entity.clone();
    let a4 = app_entity.clone();
    let a5 = app_entity.clone();
    let a6 = app_entity.clone();

    let a_layout = app_entity.clone();
    let a_preview = app_entity.clone();

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        // WP-05：布局与摘要行数（对齐 Linux list.rs 页 Layout / Preview lines；
        // 宽表的完整列渲染随宽表模式工作落地）。
        .child(setting_group(
            "布局与摘要行数",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-list-layout",
                    "布局",
                    Some("经典双行卡片，或宽表列视图（选宽表时自动切换为紧凑单行密度）"),
                    combo_button(
                        "cb-list-layout",
                        lookup_label(
                            LIST_LAYOUT_OPTIONS,
                            &if prefs.list_layout == "wide" {
                                "wide"
                            } else {
                                "cards"
                            },
                            "经典双行",
                        ),
                        LIST_LAYOUT_OPTIONS,
                        if prefs.list_layout == "wide" {
                            "wide"
                        } else {
                            "cards"
                        },
                        false,
                        move |val: &str, _, cx| {
                            a_layout.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| {
                                    p.list_layout = val.to_string();
                                    // 行为映射：宽表列视图即紧凑单行密度（现有逻辑），
                                    // 经典双行恢复卡片密度；宽表列头渲染随宽表工作落地。
                                    p.compact_list = val == "wide";
                                });
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-list-layout"),
                    p,
                ),
                setting_row(
                    "pref-list-preview-lines",
                    "摘要行数",
                    Some("列表卡片显示的正文预览行数（多行渲染随宽表模式工作落地）"),
                    combo_button(
                        "cb-list-preview-lines",
                        lookup_label(
                            LIST_PREVIEW_OPTIONS,
                            &prefs.list_preview_lines.clamp(1, 3),
                            "1 行",
                        ),
                        LIST_PREVIEW_OPTIONS,
                        prefs.list_preview_lines.clamp(1, 3),
                        false,
                        move |val: u32, _, cx| {
                            a_preview.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.list_preview_lines = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-list-preview-lines"),
                    p,
                ),
            ],
            p,
        ))
        .child(setting_group(
            "行样式与分组",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-compact-list",
                    "紧凑列表行",
                    Some("以更紧凑的单/双行高度展示更多邮件条目"),
                    bool_switch(
                        "sw-compact-list",
                        prefs.compact_list,
                        false,
                        move |val, _, cx| {
                            a1.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.compact_list = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-compact-list"),
                    p,
                ),
                setting_row(
                    "pref-show-avatars",
                    "显示发件人头像",
                    Some("隐藏后保留左侧未读状态蓝点与对齐间距"),
                    bool_switch(
                        "sw-avatars",
                        prefs.show_avatars,
                        false,
                        move |val, _, cx| {
                            a2.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.show_avatars = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-show-avatars"),
                    p,
                ),
                setting_row(
                    "pref-list-group-date",
                    "按日期分组显示",
                    Some("按时间排序时显示「今天 / 昨天 / 本周 / 更早」分组头"),
                    bool_switch(
                        "sw-list-date-group",
                        prefs.list_group_by_date,
                        false,
                        move |val, _, cx| {
                            a3.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.list_group_by_date = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-list-group-date"),
                    p,
                ),
            ],
            p,
        ))
        .child(setting_group(
            "搜索栏与批量操作栏位置",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-list-search-always",
                    "始终显示搜索栏",
                    None,
                    bool_switch(
                        "sw-search-always",
                        prefs.list_search_always_open,
                        false,
                        move |val, _, cx| {
                            a4.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.list_search_always_open = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-list-search-always"),
                    p,
                ),
                setting_row(
                    "pref-list-search-bottom",
                    "搜索栏放在列表底部",
                    None,
                    bool_switch(
                        "sw-search-bottom",
                        prefs.list_search_bottom,
                        false,
                        move |val, _, cx| {
                            a5.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.list_search_bottom = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-list-search-bottom"),
                    p,
                ),
                setting_row(
                    "pref-list-bulk-bottom",
                    "多选批量操作栏放在列表底部",
                    None,
                    bool_switch(
                        "sw-bulk-bottom",
                        prefs.list_bulk_bar_bottom,
                        false,
                        move |val, _, cx| {
                            a6.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.list_bulk_bar_bottom = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-list-bulk-bottom"),
                    p,
                ),
            ],
            p,
        ))
        // WP-05：列顺序与显隐编辑器（对齐 Linux `chips.rs::ColumnEditor` 的
        // 12 列；上下移排序 + 显隐，完整列渲染随宽表模式工作落地）。
        .child(setting_group(
            "列顺序与显隐",
            Some("单行宽表模式显示的列，从左到右排序；主题列为弹性列恒在显示"),
            CARD_MAX_WIDTH,
            {
                let mut rows: Vec<AnyElement> = Vec::new();
                rows.push(prefs_switch_row(
                    &app_entity,
                    "pref-list-show-headings",
                    "显示列标题栏",
                    Some("宽表模式在列表顶部显示可点击排序的列头"),
                    prefs.list_show_headings,
                    false,
                    is_hit(win, "pref-list-show-headings"),
                    |p, v| p.list_show_headings = v,
                    p,
                ));
                let shown = prefs.list_columns_shown();
                for (idx, col) in shown.iter().enumerate() {
                    let col_key = col.key();
                    let a_up = app_entity.clone();
                    let a_down = app_entity.clone();
                    let a_remove = app_entity.clone();
                    let controls = h_flex()
                        .gap_1()
                        .child(
                            Button::new(("col-up", idx))
                                .ghost()
                                .compact()
                                .disabled(idx == 0)
                                .icon(IconName::ArrowUp)
                                .tooltip("上移")
                                .on_click(move |_, _, cx| {
                                    a_up.update(cx, |app, cx| {
                                        app.mutate_preferences(cx, |p| {
                                            let mut cols = p.list_columns_shown();
                                            if idx > 0 {
                                                cols.swap(idx, idx - 1);
                                                write_column_keys(p, &cols);
                                            }
                                        });
                                    });
                                }),
                        )
                        .child(
                            Button::new(("col-down", idx))
                                .ghost()
                                .compact()
                                .disabled(idx + 1 >= shown.len())
                                .icon(IconName::ArrowDown)
                                .tooltip("下移")
                                .on_click(move |_, _, cx| {
                                    a_down.update(cx, |app, cx| {
                                        app.mutate_preferences(cx, |p| {
                                            let mut cols = p.list_columns_shown();
                                            if idx + 1 < cols.len() {
                                                cols.swap(idx, idx + 1);
                                                write_column_keys(p, &cols);
                                            }
                                        });
                                    });
                                }),
                        )
                        .child(
                            Button::new(("col-remove", idx))
                                .ghost()
                                .compact()
                                .icon(IconName::Trash)
                                .label("移除")
                                .on_click(move |_, _, cx| {
                                    a_remove.update(cx, |app, cx| {
                                        app.mutate_preferences(cx, |p| {
                                            let mut cols = p.list_columns_shown();
                                            cols.retain(|c| c.key() != col_key);
                                            write_column_keys(p, &cols);
                                        });
                                    });
                                }),
                        );
                    rows.push(setting_row(
                        SharedString::from(format!("pref-list-col-{}", col.key())),
                        col.label(),
                        None,
                        controls.into_any_element(),
                        false,
                        false,
                        p,
                    ));
                }
                for hidden_col in ListColumn::ALL
                    .iter()
                    .copied()
                    .filter(|c| !shown.contains(c))
                {
                    let a_add = app_entity.clone();
                    rows.push(setting_row(
                        SharedString::from(format!("pref-list-col-hidden-{}", hidden_col.key())),
                        hidden_col.label(),
                        None,
                        Button::new(SharedString::from(format!("col-add-{}", hidden_col.key())))
                            .outline()
                            .compact()
                            .icon(IconName::Plus)
                            .label("显示")
                            .on_click(move |_, _, cx| {
                                a_add.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, |p| {
                                        let mut cols = p.list_columns_shown();
                                        cols.push(hidden_col);
                                        write_column_keys(p, &cols);
                                    });
                                });
                            })
                            .into_any_element(),
                        false,
                        false,
                        p,
                    ));
                }
                let a_restore = app_entity.clone();
                rows.push(
                    h_flex()
                        .px_4()
                        .py_2p5()
                        .justify_end()
                        .child(
                            Button::new("btn-columns-restore")
                                .outline()
                                .compact()
                                .label("恢复默认列")
                                .on_click(move |_, _, cx| {
                                    a_restore.update(cx, |app, cx| {
                                        app.mutate_preferences(cx, |p| {
                                            p.list_columns =
                                                ListColumn::to_keys(&ListColumn::DEFAULT);
                                        });
                                    });
                                }),
                        )
                        .into_any_element(),
                );
                rows
            },
            p,
        ))
        .into_any_element()
}
