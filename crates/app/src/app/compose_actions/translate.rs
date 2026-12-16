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
    pub(in crate::app) fn finish_compose_translation(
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
