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
            inline_images_summary: self
                .compose_session
                .inline_images
                .iter()
                .map(|img| (img.id, img.filename.clone(), img.bytes.len()))
                .collect(),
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

    pub(in crate::app) fn clear_compose_inline_images(&mut self) {
        self.compose_session.inline_images.clear();
        self.compose_session.next_inline_image_id = 1;
    }

    /// 尝试把剪贴板中的图片作为内联图片插入写信正文光标处。
    ///
    /// 返回 `true` 表示已拦截本次 `Ctrl+V`（成功插入，或剪贴板仅有不受支持/超限图片）；
    /// 返回 `false` 表示剪贴板无图片，不拦截原生文本粘贴。
    pub(crate) fn paste_clipboard_image_into_compose(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.compose_format == ComposeFormat::Plain {
            return false;
        }
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };
        let has_text = item
            .entries()
            .iter()
            .any(|e| matches!(e, gpui_kit::ClipboardEntry::String(_)));
        let Some(image) = item.entries().iter().find_map(|e| match e {
            gpui_kit::ClipboardEntry::Image(img) => Some(img),
            _ => None,
        }) else {
            return false;
        };

        let (mime, bytes) = match image.format {
            gpui_kit::ImageFormat::Png => ("image/png", image.bytes().to_vec()),
            gpui_kit::ImageFormat::Jpeg => ("image/jpeg", image.bytes().to_vec()),
            gpui_kit::ImageFormat::Gif => ("image/gif", image.bytes().to_vec()),
            gpui_kit::ImageFormat::Webp => ("image/webp", image.bytes().to_vec()),
            gpui_kit::ImageFormat::Bmp => {
                #[cfg(windows)]
                {
                    match read_windows_clipboard_png() {
                        ClipboardPngRead::Ok(png) => ("image/png", png),
                        ClipboardPngRead::TooLarge => {
                            self.push_compose_or_main_toast(
                                "compose-inline-img-too-large",
                                ToastKind::Warning,
                                "粘贴的图片超过 8 MB 上限，无法作为内联图片插入",
                                None,
                                cx,
                            );
                            cx.notify();
                            return true;
                        }
                        ClipboardPngRead::NotFound => {
                            if has_text {
                                return false;
                            }
                            self.push_compose_or_main_toast(
                                "compose-inline-img-unsupported",
                                ToastKind::Warning,
                                "剪贴板图片格式不受支持，请改用工具栏「插入图片」选择 PNG/JPEG/WebP/GIF 文件",
                                None,
                                cx,
                            );
                            cx.notify();
                            return true;
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    if has_text {
                        return false;
                    }
                    self.push_compose_or_main_toast(
                        "compose-inline-img-unsupported",
                        ToastKind::Warning,
                        "剪贴板图片格式不受支持，请改用工具栏「插入图片」选择 PNG/JPEG/WebP/GIF 文件",
                        None,
                        cx,
                    );
                    cx.notify();
                    return true;
                }
            }
            _ => {
                if has_text {
                    return false;
                }
                self.push_compose_or_main_toast(
                    "compose-inline-img-unsupported",
                    ToastKind::Warning,
                    "剪贴板图片格式不受支持，请改用工具栏「插入图片」选择 PNG/JPEG/WebP/GIF 文件",
                    None,
                    cx,
                );
                cx.notify();
                return true;
            }
        };

        let next_id = self.compose_session.next_inline_image_id.max(1);
        let ext = inline_image_ext_from_mime(mime);
        let filename = format!("截图-{next_id}.{ext}");
        let alt = format!("截图-{next_id}");
        match push_compose_inline_image(
            &mut self.compose_session.inline_images,
            &mut self.compose_session.next_inline_image_id,
            filename,
            alt,
            mime,
            bytes,
        ) {
            Ok((_id, placeholder)) => {
                self.compose_body.update(cx, |state, cx| {
                    state.replace(placeholder, window, cx);
                });
                self.schedule_draft_autosave(cx);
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

    /// 打开文件选择器，插入本地 PNG/JPEG/WebP/GIF 内联图片到正文光标处。
    pub(crate) fn pick_inline_image(&mut self, cx: &mut Context<Self>) {
        if self.file_dialog_open || !self.compose_format.has_format_toolbar() {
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
                    if meta.len() > MAX_COMPOSE_INLINE_IMAGE_BYTES as u64 {
                        return Some(Err(
                            "所选图片超过 8 MB 上限，请改用「附件」或压缩后重试".to_string()
                        ));
                    }
                    let bytes = match std::fs::read(&path) {
                        Ok(b) => b,
                        Err(err) => return Some(Err(format!("读取图片失败：{err}"))),
                    };
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("image")
                        .to_string();
                    let alt = path
                        .file_stem()
                        .and_then(|n| n.to_str())
                        .unwrap_or("图片")
                        .to_string();
                    Some(Ok((filename, alt, mime, bytes)))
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
                            Ok((filename, alt, mime, bytes)) => {
                                match push_compose_inline_image(
                                    &mut app.compose_session.inline_images,
                                    &mut app.compose_session.next_inline_image_id,
                                    filename,
                                    alt,
                                    mime,
                                    bytes,
                                ) {
                                    Ok((_id, placeholder)) => {
                                        app.compose_body.update(cx, |state, cx| {
                                            state.replace(placeholder, window, cx);
                                        });
                                        app.schedule_draft_autosave(cx);
                                        app.compose_body.focus_handle(cx).focus(window, cx);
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
        let current = self.compose_body.read(cx).value().to_string();
        let next = strip_inline_image_placeholders(&current, id);
        if next != current {
            self.compose_body
                .update(cx, |state, cx| state.replace_all(next, window, cx));
        }
        self.schedule_draft_autosave(cx);
        cx.notify();
    }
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

pub(crate) fn push_compose_inline_image(
    images: &mut Vec<ComposeInlineImage>,
    next_id: &mut u32,
    filename: String,
    alt: String,
    mime: &str,
    bytes: Vec<u8>,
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
    Ok((id, format!("![{alt}](kitemail-inline://{id})")))
}

/// 删除正文中精确匹配 `id` 的 `![...](kitemail-inline://{id})` 占位符（不影响其他 ID，如 `1` 不会误删 `10`）。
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
    out
}

/// 调用 `kitemail_mail_core::inline::resolve_inline_placeholders` 将 HTML 里的占位符替换为 `data:` URI。
pub(crate) fn resolve_inline_images_in_html(html: &str, images: &[ComposeInlineImage]) -> String {
    kitemail_mail_core::inline::resolve_inline_placeholders(html, |raw_id| {
        let id = raw_id.parse::<u32>().ok()?;
        let img = images.iter().find(|img| img.id == id)?;
        Some((img.mime.as_str(), img.bytes.as_slice()))
    })
}

#[cfg(windows)]
enum ClipboardPngRead {
    Ok(Vec<u8>),
    TooLarge,
    NotFound,
}

#[cfg(windows)]
fn read_windows_clipboard_png() -> ClipboardPngRead {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    let png_format = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
    if png_format == 0 {
        return ClipboardPngRead::NotFound;
    }
    if unsafe { IsClipboardFormatAvailable(png_format) }.is_err() {
        return ClipboardPngRead::NotFound;
    }
    if unsafe { OpenClipboard(None) }.is_err() {
        return ClipboardPngRead::NotFound;
    }
    let _guard = ClipboardGuard;
    let Ok(handle) = (unsafe { GetClipboardData(png_format) }) else {
        return ClipboardPngRead::NotFound;
    };
    let hglobal = HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(hglobal) };
    if size == 0 {
        return ClipboardPngRead::NotFound;
    }
    if size > MAX_COMPOSE_INLINE_IMAGE_BYTES {
        return ClipboardPngRead::TooLarge;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return ClipboardPngRead::NotFound;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) }.to_vec();
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    ClipboardPngRead::Ok(bytes)
}
