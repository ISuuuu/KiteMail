//! 系统日期 / 时钟本身的写法（审计第 13 项：日期与时钟跟随系统）。
//!
//! KiteMail 的界面文案是中文，但日期顺序与时钟制式不是界面语言的一部分：
//! 桌面设成德语的人期望 `23. Aug 2025` 与 `14:03`，而不是 `Aug 23, 2025`
//! 与 `2:03 PM`。`chrono` 只认格式串、没有区域概念，所以这里向 Windows 要：
//! `GetDateFormatEx` / `GetTimeFormatEx` 配 `LOCALE_NAME_USER_DEFAULT`
//! （即空指针）读到本机短日期与时钟。只取「字段顺序」「月份本地缩写」
//! 「系统时钟写法」，版式仍由 mail-core 自己决定。
//!
//! 区域设置在一个进程里不会自己变，所以顺序、分隔符与月份名只读一次；
//! 任何一次调用失败都返回 `None`，由调用方静默退回原来的固定数字格式。

use std::sync::OnceLock;

use chrono::{DateTime, Datelike, Local, Timelike};
use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::Globalization::{
    GetDateFormatEx, GetTimeFormatEx, GetUserDefaultLocaleName, ENUM_DATE_FORMATS_FLAGS,
    TIME_NOSECONDS,
};

use super::{collapse_spaces, date_order_from_probe, SystemDateStyle};

/// `LOCALE_NAME_USER_DEFAULT`：空指针即「当前用户的区域设置」。
const USER_DEFAULT: windows_sys::core::PCWSTR = std::ptr::null();

/// 探测用的那一天：25 日与 12 月的数字不会被误认成对方，2026 也不会。
const PROBE_DAY: SYSTEMTIME = SYSTEMTIME {
    wYear: 2026,
    wMonth: 12,
    wDayOfWeek: 5,
    wDay: 25,
    wHour: 12,
    wMinute: 0,
    wSecond: 0,
    wMilliseconds: 0,
};

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn system_time_from_parts(
    year: i32,
    month: u32,
    weekday_sun0: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<SYSTEMTIME> {
    let year = u16::try_from(year)
        .ok()
        .filter(|&y| (1601..=30827).contains(&y))?;
    Some(SYSTEMTIME {
        wYear: year,
        wMonth: month as u16,
        wDayOfWeek: weekday_sun0 as u16,
        wDay: day as u16,
        wHour: hour as u16,
        wMinute: minute as u16,
        wSecond: second as u16,
        wMilliseconds: 0,
    })
}

fn system_time(dt: &DateTime<Local>) -> Option<SYSTEMTIME> {
    system_time_from_parts(
        dt.year(),
        dt.month(),
        dt.weekday().num_days_from_sunday(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    )
}

/// 把 API 写进缓冲区的 UTF-16 取出来：返回值是含结尾 0 的码元数，0 表示失败。
/// 顺带压掉多余空白——有些区域会给月份补空格（日语「 8月」）。
fn take(buf: &[u16], written: i32) -> Option<String> {
    let len = written
        .checked_sub(1)
        .and_then(|n| usize::try_from(n).ok())?;
    if len == 0 || len > buf.len() {
        return None;
    }
    let text = collapse_spaces(&String::from_utf16_lossy(&buf[..len]));
    (!text.is_empty()).then_some(text)
}

/// 系统自己的日期写法；`pattern` 为空表示「用本机设置的短日期」。
fn date(st: &SYSTEMTIME, pattern: Option<&str>, flags: ENUM_DATE_FORMATS_FLAGS) -> Option<String> {
    let mut buf = [0u16; 128];
    let pattern = pattern.map(wide);
    let written = unsafe {
        GetDateFormatEx(
            USER_DEFAULT,
            flags,
            st,
            pattern.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
            buf.as_mut_ptr(),
            buf.len() as i32,
            USER_DEFAULT, // lpCalendar：空表示默认公历
        )
    };
    take(&buf, written)
}

fn detect_style_from_probe(probe: &str) -> Option<SystemDateStyle> {
    let normalized;
    let for_order = if probe.contains("2026") {
        probe
    } else {
        normalized = probe.replacen("26", "2026", 1);
        normalized.as_str()
    };
    let order = date_order_from_probe(for_order)?;
    Some(SystemDateStyle {
        order,
        day_dot: probe.contains("25."),
    })
}

/// 本机短日期的排列顺序，以及日与月之间是否带点分隔（德语 `25.12.2026`）。
pub(crate) fn style() -> Option<SystemDateStyle> {
    static STYLE: OnceLock<Option<SystemDateStyle>> = OnceLock::new();
    *STYLE.get_or_init(|| {
        let probe = date(&PROBE_DAY, None, 0)?;
        detect_style_from_probe(&probe)
    })
}

/// 系统语言里的月份缩写（`Aug` / `Aug.` / `8月`）。
pub(crate) fn month_name(month: u32) -> Option<String> {
    static NAMES: OnceLock<[Option<String>; 12]> = OnceLock::new();
    let names = NAMES.get_or_init(|| std::array::from_fn(|i| month_abbr_system(i as u32 + 1)));
    names.get(month.checked_sub(1)? as usize).cloned().flatten()
}

fn month_abbr_system(month: u32) -> Option<String> {
    let mut st = PROBE_DAY;
    st.wMonth = month as u16;
    st.wDay = 1;
    date(&st, Some("MMM"), 0)
}

/// 系统时钟写法：跟着桌面的 12／24 小时制与 AM/PM 写法，去掉秒。
pub(crate) fn clock(dt: &DateTime<Local>) -> Option<String> {
    let st = system_time(dt)?;
    let mut buf = [0u16; 128];
    let written = unsafe {
        GetTimeFormatEx(
            USER_DEFAULT,
            TIME_NOSECONDS,
            &st,
            std::ptr::null(),
            buf.as_mut_ptr(),
            buf.len() as i32,
        )
    };
    take(&buf, written)
}

/// 当前用户的 BCP 47 区域标签（例如 `zh-CN`、`en-US`）；失败时返回 `None`。
pub(crate) fn locale_tag() -> Option<String> {
    // Win32 LOCALE_NAME_MAX_LENGTH = 85（含结尾 NUL）。
    let mut buf = [0u16; 85];
    let written = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    take(&buf, written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DateOrder;

    #[test]
    fn system_time_rejects_negative_and_out_of_range_years() {
        assert!(system_time_from_parts(-5, 6, 0, 15, 12, 0, 0).is_none());
        assert!(system_time_from_parts(1599, 12, 0, 31, 12, 0, 0).is_none());
        assert!(system_time_from_parts(40000, 1, 0, 1, 0, 0, 0).is_none());
        assert_eq!(
            system_time_from_parts(2026, 12, 5, 25, 12, 0, 0)
                .unwrap()
                .wYear,
            2026
        );
    }

    #[test]
    fn take_handles_zero_and_i32_min_without_overflow() {
        let buf = [b'a' as u16, 0];
        assert_eq!(take(&buf, 0), None);
        assert_eq!(take(&buf, i32::MIN), None);
        assert_eq!(take(&buf, 2).as_deref(), Some("a"));
    }

    #[test]
    fn detect_style_supports_two_digit_year_short_dates() {
        let ymd = detect_style_from_probe("26/12/25").unwrap();
        assert!(matches!(ymd.order, DateOrder::YearFirst));
        assert!(!ymd.day_dot);

        let dmy_dot = detect_style_from_probe("25.12.26").unwrap();
        assert!(matches!(dmy_dot.order, DateOrder::DayFirst));
        assert!(dmy_dot.day_dot);

        let mdy = detect_style_from_probe("12/25/26").unwrap();
        assert!(matches!(mdy.order, DateOrder::MonthFirst));
    }
}
