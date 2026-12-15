//! 偏好设置 — 隐私与锁屏密码页（按需初始化应用锁屏表单状态）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AppContext, Context, Entity, FontWeight, IntoElement, ParentElement,
    SharedString, Styled, Window,
};
use kitemail_mail_core::{app_lock, config, secrets};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, feedback_banner_dismissible, is_hit, labeled_field, lookup_label,
    prefs_switch_row, segmented_control, setting_group, setting_row, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

/// 已读回执策略（每次询问 / 总是发送 / 从不发送）。
const READ_RECEIPT_OPTIONS: &[(&str, Option<IconName>, &str)] = &[
    ("每次询问", None, "ask"),
    ("总是发送", None, "always"),
    ("从不发送", None, "never"),
];

/// 前台无操作自动锁屏超时（分钟，`0` 表示从不）。
const APP_LOCK_IDLE_OPTIONS: &[(&str, u32)] = &[
    ("1 分钟", 1),
    ("5 分钟", 5),
    ("10 分钟", 10),
    ("15 分钟", 15),
    ("30 分钟", 30),
    ("60 分钟", 60),
    ("从不", 0),
];

/// 切到后台 / 最小化 / 隐藏托盘自动锁屏超时。
const APP_LOCK_BG_OPTIONS: &[(&str, &str)] = &[
    ("立即", "immediate"),
    ("1 分钟", "1"),
    ("3 分钟", "3"),
    ("5 分钟", "5"),
    ("10 分钟", "10"),
    ("15 分钟", "15"),
    ("30 分钟", "30"),
    ("从不", "never"),
];

/// 「隐私 → 应用锁屏密码」内联配置表单模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppLockFormMode {
    Closed,
    Setup,
    Change,
    Disable,
}

pub(crate) struct PrivacyTabState {
    pub(crate) form_mode: AppLockFormMode,
    pub(crate) current_input: Entity<InputState>,
    pub(crate) new_input: Entity<InputState>,
    pub(crate) confirm_input: Entity<InputState>,
    pub(crate) busy: bool,
    pub(crate) feedback: Option<(bool, SharedString)>,
}

impl PrivacyTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let current_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("输入当前锁屏密码")
        });
        let new_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("输入新密码（至少 4 个字符）")
        });
        let confirm_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("再次输入新密码以确认")
        });
        cx.subscribe_in(
            &current_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if !matches!(event, InputEvent::PressEnter { .. }) {
                    return;
                }
                let Some(mode) = this.tabs.privacy.as_ref().map(|p| p.form_mode) else {
                    return;
                };
                match mode {
                    AppLockFormMode::Disable => this.submit_app_lock_form(cx),
                    AppLockFormMode::Change => {
                        if let Some(new_in) =
                            this.tabs.privacy.as_ref().map(|p| p.new_input.clone())
                        {
                            new_in.update(cx, |s, cx| s.focus(window, cx));
                        }
                    }
                    AppLockFormMode::Setup | AppLockFormMode::Closed => {}
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &new_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if !matches!(event, InputEvent::PressEnter { .. }) {
                    return;
                }
                let should_advance = this.tabs.privacy.as_ref().is_some_and(|p| {
                    matches!(
                        p.form_mode,
                        AppLockFormMode::Setup | AppLockFormMode::Change
                    )
                });
                if should_advance {
                    if let Some(cfm) = this.tabs.privacy.as_ref().map(|p| p.confirm_input.clone()) {
                        cfm.update(cx, |s, cx| s.focus(window, cx));
                    }
                }
            },
        )
        .detach();
        cx.subscribe(&confirm_input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. })
                && this.tabs.privacy.as_ref().is_some_and(|p| {
                    matches!(
                        p.form_mode,
                        AppLockFormMode::Setup | AppLockFormMode::Change
                    )
                })
            {
                this.submit_app_lock_form(cx);
            }
        })
        .detach();
        Self {
            form_mode: AppLockFormMode::Closed,
            current_input,
            new_input,
            confirm_input,
            busy: false,
            feedback: None,
        }
    }
}

impl SettingsWindow {
    pub(crate) fn ensure_privacy_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut PrivacyTabState {
        self.tabs
            .privacy
            .get_or_insert_with(|| PrivacyTabState::new(window, cx))
    }

    pub(crate) fn clear_app_lock_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.privacy.as_ref() else {
            return;
        };
        let cur = tab.current_input.clone();
        let new_in = tab.new_input.clone();
        let cfm = tab.confirm_input.clone();
        cur.update(cx, |s, cx| s.set_value("", window, cx));
        new_in.update(cx, |s, cx| s.set_value("", window, cx));
        cfm.update(cx, |s, cx| s.set_value("", window, cx));
    }

    pub(crate) fn open_app_lock_form(
        &mut self,
        mode: AppLockFormMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_privacy_state(window, cx);
        if tab.busy {
            return;
        }
        tab.form_mode = mode;
        tab.feedback = None;
        let new_in = tab.new_input.clone();
        let cur_in = tab.current_input.clone();
        self.clear_app_lock_inputs(window, cx);
        match mode {
            AppLockFormMode::Setup => {
                new_in.update(cx, |s, cx| s.focus(window, cx));
            }
            AppLockFormMode::Change | AppLockFormMode::Disable => {
                cur_in.update(cx, |s, cx| s.focus(window, cx));
            }
            AppLockFormMode::Closed => {}
        }
        cx.notify();
    }

    pub(crate) fn close_app_lock_form(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.privacy.as_mut() else {
            return;
        };
        if tab.busy {
            return;
        }
        tab.form_mode = AppLockFormMode::Closed;
        let cur = tab.current_input.clone();
        let new_in = tab.new_input.clone();
        let confirm = tab.confirm_input.clone();
        if let Some(w) = window {
            self.clear_app_lock_inputs(w, cx);
        } else {
            let handle = self.window_handle;
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    cur.update(cx, |s, cx| s.set_value("", window, cx));
                    new_in.update(cx, |s, cx| s.set_value("", window, cx));
                    confirm.update(cx, |s, cx| s.set_value("", window, cx));
                });
            });
        }
        cx.notify();
    }

    pub(crate) fn submit_app_lock_form(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.privacy.as_ref() else {
            return;
        };
        if tab.busy || tab.form_mode == AppLockFormMode::Closed {
            return;
        }
        let mode = tab.form_mode;
        let current_val = tab.current_input.read(cx).value().to_string();
        let new_val = tab.new_input.read(cx).value().to_string();
        let confirm_val = tab.confirm_input.read(cx).value().to_string();

        let validation_err = match mode {
            AppLockFormMode::Setup => {
                if let Err(err) = app_lock::validate_new_passcode(&new_val) {
                    Some(SharedString::from(err))
                } else if new_val != confirm_val {
                    Some(SharedString::from("两次输入的新密码不一致"))
                } else {
                    None
                }
            }
            AppLockFormMode::Change => {
                if current_val.is_empty() {
                    Some(SharedString::from("请输入当前锁屏密码"))
                } else if let Err(err) = app_lock::validate_new_passcode(&new_val) {
                    Some(SharedString::from(err))
                } else if new_val != confirm_val {
                    Some(SharedString::from("两次输入的新密码不一致"))
                } else {
                    None
                }
            }
            AppLockFormMode::Disable => {
                if current_val.is_empty() {
                    Some(SharedString::from("请输入当前锁屏密码"))
                } else {
                    None
                }
            }
            AppLockFormMode::Closed => return,
        };
        if let Some(err) = validation_err {
            if let Some(tab) = self.tabs.privacy.as_mut() {
                tab.feedback = Some((false, err));
            }
            cx.notify();
            return;
        }

        let (demo_mode, existing_hash) = {
            let app = self.app.read(cx);
            (app.demo_mode, app.app_lock_hash_snapshot())
        };
        if let Some(tab) = self.tabs.privacy.as_mut() {
            tab.busy = true;
            tab.feedback = None;
        }
        cx.notify();

        cx.spawn(async move |this, cx| {
            let outcome: Result<(Option<String>, bool, &'static str), String> = cx
                .background_executor()
                .spawn(async move {
                    match mode {
                        AppLockFormMode::Setup => {
                            let hash = app_lock::hash_passcode(&new_val)?;
                            if !demo_mode {
                                secrets::save_app_lock_hash(&hash)?;
                            }
                            Ok((Some(hash), true, "锁屏密码已启用，已默认开启自动锁定"))
                        }
                        AppLockFormMode::Change => {
                            let stored = if demo_mode {
                                existing_hash
                            } else {
                                secrets::load_app_lock_hash()?.or(existing_hash)
                            };
                            let Some(stored_hash) = stored else {
                                return Err("尚未设置锁屏密码".to_string());
                            };
                            if !app_lock::verify_passcode(&current_val, &stored_hash) {
                                return Err("当前锁屏密码错误".to_string());
                            }
                            let new_hash = app_lock::hash_passcode(&new_val)?;
                            if !demo_mode {
                                secrets::save_app_lock_hash(&new_hash)?;
                            }
                            Ok((Some(new_hash), false, "锁屏密码已更新"))
                        }
                        AppLockFormMode::Disable => {
                            let stored = if demo_mode {
                                existing_hash
                            } else {
                                secrets::load_app_lock_hash()?.or(existing_hash)
                            };
                            let Some(stored_hash) = stored else {
                                return Err("尚未设置锁屏密码".to_string());
                            };
                            if !app_lock::verify_passcode(&current_val, &stored_hash) {
                                return Err("当前锁屏密码错误".to_string());
                            }
                            if !demo_mode {
                                secrets::delete_app_lock_hash()?;
                            }
                            Ok((None, false, "已关闭应用锁屏密码"))
                        }
                        AppLockFormMode::Closed => Err("表单已关闭".to_string()),
                    }
                })
                .await;

            let _ = this.update(cx, |win, cx| {
                if let Some(tab) = win.tabs.privacy.as_mut() {
                    tab.busy = false;
                }
                match outcome {
                    Ok((hash_opt, is_initial_setup, msg)) => {
                        win.app.update(cx, |app, cx| {
                            app.apply_app_lock_hash(hash_opt, is_initial_setup, cx);
                            app.lock_error = None;
                        });
                        win.close_app_lock_form(None, cx);
                        if let Some(tab) = win.tabs.privacy.as_mut() {
                            tab.feedback = Some((true, SharedString::from(msg)));
                        }
                    }
                    Err(err) => {
                        if let Some(tab) = win.tabs.privacy.as_mut() {
                            tab.feedback = Some((false, SharedString::from(err)));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub(crate) fn render_privacy(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_privacy_state(window, cx);
    let Some(tab) = win.tabs.privacy.as_ref() else {
        return div().into_any_element();
    };

    let (prefs, has_passcode, app_lock_load_error, lock_retrying) = {
        let app = app_entity.read(cx);
        let has_passcode = app.has_app_lock_passcode();
        (
            app.prefs.clone(),
            has_passcode,
            if !has_passcode {
                app.lock_error.clone()
            } else {
                None
            },
            app.lock_verifying,
        )
    };
    let idle_mins = config::normalize_app_lock_idle_minutes(prefs.app_lock_idle_minutes);
    let bg_timeout =
        config::normalize_app_lock_background_timeout(&prefs.app_lock_background_timeout);

    let app_lock_now = app_entity.clone();
    let app_lock_idle = app_entity.clone();
    let app_lock_bg = app_entity.clone();
    let app_lock_sys = app_entity.clone();
    let a1 = app_entity.clone();
    let a2 = app_entity.clone();
    let a3 = app_entity.clone();
    let a_receipt = app_entity.clone();

    let status_controls: AnyElement = if has_passcode {
        h_flex()
            .items_center()
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Button::new("btn-app-lock-now")
                            .primary()
                            .compact()
                            .disabled(tab.busy)
                            .label("立即锁定")
                            .on_click(move |_, _, cx| {
                                app_lock_now.update(cx, |app, cx| {
                                    app.lock_app(cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("btn-app-lock-change")
                            .outline()
                            .compact()
                            .disabled(tab.busy)
                            .label("修改密码")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_app_lock_form(AppLockFormMode::Change, window, cx);
                            })),
                    ),
            )
            .child(div().w(px(1.0)).h(px(16.0)).bg(p.border))
            .child(
                Button::new("btn-app-lock-disable")
                    .danger()
                    .compact()
                    .disabled(tab.busy)
                    .label("关闭密码")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_app_lock_form(AppLockFormMode::Disable, window, cx);
                    })),
            )
            .into_any_element()
    } else {
        Button::new("btn-app-lock-setup")
            .primary()
            .compact()
            .disabled(tab.busy)
            .label("设置密码")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_app_lock_form(AppLockFormMode::Setup, window, cx);
            }))
            .into_any_element()
    };

    let mut lock_rows = vec![setting_row(
        "pref-app-lock-status",
        "锁屏密码",
        Some(if has_passcode {
            "已启用本地锁屏密码，可随时立即锁定或更改密码"
        } else {
            "尚未设置锁屏密码，点击右侧按钮启用锁定保护"
        }),
        status_controls,
        false,
        is_hit(win, "pref-app-lock-status"),
        p,
    )];

    if let Some(err_msg) = app_lock_load_error {
        lock_rows.push(
            h_flex()
                .w_full()
                .px_4()
                .py_2p5()
                .gap_3()
                .items_center()
                .justify_between()
                .bg(p.danger.opacity(0.08))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(p.danger)
                        .child(err_msg),
                )
                .child(
                    Button::new("btn-app-lock-retry-credential")
                        .outline()
                        .compact()
                        .disabled(lock_retrying)
                        .label(if lock_retrying {
                            "正在读取..."
                        } else {
                            "重试读取凭据"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.app.update(cx, |app, cx| {
                                app.reload_app_lock_hash(cx);
                            });
                            cx.notify();
                        })),
                )
                .into_any_element(),
        );
    }

    if tab.form_mode != AppLockFormMode::Closed {
        let mode = tab.form_mode;
        let (form_title, form_hint, submit_label, danger_submit) = match mode {
            AppLockFormMode::Setup => (
                "设置锁屏密码",
                "密码至少需要 4 个字符，保存后将默认开启空闲 15 分钟 / 后台 5 分钟自动锁定。请妥善保管锁屏密码。",
                if tab.busy {
                    "保存中..."
                } else {
                    "保存密码"
                },
                false,
            ),
            AppLockFormMode::Change => (
                "修改锁屏密码",
                "请先验证当前密码，再输入并确认新密码（至少 4 个字符）。",
                if tab.busy {
                    "保存中..."
                } else {
                    "确认修改"
                },
                false,
            ),
            AppLockFormMode::Disable => (
                "关闭锁屏密码",
                "关闭前需验证当前密码；关闭后重启与自动锁屏将不再要求输入密码。",
                if tab.busy {
                    "处理中..."
                } else {
                    "确认关闭"
                },
                true,
            ),
            AppLockFormMode::Closed => unreachable!(),
        };

        let mut form = v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_2p5()
            .bg(p.surface)
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child(form_title),
                    )
                    .child(div().text_xs().text_color(p.text_muted).child(form_hint)),
            );

        let mut fields = v_flex().w_full().max_w(px(360.0)).gap_2p5();
        if matches!(mode, AppLockFormMode::Change | AppLockFormMode::Disable) {
            fields = fields.child(labeled_field(
                "当前密码",
                None,
                Input::new(&tab.current_input)
                    .mask_toggle()
                    .into_any_element(),
                p,
            ));
        }
        if matches!(mode, AppLockFormMode::Setup | AppLockFormMode::Change) {
            fields = fields
                .child(labeled_field(
                    "新密码",
                    None,
                    Input::new(&tab.new_input).mask_toggle().into_any_element(),
                    p,
                ))
                .child(labeled_field(
                    "确认新密码",
                    None,
                    Input::new(&tab.confirm_input)
                        .mask_toggle()
                        .into_any_element(),
                    p,
                ));
        }
        form = form.child(fields);

        let win_fb_form = cx.entity();
        let form_feedback = feedback_banner_dismissible(
            "privacy-form-feedback-dismiss",
            tab.feedback.as_ref(),
            p,
            move |_, cx| {
                win_fb_form.update(cx, |this, cx| {
                    if let Some(tab) = this.tabs.privacy.as_mut() {
                        tab.feedback = None;
                        cx.notify();
                    }
                });
            },
        );
        form = form.when_some(form_feedback, |el, fb| el.child(fb));

        let submit_btn = if danger_submit {
            Button::new("btn-app-lock-submit").danger()
        } else {
            Button::new("btn-app-lock-submit").primary()
        };
        form = form.child(
            h_flex()
                .pt_1()
                .gap_2()
                .justify_end()
                .child(
                    Button::new("btn-app-lock-cancel")
                        .outline()
                        .compact()
                        .disabled(tab.busy)
                        .label("取消")
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(tab) = this.tabs.privacy.as_mut() {
                                tab.feedback = None;
                            }
                            this.close_app_lock_form(Some(window), cx);
                        })),
                )
                .child(
                    submit_btn
                        .compact()
                        .disabled(tab.busy)
                        .label(submit_label)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.submit_app_lock_form(cx);
                        })),
                ),
        );

        lock_rows.push(form.into_any_element());
    }

    lock_rows.extend([
        setting_row(
            "pref-app-lock-idle",
            "无操作自动锁定",
            Some("连续未操作鼠标或键盘达到设定时长后自动锁定界面"),
            combo_button(
                "cb-app-lock-idle",
                lookup_label(APP_LOCK_IDLE_OPTIONS, &idle_mins, "15 分钟"),
                APP_LOCK_IDLE_OPTIONS,
                idle_mins,
                !has_passcode,
                move |val: u32, _, cx| {
                    app_lock_idle.update(cx, |app, cx| {
                        app.mutate_preferences(cx, |p| p.app_lock_idle_minutes = val);
                    });
                },
            ),
            !has_passcode,
            is_hit(win, "pref-app-lock-idle"),
            p,
        ),
        setting_row(
            "pref-app-lock-background",
            "切到后台或最小化后自动锁定",
            Some("窗口切到后台、最小化或隐藏到托盘超过设定时长后自动锁定"),
            combo_button(
                "cb-app-lock-bg",
                lookup_label(APP_LOCK_BG_OPTIONS, &bg_timeout, "5 分钟"),
                APP_LOCK_BG_OPTIONS,
                bg_timeout,
                !has_passcode,
                move |val: &str, _, cx| {
                    app_lock_bg.update(cx, |app, cx| {
                        app.mutate_preferences(cx, |p| {
                            p.app_lock_background_timeout = val.to_string();
                        });
                    });
                },
            ),
            !has_passcode,
            is_hit(win, "pref-app-lock-background"),
            p,
        ),
        setting_row(
            "pref-app-lock-system",
            "系统锁屏或休眠时立即锁定",
            Some("触发 Windows 锁屏（Win+L）、切换用户或电脑睡眠时立刻锁定应用"),
            bool_switch(
                "sw-app-lock-system",
                prefs.app_lock_on_system_lock,
                !has_passcode,
                move |val, _, cx| {
                    app_lock_sys.update(cx, |app, cx| {
                        app.mutate_preferences(cx, |p| p.app_lock_on_system_lock = val);
                    });
                },
            ),
            !has_passcode,
            is_hit(win, "pref-app-lock-system"),
            p,
        ),
    ]);

    let mut stack = v_flex().w_full().max_w(px(CARD_MAX_WIDTH)).gap_5();

    if tab.form_mode == AppLockFormMode::Closed {
        let win_fb = cx.entity();
        let closed_feedback = feedback_banner_dismissible(
            "privacy-feedback-dismiss",
            tab.feedback.as_ref(),
            p,
            move |_, cx| {
                win_fb.update(cx, |this, cx| {
                    if let Some(tab) = this.tabs.privacy.as_mut() {
                        tab.feedback = None;
                        cx.notify();
                    }
                });
            },
        );
        stack = stack.when_some(closed_feedback, |el, fb| el.child(fb));
    }

    let remote_banner_disabled = !prefs.block_remote_images;
    let current_receipt = match prefs.read_receipt_policy.as_str() {
        "always" => "always",
        "never" => "never",
        _ => "ask",
    };

    stack
        .child(setting_group(
            "应用锁屏密码",
            Some("在空闲、切后台、系统锁屏或手动锁定后保护邮箱内容；处于锁定状态重启时仍需输入密码解锁"),
            CARD_MAX_WIDTH,
            lock_rows,
            p,
        ))
        .child(setting_group(
            "远程图像与跟踪保护",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-block-remote-images",
                    "默认屏蔽远程图像",
                    Some("阻止外部图片链接追踪您的阅读时间与 IP"),
                    bool_switch(
                        "sw-block-img",
                        prefs.block_remote_images,
                        false,
                        move |val, _, cx| {
                            a1.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.block_remote_images = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-block-remote-images"),
                    p,
                ),
                setting_row(
                    "pref-show-remote-banner",
                    "显示已屏蔽远程图像提示横幅",
                    Some(if remote_banner_disabled {
                        "已开启自动加载远程图像，提示横幅无需显示"
                    } else {
                        "关闭后静默屏蔽外链图片，不再显示提示横幅"
                    }),
                    bool_switch(
                        "sw-remote-banner",
                        prefs.show_remote_banner,
                        remote_banner_disabled,
                        move |val, _, cx| {
                            a2.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.show_remote_banner = val);
                            });
                        },
                    ),
                    remote_banner_disabled,
                    is_hit(win, "pref-show-remote-banner"),
                    p,
                ),
                setting_row(
                    "pref-clean-links",
                    "自动剥离链接中的追踪参数",
                    Some("渲染邮件链接时移除 utm_* / fbclid / gclid / msclkid / spm 等参数"),
                    bool_switch(
                        "sw-clean-links",
                        prefs.clean_links,
                        false,
                        move |val, _, cx| {
                            a3.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.clean_links = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-clean-links"),
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-spoof-banner",
                    "警告仿冒域名发件人",
                    Some("检测到显示名称或域名疑似钓鱼仿冒时在阅读器顶部显示警告横幅"),
                    prefs.show_spoof_banner,
                    false,
                    is_hit(win, "pref-spoof-banner"),
                    |p, v| p.show_spoof_banner = v,
                    p,
                ),
            ],
            p,
        ))
        .child(setting_group(
            "头像与公司徽标",
            Some("从第三方服务拉取发件人头像或品牌徽标（可能向对应服务发送邮箱哈希或域名请求）"),
            CARD_MAX_WIDTH,
            vec![
                prefs_switch_row(
                    &app_entity,
                    "pref-use-gravatar",
                    "加载 Gravatar 头像",
                    Some("根据发件人邮箱哈希请求 Gravatar 公开头像"),
                    prefs.use_gravatar,
                    false,
                    is_hit(win, "pref-use-gravatar"),
                    |p, v| p.use_gravatar = v,
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-sender-logos",
                    "加载公司徽标",
                    Some("按发件人域名展示对应的品牌或企业图标"),
                    prefs.sender_logos,
                    false,
                    is_hit(win, "pref-sender-logos"),
                    |p, v| p.sender_logos = v,
                    p,
                ),
            ],
            p,
        ))
        .child(setting_group(
            "已读回执",
            None,
            CARD_MAX_WIDTH,
            vec![setting_row(
                "pref-read-receipt",
                "发送已读回执",
                Some("当发件人请求阅读回执（Disposition-Notification-To）时的处理策略"),
                segmented_control(
                    "seg-read-receipt",
                    READ_RECEIPT_OPTIONS,
                    current_receipt,
                    false,
                    p,
                    move |val: &str, _, cx| {
                        a_receipt.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |p| p.read_receipt_policy = val.to_string());
                        });
                    },
                ),
                false,
                is_hit(win, "pref-read-receipt"),
                p,
            )],
            p,
        ))
        .into_any_element()
}
