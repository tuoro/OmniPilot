//! 无状态工具：SHA-256/十六进制、ISO-8601、ETag、下载文件名净化与 CSPRNG 洗牌。

use std::path::Path;

use sha2::{Digest as _, Sha256};

/// 把可选字符串规范化为非空（去除首尾空白）的 `&str`。
pub(crate) fn non_empty(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// 小写十六进制编码。
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        output.push(char::from(DIGITS[usize::from(byte >> 4)]));
        output.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    output
}

/// SHA-256 摘要的小写十六进制。
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

/// Unix 秒转 ISO-8601 UTC 时间戳（`YYYY-MM-DDTHH:MM:SSZ`）。
///
/// 采用 Howard Hinnant 的 civil-from-days 算法，避免引入日期时间依赖。
pub(crate) fn iso8601_utc(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let remainder = unix_seconds.rem_euclid(86_400);
    let hour = remainder / 3_600;
    let minute = (remainder % 3_600) / 60;
    let second = remainder % 60;

    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// 强 ETag：内容 SHA-256 的带引号十六进制。
pub(crate) fn etag_for_bytes(bytes: &[u8]) -> String {
    format!("\"{}\"", sha256_hex(bytes))
}

/// 从任意媒体路径生成 ASCII 安全的下载文件名（绝不含目录、引号、反斜杠或控制字符）。
pub(crate) fn sanitize_download_filename(path: &str) -> String {
    let basename = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    let mut output = String::new();
    for character in basename.chars() {
        if output.len() >= 120 {
            break;
        }
        match character {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' | '_' | ' ' => output.push(character),
            '"' | '\\' | '/' => {}
            c if c.is_control() => {}
            _ => output.push('_'),
        }
    }
    let trimmed = output.trim_matches(['.', ' ']).trim();
    if trimmed.is_empty() {
        "download".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 无偏的 CSPRNG 均匀整数（拒绝采样），`bound` 为 0 或 1 时返回 0。
#[cfg(test)]
pub(crate) fn random_below(bound: u64) -> Result<u64, getrandom::Error> {
    if bound <= 1 {
        return Ok(0);
    }
    // 2^64 以下最大的 bound 倍数；拒绝 [limit, 2^64) 以消除取模偏差。
    let limit = u64::MAX - (u64::MAX % bound);
    loop {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes)?;
        let value = u64::from_le_bytes(bytes);
        if value < limit {
            return Ok(value % bound);
        }
    }
}

/// Fisher-Yates 洗牌（getrandom CSPRNG）。
#[cfg(test)]
pub(crate) fn shuffle<T>(items: &mut [T]) -> Result<(), getrandom::Error> {
    for index in (1..items.len()).rev() {
        let target = random_below(index as u64 + 1)? as usize;
        items.swap(index, target);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        etag_for_bytes, hex_lower, iso8601_utc, non_empty, random_below,
        sanitize_download_filename, sha256_hex, shuffle,
    };

    #[test]
    fn hex_and_sha256_are_lowercase_and_stable() {
        assert_eq!(hex_lower(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn iso8601_formats_known_timestamps() {
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601_utc(86_399), "1970-01-01T23:59:59Z");
        assert_eq!(iso8601_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso8601_utc(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn etag_is_quoted_content_hash() {
        let etag = etag_for_bytes(b"cover-bytes");
        assert!(etag.starts_with('"'));
        assert!(etag.ends_with('"'));
        assert_eq!(etag.len(), 66);
        assert_eq!(etag, etag_for_bytes(b"cover-bytes"));
        assert_ne!(etag, etag_for_bytes(b"other-bytes"));
    }

    #[test]
    fn download_filename_is_ascii_safe_and_has_no_directories() {
        assert_eq!(
            sanitize_download_filename("/srv/music/Artist/Album/01 - A \"quoted\" song.mp3"),
            "01 - A quoted song.mp3"
        );
        assert_eq!(
            sanitize_download_filename("/srv/music/专辑/歌曲.flac"),
            "__.flac"
        );
        assert_eq!(sanitize_download_filename("/srv/music/.."), "download");
        assert_eq!(
            sanitize_download_filename("/srv/music/a\\b\r\nc.mp3"),
            "abc.mp3"
        );
        assert!(!sanitize_download_filename("/etc/passwd").contains('/'));
    }

    #[test]
    fn non_empty_trims_and_filters_blank() {
        assert_eq!(non_empty(&Some("  Artist  ".to_owned())), Some("Artist"));
        assert_eq!(non_empty(&Some("   ".to_owned())), None);
        assert_eq!(non_empty(&None), None);
    }

    #[test]
    fn random_below_is_in_range_and_shuffle_is_a_permutation() {
        for bound in [0_u64, 1, 2, 3, 10, 1_000] {
            for _ in 0..32 {
                let value = random_below(bound).expect("getrandom");
                assert!(value < bound.max(1), "value={value} bound={bound}");
            }
        }
        let mut items: Vec<u64> = (0..64).collect();
        shuffle(&mut items).expect("getrandom");
        items.sort_unstable();
        assert_eq!(items, (0..64).collect::<Vec<_>>());
    }
}
