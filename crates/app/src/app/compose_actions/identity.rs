use crate::app::*;

impl HylkiApp {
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
    pub(in crate::app) fn reset_compose_identity(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(in crate::app) fn apply_matching_recipient_alias(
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

    pub(in crate::app) fn compose_signature_for_account(&self, account_id: u32) -> (String, bool) {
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
    pub(in crate::app) fn restore_compose_identity(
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
}

pub(super) fn default_alias_identity_for_account(
    account: &AccountConfig,
) -> Option<(String, String)> {
    account
        .aliases
        .iter()
        .find(|a| a.is_default && !a.email.trim().is_empty())
        .map(|a| (format_identity(&a.name, &a.email), a.reply_to.clone()))
}

pub(super) fn matching_recipient_alias_for_account(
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
pub(super) fn resolve_new_compose_account_id(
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
