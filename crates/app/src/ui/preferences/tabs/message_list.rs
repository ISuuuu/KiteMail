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

/// 消息列表布局选项。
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

/// 判断该列是否允许从宽表显示列中移除（`Subject` 为弹性主列，始终保留不可移除）。
pub(crate) fn can_remove_list_column(col: ListColumn) -> bool {
    col != ListColumn::Subject
}

/// 从显示列列表移除指定列；若目标为 `ListColumn::Subject` 则保持原列表不变。
pub(crate) fn remove_list_column(columns: &[ListColumn], target: ListColumn) -> Vec<ListColumn> {
    if !can_remove_list_column(target) {
        return columns.to_vec();
    }
    columns.iter().copied().filter(|c| *c != target).collect()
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
    let is_wide = prefs.list_layout == "wide";
    let preview_disabled = is_wide || prefs.compact_list;
    let preview_desc = if is_wide {
        "单行宽表模式下不显示正文摘要（仅经典双行非紧凑卡片有效）"
    } else if prefs.compact_list {
        "紧凑列表行开启时不显示正文摘要"
    } else {
        "卡片列表显示的正文预览行数"
    };
    let compact_desc = if is_wide {
        "单行宽表模式下行高由列布局固定，仅经典双行卡片布局可切换"
    } else {
        "以更紧凑的双行高度展示更多邮件条目（隐藏正文摘要）"
    };

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        .child(setting_group(
            "布局与摘要行数",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-list-layout",
                    "布局",
                    Some("经典双行卡片，或单行宽表列视图"),
                    combo_button(
                        "cb-list-layout",
                        lookup_label(
                            LIST_LAYOUT_OPTIONS,
                            &if is_wide { "wide" } else { "cards" },
                            "经典双行",
                        ),
                        LIST_LAYOUT_OPTIONS,
                        if is_wide { "wide" } else { "cards" },
                        false,
                        move |val: &str, _, cx| {
                            a_layout.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| {
                                    p.list_layout = val.to_string();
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
                    Some(preview_desc),
                    combo_button(
                        "cb-list-preview-lines",
                        lookup_label(
                            LIST_PREVIEW_OPTIONS,
                            &prefs.list_preview_lines.clamp(1, 3),
                            "1 行",
                        ),
                        LIST_PREVIEW_OPTIONS,
                        prefs.list_preview_lines.clamp(1, 3),
                        preview_disabled,
                        move |val: u32, _, cx| {
                            a_preview.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.list_preview_lines = val);
                            });
                        },
                    ),
                    preview_disabled,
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
                    Some(compact_desc),
                    bool_switch(
                        "sw-compact-list",
                        prefs.compact_list,
                        is_wide,
                        move |val, _, cx| {
                            a1.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.compact_list = val);
                            });
                        },
                    ),
                    is_wide,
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
        // WP-05：列顺序与显隐编辑器（对齐 Linux `chips.rs::ColumnEditor` 的 12 列；上下移排序 + 显隐）。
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
                for (idx, col) in shown.iter().copied().enumerate() {
                    let col_key = col.key();
                    let removable = can_remove_list_column(col);
                    let a_up = app_entity.clone();
                    let a_down = app_entity.clone();
                    let a_remove = app_entity.clone();
                    let controls = h_flex()
                        .gap_1()
                        .child(
                            Button::new(SharedString::from(format!("col-up-{col_key}")))
                                .ghost()
                                .compact()
                                .disabled(idx == 0)
                                .icon(IconName::ArrowUp)
                                .tooltip("上移")
                                .on_click(move |_, _, cx| {
                                    a_up.update(cx, |app, cx| {
                                        app.mutate_preferences(cx, |p| {
                                            let mut cols = p.list_columns_shown();
                                            if idx > 0 && idx < cols.len() {
                                                cols.swap(idx, idx - 1);
                                                write_column_keys(p, &cols);
                                            }
                                        });
                                    });
                                }),
                        )
                        .child(
                            Button::new(SharedString::from(format!("col-down-{col_key}")))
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
                            Button::new(SharedString::from(format!("col-remove-{col_key}")))
                                .ghost()
                                .compact()
                                .disabled(!removable)
                                .icon(IconName::Trash)
                                .label("移除")
                                .tooltip(if removable {
                                    "从宽表隐藏此列"
                                } else {
                                    "主题列恒在显示，不可移除"
                                })
                                .on_click(move |_, _, cx| {
                                    a_remove.update(cx, |app, cx| {
                                        app.mutate_preferences(cx, |p| {
                                            let next =
                                                remove_list_column(&p.list_columns_shown(), col);
                                            write_column_keys(p, &next);
                                        });
                                    });
                                }),
                        );
                    let row_id = format!("pref-list-col-{col_key}");
                    rows.push(setting_row(
                        SharedString::from(row_id.clone()),
                        col.label(),
                        (!removable).then_some("弹性主列（恒在显示，不可移除）"),
                        controls.into_any_element(),
                        false,
                        is_hit(win, &row_id),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_column_cannot_be_removed() {
        assert!(!can_remove_list_column(ListColumn::Subject));
        assert!(can_remove_list_column(ListColumn::Due));
        assert!(can_remove_list_column(ListColumn::Sender));

        let cols = ListColumn::DEFAULT.to_vec();
        let after_subject = remove_list_column(&cols, ListColumn::Subject);
        assert_eq!(after_subject, cols);
        assert!(after_subject.contains(&ListColumn::Subject));

        let after_star = remove_list_column(&cols, ListColumn::Star);
        assert!(!after_star.contains(&ListColumn::Star));
        assert!(after_star.contains(&ListColumn::Subject));
    }
}
