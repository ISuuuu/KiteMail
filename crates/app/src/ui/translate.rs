//! 阅读端与写信端翻译状态模型、统一横幅视图与公共辅助函数。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::h_flex;
use gpui_kit::{
    div, px, AnyElement, Context, FontWeight, IntoElement, ParentElement, SharedString, Styled,
};
use kitemail_mail_core::translate::{self, EngineKind, TranslateConfig, TranslatedMessage};
use kitemail_mail_core::{MessageDetail, ThreadMessage};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;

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

/// 统一的阅读卡片翻译横幅描述（主阅读器原生卡片、多线程 WebView2、独立阅读窗共用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReaderBannerKind {
    /// 离线检测到外语正文，提示一键翻译。
    Offer { detected_lang_name: String },
    /// 正在翻译中。
    Loading { engine_label: String },
    /// 翻译失败，可重试或关闭。
    Failed { error: String },
    /// 已译且正在原位显示译文。
    ShowingTranslation { summary: String },
    /// 已译但用户切回原文。
    ShowingOriginal { summary: String },
}

/// 根据卡片当前翻译态、离线语种检测结果与开关计算横幅规格。
pub(crate) fn reader_banner_spec(
    state: Option<&ReaderTranslationState>,
    detected_lang: Option<&str>,
    offer_reader: bool,
    engine: Option<EngineKind>,
    target_code: &str,
    encrypted: bool,
) -> Option<ReaderBannerKind> {
    if let Some(st) = state {
        return Some(match &st.run {
            TranslateRunState::Loading => ReaderBannerKind::Loading {
                engine_label: engine
                    .map(|e| e.label().to_string())
                    .unwrap_or_else(|| "翻译服务".to_string()),
            },
            TranslateRunState::Failed(err) => ReaderBannerKind::Failed { error: err.clone() },
            TranslateRunState::Done(t) => {
                let target_name = translate::target_label(&t.target);
                let summary = match &t.detected_source {
                    Some(src) => format!(
                        "{}：已从 {} 翻译为 {target_name}",
                        t.engine_display,
                        translate::target_label(src)
                    ),
                    None => format!("{}：已翻译为 {target_name}", t.engine_display),
                };
                if st.show_translation {
                    ReaderBannerKind::ShowingTranslation { summary }
                } else {
                    ReaderBannerKind::ShowingOriginal {
                        summary: format!("当前显示原文（{summary}）"),
                    }
                }
            }
        });
    }
    if encrypted || !offer_reader || engine.is_none() {
        return None;
    }
    let lang = detected_lang?;
    let target = translate::resolve_target(target_code);
    if !translate::differs(lang, &target) {
        return None;
    }
    Some(ReaderBannerKind::Offer {
        detected_lang_name: translate::target_label(lang),
    })
}

/// 渲染原生卡片 / 独立阅读窗共用的紧凑单行翻译横幅。
pub(crate) fn render_reader_banner<V: 'static>(
    (id_prefix, msg_id): (&'static str, u32),
    spec: ReaderBannerKind,
    p: &HylkiPalette,
    on_translate: impl Fn(&mut V, &mut gpui_kit::Window, &mut Context<V>) + 'static,
    on_toggle: impl Fn(&mut V, &mut gpui_kit::Window, &mut Context<V>) + 'static,
    on_dismiss: impl Fn(&mut V, &mut gpui_kit::Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> AnyElement {
    let is_error = matches!(spec, ReaderBannerKind::Failed { .. });
    let text = match &spec {
        ReaderBannerKind::Offer { detected_lang_name } => {
            format!("检测到此邮件为 {detected_lang_name}")
        }
        ReaderBannerKind::Loading { engine_label } => {
            format!("正在通过 {engine_label} 原位翻译正文…")
        }
        ReaderBannerKind::Failed { error } => format!("翻译失败：{error}"),
        ReaderBannerKind::ShowingTranslation { summary }
        | ReaderBannerKind::ShowingOriginal { summary } => summary.clone(),
    };

    let mut actions = h_flex().gap_1p5().flex_shrink_0();
    match spec {
        ReaderBannerKind::Offer { .. } => {
            actions = actions.child(
                Button::new(SharedString::from(format!("{id_prefix}-tr-go-{msg_id}")))
                    .outline()
                    .compact()
                    .label("翻译")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        on_translate(this, window, cx);
                    })),
            );
        }
        ReaderBannerKind::Loading { .. } => {
            actions = actions.child(
                Button::new(SharedString::from(format!(
                    "{id_prefix}-tr-dismiss-{msg_id}"
                )))
                .ghost()
                .compact()
                .label("取消")
                .on_click(cx.listener(move |this, _, window, cx| {
                    on_dismiss(this, window, cx);
                })),
            );
        }
        ReaderBannerKind::Failed { .. } => {
            actions = actions
                .child(
                    Button::new(SharedString::from(format!("{id_prefix}-tr-retry-{msg_id}")))
                        .outline()
                        .compact()
                        .label("重试")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            on_translate(this, window, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!(
                        "{id_prefix}-tr-dismiss-{msg_id}"
                    )))
                    .ghost()
                    .compact()
                    .label("关闭")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        on_dismiss(this, window, cx);
                    })),
                );
        }
        ReaderBannerKind::ShowingTranslation { .. } => {
            actions = actions
                .child(
                    Button::new(SharedString::from(format!(
                        "{id_prefix}-tr-toggle-{msg_id}"
                    )))
                    .outline()
                    .compact()
                    .label("显示原文")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        on_toggle(this, window, cx);
                    })),
                )
                .child(
                    Button::new(SharedString::from(format!(
                        "{id_prefix}-tr-dismiss-{msg_id}"
                    )))
                    .ghost()
                    .compact()
                    .label("关闭")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        on_dismiss(this, window, cx);
                    })),
                );
        }
        ReaderBannerKind::ShowingOriginal { .. } => {
            actions = actions
                .child(
                    Button::new(SharedString::from(format!(
                        "{id_prefix}-tr-toggle-{msg_id}"
                    )))
                    .outline()
                    .compact()
                    .label("显示译文")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        on_toggle(this, window, cx);
                    })),
                )
                .child(
                    Button::new(SharedString::from(format!(
                        "{id_prefix}-tr-dismiss-{msg_id}"
                    )))
                    .ghost()
                    .compact()
                    .label("关闭")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        on_dismiss(this, window, cx);
                    })),
                );
        }
    }

    h_flex()
        .w_full()
        .px_3()
        .py_1p5()
        .items_center()
        .justify_between()
        .gap_2()
        .rounded(px(8.0))
        .border_1()
        .border_color(if is_error {
            p.danger.opacity(0.45)
        } else {
            p.accent.opacity(0.4)
        })
        .bg(if is_error {
            p.danger.opacity(0.08)
        } else {
            p.accent.opacity(0.06)
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if is_error { p.danger } else { p.accent })
                .child(SharedString::from(text)),
        )
        .child(actions)
        .into_any_element()
}

/// 主窗口阅读器卡片内的翻译提示/控制条（原位替换正文，不在此重复绘制译文正文）。
pub(crate) fn render_reader_section(
    app: &mut HylkiApp,
    msg_id: u32,
    body_html: Option<&str>,
    body_text: &str,
    encrypted: bool,
    p: &HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> Option<AnyElement> {
    let engine = EngineKind::from_config(&app.prefs.translation_engine);
    let offer_reader = app.prefs.translation_offer_reader;
    let target_code = app.prefs.translation_target_language.clone();
    let state = app.reader_translations.get(&msg_id).cloned();

    let detected = if state.is_none() && offer_reader && engine.is_some() && !encrypted {
        app.detect_message_language(msg_id, body_html, body_text)
    } else {
        None
    };

    let spec = reader_banner_spec(
        state.as_ref(),
        detected.as_deref(),
        offer_reader,
        engine,
        &target_code,
        encrypted,
    )?;

    Some(render_reader_banner(
        ("reader", msg_id),
        spec,
        p,
        move |this: &mut HylkiApp, _, cx| {
            this.request_reader_translation(msg_id, true, cx);
        },
        move |this: &mut HylkiApp, _, cx| {
            this.toggle_reader_translation_visibility(msg_id, cx);
        },
        move |this: &mut HylkiApp, _, cx| {
            this.dismiss_reader_translation(msg_id, cx);
        },
        cx,
    ))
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

/// 从 `MessageDetail` / `ThreadMessage` 选取用于离线检测的文本源（HTML 优先）。
pub(crate) fn detection_source<'a>(body_html: Option<&'a str>, body_text: &'a str) -> &'a str {
    body_html
        .filter(|h| !h.trim().is_empty())
        .unwrap_or(body_text)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_banner_spec_respects_offer_encryption_and_same_language() {
        // 加密邮件不弹提示。
        assert_eq!(
            reader_banner_spec(
                None,
                Some("en"),
                true,
                Some(EngineKind::DeepL),
                "zh-Hans",
                true
            ),
            None
        );
        // 同语种不弹提示。
        assert_eq!(
            reader_banner_spec(
                None,
                Some("zh-Hans"),
                true,
                Some(EngineKind::DeepL),
                "system",
                false
            ),
            None
        );
        // 异语种且开关开启时弹提示。
        assert_eq!(
            reader_banner_spec(
                None,
                Some("en"),
                true,
                Some(EngineKind::OpenAiCompat),
                "zh-Hans",
                false
            ),
            Some(ReaderBannerKind::Offer {
                detected_lang_name: "English".into()
            })
        );
        // 已有翻译结果时无论开关是否开启都展示切换横幅。
        let done_st = ReaderTranslationState {
            msg_id: 1,
            generation: 1,
            run: TranslateRunState::Done(TranslatedMessage {
                html: Some("<p>你好</p>".into()),
                plain_text: "你好".into(),
                subject: None,
                detected_source: Some("en".into()),
                engine: EngineKind::OpenAiCompat,
                engine_display: "OpenAI 兼容 (deepseek-chat)".into(),
                target: "zh-Hans".into(),
            }),
            show_translation: true,
        };
        assert!(matches!(
            reader_banner_spec(
                Some(&done_st),
                None,
                false,
                Some(EngineKind::OpenAiCompat),
                "zh-Hans",
                false
            ),
            Some(ReaderBannerKind::ShowingTranslation { .. })
        ));
    }
}
