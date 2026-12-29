use crate::app::*;

impl HylkiApp {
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
            || self
                .compose_session
                .compose_html
                .contains("data-km-quote=\"1\"")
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

    /// 写信端入口：按 `data-km-sig` / `data-km-quote` 切出正文 HTML 并提取纯文本翻译；
    /// 新邮件同时翻译主题，先出预览、用户确认才应用，签名与原邮件 HTML 引用原样保留。
    pub(crate) fn request_compose_translation(
        &mut self,
        target_override: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.drain_compose_editor_changes();
        let full_html = self.compose_current_html(cx);
        let (main_html, _tail_html) = split_compose_html_for_translation(&full_html);
        let main = kitemail_mail_core::markup::html_to_plain(&main_html);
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
                    original_body: full_html,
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
    /// 成功时把翻译文本转为 HTML 并接回原始签名/引用 HTML 尾巴。
    pub(in crate::app) fn finish_compose_translation(
        &mut self,
        generation: u64,
        result: Result<(String, Option<String>), String>,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.compose_translation.as_mut() else {
            return;
        };
        if state.generation != generation {
            return;
        }
        state.run = match result {
            Ok((text, subj)) => {
                let (main_html, tail_html) =
                    split_compose_html_for_translation(&state.original_body);
                let preserved_imgs = extract_img_tags_from_html(&main_html);
                let mut translated_main_html = kitemail_mail_core::markup::plain_to_html(&text);
                if !preserved_imgs.is_empty() {
                    translated_main_html.push_str("<div>");
                    translated_main_html.push_str(&preserved_imgs);
                    translated_main_html.push_str("</div>");
                }
                let full_translated_html = if tail_html.is_empty() {
                    translated_main_html
                } else {
                    format!("{translated_main_html}<div><br></div>{tail_html}")
                };
                state.translated_body = full_translated_html;
                state.translated_subject = subj.clone();
                crate::ui::translate::ComposeRunState::Done {
                    body: text,
                    subject: subj,
                }
            }
            Err(err) => crate::ui::translate::ComposeRunState::Failed(err),
        };
        cx.notify();
    }

    /// 应用译文：替换写信正文 HTML 及可选主题；签名与引用保留原样，原文保存在状态供撤销。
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
            subject: translated_subject,
            ..
        } = state.run.clone()
        else {
            return;
        };
        let translated_html = state.translated_body.clone();
        if translated_html.is_empty() {
            return;
        }
        state.applied = true;
        self.compose_translation = Some(state);
        self.set_compose_html_content(translated_html, false, window, cx);
        if let Some(subj) = translated_subject.filter(|s| !s.trim().is_empty()) {
            self.compose_subject
                .update(cx, |s, cx| s.set_value(subj, window, cx));
        }
        self.schedule_draft_autosave(cx);
        cx.notify();
    }

    /// 撤销：把写信正文与主题恢复为翻译前的 HTML 原文（译文卡片保留，可再次应用）。
    pub(crate) fn undo_compose_translation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.compose_translation.as_ref() else {
            return;
        };
        if !state.applied {
            return;
        }
        let original_html = state.original_body.clone();
        let original_subject = state.original_subject.clone();
        if let Some(state) = self.compose_translation.as_mut() {
            state.applied = false;
        }
        self.set_compose_html_content(original_html, false, window, cx);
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

/// 仅提取 HTML 中的 `data-km-quote="1"` 引用块片段（避免误将签名语种识别为引用邮件语种）。
pub(crate) fn extract_compose_quote_html(html: &str) -> Option<&str> {
    let lower = html.to_ascii_lowercase();
    let markers = ["data-km-quote=\"1\"", "data-km-quote='1'"];
    let mut search_from = 0usize;
    let bytes = html.as_bytes();
    while search_from < html.len() {
        let mut found: Option<usize> = None;
        for marker in markers {
            if let Some(rel) = lower[search_from..].find(marker) {
                let pos = search_from + rel;
                found = Some(match found {
                    Some(prev) => prev.min(pos),
                    None => pos,
                });
            }
        }
        let pos = found?;
        if let Some(tag_start) = html[..pos].rfind('<') {
            let mut i = tag_start + 1;
            let mut quote: Option<u8> = None;
            let mut tag_end = None;
            while i < bytes.len() {
                let b = bytes[i];
                match quote {
                    Some(q) if b == q => quote = None,
                    Some(_) => {}
                    None if b == b'"' || b == b'\'' => quote = Some(b),
                    None if b == b'>' => {
                        tag_end = Some(i);
                        break;
                    }
                    None => {}
                }
                i += 1;
            }
            if let Some(end) = tag_end {
                if pos < end && !html[tag_start + 1..].trim_start().starts_with('/') {
                    return Some(&html[tag_start..]);
                }
            }
        }
        search_from = pos + 13;
    }
    None
}

/// 从待翻译正文 HTML 中提取 `<img ...>` 标签（引号感知），防止翻译应用后丢失内联图片。
fn extract_img_tags_from_html(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut out = String::new();
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find("<img") {
        let start = cursor + rel;
        let next_b = bytes.get(start + 4).copied().unwrap_or(b' ');
        if !(next_b.is_ascii_whitespace() || next_b == b'/' || next_b == b'>') {
            cursor = start + 4;
            continue;
        }
        let mut i = start + 4;
        let mut quote: Option<u8> = None;
        let mut tag_end = None;
        while i < bytes.len() {
            let b = bytes[i];
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None if b == b'"' || b == b'\'' => quote = Some(b),
                None if b == b'>' => {
                    tag_end = Some(i);
                    break;
                }
                None => {}
            }
            i += 1;
        }
        let Some(end) = tag_end else {
            break;
        };
        out.push_str(&html[start..=end]);
        cursor = end + 1;
    }
    out
}

/// 将写信富文本 HTML 按首个 `data-km-sig="1"` 或 `data-km-quote="1"` 节点拆分为 `(正文 HTML, 签名/引用尾巴 HTML)`。
pub(crate) fn split_compose_html_for_translation(html: &str) -> (String, String) {
    let lower = html.to_ascii_lowercase();
    let markers = [
        "data-km-sig=\"1\"",
        "data-km-sig='1'",
        "data-km-quote=\"1\"",
        "data-km-quote='1'",
    ];
    let mut split_at: Option<usize> = None;
    for marker in markers {
        if let Some(pos) = lower.find(marker) {
            if let Some(tag_start) = html[..pos].rfind('<') {
                split_at = Some(match split_at {
                    Some(prev) => prev.min(tag_start),
                    None => tag_start,
                });
            }
        }
    }
    if let Some(idx) = split_at {
        (html[..idx].to_string(), html[idx..].to_string())
    } else {
        (html.to_string(), String::new())
    }
}

/// 拆分写信待翻译正文与应原样保留的尾巴（`-- ` 签名块及/或原邮件引用分隔符之后的内容）。
#[cfg(test)]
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
#[cfg(test)]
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
