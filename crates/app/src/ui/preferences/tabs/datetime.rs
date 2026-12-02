//! 偏好设置 — 日期和时间页。

use gpui_kit::component::v_flex;
use gpui_kit::{px, AnyElement, Context, Entity, IntoElement, ParentElement, Styled};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    combo_button, info_row, is_hit, lookup_label, setting_group, setting_row, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const DATE_STYLE_OPTIONS: &[(&str, &str)] = &[
    ("跟随系统", "system"),
    ("月 / 日 / 年 (Nov 22, 2026)", "month_first"),
    ("日 / 月 / 年 (22 Nov 2026)", "day_first"),
    ("年 - 月 - 日 (2026-11-22)", "year_first"),
];

const CLOCK_STYLE_OPTIONS: &[(&str, &str)] = &[
    ("跟随系统", "system"),
    ("12 小时制 (AM/PM)", "12h"),
    ("24 小时制", "24h"),
];

pub(crate) fn render_date_time(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let prefs = app_entity.read(cx).prefs.clone();
    let now_ts = chrono::Local::now().timestamp();
    let preview = kitemail_mail_core::format_message_datetime(
        now_ts,
        &chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
        &prefs.date_style,
        &prefs.clock_style,
    );
    let a1 = app_entity.clone();
    let a2 = app_entity.clone();

    v_flex()
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap_5()
        .child(setting_group(
            "日期与时间格式",
            Some("实时影响邮件列表时间列与阅读器邮件头日期展示"),
            CARD_MAX_WIDTH,
            vec![
                info_row(
                    "pref-datetime-preview",
                    "当前格式实时预览",
                    preview,
                    false,
                    p,
                ),
                setting_row(
                    "pref-date-style",
                    "日期排列顺序",
                    None,
                    combo_button(
                        "cb-date-style",
                        lookup_label(DATE_STYLE_OPTIONS, &prefs.date_style.as_str(), "跟随系统"),
                        DATE_STYLE_OPTIONS,
                        match prefs.date_style.as_str() {
                            "month_first" => "month_first",
                            "day_first" => "day_first",
                            "year_first" => "year_first",
                            _ => "system",
                        },
                        false,
                        move |style: &str, _, cx| {
                            a1.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.date_style = style.to_string());
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-date-style"),
                    p,
                ),
                setting_row(
                    "pref-clock-style",
                    "时间制式",
                    None,
                    combo_button(
                        "cb-clock-style",
                        lookup_label(CLOCK_STYLE_OPTIONS, &prefs.clock_style.as_str(), "跟随系统"),
                        CLOCK_STYLE_OPTIONS,
                        match prefs.clock_style.as_str() {
                            "12h" => "12h",
                            "24h" => "24h",
                            _ => "system",
                        },
                        false,
                        move |style: &str, _, cx| {
                            a2.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.clock_style = style.to_string());
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-clock-style"),
                    p,
                ),
            ],
            p,
        ))
        .into_any_element()
}
