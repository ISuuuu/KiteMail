use crate::app::*;

impl HylkiApp {
    /// 当前写信会话代际号，供界面层过滤属于旧会话的临时提示。
    pub(crate) fn compose_session_generation(&self) -> u64 {
        self.compose_session.compose_session_generation
    }

    pub(crate) fn pick_mail_merge_csv(&mut self, cx: &mut Context<Self>) {
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        let generation = self.compose_session.compose_session_generation;
        cx.spawn(async move |this, cx| {
            let table = cx
                .background_executor()
                .spawn(async move {
                    let path = rfd::FileDialog::new()
                        .add_filter("CSV 表格", &["csv", "tsv", "txt"])
                        .pick_file()?;
                    let bytes = std::fs::read(path).ok()?;
                    kitemail_mail_core::merge::Table::from_csv_bytes(&bytes).ok()
                })
                .await;
            cx.update(|cx| {
                let Ok(handle) = this.update(cx, |app, _| {
                    app.file_dialog_open = false;
                    app.compose_window.unwrap_or(app.window_handle)
                }) else {
                    return;
                };
                let Some(table) = table else { return };
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |app, cx| {
                        if app.compose_session.compose_session_generation != generation {
                            return;
                        }
                        let cols = table.columns.join(", ");
                        let html_table = kitemail_mail_core::merge::Table {
                            columns: table.columns.clone(),
                            rows: table
                                .rows
                                .iter()
                                .map(|row| {
                                    row.iter()
                                        .map(|cell| {
                                            cell.replace('&', "&amp;")
                                                .replace('<', "&lt;")
                                                .replace('>', "&gt;")
                                                .replace('"', "&quot;")
                                                .replace('\'', "&#39;")
                                        })
                                        .collect()
                                })
                                .collect(),
                        };
                        let tpl = kitemail_mail_core::merge::Letter {
                            to: app.compose_field_text(ComposeAddressField::To, cx),
                            cc: app.compose_field_text(ComposeAddressField::Cc, cx),
                            bcc: app.compose_field_text(ComposeAddressField::Bcc, cx),
                            reply_to: app.compose_reply_to.read(cx).value().to_string(),
                            subject: app.compose_subject.read(cx).value().to_string(),
                            body: app.compose_current_html(cx),
                        };
                        let generated = table.generate_all(&tpl, false);
                        let html_generated = html_table.generate_all(&tpl, false);
                        let total = generated.len();
                        if let Some(first) = generated.first() {
                            if !first.to.trim().is_empty() {
                                app.set_recipient_field_text(
                                    ComposeAddressField::To,
                                    &first.to,
                                    window,
                                    cx,
                                );
                            }
                            if !first.cc.trim().is_empty() {
                                app.set_recipient_field_text(
                                    ComposeAddressField::Cc,
                                    &first.cc,
                                    window,
                                    cx,
                                );
                                app.compose_show_cc_bcc = true;
                            }
                            if !first.bcc.trim().is_empty() {
                                app.set_recipient_field_text(
                                    ComposeAddressField::Bcc,
                                    &first.bcc,
                                    window,
                                    cx,
                                );
                                app.compose_show_cc_bcc = true;
                            }
                            if !first.subject.trim().is_empty() {
                                app.compose_subject.update(cx, |s, cx| {
                                    s.set_value(first.subject.clone(), window, cx)
                                });
                            }
                            if let Some(first_html) = html_generated.first() {
                                if !first_html.body.trim().is_empty() {
                                    app.set_compose_html_content(
                                        first_html.body.clone(),
                                        false,
                                        window,
                                        cx,
                                    );
                                }
                            }
                            app.schedule_draft_autosave(cx);
                        }
                        let message = if total == 0 {
                            format!("CSV 邮件合并：当前为单行预览/填充，但未生成可填充的行（字段：{cols}）")
                        } else {
                            format!(
                                "CSV 邮件合并：当前为单行预览/填充，已填入第 1 行（共 {total} 行，字段：{cols}）"
                            )
                        };
                        cx.set_global(crate::ui::compose::ComposeMailMergeNotice {
                            session_generation: app.compose_session.compose_session_generation,
                            message: message.clone().into(),
                        });
                        app.push_compose_or_main_toast(
                            "compose-mail-merge-csv",
                            ToastKind::Info,
                            message,
                            None,
                            cx,
                        );
                        cx.notify();
                    });
                });
            });
        })
        .detach();
    }

    pub(crate) fn pick_attachments(&mut self, cx: &mut Context<Self>) {
        let generation = self.compose_session.compose_session_generation;
        cx.spawn(async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move { rfd::FileDialog::new().pick_files() })
                .await;
            if let Some(files) = files {
                let _ = this.update(cx, |app, cx| {
                    if app.compose_session.compose_session_generation != generation {
                        return;
                    }
                    let mut added: Vec<String> = Vec::new();
                    for file in files {
                        let p = file.to_string_lossy().to_string();
                        if !app.compose_attachments.contains(&p) {
                            app.compose_attachments.push(p.clone());
                            added.push(p);
                        }
                    }
                    app.schedule_draft_autosave(cx);
                    app.maybe_prompt_cloud_upload(&added, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn send_compose_with_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let origin = if self.compose_detached {
            SendOrigin::ComposeWindow
        } else {
            SendOrigin::MainWindow
        };
        self.send_compose_inner(true, true, None, origin, Some(window), cx);
    }

    pub(crate) fn send_compose_in_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.send_compose_inner(
            true,
            true,
            None,
            SendOrigin::ComposeWindow,
            Some(window),
            cx,
        );
    }

    pub(crate) fn send_compose_forced(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let origin = if self.compose_detached {
            SendOrigin::ComposeWindow
        } else {
            SendOrigin::MainWindow
        };
        let (check_attachments, check_empty_subject, schedule_at) =
            resolve_forced_send_options(self.compose_attachment_reminder.as_ref());
        self.send_compose_inner(
            check_attachments,
            check_empty_subject,
            schedule_at,
            origin,
            Some(window),
            cx,
        );
    }

    /// WP-10-5 定时发送：走与立即发送完全相同的校验，只是把到期时间换成用户
    /// 挑的那一刻，并且不进入撤销发送倒计时。
    pub(crate) fn send_compose_scheduled(&mut self, at: i64, cx: &mut Context<Self>) {
        let origin = if self.compose_detached {
            SendOrigin::ComposeWindow
        } else {
            SendOrigin::MainWindow
        };
        self.send_compose_inner(true, true, Some(at), origin, None, cx);
    }

    pub(crate) fn send_compose_scheduled_with_window(
        &mut self,
        at: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin = if self.compose_detached {
            SendOrigin::ComposeWindow
        } else {
            SendOrigin::MainWindow
        };
        self.send_compose_inner(true, true, Some(at), origin, Some(window), cx);
    }

    fn focus_compose_target(
        &mut self,
        focus_handle: gpui_kit::FocusHandle,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.cancel_compose_editor_pending_focus();
        if let Some(win) = window {
            #[cfg(windows)]
            crate::webview_host::WebViewHost::reclaim_focus_if_child(win);
            focus_handle.focus(win, cx);
        } else {
            let handle = self.compose_window.unwrap_or(self.window_handle);
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, win, cx| {
                    #[cfg(windows)]
                    crate::webview_host::WebViewHost::reclaim_focus_if_child(win);
                    focus_handle.focus(win, cx);
                });
            });
        }
    }

    pub(in crate::app) fn send_compose_inner(
        &mut self,
        check_attachments: bool,
        check_empty_subject: bool,
        schedule_at: Option<i64>,
        origin: SendOrigin,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.quitting {
            self.push_compose_or_main_toast(
                "compose-quitting",
                ToastKind::Warning,
                "正在退出应用，无法发起新的发送",
                None,
                cx,
            );
            cx.notify();
            return;
        }
        if self.compose_cloud_busy > 0 {
            self.push_compose_or_main_toast(
                "compose-cloud-busy",
                ToastKind::Warning,
                format!(
                    "仍有 {} 个附件正在上传至云盘，请等待上传完成后再发送",
                    self.compose_cloud_busy
                ),
                None,
                cx,
            );
            cx.notify();
            return;
        }
        self.drain_compose_editor_changes();
        self.compose_field_errors.clear();
        self.compose_schedule_error = None;
        let to = self.compose_field_text(ComposeAddressField::To, cx);
        let cc = self.compose_field_text(ComposeAddressField::Cc, cx);
        let bcc = self.compose_field_text(ComposeAddressField::Bcc, cx);
        let subject = self.compose_subject.read(cx).value().to_string();
        let body = self.compose_current_plain(cx);
        let body_html_raw = self.compose_current_html(cx);

        if !self.demo_mode && self.accounts.is_empty() {
            self.push_compose_or_main_toast(
                "compose-no-account",
                ToastKind::Warning,
                "请先配置并保存邮箱账号",
                Some(ToastAction {
                    label: "设置邮箱账号".into(),
                    primary: true,
                    kind: ToastActionKind::OpenAccountSettings { account_id: None },
                }),
                cx,
            );
            cx.notify();
            return;
        }
        // 发送入口校验（任务一）：所选发件账号必须存在且已启用，停用账号阻断发送。
        if !self.demo_mode
            && !self
                .accounts
                .iter()
                .any(|a| a.id == self.compose_account_id && a.enabled)
        {
            self.compose_field_errors.from_addr = Some(SharedString::from(
                "当前所选发件账号已停用或不存在，请选择可用账号",
            ));
            cx.notify();
            return;
        }
        // WP-10-2：自定义 From 与 Reply-To 都必须是可解析的邮箱，否则不发信。
        if !self.demo_mode
            && !self.compose_from_addr.trim().is_empty()
            && !RecipientPill::parse(&self.compose_from_addr).is_some_and(|pill| pill.valid)
        {
            self.compose_field_errors.from_addr = Some(SharedString::from(
                "自定义发件人地址格式无效，请填写 `Name <addr>` 或纯邮箱地址",
            ));
            if self.compose_from_custom {
                self.focus_compose_target(self.compose_from.focus_handle(cx), window, cx);
            }
            cx.notify();
            return;
        }
        if let Some(problem) = self.compose_reply_to_problem(cx) {
            self.compose_field_errors.reply_to = Some(SharedString::from(problem));
            self.compose_show_cc_bcc = true;
            self.focus_compose_target(self.compose_reply_to.focus_handle(cx), window, cx);
            cx.notify();
            return;
        }
        if !self.demo_mode {
            if let Some(problem) = Self::validate_recipient_field_value(&to, "收件人", true) {
                self.compose_field_errors.to = Some(SharedString::from(problem));
                self.focus_compose_target(self.compose_to.focus_handle(cx), window, cx);
                cx.notify();
                return;
            }
            if let Some(problem) = Self::validate_recipient_field_value(&cc, "抄送", false) {
                self.compose_field_errors.cc = Some(SharedString::from(problem));
                self.compose_show_cc_bcc = true;
                self.focus_compose_target(self.compose_cc.focus_handle(cx), window, cx);
                cx.notify();
                return;
            }
            if let Some(problem) = Self::validate_recipient_field_value(&bcc, "密送", false) {
                self.compose_field_errors.bcc = Some(SharedString::from(problem));
                self.compose_show_cc_bcc = true;
                self.focus_compose_target(self.compose_bcc.focus_handle(cx), window, cx);
                cx.notify();
                return;
            }
        }
        if let Some(at) = schedule_at {
            if at <= chrono::Local::now().timestamp() {
                self.compose_schedule_error =
                    Some(SharedString::from("定时发送时间必须晚于当前时间"));
                if self.compose_schedule_open {
                    self.focus_compose_target(
                        self.compose_schedule_input.focus_handle(cx),
                        window,
                        cx,
                    );
                }
                cx.notify();
                return;
            }
        }
        if !self.demo_mode && !self.compose_attachments.is_empty() {
            let missing = find_unreadable_attachments(&self.compose_attachments);
            if !missing.is_empty() {
                self.push_compose_or_main_toast(
                    "compose-missing-attachments",
                    ToastKind::Error,
                    format!(
                        "以下附件文件不存在或无法读取，请移除后重试：{}",
                        missing.join("、")
                    ),
                    None,
                    cx,
                );
                cx.notify();
                return;
            }
        }
        if let Some(reminder) = evaluate_pre_send_confirmation(
            check_attachments,
            check_empty_subject,
            !self.compose_attachments.is_empty(),
            &subject,
            &body,
            &self.prefs.attachment_reminder_keywords,
            &self.prefs.reply_header_template,
            schedule_at,
        ) {
            self.compose_attachment_reminder = Some(reminder);
            cx.notify();
            return;
        }
        self.compose_attachment_reminder = None;

        let delay_secs = self.prefs.undo_send_secs.min(30) as u8;
        let timing = if let Some(at) = schedule_at {
            SendTiming::ScheduledAt(at)
        } else if delay_secs == 0 {
            SendTiming::Immediate
        } else {
            SendTiming::DelaySecs(delay_secs)
        };

        let body_html = self.compose_body_html(cx);
        let materialized_body = if body_html.is_some() {
            resolve_inline_images_in_html(&body_html_raw, &self.compose_session.inline_images)
        } else {
            String::new()
        };
        let token = self.compose_session.next_send_token;
        self.compose_session.next_send_token =
            self.compose_session.next_send_token.wrapping_add(1).max(1);
        let pending = PendingSend {
            token,
            account_id: self.compose_account_id,
            draft: ComposeDraft {
                to,
                cc,
                bcc,
                subject,
                body: materialized_body,
                in_reply_to: self.compose_session.compose_in_reply_to.clone(),
                from_addr: self.compose_from_addr.clone(),
                reply_to: self.compose_reply_to.read(cx).value().to_string(),
                body_format: ComposeFormat::Html.as_str().to_string(),
                body_html,
                attachment_paths: self.compose_attachments.clone(),
            },
            local_draft_id: self.compose_session.compose_draft_id,
            total_delay_secs: if schedule_at.is_some() { 0 } else { delay_secs },
            deadline_utc_secs: if self.demo_mode && schedule_at.is_none() && delay_secs > 0 {
                Some(chrono::Utc::now().timestamp() + i64::from(delay_secs))
            } else {
                schedule_at
            },
            scheduled_at: schedule_at,
            origin,
            outbox_id: None,
            undo_requested: false,
            commit_requested: false,
            sending_now: false,
            inline_images: self.compose_session.inline_images.clone(),
            enqueue_failed: None,
        };

        // 任务一：撤销发送先把待发记录持久化到发件箱（Queued + UTC 截止时间）；
        // 撤销 = 删除该记录，到期 / 立即发送 = 直接触发投递。
        if !self.demo_mode {
            let request = MailRequest::SendDraft {
                account_id: pending.account_id,
                draft: pending.draft.clone(),
                local_draft_id: pending.local_draft_id,
                undo_token: token,
                timing,
                pgp_override: self.compose_pgp_override(),
                pgp_passphrase: None,
            };
            let result = self
                .worker
                .as_ref()
                .ok_or_else(|| "邮件后台线程不可用".to_string())
                .and_then(|w| w.send_checked(request));
            if let Err(message) = result {
                self.push_compose_or_main_toast(
                    format!("send-dispatch-fail-{token}"),
                    ToastKind::Error,
                    format!("发起发送失败：{message}"),
                    None,
                    cx,
                );
                cx.notify();
                return;
            }
            self.compose_session.pending_sends.push(pending);
        } else if schedule_at.is_none() && delay_secs > 0 {
            self.compose_session.pending_sends.push(pending);
        }

        self.compose_confirm_discard = false;
        self.clear_compose_autocomplete();
        self.compose_session.pending_forward_msg_id = None;
        // F-4：发送即清除挂起的自动保存（草稿由发送流程交接删除，不再落库）。
        self.cancel_draft_autosave();
        self.compose_session.compose_autosaved_new = false;
        self.compose_autosaved_at = None;
        // WP-10-4：发出后分屏 / 独立写信窗口一并收起，回到阅读器。
        self.finish_compose_session(cx);
        self.right_mode = RightPaneMode::Reader;

        // 独立写信窗发出并进入延时撤销缓冲时，把承载撤销条的主窗口置前，
        // 避免发送后主窗口仍在后台导致撤销提示不可见。
        if origin == SendOrigin::ComposeWindow && schedule_at.is_none() && delay_secs > 0 {
            let main_handle = self.window_handle;
            cx.defer(move |cx| {
                let _ = main_handle.update(cx, |_, window, _| window.activate_window());
            });
        }

        if let Some(at) = schedule_at {
            self.compose_schedule_open = false;
            self.compose_schedule_error = None;
            if self.demo_mode {
                let when = compose_schedule::schedule_label(at);
                self.push_toast(
                    "demo-scheduled",
                    ToastKind::Info,
                    format!("演示模式：已模拟定时发送（{when}）"),
                    None,
                    cx,
                );
            }
            cx.notify();
            return;
        }

        if self.demo_mode {
            if delay_secs == 0 {
                self.push_toast(
                    "demo-sent",
                    ToastKind::Success,
                    "演示模式：邮件已模拟发送",
                    None,
                    cx,
                );
            } else {
                self.ensure_send_ticker(cx);
            }
        } else {
            self.ensure_send_ticker(cx);
        }
        cx.notify();
    }

    pub(in crate::app) fn ensure_send_ticker(&mut self, cx: &mut Context<Self>) {
        if self.compose_session.send_ticker_running {
            return;
        }
        let has_active =
            self.compose_session.pending_sends.iter().any(|p| {
                p.scheduled_at.is_none() && p.enqueue_failed.is_none() && !p.undo_requested
            });
        if !has_active {
            return;
        }
        self.compose_session.send_ticker_running = true;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let keep_going = this
                .update(cx, |app, cx| {
                    let now_ts = chrono::Utc::now().timestamp();
                    let mut expired_demo_tokens = Vec::new();
                    for pending in &mut app.compose_session.pending_sends {
                        if pending.scheduled_at.is_some()
                            || pending.enqueue_failed.is_some()
                            || pending.undo_requested
                            || pending.sending_now
                        {
                            continue;
                        }
                        if let Some(deadline) = pending.deadline_utc_secs {
                            if now_ts >= deadline {
                                if app.demo_mode {
                                    expired_demo_tokens.push(pending.token);
                                } else {
                                    // 仅更新界面阶段提示，真实投递由后台按 send_at 到点触发，不重复发 RetryOutboxItem。
                                    pending.sending_now = true;
                                }
                            }
                        }
                    }
                    for token in expired_demo_tokens {
                        app.commit_pending_send(token, cx);
                    }
                    let active = app.compose_session.pending_sends.iter().any(|p| {
                        p.scheduled_at.is_none()
                            && p.enqueue_failed.is_none()
                            && !p.undo_requested
                            && !p.sending_now
                    });
                    if active {
                        cx.notify();
                        true
                    } else {
                        app.compose_session.send_ticker_running = false;
                        cx.notify();
                        false
                    }
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        })
        .detach();
    }

    /// 真正将 `PendingSend` 投递给 Worker（仅用于用户点击「立即发送」或演示模式到期）。
    pub(crate) fn commit_pending_send(&mut self, token: u64, cx: &mut Context<Self>) {
        if self.quitting {
            return;
        }
        let Some(pos) = self
            .compose_session
            .pending_sends
            .iter()
            .position(|p| p.token == token)
        else {
            return;
        };
        if self.demo_mode {
            let pending = self.compose_session.pending_sends.remove(pos);
            let recipient = if pending.draft.to.trim().is_empty() {
                "(未填写)".to_string()
            } else {
                pending.draft.to.trim().to_string()
            };
            self.push_toast(
                format!("demo-sent-{token}"),
                ToastKind::Success,
                format!("演示模式：已模拟发送给 {recipient}"),
                None,
                cx,
            );
            cx.notify();
            return;
        }

        // 撤销请求优先：不投递、不让缓冲失效。
        if self.compose_session.pending_sends[pos].undo_requested
            || self.compose_session.pending_sends[pos]
                .enqueue_failed
                .is_some()
        {
            cx.notify();
            return;
        }

        let (account_id, outbox_id) = {
            let pending = &mut self.compose_session.pending_sends[pos];
            pending.sending_now = true;
            if pending.outbox_id.is_none() {
                pending.commit_requested = true;
                cx.notify();
                return;
            }
            (pending.account_id, pending.outbox_id)
        };
        if let (Some(oid), Some(w)) = (outbox_id, self.worker.as_ref()) {
            w.send(MailRequest::RetryOutboxItem {
                account_id,
                outbox_id: oid,
                pgp_passphrase: None,
            });
        }
        cx.notify();
    }

    /// 撤销指定令牌的待发送邮件：删除发件箱排队记录并将内容恢复到写信页/草稿。
    pub(crate) fn undo_pending_send_token(
        &mut self,
        token: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.quitting {
            return;
        }
        let Some(pos) = self
            .compose_session
            .pending_sends
            .iter()
            .position(|p| p.token == token)
        else {
            return;
        };
        if self.compose_session.pending_sends[pos]
            .enqueue_failed
            .is_some()
        {
            self.recover_failed_pending_send(token, window, cx);
            return;
        }
        if self.compose_session.pending_sends[pos].undo_requested {
            return;
        }
        if self.compose_session.pending_sends[pos].sending_now {
            self.push_toast(
                format!("undo-locked-{token}"),
                ToastKind::Warning,
                "邮件已开始投递，无法撤销",
                None,
                cx,
            );
            return;
        }
        if self.demo_mode {
            let pending = self.compose_session.pending_sends.remove(pos);
            self.restore_pending_send_to_compose(&pending, window, cx);
            if pending.origin == SendOrigin::ComposeWindow {
                self.pop_out_compose(cx);
            }
            self.push_toast(
                format!("undo-demo-{token}"),
                ToastKind::Success,
                "已撤销发送，返回编辑",
                None,
                cx,
            );
            cx.notify();
            return;
        }
        let (account_id, outbox_id) = {
            let pending = &mut self.compose_session.pending_sends[pos];
            pending.undo_requested = true;
            pending.commit_requested = false;
            (pending.account_id, pending.outbox_id)
        };
        if let (Some(oid), Some(w)) = (outbox_id, self.worker.as_ref()) {
            if let Err(message) = w.send_checked(MailRequest::UndoOutboxItem {
                account_id,
                outbox_id: oid,
                token,
            }) {
                if let Some(p) = self
                    .compose_session
                    .pending_sends
                    .iter_mut()
                    .find(|p| p.token == token)
                {
                    p.undo_requested = false;
                }
                self.push_toast(
                    format!("undo-dispatch-fail-{token}"),
                    ToastKind::Error,
                    message,
                    None,
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub(crate) fn undo_latest_pending_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(token) = self
            .compose_session
            .pending_sends
            .iter()
            .rev()
            .find(|p| p.scheduled_at.is_none() && !p.undo_requested && !p.sending_now)
            .map(|p| p.token)
        {
            self.undo_pending_send_token(token, window, cx);
        }
    }

    pub(crate) fn recover_failed_pending_send(
        &mut self,
        token: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pos) = self
            .compose_session
            .pending_sends
            .iter()
            .position(|p| p.token == token)
        else {
            return;
        };
        if self.has_active_compose() {
            self.push_toast(
                "recover-compose-busy",
                ToastKind::Warning,
                "请先完成或保存当前正在编辑的草稿，再恢复未保存邮件",
                Some(ToastAction {
                    label: "回到当前草稿".into(),
                    primary: true,
                    kind: ToastActionKind::FocusActiveCompose,
                }),
                cx,
            );
            return;
        }
        let pending = self.compose_session.pending_sends.remove(pos);
        self.toast_hub
            .toasts
            .dismiss_by_key(&format!("enqueue-fail-{token}"));
        self.toast_hub
            .toasts
            .dismiss_by_key(&format!("quit-blocked-failed-{token}"));
        self.restore_pending_send_to_compose(&pending, window, cx);
        self.compose_session.compose_draft_id = pending.local_draft_id;
        self.push_toast(
            "recovered-compose",
            ToastKind::Info,
            "已恢复未保存邮件到编辑器，请重新发送或保存草稿",
            None,
            cx,
        );
        cx.notify();
    }

    pub(in crate::app) fn handle_restored_draft_from_undo(
        &mut self,
        draft_id: u32,
        draft: LocalDraft,
        origin: Option<SendOrigin>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_active_compose() {
            self.main_view = MainContentView::Mail;
            self.open_local_draft(&draft, window, cx);
            self.compose_session.compose_draft_id = Some(draft_id);
            if origin == Some(SendOrigin::ComposeWindow) {
                self.pop_out_compose(cx);
            }
            let message = if origin.is_some() {
                "已撤销发送，返回编辑"
            } else {
                "已恢复到编辑器，可修改后重新发送"
            };
            self.push_toast("undo-send-restored", ToastKind::Success, message, None, cx);
        } else {
            let message = if origin.is_some() {
                "已撤销发送，原邮件已恢复到草稿"
            } else {
                "原邮件已恢复到草稿箱"
            };
            self.push_toast(
                "undo-send-saved-draft",
                ToastKind::Info,
                message,
                Some(ToastAction {
                    label: "查看草稿".into(),
                    primary: true,
                    kind: ToastActionKind::ViewDrafts,
                }),
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn active_send_toast_model(&self) -> Option<SendToastViewModel> {
        build_send_toast_model(
            &self.compose_session.pending_sends,
            &self.outbox_by_account,
            self.demo_mode,
        )
    }

    pub(crate) fn primary_send_toast_outbox_key(&self) -> Option<(u32, u32)> {
        self.active_send_toast_model()
            .and_then(|m| m.outbox_id.map(|oid| (m.account_id, oid)))
    }

    pub(crate) fn is_active_undo_outbox(&self, account_id: u32, outbox_id: u32) -> bool {
        self.compose_session.pending_sends.iter().any(|p| {
            p.account_id == account_id
                && p.outbox_id == Some(outbox_id)
                && p.scheduled_at.is_none()
                && p.enqueue_failed.is_none()
                && !p.sending_now
        })
    }

    pub(crate) fn toggle_outbox_error_detail(
        &mut self,
        account_id: u32,
        outbox_id: u32,
        cx: &mut Context<Self>,
    ) {
        let key = (account_id, outbox_id);
        if !self.expanded_outbox_errors.remove(&key) {
            self.expanded_outbox_errors.insert(key);
        }
        cx.notify();
    }

    pub(crate) fn undo_outbox_item_from_sidebar(
        &mut self,
        account_id: u32,
        outbox_id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(token) = self
            .compose_session
            .pending_sends
            .iter()
            .find(|p| p.account_id == account_id && p.outbox_id == Some(outbox_id))
            .map(|p| p.token)
        {
            self.undo_pending_send_token(token, window, cx);
            return;
        }
        if let Some(ref w) = self.worker {
            if let Err(err) = w.send_checked(MailRequest::UndoOutboxItem {
                account_id,
                outbox_id,
                token: 0,
            }) {
                self.push_toast("sidebar-undo-fail", ToastKind::Error, err, None, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn retry_outbox_item_from_sidebar(
        &mut self,
        account_id: u32,
        outbox_id: u32,
        cx: &mut Context<Self>,
    ) {
        if let Some(ref w) = self.worker {
            w.send(MailRequest::RetryOutboxItem {
                account_id,
                outbox_id,
                pgp_passphrase: None,
            });
            self.push_toast(
                format!("outbox-retry-{account_id}-{outbox_id}"),
                ToastKind::Info,
                "正在重新投递发件箱邮件…",
                None,
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn delete_outbox_item_from_sidebar(
        &mut self,
        account_id: u32,
        outbox_id: u32,
        cx: &mut Context<Self>,
    ) {
        self.compose_session
            .pending_sends
            .retain(|p| !(p.account_id == account_id && p.outbox_id == Some(outbox_id)));
        self.expanded_outbox_errors.remove(&(account_id, outbox_id));
        if self.focused_outbox_item == Some((account_id, outbox_id)) {
            self.focused_outbox_item = None;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::DeleteOutboxItem {
                account_id,
                outbox_id,
            });
        }
        cx.notify();
    }

    pub(in crate::app) fn restore_pending_send_to_compose(
        &mut self,
        pending: &PendingSend,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.main_view = MainContentView::Mail;
        self.compose_account_id = pending.account_id;
        self.compose_session.compose_draft_id = None;
        self.compose_session.compose_in_reply_to = pending.draft.in_reply_to.clone();
        self.compose_attachments = pending.draft.attachment_paths.clone();
        self.begin_compose_autosave_tracking();
        self.compose_show_cc_bcc = !pending.draft.cc.trim().is_empty()
            || !pending.draft.bcc.trim().is_empty()
            || !pending.draft.reply_to.trim().is_empty();
        let draft = &pending.draft;
        let (to_addr, cc_addr, bcc_addr) = (draft.to.clone(), draft.cc.clone(), draft.bcc.clone());
        self.set_recipient_field_text(ComposeAddressField::To, &to_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Cc, &cc_addr, window, cx);
        self.set_recipient_field_text(ComposeAddressField::Bcc, &bcc_addr, window, cx);
        self.restore_compose_identity(&draft.from_addr, &draft.reply_to, window, cx);
        self.compose_subject
            .update(cx, |s, cx| s.set_value(draft.subject.clone(), window, cx));
        let upgraded_html = kitemail_mail_core::markup::upgrade_legacy_compose_body_to_html(
            &draft.body,
            &draft.body_format,
        );
        let (hydrated_html, hydrated_images, next_inline_id) =
            hydrate_inline_images_from_html(&upgraded_html);
        if !hydrated_images.is_empty() {
            self.compose_session.inline_images = hydrated_images;
            self.compose_session.next_inline_image_id = next_inline_id;
            self.set_compose_html_content(hydrated_html, true, window, cx);
        } else {
            self.compose_session.inline_images = pending.inline_images.clone();
            self.compose_session.next_inline_image_id = pending
                .inline_images
                .iter()
                .map(|img| img.id)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            self.set_compose_html_content(upgraded_html, true, window, cx);
        }
        self.compose_confirm_discard = false;
        // WP-10-4：撤销发送回填的邮件整栏呈现（没有原邮件可对照）。
        self.begin_compose_session(false, true, cx);
        self.right_mode = RightPaneMode::Compose;
    }
}

pub(crate) fn resolve_forced_send_options(
    reminder: Option<&ComposeAttachmentReminder>,
) -> (bool, bool, Option<i64>) {
    match reminder {
        Some(ComposeAttachmentReminder {
            kind: ComposeSendConfirmKind::MissingAttachment { .. },
            schedule_at,
        }) => (false, true, *schedule_at),
        Some(ComposeAttachmentReminder {
            kind: ComposeSendConfirmKind::EmptySubject,
            schedule_at,
        }) => (false, false, *schedule_at),
        None => (false, false, None),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_pre_send_confirmation(
    check_attachments: bool,
    check_empty_subject: bool,
    has_attachments: bool,
    subject: &str,
    body: &str,
    keywords_csv: &str,
    reply_header_template: &str,
    schedule_at: Option<i64>,
) -> Option<ComposeAttachmentReminder> {
    if check_attachments && !has_attachments {
        if let Some(keyword) = detect_attachment_reminder_with_template(
            subject,
            body,
            keywords_csv,
            reply_header_template,
        ) {
            return Some(ComposeAttachmentReminder {
                kind: ComposeSendConfirmKind::MissingAttachment { keyword },
                schedule_at,
            });
        }
    }
    if check_empty_subject && subject.trim().is_empty() {
        return Some(ComposeAttachmentReminder {
            kind: ComposeSendConfirmKind::EmptySubject,
            schedule_at,
        });
    }
    None
}

/// 发送前校验附件路径是否存在且可读（返回不可读附件的文件名或路径列表）。
pub(crate) fn find_unreadable_attachments(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|p| !std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false))
        .map(|p| {
            std::path::Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(p.as_str())
                .to_string()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::find_unreadable_attachments;

    #[test]
    fn find_unreadable_attachments_detects_missing_and_directories() {
        let base = std::env::temp_dir().join(format!(
            "kitemail-c03-att-check-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let dir = base.join("subdir");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let existing_file = base.join("report.pdf");
        std::fs::write(&existing_file, b"ok").expect("write temp file");
        let missing_file = base.join("missing.docx");

        assert!(find_unreadable_attachments(&[]).is_empty());

        let result = find_unreadable_attachments(&[
            existing_file.to_string_lossy().to_string(),
            missing_file.to_string_lossy().to_string(),
            dir.to_string_lossy().to_string(),
        ]);
        assert_eq!(result, vec!["missing.docx", "subdir"]);

        let _ = std::fs::remove_dir_all(&base);
    }
}
