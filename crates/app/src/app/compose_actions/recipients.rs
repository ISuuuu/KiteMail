use crate::app::*;

impl HylkiApp {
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

    pub(in crate::app) fn compose_pills_mut(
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
    pub(in crate::app) fn push_recipient_pill(
        &mut self,
        field: ComposeAddressField,
        raw: &str,
    ) -> bool {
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
    pub(in crate::app) fn on_recipient_input_event(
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
    pub(in crate::app) fn set_recipient_field_text(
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
    pub(in crate::app) fn clear_recipient_field(
        &mut self,
        field: ComposeAddressField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_recipient_field_text(field, "", window, cx);
    }

    pub(in crate::app) fn account_signature_with(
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
    pub(in crate::app) fn account_signature(&self, account_id: u32) -> (String, bool) {
        self.account_signature_with(account_id, AccountConfig::primary_signature)
    }

    /// 查询指定账号配置的回复/转发默认签名，以及它是不是 HTML。
    pub(in crate::app) fn account_reply_signature(&self, account_id: u32) -> (String, bool) {
        self.account_signature_with(account_id, AccountConfig::reply_signature)
    }

    /// 确保写信自动补全有联系人缓存。
    pub(in crate::app) fn ensure_contacts_loaded(&mut self) {
        if !self.demo_mode && self.known_contacts.is_empty() {
            // 审计第 20 项：写信补全跟随自动收集开关。
            self.send_known_contacts_request(
                String::new(),
                self.prefs.contacts_auto_collect_senders,
            );
        }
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
    pub(in crate::app) fn clear_compose_cc_bcc(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_recipient_field(ComposeAddressField::Cc, window, cx);
        self.clear_recipient_field(ComposeAddressField::Bcc, window, cx);
        self.compose_show_cc_bcc = false;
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
pub(in crate::app) fn append_signature_with_dashes(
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
pub(in crate::app) fn swap_signature_in_body(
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

/// 若账号配置了非空签名，则使用标准 `-- \n` 分隔符将其插入正文末尾。
#[cfg(test)]
pub(crate) fn append_signature(body: &str, signature: &str) -> String {
    append_signature_with_dashes(body, signature, false, true, ComposeFormat::Rich)
}

/// 回复/转发时按设置决定将签名置于引用正文之前或邮件最末尾。
pub(in crate::app) fn insert_signature_with_quote(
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
