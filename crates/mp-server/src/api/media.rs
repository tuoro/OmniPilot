use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use mp_clients::{MediaInfo, RecognizeContext, SearchPage};
use mp_core::ApiResponse;
use mp_meta::{CustomWordRules, MetaInfo};
use serde::Deserialize;
use serde_json::json;

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::AppState;

const DEFAULT_SEARCH_PAGE: u32 = 1;
const DEFAULT_SEARCH_COUNT: u32 = 8;
const MAX_SEARCH_COUNT: u32 = 200;

fn query_rejection() -> ApiError {
    ApiError::validation(vec![json!("query")], "请求参数不正确", "value_error")
}

fn path_rejection() -> ApiError {
    ApiError::validation(vec![json!("path")], "请求参数不正确", "value_error")
}

fn validation(location: &str, field: &str, message: &str) -> ApiError {
    ApiError::validation(vec![json!(location), json!(field)], message, "value_error")
}

fn parse_custom_words(raw: Option<&str>) -> Vec<String> {
    raw.map(|text| {
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

fn looks_like_path(value: &str) -> bool {
    value.contains('/') || value.contains('\\')
}

async fn recognize_and_scrape(state: &AppState, meta: MetaInfo) -> RecognizeContext {
    let media_info = match state.scraper.recognize_media(&meta).await {
        Ok(media_info) => media_info,
        Err(error) => {
            eprintln!("media recognize scrape failed: {error}");
            None
        }
    };
    RecognizeContext {
        meta_info: meta,
        media_info,
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RecognizeQuery {
    title: Option<String>,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    custom_words: Option<String>,
    #[serde(default)]
    media_source: Option<String>,
}

/// `GET /api/v1/media/recognize`
pub(crate) async fn recognize(
    State(state): State<AppState>,
    _auth: AuthUser,
    query: Result<Query<RecognizeQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<RecognizeContext>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let _ = query.media_source;
    let title = query.title.as_deref().unwrap_or("").trim();
    if title.is_empty() {
        return Err(validation("query", "title", "title 不能为空"));
    }
    if title.len() > 4096 {
        return Err(validation("query", "title", "title 长度不能超过 4096"));
    }
    let subtitle = query.subtitle.as_deref().unwrap_or("");
    let rules = CustomWordRules::compile(&parse_custom_words(query.custom_words.as_deref()));
    let meta = if looks_like_path(title) {
        mp_meta::recognize_path(title, &rules)
    } else {
        mp_meta::recognize_title(title, subtitle, &rules)
    };
    Ok(Json(ApiResponse::ok(
        recognize_and_scrape(&state, meta).await,
    )))
}

#[derive(Debug, Deserialize)]
pub(crate) struct RecognizeFileQuery {
    path: Option<String>,
}

/// `GET /api/v1/media/recognize_file`
pub(crate) async fn recognize_file(
    State(state): State<AppState>,
    _auth: AuthUser,
    query: Result<Query<RecognizeFileQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<RecognizeContext>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let path = query.path.as_deref().unwrap_or("").trim();
    if path.is_empty() {
        return Err(validation("query", "path", "path 不能为空"));
    }
    if path.len() > 4096 {
        return Err(validation("query", "path", "path 长度不能超过 4096"));
    }
    let meta = mp_meta::recognize_path(path, &CustomWordRules::empty());
    Ok(Json(ApiResponse::ok(
        recognize_and_scrape(&state, meta).await,
    )))
}

#[derive(Debug, Deserialize)]
pub(crate) struct SearchQuery {
    title: Option<String>,
    #[serde(default, rename = "type")]
    type_name: Option<String>,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    count: Option<u32>,
    #[serde(default)]
    media_source: Option<String>,
}

fn type_filter(raw: Option<&str>) -> Result<Option<&'static str>, ()> {
    match raw.map(str::trim).unwrap_or("media") {
        "" | "media" | "all" | "unknown" => Ok(None),
        "movie" | "电影" | "Movie" => Ok(Some("电影")),
        "tv" | "series" | "电视剧" | "TV" => Ok(Some("电视剧")),
        "music" | "collection" | "person" | "音乐" | "系列" | "人物" => Err(()),
        _ => Ok(None),
    }
}

fn page_headers(
    response: &mut Response,
    total: u64,
    result_count: usize,
    page: u32,
    page_size: u32,
) -> Result<(), ApiError> {
    let headers = response.headers_mut();
    for (name, value) in [
        ("x-total-count", total.to_string()),
        ("x-result-count", result_count.to_string()),
        ("x-page", page.to_string()),
        ("x-page-size", page_size.to_string()),
    ] {
        headers.insert(
            name,
            HeaderValue::from_str(&value).map_err(ApiError::internal)?,
        );
    }
    Ok(())
}

/// `GET /api/v1/media/search`
pub(crate) async fn search(
    State(state): State<AppState>,
    _auth: AuthUser,
    query: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let title = query.title.as_deref().unwrap_or("").trim();
    if title.is_empty() {
        return Err(validation("query", "title", "title 不能为空"));
    }
    if title.len() > 512 {
        return Err(validation("query", "title", "title 长度不能超过 512"));
    }
    let page = query.page.unwrap_or(DEFAULT_SEARCH_PAGE);
    if page == 0 {
        return Err(validation("query", "page", "page 必须大于等于 1"));
    }
    let count = query.count.unwrap_or(DEFAULT_SEARCH_COUNT);
    if !(1..=MAX_SEARCH_COUNT).contains(&count) {
        return Err(validation("query", "count", "count 必须在 1 至 200 之间"));
    }
    let _ = query.media_source;
    let filter = match type_filter(query.type_name.as_deref()) {
        Ok(filter) => filter,
        Err(()) => {
            let empty: Vec<MediaInfo> = Vec::new();
            let mut response = Json(ApiResponse::ok(empty)).into_response();
            page_headers(&mut response, 0, 0, page, count)?;
            return Ok(response);
        }
    };
    let search_page: SearchPage = match state.scraper.search(title, filter, page, count).await {
        Ok(result) => result,
        Err(error) => {
            eprintln!("media search failed: {error}");
            SearchPage {
                page,
                total_pages: 0,
                total_results: 0,
                results: Vec::new(),
            }
        }
    };
    let result_count = search_page.results.len();
    let total = u64::from(search_page.total_results);
    let mut response = Json(ApiResponse::ok(search_page.results)).into_response();
    page_headers(&mut response, total, result_count, page, count)?;
    Ok(response)
}

#[derive(Debug, Deserialize)]
pub(crate) struct DetailQuery {
    #[serde(default)]
    type_name: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    year: Option<String>,
    #[serde(default)]
    media_source: Option<String>,
}

fn parse_media_id(raw: &str) -> Option<(&'static str, &str)> {
    let trimmed = raw.trim();
    let (prefix, id) = trimmed.split_once(':').or_else(|| {
        trimmed
            .split_once('-')
            .filter(|(prefix, _)| matches!(*prefix, "tmdb" | "douban" | "themoviedb"))
    })?;
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    match prefix.to_ascii_lowercase().as_str() {
        "tmdb" | "themoviedb" => Some(("tmdb", id)),
        "douban" => Some(("douban", id)),
        _ => None,
    }
}

/// `GET /api/v1/media/{mediaid}`
pub(crate) async fn detail(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<DetailQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<MediaInfo>>, ApiError> {
    let Path(media_id) = path.map_err(|_| path_rejection())?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    let type_name = query.type_name.as_deref();

    let parsed = parse_media_id(&media_id).or_else(|| {
        query.media_source.as_deref().and_then(|source| {
            match source.to_ascii_lowercase().as_str() {
                "tmdb" | "themoviedb" => Some(("tmdb", media_id.as_str())),
                "douban" => Some(("douban", media_id.as_str())),
                _ => None,
            }
        })
    });
    let Some((source, id)) = parsed else {
        return Err(validation(
            "path",
            "mediaid",
            "mediaid 必须为 tmdb:<id> 或 douban:<id>",
        ));
    };

    if source == "tmdb" && id.parse::<u64>().is_err() {
        return Err(validation("path", "mediaid", "tmdb ID 必须为数字"));
    }
    if source == "douban" && !id.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(validation("path", "mediaid", "douban ID 必须为数字"));
    }

    // title/year are accepted for frontend compatibility; when the id is a bare
    // numeric value without a source prefix we still require an explicit source.
    let _ = (&query.title, &query.year);

    match state.scraper.detail(source, id, type_name).await {
        Ok(info) => Ok(Json(ApiResponse::ok(info))),
        Err(error) => {
            eprintln!("media detail failed: {error}");
            Err(ApiError::upstream("媒体详情获取失败"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_media_id;

    #[test]
    fn media_id_prefixes_parse() {
        assert_eq!(parse_media_id("tmdb:550"), Some(("tmdb", "550")));
        assert_eq!(parse_media_id("themoviedb:550"), Some(("tmdb", "550")));
        assert_eq!(
            parse_media_id("douban:1292052"),
            Some(("douban", "1292052"))
        );
        assert_eq!(parse_media_id("tmdb-550"), Some(("tmdb", "550")));
        assert_eq!(parse_media_id("550"), None);
    }
}
