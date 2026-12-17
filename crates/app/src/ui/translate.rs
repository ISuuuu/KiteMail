//! 阅读端与写信端翻译状态模型与公共辅助函数。

use kitemail_mail_core::translate::{self, EngineKind, TranslateConfig, TranslatedMessage};
use kitemail_mail_core::{MessageDetail, ThreadMessage};

use crate::app::HylkiApp;

/// 单次翻译任务的运行状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TranslateRunState {
    Loading,
    Done(TranslatedMessage),
    Failed(String),
}

/// 写信端翻译任务的运行状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ComposeRunState {
    Loading,
    Done {
        body: String,
        subject: Option<String>,
    },
    Failed(String),
}

/// 阅读端单张卡片的翻译状态（按邮件 ID 绑定，包含代际号防止过期回包写回）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReaderTranslationState {
    pub(crate) msg_id: u32,
    pub(crate) generation: u64,
    pub(crate) run: TranslateRunState,
    /// `true` 原位显示译文，`false` 回切原文。
    pub(crate) show_translation: bool,
}

/// 写信端翻译状态：支持按封自选目标语言、先预览译文再应用、同步翻译主题与一键撤销。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposeTranslationState {
    pub(crate) generation: u64,
    pub(crate) target: String,
    pub(crate) run: ComposeRunState,
    pub(crate) original_body: String,
    pub(crate) translated_body: String,
    pub(crate) original_subject: Option<String>,
    pub(crate) translated_subject: Option<String>,
    pub(crate) applied: bool,
}

/// 当前偏好是否已接入可用翻译引擎。
pub(crate) fn engine_wired(app: &HylkiApp) -> bool {
    EngineKind::from_config(&app.prefs.translation_engine).is_some()
}

/// 写信端翻译入口开关。
pub(crate) fn composer_entry_enabled(app: &HylkiApp) -> bool {
    app.prefs.translation_offer_composer && engine_wired(app)
}

/// 「引擎 → 目标语言」标注文本（写信与设置提示用）。
pub(crate) fn annotation_for_target(app: &HylkiApp, target: &str) -> String {
    let cfg = TranslateConfig::from_prefs(&app.prefs);
    let engine_name = EngineKind::from_config(&cfg.engine)
        .map(|kind| {
            let model = cfg.effective_model(kind);
            if kind == EngineKind::OpenAiCompat {
                let base_name = if !cfg.profile_name.trim().is_empty() {
                    cfg.profile_name.trim()
                } else {
                    kind.label()
                };
                if !model.is_empty() {
                    format!("{base_name} ({model})")
                } else {
                    base_name.to_string()
                }
            } else {
                kind.label().to_string()
            }
        })
        .unwrap_or_else(|| "翻译服务".to_string());
    let target_name = translate::target_label(target);
    format!("{engine_name} → {target_name}")
}

/// 提取要翻译的卡片负载 `(body_html, body_text, subject, rfc_message_id)`。
pub(crate) fn message_payload_for_id(
    detail: &MessageDetail,
    msg_id: u32,
) -> Option<(Option<String>, String, String, String)> {
    if let Some(tm) = detail.thread_messages.iter().find(|m| m.id == msg_id) {
        let subj = if tm.subject.trim().is_empty() {
            detail.subject.clone()
        } else {
            tm.subject.clone()
        };
        return Some((
            tm.body_html.clone(),
            tm.body_text.clone(),
            subj,
            tm.rfc_message_id.clone(),
        ));
    }
    if detail.id == msg_id {
        return Some((
            detail.body_html.clone(),
            detail.body_text.clone(),
            detail.subject.clone(),
            detail.rfc_message_id.clone(),
        ));
    }
    None
}

/// 返回会话卡片在「⋯」菜单中的翻译菜单项标签。
pub(crate) fn card_menu_translation_label(
    state: Option<&ReaderTranslationState>,
    engine_wired: bool,
) -> Option<&'static str> {
    if !engine_wired {
        return None;
    }
    match state {
        Some(st) if matches!(st.run, TranslateRunState::Done(_)) => {
            if st.show_translation {
                Some("显示原文")
            } else {
                Some("显示译文")
            }
        }
        Some(st) if matches!(st.run, TranslateRunState::Loading) => Some("正在翻译…"),
        _ => Some("翻译此邮件"),
    }
}

/// 供 `reader_thread_doc` 输出到 `<section data-tr-menu="...">` 的稳定标记。
pub(crate) fn thread_card_tr_menu_attr(
    state: Option<&ReaderTranslationState>,
    engine_wired: bool,
    encrypted: bool,
) -> &'static str {
    if !engine_wired || encrypted {
        return "none";
    }
    match state {
        Some(st) if matches!(st.run, TranslateRunState::Done(_)) => {
            if st.show_translation {
                "show-original"
            } else {
                "show-translation"
            }
        }
        Some(st) if matches!(st.run, TranslateRunState::Loading) => "loading",
        _ => "translate",
    }
}

/// 为当前 `ThreadMessage` 取原位替换后的正文 `(effective_body_text, effective_body_html)`。
pub(crate) fn effective_thread_card_body<'a>(
    tm: &'a ThreadMessage,
    state: Option<&'a ReaderTranslationState>,
) -> (&'a str, Option<&'a str>) {
    if let Some(st) = state {
        if st.show_translation {
            if let TranslateRunState::Done(ref t) = st.run {
                let html = t.html.as_deref().or(tm.body_html.as_deref());
                return (t.plain_text.as_str(), html);
            }
        }
    }
    (tm.body_text.as_str(), tm.body_html.as_deref())
}
