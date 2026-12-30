//! 纯函数辅助：ticks 转换、路径相对化、文件名净化、进度计算与 ETag 比较。
//!
//! 这里的所有函数都不做 I/O、不访问数据库，便于单元测试覆盖安全相关的不变量
//! （绝不输出绝对路径、绝不产生含引号/控制字符的响应头、拒绝越界数值）。

use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use omni_storage::{AudiobookProgress, Chapter};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::error::AbsError;

/// 媒体时长/播放位置的合理上限（秒，约 31 年）。
pub(crate) const MAX_MEDIA_SECONDS: f64 = 1_000_000_000.0;
/// `lastUpdate` 毫秒时间戳上限（公元 9999 年）。
pub(crate) const MAX_LAST_UPDATE_MS: i64 = 253_402_300_799_000;
/// `Content-Disposition` 文件名的最大字符数。
pub(crate) const MAX_FILENAME_CHARS: usize = 120;

/// 100ns ticks 到秒的换算因子。
const TICKS_PER_SECOND: f64 = 10_000_000.0;

/// 把 100ns ticks 换算为秒；负值按 0 处理。
pub(crate) fn ticks_to_secs(ticks: i64) -> f64 {
    (ticks.max(0) as f64) / TICKS_PER_SECOND
}

/// 把可空的 100ns ticks 换算为秒；`None` 视为 0。
pub(crate) fn optional_ticks_to_secs(ticks: Option<i64>) -> f64 {
    ticks.map(ticks_to_secs).unwrap_or(0.0)
}

/// 当前 Unix 毫秒时间戳（系统时钟早于纪元时回退为 0）。
pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// 取路径的最后一段文件名（无文件名时返回空串）。
pub(crate) fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_default()
}

/// 把条目路径相对化到根目录（统一使用 `/` 分隔）。
///
/// 若路径不在根目录下（或被替换为其它位置），只返回其最后一段文件名；连文件名都
/// 不存在时回退到标题。任何情况下都不会返回绝对路径或 `..` 组件。
pub(crate) fn relativize_path(root_path: &str, item_path: &str, fallback_title: &str) -> String {
    let root = Path::new(root_path);
    let path = Path::new(item_path);
    let relative = match path.strip_prefix(root) {
        Ok(stripped) => stripped.to_path_buf(),
        Err(_) => path.file_name().map(PathBuf::from).unwrap_or_default(),
    };
    let mut parts: Vec<String> = Vec::new();
    for component in relative.components() {
        if let Component::Normal(part) = component {
            parts.push(part.to_string_lossy().into_owned());
        }
    }
    let joined = parts.join("/").replace('\\', "/");
    if !joined.is_empty() {
        return joined;
    }
    let fallback = fallback_title.trim().trim_matches('/').replace('\\', "/");
    if fallback.is_empty() {
        "book".to_owned()
    } else {
        fallback
    }
}

/// 把任意文件名净化为可安全放入 `Content-Disposition` 引号值的 ASCII 名称。
///
/// 仅保留 ASCII 字母数字与 `.`、`-`、`_`、空格、括号，其余字符替换为 `_`；只取
/// 最后一段文件名，去掉首尾的点与空白，并限制长度。结果永不为空、永不含引号/
/// 控制字符/路径分隔符，也永不是绝对路径。
pub(crate) fn sanitize_filename(name: &str) -> String {
    let base = basename(name);
    let source = if base.is_empty() { name } else { base.as_str() };
    let mapped: String = source
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric()
                || matches!(character, '.' | '-' | '_' | ' ' | '(' | ')')
            {
                character
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim().trim_matches('.').trim();
    let truncated: String = trimmed.chars().take(MAX_FILENAME_CHARS).collect();
    if truncated.is_empty() {
        "file".to_owned()
    } else {
        truncated
    }
}

/// 把章节 ticks 列表转换为 Audiobookshelf 章节 JSON。
///
/// 缺少 `end_ticks` 时使用下一章的开始时间，最后一章回退到整本书的时长；结束时间
/// 早于开始时间时按开始时间处理。
pub(crate) fn chapter_json(chapters: &[Chapter], total_duration_secs: f64) -> Vec<Value> {
    let total = if total_duration_secs.is_finite() {
        total_duration_secs.max(0.0)
    } else {
        0.0
    };
    let mut output = Vec::with_capacity(chapters.len());
    for (index, chapter) in chapters.iter().enumerate() {
        let start = ticks_to_secs(chapter.start_ticks);
        let end = match chapter.end_ticks {
            Some(end) => ticks_to_secs(end),
            None => chapters
                .get(index + 1)
                .map(|next| ticks_to_secs(next.start_ticks))
                .unwrap_or(total),
        };
        let end = if end < start { start } else { end };
        output.push(json!({
            "id": index,
            "start": start,
            "end": end,
            "title": chapter.title,
        }));
    }
    output
}

/// `PATCH /api/me/progress/{item_id}` 的请求体（字段全部可选）。
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub(crate) struct ProgressPatch {
    /// 当前播放位置（秒）。
    #[serde(default, rename = "currentTime")]
    pub(crate) current_time: Option<f64>,
    /// 总时长（秒）。
    #[serde(default)]
    pub(crate) duration: Option<f64>,
    /// 完成比例（0.0–1.0）。
    #[serde(default)]
    pub(crate) progress: Option<f64>,
    /// 是否已完成。
    #[serde(default, rename = "isFinished")]
    pub(crate) is_finished: Option<bool>,
    /// 最近更新时间（Unix 毫秒）。
    #[serde(default, rename = "lastUpdate")]
    pub(crate) last_update: Option<i64>,
}

/// 校验进度补丁中的数值范围；任何负数、非有限值或越界值都返回 400。
pub(crate) fn validate_progress_patch(patch: &ProgressPatch) -> Result<(), AbsError> {
    if let Some(value) = patch.current_time {
        if !value.is_finite() || !(0.0..=MAX_MEDIA_SECONDS).contains(&value) {
            return Err(AbsError::BadRequest);
        }
    }
    if let Some(value) = patch.duration {
        if !value.is_finite() || !(0.0..=MAX_MEDIA_SECONDS).contains(&value) {
            return Err(AbsError::BadRequest);
        }
    }
    if let Some(value) = patch.progress {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(AbsError::BadRequest);
        }
    }
    if let Some(value) = patch.last_update {
        if !(0..=MAX_LAST_UPDATE_MS).contains(&value) {
            return Err(AbsError::BadRequest);
        }
    }
    Ok(())
}

/// 依据补丁、已有进度与条目时长计算最终写入的进度记录。
///
/// 规则：`duration` 省略或 `<= 0` 时取条目时长；`currentTime` 省略时沿用已有值；
/// `progress` 省略时按 `currentTime / duration` 计算并钳制到 0–1；`isFinished`
/// 省略时按 `progress >= 0.999` 推导；`lastUpdate` 省略时取当前 Unix 毫秒。
pub(crate) fn compute_progress(
    user_id: i64,
    item_id: i64,
    existing: Option<&AudiobookProgress>,
    patch: &ProgressPatch,
    item_duration_secs: f64,
    now_ms: i64,
) -> Result<AudiobookProgress, AbsError> {
    validate_progress_patch(patch)?;
    let duration = match patch.duration {
        Some(value) if value > 0.0 => value,
        _ => {
            if item_duration_secs.is_finite() && item_duration_secs > 0.0 {
                item_duration_secs
            } else {
                0.0
            }
        }
    };
    let current_time = patch
        .current_time
        .or_else(|| existing.map(|progress| progress.current_time_secs))
        .unwrap_or(0.0);
    let current_time = if current_time.is_finite() {
        current_time.max(0.0)
    } else {
        0.0
    };
    let progress = match patch.progress {
        Some(value) => value,
        None => {
            if duration > 0.0 {
                (current_time / duration).clamp(0.0, 1.0)
            } else {
                existing.map(|progress| progress.progress).unwrap_or(0.0)
            }
        }
    };
    let progress = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let is_finished = patch.is_finished.unwrap_or(progress >= 0.999);
    let last_update_ms = patch.last_update.unwrap_or(now_ms);
    Ok(AudiobookProgress {
        user_id,
        item_id,
        current_time_secs: current_time,
        duration_secs: duration,
        progress,
        is_finished,
        last_update_ms,
    })
}

/// 计算字节内容的强 ETag（带双引号的 SHA-256 十六进制摘要）。
pub(crate) fn sha256_etag(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }
    format!("\"{hex}\"")
}

/// 解析 `limit` 查询参数：缺省/非法/为 0 时用默认值，否则钳制到 `max`。
pub(crate) fn parse_limit(raw: Option<&str>, default: u64, max: u64) -> u64 {
    match raw.and_then(|value| value.trim().parse::<u64>().ok()) {
        Some(value) if value > 0 => value.min(max),
        _ => default.min(max),
    }
}

/// 解析 0 起始的 `page` 查询参数：缺省/非法时为 0，并钳制到 `max`。
pub(crate) fn parse_page(raw: Option<&str>, max: u64) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
        .min(max)
}

/// 解码 `application/x-www-form-urlencoded` 风格的百分号转义（`+` 视为空格）。
pub(crate) fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0_usize;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let high = (bytes[index + 1] as char).to_digit(16);
                let low = (bytes[index + 2] as char).to_digit(16);
                if let (Some(high), Some(low)) = (high, low) {
                    output.push((high * 16 + low) as u8);
                    index += 3;
                    continue;
                }
                output.push(bytes[index]);
                index += 1;
            }
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// 返回原始查询串中与 `key` 同名的全部参数值（保留重复项，供调用方判定歧义）。
pub(crate) fn query_values(query: &str, key: &str) -> Vec<String> {
    let mut values = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(name) == key {
            values.push(percent_decode(value));
        }
    }
    values
}

/// 返回原始查询串中与 `key` 同名的第一个参数值（非安全敏感参数使用）。
pub(crate) fn query_value(query: &str, key: &str) -> Option<String> {
    query_values(query, key).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chapter(start_ticks: i64, end_ticks: Option<i64>, title: &str) -> Chapter {
        Chapter {
            start_ticks,
            end_ticks,
            title: title.to_owned(),
        }
    }

    fn existing_progress() -> AudiobookProgress {
        AudiobookProgress {
            user_id: 7,
            item_id: 42,
            current_time_secs: 120.0,
            duration_secs: 600.0,
            progress: 0.2,
            is_finished: false,
            last_update_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn ticks_convert_to_seconds_and_negative_values_are_clamped() {
        assert_eq!(ticks_to_secs(10_000_000), 1.0);
        assert_eq!(ticks_to_secs(25_000_000), 2.5);
        assert_eq!(ticks_to_secs(-5), 0.0);
        assert_eq!(optional_ticks_to_secs(None), 0.0);
        assert_eq!(optional_ticks_to_secs(Some(90_000_000)), 9.0);
    }

    #[test]
    fn relativize_path_strips_root_and_never_leaks_absolute_paths() {
        assert_eq!(
            relativize_path("/srv/books", "/srv/books/Author/Book.m4b", "Title"),
            "Author/Book.m4b"
        );
        assert_eq!(
            relativize_path("/srv/books/", "/srv/books/Author/Book.m4b", "Title"),
            "Author/Book.m4b"
        );
        // 根目录之外：只保留最后一段文件名。
        assert_eq!(
            relativize_path("/srv/books", "/etc/passwd", "Title"),
            "passwd"
        );
        assert_eq!(
            relativize_path("/srv/books", "/srv/books2/Book.m4b", "Title"),
            "Book.m4b"
        );
        // 与根目录相同：回退到标题，绝不返回绝对路径。
        assert_eq!(
            relativize_path("/srv/books", "/srv/books", "My Book"),
            "My Book"
        );
        // 标题带斜杠时也保持相对。
        assert_eq!(
            relativize_path("/srv/books", "/srv/books", "/Absolute/Title"),
            "Absolute/Title"
        );
        assert_eq!(relativize_path("/srv/books", "/srv/books", "   "), "book");
        // 规范化掉 `..` 与根前缀组件。
        assert_eq!(
            relativize_path("/srv/books", "/srv/books/../secret/Book.m4b", "Title"),
            "secret/Book.m4b"
        );
    }

    #[test]
    fn sanitize_filename_is_ascii_safe_and_never_absolute() {
        assert_eq!(sanitize_filename("Book.m4b"), "Book.m4b");
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("C:/Users/a/Book.mp3"), "Book.mp3");
        #[cfg(not(windows))]
        assert_eq!(
            sanitize_filename("C:\\Users\\a\\Book.mp3"),
            "C__Users_a_Book.mp3"
        );
        assert_eq!(sanitize_filename("a\"b\r\nc.mp3"), "a_b__c.mp3");
        assert_eq!(sanitize_filename("../../"), "_.._");
        assert_eq!(sanitize_filename(""), "file");
        assert_eq!(sanitize_filename("..."), "file");
        let sanitized = sanitize_filename("书名.m4b");
        assert!(sanitized.is_ascii());
        assert!(!sanitized.contains('"'));
        assert!(!sanitized.contains('/'));
        assert!(!sanitized.contains('\\'));
        assert!(!sanitized.chars().any(char::is_control));
        assert_eq!(
            sanitize_filename(&"a".repeat(500)).chars().count(),
            MAX_FILENAME_CHARS
        );
    }

    #[test]
    fn chapters_use_embedded_end_then_next_start_then_total_duration() {
        let chapters = vec![
            chapter(0, Some(10_000_000), "One"),
            chapter(10_000_000, None, "Two"),
            chapter(30_000_000, None, "Three"),
        ];
        let output = chapter_json(&chapters, 50.0);
        assert_eq!(output.len(), 3);
        assert_eq!(output[0]["id"], 0);
        assert_eq!(output[0]["start"], 0.0);
        assert_eq!(output[0]["end"], 1.0);
        assert_eq!(output[0]["title"], "One");
        // 缺少 end：使用下一章开始。
        assert_eq!(output[1]["start"], 1.0);
        assert_eq!(output[1]["end"], 3.0);
        // 最后一章缺少 end：使用总时长。
        assert_eq!(output[2]["start"], 3.0);
        assert_eq!(output[2]["end"], 50.0);
    }

    #[test]
    fn chapter_end_before_start_is_clamped_to_start() {
        let chapters = vec![chapter(20_000_000, Some(5_000_000), "Broken")];
        let output = chapter_json(&chapters, 10.0);
        assert_eq!(output[0]["start"], 2.0);
        assert_eq!(output[0]["end"], 2.0);
    }

    #[test]
    fn progress_defaults_to_item_duration_and_derived_ratio() {
        let patch = ProgressPatch {
            current_time: Some(150.0),
            ..ProgressPatch::default()
        };
        let progress = compute_progress(7, 42, None, &patch, 600.0, 1_000).expect("progress");
        assert_eq!(progress.user_id, 7);
        assert_eq!(progress.item_id, 42);
        assert_eq!(progress.current_time_secs, 150.0);
        assert_eq!(progress.duration_secs, 600.0);
        assert_eq!(progress.progress, 0.25);
        assert!(!progress.is_finished);
        assert_eq!(progress.last_update_ms, 1_000);
    }

    #[test]
    fn progress_uses_existing_current_time_and_clamps_ratio() {
        let existing = existing_progress();
        let patch = ProgressPatch {
            duration: Some(600.0),
            ..ProgressPatch::default()
        };
        let progress =
            compute_progress(7, 42, Some(&existing), &patch, 999.0, 5).expect("progress");
        assert_eq!(progress.current_time_secs, 120.0);
        assert_eq!(progress.duration_secs, 600.0);
        assert_eq!(progress.progress, 0.2);
        assert_eq!(progress.last_update_ms, 5);

        // currentTime 超过 duration 时比例钳制到 1.0 并视为完成。
        let patch = ProgressPatch {
            current_time: Some(1_000.0),
            ..ProgressPatch::default()
        };
        let progress = compute_progress(7, 42, None, &patch, 600.0, 5).expect("progress");
        assert_eq!(progress.progress, 1.0);
        assert!(progress.is_finished);
    }

    #[test]
    fn progress_uses_explicit_progress_and_finished_flag() {
        let patch = ProgressPatch {
            current_time: Some(1.0),
            duration: Some(100.0),
            progress: Some(0.5),
            is_finished: Some(true),
            last_update: Some(123),
        };
        let progress = compute_progress(1, 2, None, &patch, 100.0, 999).expect("progress");
        assert_eq!(progress.progress, 0.5);
        assert!(progress.is_finished);
        assert_eq!(progress.last_update_ms, 123);

        // 没有 duration 且条目时长未知时沿用已有比例。
        let existing = existing_progress();
        let patch = ProgressPatch::default();
        let progress = compute_progress(7, 42, Some(&existing), &patch, 0.0, 1).expect("progress");
        assert_eq!(progress.progress, 0.2);
        assert_eq!(progress.duration_secs, 0.0);
        assert_eq!(progress.current_time_secs, 120.0);
    }

    #[test]
    fn progress_derives_finished_at_threshold() {
        let patch = ProgressPatch {
            progress: Some(0.999),
            ..ProgressPatch::default()
        };
        assert!(
            compute_progress(1, 1, None, &patch, 10.0, 0)
                .expect("progress")
                .is_finished
        );
        let patch = ProgressPatch {
            progress: Some(0.998),
            ..ProgressPatch::default()
        };
        assert!(
            !compute_progress(1, 1, None, &patch, 10.0, 0)
                .expect("progress")
                .is_finished
        );
    }

    #[test]
    fn progress_rejects_out_of_range_values() {
        for patch in [
            ProgressPatch {
                progress: Some(-0.1),
                ..ProgressPatch::default()
            },
            ProgressPatch {
                progress: Some(1.1),
                ..ProgressPatch::default()
            },
            ProgressPatch {
                progress: Some(f64::NAN),
                ..ProgressPatch::default()
            },
            ProgressPatch {
                progress: Some(f64::INFINITY),
                ..ProgressPatch::default()
            },
            ProgressPatch {
                current_time: Some(-1.0),
                ..ProgressPatch::default()
            },
            ProgressPatch {
                current_time: Some(f64::NAN),
                ..ProgressPatch::default()
            },
            ProgressPatch {
                duration: Some(-1.0),
                ..ProgressPatch::default()
            },
            ProgressPatch {
                duration: Some(MAX_MEDIA_SECONDS + 1.0),
                ..ProgressPatch::default()
            },
            ProgressPatch {
                last_update: Some(-1),
                ..ProgressPatch::default()
            },
            ProgressPatch {
                last_update: Some(MAX_LAST_UPDATE_MS + 1),
                ..ProgressPatch::default()
            },
        ] {
            assert!(validate_progress_patch(&patch).is_err());
            assert!(compute_progress(1, 1, None, &patch, 10.0, 0).is_err());
        }
    }

    #[test]
    fn sha256_etag_is_quoted_hex_of_fixed_length() {
        assert_ne!(sha256_etag(b"a"), sha256_etag(b"b"));
        assert!(sha256_etag(b"a").starts_with('"'));
        assert!(sha256_etag(b"a").ends_with('"'));
        assert_eq!(sha256_etag(b"a").len(), 66);
    }

    #[test]
    fn query_helpers_decode_and_keep_duplicates() {
        let query = "q=hello+world&limit=5&q=second&token=a%2Bb";
        assert_eq!(query_value(query, "q").as_deref(), Some("hello world"));
        assert_eq!(
            query_values(query, "q"),
            vec!["hello world".to_owned(), "second".to_owned()]
        );
        assert_eq!(query_value(query, "token").as_deref(), Some("a+b"));
        assert_eq!(query_value(query, "missing"), None);
        assert_eq!(percent_decode("%E4%B8%AD"), "中");
        assert_eq!(percent_decode("bad%zz"), "bad%zz");
    }

    #[test]
    fn limits_and_pages_are_bounded() {
        assert_eq!(parse_limit(None, 50, 200), 50);
        assert_eq!(parse_limit(Some("10"), 50, 200), 10);
        assert_eq!(parse_limit(Some("9999"), 50, 200), 200);
        assert_eq!(parse_limit(Some("0"), 50, 200), 50);
        assert_eq!(parse_limit(Some("-1"), 50, 200), 50);
        assert_eq!(parse_limit(Some("abc"), 50, 200), 50);
        assert_eq!(parse_page(None, 1_000), 0);
        assert_eq!(parse_page(Some("3"), 1_000), 3);
        assert_eq!(parse_page(Some("999999999"), 1_000), 1_000);
        assert_eq!(parse_page(Some("x"), 1_000), 0);
    }
}
