use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use mp_clients::{ClientError, MediaInfo, MediaSources, RecognizeContext, SearchPage};
use mp_core::ApiResponse;
use mp_meta::{CustomWordRules, MetaInfo};
use serde::Deserialize;
use serde_json::json;
use url::form_urlencoded;

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::AppState;

const DEFAULT_SEARCH_PAGE: u32 = 1;
const DEFAULT_SEARCH_COUNT: u32 = 8;
const MAX_SEARCH_COUNT: u32 = 200;
const MAX_TITLE_BYTES: usize = 4096;
const MAX_SUBTITLE_BYTES: usize = 4096;
const MAX_CUSTOM_WORDS_BYTES: usize = 16 * 1024;
const MAX_CUSTOM_WORDS_LINES: usize = 128;

const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "ts", "m2ts", "mts", "mpg", "mpeg",
    "rmvb", "rm", "vob", "iso", "3gp", "f4v", "ogm", "divx", "asf", "dat", "mp3", "flac", "wav",
    "aac", "m4a", "ogg", "opus", "wma", "ape", "alac", "aiff", "aif", "dts", "mka", "m4b",
];

fn query_rejection() -> ApiError {
    ApiError::validation(vec![json!("query")], "请求参数不正确", "value_error")
}

fn path_rejection() -> ApiError {
    ApiError::validation(vec![json!("path")], "请求参数不正确", "value_error")
}

pub(crate) fn validation(location: &str, field: &str, message: &str) -> ApiError {
    ApiError::validation(vec![json!(location), json!(field)], message, "value_error")
}

/// Map client failures to stable HTTP semantics:
/// 404 not found, 503 disabled/breaker/busy, 502 upstream failure.
pub(crate) fn map_client_error(error: ClientError) -> ApiError {
    match error {
        ClientError::NotFound(_) => ApiError::not_found("媒体不存在"),
        ClientError::NoProvider => ApiError::service_unavailable("数据源未配置或已禁用"),
        ClientError::CircuitOpen(_) => ApiError::service_unavailable("数据源暂时熔断，请稍后重试"),
        ClientError::Busy(_) => ApiError::service_unavailable("请求繁忙，请稍后重试"),
        ClientError::Config(_) => ApiError::service_unavailable("媒体数据源配置不可用"),
        ClientError::Status { status: 404, .. } => ApiError::not_found("媒体不存在"),
        _ => ApiError::upstream("上游媒体服务请求失败"),
    }
}

pub(crate) fn log_client_error(context: &str, error: &ClientError) {
    let text = error
        .to_string()
        .replace(['\r', '\n'], " ")
        .chars()
        .take(512)
        .collect::<String>();
    eprintln!("{context}: {text}");
}

/// Parse repeated and/or comma-separated `media_source` query values.
pub(crate) fn parse_media_sources(raw_query: Option<&str>) -> Result<MediaSources, ApiError> {
    let Some(raw) = raw_query else {
        return Ok(MediaSources::all());
    };
    let mut tmdb = false;
    let mut douban = false;
    let mut saw_token = false;
    for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
        if key != "media_source" {
            continue;
        }
        for token in value.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            saw_token = true;
            match token.to_ascii_lowercase().as_str() {
                "tmdb" => tmdb = true,
                "douban" => douban = true,
                _ => {
                    return Err(validation(
                        "query",
                        "media_source",
                        "media_source 仅支持 tmdb 或 douban",
                    ));
                }
            }
        }
    }
    if !saw_token || (tmdb && douban) {
        Ok(MediaSources::all())
    } else if tmdb {
        Ok(MediaSources::tmdb_only())
    } else {
        Ok(MediaSources::douban_only())
    }
}

pub(crate) fn parse_type_name(raw: Option<&str>) -> Result<Option<&'static str>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "电影" | "movie" | "film" => Ok(Some("电影")),
        "电视剧" | "tv" | "series" | "剧集" => Ok(Some("电视剧")),
        _ => Err(validation(
            "query",
            "type_name",
            "type_name 仅支持 电影/movie 或 电视剧/tv",
        )),
    }
}

fn parse_custom_words(raw: Option<&str>) -> Result<Vec<String>, ApiError> {
    let Some(text) = raw else {
        return Ok(Vec::new());
    };
    if text.len() > MAX_CUSTOM_WORDS_BYTES {
        return Err(validation(
            "query",
            "custom_words",
            "custom_words 总大小不能超过 16 KiB",
        ));
    }
    if text.split('\n').count() > MAX_CUSTOM_WORDS_LINES {
        return Err(validation(
            "query",
            "custom_words",
            "custom_words 行数不能超过 128 行",
        ));
    }
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

fn looks_like_path(value: &str) -> bool {
    if !(value.contains('/') || value.contains('\\')) || value.contains("://") {
        return false;
    }
    let last_segment = value.rsplit(['/', '\\']).next().unwrap_or(value);
    let Some((_, extension)) = last_segment.rsplit_once('.') else {
        return false;
    };
    MEDIA_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

async fn recognize_and_scrape(
    state: &AppState,
    meta: MetaInfo,
    sources: MediaSources,
) -> RecognizeContext {
    let media_info = match state
        .scraper
        .recognize_media_with_sources(&meta, sources)
        .await
    {
        Ok(media_info) => media_info,
        Err(error) => {
            log_client_error("media recognize scrape failed", &error);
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
}

/// `GET /api/v1/media/recognize`
pub(crate) async fn recognize(
    State(state): State<AppState>,
    _auth: AuthUser,
    RawQuery(raw_query): RawQuery,
    query: Result<Query<RecognizeQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<RecognizeContext>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let title = query.title.as_deref().unwrap_or("").trim();
    if title.is_empty() {
        return Err(validation("query", "title", "title 不能为空"));
    }
    if title.len() > MAX_TITLE_BYTES {
        return Err(validation("query", "title", "title 长度不能超过 4096 字节"));
    }
    let subtitle = query.subtitle.as_deref().unwrap_or("");
    if subtitle.len() > MAX_SUBTITLE_BYTES {
        return Err(validation(
            "query",
            "subtitle",
            "subtitle 长度不能超过 4096 字节",
        ));
    }
    let sources = parse_media_sources(raw_query.as_deref())?;
    let rules = CustomWordRules::compile(&parse_custom_words(query.custom_words.as_deref())?);
    let meta = if looks_like_path(title) {
        mp_meta::recognize_path(title, &rules)
    } else {
        mp_meta::recognize_title(title, subtitle, &rules)
    };
    Ok(Json(ApiResponse::ok(
        recognize_and_scrape(&state, meta, sources).await,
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
    RawQuery(raw_query): RawQuery,
    query: Result<Query<RecognizeFileQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<RecognizeContext>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let path = query.path.as_deref().unwrap_or("").trim();
    if path.is_empty() {
        return Err(validation("query", "path", "path 不能为空"));
    }
    if path.len() > MAX_TITLE_BYTES {
        return Err(validation("query", "path", "path 长度不能超过 4096 字节"));
    }
    let sources = parse_media_sources(raw_query.as_deref())?;
    let meta = mp_meta::recognize_path(path, &CustomWordRules::empty());
    Ok(Json(ApiResponse::ok(
        recognize_and_scrape(&state, meta, sources).await,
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
}

enum SearchKind {
    Media,
    Movie,
    Tv,
}

fn parse_search_type(raw: Option<&str>) -> Result<SearchKind, ApiError> {
    match raw.unwrap_or("media").trim().to_ascii_lowercase().as_str() {
        "" | "media" => Ok(SearchKind::Media),
        "movie" => Ok(SearchKind::Movie),
        "tv" => Ok(SearchKind::Tv),
        "music" | "collection" | "person" => {
            Err(ApiError::not_implemented("该媒体类型搜索尚未实现"))
        }
        _ => Err(validation(
            "query",
            "type",
            "type 仅支持 media/movie/tv/music/collection/person",
        )),
    }
}

pub(crate) fn attach_page_headers(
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
    RawQuery(raw_query): RawQuery,
    query: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let title = query.title.as_deref().unwrap_or("").trim();
    if title.is_empty() {
        return Err(validation("query", "title", "title 不能为空"));
    }
    if title.len() > 512 {
        return Err(validation("query", "title", "title 长度不能超过 512 字节"));
    }
    let page = query.page.unwrap_or(DEFAULT_SEARCH_PAGE);
    if page == 0 {
        return Err(validation("query", "page", "page 必须大于等于 1"));
    }
    let count = query.count.unwrap_or(DEFAULT_SEARCH_COUNT);
    if !(1..=MAX_SEARCH_COUNT).contains(&count) {
        return Err(validation("query", "count", "count 必须在 1 至 200 之间"));
    }
    let sources = parse_media_sources(raw_query.as_deref())?;
    let kind = parse_search_type(query.type_name.as_deref())?;
    let filter = match kind {
        SearchKind::Media => None,
        SearchKind::Movie => Some("电影"),
        SearchKind::Tv => Some("电视剧"),
    };
    let search_page: SearchPage = state
        .scraper
        .search_with_sources(title, filter, page, count, sources)
        .await
        .map_err(|error| {
            log_client_error("media search failed", &error);
            map_client_error(error)
        })?;
    let result_count = search_page.results.len();
    let total = u64::from(search_page.total_results);
    let mut response = Json(ApiResponse::ok(search_page.results)).into_response();
    attach_page_headers(&mut response, total, result_count, page, count)?;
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

fn parse_single_source(raw: Option<&str>) -> Result<Option<&'static str>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "tmdb" | "themoviedb" => Ok(Some("tmdb")),
        "douban" => Ok(Some("douban")),
        _ => Err(validation(
            "query",
            "media_source",
            "media_source 仅支持 tmdb 或 douban",
        )),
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
    let type_name = parse_type_name(query.type_name.as_deref())?;
    let fallback_source = parse_single_source(query.media_source.as_deref())?;

    let parsed = parse_media_id(&media_id)
        .or_else(|| fallback_source.map(|source| (source, media_id.trim())));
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
    if source == "douban" && (id.is_empty() || !id.chars().all(|ch| ch.is_ascii_digit())) {
        return Err(validation("path", "mediaid", "douban ID 必须为数字"));
    }
    let _ = (&query.title, &query.year);

    state
        .scraper
        .detail(source, id, type_name)
        .await
        .map(|info| Json(ApiResponse::ok(info)))
        .map_err(|error| {
            log_client_error("media detail failed", &error);
            map_client_error(error)
        })
}

#[cfg(test)]
mod tests {
    use super::{looks_like_path, parse_media_id, parse_media_sources, parse_search_type};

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

    #[test]
    fn media_sources_support_repeated_and_comma_values() {
        let all = parse_media_sources(None).expect("no filter is all");
        assert!(all.tmdb && all.douban);
        let tmdb = parse_media_sources(Some("media_source=tmdb")).expect("tmdb filter parses");
        assert!(tmdb.tmdb && !tmdb.douban);
        let douban =
            parse_media_sources(Some("media_source=douban,douban")).expect("comma filter parses");
        assert!(!douban.tmdb && douban.douban);
        let both = parse_media_sources(Some("media_source=tmdb&media_source=douban"))
            .expect("repeated filter parses");
        assert!(both.tmdb && both.douban);
        assert!(parse_media_sources(Some("media_source=invalid")).is_err());
    }

    #[test]
    fn path_detection_requires_separator_and_media_extension() {
        assert!(looks_like_path("/tv/Show (2024)/Season 1/Show.S01E01.mkv"));
        assert!(looks_like_path("C:\\Media\\Movie.2024.1080p.MP4"));
        assert!(!looks_like_path("Face/Off"));
        assert!(!looks_like_path("Fate/stay night"));
        assert!(!looks_like_path("AC/DC"));
        assert!(!looks_like_path("https://example.com/video.mkv"));
    }

    #[test]
    fn search_type_is_strict() {
        assert!(parse_search_type(None).is_ok());
        assert!(parse_search_type(Some("movie")).is_ok());
        assert!(parse_search_type(Some("tv")).is_ok());
        assert!(parse_search_type(Some("music")).is_err());
        assert!(parse_search_type(Some("invalid")).is_err());
    }
}
