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
pub(in crate::app) use identity::swap_html_signature_block;
pub(in crate::app) use recipients::swap_signature_in_body;
#[cfg(test)]
pub(crate) use recipients::{
    append_signature, apply_contact_completion, filter_contact_suggestions, next_autocomplete_index,
};
#[cfg(test)]
pub(in crate::app) use recipients::{append_signature_with_dashes, insert_signature_with_quote};
pub(crate) use recipients::{compose_demo_eml, has_unsaved_compose_content, split_sender};
pub(crate) use translate::extract_compose_quote_html;
#[cfg(test)]
pub(crate) use translate::{
    compose_outbound_encrypted, reattach_compose_tail, split_compose_body_for_translation,
    split_compose_html_for_translation,
};

impl HylkiApp {
    pub(crate) fn compose_editor_webview_base_visible(&self) -> bool {
        self.compose_session.inline_image_preview_id.is_none()
            && !self.mail_dir_switching
            && !self.app_locked
            && self.pgp_passphrase_prompt.is_none()
            && if self.compose_detached {
                self.compose_window.is_some_and(|w| {
                    self.compose_editor_webview
                        .as_ref()
                        .is_some_and(|(hw, _)| *hw == w)
                })
            } else {
                self.compose_editor_webview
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

    pub(crate) fn compose_editor_is_fallback_native(&self) -> bool {
        #[cfg(windows)]
        {
            self.compose_session.compose_editor_fallback
                || self.compose_editor_webview.as_ref().is_some_and(|(_, h)| {
                    h.load_status().1 == crate::webview_host::BodyView::Native
                })
        }
        #[cfg(not(windows))]
        {
            true
        }
    }

    pub(crate) fn compose_current_html(&self, cx: &Context<Self>) -> String {
        if self.compose_editor_is_fallback_native() {
            let plain = self.compose_body.read(cx).value().to_string();
            return kitemail_mail_core::markup::plain_to_html(&plain);
        }
        self.compose_session.compose_html.clone()
    }

    pub(crate) fn compose_current_plain(&self, cx: &Context<Self>) -> String {
        if self.compose_editor_is_fallback_native() {
            return self.compose_body.read(cx).value().to_string();
        }
        self.compose_session.compose_plain_cache.clone()
    }

    /// 同步消费 WebView2 队列中已到达的 `Changed` 事件（发送、存草稿、弹出窗口、翻译与切账号前调用）。
    pub(in crate::app) fn drain_compose_editor_changes(&mut self) {
        #[cfg(windows)]
        if let Some((_, ref host)) = self.compose_editor_webview {
            for (doc_version, html, text_len) in host.drain_editor_changes() {
                if doc_version == self.compose_session.compose_editor_doc_version
                    && html != self.compose_session.compose_html
                {
                    self.compose_session.compose_html = html.clone();
                    self.compose_session.compose_plain_cache =
                        kitemail_mail_core::markup::html_to_plain(&html);
                    self.compose_session.compose_editor_text_len = text_len;
                }
            }
        }
    }

    pub(crate) fn set_compose_html_content(
        &mut self,
        html: String,
        focus_top: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose_session.compose_editor_doc_version = self
            .compose_session
            .compose_editor_doc_version
            .wrapping_add(1)
            .max(1);
        let doc_version = self.compose_session.compose_editor_doc_version;
        let session_gen = self.compose_session.compose_session_generation;
        let plain = kitemail_mail_core::markup::html_to_plain(&html);
        self.compose_session.compose_editor_text_len =
            plain.chars().filter(|c| !c.is_whitespace()).count();
        self.compose_session.compose_html = html.clone();
        self.compose_session.compose_plain_cache = plain.clone();
        self.compose_body
            .update(cx, |s, cx| s.set_value(plain, window, cx));
        #[cfg(windows)]
        if let Some((_, ref host)) = self.compose_editor_webview {
            let img_payload: Vec<(u32, String, Vec<u8>)> = self
                .compose_session
                .inline_images
                .iter()
                .map(|img| (img.id, img.mime.clone(), img.bytes.clone()))
                .collect();
            host.sync_compose_inline_images(session_gen, &img_payload);
            host.set_editor_html(&html, session_gen, doc_version, focus_top);
        }
        let _ = (focus_top, session_gen, doc_version);
    }

    pub(crate) fn focus_compose_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(windows)]
        {
            if let Some((_, ref host)) = self.compose_editor_webview {
                if host.load_status().1 != crate::webview_host::BodyView::Native {
                    host.focus_editor();
                    return;
                }
            } else {
                // 编辑器宿主由 render 延迟创建；先记下请求，宿主就绪并显示后自动聚焦。
                self.compose_session.compose_editor_focus_pending = true;
                return;
            }
        }
        self.compose_body.focus_handle(cx).focus(window, cx);
    }

    pub(crate) fn cancel_compose_editor_pending_focus(&mut self) {
        self.compose_session.compose_editor_focus_pending = false;
        #[cfg(windows)]
        if let Some((_, ref host)) = self.compose_editor_webview {
            host.cancel_pending_focus();
        }
    }

    pub(crate) fn exec_compose_editor_action(
        &mut self,
        kind: ComposeMarkup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match kind {
            ComposeMarkup::InlineImage => {
                self.pick_inline_image(cx);
            }
            ComposeMarkup::Link => {
                let prefill = self.compose_session.compose_editor_selected_text.clone();
                self.open_compose_link_bar(prefill, window, cx);
            }
            _ => {
                if let Some(cmd) = kind.editor_command() {
                    #[cfg(windows)]
                    if let Some((_, ref host)) = self.compose_editor_webview {
                        if host.load_status().1 == crate::webview_host::BodyView::Html {
                            host.exec_editor_command(cmd, "null");
                            host.focus_editor();
                            return;
                        }
                    }
                    let _ = cmd;
                }
            }
        }
    }

    pub(crate) fn set_compose_heading(&mut self, level: u8, cx: &mut Context<Self>) {
        #[cfg(windows)]
        if let Some((_, ref host)) = self.compose_editor_webview {
            if host.load_status().1 == crate::webview_host::BodyView::Html {
                host.exec_editor_command("heading", &level.min(3).to_string());
                host.focus_editor();
                return;
            }
        }
        let _ = (level, cx);
    }

    pub(crate) fn set_compose_text_color(&mut self, hex: Option<&str>, cx: &mut Context<Self>) {
        #[cfg(windows)]
        if let Some((_, ref host)) = self.compose_editor_webview {
            if host.load_status().1 == crate::webview_host::BodyView::Html {
                let arg = match hex {
                    Some(c) => crate::webview_host::encode_js_string_literal(c),
                    None => "null".to_string(),
                };
                host.exec_editor_command("color", &arg);
                host.focus_editor();
                return;
            }
        }
        let _ = (hex, cx);
    }

    pub(crate) fn open_compose_link_bar(
        &mut self,
        selected_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose_session.compose_link_open = true;
        self.compose_session.compose_link_error = None;
        self.compose_link_text
            .update(cx, |s, cx| s.set_value(selected_text, window, cx));
        self.compose_link_url
            .update(cx, |s, cx| s.set_value("https://", window, cx));
        self.cancel_compose_editor_pending_focus();
        #[cfg(windows)]
        crate::webview_host::WebViewHost::reclaim_focus_if_child(window);
        self.compose_link_url.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(crate) fn cancel_compose_link(&mut self, cx: &mut Context<Self>) {
        self.compose_session.compose_link_open = false;
        self.compose_session.compose_link_error = None;
        #[cfg(windows)]
        if let Some((_, ref host)) = self.compose_editor_webview {
            if host.load_status().1 == crate::webview_host::BodyView::Html {
                host.focus_editor();
            }
        }
        cx.notify();
    }

    pub(crate) fn confirm_compose_link_no_window(&mut self, cx: &mut Context<Self>) {
        let text = self.compose_link_text.read(cx).value().trim().to_string();
        let url_raw = self.compose_link_url.read(cx).value().trim().to_string();
        let Some(valid_url) = validate_compose_link_url(&url_raw) else {
            self.compose_session.compose_link_error = Some(SharedString::from(crate::i18n::tr(
                "请输入合法的链接地址（http://、https:// 或 mailto:）",
                "Enter a valid link URL (http://, https://, or mailto:)",
            )));
            cx.notify();
            return;
        };
        let label = if text.is_empty() {
            valid_url.clone()
        } else {
            text
        };
        self.compose_session.compose_link_open = false;
        self.compose_session.compose_link_error = None;
        #[cfg(windows)]
        if let Some((_, ref host)) = self.compose_editor_webview {
            let view_state = host.load_status().1;
            if view_state == crate::webview_host::BodyView::Html {
                let arg = format!(
                    "{{\"url\":{},\"text\":{}}}",
                    crate::webview_host::encode_js_string_literal(&valid_url),
                    crate::webview_host::encode_js_string_literal(&label),
                );
                host.exec_editor_command("link", &arg);
                host.focus_editor();
                cx.notify();
                return;
            }
            if view_state == crate::webview_host::BodyView::Loading {
                let escaped_url = escape_html_attr(&valid_url);
                let escaped_label = label
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                self.compose_session
                    .compose_html
                    .push_str(&format!("<a href=\"{escaped_url}\">{escaped_label}</a>"));
                self.compose_session.compose_plain_cache =
                    kitemail_mail_core::markup::html_to_plain(&self.compose_session.compose_html);
                self.compose_session.compose_editor_doc_version = self
                    .compose_session
                    .compose_editor_doc_version
                    .wrapping_add(1)
                    .max(1);
                host.set_editor_html(
                    &self.compose_session.compose_html,
                    self.compose_session.compose_session_generation,
                    self.compose_session.compose_editor_doc_version,
                    false,
                );
                self.schedule_draft_autosave(cx);
                cx.notify();
                return;
            }
        }
        let fallback_text = if label == valid_url {
            valid_url.clone()
        } else {
            format!("{label} ({valid_url})")
        };
        let handle = self.compose_window.unwrap_or(self.window_handle);
        let body_entity = self.compose_body.clone();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                body_entity.update(cx, |state, cx| {
                    state.replace(fallback_text, window, cx);
                });
            });
        });
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    pub(crate) fn insert_compose_inline_image_into_editor(
        &mut self,
        id: u32,
        alt: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session_gen = self.compose_session.compose_session_generation;
        #[cfg(windows)]
        if let Some((_, ref host)) = self.compose_editor_webview {
            let view_state = host.load_status().1;
            let img_payload: Vec<(u32, String, Vec<u8>)> = self
                .compose_session
                .inline_images
                .iter()
                .map(|img| (img.id, img.mime.clone(), img.bytes.clone()))
                .collect();
            if view_state == crate::webview_host::BodyView::Html {
                host.sync_compose_inline_images(session_gen, &img_payload);
                let arg = format!(
                    "{{\"id\":{id},\"sessionGen\":{session_gen},\"alt\":{}}}",
                    crate::webview_host::encode_js_string_literal(alt),
                );
                host.exec_editor_command("insertInlineImage", &arg);
                self.schedule_draft_autosave(cx);
                return;
            }
            if view_state == crate::webview_host::BodyView::Loading {
                let escaped_alt = escape_html_attr(alt);
                let snippet = format!(
                    "<img src=\"kitemail-inline://{id}\" data-km-inline-id=\"{id}\" alt=\"{escaped_alt}\" style=\"max-width:100%;height:auto\">"
                );
                self.compose_session.compose_html.push_str(&snippet);
                self.compose_session.compose_plain_cache =
                    kitemail_mail_core::markup::html_to_plain(&self.compose_session.compose_html);
                self.compose_session.compose_editor_doc_version = self
                    .compose_session
                    .compose_editor_doc_version
                    .wrapping_add(1)
                    .max(1);
                host.sync_compose_inline_images(session_gen, &img_payload);
                host.set_editor_html(
                    &self.compose_session.compose_html,
                    session_gen,
                    self.compose_session.compose_editor_doc_version,
                    false,
                );
                self.schedule_draft_autosave(cx);
                return;
            }
        }
        let _ = window;
        self.push_compose_or_main_toast(
            "compose-inline-fallback-unsupported",
            ToastKind::Warning,
            crate::i18n::tr(
                "当前处于兼容纯文本编辑模式，内联图片将仅保留在下方列表，建议转为普通附件发送",
                "Inline images cannot be embedded in fallback plain-text mode. Consider converting to a regular attachment.",
            ),
            None,
            cx,
        );
        self.schedule_draft_autosave(cx);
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
            compose_detached: self.compose_detached,
            compose_schedule_open: self.compose_schedule_open,
            compose_schedule_error: self.compose_schedule_error.clone(),
            compose_template_save_open: self.compose_template_save_open,
            compose_attachments: self.compose_attachments.clone(),
            inline_images_summary: self
                .compose_session
                .inline_images
                .iter()
                .map(|img| (img.id, img.filename.clone(), img.bytes.len()))
                .collect(),
            compose_pgp_expanded: self.compose_session.compose_pgp_expanded,
            inline_image_preview_id: self.compose_session.inline_image_preview_id,
            compose_contact_picker_field: self.compose_session.compose_contact_picker_field,
            compose_editor_text_len: self.compose_session.compose_editor_text_len,
            compose_editor_fallback: self.compose_session.compose_editor_fallback,
            #[cfg(windows)]
            compose_editor_view_state: self
                .compose_editor_webview
                .as_ref()
                .map(|(_, h)| h.load_status()),
            #[cfg(windows)]
            compose_editor_has_popup_snapshot: self
                .compose_editor_webview
                .as_ref()
                .is_some_and(|(_, h)| h.popup_snapshot().is_some()),
            #[cfg(windows)]
            compose_editor_format_state: self.compose_session.compose_editor_format_state.clone(),
            compose_link_open: self.compose_session.compose_link_open,
            compose_link_error: self.compose_session.compose_link_error.clone(),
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
        self.sync_compose_editor_webview(window, cx);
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
                            .label(crate::i18n::tr("取消", "Cancel"))
                            .tooltip(crate::i18n::tr(
                                "放弃当前邮件（Esc）",
                                "Discard draft (Esc)",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_close_compose(cx);
                            })),
                    )
                    .child(
                        Button::new("compose-bar-save-draft")
                            .ghost()
                            .compact()
                            .label(crate::i18n::tr("存草稿", "Save Draft"))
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
                                .label(crate::i18n::tr("收回", "Dock"))
                                .tooltip(crate::i18n::tr("收回主窗口", "Dock into main window"))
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
                                .tooltip(crate::i18n::tr("在独立窗口中撰写", "Pop out composer"))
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
                            .label(crate::i18n::tr("附件", "Attach"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pick_attachments(cx);
                            })),
                    )
                    .child({
                        // WP-10-5 写信模板：套用 / 存为模板 / 删除 / CSV 邮件合并。
                        let templates = self.templates.clone();
                        let ent_tpl = cx.entity();
                        let ent_tpl_popup = cx.entity();
                        Button::new("compose-bar-template")
                            .ghost()
                            .compact()
                            .icon(IconName::Bookmark)
                            .tooltip(crate::i18n::tr("写信模板", "Templates"))
                            .dropdown_menu(move |mut menu, _, _| {
                                if templates.is_empty() {
                                    menu = menu.item(PopupMenuItem::label(crate::i18n::tr(
                                        "还没有模板，先写一封再存",
                                        "No templates yet. Save a draft first.",
                                    )));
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
                                    PopupMenuItem::new(crate::i18n::tr(
                                        "存为模板…",
                                        "Save as Template…",
                                    ))
                                    .icon(Icon::new(IconName::BookmarkPlus))
                                    .on_click(
                                        move |_, window, cx| {
                                            ent_save.update(cx, |this, cx| {
                                                this.begin_save_compose_template(window, cx)
                                            });
                                        },
                                    ),
                                );
                                if !templates.is_empty() {
                                    menu = menu.item(PopupMenuItem::separator());
                                    for tpl in templates.iter() {
                                        let id = tpl.id;
                                        let name = tpl.name.clone();
                                        let label = match crate::i18n::current_locale() {
                                            crate::i18n::UiLocale::ZhCn => {
                                                format!("删除「{name}」")
                                            }
                                            crate::i18n::UiLocale::EnUs => {
                                                format!("Delete \"{name}\"")
                                            }
                                        };
                                        let ent_item = ent_tpl.clone();
                                        menu = menu.item(
                                            PopupMenuItem::new(label)
                                                .icon(Icon::new(IconName::Trash))
                                                .on_click(move |_, _, cx| {
                                                    ent_item.update(cx, |this, cx| {
                                                        this.delete_compose_template(id, cx)
                                                    });
                                                }),
                                        );
                                    }
                                }
                                let ent_csv = ent_tpl.clone();
                                menu = menu.item(PopupMenuItem::separator());
                                menu.item(
                                    PopupMenuItem::new(crate::i18n::tr(
                                        "CSV 邮件合并（单行预览填充）…",
                                        "CSV Mail Merge (Preview Row 1)…",
                                    ))
                                    .icon(Icon::new(IconName::Table))
                                    .on_click(
                                        move |_, _, cx| {
                                            ent_csv.update(cx, |this, cx| {
                                                this.pick_mail_merge_csv(cx)
                                            });
                                        },
                                    ),
                                )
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
                            .tooltip(crate::i18n::tr("定时发送", "Send Later"))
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
                                    PopupMenuItem::new(crate::i18n::tr(
                                        "自定义时间…",
                                        "Custom Time…",
                                    ))
                                    .icon(Icon::new(IconName::Pencil))
                                    .on_click(
                                        move |_, window, cx| {
                                            ent_custom.update(cx, |this, cx| {
                                                this.begin_custom_compose_schedule(window, cx)
                                            });
                                        },
                                    ),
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
                            .label(crate::i18n::tr("发送", "Send"))
                            .tooltip(crate::i18n::tr("发送（Ctrl+Enter）", "Send (Ctrl+Enter)"))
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
    pub(in crate::app) fn sync_compose_editor_webview(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        use crate::webview_host::{ComposeEditorAppearance, ComposeEditorEvent, WebViewHost};
        let target_handle = window.window_handle();
        let allow_remote = !self.prefs.block_remote_images;
        let p = theme::current(cx);
        let appearance = ComposeEditorAppearance {
            dark: self.dark_mode,
            zoom_percent: self.prefs.reader_zoom_percent,
            ui_text_scale_percent: self.prefs.ui_text_scale_percent,
            locale_en: crate::i18n::current_locale() == crate::i18n::UiLocale::EnUs,
            background: p.surface,
            foreground: p.text,
            muted: p.text_muted,
            border: p.border,
            accent: p.accent,
        };
        if self
            .compose_editor_webview
            .as_ref()
            .is_some_and(|(h, _)| *h != target_handle)
        {
            if let Some((_, old)) = self.compose_editor_webview.take() {
                old.set_visible(false);
            }
            self.webview.compose_editor_loaded_key = None;
        }
        if self.compose_session.compose_editor_fallback {
            return;
        }
        if self
            .compose_editor_webview
            .as_ref()
            .is_some_and(|(_, host)| host.retire_if_unhealthy())
        {
            self.compose_editor_webview = None;
            self.webview.compose_editor_loaded_key = None;
            self.compose_session.compose_editor_fallback = true;
            let plain = self.compose_session.compose_plain_cache.clone();
            cx.defer_in(window, move |this, window, cx| {
                this.compose_body
                    .update(cx, |s, cx| s.set_value(plain, window, cx));
                this.compose_body.focus_handle(cx).focus(window, cx);
                cx.notify();
            });
            return;
        }
        if self
            .compose_editor_webview
            .as_ref()
            .is_some_and(|(_, host)| host.retire_for_remote_reload(allow_remote))
        {
            self.compose_editor_webview = None;
            self.webview.compose_editor_loaded_key = None;
        }
        if let Some((_, ref host)) = self.compose_editor_webview {
            if self.compose_session.compose_editor_last_appearance != Some(appearance) {
                self.compose_session.compose_editor_last_appearance = Some(appearance);
                host.update_editor_appearance(appearance);
            }
            return;
        }
        let next_key = (target_handle, allow_remote);
        if self.webview.compose_editor_loaded_key == Some(next_key) {
            return;
        }
        self.webview.compose_editor_loaded_key = Some(next_key);
        let placeholder = crate::i18n::tr(
            "输入邮件正文…（支持直接粘贴截图或文件）",
            "Write your message… (paste images or files directly)",
        )
        .to_string();
        let svg_renderer = cx.svg_renderer();
        cx.defer_in(window, move |this, window, cx| {
            if window.window_handle() != target_handle
                || this.webview.compose_editor_loaded_key != Some(next_key)
                || this.compose_editor_webview.is_some()
                || this.compose_session.compose_editor_fallback
            {
                return;
            }
            let initial_html = this.compose_session.compose_html.clone();
            let session_gen = this.compose_session.compose_session_generation;
            let doc_version = this.compose_session.compose_editor_doc_version;
            let inline_payload: Vec<(u32, String, Vec<u8>)> = this
                .compose_session
                .inline_images
                .iter()
                .map(|img| (img.id, img.mime.clone(), img.bytes.clone()))
                .collect();
            if let Some(host) = WebViewHost::for_window(window, Some(window.to_async(cx))) {
                let (tx, mut rx) = futures::channel::mpsc::channel::<()>(32);
                host.set_notifier(tx);
                host.set_svg_renderer(svg_renderer);
                host.sync_compose_inline_images(session_gen, &inline_payload);
                this.compose_session.compose_editor_last_appearance = Some(appearance);
                let _ = host.load_compose_editor(
                    appearance,
                    &placeholder,
                    initial_html,
                    session_gen,
                    doc_version,
                    false,
                    allow_remote,
                );
                if this.compose_session.compose_editor_focus_pending {
                    this.compose_session.compose_editor_focus_pending = false;
                    host.focus_editor();
                }
                let host = std::rc::Rc::new(host);
                this.compose_editor_webview = Some((target_handle, host));
                cx.spawn(async move |weak_app, cx| {
                    use futures::StreamExt as _;
                    while rx.next().await.is_some() {
                        if weak_app
                            .update(cx, |app, cx| {
                                let (links, actions, events) =
                                    if let Some((_, ref h)) = app.compose_editor_webview {
                                        (h.take_links(), h.take_actions(), h.take_editor_events())
                                    } else {
                                        (Vec::new(), Vec::new(), Vec::new())
                                    };
                                for link in links {
                                    app.open_mail_link(&link, cx);
                                }
                                for action in actions {
                                    if let crate::webview_host::WebViewAction::CopySelection(text) =
                                        action
                                    {
                                        app.copy_text_to_clipboard(text, cx);
                                    }
                                }
                                let active_handle =
                                    app.compose_window.unwrap_or(app.window_handle);
                                for ev in events {
                                    match ev {
                                        ComposeEditorEvent::Ready => {}
                                        ComposeEditorEvent::Failed => {
                                            if let Some((_, old)) =
                                                app.compose_editor_webview.take()
                                            {
                                                old.set_visible(false);
                                            }
                                            app.webview.compose_editor_loaded_key = None;
                                            app.compose_session.compose_editor_fallback = true;
                                            let plain =
                                                app.compose_session.compose_plain_cache.clone();
                                            let body_entity = app.compose_body.clone();
                                            let handle = active_handle;
                                            cx.defer(move |cx| {
                                                let _ = handle.update(cx, |_, win, cx| {
                                                    body_entity.update(cx, |s, cx| {
                                                        s.set_value(plain, win, cx);
                                                    });
                                                    body_entity.focus_handle(cx).focus(win, cx);
                                                });
                                            });
                                            app.push_compose_or_main_toast(
                                                "compose-webview-fallback",
                                                ToastKind::Warning,
                                                crate::i18n::tr(
                                                    "富文本编辑器组件异常，已切换为兼容编辑框",
                                                    "Rich text editor unavailable; switched to fallback editor",
                                                ),
                                                None,
                                                cx,
                                            );
                                        }
                                        ComposeEditorEvent::Changed {
                                            doc_version,
                                            html,
                                            text_len,
                                        } => {
                                            if doc_version
                                                == app.compose_session.compose_editor_doc_version
                                                && html != app.compose_session.compose_html
                                            {
                                                app.compose_session.compose_html = html.clone();
                                                app.compose_session.compose_plain_cache =
                                                    kitemail_mail_core::markup::html_to_plain(&html);
                                                app.compose_session.compose_editor_text_len =
                                                    text_len;
                                                app.schedule_draft_autosave(cx);
                                            }
                                        }
                                        ComposeEditorEvent::FormatState {
                                            state,
                                            selected_text,
                                        } => {
                                            app.compose_session.compose_editor_format_state = state;
                                            app.compose_session.compose_editor_selected_text =
                                                selected_text;
                                        }
                                        ComposeEditorEvent::RequestSend => {
                                            let weak_send = weak_app.clone();
                                            let handle = active_handle;
                                            cx.defer(move |cx| {
                                                let _ = handle.update(cx, |_, win, cx| {
                                                    let _ = weak_send.update(cx, |app, cx| {
                                                        app.send_compose_in_window(win, cx);
                                                    });
                                                });
                                            });
                                        }
                                        ComposeEditorEvent::RequestSaveDraft => {
                                            app.save_local_draft(cx);
                                        }
                                        ComposeEditorEvent::RequestOpenLink { selected_text } => {
                                            let weak_link = weak_app.clone();
                                            let handle = active_handle;
                                            cx.defer(move |cx| {
                                                let _ = handle.update(cx, |_, win, cx| {
                                                    let _ = weak_link.update(cx, |app, cx| {
                                                        let sel = if selected_text.is_empty() {
                                                            app.compose_session
                                                                .compose_editor_selected_text
                                                                .clone()
                                                        } else {
                                                            selected_text
                                                        };
                                                        app.open_compose_link_bar(sel, win, cx);
                                                    });
                                                });
                                            });
                                        }
                                        ComposeEditorEvent::RequestNativePaste { plain_only } => {
                                            let clip = cx.read_from_clipboard();
                                            let weak_paste = weak_app.clone();
                                            let handle = active_handle;
                                            cx.defer(move |cx| {
                                                let _ = handle.update(cx, |_, win, cx| {
                                                    let _ = weak_paste.update(cx, |app, cx| {
                                                        app.handle_compose_native_paste(
                                                            clip.as_ref(),
                                                            plain_only,
                                                            win,
                                                            cx,
                                                        );
                                                    });
                                                });
                                            });
                                        }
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
            } else {
                this.compose_session.compose_editor_fallback = true;
                let plain = this.compose_session.compose_plain_cache.clone();
                this.compose_body
                    .update(cx, |s, cx| s.set_value(plain, window, cx));
                this.compose_body.focus_handle(cx).focus(window, cx);
                cx.notify();
            }
        });
    }

    #[cfg(windows)]
    pub(in crate::app) fn handle_compose_native_paste(
        &mut self,
        clipboard: Option<&gpui_kit::ClipboardItem>,
        plain_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if plain_only {
            if let Some(txt) = clipboard.and_then(|c| c.text()) {
                if let Some((_, ref h)) = self.compose_editor_webview {
                    h.exec_editor_command(
                        "insertPlainText",
                        &crate::webview_host::encode_js_string_literal(&txt),
                    );
                }
            }
            return;
        }
        let consumed =
            clipboard.is_some_and(|clip| self.handle_compose_body_paste(clip, window, cx));
        if consumed {
            return;
        }
        if self.try_paste_windows_clipboard_image(window, cx) {
            return;
        }
        if let Some(txt) = clipboard.and_then(|c| c.text()) {
            if let Some((_, ref h)) = self.compose_editor_webview {
                h.exec_editor_command(
                    "insertPlainText",
                    &crate::webview_host::encode_js_string_literal(&txt),
                );
            }
        }
    }

    #[cfg(windows)]
    fn try_paste_windows_clipboard_image(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(res) = crate::compose_clipboard::read_windows_clipboard_image() else {
            return false;
        };
        match res {
            Ok((mime, raw_bytes)) => {
                self.insert_normalized_clipboard_image(mime, &raw_bytes, false, window, cx)
            }
            Err(err) => {
                self.push_compose_or_main_toast(
                    "compose-inline-img-error",
                    ToastKind::Warning,
                    clipboard_image_error_message(&err),
                    None,
                    cx,
                );
                cx.notify();
                true
            }
        }
    }

    fn insert_normalized_clipboard_image(
        &mut self,
        mime: &'static str,
        raw_bytes: &[u8],
        allow_text_fallback: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::compose_clipboard::{normalize_inline_image_bytes, ClipboardImageError};
        match normalize_inline_image_bytes(mime, raw_bytes) {
            Ok(normalized) => {
                let next_id = self.compose_session.next_inline_image_id.max(1);
                let filename = format!("截图-{next_id}.{}", normalized.ext);
                let alt = format!("截图-{next_id}");
                match push_compose_inline_image_for_format(
                    &mut self.compose_session.inline_images,
                    &mut self.compose_session.next_inline_image_id,
                    filename,
                    alt.clone(),
                    normalized.mime,
                    normalized.bytes,
                    ComposeFormat::Html,
                ) {
                    Ok((id, _placeholder)) => {
                        self.insert_compose_inline_image_into_editor(id, &alt, window, cx);
                        if normalized.downscaled {
                            self.push_compose_or_main_toast(
                                "compose-inline-img-downscaled",
                                ToastKind::Info,
                                crate::i18n::tr(
                                    "大图已自动缩放至 1600px 以内",
                                    "Large image resized to fit within 1600px.",
                                ),
                                None,
                                cx,
                            );
                        }
                        cx.notify();
                    }
                    Err(msg) => {
                        self.push_compose_or_main_toast(
                            "compose-inline-img-error",
                            ToastKind::Warning,
                            msg,
                            None,
                            cx,
                        );
                        cx.notify();
                    }
                }
                true
            }
            Err(ClipboardImageError::UnsupportedFormat) if allow_text_fallback => false,
            Err(err) => {
                self.push_compose_or_main_toast(
                    "compose-inline-img-error",
                    ToastKind::Warning,
                    clipboard_image_error_message(&err),
                    None,
                    cx,
                );
                cx.notify();
                true
            }
        }
    }

    pub(in crate::app) fn clear_compose_inline_images(&mut self) {
        self.compose_session.inline_images.clear();
        self.compose_session.next_inline_image_id = 1;
    }

    /// 供 `Textarea::on_paste` 调用的统一粘贴入口（覆盖 Ctrl+V、右键粘贴与 Shift+Insert）。
    /// 返回 `true` 表示事件已消费（阻止默认文本粘贴）；返回 `false` 放行原生文本粘贴。
    pub(crate) fn handle_compose_body_paste(
        &mut self,
        clipboard: &gpui_kit::ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::compose_clipboard::{
            classify_pasted_paths, normalize_inline_image_bytes, ClipboardImageError,
            PastedPathsPlan, MAX_RAW_CLIPBOARD_IMAGE_BYTES,
        };

        // 优先级 1：桌面/资源管理器复制的文件路径（CF_HDROP / ExternalPaths）
        let mut external_paths: Vec<std::path::PathBuf> = Vec::new();
        for entry in clipboard.entries() {
            if let gpui_kit::ClipboardEntry::ExternalPaths(ext) = entry {
                external_paths.extend(ext.0.iter().cloned());
            }
        }
        if !external_paths.is_empty() {
            match classify_pasted_paths(&external_paths, |p| p.is_dir()) {
                PastedPathsPlan::Empty => {}
                PastedPathsPlan::OnlyDirectories { .. } => {
                    self.push_compose_or_main_toast(
                        "compose-paste-dir",
                        ToastKind::Warning,
                        crate::i18n::tr(
                            "暂不支持粘贴文件夹，请先压缩后再添加",
                            "Folders cannot be pasted directly. Please zip them first.",
                        ),
                        None,
                        cx,
                    );
                    cx.notify();
                    return true;
                }
                PastedPathsPlan::Attachments {
                    paths,
                    skipped_dirs,
                } => {
                    self.attach_dropped_files(paths, cx);
                    if skipped_dirs > 0 {
                        self.push_compose_or_main_toast(
                            "compose-paste-skipped-dirs",
                            ToastKind::Warning,
                            format_skipped_dirs_notice(skipped_dirs),
                            None,
                            cx,
                        );
                    }
                    cx.notify();
                    return true;
                }
                PastedPathsPlan::ImagesOnly {
                    paths,
                    skipped_dirs,
                } => {
                    if skipped_dirs > 0 {
                        self.push_compose_or_main_toast(
                            "compose-paste-skipped-dirs",
                            ToastKind::Warning,
                            format_skipped_dirs_notice(skipped_dirs),
                            None,
                            cx,
                        );
                    }
                    let generation = self.compose_session.compose_session_generation;
                    cx.spawn(async move |this, cx| {
                        enum PastedFileOutcome {
                            Inline {
                                filename: String,
                                alt: String,
                                mime: &'static str,
                                bytes: Vec<u8>,
                                downscaled: bool,
                            },
                            FallbackAttachment(std::path::PathBuf),
                            Error(String),
                        }
                        let outcomes = cx
                            .background_executor()
                            .spawn(async move {
                                let mut results = Vec::with_capacity(paths.len());
                                for path in paths {
                                    let ext = path
                                        .extension()
                                        .and_then(|e| e.to_str())
                                        .unwrap_or_default()
                                        .to_ascii_lowercase();
                                    let Some(mime) = inline_image_mime_from_ext(&ext) else {
                                        results.push(PastedFileOutcome::FallbackAttachment(path));
                                        continue;
                                    };
                                    let meta = match std::fs::metadata(&path) {
                                        Ok(m) => m,
                                        Err(err) => {
                                            results.push(PastedFileOutcome::Error(format!(
                                                "无法读取图片信息：{err}"
                                            )));
                                            continue;
                                        }
                                    };
                                    if meta.len() == 0 {
                                        results.push(PastedFileOutcome::Error(
                                            "粘贴的图片文件为空".to_string(),
                                        ));
                                        continue;
                                    }
                                    if meta.len() > MAX_RAW_CLIPBOARD_IMAGE_BYTES as u64 {
                                        results.push(PastedFileOutcome::FallbackAttachment(path));
                                        continue;
                                    }
                                    let raw_bytes = match std::fs::read(&path) {
                                        Ok(b) => b,
                                        Err(err) => {
                                            results.push(PastedFileOutcome::Error(format!(
                                                "读取图片失败：{err}"
                                            )));
                                            continue;
                                        }
                                    };
                                    let orig_filename = path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("image")
                                        .to_string();
                                    let alt = path
                                        .file_stem()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("图片")
                                        .to_string();
                                    match normalize_inline_image_bytes(mime, &raw_bytes) {
                                        Ok(normalized) => {
                                            let filename = resolve_normalized_inline_filename(
                                                &orig_filename,
                                                &alt,
                                                mime,
                                                normalized.mime,
                                                normalized.ext,
                                            );
                                            results.push(PastedFileOutcome::Inline {
                                                filename,
                                                alt,
                                                mime: normalized.mime,
                                                bytes: normalized.bytes,
                                                downscaled: normalized.downscaled,
                                            });
                                        }
                                        Err(ClipboardImageError::TooLarge) => {
                                            results.push(PastedFileOutcome::FallbackAttachment(
                                                path,
                                            ));
                                        }
                                        Err(err) => {
                                            results.push(PastedFileOutcome::Error(
                                                clipboard_image_error_message(&err).to_string(),
                                            ));
                                        }
                                    }
                                }
                                results
                            })
                            .await;
                        cx.update(|cx| {
                            let Ok(handle) = this
                                .update(cx, |app, _| app.compose_window.unwrap_or(app.window_handle))
                            else {
                                return;
                            };
                            let _ = handle.update(cx, |_, window, cx| {
                                let _ = this.update(cx, |app, cx| {
                                    if app.compose_session.compose_session_generation != generation {
                                        return;
                                    }
                                    let mut inserted_imgs = Vec::new();
                                    let mut fallbacks = Vec::new();
                                    let mut downscaled_any = false;
                                    for outcome in outcomes {
                                        match outcome {
                                            PastedFileOutcome::Inline {
                                                filename,
                                                alt,
                                                mime,
                                                bytes,
                                                downscaled,
                                            } => {
                                                match push_compose_inline_image_for_format(
                                                    &mut app.compose_session.inline_images,
                                                    &mut app.compose_session.next_inline_image_id,
                                                    filename,
                                                    alt.clone(),
                                                    mime,
                                                    bytes,
                                                    ComposeFormat::Html,
                                                ) {
                                                    Ok((id, _placeholder)) => {
                                                        downscaled_any |= downscaled;
                                                        inserted_imgs.push((id, alt));
                                                    }
                                                    Err(msg) => {
                                                        app.push_compose_or_main_toast(
                                                            "compose-inline-img-error",
                                                            ToastKind::Warning,
                                                            msg,
                                                            None,
                                                            cx,
                                                        );
                                                    }
                                                }
                                            }
                                            PastedFileOutcome::FallbackAttachment(path) => {
                                                fallbacks.push(path);
                                            }
                                            PastedFileOutcome::Error(msg) => {
                                                app.push_compose_or_main_toast(
                                                    "compose-inline-img-error",
                                                    ToastKind::Warning,
                                                    msg,
                                                    None,
                                                    cx,
                                                );
                                            }
                                        }
                                    }
                                    if !inserted_imgs.is_empty() {
                                        for (id, alt) in inserted_imgs {
                                            app.insert_compose_inline_image_into_editor(
                                                id, &alt, window, cx,
                                            );
                                        }
                                        if downscaled_any {
                                            app.push_compose_or_main_toast(
                                                "compose-inline-img-downscaled",
                                                ToastKind::Info,
                                                crate::i18n::tr(
                                                    "大图已自动缩放至 1600px 以内",
                                                    "Large image resized to fit within 1600px.",
                                                ),
                                                None,
                                                cx,
                                            );
                                        }
                                    }
                                    if !fallbacks.is_empty() {
                                        app.attach_dropped_files(fallbacks, cx);
                                        app.push_compose_or_main_toast(
                                            "compose-inline-img-fallback-att",
                                            ToastKind::Warning,
                                            crate::i18n::tr(
                                                "图片超过 8 MB，已自动作为普通附件添加",
                                                "Image exceeds 8 MB and was added as a regular attachment.",
                                            ),
                                            None,
                                            cx,
                                        );
                                    }
                                    cx.notify();
                                });
                            });
                        });
                    })
                    .detach();
                    cx.notify();
                    return true;
                }
            }
        }

        // 优先级 2：剪贴板位图（ClipboardEntry::Image 或 Windows CF_DIBV5/PNG 兜底）
        let has_text = clipboard
            .entries()
            .iter()
            .any(|e| matches!(e, gpui_kit::ClipboardEntry::String(_)));
        let image_entry = clipboard.entries().iter().find_map(|e| match e {
            gpui_kit::ClipboardEntry::Image(img) => Some(img),
            _ => None,
        });

        let raw_image: Option<(&'static str, Vec<u8>)> = if let Some(image) = image_entry {
            match classify_clipboard_image_format(image.format) {
                Some("image/bmp") => {
                    #[cfg(windows)]
                    {
                        match crate::compose_clipboard::read_windows_clipboard_image() {
                            Some(Ok((mime, bytes))) => Some((mime, bytes)),
                            Some(Err(err)) => {
                                self.push_compose_or_main_toast(
                                    "compose-inline-img-error",
                                    ToastKind::Warning,
                                    clipboard_image_error_message(&err),
                                    None,
                                    cx,
                                );
                                cx.notify();
                                return true;
                            }
                            None => Some(("image/bmp", image.bytes().to_vec())),
                        }
                    }
                    #[cfg(not(windows))]
                    {
                        Some(("image/bmp", image.bytes().to_vec()))
                    }
                }
                Some(mime) => Some((mime, image.bytes().to_vec())),
                None => {
                    if has_text {
                        return false;
                    }
                    self.push_compose_or_main_toast(
                        "compose-inline-img-unsupported",
                        ToastKind::Warning,
                        crate::i18n::tr(
                            "剪贴板图片格式不受支持，请改用工具栏「插入图片」选择 PNG/JPEG/WebP/GIF 文件",
                            "Unsupported clipboard image format. Please use Insert Image with PNG/JPEG/WebP/GIF files.",
                        ),
                        None,
                        cx,
                    );
                    cx.notify();
                    return true;
                }
            }
        } else if !has_text {
            #[cfg(windows)]
            {
                match crate::compose_clipboard::read_windows_clipboard_image() {
                    Some(Ok((mime, bytes))) => Some((mime, bytes)),
                    Some(Err(err)) => {
                        self.push_compose_or_main_toast(
                            "compose-inline-img-error",
                            ToastKind::Warning,
                            clipboard_image_error_message(&err),
                            None,
                            cx,
                        );
                        cx.notify();
                        return true;
                    }
                    None => None,
                }
            }
            #[cfg(not(windows))]
            {
                None
            }
        } else {
            None
        };

        if let Some((mime, raw_bytes)) = raw_image {
            return self.insert_normalized_clipboard_image(mime, &raw_bytes, has_text, window, cx);
        }

        false
    }

    /// 打开文件选择器，插入本地 PNG/JPEG/WebP/GIF 内联图片到正文光标处。
    pub(crate) fn pick_inline_image(&mut self, cx: &mut Context<Self>) {
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        let generation = self.compose_session.compose_session_generation;
        cx.spawn(async move |this, cx| {
            let picked = cx
                .background_executor()
                .spawn(async move {
                    let path = rfd::FileDialog::new()
                        .add_filter("图片文件", &["png", "jpg", "jpeg", "webp", "gif"])
                        .pick_file()?;
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    let Some(mime) = inline_image_mime_from_ext(&ext) else {
                        return Some(Err("仅支持插入 PNG、JPEG、WebP 或 GIF 图片".to_string()));
                    };
                    let meta = match std::fs::metadata(&path) {
                        Ok(m) => m,
                        Err(err) => return Some(Err(format!("无法读取图片信息：{err}"))),
                    };
                    if meta.len() == 0 {
                        return Some(Err("所选图片文件为空".to_string()));
                    }
                    if meta.len() > crate::compose_clipboard::MAX_RAW_CLIPBOARD_IMAGE_BYTES as u64 {
                        return Some(Err(
                            "所选图片超过 64 MB 读取上限，请改用「附件」或压缩后重试".to_string(),
                        ));
                    }
                    let raw_bytes = match std::fs::read(&path) {
                        Ok(b) => b,
                        Err(err) => return Some(Err(format!("读取图片失败：{err}"))),
                    };
                    let orig_filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("image")
                        .to_string();
                    let alt = path
                        .file_stem()
                        .and_then(|n| n.to_str())
                        .unwrap_or("图片")
                        .to_string();
                    match crate::compose_clipboard::normalize_inline_image_bytes(mime, &raw_bytes) {
                        Ok(normalized) => {
                            let filename = resolve_normalized_inline_filename(
                                &orig_filename,
                                &alt,
                                mime,
                                normalized.mime,
                                normalized.ext,
                            );
                            Some(Ok((
                                filename,
                                alt,
                                normalized.mime,
                                normalized.bytes,
                                normalized.downscaled,
                            )))
                        }
                        Err(crate::compose_clipboard::ClipboardImageError::TooLarge) => Some(Err(
                            "所选图片缩放后仍超过 8 MB 上限，请改用「附件」或压缩后重试"
                                .to_string(),
                        )),
                        Err(err) => Some(Err(clipboard_image_error_message(&err).to_string())),
                    }
                })
                .await;
            cx.update(|cx| {
                let Ok(handle) = this.update(cx, |app, _| {
                    app.file_dialog_open = false;
                    app.compose_window.unwrap_or(app.window_handle)
                }) else {
                    return;
                };
                let Some(result) = picked else { return };
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |app, cx| {
                        if app.compose_session.compose_session_generation != generation {
                            return;
                        }
                        match result {
                            Ok((filename, alt, mime, bytes, downscaled)) => {
                                match push_compose_inline_image_for_format(
                                    &mut app.compose_session.inline_images,
                                    &mut app.compose_session.next_inline_image_id,
                                    filename,
                                    alt.clone(),
                                    mime,
                                    bytes,
                                    ComposeFormat::Html,
                                ) {
                                    Ok((id, _placeholder)) => {
                                        app.insert_compose_inline_image_into_editor(
                                            id, &alt, window, cx,
                                        );
                                        if downscaled {
                                            app.push_compose_or_main_toast(
                                                "compose-inline-img-downscaled",
                                                ToastKind::Info,
                                                crate::i18n::tr(
                                                    "大图已自动缩放至 1600px 以内",
                                                    "Large image resized to fit within 1600px.",
                                                ),
                                                None,
                                                cx,
                                            );
                                        }
                                        app.focus_compose_editor(window, cx);
                                    }
                                    Err(msg) => {
                                        app.push_compose_or_main_toast(
                                            "compose-inline-img-error",
                                            ToastKind::Warning,
                                            msg,
                                            None,
                                            cx,
                                        );
                                    }
                                }
                            }
                            Err(msg) => {
                                app.push_compose_or_main_toast(
                                    "compose-inline-img-error",
                                    ToastKind::Warning,
                                    msg,
                                    None,
                                    cx,
                                );
                            }
                        }
                        cx.notify();
                    });
                });
            });
        })
        .detach();
    }

    /// 移除指定的内联图片并同步清理正文中对应的 `![...](kitemail-inline://{id})` 占位符。
    pub(crate) fn remove_compose_inline_image(
        &mut self,
        id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let before = self.compose_session.inline_images.len();
        self.compose_session
            .inline_images
            .retain(|img| img.id != id);
        if self.compose_session.inline_images.len() == before {
            return;
        }
        if self.compose_session.inline_image_preview_id == Some(id) {
            self.compose_session.inline_image_preview_id = None;
            self.sync_reader_popup_occlusion();
        }
        let next_html = strip_inline_image_placeholders(&self.compose_session.compose_html, id);
        if next_html != self.compose_session.compose_html {
            self.compose_session.compose_html = next_html;
            self.compose_session.compose_plain_cache =
                kitemail_mail_core::markup::html_to_plain(&self.compose_session.compose_html);
        }
        #[cfg(windows)]
        if let Some((_, ref host)) = self.compose_editor_webview {
            let session_gen = self.compose_session.compose_session_generation;
            let img_payload: Vec<(u32, String, Vec<u8>)> = self
                .compose_session
                .inline_images
                .iter()
                .map(|img| (img.id, img.mime.clone(), img.bytes.clone()))
                .collect();
            host.sync_compose_inline_images(session_gen, &img_payload);
            if host.load_status().1 == crate::webview_host::BodyView::Loading {
                self.compose_session.compose_editor_doc_version = self
                    .compose_session
                    .compose_editor_doc_version
                    .wrapping_add(1)
                    .max(1);
                host.set_editor_html(
                    &self.compose_session.compose_html,
                    session_gen,
                    self.compose_session.compose_editor_doc_version,
                    false,
                );
            } else {
                host.exec_editor_command("removeInlineImage", &id.to_string());
            }
        }
        let _ = window;
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 将指定内联图片转为普通附件（后台写盘至 `%TEMP%/kitemail-compose-att/`，
    /// 同步从正文移除占位符并加入 `compose_attachments`，触发云盘阈值检查）。
    pub(crate) fn convert_inline_image_to_attachment(
        &mut self,
        id: u32,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(img) = self
            .compose_session
            .inline_images
            .iter()
            .find(|img| img.id == id)
            .cloned()
        else {
            return;
        };
        let generation = self.compose_session.compose_session_generation;
        let target_path = build_inline_image_temp_attachment_path(
            &std::env::temp_dir(),
            generation,
            img.id,
            &img.filename,
        );
        cx.spawn(async move |this, cx| {
            let write_res = cx
                .background_executor()
                .spawn(async move {
                    if let Some(parent) = target_path.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|err| format!("创建临时附件目录失败：{err}"))?;
                    }
                    std::fs::write(&target_path, &img.bytes)
                        .map_err(|err| format!("写入临时附件文件失败：{err}"))?;
                    Ok::<std::path::PathBuf, String>(target_path)
                })
                .await;
            cx.update(|cx| {
                let Ok(handle) =
                    this.update(cx, |app, _| app.compose_window.unwrap_or(app.window_handle))
                else {
                    return;
                };
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |app, cx| {
                        if app.compose_session.compose_session_generation != generation {
                            return;
                        }
                        if !app
                            .compose_session
                            .inline_images
                            .iter()
                            .any(|item| item.id == id)
                        {
                            return;
                        }
                        match write_res {
                            Ok(path) => {
                                let display = path.to_string_lossy().to_string();
                                app.remove_compose_inline_image(id, window, cx);
                                if !app.compose_attachments.contains(&display) {
                                    app.compose_attachments.push(display.clone());
                                    app.schedule_draft_autosave(cx);
                                    app.maybe_prompt_cloud_upload(&[display], cx);
                                }
                                app.push_compose_or_main_toast(
                                    "compose-inline-to-att",
                                    ToastKind::Success,
                                    crate::i18n::tr(
                                        "已转为普通附件",
                                        "Converted to regular attachment",
                                    ),
                                    None,
                                    cx,
                                );
                            }
                            Err(msg) => {
                                app.push_compose_or_main_toast(
                                    "compose-inline-to-att-err",
                                    ToastKind::Error,
                                    msg,
                                    None,
                                    cx,
                                );
                            }
                        }
                        cx.notify();
                    });
                });
            });
        })
        .detach();
    }

    /// 将指定图片附件转为正文内联图片（后台读取并缩放至 ≤ 1600px 后插入光标处，
    /// 同步从 `compose_attachments` 移除并清理 `compose_cloud_prompt`）。
    pub(crate) fn convert_attachment_to_inline_image(
        &mut self,
        idx: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path_str) = self.compose_attachments.get(idx).cloned() else {
            return;
        };
        let path = std::path::PathBuf::from(&path_str);
        if !crate::compose_clipboard::is_supported_inline_image_path(&path) {
            self.push_compose_or_main_toast(
                "compose-att-to-inline-unsupported",
                ToastKind::Warning,
                crate::i18n::tr(
                    "仅支持将 PNG、JPEG、WebP 或 GIF 附件转为内联图片",
                    "Only PNG, JPEG, WebP, or GIF attachments can be converted to inline images.",
                ),
                None,
                cx,
            );
            cx.notify();
            return;
        }
        let generation = self.compose_session.compose_session_generation;
        cx.spawn(async move |this, cx| {
            let read_res = cx
                .background_executor()
                .spawn(async move {
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    let mime = inline_image_mime_from_ext(&ext)
                        .ok_or_else(|| "仅支持插入 PNG、JPEG、WebP 或 GIF 图片".to_string())?;
                    let meta = std::fs::metadata(&path)
                        .map_err(|err| format!("无法读取图片信息：{err}"))?;
                    if !meta.is_file() {
                        return Err("所选附件不是有效文件".to_string());
                    }
                    if meta.len() == 0 {
                        return Err("所选图片文件为空".to_string());
                    }
                    if meta.len() > crate::compose_clipboard::MAX_RAW_CLIPBOARD_IMAGE_BYTES as u64 {
                        return Err("所选图片超过 64 MB 读取上限，无法转为内联图片".to_string());
                    }
                    let raw_bytes =
                        std::fs::read(&path).map_err(|err| format!("读取图片失败：{err}"))?;
                    let orig_filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("image")
                        .to_string();
                    let alt = path
                        .file_stem()
                        .and_then(|n| n.to_str())
                        .unwrap_or("图片")
                        .to_string();
                    let normalized =
                        crate::compose_clipboard::normalize_inline_image_bytes(mime, &raw_bytes)
                            .map_err(|err| clipboard_image_error_message(&err).to_string())?;
                    let filename = resolve_normalized_inline_filename(
                        &orig_filename,
                        &alt,
                        mime,
                        normalized.mime,
                        normalized.ext,
                    );
                    Ok((
                        filename,
                        alt,
                        normalized.mime,
                        normalized.bytes,
                        normalized.downscaled,
                    ))
                })
                .await;
            cx.update(|cx| {
                let Ok(handle) =
                    this.update(cx, |app, _| app.compose_window.unwrap_or(app.window_handle))
                else {
                    return;
                };
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |app, cx| {
                        if app.compose_session.compose_session_generation != generation {
                            return;
                        }
                        let Some(live_idx) =
                            app.compose_attachments.iter().position(|p| p == &path_str)
                        else {
                            return;
                        };
                        match read_res {
                            Ok((filename, alt, mime, bytes, downscaled)) => {
                                match push_compose_inline_image_for_format(
                                    &mut app.compose_session.inline_images,
                                    &mut app.compose_session.next_inline_image_id,
                                    filename,
                                    alt.clone(),
                                    mime,
                                    bytes,
                                    ComposeFormat::Html,
                                ) {
                                    Ok((id, _placeholder)) => {
                                        app.insert_compose_inline_image_into_editor(
                                            id, &alt, window, cx,
                                        );
                                        app.compose_attachments.remove(live_idx);
                                        cloud::remove_attachment_from_cloud_prompt(
                                            &mut app.compose_cloud_prompt,
                                            &path_str,
                                        );
                                        let msg = if downscaled {
                                            crate::i18n::tr(
                                                "已转为正文内联图片（大图已缩放至 1600px 以内）",
                                                "Inserted as inline image (resized within 1600px)",
                                            )
                                        } else {
                                            crate::i18n::tr(
                                                "已转为正文内联图片",
                                                "Inserted as inline image",
                                            )
                                        };
                                        app.push_compose_or_main_toast(
                                            "compose-att-to-inline",
                                            ToastKind::Success,
                                            msg,
                                            None,
                                            cx,
                                        );
                                    }
                                    Err(msg) => {
                                        app.push_compose_or_main_toast(
                                            "compose-inline-img-error",
                                            ToastKind::Warning,
                                            msg,
                                            None,
                                            cx,
                                        );
                                    }
                                }
                            }
                            Err(msg) => {
                                app.push_compose_or_main_toast(
                                    "compose-att-to-inline-err",
                                    ToastKind::Warning,
                                    msg,
                                    None,
                                    cx,
                                );
                            }
                        }
                        cx.notify();
                    });
                });
            });
        })
        .detach();
    }

    /// 切换 OpenPGP 签名/加密控制行的展开态（无密钥时默认折叠，点击发件人行右侧图标切换）。
    pub(crate) fn toggle_compose_pgp_expanded(&mut self, cx: &mut Context<Self>) {
        self.compose_session.compose_pgp_expanded = !self.compose_session.compose_pgp_expanded;
        cx.notify();
    }

    /// 打开或关闭内联图片的灯箱预览，同步更新 WebView2 遮挡让位态。
    pub(crate) fn set_compose_inline_image_preview(
        &mut self,
        id: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let next = id.filter(|target| {
            self.compose_session
                .inline_images
                .iter()
                .any(|img| img.id == *target)
        });
        if self.compose_session.inline_image_preview_id != next {
            self.compose_session.inline_image_preview_id = next;
            self.sync_reader_popup_occlusion();
            cx.notify();
        }
    }

    /// 切换指定收件人字段的快捷通讯录选人弹层。
    pub(crate) fn toggle_compose_contact_picker(
        &mut self,
        field: ComposeAddressField,
        cx: &mut Context<Self>,
    ) {
        if self.compose_session.compose_contact_picker_field == Some(field) {
            self.compose_session.compose_contact_picker_field = None;
        } else {
            self.compose_session.compose_contact_picker_field = Some(field);
            self.ensure_contacts_loaded();
            self.clear_compose_autocomplete();
        }
        cx.notify();
    }

    /// 在快捷通讯录选人弹层中切换某联系人邮箱的选中状态（增删对应收件人胶囊）。
    pub(crate) fn toggle_compose_contact_picker_email(
        &mut self,
        field: ComposeAddressField,
        contact: &KnownContact,
        cx: &mut Context<Self>,
    ) {
        if !toggle_recipient_pill_for_contact(self.compose_pills_mut(field), contact) {
            return;
        }
        self.compose_session.compose_pill_resume = self
            .compose_session
            .compose_pill_resume
            .filter(|(f, _)| *f != field);
        self.compose_field_errors.clear_address_field(field);
        self.schedule_draft_autosave(cx);
        cx.notify();
    }
}

/// 校验写信插链地址：仅允许无空白的 `http://`、`https://`、`mailto:` 协议。
pub(crate) fn validate_compose_link_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if (lower.starts_with("http://") && trimmed.len() > 7)
        || (lower.starts_with("https://") && trimmed.len() > 8)
        || (lower.starts_with("mailto:") && trimmed.len() > 7)
    {
        return Some(trimmed.to_string());
    }
    None
}

/// 在指定收件人胶囊列表中切换联系人：若已含该邮箱（忽略大小写）则移除对应胶囊，
/// 否则按 `format_identity(&contact.name, &contact.email)` 构造胶囊并追加。
/// 空邮箱或无法解析的输入返回 `false` 且不修改列表。
pub(crate) fn toggle_recipient_pill_for_contact(
    pills: &mut Vec<RecipientPill>,
    contact: &KnownContact,
) -> bool {
    let email = contact.email.trim();
    if email.is_empty() {
        return false;
    }
    let before = pills.len();
    pills.retain(|p| !p.address.eq_ignore_ascii_case(email));
    if pills.len() != before {
        return true;
    }
    let raw = format_identity(&contact.name, email);
    let Some(pill) = RecipientPill::parse(&raw) else {
        return false;
    };
    pills.push(pill);
    true
}

pub(crate) const MAX_COMPOSE_INLINE_IMAGE_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn safe_inline_image_mime(mime: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

pub(crate) fn inline_image_mime_from_ext(ext: &str) -> Option<&'static str> {
    match ext
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

pub(crate) fn inline_image_ext_from_mime(mime: &str) -> &'static str {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    }
}

pub(crate) fn format_inline_image_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) fn sanitize_inline_image_alt(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !matches!(c, '[' | ']' | '(' | ')' | '\r' | '\n'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "图片".to_string()
    } else {
        trimmed.to_string()
    }
}

fn escape_html_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn format_inline_image_placeholder(format: ComposeFormat, id: u32, alt: &str) -> String {
    if format == ComposeFormat::Html {
        let escaped_alt = escape_html_attr(alt);
        format!("<img src=\"kitemail-inline://{id}\" alt=\"{escaped_alt}\">")
    } else {
        format!("![{alt}](kitemail-inline://{id})")
    }
}

pub(crate) fn push_compose_inline_image_for_format(
    images: &mut Vec<ComposeInlineImage>,
    next_id: &mut u32,
    filename: String,
    alt: String,
    mime: &str,
    bytes: Vec<u8>,
    format: ComposeFormat,
) -> Result<(u32, String), &'static str> {
    let Some(mime) = safe_inline_image_mime(mime) else {
        return Err("仅支持 PNG、JPEG、WebP 或 GIF 内联图片");
    };
    if bytes.is_empty() {
        return Err("图片数据为空，无法插入");
    }
    if bytes.len() > MAX_COMPOSE_INLINE_IMAGE_BYTES {
        return Err("图片超过 8 MB 上限，无法作为内联图片插入");
    }
    let id = (*next_id).max(1);
    *next_id = id.saturating_add(1);
    let alt = sanitize_inline_image_alt(&alt);
    images.push(ComposeInlineImage {
        id,
        filename,
        mime: mime.to_string(),
        bytes,
    });
    Ok((id, format_inline_image_placeholder(format, id, &alt)))
}

#[cfg(test)]
pub(crate) fn push_compose_inline_image(
    images: &mut Vec<ComposeInlineImage>,
    next_id: &mut u32,
    filename: String,
    alt: String,
    mime: &str,
    bytes: Vec<u8>,
) -> Result<(u32, String), &'static str> {
    push_compose_inline_image_for_format(
        images,
        next_id,
        filename,
        alt,
        mime,
        bytes,
        ComposeFormat::Markdown,
    )
}

fn find_img_tag_end_quote_aware(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn is_img_open_tag(tag_inner: &str) -> bool {
    let bytes = tag_inner.as_bytes();
    if bytes.len() < 3 || !bytes[..3].eq_ignore_ascii_case(b"img") {
        return false;
    }
    match bytes.get(3) {
        None => true,
        Some(b) => b.is_ascii_whitespace() || *b == b'/',
    }
}

/// 在 `<img ...>` 的 `tag_inner` 中查找指定属性（忽略大小写）值的字节范围（不含引号）。
fn find_html_attr_value_span(tag_inner: &str, attr_name: &str) -> Option<(usize, usize)> {
    let bytes = tag_inner.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    // 跳过标签名（例如 `img`）。
    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
        i += 1;
    }
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name_end = i;
        if name_start == name_end {
            i += 1;
            continue;
        }
        let name = &tag_inner[name_start..name_end];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let (val_start, val_end, next_i) = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let vs = i + 1;
            let mut j = vs;
            while j < len && bytes[j] != quote {
                j += 1;
            }
            if j >= len {
                return None;
            }
            (vs, j, j + 1)
        } else {
            let vs = i;
            let mut j = vs;
            while j < len && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                j += 1;
            }
            // 无引号属性结尾的 `/>` 不属于属性值的一部分。
            let ve = if j > vs && bytes[j - 1] == b'/' {
                j - 1
            } else {
                j
            };
            (vs, ve, j)
        };
        if name.eq_ignore_ascii_case(attr_name) {
            return Some((val_start, val_end));
        }
        i = next_i;
    }
    None
}

fn strip_html_inline_image_tags(body: &str, id: u32) -> String {
    let target = format!("kitemail-inline://{id}");
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut cursor = 0usize;
    while cursor < body.len() {
        let Some(rel_lt) = body[cursor..].find('<') else {
            out.push_str(&body[cursor..]);
            break;
        };
        let tag_start = cursor + rel_lt;
        out.push_str(&body[cursor..tag_start]);
        let Some(tag_end) = find_img_tag_end_quote_aware(bytes, tag_start + 1) else {
            out.push_str(&body[tag_start..]);
            break;
        };
        let inner = &body[tag_start + 1..tag_end];
        if is_img_open_tag(inner) {
            if let Some((vs, ve)) = find_html_attr_value_span(inner, "src") {
                if inner[vs..ve].trim().eq_ignore_ascii_case(&target) {
                    cursor = tag_end + 1;
                    continue;
                }
            }
        }
        out.push_str(&body[tag_start..=tag_end]);
        cursor = tag_end + 1;
    }
    out
}

/// 删除正文中精确匹配 `id` 的 Markdown 占位符（`![...](kitemail-inline://{id})`）
/// 与 HTML `<img ... src="kitemail-inline://{id}">` 标签（不影响其他 ID，如 `1` 不会误删 `10`）。
pub(crate) fn strip_inline_image_placeholders(body: &str, id: u32) -> String {
    let needle = format!("](kitemail-inline://{id})");
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(mid_pos) = rest.find(&needle) {
        let before = &rest[..mid_pos];
        if let Some(open_pos) = before.rfind("![") {
            let alt = &before[open_pos + 2..];
            if !alt.contains('\n') && !alt.contains(']') {
                out.push_str(&before[..open_pos]);
                rest = &rest[mid_pos + needle.len()..];
                continue;
            }
        }
        let end = mid_pos + needle.len();
        out.push_str(&rest[..end]);
        rest = &rest[end..];
    }
    out.push_str(rest);
    strip_html_inline_image_tags(&out, id)
}

/// 保存本地草稿前把内存中的 `kitemail-inline://{id}` 占位符物化为 `data:` URI，
/// 避免关闭/重开草稿后内联图片字节丢失变成死链。
#[cfg(test)]
pub(crate) fn materialize_inline_images_for_draft(
    body: &str,
    format: ComposeFormat,
    images: &[ComposeInlineImage],
) -> String {
    if images.is_empty() {
        return body.to_string();
    }
    if format == ComposeFormat::Html {
        return resolve_inline_images_in_html(body, images);
    }
    const PREFIX: &str = "](kitemail-inline://";
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(mid_pos) = rest.find(PREFIX) {
        let before = &rest[..mid_pos];
        let after_prefix = &rest[mid_pos + PREFIX.len()..];
        let Some(close_rel) = after_prefix.find(')') else {
            out.push_str(rest);
            return out;
        };
        let raw_id = after_prefix[..close_rel].trim();
        let after_close = &after_prefix[close_rel + 1..];
        let valid_md_image = before.rfind("![").is_some_and(|open| {
            !before[open + 2..].contains('\n') && !before[open + 2..].contains(']')
        });
        if valid_md_image {
            if let Ok(id) = raw_id.parse::<u32>() {
                if let Some(img) = images.iter().find(|img| img.id == id) {
                    if let Some(data_uri) =
                        kitemail_mail_core::inline::encode_inline_data_uri(&img.mime, &img.bytes)
                    {
                        out.push_str(before);
                        out.push_str("](");
                        out.push_str(&data_uri);
                        out.push(')');
                        rest = after_close;
                        continue;
                    }
                }
            }
        }
        let end = mid_pos + PREFIX.len() + close_rel + 1;
        out.push_str(&rest[..end]);
        rest = after_close;
    }
    out.push_str(rest);
    out
}

/// 打开 HTML 正文时把内联 `data:` 图片抽出到内存 `inline_images` 并改为 `kitemail-inline://{id}`。
pub(crate) fn hydrate_inline_images_from_html(
    html: &str,
) -> (String, Vec<ComposeInlineImage>, u32) {
    hydrate_inline_images_from_draft(html, ComposeFormat::Html)
}

/// 打开本地草稿时把正文里的安全位图 `data:` URI 还原为内存 `inline_images` 与
/// `kitemail-inline://{id}` 占位符，避免编辑区充满超长 base64 文本。
pub(crate) fn hydrate_inline_images_from_draft(
    body: &str,
    format: ComposeFormat,
) -> (String, Vec<ComposeInlineImage>, u32) {
    if format == ComposeFormat::Plain {
        return (body.to_string(), Vec::new(), 1);
    }
    let mut images: Vec<ComposeInlineImage> = Vec::new();
    let mut next_id: u32 = 1;
    let mut push_decoded = |mime: &'static str, bytes: Vec<u8>| -> u32 {
        let id = next_id;
        next_id = id.saturating_add(1);
        let ext = inline_image_ext_from_mime(mime);
        images.push(ComposeInlineImage {
            id,
            filename: format!("内联图片-{id}.{ext}"),
            mime: mime.to_string(),
            bytes,
        });
        id
    };

    if format == ComposeFormat::Html {
        let bytes = body.as_bytes();
        let mut out = String::with_capacity(body.len());
        let mut cursor = 0usize;
        while cursor < body.len() {
            let Some(rel_lt) = body[cursor..].find('<') else {
                out.push_str(&body[cursor..]);
                break;
            };
            let tag_start = cursor + rel_lt;
            out.push_str(&body[cursor..tag_start]);
            let Some(tag_end) = find_img_tag_end_quote_aware(bytes, tag_start + 1) else {
                out.push_str(&body[tag_start..]);
                break;
            };
            let inner = &body[tag_start + 1..tag_end];
            if is_img_open_tag(inner) {
                if let Some((vs, ve)) = find_html_attr_value_span(inner, "src") {
                    let src_val = inner[vs..ve].trim();
                    if let Some((mime, data)) =
                        kitemail_mail_core::inline::decode_inline_data_uri(src_val)
                    {
                        let id = push_decoded(mime, data);
                        out.push('<');
                        out.push_str(&inner[..vs]);
                        out.push_str(&format!("kitemail-inline://{id}"));
                        out.push_str(&inner[ve..]);
                        out.push('>');
                        cursor = tag_end + 1;
                        continue;
                    }
                }
            }
            out.push_str(&body[tag_start..=tag_end]);
            cursor = tag_end + 1;
        }
        return (out, images, next_id);
    }

    const PREFIX: &str = "](data:";
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(mid_pos) = rest.find(PREFIX) {
        let before = &rest[..mid_pos];
        let uri_start = mid_pos + 2; // 指向 `data:`
        let after_marker = &rest[uri_start..];
        let Some(close_rel) = after_marker.find(')') else {
            out.push_str(rest);
            return (out, images, next_id);
        };
        let raw_uri = &after_marker[..close_rel];
        let after_close = &after_marker[close_rel + 1..];
        let valid_md_image = before.rfind("![").is_some_and(|open| {
            !before[open + 2..].contains('\n') && !before[open + 2..].contains(']')
        });
        if valid_md_image {
            if let Some((mime, data)) =
                kitemail_mail_core::inline::decode_inline_data_uri(raw_uri.trim())
            {
                let id = push_decoded(mime, data);
                out.push_str(before);
                out.push_str(&format!("](kitemail-inline://{id})"));
                rest = after_close;
                continue;
            }
        }
        out.push_str(&rest[..uri_start + close_rel + 1]);
        rest = after_close;
    }
    out.push_str(rest);
    (out, images, next_id)
}

/// 校验 PNG 魔数并按 chunk 结构裁剪到 `IEND` 结束位置（去除 Windows 剪贴板 `GlobalSize` 的尾随填充字节）。
#[cfg(test)]
pub(crate) fn trim_valid_png_bytes(raw: &[u8]) -> Option<Vec<u8>> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if raw.len() < PNG_SIG.len() || &raw[..PNG_SIG.len()] != PNG_SIG {
        return None;
    }
    let mut offset = PNG_SIG.len();
    while offset + 12 <= raw.len() {
        let data_len = u32::from_be_bytes([
            raw[offset],
            raw[offset + 1],
            raw[offset + 2],
            raw[offset + 3],
        ]) as usize;
        let chunk_type = &raw[offset + 4..offset + 8];
        let chunk_end = offset.checked_add(12)?.checked_add(data_len)?;
        if chunk_end > raw.len() {
            return None;
        }
        if chunk_type == b"IEND" {
            return Some(raw[..chunk_end].to_vec());
        }
        offset = chunk_end;
    }
    None
}

/// 将 `gpui_kit::ImageFormat` 映射为 `compose_clipboard` 支持的 MIME 字符串。
pub(crate) fn classify_clipboard_image_format(
    format: gpui_kit::ImageFormat,
) -> Option<&'static str> {
    match format {
        gpui_kit::ImageFormat::Png => Some("image/png"),
        gpui_kit::ImageFormat::Jpeg => Some("image/jpeg"),
        gpui_kit::ImageFormat::Gif => Some("image/gif"),
        gpui_kit::ImageFormat::Webp => Some("image/webp"),
        gpui_kit::ImageFormat::Bmp => Some("image/bmp"),
        _ => None,
    }
}

/// 选中单行非空文字并粘贴单个 `http://`/`https://` URL 时生成 `[selected](url)` 链接。
#[cfg(test)]
pub(crate) fn build_markdown_link_paste(
    format: ComposeFormat,
    selected: &str,
    clipboard_text: &str,
) -> Option<String> {
    if !format.has_format_toolbar() {
        return None;
    }
    if selected.trim().is_empty() || selected.contains('\n') || selected.contains('\r') {
        return None;
    }
    let url = crate::compose_clipboard::extract_single_http_url(clipboard_text)?;
    Some(format!("[{selected}]({url})"))
}

/// 为内联图片转普通附件生成净化后的临时目录路径：`{temp_root}/kitemail-compose-att/{session_gen}-{id}-{sanitized}`。
pub(crate) fn build_inline_image_temp_attachment_path(
    temp_root: &std::path::Path,
    session_gen: u64,
    id: u32,
    filename: &str,
) -> std::path::PathBuf {
    let safe = sanitize_filename(filename);
    temp_root
        .join("kitemail-compose-att")
        .join(format!("{session_gen}-{id}-{safe}"))
}

/// 若规范化发生转码导致 MIME 变化，则同步替换文件扩展名；否则保留原文件名。
pub(crate) fn resolve_normalized_inline_filename(
    original_filename: &str,
    alt: &str,
    orig_mime: &str,
    normalized_mime: &str,
    normalized_ext: &str,
) -> String {
    if orig_mime.eq_ignore_ascii_case(normalized_mime) {
        original_filename.to_string()
    } else {
        let stem = alt.trim();
        let base = if stem.is_empty() { "image" } else { stem };
        format!("{base}.{normalized_ext}")
    }
}

fn format_skipped_dirs_notice(skipped_dirs: usize) -> String {
    match crate::i18n::current_locale() {
        crate::i18n::UiLocale::ZhCn => {
            format!("已跳过 {skipped_dirs} 个文件夹（暂不支持直接粘贴文件夹）")
        }
        crate::i18n::UiLocale::EnUs => {
            format!("Skipped {skipped_dirs} folder(s) (folders cannot be pasted directly)")
        }
    }
}

fn clipboard_image_error_message(
    err: &crate::compose_clipboard::ClipboardImageError,
) -> &'static str {
    use crate::compose_clipboard::ClipboardImageError;
    match err {
        ClipboardImageError::Empty => {
            crate::i18n::tr("粘贴的图片数据为空，无法插入", "Clipboard image data is empty")
        }
        ClipboardImageError::TooLarge => crate::i18n::tr(
            "粘贴的图片超过 8 MB 上限，无法作为内联图片插入",
            "Image exceeds the 8 MB inline image limit",
        ),
        ClipboardImageError::UnsupportedFormat => crate::i18n::tr(
            "剪贴板图片格式不受支持，请改用工具栏「插入图片」选择 PNG/JPEG/WebP/GIF 文件",
            "Unsupported clipboard image format. Please use Insert Image with PNG/JPEG/WebP/GIF files.",
        ),
        ClipboardImageError::DecodeFailed(_) => crate::i18n::tr(
            "图片解码失败，无法作为内联图片插入",
            "Failed to decode image data",
        ),
    }
}

/// 调用 `kitemail_mail_core::inline::resolve_inline_placeholders` 将 HTML 里的占位符替换为 `data:` URI。
pub(crate) fn resolve_inline_images_in_html(html: &str, images: &[ComposeInlineImage]) -> String {
    kitemail_mail_core::inline::resolve_inline_placeholders(html, |raw_id| {
        let id = raw_id.parse::<u32>().ok()?;
        let img = images.iter().find(|img| img.id == id)?;
        Some((img.mime.as_str(), img.bytes.as_slice()))
    })
}
