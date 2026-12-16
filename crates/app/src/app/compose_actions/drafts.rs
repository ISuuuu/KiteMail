use crate::app::*;

use super::identity::resolve_new_compose_account_id;

impl HylkiApp {
    // ---- WP-10-5：写信模板（Save as Template） ----

    /// 把模板内容填回写信器：收件人、主题、正文、正文格式与附件一并恢复。
    pub(crate) fn apply_compose_template(
        &mut self,
        template: &MailTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_recipient_field_text(ComposeAddressField::To, &template.to_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Cc, &template.cc_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Bcc, &template.bcc_addr, window, cx);
        if !template.cc_addr.is_empty() || !template.bcc_addr.is_empty() {
            self.compose_show_cc_bcc = true;
        }
        self.compose_subject.update(cx, |s, cx| {
            s.set_value(template.subject.clone(), window, cx)
        });
        // 正文按模板记录里的格式打开，避免把 Markdown 源当成纯文本发出去。
        self.compose_format = ComposeFormat::from_str_lossy(&template.body_format);
        self.compose_quoted_html = None;
        self.compose_preview = false;
        self.compose_body.update(cx, |s, cx| {
            s.set_value(template.body_text.clone(), window, cx)
        });
        // 附件按路径去重合并，已在信里的不重复添加。
        for path in &template.attachment_paths {
            if !self.compose_attachments.contains(path) {
                self.compose_attachments.push(path.clone());
            }
        }
        self.cancel_draft_autosave();
        self.compose_template_save_open = false;
        self.compose_template_error = None;
        self.compose_field_errors.clear();
        self.push_compose_or_main_toast(
            "compose-template",
            ToastKind::Success,
            format!("已套用模板「{}」", template.name),
            None,
            cx,
        );
        cx.notify();
    }

    /// 展开「存为模板」的名称输入行，默认用当前主题当名称。
    pub(crate) fn begin_save_compose_template(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let subject = self.compose_subject.read(cx).value().trim().to_string();
        let name = if subject.is_empty() {
            "未命名模板".to_string()
        } else {
            subject
        };
        self.compose_template_save_open = true;
        self.compose_template_error = None;
        self.compose_template_name
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.compose_template_name
            .focus_handle(cx)
            .focus(window, cx);
        cx.notify();
    }

    /// 把当前写信内容存成一条新模板。
    pub(crate) fn confirm_save_compose_template(&mut self, cx: &mut Context<Self>) {
        let name = self
            .compose_template_name
            .read(cx)
            .value()
            .trim()
            .to_string();
        if name.is_empty() {
            self.compose_template_error = Some(SharedString::from("请填写模板名称"));
            cx.notify();
            return;
        }
        let template = MailTemplate {
            id: 0,
            name,
            to_addr: self.compose_field_text(ComposeAddressField::To, cx),
            cc_addr: self.compose_field_text(ComposeAddressField::Cc, cx),
            bcc_addr: self.compose_field_text(ComposeAddressField::Bcc, cx),
            subject: self.compose_subject.read(cx).value().to_string(),
            body_text: self.compose_body.read(cx).value().to_string(),
            body_format: self.compose_format.as_str().to_string(),
            attachment_paths: self.compose_attachments.clone(),
            created_at: chrono::Local::now().timestamp(),
        };
        if self.demo_mode {
            self.compose_template_save_open = false;
            self.compose_template_error = None;
            self.push_compose_or_main_toast(
                "compose-template",
                ToastKind::Info,
                format!("演示模式：已模拟保存模板「{}」", template.name),
                None,
                cx,
            );
            cx.notify();
            return;
        }
        let result = self
            .worker
            .as_ref()
            .ok_or_else(|| "邮件后台线程不可用".to_string())
            .and_then(|w| w.send_checked(MailRequest::SaveTemplate { template }));
        match result {
            Ok(()) => {
                self.compose_template_save_open = false;
                self.compose_template_error = None;
                self.push_compose_or_main_toast(
                    "compose-template",
                    ToastKind::Success,
                    "模板已保存",
                    None,
                    cx,
                );
            }
            Err(message) => {
                self.compose_template_error = Some(SharedString::from(message));
            }
        }
        cx.notify();
    }

    /// 收起「存为模板」的名称输入行。
    pub(crate) fn cancel_save_compose_template(&mut self, cx: &mut Context<Self>) {
        self.compose_template_save_open = false;
        self.compose_template_error = None;
        cx.notify();
    }

    /// 删除一条模板（下拉里每项的「删除」）。
    pub(crate) fn delete_compose_template(&mut self, template_id: u32, cx: &mut Context<Self>) {
        self.templates.retain(|t| t.id != template_id);
        if self.demo_mode {
            cx.notify();
            return;
        }
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_checked(MailRequest::DeleteTemplate { template_id });
        }
        cx.notify();
    }

    // ---- WP-10-4：内联上下分屏回复与独立写信窗口 ----

    pub(crate) fn has_active_compose(&self) -> bool {
        compose_session_active(self.right_mode, self.compose_detached)
    }

    pub(in crate::app) fn begin_compose_session(&mut self, split: bool, cx: &mut Context<Self>) {
        self.compose_session.compose_session_generation += 1;
        self.compose_cloud_busy = 0;
        self.compose_preview = false;
        self.compose_session.pgp_sign_override = None;
        self.compose_session.pgp_encrypt_override = None;
        if self.compose_detached {
            self.close_compose_window(cx);
        }
        self.compose_detached = false;
        // 定时发送 / 存模板都是「这一次写信」的一次性动作，新会话重新收起。
        self.compose_schedule_open = false;
        self.compose_schedule_error = None;
        self.compose_template_save_open = false;
        self.compose_session.compose_split = should_use_compose_split(
            split,
            self.prefs.reply_inline,
            self.selected_message.is_some(),
        );
        if self.compose_session.compose_split_height < COMPOSE_SPLIT_MIN_HEIGHT {
            self.compose_session.compose_split_height = COMPOSE_SPLIT_DEFAULT_HEIGHT;
        }
    }

    /// 内联分屏把手移动：写信面板贴顶，高度 = 指针 y − 分屏容器顶；
    /// 下方阅读器保底 [`COMPOSE_SPLIT_READER_MIN_HEIGHT`]。
    pub(in crate::app) fn on_compose_split_drag_move(
        &mut self,
        event: &DragMoveEvent<ComposeSplitDrag>,
        cx: &mut Context<Self>,
    ) {
        let pointer_y = event.event.position.y.as_f32();
        let container_top = event.bounds.top().as_f32();
        let container_height = event.bounds.size.height.as_f32();
        let max =
            (container_height - COMPOSE_SPLIT_READER_MIN_HEIGHT).max(COMPOSE_SPLIT_MIN_HEIGHT);
        let next = (pointer_y - container_top).clamp(COMPOSE_SPLIT_MIN_HEIGHT, max);
        if (next - self.compose_session.compose_split_height).abs() < 0.01 {
            return;
        }
        self.compose_session.compose_split_height = next;
        cx.notify();
    }

    /// 把当前写信会话弹出为独立窗口（写信栏右上角 `↗`）。
    ///
    /// 独立窗口直接渲染同一份 [`HylkiApp`] 写信状态（对齐设置窗口的做法），
    /// 所以草稿自动保存、发送、附件等逻辑无需复制；主窗口同时回到阅读器。
    pub(crate) fn pop_out_compose(&mut self, cx: &mut Context<Self>) {
        if self.app_locked {
            return;
        }
        if self.compose_detached {
            if let Some(handle) = self.compose_window {
                let app_entity = cx.entity();
                cx.defer(move |cx| {
                    if app_entity.read(cx).app_locked {
                        return;
                    }
                    let _ = handle.update(cx, |_, window, _| window.activate_window());
                });
            }
            return;
        }
        self.close_compose_window(cx);
        self.compose_detached = true;
        self.compose_session.compose_split = false;
        // 独立窗口写信时，主窗口保持在阅读模式，不展示回信页面。
        self.right_mode = RightPaneMode::Reader;

        let subject = self.compose_subject.read(cx).value().to_string();
        let title = if subject.trim().is_empty() {
            "写邮件".to_string()
        } else {
            subject
        };
        let generation = self.compose_session.compose_session_generation;
        let app_entity = cx.entity();
        let centered = Bounds::centered(None, size(px(780.0), px(700.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(centered)),
            titlebar: Some(TitlebarOptions {
                title: Some(title.clone().into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            ..Default::default()
        };
        // 独立窗口首帧渲染会借用主窗口实体，等当前更新释放实体借用后再打开，避免重入 panic。
        let app_entity_for_new = app_entity.clone();
        cx.defer(move |cx| {
            let still_valid = app_entity.update(cx, |app, cx| {
                if app.app_locked {
                    if app.compose_session.compose_session_generation == generation
                        && app.compose_detached
                        && app.compose_window.is_none()
                    {
                        app.compose_detached = false;
                        app.right_mode = RightPaneMode::Compose;
                        cx.notify();
                    }
                    return false;
                }
                app.compose_session.compose_session_generation == generation && app.compose_detached
            });
            if !still_valid {
                return;
            }
            let opened = gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title(&title);
                cx.new(|cx| ComposeWindow::new(app_entity_for_new, window, cx))
            });
            match opened {
                Ok((handle, _entity)) => {
                    #[cfg(target_os = "windows")]
                    crate::apply_window_icon();
                    app_entity.update(cx, |app, cx| {
                        if app.app_locked {
                            app.compose_detached = false;
                            cx.defer(move |cx| {
                                let _ = handle.update(cx, |_, window, _| window.remove_window());
                            });
                            return;
                        }
                        app.compose_window = Some(handle);
                        app.compose_detached = true;
                        cx.notify();
                    });
                }
                Err(err) => {
                    app_entity.update(cx, |app, cx| {
                        app.compose_detached = false;
                        app.push_toast(
                            "popout-compose-fail",
                            ToastKind::Error,
                            format!("无法打开独立写信窗口：{err}"),
                            None,
                            cx,
                        );
                        cx.notify();
                    });
                }
            }
        });
        cx.notify();
    }

    /// 把独立窗口里的写信收回主窗口（`↙` 按钮）。
    pub(crate) fn attach_compose_back(&mut self, cx: &mut Context<Self>) {
        self.close_compose_window(cx);
        self.right_mode = RightPaneMode::Compose;
        cx.notify();
    }

    /// 结束写信会话：清掉分屏 / 独立窗口形态，回到阅读器。
    /// 发送成功、放弃、保存草稿退出三条路径共用。
    pub(in crate::app) fn finish_compose_session(&mut self, cx: &mut Context<Self>) {
        self.compose_session.compose_session_generation += 1;
        self.compose_cloud_busy = 0;
        self.compose_session.compose_split = false;
        self.compose_preview = false;
        // 离开写信会话：撤下超阈值云盘上传提示；仍在后台上传的结果因代际号
        // 变化会被丢弃，不改动后续写信内容。
        self.compose_cloud_prompt = None;
        // 审计第 19 项：写信端翻译预览同样随会话结束撤下；仍在途的翻译回包
        // 因代际号变化会被丢弃。
        self.compose_translation = None;
        self.compose_session.compose_translation_generation += 1;
        #[cfg(windows)]
        {
            if let Some((_, ref host)) = self.compose_preview_webview {
                host.set_visible(false);
            }
            self.compose_preview_webview = None;
            self.webview.compose_preview_webview_key = None;
        }
        self.right_mode = RightPaneMode::Reader;
        if self.compose_detached || self.compose_window.is_some() {
            self.close_compose_window(cx);
        }
        let mut occlusion_changed = false;
        for source in [
            PopupOcclusionSource::ComposeFromMenu,
            PopupOcclusionSource::ComposeFormatMenu,
            PopupOcclusionSource::ComposeTemplateMenu,
            PopupOcclusionSource::ComposeScheduleMenu,
            PopupOcclusionSource::ComposeTranslateMenu,
        ] {
            occlusion_changed |= self.webview.popup_occlusion_sources.remove(&source);
        }
        if occlusion_changed {
            self.sync_reader_popup_occlusion();
        }
    }

    /// 关掉残留的独立写信窗口（新写信会话抢占 / 发送 / 放弃 / 收回前调用）。
    pub(in crate::app) fn close_compose_window(&mut self, cx: &mut Context<Self>) {
        self.compose_detached = false;
        if let Some(handle) = self.compose_window.take() {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            });
        }
    }

    pub(crate) fn start_new_compose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.main_view = MainContentView::Mail;
        // P3：从浮层侧栏 / 窄轨发起写信时同步收起浮层。
        self.close_sidebar_peek();
        self.compose_account_id = resolve_new_compose_account_id(
            &self.accounts,
            &self.prefs.compose_default_from,
            self.current_view,
            self.selected_folder_id,
            &self.folders_by_account,
            self.selected_message.as_deref(),
            &self.current_page.items,
            &self.selected_message_ids,
        );
        self.compose_session.compose_draft_id = None;
        self.compose_session.compose_in_reply_to.clear();
        self.compose_attachments.clear();
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_quoted_html = None;
        self.compose_attachment_reminder = None;
        self.compose_session.pending_forward_msg_id = None;
        self.clear_compose_autocomplete();
        self.begin_compose_autosave_tracking();
        self.reset_compose_identity(window, cx);
        let (signature_body, signature_is_html) = self.account_signature(self.compose_account_id);
        let initial_body = append_signature_with_dashes(
            "",
            &signature_body,
            signature_is_html,
            self.prefs.signature_dashes,
            self.compose_format,
        );
        self.clear_recipient_field(ComposeAddressField::To, window, cx);
        self.clear_recipient_field(ComposeAddressField::Cc, window, cx);
        self.clear_recipient_field(ComposeAddressField::Bcc, window, cx);
        self.compose_show_cc_bcc = false;
        self.compose_subject
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.compose_body
            .update(cx, |s, cx| s.set_value(initial_body, window, cx));
        // WP-10-4：新写信没有可对照的原邮件，独占右栏。
        self.begin_compose_session(false, cx);
        self.right_mode = RightPaneMode::Compose;
        self.ensure_contacts_loaded();
        if !self.prefs.compose_inline {
            self.pop_out_compose(cx);
        }
        cx.notify();
    }

    pub(crate) fn start_compose_from_mailto(
        &mut self,
        mailto: crate::single_instance::MailtoDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_modal = ActiveModal::None;
        self.main_view = MainContentView::Mail;
        self.start_new_compose(window, cx);
        if !mailto.to.is_empty() {
            self.set_recipient_field_text(
                ComposeAddressField::To,
                &mailto.to.join(", "),
                window,
                cx,
            );
        }
        if !mailto.cc.is_empty() {
            self.set_recipient_field_text(
                ComposeAddressField::Cc,
                &mailto.cc.join(", "),
                window,
                cx,
            );
            self.compose_show_cc_bcc = true;
        }
        if !mailto.bcc.is_empty() {
            self.set_recipient_field_text(
                ComposeAddressField::Bcc,
                &mailto.bcc.join(", "),
                window,
                cx,
            );
            self.compose_show_cc_bcc = true;
        }
        if !mailto.subject.is_empty() {
            self.compose_subject
                .update(cx, |s, cx| s.set_value(mailto.subject, window, cx));
        }
        if !mailto.body.is_empty() {
            let (signature_body, signature_is_html) =
                self.account_signature(self.compose_account_id);
            let initial_body = append_signature_with_dashes(
                &mailto.body,
                &signature_body,
                signature_is_html,
                self.prefs.signature_dashes,
                self.compose_format,
            );
            self.compose_body
                .update(cx, |s, cx| s.set_value(initial_body, window, cx));
        }
        cx.notify();
    }

    // ---- F-4 写信草稿 5 秒防抖自动保存 ----

    /// 进入写信页（新写信 / 回复 / 转发 / 打开草稿）时重置自动保存跟踪。
    pub(in crate::app) fn begin_compose_autosave_tracking(&mut self) {
        self.compose_session.compose_autosave_generation += 1;
        self.compose_session.compose_autosave_dirty = false;
        self.compose_session.compose_autosave_pending = false;
        self.compose_session.compose_autosaved_new = false;
        self.compose_autosaved_at = None;
    }

    /// 离开写信流程（发送 / 取消 / 存草稿退出）时清除挂起的自动保存。
    pub(in crate::app) fn cancel_draft_autosave(&mut self) {
        self.compose_session.compose_autosave_generation += 1;
        self.compose_session.compose_autosave_dirty = false;
        self.compose_session.compose_autosave_pending = false;
    }

    /// 内容变更后重置 5 秒防抖定时器：代际号 +1 使旧定时器醒来后失效，
    /// 5 秒内无新输入才真正执行静默保存（demo 模式无本地草稿库，跳过）。
    pub(crate) fn schedule_draft_autosave(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        self.compose_session.compose_autosave_dirty = true;
        self.compose_session.compose_autosave_generation += 1;
        let generation = self.compose_session.compose_autosave_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = this.update(cx, |app, cx| {
                if app.compose_session.compose_autosave_generation == generation
                    && app.compose_session.compose_autosave_dirty
                    && app.has_active_compose()
                {
                    app.autosave_draft_now(cx);
                }
            });
        })
        .detach();
    }

    /// 立即执行一次静默草稿保存（`AutosaveLocalDraft`，不回发状态行）。
    pub(in crate::app) fn autosave_draft_now(&mut self, cx: &mut Context<Self>) {
        self.compose_session.compose_autosave_dirty = false;
        self.compose_session.compose_autosave_pending = true;
        let draft = LocalDraft {
            id: self.compose_session.compose_draft_id.unwrap_or(0),
            account_id: self.compose_account_id,
            to_addr: self.compose_field_text(ComposeAddressField::To, cx),
            cc_addr: self.compose_field_text(ComposeAddressField::Cc, cx),
            bcc_addr: self.compose_field_text(ComposeAddressField::Bcc, cx),
            subject: self.compose_subject.read(cx).value().to_string(),
            body_text: self.compose_body.read(cx).value().to_string(),
            in_reply_to: self.compose_session.compose_in_reply_to.clone(),
            from_addr: self.compose_from_addr.clone(),
            reply_to: self.compose_reply_to.read(cx).value().to_string(),
            body_format: self.compose_format.as_str().to_string(),
            attachment_paths: self.compose_attachments.clone(),
            updated_at: 0,
        };
        if let Some(ref w) = self.worker {
            w.send(MailRequest::AutosaveLocalDraft { draft });
        }
    }

    pub(crate) fn start_popout_compose_from_message(
        &mut self,
        detail: impl Into<Arc<MessageDetail>>,
        kind: PopoutReplyKind,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.app_locked {
            return false;
        }
        let detail = detail.into();
        if self.has_active_compose() && self.compose_has_unsaved_content(cx) {
            self.push_toast(
                "compose-busy",
                ToastKind::Warning,
                "当前写信尚未完成，请先发送、存草稿或取消",
                Some(ToastAction {
                    label: "回到当前草稿".into(),
                    primary: true,
                    kind: ToastActionKind::FocusActiveCompose,
                }),
                cx,
            );
            if let Some(handle) = self.compose_window {
                let entity = cx.entity();
                cx.defer(move |cx| {
                    if entity.read(cx).app_locked {
                        return;
                    }
                    let _ = handle.update(cx, |_, window, _| window.activate_window());
                });
            }
            cx.notify();
            return false;
        }
        self.unregister_popout_message_window(detail.id, None);
        let entity = cx.entity();
        let handle = self.window_handle;
        cx.defer(move |cx| {
            if entity.read(cx).app_locked {
                return;
            }
            let _ = handle.update(cx, |_, window, cx| {
                entity.update(cx, |app, cx| {
                    if app.app_locked {
                        return;
                    }
                    let ok = match kind {
                        PopoutReplyKind::Reply => app.start_reply(&detail, window, cx),
                        PopoutReplyKind::ReplyAll => app.start_reply_all(&detail, window, cx),
                        PopoutReplyKind::Forward => app.start_forward(&detail, window, cx),
                    };
                    if ok && !app.compose_detached {
                        app.pop_out_compose(cx);
                    }
                });
            });
        });
        true
    }

    pub(crate) fn start_reply(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.start_reply_with(detail, "Re:", &detail.sender, window, cx)
    }

    /// 回复全部：收件人 = 原发件人 + 原收件人（沿用现有写信状态，无新 API）。
    pub(crate) fn start_reply_all(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut to = detail.sender.clone();
        let recipients = detail.recipients.trim();
        if !recipients.is_empty() {
            to.push_str(", ");
            to.push_str(recipients);
        }
        self.start_reply_with(detail, "Re:", &to, window, cx)
    }

    /// 转发：主题加 Fwd: 前缀，正文引用原邮件，收件人留空，并自动携带原邮件已缓存附件。
    pub(crate) fn start_forward(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // WP-10-4：内联分屏时原邮件仍在眼前，回复 / 转发按钮随时可点；
        // 当前写信已有内容时先拦下，避免一次误点把正在写的正文换掉。
        if self.has_active_compose() && self.compose_has_unsaved_content(cx) {
            self.push_toast(
                "compose-busy",
                ToastKind::Warning,
                "当前写信尚未完成，请先发送、存草稿或取消",
                Some(ToastAction {
                    label: "回到当前草稿".into(),
                    primary: true,
                    kind: ToastActionKind::FocusActiveCompose,
                }),
                cx,
            );
            cx.notify();
            return false;
        }
        let forward_subject = if detail.subject.to_lowercase().starts_with("fwd:") {
            detail.subject.clone()
        } else {
            format!("Fwd: {}", detail.subject)
        };
        let quoted = format!(
            "\n\n------------------ 转发邮件 ------------------\n发件人：{}\n时间：{}\n主题：{}\n\n{}",
            detail.sender, detail.date_display, detail.subject, detail.body_text
        );
        self.compose_account_id = detail.account_id;
        self.compose_session.compose_draft_id = None;
        self.compose_session.compose_in_reply_to.clear();
        self.compose_attachments.clear();
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_attachment_reminder = None;
        self.compose_session.pending_forward_msg_id = Some(detail.id);
        self.clear_compose_autocomplete();
        self.begin_compose_autosave_tracking();
        self.reset_compose_identity(window, cx);
        self.apply_matching_recipient_alias(detail, window, cx);
        self.clear_recipient_field(ComposeAddressField::To, window, cx);
        self.clear_compose_cc_bcc(window, cx);
        self.compose_subject
            .update(cx, |s, cx| s.set_value(forward_subject, window, cx));
        let (signature_body, signature_is_html) = self.account_reply_signature(detail.account_id);
        let trailing_signature = if self.prefs.signature_above_quote {
            None
        } else {
            let block = signature::signature_for(
                self.compose_format,
                &signature_body,
                signature_is_html,
                self.prefs.signature_dashes,
            );
            (!block.is_empty()).then_some(block)
        };
        self.compose_quoted_html = detail
            .body_html
            .as_deref()
            .filter(|h| !h.trim().is_empty())
            .map(|h| ComposeQuotedHtml {
                separator: "------------------ 转发邮件 ------------------".to_string(),
                html: h.to_string(),
                is_forward: true,
                trailing_signature,
            });
        let body_with_sig = insert_signature_with_quote(
            &quoted,
            &signature_body,
            signature_is_html,
            self.prefs.signature_above_quote,
            self.prefs.signature_dashes,
            self.compose_format,
        );
        self.compose_body
            .update(cx, |s, cx| s.set_value(body_with_sig, window, cx));
        // WP-10-4：转发时原邮件留在阅读器上半部分对照（偏好可关）。
        self.begin_compose_session(true, cx);
        self.right_mode = RightPaneMode::Compose;
        self.ensure_contacts_loaded();

        if !detail.attachments.is_empty() {
            if self.demo_mode {
                let detail_id = detail.id;
                let filenames: Vec<String> = detail
                    .attachments
                    .iter()
                    .map(|a| a.filename.clone())
                    .collect();
                let generation = self.compose_session.compose_session_generation;
                cx.spawn(async move |this, cx| {
                    let paths = cx
                        .background_executor()
                        .spawn(async move {
                            let dest_dir =
                                std::env::temp_dir().join(format!("kitemail-forward-{detail_id}"));
                            let mut out = Vec::new();
                            if std::fs::create_dir_all(&dest_dir).is_ok() {
                                for filename in filenames {
                                    let path = dest_dir.join(&filename);
                                    if std::fs::write(&path, format!("Demo attachment: {filename}"))
                                        .is_ok()
                                    {
                                        out.push(path.to_string_lossy().to_string());
                                    }
                                }
                            }
                            out
                        })
                        .await;
                    let _ = this.update(cx, |app, cx| {
                        if app.compose_session.compose_session_generation != generation {
                            return;
                        }
                        for p in paths {
                            if !app.compose_attachments.contains(&p) {
                                app.compose_attachments.push(p);
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            } else if let Some(ref w) = self.worker {
                w.send(MailRequest::ExportForwardAttachments {
                    message_id: detail.id,
                });
            }
        }
        if !self.prefs.reply_inline {
            self.pop_out_compose(cx);
        } else {
            window.activate_window();
            #[cfg(windows)]
            crate::webview_host::WebViewHost::focus_host_window(window);
            self.compose_to.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
        true
    }

    /// WP-08：作为新邮件编辑（保留原主题、收件人与正文，打开新写信面板）。
    pub(crate) fn start_edit_as_new(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose_account_id = detail.account_id;
        self.compose_session.compose_draft_id = None;
        self.compose_session.compose_in_reply_to.clear();
        self.compose_attachments.clear();
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_quoted_html = None;
        self.compose_attachment_reminder = None;
        self.compose_session.pending_forward_msg_id = None;
        self.clear_compose_autocomplete();
        self.begin_compose_autosave_tracking();
        self.reset_compose_identity(window, cx);
        self.set_recipient_field_text(ComposeAddressField::To, &detail.recipients, window, cx);
        self.clear_compose_cc_bcc(window, cx);
        self.compose_subject
            .update(cx, |s, cx| s.set_value(detail.subject.clone(), window, cx));
        self.compose_body.update(cx, |s, cx| {
            s.set_value(detail.body_text.clone(), window, cx)
        });
        // WP-10-4：作为新邮件编辑同样保留原邮件对照。
        self.begin_compose_session(true, cx);
        self.right_mode = RightPaneMode::Compose;
        self.ensure_contacts_loaded();
        if !self.prefs.reply_inline {
            self.pop_out_compose(cx);
        }
        cx.notify();
    }

    /// start_reply / start_reply_all 的共用主体。
    pub(in crate::app) fn start_reply_with(
        &mut self,
        detail: &MessageDetail,
        prefix: &str,
        to: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // WP-10-4：内联分屏时原邮件仍在眼前，回复 / 转发按钮随时可点；
        // 当前写信已有内容时先拦下，避免一次误点把正在写的正文换掉。
        if self.has_active_compose() && self.compose_has_unsaved_content(cx) {
            self.push_toast(
                "compose-busy",
                ToastKind::Warning,
                "当前写信尚未完成，请先发送、存草稿或取消",
                Some(ToastAction {
                    label: "回到当前草稿".into(),
                    primary: true,
                    kind: ToastActionKind::FocusActiveCompose,
                }),
                cx,
            );
            cx.notify();
            return false;
        }
        let reply_subject = if detail
            .subject
            .to_lowercase()
            .starts_with(&prefix.to_lowercase())
        {
            detail.subject.clone()
        } else {
            format!("{} {}", prefix, detail.subject)
        };
        let header = format_reply_header(
            &self.prefs.reply_header_template,
            &detail.sender,
            &detail.date_display,
            &detail.subject,
        );
        let quoted = format!("\n\n{header}\n\n{}", detail.body_text);
        self.compose_account_id = detail.account_id;
        self.compose_session.compose_draft_id = None;
        self.compose_session.compose_in_reply_to = detail.rfc_message_id.clone();
        self.compose_attachments.clear();
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_attachment_reminder = None;
        self.compose_session.pending_forward_msg_id = None;
        self.clear_compose_autocomplete();
        self.begin_compose_autosave_tracking();
        self.reset_compose_identity(window, cx);
        self.apply_matching_recipient_alias(detail, window, cx);
        self.set_recipient_field_text(ComposeAddressField::To, to, window, cx);
        self.clear_compose_cc_bcc(window, cx);
        self.compose_subject
            .update(cx, |s, cx| s.set_value(reply_subject, window, cx));
        let (signature_body, signature_is_html) = self.account_reply_signature(detail.account_id);
        let trailing_signature = if self.prefs.signature_above_quote {
            None
        } else {
            let block = signature::signature_for(
                self.compose_format,
                &signature_body,
                signature_is_html,
                self.prefs.signature_dashes,
            );
            (!block.is_empty()).then_some(block)
        };
        let reply_separator = header
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_string();
        self.compose_quoted_html = detail
            .body_html
            .as_deref()
            .filter(|h| !h.trim().is_empty() && !reply_separator.is_empty())
            .map(|h| ComposeQuotedHtml {
                separator: reply_separator,
                html: h.to_string(),
                is_forward: false,
                trailing_signature,
            });
        let body_with_sig = insert_signature_with_quote(
            &quoted,
            &signature_body,
            signature_is_html,
            self.prefs.signature_above_quote,
            self.prefs.signature_dashes,
            self.compose_format,
        );
        self.compose_body
            .update(cx, |s, cx| s.set_value(body_with_sig, window, cx));
        // WP-10-4：回复 / 回复全部默认把原邮件留在上半部分（对齐原版 reader-split）。
        self.begin_compose_session(true, cx);
        self.right_mode = RightPaneMode::Compose;
        self.ensure_contacts_loaded();
        if !self.prefs.reply_inline {
            self.pop_out_compose(cx);
        } else {
            window.activate_window();
            #[cfg(windows)]
            crate::webview_host::WebViewHost::focus_host_window(window);
            self.compose_body.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
        true
    }

    /// 判断当前写信表单是否存在未保存内容。
    pub(crate) fn compose_has_unsaved_content(&self, cx: &Context<Self>) -> bool {
        has_unsaved_compose_content(
            &self.compose_field_text(ComposeAddressField::To, cx),
            &self.compose_field_text(ComposeAddressField::Cc, cx),
            &self.compose_field_text(ComposeAddressField::Bcc, cx),
            self.compose_subject.read(cx).value().as_ref(),
            self.compose_body.read(cx).value().as_ref(),
            self.compose_attachments.len(),
        )
    }

    /// 点击「取消」或按 Esc 尝试离开写信页：有内容时弹出内联确认条；
    /// 已在确认态再次按 Esc 则继续编辑（与 Linux 一致）。
    pub(crate) fn request_close_compose(&mut self, cx: &mut Context<Self>) {
        if self.compose_confirm_discard {
            self.compose_confirm_discard = false;
            cx.notify();
            return;
        }
        if self.compose_has_unsaved_content(cx) {
            self.compose_confirm_discard = true;
            cx.notify();
        } else {
            self.discard_compose(cx);
        }
    }

    /// 放弃当前写信内容并返回阅读态。
    /// F-4：若该草稿此前由自动保存静默创建，则连同删除（避免留下孤儿草稿）。
    pub(crate) fn discard_compose(&mut self, cx: &mut Context<Self>) {
        self.cancel_draft_autosave();
        if self.compose_session.compose_autosaved_new {
            if let Some(draft_id) = self.compose_session.compose_draft_id.take() {
                if let Some(ref w) = self.worker {
                    w.send(MailRequest::DeleteLocalDraft { draft_id });
                }
            }
            self.compose_session.compose_autosaved_new = false;
            self.compose_autosaved_at = None;
        }
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_quoted_html = None;
        self.compose_attachment_reminder = None;
        self.compose_session.pending_forward_msg_id = None;
        self.clear_compose_autocomplete();
        self.finish_compose_session(cx);
        self.right_mode = RightPaneMode::Reader;
        cx.notify();
    }

    /// 保存为草稿并退出写信页。
    pub(crate) fn save_draft_and_close_compose(&mut self, cx: &mut Context<Self>) {
        self.cancel_draft_autosave();
        self.save_local_draft(cx);
        self.compose_confirm_discard = false;
        // WP-10-3：正文格式属于会话状态，离开或新开写信一律回到默认格式。
        self.compose_format = ComposeFormat::default();
        self.compose_quoted_html = None;
        self.compose_attachment_reminder = None;
        self.compose_session.pending_forward_msg_id = None;
        self.clear_compose_autocomplete();
        self.finish_compose_session(cx);
        self.right_mode = RightPaneMode::Reader;
        cx.notify();
    }

    pub(crate) fn open_local_draft(
        &mut self,
        draft: &LocalDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose_account_id = draft.account_id;
        self.compose_field_errors.clear();
        self.compose_session.compose_draft_id = Some(draft.id);
        self.compose_session.compose_in_reply_to = draft.in_reply_to.clone();
        self.compose_attachments = draft.attachment_paths.clone();
        self.begin_compose_autosave_tracking();
        self.set_recipient_field_text(ComposeAddressField::To, &draft.to_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Cc, &draft.cc_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Bcc, &draft.bcc_addr, window, cx);
        self.restore_compose_identity(&draft.from_addr, &draft.reply_to, window, cx);
        self.compose_show_cc_bcc = !draft.cc_addr.trim().is_empty()
            || !draft.bcc_addr.trim().is_empty()
            || !draft.reply_to.trim().is_empty();
        self.compose_subject
            .update(cx, |s, cx| s.set_value(draft.subject.clone(), window, cx));
        // WP-10-3：草稿里记着正文格式，按原格式打开，避免把 Markdown 源当成纯文本。
        self.compose_format = ComposeFormat::from_str_lossy(&draft.body_format);
        self.compose_quoted_html = None;
        self.compose_body
            .update(cx, |s, cx| s.set_value(draft.body_text.clone(), window, cx));
        // WP-10-4：草稿自带头与正文，整栏呈现。
        self.begin_compose_session(false, cx);
        self.right_mode = RightPaneMode::Compose;
        cx.notify();
    }

    pub(crate) fn save_local_draft(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.push_compose_or_main_toast(
                "draft-save-demo",
                ToastKind::Info,
                "演示模式下不支持写入本地草稿数据库",
                None,
                cx,
            );
            cx.notify();
            return;
        }
        let draft = LocalDraft {
            id: self.compose_session.compose_draft_id.unwrap_or(0),
            account_id: self.compose_account_id,
            to_addr: self.compose_field_text(ComposeAddressField::To, cx),
            cc_addr: self.compose_field_text(ComposeAddressField::Cc, cx),
            bcc_addr: self.compose_field_text(ComposeAddressField::Bcc, cx),
            subject: self.compose_subject.read(cx).value().to_string(),
            body_text: self.compose_body.read(cx).value().to_string(),
            in_reply_to: self.compose_session.compose_in_reply_to.clone(),
            from_addr: self.compose_from_addr.clone(),
            reply_to: self.compose_reply_to.read(cx).value().to_string(),
            body_format: self.compose_format.as_str().to_string(),
            attachment_paths: self.compose_attachments.clone(),
            updated_at: 0,
        };
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SaveLocalDraft { draft });
        }
        cx.notify();
    }
}
