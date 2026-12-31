//! 种子缓存 API：分页查询、单条删除、清空与重新识别（仅超级管理员）。

use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_core::Page;
use omni_engine::{TorrentCacheItem, TorrentReidentifyData};
use omni_storage::normalize_domain;
use serde::Deserialize;

use crate::api::search::map_search_error;
use crate::api::validation::{
    EmptyQuery, field_error, normalize_media_source, paginate, parse_boolish_query,
    parse_pagination, parse_query_text, path_rejection, query_rejection,
};
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

const MAX_TITLE_FILTER_BYTES: usize = 256;
const MAX_SITE_FILTER_BYTES: usize = 128;
const MAX_DOMAIN_BYTES: usize = 253;
const MAX_HASH_BYTES: usize = 128;
const MAX_MEDIA_ID_BYTES: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TorrentCacheQuery {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    site: Option<String>,
    #[serde(default)]
    brief: Option<String>,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TorrentReidentifyQuery {
    #[serde(default)]
    media_source: Option<String>,
    #[serde(default)]
    media_id: Option<String>,
}

/// `GET /api/v1/torrents/cache`
pub(crate) async fn list_torrent_cache(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<TorrentCacheQuery>, QueryRejection>,
) -> Result<Json<Page<TorrentCacheItem>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let title = parse_query_text(query.title.as_deref(), "title", MAX_TITLE_FILTER_BYTES)?;
    let site = parse_query_text(query.site.as_deref(), "site", MAX_SITE_FILTER_BYTES)?;
    let brief = parse_boolish_query(query.brief.as_deref(), "brief")?.unwrap_or(false);
    let data = state
        .search
        .torrent_cache()
        .list(title.as_deref(), site.as_deref(), brief);
    let total = u64::try_from(data.total).unwrap_or(u64::MAX);
    let mut result = paginate(&data.data, page, page_size);
    result.total = total;
    Ok(Json(result))
}

/// `DELETE /api/v1/torrents/cache`
pub(crate) async fn clear_torrent_cache(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
) -> Response {
    state.search.torrent_cache().clear();
    StatusCode::NO_CONTENT.into_response()
}

/// `DELETE /api/v1/torrents/cache/{domain}/{hash}`
pub(crate) async fn delete_torrent_cache_entry(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<(String, String)>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path((domain, torrent_hash)) = path.map_err(|_| path_rejection())?;
    let (domain, torrent_hash) = validate_cache_key(&domain, &torrent_hash)?;
    let removed = state.search.torrent_cache().delete(&domain, &torrent_hash);
    if !removed {
        return Err(ApiError::not_found("种子缓存不存在"));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/torrents/cache/{domain}/{hash}/reidentify`
pub(crate) async fn reidentify_torrent(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<TorrentReidentifyQuery>, QueryRejection>,
) -> Result<Json<TorrentReidentifyData>, ApiError> {
    let Path((domain, torrent_hash)) = path.map_err(|_| path_rejection())?;
    let (domain, torrent_hash) = validate_cache_key(&domain, &torrent_hash)?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    let source = query
        .media_source
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let id = query
        .media_id
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let explicit = match (source, id) {
        (None, None) => None,
        (Some(source), Some(id)) => {
            let source = normalize_media_source(source).ok_or_else(|| {
                field_error(
                    "query",
                    "media_source",
                    "media_source 仅支持 tmdb 或 douban",
                )
            })?;
            if id.len() > MAX_MEDIA_ID_BYTES
                || id.parse::<u64>().ok().filter(|value| *value > 0).is_none()
            {
                return Err(field_error("query", "media_id", "media_id 必须为正整数"));
            }
            Some((source.to_owned(), id.to_owned()))
        }
        _ => {
            return Err(field_error(
                "query",
                "media_source",
                "显式重新识别时必须同时提供 media_source 与 media_id",
            ));
        }
    };
    // 显式重新识别：清空负缓存，保证手动纠偏立刻生效。
    state.scraper.clear_negative_cache();
    let identified = state
        .search
        .reidentify_torrent(&domain, &torrent_hash, explicit)
        .await
        .map_err(map_search_error)?;
    identified
        .map(Json)
        .ok_or_else(|| ApiError::not_found("种子缓存不存在或无法识别"))
}

fn validate_cache_key(domain: &str, torrent_hash: &str) -> Result<(String, String), ApiError> {
    let normalized = normalize_domain(domain);
    if normalized.is_empty() || normalized.len() > MAX_DOMAIN_BYTES {
        return Err(field_error("path", "domain", "domain 不合法"));
    }
    let torrent_hash = torrent_hash.trim();
    if torrent_hash.is_empty() || torrent_hash.len() > MAX_HASH_BYTES {
        return Err(field_error("path", "hash", "hash 长度须为 1 至 128 位"));
    }
    if torrent_hash.chars().any(char::is_control) {
        return Err(field_error("path", "hash", "hash 不能包含控制字符"));
    }
    Ok((normalized, torrent_hash.to_owned()))
}
