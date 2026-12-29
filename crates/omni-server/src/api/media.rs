use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use omni_clients::{ClientError, MediaInfo, MediaSources, RecognizeContext};
use omni_core::{MediaType, Page};
use omni_meta::{CustomWordRules, MetaInfo};
use serde::Deserialize;

use crate::api::validation::{
    field_error, normalize_media_source, parse_media_type_input, parse_pagination, path_rejection,
    query_rejection,
};
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::AppState;

const MAX_TITLE_BYTES: usize = 4096;
const MAX_SUBTITLE_BYTES: usize = 4096;
const MAX_CUSTOM_WORDS_BYTES: usize = 16 * 1024;
const MAX_CUSTOM_WORDS_LINES: usize = 128;
const MAX_SOURCES_BYTES: usize = 128;
const MAX_MEDIA_ID_BYTES: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecognizeQuery {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    custom_words: Option<String>,
    #[serde(default)]
    sources: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecognizePathQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    custom_words: Option<String>,
    #[serde(default)]
    sources: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MediaSearchQuery {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
    #[serde(default)]
    sources: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MediaDetailQuery {
    #[serde(default)]
    media_type: Option<String>,
}

/// `GET /api/v1/media/recognize`
pub(crate) async fn recognize(
    State(state): State<AppState>,
    _auth: AuthUser,
    query: Result<Query<RecognizeQuery>, QueryRejection>,
) -> Result<Json<RecognizeContext>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let title = query.title.as_deref().unwrap_or("").trim();
    if title.is_empty() {
        return Err(field_error("query", "title", "title 不能为空"));
    }
    if title.len() > MAX_TITLE_BYTES {
        return Err(field_error(
            "query",
            "title",
            "title 长度不能超过 4096 字节",
        ));
    }
    let subtitle = query.subtitle.as_deref().unwrap_or("");
    if subtitle.len() > MAX_SUBTITLE_BYTES {
        return Err(field_error(
            "query",
            "subtitle",
            "subtitle 长度不能超过 4096 字节",
        ));
    }
    let lines = parse_custom_words(query.custom_words.as_deref())?;
    let (sources, explicit_sources) = parse_sources(query.sources.as_deref())?;
    let permit = acquire_recognize_permit(&state)?;
    let title = title.to_owned();
    let subtitle = subtitle.to_owned();
    let meta = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let rules = CustomWordRules::try_compile(&lines)
            .map_err(|message| field_error("query", "custom_words", message))?;
        Ok::<MetaInfo, ApiError>(omni_meta::recognize_title(&title, &subtitle, &rules))
    })
    .await
    .map_err(ApiError::internal)??;
    Ok(Json(
        recognize_and_scrape(&state, meta, sources, explicit_sources).await?,
    ))
}

/// `GET /api/v1/media/recognize-path`
pub(crate) async fn recognize_path(
    State(state): State<AppState>,
    _auth: AuthUser,
    query: Result<Query<RecognizePathQuery>, QueryRejection>,
) -> Result<Json<RecognizeContext>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let path = query.path.as_deref().unwrap_or("").trim();
    if path.is_empty() {
        return Err(field_error("query", "path", "path 不能为空"));
    }
    if path.len() > MAX_TITLE_BYTES {
        return Err(field_error("query", "path", "path 长度不能超过 4096 字节"));
    }
    let lines = parse_custom_words(query.custom_words.as_deref())?;
    let (sources, explicit_sources) = parse_sources(query.sources.as_deref())?;
    let permit = acquire_recognize_permit(&state)?;
    let path = path.to_owned();
    let meta = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let rules = CustomWordRules::try_compile(&lines)
            .map_err(|message| field_error("query", "custom_words", message))?;
        Ok::<MetaInfo, ApiError>(omni_meta::recognize_path(&path, &rules))
    })
    .await
    .map_err(ApiError::internal)??;
    Ok(Json(
        recognize_and_scrape(&state, meta, sources, explicit_sources).await?,
    ))
}

/// `GET /api/v1/media/search`
pub(crate) async fn search(
    State(state): State<AppState>,
    _auth: AuthUser,
    query: Result<Query<MediaSearchQuery>, QueryRejection>,
) -> Result<Json<Page<MediaInfo>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let title = query.title.as_deref().unwrap_or("").trim();
    if title.is_empty() {
        return Err(field_error("query", "title", "title 不能为空"));
    }
    if title.len() > MAX_TITLE_BYTES {
        return Err(field_error(
            "query",
            "title",
            "title 长度不能超过 4096 字节",
        ));
    }
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let media_type = parse_media_type_input(query.media_type.as_deref(), "media_type")?;
    let type_hint = search_type_hint(media_type)?;
    let (sources, _) = parse_sources(query.sources.as_deref())?;
    let search_page = state
        .scraper
        .search_with_sources(title, type_hint, page, page_size, sources)
        .await
        .map_err(map_client_error)?;
    let total = u64::from(search_page.total_results);
    Ok(Json(Page::new(search_page.results, total, page, page_size)))
}

/// `GET /api/v1/media/{source}/{id}`
pub(crate) async fn detail(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<MediaDetailQuery>, QueryRejection>,
) -> Result<Json<MediaInfo>, ApiError> {
    let Path((source_raw, id_raw)) = path.map_err(|_| path_rejection())?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    let source = normalize_media_source(&source_raw)
        .ok_or_else(|| field_error("path", "source", "media source 仅支持 tmdb 或 douban"))?;
    let id = id_raw.trim();
    if id.is_empty() || id.len() > MAX_MEDIA_ID_BYTES {
        return Err(field_error(
            "path",
            "id",
            "媒体 ID 不能为空且不能超过 128 字节",
        ));
    }
    let valid_id = match source {
        "tmdb" => id.parse::<u64>().ok().is_some_and(|value| value > 0),
        "douban" => {
            id.chars().all(|ch| ch.is_ascii_digit())
                && id.parse::<u64>().ok().is_some_and(|value| value > 0)
        }
        _ => false,
    };
    if !valid_id {
        return Err(field_error("path", "id", "媒体 ID 必须为正整数"));
    }
    let media_type = parse_media_type_input(query.media_type.as_deref(), "media_type")?;
    let type_hint = detail_type_hint(media_type)?;
    state
        .scraper
        .detail(source, id, type_hint)
        .await
        .map(Json)
        .map_err(map_client_error)
}

async fn recognize_and_scrape(
    state: &AppState,
    meta: MetaInfo,
    sources: MediaSources,
    explicit_sources: bool,
) -> Result<RecognizeContext, ApiError> {
    let media_info = match state
        .scraper
        .recognize_media_with_sources(&meta, sources)
        .await
    {
        Ok(info) => info,
        Err(error) if explicit_sources => return Err(map_client_error(error)),
        Err(_) => None,
    };
    Ok(RecognizeContext {
        meta_info: meta,
        media_info,
    })
}

fn acquire_recognize_permit(
    state: &AppState,
) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
    state
        .recognize_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::rate_limited("服务器繁忙，请稍后再试", Some(1)))
}

fn parse_custom_words(raw: Option<&str>) -> Result<Vec<String>, ApiError> {
    let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    if raw.len() > MAX_CUSTOM_WORDS_BYTES {
        return Err(field_error(
            "query",
            "custom_words",
            "custom_words 不能超过 16384 字节",
        ));
    }
    let lines: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if lines.len() > MAX_CUSTOM_WORDS_LINES {
        return Err(field_error(
            "query",
            "custom_words",
            "custom_words 最多包含 128 行",
        ));
    }
    Ok(lines)
}

fn parse_sources(raw: Option<&str>) -> Result<(MediaSources, bool), ApiError> {
    let Some(raw) = raw else {
        return Ok((MediaSources::all(), false));
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(field_error("query", "sources", "sources 不能为空"));
    }
    if raw.len() > MAX_SOURCES_BYTES {
        return Err(field_error("query", "sources", "sources 参数过长"));
    }
    let mut tmdb = false;
    let mut douban = false;
    for token in raw.split(',') {
        let token = token.trim();
        if token.is_empty() {
            return Err(field_error("query", "sources", "sources 包含空项"));
        }
        match normalize_media_source(token) {
            Some("tmdb") => tmdb = true,
            Some("douban") => douban = true,
            _ => {
                return Err(field_error(
                    "query",
                    "sources",
                    "sources 仅支持 tmdb 或 douban",
                ));
            }
        }
    }
    if !tmdb && !douban {
        return Err(field_error("query", "sources", "sources 不能为空"));
    }
    Ok((MediaSources { tmdb, douban }, true))
}

fn search_type_hint(media_type: Option<MediaType>) -> Result<Option<&'static str>, ApiError> {
    match media_type {
        None | Some(MediaType::Unknown) => Ok(None),
        Some(MediaType::Movie) => Ok(Some("movie")),
        Some(MediaType::Tv) => Ok(Some("tv")),
        Some(MediaType::Music | MediaType::Collection) => {
            Err(field_error("query", "media_type", "该媒体类型搜索尚未实现"))
        }
    }
}

fn detail_type_hint(media_type: Option<MediaType>) -> Result<Option<&'static str>, ApiError> {
    match media_type {
        None | Some(MediaType::Unknown) => Ok(None),
        Some(MediaType::Movie) => Ok(Some("movie")),
        Some(MediaType::Tv) => Ok(Some("tv")),
        Some(MediaType::Music | MediaType::Collection) => {
            Err(field_error("query", "media_type", "该媒体类型详情尚未实现"))
        }
    }
}

pub(crate) fn map_client_error(error: ClientError) -> ApiError {
    match error {
        ClientError::NoProvider => {
            ApiError::service_unavailable("provider_unavailable", "没有可用的媒体数据源")
        }
        ClientError::NotFound(_) => ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "media_not_found",
            "媒体不存在",
        ),
        ClientError::Status { status: 404, .. } => ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            "media_not_found",
            "媒体不存在",
        ),
        ClientError::Timeout(_) => ApiError::new(
            axum::http::StatusCode::GATEWAY_TIMEOUT,
            "upstream_timeout",
            "上游媒体服务超时",
        ),
        ClientError::CircuitOpen(_) | ClientError::Busy(_) | ClientError::RateLimited { .. } => {
            ApiError::service_unavailable("provider_unavailable", "媒体数据源暂时不可用")
        }
        ClientError::Config(_) => ApiError::internal("media client configuration error"),
        ClientError::ProvidersFailed(_) => {
            ApiError::bad_gateway("upstream_error", "媒体数据源请求失败")
        }
        _ => ApiError::bad_gateway("upstream_error", "上游媒体服务异常"),
    }
}
