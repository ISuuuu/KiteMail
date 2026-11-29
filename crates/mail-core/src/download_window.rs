//! 历史下载窗口（审计第 6 项）：把账号的 `download_window_days` 换算成
//! IMAP `SINCE` 与 Graph `receivedDateTime ge` 的时间下限。
//!
//! `0` 表示全部历史（无下限）。其余档位（`30` / `90` / `365`）统一换算成
//! 「今天往前 N 天的 UTC 零点」，作为后台自动缓存与自动预取的时间下限。
//! 这里只产出下限，不碰缓存：已有缓存照旧可读，用户显式同步或主动查看更早
//! 邮件时不传下限，因此不受窗口限制。

use chrono::{Days, NaiveDate};

/// 历史下载窗口的时间下限（UTC 零点对应的日期）。`days == 0` → `None`（全部历史）。
///
/// 天数大到换算溢出时退回 [`NaiveDate::MIN`]：等价于「不限」，比 panic 或
/// 误判成一个很近的窗口安全。
pub fn floor_date(days: u32, today: NaiveDate) -> Option<NaiveDate> {
    if days == 0 {
        return None;
    }
    let back = u64::from(days);
    Some(
        today
            .checked_sub_days(Days::new(back))
            .unwrap_or(NaiveDate::MIN),
    )
}

/// 历史下载窗口的 Unix 秒下限（下限当天 UTC 零点），供缓存里的 `date_ts` 比较。
pub fn floor_timestamp(days: u32, today: NaiveDate) -> Option<i64> {
    floor_date(days, today)
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|dt| dt.and_utc().timestamp())
}

/// IMAP `UID SEARCH SINCE` 的日期参数，例如 `01-Feb-2026`。
///
/// IMAP 的 `SINCE` 按服务器内部日期的「天」比较，取到日即可，与下限零点同义。
pub fn imap_since(days: u32, today: NaiveDate) -> Option<String> {
    floor_date(days, today).map(|date| date.format("%d-%b-%Y").to_string())
}

/// Graph 分页 `$filter=receivedDateTime ge <值>` 的取值（RFC 3339 UTC）。
pub fn graph_since(days: u32, today: NaiveDate) -> Option<String> {
    floor_date(days, today).map(|date| format!("{}T00:00:00Z", date.format("%Y-%m-%d")))
}

/// 时间戳 `ts` 是否落在窗口内。窗口为 `0`、或下限无法换算时一律视为窗口内，
/// 避免因为换算失败把后台任务永久挡住。
///
/// 边界含下限当天零点：恰好等于下限的邮件算窗口内，早一秒算窗口外。
pub fn within(days: u32, ts: i64, today: NaiveDate) -> bool {
    match floor_timestamp(days, today) {
        Some(floor) => ts >= floor,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{floor_date, floor_timestamp, graph_since, imap_since, within};
    use chrono::NaiveDate;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("测试日期合法")
    }

    #[test]
    fn zero_days_means_all_history() {
        let today = date(2026, 11, 29);
        assert_eq!(floor_date(0, today), None);
        assert_eq!(floor_timestamp(0, today), None);
        assert_eq!(imap_since(0, today), None);
        assert_eq!(graph_since(0, today), None);
        // 全部历史：任何时间戳都在窗口内。
        assert!(within(0, 0, today));
        assert!(within(0, -86_400, today));
    }

    #[test]
    fn days_convert_to_utc_midnight_floor() {
        let today = date(2026, 11, 29);
        assert_eq!(floor_date(30, today), Some(date(2026, 10, 30)));
        assert_eq!(floor_date(90, today), Some(date(2026, 8, 31)));
        assert_eq!(floor_date(365, today), Some(date(2025, 11, 29)));
        assert_eq!(
            floor_timestamp(30, today),
            Some(
                date(2026, 10, 30)
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp()
            )
        );
    }

    #[test]
    fn days_format_for_imap_and_graph() {
        let today = date(2026, 3, 31);
        assert_eq!(imap_since(30, today).as_deref(), Some("01-Mar-2026"));
        assert_eq!(
            graph_since(30, today).as_deref(),
            Some("2026-03-01T00:00:00Z")
        );
        // 跨年：去年同日期。
        assert_eq!(imap_since(365, today).as_deref(), Some("31-Mar-2025"));
        assert_eq!(
            graph_since(365, today).as_deref(),
            Some("2025-03-31T00:00:00Z")
        );
    }

    #[test]
    fn window_boundary_is_inclusive() {
        let today = date(2026, 11, 29);
        let floor = floor_timestamp(7, today).expect("有下限");
        assert!(within(7, floor, today), "恰好落在下限零点算窗口内");
        assert!(within(7, floor + 1, today));
        assert!(!within(7, floor - 1, today), "早一秒即窗口外");
    }

    #[test]
    fn huge_window_does_not_panic() {
        let today = date(2026, 11, 29);
        // 超出 NaiveDate 可表示范围时退回「不限」，不 panic。
        assert_eq!(floor_date(u32::MAX, today), Some(NaiveDate::MIN));
        // 很大的窗口：下限远在一百年前之前，1970 年的时间戳仍在窗口内。
        assert!(within(100_000, 0, today));
    }
}
