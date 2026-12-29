//! 种子缓存 API：查询、单条删除、清空与重新识别（仅超级管理员）。

use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use mp_core::ApiResponse;
use mp_engine::{TorrentCacheData, TorrentCacheItem, TorrentReidentifyData};
use serde::Deserialize;

use crate::api::media::attach_page_headers;
use crate::api::search::map_search_error;
use crate::api::validation::{
    field_error, parse_count, parse_page, path_rejection, query_rejection,
};
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

const DEFAULT_TORRENT_PAGE: u32 = 1;
const DEFAULT_TORRENT_PAGE_SIZE: u32 = 20;
const MAX_TORRENT_PAGE_SIZE: u32 = 200;
const MAX_TITLE_FILTER_BYTES: usize = 256;
const MAX_SITE_FILTER_BYTES: usize = 128;
const MAX_DOMAIN_BYTES: usize = 253;
const MAX_HASH_BYTES: usize = 128;
const MAX_MEDIA_ID_BYTES: usize = 128;
const MAX_MUSIC_TYPE_BYTES: usize = 32;

#[derive(Debug, Deserialize)]
pub(crate) struct TorrentCacheQuery {
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    count: Option<i64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    site: Option<String>,
    #[serde(default)]
    brief: Option<bool>,
}

/// `GET /api/v1/torrent/cache`：按页返回筛选后的种子缓存与分页头。
pub(crate) async fn list_torrent_cache(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<TorrentCacheQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let page = parse_page(query.page, DEFAULT_TORRENT_PAGE, false)?;
    let page_size = parse_count(
        query.count,
        DEFAULT_TORRENT_PAGE_SIZE,
        MAX_TORRENT_PAGE_SIZE,
    )?;
    let title = query
        .title
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if title.is_some_and(|text| text.len() > MAX_TITLE_FILTER_BYTES) {
        return Err(field_error(
            "query",
            "title",
            format!("title 长度不能超过 {MAX_TITLE_FILTER_BYTES} 字节"),
        ));
    }
    let site = query
        .site
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if site.is_some_and(|text| text.len() > MAX_SITE_FILTER_BYTES) {
        return Err(field_error(
            "query",
            "site",
            format!("site 长度不能超过 {MAX_SITE_FILTER_BYTES} 字节"),
        ));
    }
    let cache = state
        .search
        .torrent_cache()
        .list(title, site, query.brief.unwrap_or(false));
    let filtered_total = cache.total;
    let offset = (page - 1) as usize * page_size as usize;
    let page_items: Vec<TorrentCacheItem> = cache
        .data
        .into_iter()
        .skip(offset)
        .take(page_size as usize)
        .collect();
    let result_count = page_items.len();
    let payload = TorrentCacheData {
        count: cache.count,
        sites: cache.sites,
        data: page_items,
        total: cache.total,
        site_names: cache.site_names,
    };
    let mut response = Json(ApiResponse::ok(payload)).into_response();
    attach_page_headers(
        &mut response,
        filtered_total as u64,
        result_count,
        page,
        page_size,
    )?;
    Ok(response)
}

fn validate_cache_key(domain: &str, torrent_hash: &str) -> Result<(String, String), ApiError> {
    let domain = mp_storage::normalize_domain(domain);
    if domain.is_empty() || domain.len() > MAX_DOMAIN_BYTES {
        return Err(field_error("path", "domain", "domain 不合法"));
    }
    let torrent_hash = torrent_hash.trim();
    if torrent_hash.is_empty() || torrent_hash.len() > MAX_HASH_BYTES {
        return Err(field_error(
            "path",
            "torrent_hash",
            format!("torrent_hash 长度须为 1 至 {MAX_HASH_BYTES} 位"),
        ));
    }
    if torrent_hash.chars().any(char::is_control) {
        return Err(field_error(
            "path",
            "torrent_hash",
            "torrent_hash 不能包含控制字符",
        ));
    }
    Ok((domain, torrent_hash.to_owned()))
}

/// `DELETE /api/v1/torrent/cache/{domain}/{torrent_hash}`：缓存项不存在也视为成功。
pub(crate) async fn delete_torrent_cache_entry(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Path((domain, torrent_hash)) = path.map_err(|_| path_rejection())?;
    let (domain, torrent_hash) = validate_cache_key(&domain, &torrent_hash)?;
    let _removed = state.search.torrent_cache().delete(&domain, &torrent_hash);
    Ok(Json(ApiResponse::success()))
}

/// `DELETE /api/v1/torrent/cache`：清空全部种子缓存。
pub(crate) async fn clear_torrent_cache(
    State(state): State<AppState>,
    _admin: Superuser,
) -> Json<ApiResponse<()>> {
    state.search.torrent_cache().clear();
    Json(ApiResponse::success())
}

#[derive(Debug, Deserialize)]
pub(crate) struct TorrentReidentifyQuery {
    #[serde(default)]
    media_source: Option<String>,
    #[serde(default)]
    media_id: Option<String>,
    #[serde(default)]
    music_type: Option<String>,
}

/// `POST /api/v1/torrent/cache/reidentify/{domain}/{torrent_hash}`：重新识别缓存项身份。
pub(crate) async fn reidentify_torrent(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<TorrentReidentifyQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<TorrentReidentifyData>>, ApiError> {
    let Path((domain, torrent_hash)) = path.map_err(|_| path_rejection())?;
    let (domain, torrent_hash) = validate_cache_key(&domain, &torrent_hash)?;
    let Query(query) = query.map_err(|_| query_rejection())?;

    let media_source = query
        .media_source
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let media_id = query
        .media_id
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let explicit = match (media_source, media_id) {
        (Some(source), Some(media_id)) => {
            let source = source.to_ascii_lowercase();
            if !matches!(source.as_str(), "tmdb" | "douban") {
                return Err(field_error(
                    "query",
                    "media_source",
                    "media_source 仅支持 tmdb 或 douban",
                ));
            }
            if media_id.len() > MAX_MEDIA_ID_BYTES {
                return Err(field_error(
                    "query",
                    "media_id",
                    format!("media_id 长度不能超过 {MAX_MEDIA_ID_BYTES} 字节"),
                ));
            }
            Some((source, media_id.to_owned()))
        }
        (None, None) => None,
        (Some(_), None) => {
            return Err(field_error(
                "query",
                "media_id",
                "显式重新识别时必须同时提供 media_source 与 media_id",
            ));
        }
        (None, Some(_)) => {
            return Err(field_error(
                "query",
                "media_source",
                "显式重新识别时必须同时提供 media_source 与 media_id",
            ));
        }
    };
    let music_type = query
        .music_type
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if music_type.is_some_and(|text| text.len() > MAX_MUSIC_TYPE_BYTES) {
        return Err(field_error(
            "query",
            "music_type",
            format!("music_type 长度不能超过 {MAX_MUSIC_TYPE_BYTES} 字节"),
        ));
    }

    let identified = state
        .search
        .reidentify_torrent(&domain, &torrent_hash, explicit, music_type)
        .await
        .map_err(map_search_error)?;
    match identified {
        Some(data) => Ok(Json(ApiResponse::ok(data))),
        None => Err(ApiError::not_found("种子缓存不存在或无法识别")),
    }
}
