//! 偏好设置 — 常规页。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled,
};
use kitemail_mail_core::config::{NotificationButton, NotificationButtons};

use crate::app::HylkiApp;
use crate::i18n::tr;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, is_hit, lookup_label, prefs_switch_row, segmented_control,
    setting_group, setting_row, status_badge, take_search_scroll_anchor, BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const PAGE_SIZE_OPTIONS: &[(&str, Option<IconName>, usize)] = &[
    ("50 封", None, 50),
    ("100 封", None, 100),
    ("200 封", None, 200),
];

const SYNC_INTERVAL_OPTIONS: &[(&str, u32)] = &[
    ("仅手动同步", 0),
    ("每 1 分钟", 1),
    ("每 5 分钟", 5),
    ("每 15 分钟", 15),
    ("每 30 分钟", 30),
];

/// 内置提示音。
const NOTIFICATION_SOUND_OPTIONS: &[(&str, &str)] = &[
    ("点击 (Click)", "click"),
    ("低鸣 (Hum)", "hum"),
    ("弦音 (String)", "string"),
    ("摇摆 (Swing)", "swing"),
];

/// 通知操作按钮的行 / 控件 id（与 `NotificationButton::ALL` 顺序一致）。
const NOTIFY_BUTTON_IDS: [(&str, &str); 6] = [
    ("mark_read", "pref-notify-btn-mark-read"),
    ("archive", "pref-notify-btn-archive"),
    ("delete", "pref-notify-btn-delete"),
    ("reply", "pref-notify-btn-reply"),
    ("forward", "pref-notify-btn-forward"),
    ("spam", "pref-notify-btn-spam"),
];

pub(crate) fn render_general(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let prefs = app_entity.read(cx).prefs.clone();
    let sound_muted = prefs.desktop_notifications && !prefs.notification_sound_enabled;
    let app_lang = app_entity.clone();
    let app1 = app_entity.clone();
    let app2 = app_entity.clone();
    let app3 = app_entity.clone();
    let app4 = app_entity.clone();
    let app5 = app_entity.clone();
    let a_sound = app_entity.clone();
    let a_preview = app_entity.clone();

    let language_options = [
        (tr("跟随系统", "System"), None, "system"),
        ("简体中文", None, "zh-CN"),
        ("English", None, "en-US"),
    ];
    let current_language = match prefs.language.trim().to_ascii_lowercase().as_str() {
        "zh-cn" => "zh-CN",
        "en-us" => "en-US",
        _ => "system",
    };

    let buttons = NotificationButtons::from_list(&prefs.notification_buttons);
    let selected_count = buttons.count();
    let notif_btn_subtitle = if !prefs.desktop_notifications {
        "开启「新邮件桌面通知」后可配置通知弹窗上的快捷操作按钮"
    } else if buttons.full() {
        "已选满 3 项快捷操作；取消任一已选项后可更换其他操作"
    } else {
        "选择显示在桌面通知弹窗上的快捷操作（最多可选 3 项）"
    };

    let notify_items: Vec<(NotificationButton, &str)> = NotificationButton::ALL
        .iter()
        .copied()
        .enumerate()
        .map(|(idx, btn)| {
            let (key, row_id) = NOTIFY_BUTTON_IDS[idx];
            debug_assert_eq!(key, btn.key());
            (btn, row_id)
        })
        .collect();

    let mut notify_grid = v_flex().w_full().gap_2p5();
    for chunk in notify_items.chunks(3) {
        let mut row = h_flex().w_full().gap_2p5();
        for &(btn, row_id) in chunk {
            let checked = buttons.get(btn);
            let sensitive = prefs.desktop_notifications && buttons.row_sensitive(btn);
            let hit = is_hit(win, row_id);
            let card_bg = if hit {
                p.accent.opacity(0.18)
            } else if checked {
                p.accent_soft()
            } else {
                p.surface
            };
            let border_color = if checked && prefs.desktop_notifications {
                p.accent
            } else {
                p.border
            };
            let text_color = if !prefs.desktop_notifications || (!checked && !sensitive) {
                p.text_muted
            } else if checked {
                p.accent
            } else {
                p.text
            };
            let hover_bg = p.surface_raised;
            let app_btn = app_entity.clone();

            row = row.child(
                h_flex()
                    .id(row_id)
                    .flex_1()
                    .min_w_0()
                    .min_h(px(42.0))
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(border_color)
                    .bg(card_bg)
                    .when(hit, |el| el.anchor_scroll(take_search_scroll_anchor()))
                    .when(!sensitive, |el| el.opacity(0.45))
                    .when(sensitive, |el| {
                        el.cursor_pointer()
                            .when(!checked, |e| e.hover(move |s| s.bg(hover_bg)))
                            .on_click(move |_, _, cx| {
                                app_btn.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, |p| {
                                        let mut b =
                                            NotificationButtons::from_list(&p.notification_buttons);
                                        b.set(btn, !checked);
                                        p.notification_buttons = b.to_list();
                                    });
                                });
                            })
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(if checked {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(text_color)
                            .child(btn.label()),
                    )
                    .when(checked, |el| {
                        el.child(
                            Icon::new(IconName::Check)
                                .xsmall()
                                .flex_shrink_0()
                                .text_color(if prefs.desktop_notifications {
                                    p.accent
                                } else {
                                    p.text_muted
                                }),
                        )
                    }),
            );
        }
        notify_grid = notify_grid.child(row);
    }

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        .child(setting_group(
            tr("语言", "Language"),
            None,
            CARD_MAX_WIDTH,
            vec![setting_row(
                "pref-ui-language",
                tr("界面语言", "Interface Language"),
                Some(tr(
                    "当前 English 为首批核心界面覆盖，其余设置与系统提示将持续补全",
                    "English currently covers the core interface; remaining settings and system prompts will follow.",
                )),
                segmented_control(
                    "seg-ui-language",
                    &language_options,
                    current_language,
                    false,
                    p,
                    move |val: &str, _, cx| {
                        app_lang.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |p| p.language = val.to_string());
                        });
                    },
                ),
                false,
                is_hit(win, "pref-ui-language"),
                p,
            )],
            p,
        ))
        .child(setting_group(
            "列表加载与同步",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-page-size",
                    "单页加载邮件数",
                    Some("每次分页拉取与渲染的邮件条数"),
                    segmented_control(
                        "seg-page-size",
                        PAGE_SIZE_OPTIONS,
                        prefs.page_size,
                        false,
                        p,
                        move |val: usize, _, cx| {
                            app1.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.page_size = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-page-size"),
                    p,
                ),
                setting_row(
                    "pref-auto-sync",
                    "自动后台同步间隔",
                    Some("按设定分钟轮询所有已配置邮箱的新邮件"),
                    combo_button(
                        "cb-auto-sync",
                        lookup_label(SYNC_INTERVAL_OPTIONS, &prefs.auto_sync_minutes, "每 5 分钟"),
                        SYNC_INTERVAL_OPTIONS,
                        prefs.auto_sync_minutes,
                        false,
                        move |val: u32, _, cx| {
                            app2.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.auto_sync_minutes = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-auto-sync"),
                    p,
                ),
                setting_row(
                    "pref-push-enabled",
                    "启用实时推送（IMAP IDLE / 增量脉冲）",
                    Some("在后台维持实时监听连接以便秒级感知新邮件到达"),
                    bool_switch(
                        "sw-push-enabled",
                        prefs.push_enabled,
                        false,
                        move |val, _, cx| {
                            app3.update(cx, |app, cx| {
                                app.set_push_enabled(val, cx);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-push-enabled"),
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-metered-save-data",
                    "按流量计费连接省流",
                    Some("在按流量计费网络下暂停后台索引与自动加载远程图片；手动同步、看信、下载附件与发信不受影响"),
                    prefs.metered_save_data,
                    false,
                    is_hit(win, "pref-metered-save-data"),
                    |p, v| p.metered_save_data = v,
                    p,
                ),
            ],
            p,
        ))
        .child(setting_group(
            "桌面通知与提示音",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-desktop-notifications",
                    "新邮件桌面通知",
                    Some("同步发现新增未读邮件时通过 Windows 托盘弹出提示"),
                    bool_switch(
                        "sw-desktop-notif",
                        prefs.desktop_notifications,
                        false,
                        move |val, _, cx| {
                            app4.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.desktop_notifications = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-desktop-notifications"),
                    p,
                ),
                setting_row(
                    "pref-notification-content",
                    "在桌面通知中显示发件人与主题",
                    Some("关闭后通知仅提示「收到新邮件 / 封数」，保护锁屏及旁观隐私"),
                    bool_switch(
                        "sw-notif-content",
                        prefs.notification_show_content,
                        !prefs.desktop_notifications,
                        move |val, _, cx| {
                            app5.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.notification_show_content = val);
                            });
                        },
                    ),
                    !prefs.desktop_notifications,
                    is_hit(win, "pref-notification-content"),
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-notification-sound",
                    "新邮件提示音",
                    Some("收到新邮件时播放随包提示音；同一批新信只响一次，多封合并不叠加"),
                    prefs.notification_sound_enabled,
                    !prefs.desktop_notifications,
                    is_hit(win, "pref-notification-sound"),
                    |p, v| p.notification_sound_enabled = v,
                    p,
                ),
                setting_row(
                    "pref-notification-sound-choice",
                    "提示音选择",
                    Some(if sound_muted {
                        "当前已静音：已关闭新邮件提示音，通知弹出时不播放声音"
                    } else {
                        "选择内置提示音并点击右侧按钮试听"
                    }),
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .when(sound_muted, |el| {
                            el.child(status_badge("当前已静音", BadgeTone::Muted, p))
                        })
                        .child(combo_button(
                            "cb-notification-sound",
                            lookup_label(
                                NOTIFICATION_SOUND_OPTIONS,
                                &prefs.notification_sound.as_str(),
                                NOTIFICATION_SOUND_OPTIONS[0].0,
                            ),
                            NOTIFICATION_SOUND_OPTIONS,
                            match prefs.notification_sound.as_str() {
                                "hum" => "hum",
                                "string" => "string",
                                "swing" => "swing",
                                _ => "click",
                            },
                            !prefs.desktop_notifications,
                            move |val: &str, _, cx| {
                                a_sound.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, |p| {
                                        p.notification_sound = val.to_string();
                                    });
                                });
                            },
                        ))
                        .child({
                            let preview_btn = if sound_muted {
                                Button::new("btn-sound-preview").ghost()
                            } else {
                                Button::new("btn-sound-preview").outline()
                            };
                            div()
                                .when(sound_muted, |el| el.opacity(0.65))
                                .child(
                                    preview_btn
                                        .compact()
                                        .icon(IconName::Play)
                                        .tooltip(if sound_muted {
                                            "当前已静音（仍可点击试听音色）"
                                        } else {
                                            "试听当前提示音（可重复点击）"
                                        })
                                        .disabled(!prefs.desktop_notifications)
                                        .on_click(move |_, _, cx| {
                                            a_preview.update(cx, |app, _| {
                                                app.preview_notification_sound();
                                            });
                                        }),
                                )
                        })
                        .into_any_element(),
                    !prefs.desktop_notifications,
                    is_hit(win, "pref-notification-sound-choice"),
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-send-sound",
                    "发送邮件提示音",
                    Some("邮件经服务器确认发出后播放提示音；撤销、排队与失败不发声"),
                    prefs.send_sound_enabled,
                    false,
                    is_hit(win, "pref-send-sound"),
                    |p, v| p.send_sound_enabled = v,
                    p,
                ),
            ],
            p,
        ))
        .child(
            v_flex()
                .w_full()
                .max_w(px(CARD_MAX_WIDTH))
                .gap_1p5()
                .child(
                    h_flex()
                        .px_1()
                        .items_start()
                        .justify_between()
                        .gap_3()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child("通知快捷操作"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text_muted)
                                        .child(SharedString::from(notif_btn_subtitle)),
                                ),
                        )
                        .child(status_badge(
                            format!("已选 {selected_count} / {}", NotificationButtons::MAX),
                            if !prefs.desktop_notifications {
                                BadgeTone::Muted
                            } else if buttons.full() {
                                BadgeTone::Accent
                            } else {
                                BadgeTone::Muted
                            },
                            p,
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .p_3()
                        .rounded(px(12.0))
                        .bg(p.surface_raised)
                        .border_1()
                        .border_color(p.border)
                        .child(notify_grid),
                ),
        )
        .into_any_element()
}
