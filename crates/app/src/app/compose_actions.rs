//! 写信、回复/转发、草稿自动保存、模板、定时发送、云附件与发送缓冲队列。

use super::*;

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

    // ---- WP-10-2 发件人 From 下拉 + Reply-To 行 ----

    /// 当前写信账号自身的默认身份文本（`Name <addr>`，无显示名时只有地址）。
    pub(crate) fn compose_account_identity(&self) -> String {
        self.accounts
            .iter()
            .find(|a| a.id == self.compose_account_id)
            .map(|a| format_identity(&a.display_name, &a.email))
            .unwrap_or_default()
    }

    /// From 行显示的文本：自定义地址优先，否则账号默认身份。
    pub(crate) fn compose_from_display(&self) -> String {
        if self.compose_from_addr.trim().is_empty() {
            self.compose_account_identity()
        } else {
            self.compose_from_addr.clone()
        }
    }

    /// From 下拉候选：账号默认身份 + 该账号已配置的别名（按邮箱去重）。
    pub(crate) fn compose_from_choices(&self) -> Vec<ComposeFromChoice> {
        let Some(account) = self
            .accounts
            .iter()
            .find(|a| a.id == self.compose_account_id)
        else {
            return Vec::new();
        };
        let mut choices = vec![ComposeFromChoice {
            label: format_identity(&account.display_name, &account.email),
            from_addr: String::new(),
            reply_to: String::new(),
        }];
        for alias in &account.aliases {
            if alias.email.trim().is_empty() {
                continue;
            }
            let label = format_identity(&alias.name, &alias.email);
            if choices.iter().any(|c| c.label == label) {
                continue;
            }
            choices.push(ComposeFromChoice {
                from_addr: label.clone(),
                label,
                reply_to: alias.reply_to.clone(),
            });
        }
        choices
    }

    /// 选择发件身份：`from_addr` 为空表示账号默认；别名自带的 Reply-To 仅在
    /// 用户尚未填写时预填，避免覆盖手输内容。
    pub(crate) fn select_compose_from(
        &mut self,
        from_addr: String,
        alias_reply_to: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose_from_addr = from_addr;
        self.compose_from_custom = false;
        if !alias_reply_to.trim().is_empty()
            && self.compose_reply_to.read(cx).value().trim().is_empty()
        {
            self.compose_reply_to
                .update(cx, |s, cx| s.set_value(alias_reply_to, window, cx));
        }
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 切到「自定义 From」手输态（对应原版 `custom_from_row` 的铅笔按钮）。
    pub(crate) fn begin_custom_compose_from(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.compose_from_addr.trim().is_empty() {
            self.compose_from_addr = self.compose_account_identity();
        }
        self.compose_from_custom = true;
        let current = self.compose_from_addr.clone();
        self.compose_from
            .update(cx, |s, cx| s.set_value(current, window, cx));
        cx.notify();
    }

    /// 从自定义 From 退回下拉选择。
    pub(crate) fn end_custom_compose_from(&mut self, cx: &mut Context<Self>) {
        self.compose_from_custom = false;
        self.compose_from_addr.clear();
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 新写信 / 回复 / 转发入口复位发件身份与 Reply-To；若当前账号配置了默认别名则预填。
    pub(super) fn reset_compose_identity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.compose_session.pgp_sign_override = None;
        self.compose_session.pgp_encrypt_override = None;
        let default_alias = self
            .accounts
            .iter()
            .find(|a| a.id == self.compose_account_id)
            .and_then(default_alias_identity_for_account);
        self.compose_from_custom = false;
        self.compose_from
            .update(cx, |s, cx| s.set_value("", window, cx));
        if let Some((from_addr, reply_to)) = default_alias {
            self.compose_from_addr = from_addr;
            self.compose_reply_to
                .update(cx, |s, cx| s.set_value(reply_to, window, cx));
        } else {
            self.compose_from_addr.clear();
            self.compose_reply_to
                .update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    pub(super) fn apply_matching_recipient_alias(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let recipients = format!("{}, {}", detail.recipients, detail.cc);
        let matched = self
            .accounts
            .iter()
            .find(|a| a.id == self.compose_account_id)
            .and_then(|acc| matching_recipient_alias_for_account(acc, &recipients));
        if let Some((from_addr, reply_to)) = matched {
            self.compose_from_addr = from_addr;
            if !reply_to.trim().is_empty() {
                self.compose_reply_to
                    .update(cx, |s, cx| s.set_value(reply_to, window, cx));
            }
        }
    }

    pub(super) fn compose_signature_for_account(&self, account_id: u32) -> (String, bool) {
        let is_reply_or_forward = !self.compose_session.compose_in_reply_to.is_empty()
            || self.compose_session.pending_forward_msg_id.is_some()
            || self.compose_quoted_html.is_some();
        if is_reply_or_forward {
            self.account_reply_signature(account_id)
        } else {
            self.account_signature(account_id)
        }
    }

    /// 切换写信发件账号：复位自定义发件人 / Reply-To，并把旧账号签名平滑替换为新账号签名。
    pub(crate) fn switch_compose_account(
        &mut self,
        acc_id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old_acc_id = self.compose_account_id;
        if old_acc_id == acc_id {
            return;
        }
        self.compose_account_id = acc_id;
        self.reset_compose_identity(window, cx);

        let (old_sig_body, old_is_html) = self.compose_signature_for_account(old_acc_id);
        let (new_sig_body, new_is_html) = self.compose_signature_for_account(acc_id);
        let old_block = signature::signature_for(
            self.compose_format,
            &old_sig_body,
            old_is_html,
            self.prefs.signature_dashes,
        );
        let new_block = signature::signature_for(
            self.compose_format,
            &new_sig_body,
            new_is_html,
            self.prefs.signature_dashes,
        );
        let is_reply_or_forward = !self.compose_session.compose_in_reply_to.is_empty()
            || self.compose_session.pending_forward_msg_id.is_some()
            || self.compose_quoted_html.is_some();

        let current_body = self.compose_body.read(cx).value().to_string();
        let next_body = swap_signature_in_body(
            &current_body,
            &old_block,
            &new_block,
            is_reply_or_forward,
            self.prefs.signature_above_quote,
        );
        if next_body != current_body {
            self.compose_body
                .update(cx, |s, cx| s.set_value(next_body, window, cx));
        }
        if let Some(ref mut qh) = self.compose_quoted_html {
            qh.trailing_signature = if self.prefs.signature_above_quote || new_block.is_empty() {
                None
            } else {
                Some(new_block)
            };
        }
        cx.notify();
    }

    /// 从草稿 / 撤销缓冲恢复发件身份与 Reply-To。
    pub(super) fn restore_compose_identity(
        &mut self,
        from_addr: &str,
        reply_to: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose_from_addr = from_addr.to_string();
        // 草稿里存的是自定义地址时，恢复后直接进入手输态，避免被下拉覆盖。
        self.compose_from_custom = !from_addr.trim().is_empty();
        self.compose_from
            .update(cx, |s, cx| s.set_value(from_addr.to_string(), window, cx));
        self.compose_reply_to
            .update(cx, |s, cx| s.set_value(reply_to.to_string(), window, cx));
    }

    /// 发送前校验：Reply-To 非空时必须是合法邮箱（多个用逗号分隔）。
    pub(crate) fn compose_reply_to_problem(&self, cx: &Context<Self>) -> Option<String> {
        let raw = self.compose_reply_to.read(cx).value().to_string();
        for part in split_recipient_parts(&raw) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if !RecipientPill::parse(part).is_some_and(|pill| pill.valid) {
                return Some(format!("Reply-To「{part}」不是有效的邮箱地址"));
            }
        }
        None
    }

    /// 发送前校验某个收件人字段（To / Cc / Bcc）的地址格式。
    pub(crate) fn validate_recipient_field_value(
        raw: &str,
        label: &str,
        required: bool,
    ) -> Option<String> {
        let parts: Vec<String> = split_recipient_parts(raw)
            .into_iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            return required.then(|| format!("请填写{label}邮箱地址"));
        }
        for part in parts {
            if !RecipientPill::parse(&part).is_some_and(|pill| pill.valid) {
                return Some(format!("{label}「{part}」不是有效的邮箱地址"));
            }
            if kitemail_mail_core::smtp_client::validate_mailbox_list(&part, label).is_err() {
                return Some(format!("{label}「{part}」地址格式无效"));
            }
        }
        None
    }

    // ---- WP-10-1 收件人胶囊（对齐 Linux `src/ui/recipient_row.rs`） ----

    /// 取某个收件人字段对应的输入框实体（`Entity` 是引用计数，克隆开销极小）。
    pub(crate) fn compose_field_input(&self, field: ComposeAddressField) -> Entity<InputState> {
        match field {
            ComposeAddressField::To => self.compose_to.clone(),
            ComposeAddressField::Cc => self.compose_cc.clone(),
            ComposeAddressField::Bcc => self.compose_bcc.clone(),
        }
    }

    /// 只读访问某个字段的胶囊列表。
    pub(crate) fn compose_pills(&self, field: ComposeAddressField) -> &[RecipientPill] {
        match field {
            ComposeAddressField::To => &self.compose_to_pills,
            ComposeAddressField::Cc => &self.compose_session.compose_cc_pills,
            ComposeAddressField::Bcc => &self.compose_session.compose_bcc_pills,
        }
    }

    pub(super) fn compose_pills_mut(
        &mut self,
        field: ComposeAddressField,
    ) -> &mut Vec<RecipientPill> {
        match field {
            ComposeAddressField::To => &mut self.compose_to_pills,
            ComposeAddressField::Cc => &mut self.compose_session.compose_cc_pills,
            ComposeAddressField::Bcc => &mut self.compose_session.compose_bcc_pills,
        }
    }

    /// 按当前正文格式算出投递用的 HTML。
    ///
    /// 纯文本模式返回 `None`（只发 `text/plain`）；其余三种格式把正文转换到
    /// HTML，交给 SMTP 层组成 `multipart/alternative`，纯文本作为兜底。
    pub(crate) fn compose_body_html(&self, cx: &Context<Self>) -> Option<String> {
        if self.compose_format == ComposeFormat::Plain {
            return None;
        }
        let body = self.compose_body.read(cx).value().to_string();
        if body.trim().is_empty() {
            return None;
        }
        if let Some(ref quoted) = self.compose_quoted_html {
            return Some(kitemail_mail_core::markup::compose_with_quoted_html(
                &body,
                self.compose_format,
                &quoted.separator,
                &quoted.html,
                quoted.is_forward,
                quoted.trailing_signature.as_deref(),
            ));
        }
        Some(kitemail_mail_core::markup::convert(
            &body,
            self.compose_format,
            ComposeFormat::Html,
        ))
    }

    /// WP-10-3：切换正文格式。
    ///
    /// 与原版 `on_load_as` 一致，切换不是「换一个空编辑器」，而是把当前正文
    /// **转换**到目标表示后写回编辑区，因此切过去不会丢内容。用 `replace_all`
    /// 而不是 `set_value`，保留撤销历史（一次误切换可以 Ctrl+Z 撤回）。
    pub(crate) fn set_compose_format(
        &mut self,
        to: ComposeFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if to == self.compose_format {
            return;
        }
        let from = self.compose_format;
        let body = self.compose_body.read(cx).value().to_string();
        let converted = kitemail_mail_core::markup::convert(&body, from, to);
        if let Some(ref mut quoted) = self.compose_quoted_html {
            if let Some(ref sig) = quoted.trailing_signature {
                quoted.trailing_signature =
                    Some(kitemail_mail_core::markup::convert(sig, from, to));
            }
        }
        self.compose_format = to;
        self.compose_preview = false;
        self.compose_body
            .update(cx, |state, cx| state.replace_all(converted, window, cx));
        // `replace_all` 是静默写入（不触发 Change 事件），自动保存要手动续上。
        self.schedule_draft_autosave(cx);
        self.compose_body.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(crate) fn toggle_compose_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.compose_preview = !self.compose_preview;
        if !self.compose_preview {
            #[cfg(windows)]
            {
                if let Some((_, ref host)) = self.compose_preview_webview {
                    host.set_visible(false);
                }
                crate::webview_host::WebViewHost::focus_host_window(window);
            }
            self.compose_body.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    /// WP-10-3：向正文插入一段格式语法（加粗 / 斜体 / 列表 / 引用 / 代码块 / 链接）。
    ///
    /// 有选区时包裹选区，没有选区时插入带占位文案的完整片段。
    /// 光标只能落在插入内容末尾（`gpui-base` 的 `set_cursor_to` 不对外），
    /// 所以占位文案用的是「一看就知道要改哪个字」的词，而不是空标记。
    pub(crate) fn insert_compose_markup(
        &mut self,
        kind: ComposeMarkup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.compose_format.has_format_toolbar() {
            return;
        }
        self.compose_body.update(cx, |state, cx| {
            let selected = state.selected_text().to_string();
            let snippet = kind.wrap(&selected);
            state.replace(snippet, window, cx);
        });
        self.schedule_draft_autosave(cx);
        self.compose_body.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// 某个字段的完整收件人串（胶囊 + 仍在输入的那一段），发信与草稿落盘用。
    pub(crate) fn compose_field_text(
        &self,
        field: ComposeAddressField,
        cx: &Context<Self>,
    ) -> String {
        let mut parts: Vec<String> = self
            .compose_pills(field)
            .iter()
            .map(RecipientPill::to_field_text)
            .collect();
        let typed = self
            .compose_field_input(field)
            .read(cx)
            .value()
            .trim()
            .to_string();
        if !typed.is_empty() {
            for part in split_recipient_parts(&typed) {
                let part = part.trim();
                if !part.is_empty() {
                    parts.push(part.to_string());
                }
            }
        }
        parts.join(", ")
    }

    /// 把一个已确认的地址加入胶囊（同地址去重）。返回是否真的新增。
    pub(super) fn push_recipient_pill(&mut self, field: ComposeAddressField, raw: &str) -> bool {
        let Some(pill) = RecipientPill::parse(raw) else {
            return false;
        };
        // 点击胶囊编辑后再次提交时，尽量放回原位置，避免顺序跳动。
        let resume = self
            .compose_session
            .compose_pill_resume
            .filter(|(f, _)| *f == field)
            .map(|(_, idx)| idx);
        let pills = self.compose_pills_mut(field);
        if pills
            .iter()
            .any(|p| p.address.eq_ignore_ascii_case(&pill.address))
        {
            return false;
        }
        match resume {
            Some(idx) if idx <= pills.len() => pills.insert(idx, pill),
            _ => pills.push(pill),
        }
        true
    }

    /// 收件人输入框内容变更后：把已写完的分段吸收成胶囊，输入框只留最后一段。
    ///
    /// 触发点与 Linux 原版一致：逗号 / 分号切分；段末空格且该段已是合法地址
    /// 时也立即成胶囊（`Zhang San` 这类带空格显示名不会被误切）。
    pub(crate) fn absorb_recipient_typed(
        &mut self,
        field: ComposeAddressField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.compose_field_input(field);
        let value = input.read(cx).value().to_string();
        if value.is_empty() {
            return;
        }
        let mut parts = split_recipient_parts(&value);
        let tail = parts.pop().unwrap_or_default();
        let mut changed = false;
        for part in parts {
            changed |= self.push_recipient_pill(field, &part);
        }
        // 段末空格表示「这一段写完了」，但只在该段已是合法地址时才切，
        // 否则会把正在输入的显示名（如 `Zhang San`）提前切走。
        let trimmed = tail.trim_end();
        let mut remaining = tail.clone();
        if trimmed.len() != tail.len() && RecipientPill::parse(trimmed).is_some_and(|p| p.valid) {
            changed |= self.push_recipient_pill(field, trimmed);
            remaining.clear();
        }
        if remaining != value {
            input.update(cx, |state, cx| {
                state.set_value(remaining.clone(), window, cx)
            });
            changed = true;
        }
        if remaining.trim().is_empty() && self.compose_autocomplete_field == Some(field) {
            self.clear_compose_autocomplete();
            changed = true;
        }
        if changed {
            self.schedule_draft_autosave(cx);
            cx.notify();
        }
    }

    /// 清除收件人自动补全弹层与键盘高亮状态。
    pub(crate) fn clear_compose_autocomplete(&mut self) {
        self.compose_autocomplete_field = None;
        self.compose_autocomplete_selected = None;
    }

    /// 获取指定收件人字段当前的联系人自动补全候选（过滤已加入胶囊的地址，最多 5 条）。
    pub(crate) fn compose_autocomplete_suggestions(
        &self,
        field: ComposeAddressField,
        input_value: &str,
    ) -> Vec<&KnownContact> {
        let taken: HashSet<String> = self
            .compose_pills(field)
            .iter()
            .map(|p| p.address.to_lowercase())
            .collect();
        filter_contact_suggestions(input_value, &self.known_contacts, 8)
            .into_iter()
            .filter(|c| !taken.contains(&c.email.to_lowercase()))
            .take(5)
            .collect()
    }

    /// 键盘 ↑ / ↓ 移动收件人自动补全高亮项；下拉框不可见或无候选时返回 `false`。
    pub(crate) fn move_compose_autocomplete_selection(
        &mut self,
        field: ComposeAddressField,
        delta: isize,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.compose_autocomplete_field != Some(field) {
            return false;
        }
        let input_value = self.compose_field_input(field).read(cx).value().to_string();
        let len = self
            .compose_autocomplete_suggestions(field, &input_value)
            .len();
        let Some(next) = next_autocomplete_index(self.compose_autocomplete_selected, len, delta)
        else {
            return false;
        };
        self.compose_autocomplete_selected = Some(next);
        cx.notify();
        true
    }

    /// 读取当前键盘选中的自动补全联系人（仅在下拉激活且下标有效时返回）。
    pub(crate) fn selected_compose_autocomplete_contact(
        &self,
        field: ComposeAddressField,
        cx: &Context<Self>,
    ) -> Option<KnownContact> {
        if self.compose_autocomplete_field != Some(field) {
            return None;
        }
        let idx = self.compose_autocomplete_selected?;
        let input_value = self.compose_field_input(field).read(cx).value().to_string();
        self.compose_autocomplete_suggestions(field, &input_value)
            .get(idx)
            .map(|c| (*c).clone())
    }

    /// 按 Esc 收起当前收件人自动补全弹层；弹层不可见时返回 `false` 交由外层处理。
    pub(crate) fn dismiss_compose_autocomplete(
        &mut self,
        field: ComposeAddressField,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.compose_autocomplete_field != Some(field) {
            return false;
        }
        let input_value = self.compose_field_input(field).read(cx).value().to_string();
        if self
            .compose_autocomplete_suggestions(field, &input_value)
            .is_empty()
        {
            return false;
        }
        self.clear_compose_autocomplete();
        cx.notify();
        true
    }

    /// 把输入框里剩下的内容整段提交成胶囊（回车 / 失焦触发）。
    pub(crate) fn commit_recipient_typed(
        &mut self,
        field: ComposeAddressField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.compose_field_input(field);
        let value = input.read(cx).value().trim().to_string();
        self.compose_session.compose_pill_resume = self
            .compose_session
            .compose_pill_resume
            .filter(|(f, _)| *f != field);
        if value.is_empty() {
            return;
        }
        let mut changed = false;
        for part in split_recipient_parts(&value) {
            changed |= self.push_recipient_pill(field, &part);
        }
        input.update(cx, |state, cx| state.set_value("", window, cx));
        self.compose_session.compose_pill_resume = None;
        if changed {
            self.schedule_draft_autosave(cx);
        }
        cx.notify();
    }

    /// 收件人输入框事件统一处理。
    ///
    /// 订阅回调没有 `&mut Window`，而改写输入框内容需要窗口，故经
    /// `window_handle` 在 `cx.defer` 的下一 tick 执行，避免借用重入。
    pub(super) fn on_recipient_input_event(
        &mut self,
        field: ComposeAddressField,
        event: &InputEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                self.compose_field_errors.clear_address_field(field);
                let empty = self
                    .compose_field_input(field)
                    .read(cx)
                    .value()
                    .trim()
                    .is_empty();
                if empty {
                    if self.compose_autocomplete_field == Some(field) {
                        self.clear_compose_autocomplete();
                    }
                } else {
                    self.compose_autocomplete_field = Some(field);
                    self.compose_autocomplete_selected = None;
                }
                self.schedule_draft_autosave(cx);
                let handle = self.compose_window.unwrap_or(self.window_handle);
                let entity = cx.entity();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        entity.update(cx, |app, cx| app.absorb_recipient_typed(field, window, cx));
                    });
                });
                cx.notify();
            }
            InputEvent::PressEnter { .. } => {
                let selected_contact = self.selected_compose_autocomplete_contact(field, cx);
                if self.compose_autocomplete_field == Some(field) {
                    self.clear_compose_autocomplete();
                }
                let handle = self.compose_window.unwrap_or(self.window_handle);
                let entity = cx.entity();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        entity.update(cx, |app, cx| {
                            if let Some(contact) = selected_contact {
                                app.apply_contact_suggestion(field, &contact, window, cx);
                            } else {
                                app.commit_recipient_typed(field, window, cx);
                            }
                        });
                    });
                });
                cx.notify();
            }
            InputEvent::Blur => {
                if self.compose_autocomplete_field == Some(field) {
                    self.clear_compose_autocomplete();
                }
                let handle = self.compose_window.unwrap_or(self.window_handle);
                let entity = cx.entity();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        entity.update(cx, |app, cx| app.commit_recipient_typed(field, window, cx));
                    });
                });
                cx.notify();
            }
            _ => {}
        }
    }

    /// 点击胶囊尾部 `×`：删除该地址。
    pub(crate) fn remove_recipient_pill(
        &mut self,
        field: ComposeAddressField,
        idx: usize,
        cx: &mut Context<Self>,
    ) {
        let pills = self.compose_pills_mut(field);
        if idx >= pills.len() {
            return;
        }
        pills.remove(idx);
        self.compose_field_errors.clear_address_field(field);
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 点击胶囊主体：把地址放回输入框继续编辑（对齐原版「点击胶囊可编辑」）。
    pub(crate) fn edit_recipient_pill(
        &mut self,
        field: ComposeAddressField,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pill = {
            let pills = self.compose_pills_mut(field);
            if idx >= pills.len() {
                return;
            }
            pills.remove(idx)
        };
        let input = self.compose_field_input(field);
        let existing = input.read(cx).value().trim().to_string();
        let next = if existing.is_empty() {
            pill.to_field_text()
        } else {
            format!("{}, {}", existing, pill.to_field_text())
        };
        self.compose_session.compose_pill_resume = Some((field, idx));
        self.compose_field_errors.clear_address_field(field);
        input.update(cx, |state, cx| {
            state.set_value(next, window, cx);
            state.focus(window, cx);
        });
        self.compose_autocomplete_field = Some(field);
        self.compose_autocomplete_selected = None;
        cx.notify();
    }

    /// 点击胶囊上的 `⇄`：移到下一个收件人字段（To -> Cc -> Bcc -> To），
    /// 目标字段为 Cc / Bcc 时自动展开抄送行。
    pub(crate) fn move_recipient_pill(
        &mut self,
        field: ComposeAddressField,
        idx: usize,
        cx: &mut Context<Self>,
    ) {
        let pill = {
            let pills = self.compose_pills_mut(field);
            if idx >= pills.len() {
                return;
            }
            pills.remove(idx)
        };
        let target = field.next();
        let pills = self.compose_pills_mut(target);
        if !pills
            .iter()
            .any(|p| p.address.eq_ignore_ascii_case(&pill.address))
        {
            pills.push(pill);
        }
        if matches!(target, ComposeAddressField::Cc | ComposeAddressField::Bcc) {
            self.compose_show_cc_bcc = true;
        }
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 整体设置某个收件人字段（逗号分隔文本解析为胶囊，输入框清空）。
    pub(super) fn set_recipient_field_text(
        &mut self,
        field: ComposeAddressField,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pills: Vec<RecipientPill> = split_recipient_parts(text)
            .iter()
            .filter_map(|part| RecipientPill::parse(part))
            .collect();
        *self.compose_pills_mut(field) = pills;
        let input = self.compose_field_input(field);
        input.update(cx, |state, cx| state.set_value("", window, cx));
    }

    /// 清空某个收件人字段（胶囊 + 输入框）。
    pub(super) fn clear_recipient_field(
        &mut self,
        field: ComposeAddressField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_recipient_field_text(field, "", window, cx);
    }

    pub(super) fn account_signature_with(
        &self,
        account_id: u32,
        pick: fn(&AccountConfig) -> (String, bool),
    ) -> (String, bool) {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(pick)
            .unwrap_or_default()
    }

    /// 查询指定账号配置的新邮件默认签名，以及它是不是 HTML。
    pub(super) fn account_signature(&self, account_id: u32) -> (String, bool) {
        self.account_signature_with(account_id, AccountConfig::primary_signature)
    }

    /// 查询指定账号配置的回复/转发默认签名，以及它是不是 HTML。
    pub(super) fn account_reply_signature(&self, account_id: u32) -> (String, bool) {
        self.account_signature_with(account_id, AccountConfig::reply_signature)
    }

    /// 确保写信自动补全有联系人缓存。
    pub(super) fn ensure_contacts_loaded(&mut self) {
        if !self.demo_mode && self.known_contacts.is_empty() {
            // 审计第 20 项：写信补全跟随自动收集开关。
            self.send_known_contacts_request(
                String::new(),
                self.prefs.contacts_auto_collect_senders,
            );
        }
    }

    // ---- WP-10-5：定时发送（Send Later） ----

    /// 定时发送下拉里的预设时间（今晚 / 明早 / 明天下午 / 周六 / 周一），
    /// 与 Snooze 共用同一份时间表（对齐原版 `src/ui/later.rs`）。
    pub(crate) fn compose_later_presets(&self) -> Vec<LaterPreset> {
        compose_schedule::later_presets()
    }

    /// 展开「自定义时间…」输入行，预填下一个整点。
    pub(crate) fn begin_custom_compose_schedule(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let at = (chrono::Local::now() + chrono::Duration::hours(1))
            .format("%Y-%m-%d %H:00")
            .to_string();
        self.compose_schedule_open = true;
        self.compose_schedule_error = None;
        self.compose_schedule_input
            .update(cx, |input, cx| input.set_value(at, window, cx));
        self.compose_schedule_input
            .focus_handle(cx)
            .focus(window, cx);
        cx.notify();
    }

    /// 确认手输的定时时间：解析成功后直接排入发件箱。
    pub(crate) fn confirm_custom_compose_schedule(&mut self, cx: &mut Context<Self>) {
        let text = self.compose_schedule_input.read(cx).value().to_string();
        match compose_schedule::parse_schedule_input(&text, chrono::Local::now()) {
            Ok(at) => {
                self.compose_schedule_error = None;
                self.send_compose_scheduled(at, cx);
            }
            Err(message) => {
                self.compose_schedule_error = Some(SharedString::from(message));
                cx.notify();
            }
        }
    }

    /// 收起自定义时间输入行（不影响已排期的邮件）。
    pub(crate) fn cancel_custom_compose_schedule(&mut self, cx: &mut Context<Self>) {
        self.compose_schedule_open = false;
        self.compose_schedule_error = None;
        cx.notify();
    }

    /// WP-10-5 拖拽上传附件：把拖进写信区的文件追加到附件列表。
    ///
    /// 目录直接忽略（拖一整个文件夹进来没有意义），同名/同路径的跳过，
    /// 避免重复拖入同一份文件把附件列表撑成一串重复项。
    pub(crate) fn attach_dropped_files(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let mut added: Vec<String> = Vec::new();
        for path in paths {
            if path.is_dir() {
                continue;
            }
            let display = path.to_string_lossy().to_string();
            if display.is_empty() || self.compose_attachments.contains(&display) {
                continue;
            }
            self.compose_attachments.push(display.clone());
            added.push(display);
        }
        if !added.is_empty() {
            self.push_compose_or_main_toast(
                "compose-attach-drop",
                ToastKind::Success,
                format!("已添加 {} 个附件", added.len()),
                None,
                cx,
            );
            self.cancel_draft_autosave();
            self.maybe_prompt_cloud_upload(&added, cx);
            cx.notify();
        }
    }

    // ---- 审计第 18 项：超大附件转存云盘（Nextcloud / WebDAV / S3 / Dropbox）并插入分享链接 ----

    /// 读取云盘账号凭据：Dropbox 走 OAuth Refresh Token，其余走按地址与用户名绑定的系统凭据。
    pub(super) fn load_cloud_account_secret(
        account: &config::CloudStorageAccount,
    ) -> Result<Option<String>, String> {
        if kitemail_mail_core::cloud_storage::CloudProviderKind::parse(&account.provider)
            == Some(kitemail_mail_core::cloud_storage::CloudProviderKind::Dropbox)
        {
            secrets::load_cloud_oauth_refresh_token(account.id)
        } else {
            secrets::load_cloud_secret_bound(account.id, &account.server_url, &account.username)
        }
    }

    /// 当前可用的云盘账号：首个已启用且关键字段配置完整的云存储账号。
    pub(super) fn ready_cloud_account(&self) -> Option<config::CloudStorageAccount> {
        self.prefs
            .cloud_accounts
            .iter()
            .find(|a| {
                a.enabled && kitemail_mail_core::cloud_storage::is_cloud_account_configured(a)
            })
            .cloned()
    }

    /// 附件统一入口的超阈值判断：本次新增附件合计体积超过自动上传阈值，
    /// 且配置了可用的云盘账号（含本地凭据）时，只挂出确认横幅
    /// （中文说明将上传并替换为分享链接），用户确认前不改动任何附件；
    /// 若账号缺少本地凭据，则提示前往云存储设置补全后再上传，不弹确认横幅。
    pub(crate) fn maybe_prompt_cloud_upload(
        &mut self,
        added_paths: &[String],
        cx: &mut Context<Self>,
    ) {
        if added_paths.is_empty() {
            return;
        }
        let Some(account) = self.ready_cloud_account() else {
            return;
        };
        let threshold_mb = self.prefs.cloud_auto_upload_threshold_mb;
        if threshold_mb == 0 {
            return;
        }
        let paths = added_paths.to_vec();
        let existing_paths = self.compose_cloud_prompt.clone().unwrap_or_default();
        let generation = self.compose_session.compose_session_generation;
        cx.spawn(async move |this, cx| {
            let paths_bg = paths.clone();
            let account_bg = account.clone();
            let (added_total_bytes, size_by_path, secret_res) = cx
                .background_executor()
                .spawn(async move {
                    let mut size_by_path = std::collections::HashMap::new();
                    for p in existing_paths.iter().chain(paths_bg.iter()) {
                        size_by_path
                            .entry(p.clone())
                            .or_insert_with(|| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0));
                    }
                    let added_total: u64 = paths_bg
                        .iter()
                        .map(|p| size_by_path.get(p).copied().unwrap_or(0))
                        .fold(0u64, u64::saturating_add);
                    let secret_res = Self::load_cloud_account_secret(&account_bg);
                    (added_total, size_by_path, secret_res)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.compose_session.compose_session_generation != generation {
                    return;
                }
                let has_ready_account = app
                    .ready_cloud_account()
                    .is_some_and(|cur| cur.id == account.id);
                if cloud_nextcloud::cloud_prompt_decision(
                    threshold_mb,
                    has_ready_account,
                    added_total_bytes,
                ) == CloudPromptDecision::Prompt
                {
                    match secret_res {
                        Ok(Some(_)) => {
                            let prompt = app.compose_cloud_prompt.get_or_insert_with(Vec::new);
                            if let Some(full_total) =
                                merge_cloud_prompt_paths_and_total(prompt, &paths, &size_by_path)
                            {
                                compose::seed_cloud_prompt_size_cache(prompt, full_total);
                            }
                            cx.notify();
                        }
                        Ok(None) => {
                            let is_dropbox =
                                kitemail_mail_core::cloud_storage::CloudProviderKind::parse(
                                    &account.provider,
                                ) == Some(
                                    kitemail_mail_core::cloud_storage::CloudProviderKind::Dropbox,
                                );
                            let msg = if is_dropbox {
                                format!(
                                    "云盘「{}」尚未完成 OAuth 授权，请前往「设置 → 云存储」完成授权后再上传",
                                    account.name
                                )
                            } else {
                                format!(
                                    "云盘「{}」尚未配置凭据，请前往「设置 → 云存储」补全凭据后再上传",
                                    account.name
                                )
                            };
                            app.push_compose_or_main_toast(
                                "compose-cloud-missing-secret",
                                ToastKind::Warning,
                                msg,
                                None,
                                cx,
                            );
                        }
                        Err(err) => {
                            app.push_compose_or_main_toast(
                                "compose-cloud-secret-error",
                                ToastKind::Warning,
                                format!("读取云盘「{}」凭据失败：{err}", account.name),
                                None,
                                cx,
                            );
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// 用户确认：逐个把待上传附件转存云盘（后台线程），确认前原附件一律保留。
    pub(crate) fn confirm_cloud_upload(&mut self, cx: &mut Context<Self>) {
        let Some(paths) = self.compose_cloud_prompt.take() else {
            return;
        };
        let Some(account) = self.ready_cloud_account() else {
            cx.notify();
            return;
        };
        let generation = self.compose_session.compose_session_generation;
        self.compose_cloud_busy += paths.len();
        for path in paths {
            self.spawn_cloud_upload(account.clone(), path, generation, cx);
        }
        cx.notify();
    }

    /// 用户取消：保留全部原附件并撤下提示条。
    pub(crate) fn dismiss_cloud_upload(&mut self, cx: &mut Context<Self>) {
        if self.compose_cloud_prompt.take().is_some() {
            cx.notify();
        }
    }

    /// 后台上传单个附件；成功后把分享链接追加到草稿正文并移除对应普通附件。
    ///
    /// 失败、取消或草稿会话已切换时保留原附件；过期上传结果（代际号不匹配）
    /// 一律丢弃，不触碰当前写信内容。
    pub(super) fn spawn_cloud_upload(
        &mut self,
        account: config::CloudStorageAccount,
        path: String,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let uploaded = Self::load_cloud_account_secret(&account)
                        .and_then(|secret| {
                            secret.ok_or_else(|| {
                                if kitemail_mail_core::cloud_storage::CloudProviderKind::parse(
                                    &account.provider,
                                ) == Some(
                                    kitemail_mail_core::cloud_storage::CloudProviderKind::Dropbox,
                                ) {
                                    "Dropbox 账号尚未完成 OAuth 授权，请到设置中重新授权"
                                        .to_string()
                                } else {
                                    "云账号尚未配置凭据，请到设置中补填".to_string()
                                }
                            })
                        })
                        .and_then(|secret| {
                            kitemail_mail_core::cloud_storage::upload_and_share_cloud_account(
                                &account,
                                &secret,
                                std::path::Path::new(&path),
                            )
                        });
                    (path, uploaded)
                })
                .await;
            let Ok(handle) = this.update(cx, |app, cx| {
                if !cloud_nextcloud::upload_result_is_stale(
                    generation,
                    app.compose_session.compose_session_generation,
                ) {
                    app.compose_cloud_busy = app.compose_cloud_busy.saturating_sub(1);
                    cx.notify();
                }
                app.compose_window.unwrap_or(app.window_handle)
            }) else {
                return;
            };
            let _ = handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |app, cx| {
                    let (path, result) = outcome;
                    // 草稿会话已切换：丢弃过期上传结果，不改动当前写信内容。
                    if cloud_nextcloud::upload_result_is_stale(
                        generation,
                        app.compose_session.compose_session_generation,
                    ) {
                        return;
                    }
                    match result {
                        Ok(share) => {
                            let before_len = app.compose_attachments.len();
                            app.compose_attachments.retain(|p| *p != path);
                            if app.compose_attachments.len() < before_len {
                                let line = cloud_nextcloud::compose_link_line(
                                    &share.file_name,
                                    &share.share_url,
                                    share.size_bytes,
                                );
                                let current = app.compose_body.read(cx).value().to_string();
                                let mut updated = current.trim_end().to_string();
                                if updated.is_empty() {
                                    updated = line;
                                } else {
                                    updated.push_str("\n\n");
                                    updated.push_str(&line);
                                }
                                app.compose_body
                                    .update(cx, |s, cx| s.set_value(updated, window, cx));
                                app.schedule_draft_autosave(cx);
                                app.push_compose_or_main_toast(
                                    "cloud-upload-done",
                                    ToastKind::Success,
                                    format!("已上传 {} 并插入分享链接", share.file_name),
                                    None,
                                    cx,
                                );
                            }
                        }
                        Err(err) => {
                            // 上传失败：保留原附件，仅给出明确提示。
                            app.push_compose_or_main_toast(
                                "cloud-upload-fail",
                                ToastKind::Error,
                                format!("云盘上传失败，已保留原附件：{err}"),
                                None,
                                cx,
                            );
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    // ---- 写信端翻译（全引擎 + 选目标语言 + 主题同步 + PGP 拦截） ----

    /// 当前写信逐封 OpenPGP 覆盖配置。
    pub(crate) fn compose_pgp_override(&self) -> kitemail_mail_core::pgp::OutboundPgpOverride {
        kitemail_mail_core::pgp::OutboundPgpOverride {
            sign: self.compose_session.pgp_sign_override,
            encrypt: self.compose_session.pgp_encrypt_override,
        }
    }

    /// 结合全局策略、当前发件人与逐封覆盖，解析实际生效的 `(签名, 加密, 策略)`。
    pub(crate) fn compose_effective_pgp_state(
        &self,
    ) -> (bool, bool, kitemail_mail_core::pgp::PgpOutboundPolicy) {
        let sender_email = RecipientPill::parse(&self.compose_from_display())
            .map(|p| p.address)
            .unwrap_or_else(|| self.compose_from_display());
        kitemail_mail_core::pgp::resolve_outbound_intent(
            &self.prefs,
            &sender_email,
            self.compose_pgp_override(),
        )
    }

    /// 切换本封邮件的 OpenPGP 签名覆盖开关（`Never` 策略下不可切换）。
    pub(crate) fn toggle_compose_pgp_sign(&mut self, cx: &mut Context<Self>) {
        let (current_sign, _, policy) = self.compose_effective_pgp_state();
        if policy == kitemail_mail_core::pgp::PgpOutboundPolicy::Never {
            return;
        }
        self.compose_session.pgp_sign_override = Some(!current_sign);
        cx.notify();
    }

    /// 切换本封邮件的 OpenPGP 加密覆盖开关（仅 `Auto` 策略下可自由切换）。
    pub(crate) fn toggle_compose_pgp_encrypt(&mut self, cx: &mut Context<Self>) {
        let (_, current_encrypt, policy) = self.compose_effective_pgp_state();
        if policy != kitemail_mail_core::pgp::PgpOutboundPolicy::Auto {
            return;
        }
        self.compose_session.pgp_encrypt_override = Some(!current_encrypt);
        cx.notify();
    }

    /// 判断当前写信是否将按 OpenPGP 策略加密发送（加密草稿严禁外发给第三方翻译服务）。
    fn is_compose_outbound_encrypted(&self) -> bool {
        let sender_email = RecipientPill::parse(&self.compose_from_display())
            .map(|p| p.address)
            .unwrap_or_else(|| self.compose_from_display());
        compose_outbound_encrypted(&self.prefs, &sender_email, self.compose_pgp_override())
    }

    fn compose_is_fresh_message(&self, subject: &str) -> bool {
        if !self.compose_session.compose_in_reply_to.trim().is_empty()
            || self.compose_session.pending_forward_msg_id.is_some()
            || self.compose_quoted_html.is_some()
        {
            return false;
        }
        let lower = subject.trim().to_ascii_lowercase();
        ![
            "re:",
            "re：",
            "fwd:",
            "fw:",
            "回复:",
            "回复：",
            "转发:",
            "转发：",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    }

    /// 写信端入口：拆出 `-- ` 签名块与引用分隔后的附言，按选定目标语言在后台翻译；
    /// 新邮件同时翻译主题，先出预览、用户确认才应用。
    pub(crate) fn request_compose_translation(
        &mut self,
        target_override: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let body = self.compose_body.read(cx).value().to_string();
        let quote_sep = self
            .compose_quoted_html
            .as_ref()
            .map(|q| q.separator.as_str());
        let (main, _tail) = split_compose_body_for_translation(&body, quote_sep);
        let encrypted = self.is_compose_outbound_encrypted();
        let cfg = kitemail_mail_core::translate::TranslateConfig::from_prefs(&self.prefs);
        let decision = kitemail_mail_core::translate::decide_config(
            &cfg,
            kitemail_mail_core::translate::Surface::Composer,
            true,
            target_override.as_deref(),
            encrypted,
            None,
            !main.trim().is_empty(),
        );
        match decision {
            kitemail_mail_core::translate::Decision::Blocked(reason) => {
                self.push_compose_or_main_toast(
                    "compose-translate-blocked",
                    ToastKind::Warning,
                    reason.message(),
                    None,
                    cx,
                );
            }
            kitemail_mail_core::translate::Decision::Plan(plan) => {
                self.compose_session.compose_translation_generation += 1;
                let generation = self.compose_session.compose_translation_generation;
                self.compose_session.last_compose_translate_target = Some(plan.target.clone());
                let raw_subject = self.compose_subject.read(cx).value().trim().to_string();
                let original_subject = (!raw_subject.is_empty()
                    && self.compose_is_fresh_message(&raw_subject))
                .then_some(raw_subject);
                self.compose_translation = Some(crate::ui::translate::ComposeTranslationState {
                    generation,
                    target: plan.target.clone(),
                    run: crate::ui::translate::ComposeRunState::Loading,
                    original_body: body,
                    translated_body: String::new(),
                    original_subject: original_subject.clone(),
                    translated_subject: None,
                    applied: false,
                });
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            kitemail_mail_core::translate::translate_compose_parts(
                                &plan,
                                &main,
                                original_subject.as_deref(),
                            )
                        })
                        .await;
                    let _ = this.update(cx, |app, cx| {
                        app.finish_compose_translation(generation, result, cx);
                    });
                })
                .detach();
                cx.notify();
            }
        }
    }

    /// 写信端回包：代际不匹配（写信会话已切换 / 又发起新请求）即丢弃；
    /// 成功时把签名块与引用块原样接回译文末尾，进入「先预览再应用」状态。
    pub(super) fn finish_compose_translation(
        &mut self,
        generation: u64,
        result: Result<(String, Option<String>), String>,
        cx: &mut Context<Self>,
    ) {
        let quote_sep = self
            .compose_quoted_html
            .as_ref()
            .map(|q| q.separator.clone());
        let Some(state) = self.compose_translation.as_mut() else {
            return;
        };
        if state.generation != generation {
            return;
        }
        state.run = match result {
            Ok((text, subj)) => {
                let (_, tail) =
                    split_compose_body_for_translation(&state.original_body, quote_sep.as_deref());
                let full_body = reattach_compose_tail(&text, &tail);
                state.translated_body = full_body.clone();
                state.translated_subject = subj.clone();
                crate::ui::translate::ComposeRunState::Done {
                    body: full_body,
                    subject: subj,
                }
            }
            Err(err) => crate::ui::translate::ComposeRunState::Failed(err),
        };
        cx.notify();
    }

    /// 应用译文：替换写信正文及可选主题；签名与引用保留原样，原文保存在状态供撤销。
    pub(crate) fn apply_compose_translation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut state) = self.compose_translation.clone() else {
            return;
        };
        if state.applied {
            return;
        }
        let crate::ui::translate::ComposeRunState::Done {
            body: translated,
            subject: translated_subject,
        } = state.run.clone()
        else {
            return;
        };
        if translated.is_empty() {
            return;
        }
        state.applied = true;
        self.compose_translation = Some(state);
        self.compose_body
            .update(cx, |s, cx| s.set_value(translated, window, cx));
        if let Some(subj) = translated_subject.filter(|s| !s.trim().is_empty()) {
            self.compose_subject
                .update(cx, |s, cx| s.set_value(subj, window, cx));
        }
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 撤销：把写信正文与主题恢复为翻译前的原文（译文卡片保留，可再次应用）。
    pub(crate) fn undo_compose_translation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.compose_translation.as_ref() else {
            return;
        };
        if !state.applied {
            return;
        }
        let original = state.original_body.clone();
        let original_subject = state.original_subject.clone();
        if let Some(state) = self.compose_translation.as_mut() {
            state.applied = false;
        }
        self.compose_body
            .update(cx, |s, cx| s.set_value(original, window, cx));
        if let Some(subj) = original_subject {
            self.compose_subject
                .update(cx, |s, cx| s.set_value(subj, window, cx));
        }
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 放弃写信端译文预览。
    pub(crate) fn dismiss_compose_translation(&mut self, cx: &mut Context<Self>) {
        if self.compose_translation.take().is_some() {
            cx.notify();
        }
    }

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

    pub(super) fn begin_compose_session(&mut self, split: bool, cx: &mut Context<Self>) {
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
    pub(super) fn on_compose_split_drag_move(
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
    pub(super) fn finish_compose_session(&mut self, cx: &mut Context<Self>) {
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
    pub(super) fn close_compose_window(&mut self, cx: &mut Context<Self>) {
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
    pub(super) fn begin_compose_autosave_tracking(&mut self) {
        self.compose_session.compose_autosave_generation += 1;
        self.compose_session.compose_autosave_dirty = false;
        self.compose_session.compose_autosave_pending = false;
        self.compose_session.compose_autosaved_new = false;
        self.compose_autosaved_at = None;
    }

    /// 离开写信流程（发送 / 取消 / 存草稿退出）时清除挂起的自动保存。
    pub(super) fn cancel_draft_autosave(&mut self) {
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
    pub(super) fn autosave_draft_now(&mut self, cx: &mut Context<Self>) {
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
    pub(super) fn start_reply_with(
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

    /// 点击收件人联系人补全建议项：补全当前段并立即转成胶囊。
    pub(crate) fn apply_contact_suggestion(
        &mut self,
        field: ComposeAddressField,
        contact: &KnownContact,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.compose_field_input(field);
        let current = target.read(cx).value().to_string();
        let next = apply_contact_completion(&current, contact);
        target.update(cx, |s, cx| s.set_value(next, window, cx));
        self.clear_compose_autocomplete();
        self.commit_recipient_typed(field, window, cx);
    }

    /// 清空 Cc / Bcc 输入（新写信 / 回复 / 转发入口共用）。
    pub(super) fn clear_compose_cc_bcc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_recipient_field(ComposeAddressField::Cc, window, cx);
        self.clear_recipient_field(ComposeAddressField::Bcc, window, cx);
        self.compose_show_cc_bcc = false;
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
                        let tpl = kitemail_mail_core::merge::Letter {
                            to: app.compose_to.read(cx).value().to_string(),
                            cc: app.compose_cc.read(cx).value().to_string(),
                            bcc: app.compose_bcc.read(cx).value().to_string(),
                            reply_to: String::new(),
                            subject: app.compose_subject.read(cx).value().to_string(),
                            body: app.compose_body.read(cx).value().to_string(),
                        };
                        let generated = table.generate_all(&tpl, false);
                        if let Some(first) = generated.first() {
                            if !first.to.trim().is_empty() {
                                app.compose_to
                                    .update(cx, |s, cx| s.set_value(first.to.clone(), window, cx));
                            }
                            if !first.subject.trim().is_empty() {
                                app.compose_subject.update(cx, |s, cx| {
                                    s.set_value(first.subject.clone(), window, cx)
                                });
                            }
                            if !first.body.trim().is_empty() {
                                app.compose_body.update(cx, |s, cx| {
                                    s.set_value(first.body.clone(), window, cx)
                                });
                            }
                        }
                        app.compose_autosaved_at = Some(
                            format!("已合并 CSV（{} 行，字段：{cols}）", generated.len()).into(),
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
        self.send_compose_inner(true, None, origin, Some(window), cx);
    }

    pub(crate) fn send_compose_in_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.send_compose_inner(true, None, SendOrigin::ComposeWindow, Some(window), cx);
    }

    pub(crate) fn send_compose_forced(&mut self, cx: &mut Context<Self>) {
        let origin = if self.compose_detached {
            SendOrigin::ComposeWindow
        } else {
            SendOrigin::MainWindow
        };
        self.send_compose_inner(false, None, origin, None, cx);
    }

    /// WP-10-5 定时发送：走与立即发送完全相同的校验，只是把到期时间换成用户
    /// 挑的那一刻，并且不进入撤销发送倒计时。
    pub(crate) fn send_compose_scheduled(&mut self, at: i64, cx: &mut Context<Self>) {
        let origin = if self.compose_detached {
            SendOrigin::ComposeWindow
        } else {
            SendOrigin::MainWindow
        };
        self.send_compose_inner(true, Some(at), origin, None, cx);
    }

    pub(super) fn send_compose_inner(
        &mut self,
        check_attachments: bool,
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
        self.compose_field_errors.clear();
        let to = self.compose_field_text(ComposeAddressField::To, cx);
        let cc = self.compose_field_text(ComposeAddressField::Cc, cx);
        let bcc = self.compose_field_text(ComposeAddressField::Bcc, cx);
        let subject = self.compose_subject.read(cx).value().to_string();
        let body = self.compose_body.read(cx).value().to_string();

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
                if let Some(win) = window {
                    self.compose_from.focus_handle(cx).focus(win, cx);
                }
            }
            cx.notify();
            return;
        }
        if let Some(problem) = self.compose_reply_to_problem(cx) {
            self.compose_field_errors.reply_to = Some(SharedString::from(problem));
            self.compose_show_cc_bcc = true;
            if let Some(win) = window {
                self.compose_reply_to.focus_handle(cx).focus(win, cx);
            }
            cx.notify();
            return;
        }
        if !self.demo_mode {
            if let Some(problem) = Self::validate_recipient_field_value(&to, "收件人", true) {
                self.compose_field_errors.to = Some(SharedString::from(problem));
                if let Some(win) = window {
                    self.compose_to.focus_handle(cx).focus(win, cx);
                }
                cx.notify();
                return;
            }
            if let Some(problem) = Self::validate_recipient_field_value(&cc, "抄送", false) {
                self.compose_field_errors.cc = Some(SharedString::from(problem));
                self.compose_show_cc_bcc = true;
                if let Some(win) = window {
                    self.compose_cc.focus_handle(cx).focus(win, cx);
                }
                cx.notify();
                return;
            }
            if let Some(problem) = Self::validate_recipient_field_value(&bcc, "密送", false) {
                self.compose_field_errors.bcc = Some(SharedString::from(problem));
                self.compose_show_cc_bcc = true;
                if let Some(win) = window {
                    self.compose_bcc.focus_handle(cx).focus(win, cx);
                }
                cx.notify();
                return;
            }
        }
        if check_attachments && self.compose_attachments.is_empty() {
            if let Some(keyword) = detect_attachment_reminder(
                &subject,
                &body,
                &self.prefs.attachment_reminder_keywords,
            ) {
                self.compose_attachment_reminder = Some(keyword);
                cx.notify();
                return;
            }
        }
        self.compose_attachment_reminder = None;

        let delay_secs = self.prefs.undo_send_secs.min(30) as u8;
        let timing = if let Some(at) = schedule_at {
            if at <= chrono::Local::now().timestamp() {
                self.compose_schedule_error =
                    Some(SharedString::from("定时发送时间必须晚于当前时间"));
                cx.notify();
                return;
            }
            SendTiming::ScheduledAt(at)
        } else if delay_secs == 0 {
            SendTiming::Immediate
        } else {
            SendTiming::DelaySecs(delay_secs)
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
                body,
                in_reply_to: self.compose_session.compose_in_reply_to.clone(),
                from_addr: self.compose_from_addr.clone(),
                reply_to: self.compose_reply_to.read(cx).value().to_string(),
                body_format: self.compose_format.as_str().to_string(),
                body_html: self.compose_body_html(cx),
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
        self.compose_quoted_html = None;
        // F-4：发送即清除挂起的自动保存（草稿由发送流程交接删除，不再落库）。
        self.cancel_draft_autosave();
        self.compose_session.compose_autosaved_new = false;
        self.compose_autosaved_at = None;
        // WP-10-4：发出后分屏 / 独立写信窗口一并收起，回到阅读器。
        self.finish_compose_session(cx);
        self.right_mode = RightPaneMode::Reader;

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

    pub(super) fn ensure_send_ticker(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn handle_restored_draft_from_undo(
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

    pub(super) fn restore_pending_send_to_compose(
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
        self.compose_format = ComposeFormat::from_str_lossy(&draft.body_format);
        self.compose_quoted_html = None;
        self.compose_body
            .update(cx, |s, cx| s.set_value(draft.body.clone(), window, cx));
        self.compose_confirm_discard = false;
        // WP-10-4：撤销发送回填的邮件整栏呈现（没有原邮件可对照）。
        self.begin_compose_session(false, cx);
        self.right_mode = RightPaneMode::Compose;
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
    pub(super) fn sync_compose_preview_webview(&mut self, window: &Window, cx: &mut Context<Self>) {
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

/// 拆分发件人字段为 (显示名, 邮箱)：`"Marcus Chen <marcus@x>"` →
/// `("Marcus Chen", "marcus@x")`；无尖括号时整体为显示名。
pub(crate) fn split_sender(sender: &str) -> (String, String) {
    if let (Some(open), Some(close)) = (sender.find('<'), sender.rfind('>')) {
        if close > open {
            let name = sender[..open].trim().to_string();
            let email = sender[open + 1..close].trim().to_string();
            return (name, email);
        }
    }
    (sender.trim().to_string(), String::new())
}

/// 若账号配置了非空签名，则按是否需要 `-- ` 分隔符格式化后插入正文末尾（新建草稿用）。
pub(super) fn append_signature_with_dashes(
    body: &str,
    signature: &str,
    is_html: bool,
    with_dashes: bool,
    format: ComposeFormat,
) -> String {
    let block = signature::signature_for(format, signature, is_html, with_dashes);
    if block.is_empty() {
        return body.to_string();
    }
    if body.is_empty() {
        format!("\n\n{block}")
    } else {
        format!("{}\n\n{block}", body.trim_end_matches('\n'))
    }
}

/// 切换写信账号时把正文里原有的旧签名块替换为新账号的签名块。
pub(super) fn swap_signature_in_body(
    body: &str,
    old_sig_block: &str,
    new_sig_block: &str,
    is_reply_or_forward: bool,
    above_quote: bool,
) -> String {
    if !old_sig_block.is_empty() {
        if let Some(pos) = body.rfind(old_sig_block) {
            let before = &body[..pos];
            let after = &body[pos + old_sig_block.len()..];
            if new_sig_block.is_empty() {
                let before_trimmed = before.trim_end_matches('\n');
                let after_trimmed = after.trim_start_matches('\n');
                return match (before_trimmed.is_empty(), after_trimmed.is_empty()) {
                    (true, true) => String::new(),
                    (true, false) => format!("\n\n{after_trimmed}"),
                    (false, true) => before_trimmed.to_string(),
                    (false, false) => format!("{before_trimmed}\n\n{after_trimmed}"),
                };
            }
            return format!("{before}{new_sig_block}{after}");
        }
    }
    if new_sig_block.is_empty() {
        return body.to_string();
    }
    if body.trim().is_empty() {
        return format!("\n\n{new_sig_block}");
    }
    if is_reply_or_forward && above_quote {
        return format!("\n\n{new_sig_block}\n\n{}", body.trim_start_matches('\n'));
    }
    format!("{}\n\n{new_sig_block}", body.trim_end_matches('\n'))
}

/// D-04：判定指定发件人 + 逐封覆盖后是否将按 OpenPGP 加密外发（供写信端翻译拦截与单测共用）。
pub(crate) fn compose_outbound_encrypted(
    prefs: &kitemail_mail_core::config::AppPreferences,
    sender_email: &str,
    override_opts: kitemail_mail_core::pgp::OutboundPgpOverride,
) -> bool {
    let (_, encrypt, _) =
        kitemail_mail_core::pgp::resolve_outbound_intent(prefs, sender_email, override_opts);
    encrypt
}

/// 若账号配置了非空签名，则使用标准 `-- \n` 分隔符将其插入正文末尾。
#[cfg(test)]
pub(crate) fn append_signature(body: &str, signature: &str) -> String {
    append_signature_with_dashes(body, signature, false, true, ComposeFormat::Rich)
}

/// 回复/转发时按设置决定将签名置于引用正文之前或邮件最末尾。
pub(super) fn insert_signature_with_quote(
    quote_block: &str,
    signature: &str,
    is_html: bool,
    above_quote: bool,
    with_dashes: bool,
    format: ComposeFormat,
) -> String {
    let block = signature::signature_for(format, signature, is_html, with_dashes);
    if block.is_empty() {
        return quote_block.to_string();
    }
    if above_quote {
        format!("\n\n{block}\n\n{}", quote_block.trim_start_matches('\n'))
    } else {
        format!("{}\n\n{block}", quote_block.trim_end_matches('\n'))
    }
}

/// 判断写信表单是否存在未保存内容（任意地址/主题/正文非空或有附件）。
pub(crate) fn has_unsaved_compose_content(
    to: &str,
    cc: &str,
    bcc: &str,
    subject: &str,
    body: &str,
    attachment_count: usize,
) -> bool {
    !to.trim().is_empty()
        || !cc.trim().is_empty()
        || !bcc.trim().is_empty()
        || !subject.trim().is_empty()
        || !body.trim().is_empty()
        || attachment_count > 0
}

/// 根据收件人输入框最后一段（最后一个逗号后）过滤匹配的已知联系人，最多返回 `max_items` 条。
pub(crate) fn filter_contact_suggestions<'a>(
    input: &str,
    contacts: &'a [KnownContact],
    max_items: usize,
) -> Vec<&'a KnownContact> {
    if max_items == 0 {
        return Vec::new();
    }
    let parts: Vec<&str> = input.split(',').collect();
    let Some(last) = parts.last() else {
        return Vec::new();
    };
    let token = last.trim().to_lowercase();
    if token.is_empty() {
        return Vec::new();
    }
    // 排除前面已输入的邮箱，避免重复建议。
    let existing: HashSet<String> = parts[..parts.len().saturating_sub(1)]
        .iter()
        .map(|p| {
            let (_, email) = split_sender(p);
            if email.is_empty() {
                p.trim().to_lowercase()
            } else {
                email.to_lowercase()
            }
        })
        .filter(|s| !s.is_empty())
        .collect();

    contacts
        .iter()
        .filter(|c| !existing.contains(&c.email.to_lowercase()))
        .filter(|c| {
            c.name.to_lowercase().contains(&token) || c.email.to_lowercase().contains(&token)
        })
        .take(max_items)
        .collect()
}

/// 将选中的联系人补全到当前收件人输入字符串末尾，并追加 `, `。
pub(crate) fn apply_contact_completion(current: &str, contact: &KnownContact) -> String {
    let formatted = if contact.name.trim().is_empty() {
        contact.email.clone()
    } else {
        format!("{} <{}>", contact.name.trim(), contact.email)
    };
    let mut parts: Vec<String> = current.split(',').map(|p| p.trim().to_string()).collect();
    if !parts.is_empty() {
        parts.pop();
    }
    parts.retain(|p| !p.is_empty());
    parts.push(formatted);
    format!("{}, ", parts.join(", "))
}

/// 计算收件人自动补全下拉列表的上下键目标下标（未选中时 `↓` 选首项、`↑` 选末项，已选中时循环移动）。
pub(crate) fn next_autocomplete_index(
    current: Option<usize>,
    len: usize,
    delta: isize,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if delta == 0 {
        return current.map(|idx| idx.min(len - 1));
    }
    match current {
        None => {
            if delta > 0 {
                Some(0)
            } else {
                Some(len - 1)
            }
        }
        Some(idx) => {
            let clamped = idx.min(len - 1) as isize;
            Some((clamped + delta).rem_euclid(len as isize) as usize)
        }
    }
}

/// 计算方向键切换上一封 / 下一封邮件的目标索引。
/// B-2：演示模式合成 .eml 内容（信头 + 正文；非严格 RFC，仅用于演示导出链路）。
pub(crate) fn compose_demo_eml(detail: &MessageDetail) -> Vec<u8> {
    let eml = format!(
        "From: {}\r\nTo: {}\r\nSubject: {}\r\nDate: {}\r\nMessage-ID: {}\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\n{}",
        detail.sender,
        detail.recipients,
        detail.subject,
        detail.date_display,
        detail.rfc_message_id,
        detail.body_text,
    );
    eml.into_bytes()
}

/// 合并待上传云盘的附件列表，并按已有大小映射计算全部已挂载文件的总字节数；
/// 若存在未统计到的路径则返回 `None`（交由渲染缓存后台补算）。
pub(super) fn merge_cloud_prompt_paths_and_total(
    prompt: &mut Vec<String>,
    new_paths: &[String],
    size_by_path: &std::collections::HashMap<String, u64>,
) -> Option<u64> {
    for path in new_paths {
        if !prompt.iter().any(|existing| existing == path) {
            prompt.push(path.clone());
        }
    }
    let mut total = 0u64;
    for path in prompt.iter() {
        let bytes = size_by_path.get(path).copied()?;
        total = total.saturating_add(bytes);
    }
    Some(total)
}

/// 拆分写信待翻译正文与应原样保留的尾巴（`-- ` 签名块及/或原邮件引用分隔符之后的内容）。
pub(crate) fn split_compose_body_for_translation(
    body: &str,
    quote_separator: Option<&str>,
) -> (String, String) {
    let quote_idx = quote_separator
        .filter(|sep| !sep.is_empty())
        .and_then(|sep| body.find(sep));
    let head_limit = quote_idx.unwrap_or(body.len());
    let head = &body[..head_limit];
    let (main, sig) = kitemail_mail_core::translate::split_signature(head);
    let quote_tail = &body[head_limit..];
    let mut tail = String::new();
    if let Some(s) = sig {
        tail.push_str(&s);
    }
    if !quote_tail.is_empty() {
        if !tail.is_empty() && !tail.ends_with('\n') && !quote_tail.starts_with('\n') {
            tail.push('\n');
        }
        tail.push_str(quote_tail);
    }
    (main, tail)
}

/// 将翻译后的正文与原样保留的签名/引用尾巴拼回完整写信正文。
pub(crate) fn reattach_compose_tail(translated_main: &str, tail: &str) -> String {
    let mut out = translated_main.trim_end().to_string();
    let trimmed_tail = tail.trim_start_matches('\n');
    if !trimmed_tail.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(trimmed_tail);
    }
    out
}

fn default_alias_identity_for_account(account: &AccountConfig) -> Option<(String, String)> {
    account
        .aliases
        .iter()
        .find(|a| a.is_default && !a.email.trim().is_empty())
        .map(|a| (format_identity(&a.name, &a.email), a.reply_to.clone()))
}

fn matching_recipient_alias_for_account(
    account: &AccountConfig,
    recipients: &str,
) -> Option<(String, String)> {
    let recipient_emails: Vec<String> = recipients
        .split([',', ';'])
        .filter_map(|part| RecipientPill::parse(part).filter(|p| p.valid))
        .map(|p| p.address.trim().to_ascii_lowercase())
        .collect();
    if recipient_emails.is_empty() {
        return None;
    }
    account
        .aliases
        .iter()
        .find(|a| {
            let email = a.email.trim();
            !email.is_empty()
                && recipient_emails
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(email))
        })
        .map(|a| (format_identity(&a.name, &a.email), a.reply_to.clone()))
}

#[allow(clippy::too_many_arguments)]
fn resolve_new_compose_account_id(
    accounts: &[AccountConfig],
    compose_default_from: &str,
    current_view: CurrentView,
    selected_folder_id: u32,
    folders_by_account: &BTreeMap<u32, Vec<FolderSummary>>,
    selected_message: Option<&MessageDetail>,
    current_page_items: &[MessageSummary],
    selected_message_ids: &HashSet<u32>,
) -> u32 {
    let is_enabled = |id: u32| accounts.iter().any(|a| a.id == id && a.enabled);
    if !compose_default_from.trim().is_empty() {
        if let Some(acc) = accounts
            .iter()
            .find(|a| a.enabled && a.email.eq_ignore_ascii_case(compose_default_from.trim()))
        {
            return acc.id;
        }
    }
    if current_view == CurrentView::AccountFolder {
        if let Some((&account_id, _)) = folders_by_account
            .iter()
            .find(|(&aid, fs)| is_enabled(aid) && fs.iter().any(|f| f.id == selected_folder_id))
        {
            return account_id;
        }
    }
    if let Some(msg) = selected_message {
        if is_enabled(msg.account_id) {
            return msg.account_id;
        }
    }
    if let Some(msg) = current_page_items
        .iter()
        .find(|m| selected_message_ids.contains(&m.id) && is_enabled(m.account_id))
    {
        return msg.account_id;
    }
    accounts
        .iter()
        .find(|a| a.enabled)
        .or_else(|| accounts.first())
        .map(|a| a.id)
        .unwrap_or(1)
}

#[cfg(test)]
mod compose_translate_tests {
    use super::*;

    #[test]
    fn split_and_reattach_keep_signature_and_quote_intact() {
        let sep = "\n--- 原始邮件 ---\n";
        let body = "你好，请查看。 \n\n--\nAlice\n--- 原始邮件 ---\nOn Mon, Bob wrote:\n> Hi";
        let (main, tail) = split_compose_body_for_translation(body, Some(sep));
        assert_eq!(main, "你好，请查看。 ");
        assert!(tail.contains("--\nAlice"));
        assert!(tail.contains("--- 原始邮件 ---\nOn Mon, Bob wrote:\n> Hi"));
        let rebuilt = reattach_compose_tail("Hello, please check.", &tail);
        assert!(rebuilt.starts_with("Hello, please check.\n\n--\nAlice"));
        assert!(rebuilt.contains("--- 原始邮件 ---\nOn Mon, Bob wrote:\n> Hi"));
    }

    #[test]
    fn default_alias_and_recipient_alias_resolution() {
        use kitemail_mail_core::config::SendAsAlias;

        let acc = AccountConfig {
            id: 1,
            email: "main@example.com".to_string(),
            aliases: vec![
                SendAsAlias {
                    name: "Sales".to_string(),
                    email: "sales@example.com".to_string(),
                    reply_to: "reply-sales@example.com".to_string(),
                    is_default: false,
                },
                SendAsAlias {
                    name: "Support".to_string(),
                    email: "support@example.com".to_string(),
                    reply_to: "reply-support@example.com".to_string(),
                    is_default: true,
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            default_alias_identity_for_account(&acc),
            Some((
                "Support <support@example.com>".to_string(),
                "reply-support@example.com".to_string()
            ))
        );
        assert_eq!(
            matching_recipient_alias_for_account(
                &acc,
                "Other <other@example.com>, sales@example.com"
            ),
            Some((
                "Sales <sales@example.com>".to_string(),
                "reply-sales@example.com".to_string()
            ))
        );
        assert_eq!(
            matching_recipient_alias_for_account(&acc, "someone@example.com"),
            None
        );
    }

    #[test]
    fn resolve_new_compose_account_uses_viewed_account_when_default_from_empty() {
        let acc1 = AccountConfig {
            id: 1,
            email: "a@example.com".to_string(),
            enabled: true,
            ..Default::default()
        };
        let acc2 = AccountConfig {
            id: 2,
            email: "b@example.com".to_string(),
            enabled: true,
            ..Default::default()
        };
        let accounts = vec![acc1, acc2];

        let mut folders_by_account = BTreeMap::new();
        folders_by_account.insert(
            2,
            vec![FolderSummary {
                id: 20,
                account_id: 2,
                name: "INBOX".to_string(),
                path: "INBOX".to_string(),
                unread_count: 0,
                total_count: 1,
                has_more_remote: false,
            }],
        );

        // 1. 当前选中账号文件夹 -> 自动使用该账号
        assert_eq!(
            resolve_new_compose_account_id(
                &accounts,
                "",
                CurrentView::AccountFolder,
                20,
                &folders_by_account,
                None,
                &[],
                &HashSet::new(),
            ),
            2
        );

        // 2. 统一收件箱下选中了属于账号 2 的邮件 -> 自动使用账号 2
        let mut detail = MessageDetail {
            id: 99,
            account_id: 2,
            folder_id: 20,
            folder_path: "INBOX".to_string(),
            uid: 1,
            rfc_message_id: String::new(),
            sender: "s@example.com".to_string(),
            recipients: "b@example.com".to_string(),
            cc: String::new(),
            subject: "Hi".to_string(),
            date_ts: 0,
            date_display: String::new(),
            body_text: String::new(),
            body_html: None,
            flagged: false,
            attachments: Vec::new(),
            thread_messages: Vec::new(),
            unsubscribe_url: None,
            unsubscribe_one_click: false,
            auth_results: None,
            receipt: None,
            receipt_answer: None,
            sender_check: None,
            pgp_status: Default::default(),
        };
        assert_eq!(
            resolve_new_compose_account_id(
                &accounts,
                "",
                CurrentView::UnifiedInbox,
                0,
                &folders_by_account,
                Some(&detail),
                &[],
                &HashSet::new(),
            ),
            2
        );

        // 3. 显式配置了 compose_default_from -> 优先使用配置值
        detail.account_id = 2;
        assert_eq!(
            resolve_new_compose_account_id(
                &accounts,
                "a@example.com",
                CurrentView::UnifiedInbox,
                0,
                &folders_by_account,
                Some(&detail),
                &[],
                &HashSet::new(),
            ),
            1
        );

        // 4. 无选中且无默认配置 -> 回落首个启用账号
        assert_eq!(
            resolve_new_compose_account_id(
                &accounts,
                "",
                CurrentView::UnifiedInbox,
                0,
                &folders_by_account,
                None,
                &[],
                &HashSet::new(),
            ),
            1
        );
    }

    #[test]
    fn ready_cloud_account_predicate_supports_all_four_providers() {
        use kitemail_mail_core::cloud_storage::is_cloud_account_configured;

        let nextcloud = config::CloudStorageAccount {
            id: 1,
            provider: "Nextcloud".to_string(),
            name: "NC".to_string(),
            server_url: "https://cloud.example.com".to_string(),
            username: "alice".to_string(),
            bucket_or_path: "/Mail".to_string(),
            enabled: true,
        };
        let webdav = config::CloudStorageAccount {
            id: 2,
            provider: "WebDAV".to_string(),
            name: "DAV".to_string(),
            server_url: "https://dav.example.com".to_string(),
            username: "alice".to_string(),
            bucket_or_path: "/Mail|https://dl.example.com".to_string(),
            enabled: true,
        };
        let s3 = config::CloudStorageAccount {
            id: 3,
            provider: "S3".to_string(),
            name: "S3".to_string(),
            server_url: "https://s3.example.com".to_string(),
            username: "AKIAEXAMPLE".to_string(),
            bucket_or_path: "my-bucket@us-east-1/mail".to_string(),
            enabled: true,
        };
        let dropbox = config::CloudStorageAccount {
            id: 4,
            provider: "Dropbox".to_string(),
            name: "Dropbox".to_string(),
            server_url: String::new(),
            username: "dbx_app_key".to_string(),
            bucket_or_path: "/Mail".to_string(),
            enabled: true,
        };

        assert!(is_cloud_account_configured(&nextcloud));
        assert!(is_cloud_account_configured(&webdav));
        assert!(is_cloud_account_configured(&s3));
        assert!(is_cloud_account_configured(&dropbox));

        let mut s3_missing_bucket = s3.clone();
        s3_missing_bucket.bucket_or_path.clear();
        assert!(!is_cloud_account_configured(&s3_missing_bucket));

        let mut dropbox_missing_app_key = dropbox.clone();
        dropbox_missing_app_key.username.clear();
        assert!(!is_cloud_account_configured(&dropbox_missing_app_key));

        let mut webdav_bad_url = webdav.clone();
        webdav_bad_url.server_url = "http://dav.example.com".to_string();
        assert!(!is_cloud_account_configured(&webdav_bad_url));

        let mut disabled_nextcloud = nextcloud.clone();
        disabled_nextcloud.enabled = false;
        let accounts = [disabled_nextcloud, webdav, s3, dropbox];
        let selected = accounts
            .iter()
            .find(|a| a.enabled && is_cloud_account_configured(a));
        assert_eq!(selected.map(|a| a.id), Some(2));
    }
}
