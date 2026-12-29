//! Unix 秒时钟工具。

use std::time::{SystemTime, UNIX_EPOCH};

/// 当前 Unix 秒；系统时钟早于 1970 时退化为 0。
pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn unix_now_is_plausible() {
        assert!(super::unix_now() > 1_600_000_000);
    }
}
