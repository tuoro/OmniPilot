//! 不依赖 `chrono` 的最小 UTC 时间文本工具。
//!
//! 仅用于 `site.lst_mod_date` 与 `sitestatistic.lst_mod_date` 的
//! `YYYY-MM-DD HH:MM:SS` 文本生成。

use std::time::{SystemTime, UNIX_EPOCH};

/// 当前 unix 秒；系统时钟早于 1970 时退化为 0。
pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// 将 unix 秒格式化为 UTC 文本 `YYYY-MM-DD HH:MM:SS`。
pub(crate) fn format_utc_timestamp(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let seconds_of_day = unix_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// 当前 UTC 时间文本。
pub(crate) fn utc_now_text() -> String {
    format_utc_timestamp(unix_now())
}

/// 由 1970-01-01 起算的天数换算为公历年月日（Howard Hinnant 的 civil-from-days）。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::{civil_from_days, format_utc_timestamp};

    #[test]
    fn civil_from_days_handles_epoch_and_leap_years() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(10_957), (2000, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    #[test]
    fn format_utc_timestamp_renders_known_instants() {
        assert_eq!(format_utc_timestamp(0), "1970-01-01 00:00:00");
        assert_eq!(format_utc_timestamp(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(format_utc_timestamp(1_234_567_890), "2009-02-13 23:31:30");
        assert_eq!(format_utc_timestamp(1_700_000_000), "2023-11-14 22:13:20");
        assert_eq!(format_utc_timestamp(1_709_164_800), "2024-02-29 00:00:00");
        assert_eq!(format_utc_timestamp(1_735_689_599), "2024-12-31 23:59:59");
        assert_eq!(format_utc_timestamp(1_735_689_600), "2025-01-01 00:00:00");
    }
}
