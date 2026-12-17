//! 偏好设置 — 自定义标签页。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, white, AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::cache::{CacheStore, TagItem};
use kitemail_mail_core::{config, MailRequest};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::avatar::{self, ACCOUNT_ACCENT_COLORS};
use crate::ui::preferences::widgets::{
    empty_state_row, inline_confirm_bar, is_hit, labeled_field, request_reveal_scroll,
    setting_group, status_badge, take_reveal_scroll_anchor, take_search_scroll_anchor, BadgeTone,
    CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

pub(crate) struct TagsTabState {
    pub(crate) name_input: Entity<InputState>,
    pub(crate) color: String,
    pub(crate) shortcut: Option<u8>,
    pub(crate) editing_tag_id: Option<u32>,
    pub(crate) confirm_delete_id: Option<u32>,
    pub(crate) cached_tags: Vec<TagItem>,
    pub(crate) loaded: bool,
    pub(crate) loading: bool,
    pub(crate) saving: bool,
    pub(crate) load_error: Option<String>,
}

impl TagsTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("标签名称（如：重要 / 待办）"));
        cx.subscribe(&name_input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                let app = this.app.clone();
                this.submit_tag_form(&app, cx);
            }
        })
        .detach();
        Self {
            name_input,
            color: ACCOUNT_ACCENT_COLORS[0].0.to_string(),
            shortcut: None,
            editing_tag_id: None,
            confirm_delete_id: None,
            cached_tags: Vec::new(),
            loaded: false,
            loading: false,
            saving: false,
            load_error: None,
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

    fn submit_tag_form(&mut self, app_entity: &Entity<HylkiApp>, cx: &mut Context<Self>) {
        if app_entity.read(cx).demo_mode {
            return;
        }
        let Some(tab) = self.tabs.tags.as_ref() else {
            return;
        };
        if tab.saving {
            return;
        }
        let raw_name = tab.name_input.read(cx).value().to_string();
        let name = match validate_tag_name(&raw_name) {
            Ok(name) => name,
            Err(msg) => {
                self.push_feedback_toast("pref-tags", false, msg, cx);
                return;
            }
        };
        let Some(tab) = self.tabs.tags.as_mut() else {
            return;
        };
        let editing_id = tab.editing_tag_id;
        let color = tab.color.clone();
        let shortcut = tab.shortcut;
        let app_for_save = app_entity.clone();
        tab.confirm_delete_id = None;
        tab.saving = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    CacheStore::open_for_data_dir(&config::data_dir()).and_then(|mut store| {
                        store.upsert_tag(editing_id, &name, &color, shortcut)?;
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
                            tab.confirm_delete_id = None;
                            tab.shortcut = None;
                            tab.color = ACCOUNT_ACCENT_COLORS[0].0.to_string();
                            let input = tab.name_input.clone();
                            this.push_feedback_toast("pref-tags", true, "标签已保存", cx);
                            cx.notify();
                            Some((handle, input))
                        }
                        Err(e) => {
                            this.push_feedback_toast("pref-tags", false, e, cx);
                            cx.notify();
                            None
                        }
                    }
                })
                .ok()
                .flatten();
            if let Some((handle, input)) = clear_handle {
                let _ = handle.update(cx, |_, window, cx| {
                    input.update(cx, |s, cx| s.set_value("", window, cx));
                });
            }
        })
        .detach();
    }

    fn delete_tag(&mut self, app_entity: &Entity<HylkiApp>, tag_id: u32, cx: &mut Context<Self>) {
        if app_entity.read(cx).demo_mode {
            return;
        }
        let Some(tab) = self.tabs.tags.as_mut() else {
            return;
        };
        if tab.saving {
            return;
        }
        tab.confirm_delete_id = None;
        tab.saving = true;
        cx.notify();
        let app_for_delete = app_entity.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    CacheStore::open_for_data_dir(&config::data_dir()).and_then(|mut s| {
                        s.delete_tag(tag_id)?;
                        s.list_tags()
                    })
                })
                .await;
            let ok_list = match result {
                Ok(list) => {
                    sync_app_tags(&app_for_delete, list.clone(), cx);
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
                            let mut clear_input = None;
                            if tab.editing_tag_id == Some(tag_id) {
                                tab.editing_tag_id = None;
                                tab.shortcut = None;
                                tab.color = ACCOUNT_ACCENT_COLORS[0].0.to_string();
                                clear_input = Some((handle, tab.name_input.clone()));
                            }
                            this.push_feedback_toast("pref-tags", true, "已删除标签", cx);
                            cx.notify();
                            clear_input
                        }
                        Err(e) => {
                            this.push_feedback_toast("pref-tags", false, e, cx);
                            cx.notify();
                            None
                        }
                    }
                })
                .ok()
                .flatten();
            if let Some((handle, input)) = clear_handle {
                let _ = handle.update(cx, |_, window, cx| {
                    input.update(cx, |s, cx| s.set_value("", window, cx));
                });
            }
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

    let mut list_rows: Vec<AnyElement> = Vec::new();
    if let Some(err) = (!demo_mode).then_some(tab.load_error.as_ref()).flatten() {
        list_rows.push(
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
        list_rows.push(empty_state_row(
            IconName::Tag,
            "正在加载自定义标签…",
            None,
            p,
        ));
    } else if display_tags.is_empty() {
        list_rows.push(empty_state_row(
            IconName::Tag,
            "尚未创建自定义标签",
            Some("可在下方表单添加标签，并自定义颜色与数字快捷键"),
            p,
        ));
    } else {
        let hover_bg = p.surface.opacity(0.65);
        for (idx, tag) in display_tags.iter().enumerate() {
            let dot_color = avatar::parse_hex_color(&tag.color).unwrap_or(p.accent);
            let tag_id = tag.id;
            let tag_name = tag.name.clone();
            let tag_clone = tag.clone();
            let is_row_editing = tab.editing_tag_id == Some(tag_id);
            let confirming_delete = tab.confirm_delete_id == Some(tag_id);
            let reveal_id = format!("tag-del-confirm-{tag_id}");
            let app_for_delete = app_entity.clone();

            let row_main = h_flex()
                .id(("tag-row", idx))
                .w_full()
                .min_h(px(50.0))
                .px_4()
                .py_2()
                .gap_3()
                .items_center()
                .justify_between()
                .when(is_row_editing, |el| el.bg(p.accent.opacity(0.10)))
                .when(!is_row_editing && !demo_mode, |el| {
                    el.hover(move |s| s.bg(hover_bg))
                })
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2p5()
                        .items_center()
                        .child(
                            div()
                                .size(px(12.0))
                                .flex_shrink_0()
                                .rounded(px(999.0))
                                .bg(dot_color),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text)
                                .truncate()
                                .child(SharedString::from(tag.name.clone())),
                        )
                        .when_some(tag.shortcut, |el, s| {
                            el.child(status_badge(format!("快捷键 {s}"), BadgeTone::Muted, p))
                        })
                        .when(is_row_editing, |el| {
                            el.child(status_badge("编辑中", BadgeTone::Accent, p))
                        }),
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
                                    tab.confirm_delete_id = None;
                                    tab.color = tag_clone.color.clone();
                                    tab.shortcut = tag_clone.shortcut;
                                    request_reveal_scroll("pref-tags-form");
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
                                    tab.confirm_delete_id = Some(tag_id);
                                    request_reveal_scroll(format!("tag-del-confirm-{tag_id}"));
                                    cx.notify();
                                })),
                        ),
                );

            list_rows.push(
                v_flex()
                    .w_full()
                    .child(row_main)
                    .when(confirming_delete, |el| {
                        let win_cancel = cx.entity();
                        let win_confirm = cx.entity();
                        let app_del = app_for_delete.clone();
                        el.child(
                            div()
                                .id(("tag-del-confirm-anchor", tag_id))
                                .px_4()
                                .pb_2p5()
                                .anchor_scroll(take_reveal_scroll_anchor(&reveal_id))
                                .child(inline_confirm_bar(
                                    "tag-del-confirm",
                                    format!(
                                        "确认删除标签「{tag_name}」？已标记的邮件将移除该标签。"
                                    ),
                                    "确认删除",
                                    move |window, cx| {
                                        win_cancel.update(cx, |this, cx| {
                                            let tab = this.ensure_tags_state(window, cx);
                                            tab.confirm_delete_id = None;
                                            cx.notify();
                                        });
                                    },
                                    move |_, cx| {
                                        win_confirm.update(cx, |this, cx| {
                                            this.delete_tag(&app_del, tag_id, cx);
                                        });
                                    },
                                    p,
                                )),
                        )
                    })
                    .into_any_element(),
            );
        }
    }

    let mut palette_row = h_flex().gap_2().flex_wrap().items_center();
    for (idx, &(hex, label)) in ACCOUNT_ACCENT_COLORS.iter().enumerate() {
        let col = avatar::parse_hex_color(hex).unwrap_or(p.accent);
        let selected = tab.color.eq_ignore_ascii_case(hex);
        palette_row = palette_row.child(
            div()
                .id(("tag-palette", idx))
                .size(px(26.0))
                .rounded_full()
                .p(px(2.0))
                .border(px(if selected { 2.0 } else { 1.0 }))
                .border_color(if selected { col } else { p.border })
                .flex()
                .items_center()
                .justify_center()
                .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
                .when(demo_mode, |el| el.opacity(0.45))
                .when(!demo_mode, |el| {
                    el.cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.ensure_tags_state(window, cx).color = hex.to_string();
                            cx.notify();
                        }))
                })
                .child(
                    div()
                        .size_full()
                        .rounded_full()
                        .bg(col)
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(selected, |el| {
                            el.child(Icon::new(IconName::Check).xsmall().text_color(white()))
                        }),
                )
                .into_any_element(),
        );
    }

    let current_shortcut = tab.shortcut;
    let sc_label = current_shortcut
        .map(|n| format!("快捷键 {n}"))
        .unwrap_or_else(|| "无快捷键".to_string());
    let shortcut_items: Vec<(u8, Option<String>)> = (1u8..=9u8)
        .map(|n| {
            let occupier = display_tags
                .iter()
                .find(|t| Some(t.id) != tab.editing_tag_id && t.shortcut == Some(n))
                .map(|t| t.name.clone());
            (n, occupier)
        })
        .collect();
    let win_sc = cx.entity();
    let shortcut_control = Button::new("cb-tag-shortcut")
        .outline()
        .compact()
        .max_w(px(260.0))
        .disabled(demo_mode)
        .label(sc_label)
        .icon(IconName::ChevronDown)
        .dropdown_menu(move |mut menu, _, _| {
            let win_none = win_sc.clone();
            menu = menu.item(
                PopupMenuItem::new("无快捷键")
                    .checked(current_shortcut.is_none())
                    .on_click(move |_, _, cx| {
                        win_none.update(cx, |w, cx| {
                            if let Some(tab) = w.tabs.tags.as_mut() {
                                tab.shortcut = None;
                            }
                            cx.notify();
                        });
                    }),
            );
            for (n, occupier) in &shortcut_items {
                let n = *n;
                let item_label = match occupier {
                    Some(name) => format!("快捷键 {n}（已被「{name}」占用）"),
                    None => format!("快捷键 {n}"),
                };
                let win_item = win_sc.clone();
                menu = menu.item(
                    PopupMenuItem::new(item_label)
                        .checked(current_shortcut == Some(n))
                        .on_click(move |_, _, cx| {
                            win_item.update(cx, |w, cx| {
                                if let Some(tab) = w.tabs.tags.as_mut() {
                                    tab.shortcut = Some(n);
                                }
                                cx.notify();
                            });
                        }),
                );
            }
            menu
        })
        .into_any_element();

    let is_editing = tab.editing_tag_id.is_some();
    let app_for_save = app_entity.clone();
    let form_row = v_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_3()
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .items_start()
                .child(labeled_field(
                    "标签名称",
                    None,
                    Input::new(&tab.name_input)
                        .cleanable(true)
                        .into_any_element(),
                    p,
                ))
                .child(div().w(px(170.0)).flex_shrink_0().child(labeled_field(
                    "快捷键",
                    None,
                    shortcut_control,
                    p,
                ))),
        )
        .child(labeled_field(
            "颜色标签",
            None,
            palette_row.into_any_element(),
            p,
        ))
        .child(
            h_flex()
                .w_full()
                .justify_end()
                .items_center()
                .gap_2()
                .when(is_editing, |el| {
                    el.child(
                        Button::new("tag-cancel-edit")
                            .outline()
                            .compact()
                            .disabled(demo_mode || tab.saving)
                            .label("取消")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let tab = this.ensure_tags_state(window, cx);
                                tab.editing_tag_id = None;
                                tab.confirm_delete_id = None;
                                tab.shortcut = None;
                                tab.color = ACCOUNT_ACCENT_COLORS[0].0.to_string();
                                let input = tab.name_input.clone();
                                input.update(cx, |s, cx| s.set_value("", window, cx));
                                cx.notify();
                            })),
                    )
                })
                .child(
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
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.submit_tag_form(&app_for_save, cx);
                        })),
                ),
        )
        .into_any_element();

    let highlighted = is_hit(win, "pref-tags-manage");

    v_flex()
        .w_full()
        .gap_5()
        .child(
            v_flex()
                .id("pref-tags-manage")
                .w_full()
                .max_w(px(CARD_MAX_WIDTH))
                .when(highlighted, |el| {
                    el.anchor_scroll(take_search_scroll_anchor())
                        .rounded(px(12.0))
                        .bg(p.accent.opacity(0.14))
                        .p_2()
                })
                .child(setting_group(
                    "自定义标签",
                    Some("管理邮件标签，并支持绑定 1~9 数字快捷键"),
                    CARD_MAX_WIDTH,
                    list_rows,
                    p,
                )),
        )
        .child(
            div()
                .id("pref-tags-form-anchor")
                .w_full()
                .anchor_scroll(take_reveal_scroll_anchor("pref-tags-form"))
                .child(setting_group(
                    if is_editing {
                        "编辑标签"
                    } else {
                        "新建标签"
                    },
                    None,
                    CARD_MAX_WIDTH,
                    vec![form_row],
                    p,
                )),
        )
        .into_any_element()
}
