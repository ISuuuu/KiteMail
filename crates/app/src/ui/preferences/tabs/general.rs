//! 偏好设置 — 常规页。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::{px, AnyElement, Context, Entity, IntoElement, ParentElement, Styled};
use kitemail_mail_core::config::{NotificationButton, NotificationButtons};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, is_hit, lookup_label, prefs_switch_row, setting_group, setting_row,
    CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const PAGE_SIZE_OPTIONS: &[(&str, usize)] = &[
    ("50 封 / 页", 50),
    ("100 封 / 页", 100),
    ("200 封 / 页", 200),
];

const SYNC_INTERVAL_OPTIONS: &[(&str, u32)] = &[
    ("仅手动同步", 0),
    ("每 1 分钟", 1),
    ("每 5 分钟", 5),
    ("每 15 分钟", 15),
    ("每 30 分钟", 30),
];

/// 内置提示音（对齐 Linux `BUILTIN_SOUNDS`）。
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
    let app1 = app_entity.clone();
    let app2 = app_entity.clone();
    let app3 = app_entity.clone();
    let app4 = app_entity.clone();
    let app5 = app_entity.clone();
    let a_sound = app_entity.clone();
    let a_preview = app_entity.clone();

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        .child(setting_group(
            "分页加载",
            None,
            CARD_MAX_WIDTH,
            vec![setting_row(
                "pref-page-size",
                "单页加载邮件数",
                None,
                combo_button(
                    "cb-page-size",
                    lookup_label(PAGE_SIZE_OPTIONS, &prefs.page_size, "100 封 / 页"),
                    PAGE_SIZE_OPTIONS,
                    prefs.page_size,
                    false,
                    move |val: usize, _, cx| {
                        app1.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |p| p.page_size = val);
                        });
                    },
                ),
                false,
                is_hit(win, "pref-page-size"),
                p,
            )],
            p,
        ))
        .child(setting_group(
            "同步与通知",
            None,
            CARD_MAX_WIDTH,
            vec![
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
                    Some("系统判定为按流量计费的网络（固定流量 / 按量计费 / 接近或超出流量上限 / 漫游）时，暂停后台历史索引与未主动请求的远程图片加载；手动同步、打开邮件正文、主动下载附件与发信不受影响。网络状态未知时按普通网络处理"),
                    prefs.metered_save_data,
                    false,
                    is_hit(win, "pref-metered-save-data"),
                    |p, v| p.metered_save_data = v,
                    p,
                ),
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
                    Some("内置 4 种提示音（对齐 Linux 版）"),
                    h_flex()
                        .gap_1p5()
                        .items_center()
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
                            !prefs.desktop_notifications || !prefs.notification_sound_enabled,
                            move |val: &str, _, cx| {
                                a_sound.update(cx, |app, cx| {
                                    app.mutate_preferences(cx, |p| {
                                        p.notification_sound = val.to_string();
                                    });
                                });
                            },
                        ))
                        .child(
                            // 试听与实际通知共用同一播放入口，可反复点击重听；
                            // 不受「新邮件提示音」开关限制，便于开启前先选音色。
                            Button::new("btn-sound-preview")
                                .outline()
                                .compact()
                                .icon(IconName::Play)
                                .tooltip("试听当前提示音（可重复点击）")
                                .disabled(!prefs.desktop_notifications)
                                .on_click(move |_, _, cx| {
                                    a_preview.update(cx, |app, _| {
                                        app.preview_notification_sound();
                                    });
                                }),
                        )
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
        // WP-05：通知操作按钮（对齐 Linux general.rs "Notification Buttons"
        // 组：6 选 3，超出置灰）。
        .child(setting_group(
            "通知操作按钮",
            Some("单封邮件的通知最多显示 3 个操作按钮，超过后其余按钮置灰（通知按钮的实际渲染随后续通知工作落地）"),
            CARD_MAX_WIDTH,
            {
                let buttons = NotificationButtons::from_list(&prefs.notification_buttons);
                let mut rows: Vec<AnyElement> = Vec::new();
                for (idx, btn) in NotificationButton::ALL.iter().copied().enumerate() {
                    let (key, row_id) = NOTIFY_BUTTON_IDS[idx];
                    debug_assert_eq!(key, btn.key());
                    rows.push(prefs_switch_row(
                        &app_entity,
                        row_id,
                        btn.label(),
                        None,
                        buttons.get(btn),
                        !prefs.desktop_notifications || !buttons.row_sensitive(btn),
                        is_hit(win, row_id),
                        move |p: &mut kitemail_mail_core::config::AppPreferences, v: bool| {
                            let mut b = NotificationButtons::from_list(&p.notification_buttons);
                            b.set(btn, v);
                            p.notification_buttons = b.to_list();
                        },
                        p,
                    ));
                }
                rows
            },
            p,
        ))
        .into_any_element()
}
