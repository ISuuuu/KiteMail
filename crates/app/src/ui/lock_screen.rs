//! 纯净应用锁屏解锁视图：锁定时完全替换主窗口内容，仅提供密码输入与窗口控制。

use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, Context, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, Styled, Window,
};

use crate::app::{HylkiApp, QuitApp};
use crate::theme;
use crate::ui::window_controls;

/// 根据验证与冷却状态生成解锁按钮文案。
fn unlock_button_label(verifying: bool, cooldown_secs: Option<u64>) -> SharedString {
    if verifying {
        "正在验证...".into()
    } else if let Some(secs) = cooldown_secs.filter(|&s| s > 0) {
        SharedString::from(format!("请等待 {secs} 秒"))
    } else {
        "解锁".into()
    }
}

/// 根据冷却状态与错误信息生成反馈提示文案。
fn lock_feedback_text(
    cooldown_secs: Option<u64>,
    lock_error: Option<SharedString>,
) -> Option<SharedString> {
    if let Some(secs) = cooldown_secs.filter(|&s| s > 0) {
        Some(SharedString::from(format!(
            "密码错误次数过多，请 {secs} 秒后再试"
        )))
    } else {
        lock_error
    }
}

/// 渲染锁定后的唯一界面：顶部拖拽与窗口控制栏 + 居中极简密码解锁卡片。
pub(crate) fn render(
    app: &mut HylkiApp,
    window: &mut Window,
    cx: &mut Context<HylkiApp>,
) -> AnyElement {
    if app.lock_input_needs_focus {
        app.lock_input_needs_focus = false;
        app.lock_passcode_input
            .update(cx, |state, cx| state.focus(window, cx));
    }

    let p = theme::current(cx);
    let backdrop = if app.dark_mode { p.canvas } else { p.sidebar };

    let cooldown_remaining = app
        .lock_cooldown_until
        .and_then(|until| until.checked_duration_since(Instant::now()))
        .map(|d| {
            d.as_secs()
                .saturating_add(if d.subsec_nanos() > 0 { 1 } else { 0 })
        });
    let in_cooldown = cooldown_remaining.is_some_and(|s| s > 0);

    let feedback_text = lock_feedback_text(cooldown_remaining, app.lock_error.clone());
    let unlock_label = unlock_button_label(app.lock_verifying, cooldown_remaining);
    let unlock_disabled = app.lock_verifying || in_cooldown;

    let win_controls = window_controls::render_window_controls("lock-wc", window, cx);

    v_flex()
        .id("app-lock-screen-root")
        .size_full()
        .bg(backdrop)
        .text_color(p.text)
        .on_action(cx.listener(|this, _: &QuitApp, _, cx| {
            this.quit_app(cx);
        }))
        .child(
            h_flex()
                .w_full()
                .h(px(window_controls::HEADER_HEIGHT))
                .flex_shrink_0()
                .items_center()
                .child(window_controls::drag_spacer())
                .child(win_controls),
        )
        .child(
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                .justify_center()
                .px_6()
                .pb_12()
                .child(
                    v_flex()
                        .w_full()
                        .max_w(px(380.0))
                        .px_8()
                        .pt_8()
                        .pb_6()
                        .rounded(px(14.0))
                        .bg(p.surface_raised)
                        .border_1()
                        .border_color(p.border)
                        .shadow_md()
                        .items_center()
                        .gap_6()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            v_flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_size(px(28.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(p.text)
                                        .child("KiteMail"),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.text_muted)
                                        .child("应用已锁定"),
                                ),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .gap_3()
                                .child(Input::new(&app.lock_passcode_input).mask_toggle())
                                .child(
                                    div().w_full().child(
                                        Button::new("app-lock-unlock-btn")
                                            .primary()
                                            .w_full()
                                            .disabled(unlock_disabled)
                                            .label(unlock_label)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.submit_unlock_passcode(cx);
                                            })),
                                    ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_h(px(20.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when_some(feedback_text, |el, msg| {
                                            el.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.danger)
                                                    .text_center()
                                                    .child(msg),
                                            )
                                        }),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlock_button_label_covers_normal_verifying_and_cooldown_states() {
        assert_eq!(unlock_button_label(false, None), "解锁");
        assert_eq!(unlock_button_label(false, Some(0)), "解锁");
        assert_eq!(unlock_button_label(false, Some(5)), "请等待 5 秒");
        assert_eq!(unlock_button_label(true, None), "正在验证...");
        assert_eq!(unlock_button_label(true, Some(5)), "正在验证...");
    }

    #[test]
    fn lock_feedback_text_prioritizes_active_cooldown_over_error() {
        assert_eq!(lock_feedback_text(None, None), None);
        assert_eq!(
            lock_feedback_text(None, Some("密码错误".into())),
            Some("密码错误".into())
        );
        assert_eq!(
            lock_feedback_text(Some(0), Some("密码错误".into())),
            Some("密码错误".into())
        );
        assert_eq!(
            lock_feedback_text(Some(5), Some("密码错误".into())),
            Some("密码错误次数过多，请 5 秒后再试".into())
        );
        assert_eq!(
            lock_feedback_text(Some(12), None),
            Some("密码错误次数过多，请 12 秒后再试".into())
        );
    }
}
