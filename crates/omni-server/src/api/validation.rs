//! Route A 请求校验与统一分页工具。

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use omni_core::{DEFAULT_PAGE, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE, MediaType, Page};
use serde::Deserialize;

use crate::error::ApiError;

/// 分页查询允许的最大页码，避免异常大的偏移量。
pub(crate) const MAX_PAGE: u32 = 100_000;
/// 逗号分隔站点 ID 列表的最大条目数。
pub(crate) const MAX_SITE_IDS: usize = 200;

/// 通用分页查询参数（1-based）。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageQuery {
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub page_size: Option<u32>,
}

/// 422 查询参数解析错误。
#[must_use]
pub(crate) fn query_rejection() -> ApiError {
    ApiError::field("query", "query", "请求参数不正确", "value_error")
}

/// 422 路径参数解析错误。
#[must_use]
pub(crate) fn path_rejection() -> ApiError {
    ApiError::field("path", "path", "请求参数不正确", "value_error")
}

/// 422 请求体解析错误。
#[must_use]
pub(crate) fn body_rejection() -> ApiError {
    ApiError::field("body", "body", "请求参数不正确", "value_error")
}

/// 单字段校验错误。
#[must_use]
pub(crate) fn field_error(location: &str, field: &str, message: impl Into<String>) -> ApiError {
    ApiError::field(location, field, message, "value_error")
}

/// 校验并归一化 1-based 分页参数。
///
/// 缺省 `page=1`、`page_size=20`；`page` 必须为 1..=100000，`page_size` 必须为 1..=200。
pub(crate) fn parse_pagination(
    page: Option<u32>,
    page_size: Option<u32>,
) -> Result<(u32, u32), ApiError> {
    let page = page.unwrap_or(DEFAULT_PAGE);
    let page_size = page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    if page == 0 {
        return Err(field_error("query", "page", "page 必须大于等于 1"));
    }
    if page > MAX_PAGE {
        return Err(field_error(
            "query",
            "page",
            format!("page 不能超过 {MAX_PAGE}"),
        ));
    }
    if page_size == 0 || page_size > MAX_PAGE_SIZE {
        return Err(field_error(
            "query",
            "page_size",
            format!("page_size 必须在 1 到 {MAX_PAGE_SIZE} 之间"),
        ));
    }
    Ok((page, page_size))
}

/// 对完整结果集做 1-based 切片，返回统一分页体。
pub(crate) fn paginate<T: Clone>(items: &[T], page: u32, page_size: u32) -> Page<T> {
    let total = items.len() as u64;
    let page_usize = usize::try_from(page).unwrap_or(usize::MAX);
    let page_size_usize = usize::try_from(page_size).unwrap_or(usize::MAX);
    let start = page_usize.saturating_sub(1).saturating_mul(page_size_usize);
    let sliced = if start >= items.len() {
        Vec::new()
    } else {
        let end = start.saturating_add(page_size_usize).min(items.len());
        items[start..end].to_vec()
    };
    Page::new(sliced, total, page, page_size)
}

/// 解析可选查询文本：去首尾空白，空串归一化为 `None`，超长返回 422。
pub(crate) fn parse_query_text(
    raw: Option<&str>,
    field: &str,
    max_bytes: usize,
) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_bytes {
        return Err(field_error(
            "query",
            field,
            format!("{field} 长度不能超过 {max_bytes} 字节"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// 解析可选站点主键列表（逗号分隔），最多 [`MAX_SITE_IDS`] 项。
pub(crate) fn parse_site_ids(raw: Option<&str>) -> Result<Option<Vec<i64>>, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let mut ids = Vec::new();
    for token in raw.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let id = token
            .parse::<i64>()
            .map_err(|_| field_error("query", "sites", "sites 必须为逗号分隔的正整数站点 ID"))?;
        if id <= 0 {
            return Err(field_error(
                "query",
                "sites",
                "sites 必须为逗号分隔的正整数站点 ID",
            ));
        }
        if !ids.contains(&id) {
            ids.push(id);
        }
        if ids.len() > MAX_SITE_IDS {
            return Err(field_error(
                "query",
                "sites",
                format!("sites 最多包含 {MAX_SITE_IDS} 个站点"),
            ));
        }
    }
    if ids.is_empty() {
        Ok(None)
    } else {
        Ok(Some(ids))
    }
}

/// 在外部查询边界解析媒体类型：接受规范英文与中文别名，立即归一为 `MediaType`。
pub(crate) fn parse_media_type_input(
    raw: Option<&str>,
    field: &str,
) -> Result<Option<MediaType>, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    MediaType::parse_input(raw).map(Some).ok_or_else(|| {
        field_error(
            "query",
            field,
            "媒体类型必须为 movie/tv/music/collection/unknown（或兼容中文别名）",
        )
    })
}

/// 解析媒体来源，只允许规范 `tmdb` / `douban`（`themoviedb` 作为输入别名归一）。
#[must_use]
pub(crate) fn normalize_media_source(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tmdb" | "themoviedb" => Some("tmdb"),
        "douban" => Some("douban"),
        _ => None,
    }
}

/// 解析可选布尔查询参数（`true/false/1/0/yes/no/on/off`）。
pub(crate) fn parse_boolish_query(
    raw: Option<&str>,
    field: &str,
) -> Result<Option<bool>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(field_error("query", field, format!("{field} 必须为布尔值")));
    }
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(Some(true)),
        "0" | "false" | "no" | "off" => Ok(Some(false)),
        _ => Err(field_error("query", field, format!("{field} 必须为布尔值"))),
    }
}

/// 将 JSON `null` 反序列化为 `Some(None)`，缺失字段使用 `#[serde(default)]` 得到 `None`。
pub(crate) fn deserialize_double_option<'de, D, T>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// 校验 password 长度（8 至 128 个字符）。
pub(crate) fn validate_password(raw: &str) -> Result<(), ApiError> {
    let length = raw.chars().count();
    if !(8..=128).contains(&length) {
        return Err(field_error(
            "body",
            "password",
            "password长度须为 8 至 128 个字符",
        ));
    }
    Ok(())
}

/// 无参端点查询提取器：任何非空查询串（包括 `?token=` 或未知参数）一律 422。
#[derive(Debug, Default)]
pub(crate) struct EmptyQuery;

impl<S> FromRequestParts<S> for EmptyQuery
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        match parts.uri.query() {
            None | Some("") => Ok(Self),
            Some(_) => Err(field_error("query", "query", "该端点不接受查询参数")),
        }
    }
}

#[cfg(test)]
mod tests {
    use omni_core::MediaType;

    use super::{
        MAX_PAGE, MAX_SITE_IDS, normalize_media_source, paginate, parse_boolish_query,
        parse_media_type_input, parse_pagination, parse_query_text, parse_site_ids,
    };

    #[test]
    fn pagination_defaults_to_1_and_20_and_rejects_invalid_values() {
        assert_eq!(parse_pagination(None, None).expect("defaults"), (1, 20));
        assert_eq!(
            parse_pagination(Some(3), Some(200)).expect("bounds"),
            (3, 200)
        );
        assert!(parse_pagination(Some(0), None).is_err());
        assert!(parse_pagination(Some(1), Some(0)).is_err());
        assert!(parse_pagination(Some(1), Some(201)).is_err());
        assert!(parse_pagination(Some(MAX_PAGE + 1), None).is_err());
    }

    #[test]
    fn paginate_slices_and_preserves_total_page_and_page_size() {
        let items: Vec<u32> = (1..=5).collect();
        let page = paginate(&items, 2, 2);
        assert_eq!(page.items, [3, 4]);
        assert_eq!(page.total, 5);
        assert_eq!(page.page, 2);
        assert_eq!(page.page_size, 2);
        let empty = paginate(&items, 4, 2);
        assert!(empty.items.is_empty());
        assert_eq!(empty.total, 5);
        assert_eq!(empty.page_size, 2);
    }

    #[test]
    fn media_type_boundary_accepts_chinese_and_returns_english_enum() {
        assert_eq!(
            parse_media_type_input(Some("电视剧"), "media_type").expect("alias"),
            Some(MediaType::Tv)
        );
        assert_eq!(
            parse_media_type_input(Some("movie"), "media_type").expect("english"),
            Some(MediaType::Movie)
        );
        assert_eq!(
            parse_media_type_input(Some("  "), "media_type").expect("empty"),
            None
        );
        assert!(parse_media_type_input(Some("invalid"), "media_type").is_err());
    }

    #[test]
    fn media_source_is_canonical_tmdb_or_douban() {
        assert_eq!(normalize_media_source("TMDB"), Some("tmdb"));
        assert_eq!(normalize_media_source("themoviedb"), Some("tmdb"));
        assert_eq!(normalize_media_source("douban"), Some("douban"));
        assert_eq!(normalize_media_source("tmdb-550"), None);
    }

    #[test]
    fn query_text_and_boolish_validation_are_bounded() {
        assert_eq!(parse_query_text(None, "q", 4).expect("none"), None);
        assert_eq!(parse_query_text(Some("   "), "q", 4).expect("blank"), None);
        assert_eq!(
            parse_query_text(Some(" ab "), "q", 4).expect("trimmed"),
            Some("ab".to_owned())
        );
        assert!(parse_query_text(Some("abcde"), "q", 4).is_err());
        assert_eq!(
            parse_boolish_query(Some("YES"), "flag").expect("bool"),
            Some(true)
        );
        assert_eq!(parse_boolish_query(None, "flag").expect("none"), None);
        assert!(parse_boolish_query(Some("maybe"), "flag").is_err());
        assert!(parse_boolish_query(Some(""), "flag").is_err());
        assert!(parse_boolish_query(Some("   "), "flag").is_err());
    }

    #[test]
    fn site_ids_parse_dedup_and_bound() {
        assert_eq!(
            parse_site_ids(Some(" 2, 1,2 ")).expect("ids"),
            Some(vec![2, 1])
        );
        assert!(parse_site_ids(Some("0")).is_err());
        assert!(parse_site_ids(Some("abc")).is_err());
        let too_many: Vec<String> = (1..=(MAX_SITE_IDS as i64 + 1))
            .map(|id| id.to_string())
            .collect();
        assert!(parse_site_ids(Some(&too_many.join(","))).is_err());
    }
}
