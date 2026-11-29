//! 审计第 19 项：阅读 / 写信两端翻译的状态模型与界面卡片。
//!
//! 状态只存在 [`HylkiApp`] 里（与写信 / 云盘上传一致），本模块提供：
//! - 两端的翻译任务状态结构（含代际号，过期结果一律丢弃）；
//! - 阅读器卡片的译文标注区渲染（主阅读器使用；独立写信窗复用写信同一路径）。
//!
//! 实际翻译统一走 `kitemail_mail_core::translate::run_translation`，
//! 在后台执行器里调用，结果回 UI 线程前先做代际校验。

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, Context, FontWeight, IntoElement, ParentElement, SharedString, Styled,
};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use kitemail_mail_core::translate::{self, EngineKind};

/// 单次翻译任务的运行状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TranslateRunState {
    Loading,
    Done(String),
    Failed(String),
}

/// 阅读端翻译状态：只记录一张卡片，按邮件 ID 绑定。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReaderTranslationState {
    pub(crate) msg_id: u32,
    pub(crate) generation: u64,
    pub(crate) run: TranslateRunState,
    /// `true` 显示译文，`false` 回切原文。
    pub(crate) show_translation: bool,
}

/// 写信端翻译状态：先预览译文再应用，可撤销恢复原文。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposeTranslationState {
    pub(crate) generation: u64,
    pub(crate) run: TranslateRunState,
    pub(crate) original_body: String,
    pub(crate) translated_body: String,
    pub(crate) applied: bool,
}

/// 阅读端入口是否可用：偏好开关打开且引擎已接入（本阶段 LibreTranslate）。
pub(crate) fn reader_entry_enabled(app: &HylkiApp) -> bool {
    app.prefs.translation_offer_reader
        && EngineKind::from_config(&app.prefs.translation_engine).is_some()
}

/// 写信端入口是否可用。
pub(crate) fn composer_entry_enabled(app: &HylkiApp) -> bool {
    app.prefs.translation_offer_composer
        && EngineKind::from_config(&app.prefs.translation_engine).is_some()
}

/// 「引擎 → 目标语言」标注文本（卡片标题用）。
pub(crate) fn annotation(app: &HylkiApp) -> String {
    let engine = EngineKind::from_config(&app.prefs.translation_engine)
        .map(EngineKind::label)
        .unwrap_or("翻译服务");
    let target = translate::target_label(&translate::resolve_target(
        &app.prefs.translation_target_language,
    ));
    format!("{engine} → {target}")
}

/// 阅读器正文卡片内的翻译区：
/// - 该邮件尚无翻译时显示「翻译」入口按钮；
/// - 有翻译时显示可折叠的译文标注卡片（标注引擎 / 目标语言，支持回切原文）。
///
/// 仅在偏好开关打开且引擎已接入时渲染；无选中能力的正文按整段正文
/// （不含历史引用）翻译，并在卡片上注明。
pub(crate) fn render_reader_section(
    app: &mut HylkiApp,
    msg_id: u32,
    body_text: &str,
    p: &HylkiPalette,
    cx: &mut Context<HylkiApp>,
) -> Option<AnyElement> {
    if !reader_entry_enabled(app) {
        return None;
    }
    let state = app.reader_translation.clone();
    let Some(state) = state.filter(|s| s.msg_id == msg_id) else {
        return Some(entry_row(msg_id, p, cx));
    };
    let label = annotation(app);
    let original = translate_main_body(body_text);
    let card =
        match &state.run {
            TranslateRunState::Loading => banner_row(
                &label,
                "正在翻译整段正文（不含历史引用）…",
                p,
                Some(dismiss_button(msg_id, cx)),
            ),
            TranslateRunState::Failed(err) => banner_row(
                &label,
                &format!("翻译失败：{err}"),
                p,
                Some(
                    h_flex()
                        .gap_1p5()
                        .child(
                            Button::new(("reader-translate-retry", msg_id))
                                .outline()
                                .compact()
                                .label("重试")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let body = this
                                        .selected_message
                                        .as_ref()
                                        .map(|m| m.body_text.clone())
                                        .unwrap_or_default();
                                    this.request_reader_translation(msg_id, &body, cx);
                                })),
                        )
                        .child(dismiss_button(msg_id, cx)),
                )
                .map(IntoElement::into_any_element),
            ),
            TranslateRunState::Done(text) => v_flex()
                .w_full()
                .gap_2()
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.accent)
                                .child(SharedString::from(format!(
                                    "译文（{label}，已翻译整段正文，不含历史引用）"
                                ))),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .child(
                                    Button::new(("reader-translate-toggle", msg_id))
                                        .outline()
                                        .compact()
                                        .label(if state.show_translation {
                                            "显示原文"
                                        } else {
                                            "显示译文"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_reader_translation_visibility(cx);
                                        })),
                                )
                                .child(dismiss_button(msg_id, cx)),
                        ),
                )
                .when(state.show_translation, |el| {
                    el.child(div().text_size(px(14.0)).child(TextView::html(
                        SharedString::from(format!("reader-translation-{msg_id}")),
                        kitemail_mail_core::imap_client::plain_text_to_html(text),
                    )))
                })
                .when(!state.show_translation, |el| {
                    el.child(div().text_size(px(14.0)).text_color(p.text_muted).child(
                        TextView::html(
                            SharedString::from(format!("reader-original-{msg_id}")),
                            kitemail_mail_core::imap_client::plain_text_to_html(&original),
                        ),
                    ))
                }),
        };
    Some(
        v_flex()
            .w_full()
            .px_3()
            .py_2()
            .gap_2()
            .rounded(px(8.0))
            .border_1()
            .border_color(p.accent.opacity(0.4))
            .bg(p.accent.opacity(0.06))
            .child(card)
            .into_any_element(),
    )
}

/// 尚无翻译时的入口按钮行。
fn entry_row(msg_id: u32, _p: &HylkiPalette, cx: &mut Context<HylkiApp>) -> AnyElement {
    h_flex()
        .w_full()
        .justify_start()
        .child(
            Button::new(("reader-translate-btn", msg_id))
                .outline()
                .compact()
                .label("翻译正文")
                .on_click(cx.listener(move |this, _, _, cx| {
                    let body = this
                        .selected_message
                        .as_ref()
                        .map(|m| m.body_text.clone())
                        .unwrap_or_default();
                    this.request_reader_translation(msg_id, &body, cx);
                })),
        )
        .into_any_element()
}

/// 简单状态行（加载中 / 失败）：标注 + 文本 + 可选动作。
fn banner_row(
    label: &str,
    text: &str,
    p: &HylkiPalette,
    actions: Option<AnyElement>,
) -> gpui_kit::Div {
    let mut row = h_flex().items_center().justify_between().gap_2().child(
        div()
            .text_xs()
            .text_color(p.text)
            .child(SharedString::from(format!("{label} · {text}"))),
    );
    if let Some(actions) = actions {
        row = row.child(actions);
    }
    row
}

fn dismiss_button(msg_id: u32, cx: &mut Context<HylkiApp>) -> AnyElement {
    Button::new(("reader-translate-dismiss", msg_id))
        .ghost()
        .compact()
        .label("关闭")
        .on_click(cx.listener(move |this, _, _, cx| {
            this.dismiss_reader_translation(cx);
        }))
        .into_any_element()
}

/// 阅读端实际发送的文本：整段正文去掉历史引用块（原版语义为只译明确选中
/// 的内容；原生卡片暂无选中提取能力，退化为正文全文并注明）。
pub(crate) fn translate_main_body(body_text: &str) -> String {
    kitemail_mail_core::mime::split_quoted_plain(body_text).main
}
