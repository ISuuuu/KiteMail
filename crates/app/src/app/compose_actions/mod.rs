//! 写信、回复/转发、草稿自动保存、模板、定时发送、云附件与发送缓冲队列。

use super::*;

mod cloud;
#[cfg(test)]
#[path = "tests.rs"]
mod compose_translate_tests;
mod drafts;
mod identity;
mod recipients;
mod send;
mod translate;

#[cfg(test)]
pub(in crate::app) use cloud::merge_cloud_prompt_paths_and_total;
#[cfg(test)]
pub(crate) use recipients::{
    append_signature, apply_contact_completion, filter_contact_suggestions, next_autocomplete_index,
};
pub(in crate::app) use recipients::{
    append_signature_with_dashes, insert_signature_with_quote, swap_signature_in_body,
};
pub(crate) use recipients::{compose_demo_eml, has_unsaved_compose_content, split_sender};
#[cfg(test)]
pub(crate) use translate::{
    compose_outbound_encrypted, reattach_compose_tail, split_compose_body_for_translation,
};

impl HylkiApp {
    pub(crate) fn compose_preview_webview_base_visible(&self) -> bool {
        self.compose_preview
            && self.compose_format != ComposeFormat::Plain
            && !self.compose_confirm_discard
            && self.compose_autocomplete_field.is_none()
            && self.compose_attachment_reminder.is_none()
            && self.compose_cloud_prompt.is_none()
            && !self.mail_dir_switching
            && !self.app_locked
            && self.pgp_passphrase_prompt.is_none()
            && if self.compose_detached {
                self.compose_window.is_some_and(|w| {
                    self.compose_preview_webview
                        .as_ref()
                        .is_some_and(|(hw, _)| *hw == w)
                })
            } else {
                self.compose_preview_webview
                    .as_ref()
                    .is_some_and(|(hw, _)| *hw == self.window_handle)
                    && self.main_view == MainContentView::Mail
                    && self.right_mode == RightPaneMode::Compose
                    && self.reader_position != ReaderPosition::Hidden
                    && self.active_modal == ActiveModal::None
                    && self.list_session.pending_empty_folder.is_none()
                    && self.list_session.pending_remove_account.is_none()
                    && self.print_preview.is_none()
                    && !self.sidebar_peek_open
                    && self.reader_session.drawer_image_preview.is_none()
            }
    }

    pub(crate) fn compose_window_snapshot(&self) -> ComposeWindowSnapshot {
        let compose_toasts = self
            .toast_hub
            .compose_toasts
            .visible()
            .into_iter()
            .map(|t| (t.key.clone(), t.kind, t.message.clone(), t.detail.clone()))
            .collect();
        ComposeWindowSnapshot {
            ui_text_scale_percent: self.prefs.ui_text_scale_percent,
            dark_mode: self.dark_mode,
            reader_zoom_percent: self.prefs.reader_zoom_percent,
            block_remote_images: self.prefs.block_remote_images,
            accounts: self.accounts.clone(),
            compose_account_id: self.compose_account_id,
            compose_draft_id: self.compose_session.compose_draft_id,
            compose_show_cc_bcc: self.compose_show_cc_bcc,
            compose_from_addr: self.compose_from_addr.clone(),
            compose_from_custom: self.compose_from_custom,
            compose_format: self.compose_format,
            compose_preview: self.compose_preview,
            compose_quoted_html_present: self.compose_quoted_html.is_some(),
            compose_detached: self.compose_detached,
            compose_schedule_open: self.compose_schedule_open,
            compose_schedule_error: self.compose_schedule_error.clone(),
            compose_template_save_open: self.compose_template_save_open,
            compose_attachments: self.compose_attachments.clone(),
            compose_confirm_discard: self.compose_confirm_discard,
            compose_autocomplete_field: self.compose_autocomplete_field,
            compose_autocomplete_selected: self.compose_autocomplete_selected,
            compose_to_pills: self.compose_to_pills.clone(),
            compose_cc_pills: self.compose_session.compose_cc_pills.clone(),
            compose_bcc_pills: self.compose_session.compose_bcc_pills.clone(),
            compose_autosave_pending: self.compose_session.compose_autosave_pending,
            compose_autosaved_at: self.compose_autosaved_at.clone(),
            known_contacts_len: self.known_contacts.len(),
            compose_attachment_reminder: self.compose_attachment_reminder.clone(),
            compose_cloud_prompt: self.compose_cloud_prompt.clone(),
            compose_cloud_busy: self.compose_cloud_busy,
            compose_translation: self.compose_translation.clone(),
            compose_field_errors: self.compose_field_errors.clone(),
            compose_template_error: self.compose_template_error.clone(),
            templates_len: self.templates.len(),
            pending_forward_msg_id: self.compose_session.pending_forward_msg_id,
            compose_session_generation: self.compose_session.compose_session_generation,
            compose_autosave_generation: self.compose_session.compose_autosave_generation,
            pgp_sign_override: self.compose_session.pgp_sign_override,
            pgp_encrypt_override: self.compose_session.pgp_encrypt_override,
            reader_popup_open: self.reader_popup_open,
            compose_toasts,
        }
    }

    pub(crate) fn compose_webview_bottom_clearance_px(&self) -> f32 {
        if self.compose_detached {
            // 独立写信窗在开启 HTML 预览时，Toast 渲染在主内容区下方的独立 GPUI 条带，
            // WebView2 容器视口已止于该条带上方，无需再向上裁切。
            return 0.0;
        }
        self.reader_webview_bottom_clearance_px()
    }

    /// 浮层打开期间 WebView2 是否该让位（快照已到手，或没得拍）。
    #[cfg(windows)]
    pub(crate) fn focus_active_compose_window(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(handle) = self.compose_window {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, win, _| win.activate_window());
            });
            return;
        }
        if self
            .window_handle
            .update(cx, |_, win, _| {
                win.activate_window();
            })
            .is_err()
        {
            window.activate_window();
        }
    }

    pub(crate) fn toggle_compose_cc_bcc(&mut self, cx: &mut Context<Self>) {
        self.compose_show_cc_bcc = !self.compose_show_cc_bcc;
        cx.notify();
    }

    /// 在独立设置窗口编辑或新建指定账号。
    pub(crate) fn compose_sender_unavailable(&self) -> bool {
        !self.demo_mode
            && !self
                .accounts
                .iter()
                .any(|a| a.id == self.compose_account_id && a.enabled)
    }

    /// 写信页（标题栏 + 表单），供主窗口与独立写信窗口共用。
    ///
    /// - `pane_top`：是否在本页顶栏画窗口控制按钮（内联分屏时由上方写信面板承载）；
    /// - `detached`：本页已在独立窗口里，标题栏换成「收回」按钮。
    pub(crate) fn render_compose_pane(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        pane_top: bool,
        detached: bool,
    ) -> gpui_kit::AnyElement {
        #[cfg(windows)]
        self.sync_compose_preview_webview(window, cx);
        let p = theme::current(cx);
        // 写信页唯一标题栏（B-8：合并进 48px 顶栏，compose.rs 不再画第二层标题）：
        // 左侧「取消 / 存草稿」，中间拖拽区，右侧「附件 / 发送」，复用现有动作。
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(p.canvas)
            .child(
                h_flex()
                    .h(px(window_controls::HEADER_HEIGHT))
                    .flex_shrink_0()
                    .px_2()
                    .gap_1()
                    .items_center()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        Button::new("compose-bar-cancel")
                            .ghost()
                            .compact()
                            .label("取消")
                            .tooltip("放弃当前邮件（Esc）")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_close_compose(cx);
                            })),
                    )
                    .child(
                        Button::new("compose-bar-save-draft")
                            .ghost()
                            .compact()
                            .label("存草稿")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_local_draft(cx);
                            })),
                    )
                    .child(window_controls::drag_spacer())
                    // WP-10-4：内联分屏 / 独立窗口互转。
                    .when(detached, |bar| {
                        bar.child(
                            Button::new("compose-bar-attach-back")
                                .ghost()
                                .compact()
                                .icon(IconName::Minimize2)
                                .label("收回")
                                .tooltip("收回主窗口")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.attach_compose_back(cx);
                                    window.remove_window();
                                })),
                        )
                    })
                    .when(!detached, |bar| {
                        bar.child(
                            Button::new("compose-bar-pop-out")
                                .ghost()
                                .compact()
                                .icon(IconName::ExternalLink)
                                .tooltip("在独立窗口中撰写")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pop_out_compose(cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("compose-bar-attach")
                            .ghost()
                            .compact()
                            .icon(IconName::Paperclip)
                            .label("附件")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pick_attachments(cx);
                            })),
                    )
                    .child({
                        // WP-10-5 写信模板：套用 / 存为模板 / 删除。
                        let templates = self.templates.clone();
                        let ent_tpl = cx.entity();
                        let ent_tpl_popup = cx.entity();
                        Button::new("compose-bar-template")
                            .ghost()
                            .compact()
                            .icon(IconName::Bookmark)
                            .tooltip("写信模板")
                            .dropdown_menu(move |mut menu, _, _| {
                                if templates.is_empty() {
                                    menu =
                                        menu.item(PopupMenuItem::label("还没有模板，先写一封再存"));
                                }
                                for tpl in templates.iter() {
                                    let tpl_item = tpl.clone();
                                    let ent_item = ent_tpl.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(tpl.name.clone())
                                            .icon(Icon::new(IconName::Bookmark))
                                            .on_click(move |_, window, cx| {
                                                ent_item.update(cx, |this, cx| {
                                                    this.apply_compose_template(
                                                        &tpl_item, window, cx,
                                                    )
                                                });
                                            }),
                                    );
                                }
                                let ent_save = ent_tpl.clone();
                                menu = menu.item(PopupMenuItem::separator());
                                menu = menu.item(
                                    PopupMenuItem::new("存为模板…")
                                        .icon(Icon::new(IconName::BookmarkPlus))
                                        .on_click(move |_, window, cx| {
                                            ent_save.update(cx, |this, cx| {
                                                this.begin_save_compose_template(window, cx)
                                            });
                                        }),
                                );
                                if templates.is_empty() {
                                    return menu;
                                }
                                menu = menu.item(PopupMenuItem::separator());
                                for tpl in templates.iter() {
                                    let id = tpl.id;
                                    let name = tpl.name.clone();
                                    let ent_item = ent_tpl.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(format!("删除「{name}」"))
                                            .icon(Icon::new(IconName::Trash))
                                            .on_click(move |_, _, cx| {
                                                ent_item.update(cx, |this, cx| {
                                                    this.delete_compose_template(id, cx)
                                                });
                                            }),
                                    );
                                }
                                menu
                            })
                            .on_open_change(move |open, _, cx| {
                                ent_tpl_popup.update(cx, |app, cx| {
                                    app.set_popup_occlusion(
                                        PopupOcclusionSource::ComposeTemplateMenu,
                                        *open,
                                    );
                                    cx.notify();
                                });
                            })
                    })
                    .child({
                        // WP-10-5 定时发送：预设时间与「自定义时间…」。
                        let presets = self.compose_later_presets();
                        let ent_schedule = cx.entity();
                        let ent_schedule_popup = cx.entity();
                        Button::new("compose-bar-schedule")
                            .ghost()
                            .compact()
                            .icon(IconName::AlarmClock)
                            .tooltip("定时发送")
                            .dropdown_menu(move |mut menu, _, _| {
                                for preset in presets.iter() {
                                    let at = preset.at;
                                    let ent_item = ent_schedule.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(preset.label.clone()).on_click(
                                            move |_, _, cx| {
                                                ent_item.update(cx, |this, cx| {
                                                    this.send_compose_scheduled(at, cx)
                                                });
                                            },
                                        ),
                                    );
                                }
                                let ent_custom = ent_schedule.clone();
                                menu.item(
                                    PopupMenuItem::new("自定义时间…")
                                        .icon(Icon::new(IconName::Pencil))
                                        .on_click(move |_, window, cx| {
                                            ent_custom.update(cx, |this, cx| {
                                                this.begin_custom_compose_schedule(window, cx)
                                            });
                                        }),
                                )
                            })
                            .on_open_change(move |open, _, cx| {
                                ent_schedule_popup.update(cx, |app, cx| {
                                    app.set_popup_occlusion(
                                        PopupOcclusionSource::ComposeScheduleMenu,
                                        *open,
                                    );
                                    cx.notify();
                                });
                            })
                    })
                    .child(
                        Button::new("compose-bar-send")
                            .primary()
                            .compact()
                            .label("发送")
                            .tooltip("发送（Ctrl+Enter）")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.send_compose_with_window(window, cx);
                            })),
                    )
                    .when(pane_top, |bar| {
                        bar.child(if detached {
                            window_controls::render_standalone_window_controls(
                                "compose-wc",
                                window,
                                cx,
                            )
                        } else {
                            window_controls::render_window_controls("compose-wc", window, cx)
                        })
                    }),
            )
            .child(compose::render(self, cx))
            .into_any_element()
    }

    #[cfg(windows)]
    pub(in crate::app) fn sync_compose_preview_webview(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        use crate::webview_host::{build_body_document, DocumentAppearance, WebViewHost};
        let show = self.compose_preview && self.compose_format != ComposeFormat::Plain;
        if !show {
            if let Some((_, ref host)) = self.compose_preview_webview {
                host.set_visible(false);
            }
            return;
        }
        let target_handle = window.window_handle();
        if self
            .compose_preview_webview
            .as_ref()
            .is_some_and(|(h, _)| *h != target_handle)
        {
            if let Some((_, old)) = self.compose_preview_webview.take() {
                old.set_visible(false);
            }
            self.webview.compose_preview_webview_key = None;
        }
        let allow_remote = !self.prefs.block_remote_images;
        let rendered = self.compose_body_html(cx).unwrap_or_default();
        let (background, foreground) = theme::reader_body_colors(self.dark_mode);
        let appearance = DocumentAppearance {
            dark: self.dark_mode,
            zoom_percent: self.prefs.reader_zoom_percent,
            ui_text_scale_percent: self.prefs.ui_text_scale_percent,
            background,
            foreground,
        };
        if self
            .compose_preview_webview
            .as_ref()
            .is_some_and(|(_, host)| host.retire_if_unhealthy())
        {
            self.compose_preview_webview = None;
            self.webview.compose_preview_webview_key = None;
        }
        let next_key = (rendered.clone(), appearance, allow_remote);
        if self.webview.compose_preview_webview_key.as_ref() == Some(&next_key)
            && self.compose_preview_webview.is_some()
        {
            return;
        }
        if self
            .compose_preview_webview
            .as_ref()
            .is_some_and(|(_, host)| host.retire_for_remote_reload(allow_remote))
        {
            self.compose_preview_webview = None;
            self.webview.compose_preview_webview_key = None;
        }
        self.webview.compose_preview_webview_key = Some(next_key.clone());
        let document = build_body_document(&rendered, appearance);
        if let Some((_, ref host)) = self.compose_preview_webview {
            let _ = host.load_with_remote(document, allow_remote);
        } else {
            cx.defer_in(window, move |this, window, cx| {
                if !this.compose_preview
                    || this.compose_format == ComposeFormat::Plain
                    || window.window_handle() != target_handle
                    || this.webview.compose_preview_webview_key.as_ref() != Some(&next_key)
                {
                    return;
                }
                if this
                    .compose_preview_webview
                    .as_ref()
                    .is_some_and(|(_, host)| host.retire_if_unhealthy())
                {
                    this.compose_preview_webview = None;
                }
                if let Some((existing_handle, ref existing_host)) = this.compose_preview_webview {
                    if existing_handle == target_handle {
                        let _ = existing_host.load_with_remote(document, allow_remote);
                        return;
                    }
                }
                if let Some(host) = WebViewHost::for_window(window, Some(window.to_async(cx))) {
                    let (tx, mut rx) = futures::channel::mpsc::channel::<()>(16);
                    host.set_notifier(tx);
                    let _ = host.load_with_remote(document, allow_remote);
                    let host = std::rc::Rc::new(host);
                    this.compose_preview_webview = Some((target_handle, host));
                    cx.spawn(async move |weak_app, cx| {
                        use futures::StreamExt as _;
                        while rx.next().await.is_some() {
                            if weak_app
                                .update(cx, |app, cx| {
                                    let (links, actions) =
                                        if let Some((_, ref h)) = app.compose_preview_webview {
                                            (h.take_links(), h.take_actions())
                                        } else {
                                            (Vec::new(), Vec::new())
                                        };
                                    for link in links {
                                        app.open_mail_link(&link, cx);
                                    }
                                    for action in actions {
                                        if let crate::webview_host::WebViewAction::CopySelection(
                                            text,
                                        ) = action
                                        {
                                            app.copy_text_to_clipboard(text, cx);
                                        }
                                    }
                                    cx.notify();
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                    cx.notify();
                }
            });
        }
    }
}
