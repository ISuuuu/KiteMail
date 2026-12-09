//! 偏好设置 — 自定义标签页（SQLite `tags` 表）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, ScrollAnchor, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::cache::{CacheStore, TagItem};
use kitemail_mail_core::{config, MailRequest};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::avatar::{self, ACCOUNT_ACCENT_COLORS};
use crate::ui::preferences::widgets::{
    arm_search_scroll_anchor, combo_button, empty_row, feedback_banner, is_hit,
    search_scroll_anchor_consumed, setting_group, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

pub(crate) struct TagsTabState {
    pub(crate) name_input: Entity<InputState>,
    pub(crate) color: String,
    pub(crate) shortcut: Option<u8>,
    pub(crate) editing_tag_id: Option<u32>,
    pub(crate) cached_tags: Vec<TagItem>,
    pub(crate) loaded: bool,
    pub(crate) loading: bool,
    pub(crate) saving: bool,
    pub(crate) load_error: Option<String>,
    pub(crate) feedback: Option<(bool, SharedString)>,
}

impl TagsTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        Self {
            name_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("标签名称（如：重要 / 待办）")),
            color: ACCOUNT_ACCENT_COLORS[0].0.to_string(),
            shortcut: None,
            editing_tag_id: None,
            cached_tags: Vec::new(),
            loaded: false,
            loading: false,
            saving: false,
            load_error: None,
            feedback: None,
        }
    }
}

impl SettingsWindow {
    pub(crate) fn ensure_tags_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut TagsTabState {
        self.tabs
            .tags
            .get_or_insert_with(|| TagsTabState::new(window, cx))
    }

    pub(crate) fn ensure_tags_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.tags.as_mut() else {
            return;
        };
        if tab.loaded || tab.loading || tab.load_error.is_some() {
            return;
        }
        tab.loading = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let store = CacheStore::open_for_data_dir_read_only(&config::data_dir())?;
                    store.list_tags()
                })
                .await;
            let _ = this.update(cx, |win, cx| {
                if let Some(tab) = win.tabs.tags.as_mut() {
                    tab.loading = false;
                    match result {
                        Ok(tags) => {
                            tab.cached_tags = tags;
                            tab.loaded = true;
                            tab.load_error = None;
                        }
                        Err(err) => {
                            tab.load_error = Some(err);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// 校验并规范化自定义标签名称：去除首尾空白后禁止空串、英文逗号 `,` 及双引号 `"`。
pub(crate) fn validate_tag_name(raw: &str) -> Result<String, &'static str> {
    let clean = raw.trim();
    if clean.is_empty() {
        return Err("标签名称不能为空");
    }
    if clean.contains(',') || clean.contains('"') {
        return Err("标签名称不能包含英文逗号或双引号");
    }
    Ok(clean.to_string())
}

fn normalize_tags_visual(items: &[TagItem]) -> Vec<(u32, &str, String)> {
    let mut v: Vec<(u32, &str, String)> = items
        .iter()
        .map(|t| (t.id, t.name.as_str(), t.color.to_ascii_lowercase()))
        .collect();
    v.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    v
}

/// 判断两组标签在视觉属性 `(id, name, color)` 上是否发生变化（忽略排序与快捷键变化）。
pub(crate) fn tags_visual_changed(prev: &[TagItem], next: &[TagItem]) -> bool {
    if prev.len() != next.len() {
        return true;
    }
    normalize_tags_visual(prev) != normalize_tags_visual(next)
}

fn sync_app_tags(app_entity: &Entity<HylkiApp>, tags: Vec<TagItem>, cx: &mut gpui_kit::AsyncApp) {
    app_entity.update(cx, |app, cx| {
        app.apply_tags_list(tags, true, cx);
        if let Some(ref w) = app.worker {
            w.send(MailRequest::ListTags);
        }
        cx.notify();
    });
}

pub(crate) fn render_tags(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_tags_state(window, cx);
    let demo_mode = app_entity.read(cx).demo_mode;
    let demo_tags = if demo_mode {
        Some(app_entity.read(cx).available_tags.clone())
    } else {
        None
    };
    if !demo_mode {
        win.ensure_tags_loaded(cx);
    }
    let Some(tab) = win.tabs.tags.as_ref() else {
        return div().into_any_element();
    };
    let display_tags: &[TagItem] = match demo_tags.as_deref() {
        Some(tags) => tags,
        None => &tab.cached_tags,
    };

    let mut rows: Vec<AnyElement> = Vec::new();
    if let Some(err) = (!demo_mode).then_some(tab.load_error.as_ref()).flatten() {
        rows.push(
            h_flex()
                .w_full()
                .px_4()
                .py_3()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(p.danger)
                        .child(SharedString::from(format!("加载标签失败：{err}"))),
                )
                .child(
                    Button::new("tags-retry-load")
                        .outline()
                        .compact()
                        .label("重试")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(tab) = this.tabs.tags.as_mut() {
                                tab.load_error = None;
                            }
                            this.ensure_tags_loaded(cx);
                            cx.notify();
                        })),
                )
                .into_any_element(),
        );
    } else if !demo_mode && tab.loading && tab.cached_tags.is_empty() {
        rows.push(empty_row("正在加载自定义标签…", p));
    } else if display_tags.is_empty() {
        rows.push(empty_row("尚未创建自定义标签，可在下方添加。", p));
    } else {
        for (idx, tag) in display_tags.iter().enumerate() {
            let dot_color = avatar::parse_hex_color(&tag.color).unwrap_or(p.accent);
            let tag_id = tag.id;
            let tag_clone = tag.clone();
            let app_for_delete = app_entity.clone();
            let sc_text = tag
                .shortcut
                .map(|s| format!("快捷键 {s}"))
                .unwrap_or_else(|| "无快捷键".to_string());
            rows.push(
                h_flex()
                    .id(("tag-row", idx))
                    .w_full()
                    .min_h(px(50.0))
                    .px_4()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2p5()
                            .items_center()
                            .child(div().size(px(12.0)).rounded(px(999.0)).bg(dot_color))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text)
                                    .truncate()
                                    .child(SharedString::from(tag.name.clone())),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.0))
                                    .bg(p.surface)
                                    .border_1()
                                    .border_color(p.border)
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .child(SharedString::from(sc_text)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                Button::new(("tag-edit", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode || tab.saving)
                                    .icon(IconName::Pencil)
                                    .tooltip("编辑标签")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let tab = this.ensure_tags_state(window, cx);
                                        tab.editing_tag_id = Some(tag_clone.id);
                                        tab.color = tag_clone.color.clone();
                                        tab.shortcut = tag_clone.shortcut;
                                        let input = tab.name_input.clone();
                                        input.update(cx, |s, cx| {
                                            s.set_value(tag_clone.name.clone(), window, cx)
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(("tag-del", idx))
                                    .ghost()
                                    .compact()
                                    .disabled(demo_mode || tab.saving)
                                    .icon(IconName::Trash)
                                    .tooltip("删除标签")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let tab = this.ensure_tags_state(window, cx);
                                        if tab.saving {
                                            return;
                                        }
                                        tab.saving = true;
                                        cx.notify();
                                        let app_for_delete = app_for_delete.clone();
                                        cx.spawn(async move |this, cx| {
                                            let result = cx
                                                .background_executor()
                                                .spawn(async move {
                                                    CacheStore::open_for_data_dir(
                                                        &config::data_dir(),
                                                    )
                                                    .and_then(|mut s| {
                                                        s.delete_tag(tag_id)?;
                                                        s.list_tags()
                                                    })
                                                })
                                                .await;
                                            let ok_list = match result {
                                                Ok(list) => {
                                                    sync_app_tags(
                                                        &app_for_delete,
                                                        list.clone(),
                                                        cx,
                                                    );
                                                    Ok(list)
                                                }
                                                Err(e) => Err(e),
                                            };
                                            let _ = this.update(cx, |this, cx| {
                                                if let Some(tab) = this.tabs.tags.as_mut() {
                                                    tab.saving = false;
                                                    match ok_list {
                                                        Ok(list) => {
                                                            tab.cached_tags = list;
                                                            tab.loaded = true;
                                                            tab.load_error = None;
                                                            if tab.editing_tag_id == Some(tag_id) {
                                                                tab.editing_tag_id = None;
                                                                tab.shortcut = None;
                                                                tab.color = ACCOUNT_ACCENT_COLORS
                                                                    [0]
                                                                .0
                                                                .to_string();
                                                            }
                                                            tab.feedback =
                                                                Some((true, "已删除标签".into()));
                                                        }
                                                        Err(e) => {
                                                            tab.feedback = Some((
                                                                false,
                                                                SharedString::from(e),
                                                            ));
                                                        }
                                                    }
                                                }
                                                cx.notify();
                                            });
                                        })
                                        .detach();
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
        }
    }

    let mut palette_row = h_flex().gap_1p5().flex_wrap().items_center();
    for (idx, &(hex, _label)) in ACCOUNT_ACCENT_COLORS.iter().enumerate() {
        let col = avatar::parse_hex_color(hex).unwrap_or(p.accent);
        let selected = tab.color.eq_ignore_ascii_case(hex);
        palette_row = palette_row.child(
            div()
                .id(("tag-palette", idx))
                .size(px(22.0))
                .rounded(px(999.0))
                .bg(col)
                .border_2()
                .border_color(if selected { p.text } else { p.surface_raised })
                .when(demo_mode, |el| el.opacity(0.45))
                .when(!demo_mode, |el| {
                    el.cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.ensure_tags_state(window, cx).color = hex.to_string();
                            cx.notify();
                        }))
                })
                .into_any_element(),
        );
    }

    let shortcut_options: &[(&str, Option<u8>)] = &[
        ("无快捷键", None),
        ("1", Some(1)),
        ("2", Some(2)),
        ("3", Some(3)),
        ("4", Some(4)),
        ("5", Some(5)),
        ("6", Some(6)),
        ("7", Some(7)),
        ("8", Some(8)),
        ("9", Some(9)),
    ];
    let sc_label = shortcut_options
        .iter()
        .find(|(_, v)| *v == tab.shortcut)
        .map(|(l, _)| *l)
        .unwrap_or("无快捷键");
    let win_sc = cx.entity();

    let is_editing = tab.editing_tag_id.is_some();
    rows.push(
        v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_2p5()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&tab.name_input).cleanable(true)),
                    )
                    .child(combo_button(
                        "cb-tag-shortcut",
                        sc_label,
                        shortcut_options,
                        tab.shortcut,
                        demo_mode,
                        move |val, _, cx| {
                            win_sc.update(cx, |w, cx| {
                                if let Some(tab) = w.tabs.tags.as_mut() {
                                    tab.shortcut = val;
                                }
                                cx.notify();
                            });
                        },
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(palette_row)
                    .child(
                        h_flex()
                            .gap_1p5()
                            .when(is_editing, |el| {
                                el.child(
                                    Button::new("tag-cancel-edit")
                                        .outline()
                                        .compact()
                                        .label("取消")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let tab = this.ensure_tags_state(window, cx);
                                            tab.editing_tag_id = None;
                                            tab.shortcut = None;
                                            tab.color = ACCOUNT_ACCENT_COLORS[0].0.to_string();
                                            let input = tab.name_input.clone();
                                            input.update(cx, |s, cx| s.set_value("", window, cx));
                                            cx.notify();
                                        })),
                                )
                            })
                            .child({
                                let app_for_save = app_entity.clone();
                                Button::new("tag-save-btn")
                                    .primary()
                                    .compact()
                                    .disabled(demo_mode || tab.saving)
                                    .icon(if is_editing {
                                        IconName::Check
                                    } else {
                                        IconName::Plus
                                    })
                                    .label(if is_editing {
                                        "保存修改"
                                    } else {
                                        "添加标签"
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let tab = this.ensure_tags_state(window, cx);
                                        if tab.saving {
                                            return;
                                        }
                                        let name = match validate_tag_name(
                                            &tab.name_input.read(cx).value(),
                                        ) {
                                            Ok(name) => name,
                                            Err(msg) => {
                                                tab.feedback =
                                                    Some((false, SharedString::from(msg)));
                                                cx.notify();
                                                return;
                                            }
                                        };
                                        let editing_id = tab.editing_tag_id;
                                        let color = tab.color.clone();
                                        let shortcut = tab.shortcut;
                                        let app_for_save = app_for_save.clone();
                                        tab.saving = true;
                                        cx.notify();
                                        cx.spawn(async move |this, cx| {
                                            let result = cx
                                                .background_executor()
                                                .spawn(async move {
                                                    CacheStore::open_for_data_dir(
                                                        &config::data_dir(),
                                                    )
                                                    .and_then(|mut store| {
                                                        store.upsert_tag(
                                                            editing_id, &name, &color, shortcut,
                                                        )?;
                                                        store.list_tags()
                                                    })
                                                })
                                                .await;
                                            let ok_list = match result {
                                                Ok(list) => {
                                                    sync_app_tags(&app_for_save, list.clone(), cx);
                                                    Ok(list)
                                                }
                                                Err(e) => Err(e),
                                            };
                                            let clear_handle = this
                                                .update(cx, |this, cx| {
                                                    let handle = this.window_handle;
                                                    let tab = this.tabs.tags.as_mut()?;
                                                    tab.saving = false;
                                                    match ok_list {
                                                        Ok(list) => {
                                                            tab.cached_tags = list;
                                                            tab.loaded = true;
                                                            tab.load_error = None;
                                                            tab.editing_tag_id = None;
                                                            tab.shortcut = None;
                                                            tab.color = ACCOUNT_ACCENT_COLORS[0]
                                                                .0
                                                                .to_string();
                                                            tab.feedback = Some((
                                                                true,
                                                                "已保存到 SQLite tags 表".into(),
                                                            ));
                                                            let input = tab.name_input.clone();
                                                            cx.notify();
                                                            Some((handle, input))
                                                        }
                                                        Err(e) => {
                                                            tab.feedback = Some((
                                                                false,
                                                                SharedString::from(e),
                                                            ));
                                                            cx.notify();
                                                            None
                                                        }
                                                    }
                                                })
                                                .ok()
                                                .flatten();
                                            if let Some((handle, input)) = clear_handle {
                                                let _ = handle.update(cx, |_, window, cx| {
                                                    input.update(cx, |s, cx| {
                                                        s.set_value("", window, cx)
                                                    });
                                                });
                                            }
                                        })
                                        .detach();
                                    }))
                            }),
                    ),
            )
            .into_any_element(),
    );

    let feedback_el = feedback_banner(tab.feedback.as_ref(), p);
    let highlighted = is_hit(win, "pref-tags-manage");
    let scroll_anchor = if highlighted && !search_scroll_anchor_consumed() {
        let anchor = ScrollAnchor::for_handle(win.content_scroll.clone());
        arm_search_scroll_anchor(None);
        anchor.scroll_to(window, cx);
        Some(anchor)
    } else {
        None
    };

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_el, |el, b| el.child(b))
        .child(
            v_flex()
                .id("pref-tags-manage")
                .w_full()
                .max_w(px(CARD_MAX_WIDTH))
                .when(highlighted, |el| {
                    el.rounded(px(12.0))
                        .bg(p.accent.opacity(0.14))
                        .p_2()
                        .when_some(scroll_anchor, |el, anchor| el.anchor_scroll(Some(anchor)))
                })
                .child(setting_group(
                    "自定义标签（SQLite tags 表）",
                    Some("支持调色板颜色圆点与 1..9 数字快捷键绑定"),
                    CARD_MAX_WIDTH,
                    rows,
                    p,
                )),
        )
        .into_any_element()
}
