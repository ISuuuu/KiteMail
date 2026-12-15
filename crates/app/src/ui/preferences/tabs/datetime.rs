//! 偏好设置 — 日期和时间页。

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled,
};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    combo_button, is_hit, lookup_label, segmented_control, setting_group, setting_row,
    status_badge, take_search_scroll_anchor, BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

const DATE_STYLE_OPTIONS: &[(&str, &str)] = &[
    ("跟随系统", "system"),
    ("月 / 日 / 年 (Nov 22, 2026)", "month_first"),
    ("日 / 月 / 年 (22 Nov 2026)", "day_first"),
    ("年 - 月 - 日 (2026-11-22)", "year_first"),
];

const CLOCK_STYLE_OPTIONS: &[(&str, Option<gpui_kit::assets::IconName>, &str)] = &[
    ("跟随系统", None, "system"),
    ("12 小时制", None, "12h"),
    ("24 小时制", None, "24h"),
];

fn local_ts_for(date: NaiveDate, hour: u32, min: u32) -> i64 {
    let time = NaiveTime::from_hms_opt(hour, min, 0).unwrap_or_default();
    let naive = NaiveDateTime::new(date, time);
    Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| Local.from_local_datetime(&naive).latest())
        .map(|dt| dt.timestamp())
        .unwrap_or_else(|| Local::now().timestamp())
}

fn preview_cell(label: &'static str, value: String, p: &HylkiPalette) -> AnyElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .px_2p5()
        .py_2()
        .gap_0p5()
        .rounded(px(6.0))
        .bg(p.surface_raised)
        .border_1()
        .border_color(p.border)
        .child(div().text_xs().text_color(p.text_muted).child(label))
        .child(
            div()
                .truncate()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(SharedString::from(value)),
        )
        .into_any_element()
}

pub(crate) fn render_date_time(
    win: &SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let prefs = app_entity.read(cx).prefs.clone();
    let now = Local::now();
    let today_date = now.date_naive();
    let today_ts = local_ts_for(today_date, 14, 35);

    let this_year_date = if today_date.month() == 11 && today_date.day() == 22 {
        NaiveDate::from_ymd_opt(today_date.year(), 10, 22).unwrap_or(today_date)
    } else {
        NaiveDate::from_ymd_opt(today_date.year(), 11, 22).unwrap_or(today_date)
    };
    let this_year_ts = local_ts_for(this_year_date, 14, 35);

    let prev_year_date =
        NaiveDate::from_ymd_opt(today_date.year() - 1, 11, 22).unwrap_or(today_date);
    let prev_year_ts = local_ts_for(prev_year_date, 14, 35);

    let reader_sample_date = NaiveDate::from_ymd_opt(2026, 11, 22).unwrap_or(today_date);
    let reader_sample_ts = local_ts_for(reader_sample_date, 14, 35);

    let preview_today = kitemail_mail_core::format_message_date(
        today_ts,
        "14:35",
        &prefs.date_style,
        &prefs.clock_style,
        today_ts,
    );
    let preview_this_year = kitemail_mail_core::format_message_date(
        this_year_ts,
        &this_year_date.format("%m-%d").to_string(),
        &prefs.date_style,
        &prefs.clock_style,
        today_ts,
    );
    let preview_prev_year = kitemail_mail_core::format_message_date(
        prev_year_ts,
        &prev_year_date.format("%Y-%m-%d").to_string(),
        &prefs.date_style,
        &prefs.clock_style,
        today_ts,
    );
    let preview_reader = kitemail_mail_core::format_message_datetime(
        reader_sample_ts,
        "2026-11-22 14:35",
        &prefs.date_style,
        &prefs.clock_style,
    );

    let current_date_style = match prefs.date_style.as_str() {
        "month_first" => "month_first",
        "day_first" => "day_first",
        "year_first" => "year_first",
        _ => "system",
    };
    let current_clock_style = match prefs.clock_style.as_str() {
        "12h" => "12h",
        "24h" => "24h",
        _ => "system",
    };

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
                v_flex()
                    .id("pref-datetime-preview")
                    .w_full()
                    .px_4()
                    .py_3()
                    .gap_2p5()
                    .when(is_hit(win, "pref-datetime-preview"), |el| {
                        el.anchor_scroll(take_search_scroll_anchor())
                            .bg(p.accent.opacity(0.18))
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text)
                                            .child("当前格式实时预览"),
                                    )
                                    .child(div().text_xs().text_color(p.text_muted).child(
                                        "以代表性时间点对照展示月/日顺序与 12/24 小时制差异",
                                    )),
                            )
                            .child(status_badge("基准 2026-11-22 14:35", BadgeTone::Muted, p)),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .p_3()
                            .gap_2p5()
                            .rounded(px(8.0))
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.border)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_muted)
                                    .child("邮件列表时间列"),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .child(preview_cell("今天", preview_today, p))
                                    .child(preview_cell("今年内", preview_this_year, p))
                                    .child(preview_cell("往年", preview_prev_year, p)),
                            )
                            .child(div().w_full().h(px(1.0)).bg(p.border))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_muted)
                                            .child("阅读器完整时间"),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(SharedString::from(preview_reader)),
                                    ),
                            ),
                    )
                    .into_any_element(),
                setting_row(
                    "pref-date-style",
                    "日期排列顺序",
                    Some("调整月、日、年的排列顺序，或自动跟随系统短日期设置"),
                    combo_button(
                        "cb-date-style",
                        lookup_label(DATE_STYLE_OPTIONS, &prefs.date_style.as_str(), "跟随系统"),
                        DATE_STYLE_OPTIONS,
                        current_date_style,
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
                    Some("选择跟随系统区域设置、12 小时制 (AM/PM) 或 24 小时制"),
                    segmented_control(
                        "seg-clock-style",
                        CLOCK_STYLE_OPTIONS,
                        current_clock_style,
                        false,
                        p,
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
