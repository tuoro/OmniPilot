//! 下载任务与 P0 闭环 API（`/api/v1/downloads/*`）。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_clients::normalize_info_hash;
use omni_core::Page;
use omni_engine::{LiveDownloadQuery, SubmitDownloadInput, UpdateDownloadInput};
use omni_storage::DownloadStatus;
use serde::Deserialize;

use crate::api::downloader::map_download_error;
use crate::api::validation::{
    EmptyQuery, PageQuery, body_rejection, field_error, normalize_media_source,
    parse_boolish_query, parse_media_type_input, parse_pagination, path_rejection, query_rejection,
};
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::AppState;

const MAX_ENCLOSURE_BYTES: usize = 8_192;
const MAX_TITLE_CHARS: usize = 512;
const MAX_PATH_BYTES: usize = 1_024;
const MAX_CATEGORY_BYTES: usize = 128;
const MAX_EPISODES_BYTES: usize = 256;
const MAX_MEDIA_ID_BYTES: usize = 128;
const MAX_TAG_CHARS: usize = 128;
const MAX_TAGS: usize = 64;
const MAX_RATIO: f64 = 1_000.0;
/// 单任务限速上限：qB 5.3.2 将 `i32::MAX`（2_147_483_647）视为不限速（存成 0），最大有效值为 `i32::MAX - 1`。
const MAX_LIMIT_BYTES_PER_SEC: u64 = i32::MAX as u64 - 1;
const MAX_SEEDING_MINUTES: u64 = 1_000_000;
const MAX_CACHE_HASH_CHARS: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DownloadListQuery {
    #[serde(default)]
    downloader_id: Option<i64>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
    #[serde(default)]
    retry_auth: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DownloadCreateRequest {
    #[serde(default)]
    enclosure: Option<String>,
    #[serde(default)]
    torrent_cache: Option<String>,
    #[serde(default)]
    site_id: Option<i64>,
    #[serde(default)]
    downloader_id: Option<i64>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    media_source: Option<String>,
    #[serde(default)]
    media_id: Option<String>,
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    episodes: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    save_path: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    paused: Option<bool>,
    #[serde(default)]
    ratio_limit: Option<f64>,
    #[serde(default)]
    seeding_time_limit: Option<u64>,
    #[serde(default)]
    download_limit: Option<u64>,
    #[serde(default)]
    upload_limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DownloadUpdateRequest {
    #[serde(default)]
    download_limit: Option<u64>,
    #[serde(default)]
    upload_limit: Option<u64>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    save_path: Option<String>,
    #[serde(default)]
    ratio_limit: Option<f64>,
    #[serde(default)]
    seeding_time_limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DownloadDeleteQuery {
    #[serde(default)]
    delete_files: Option<String>,
}

fn validate_optional_text(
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
            "body",
            field,
            format!("{field} 长度不能超过 {max_bytes} 字节"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error(
            "body",
            field,
            format!("{field} 不能包含控制字符"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_tags(raw: Option<Vec<String>>) -> Result<Option<Vec<String>>, ApiError> {
    let Some(tags) = raw else {
        return Ok(None);
    };
    if tags.len() > MAX_TAGS {
        return Err(field_error(
            "body",
            "tags",
            format!("tags 不能超过 {MAX_TAGS} 个"),
        ));
    }
    let mut result = Vec::with_capacity(tags.len());
    for tag in tags {
        let trimmed = tag.trim();
        if trimmed.is_empty() || trimmed.chars().count() > MAX_TAG_CHARS {
            return Err(field_error(
                "body",
                "tags",
                format!("每个标签长度须为 1 至 {MAX_TAG_CHARS} 个字符"),
            ));
        }
        if trimmed.chars().any(char::is_control) {
            return Err(field_error("body", "tags", "标签不能包含控制字符"));
        }
        if trimmed.contains(',') {
            return Err(field_error("body", "tags", "标签不能包含逗号"));
        }
        if !result.iter().any(|existing: &String| existing == trimmed) {
            result.push(trimmed.to_owned());
        }
    }
    Ok(Some(result))
}

fn validate_ratio(raw: Option<f64>) -> Result<Option<f64>, ApiError> {
    if let Some(ratio) = raw {
        if !ratio.is_finite() || !(0.0..=MAX_RATIO).contains(&ratio) {
            return Err(field_error(
                "body",
                "ratio_limit",
                format!("ratio_limit 必须在 0 到 {MAX_RATIO} 之间"),
            ));
        }
        return Ok(Some(ratio));
    }
    Ok(None)
}

fn validate_limit(raw: Option<u64>, field: &str) -> Result<Option<u64>, ApiError> {
    if let Some(limit) = raw {
        if limit > MAX_LIMIT_BYTES_PER_SEC {
            return Err(field_error(
                "body",
                field,
                format!("{field} 不能超过 {MAX_LIMIT_BYTES_PER_SEC}"),
            ));
        }
    }
    Ok(raw)
}

fn validate_seeding(raw: Option<u64>) -> Result<Option<u64>, ApiError> {
    if let Some(minutes) = raw {
        if minutes > MAX_SEEDING_MINUTES {
            return Err(field_error(
                "body",
                "seeding_time_limit",
                format!("seeding_time_limit 不能超过 {MAX_SEEDING_MINUTES}"),
            ));
        }
    }
    Ok(raw)
}

fn validate_positive_id(raw: Option<i64>, field: &str) -> Result<Option<i64>, ApiError> {
    if let Some(id) = raw {
        if id <= 0 {
            return Err(field_error("body", field, format!("{field} 必须为正整数")));
        }
    }
    Ok(raw)
}

fn parse_task_path(
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<(i64, String), ApiError> {
    let Path((raw_id, raw_hash)) = path.map_err(|_| path_rejection())?;
    let id_text = raw_id.trim();
    if id_text.is_empty() || id_text.len() > 19 || !id_text.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(field_error(
            "path",
            "downloader_id",
            "下载器 ID 必须为正整数",
        ));
    }
    let downloader_id: i64 = id_text
        .parse()
        .map_err(|_| field_error("path", "downloader_id", "下载器 ID 必须为正整数"))?;
    if downloader_id <= 0 {
        return Err(field_error(
            "path",
            "downloader_id",
            "下载器 ID 必须为正整数",
        ));
    }
    let info_hash = normalize_info_hash(raw_hash.trim())
        .ok_or_else(|| field_error("path", "hash", "info_hash 必须为 40 或 64 位十六进制"))?;
    Ok((downloader_id, info_hash))
}

/// `GET /api/v1/downloads`：实时合并进度（离线下载器隔离为 warnings）。
pub(crate) async fn list_downloads(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<DownloadListQuery>, QueryRejection>,
) -> Result<Json<omni_engine::DownloadListResult>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    if let Some(downloader_id) = query.downloader_id {
        if downloader_id <= 0 {
            return Err(field_error(
                "query",
                "downloader_id",
                "downloader_id 必须为正整数",
            ));
        }
    }
    let status = match query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        None => None,
        Some(raw) => Some(
            raw.parse::<DownloadStatus>()
                .map_err(|_| field_error("query", "status", "status 不合法"))?,
        ),
    };
    let retry_auth =
        parse_boolish_query(query.retry_auth.as_deref(), "retry_auth")?.unwrap_or(false);
    let result = state
        .downloads
        .list_live_downloads(
            &auth.user,
            &LiveDownloadQuery {
                downloader_id: query.downloader_id,
                status,
                page,
                page_size,
                retry_auth,
            },
        )
        .await
        .map_err(map_download_error)?;
    Ok(Json(result))
}

/// `GET /api/v1/downloads/history`：持久化任务历史。
pub(crate) async fn list_download_history(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page<omni_storage::DownloadTaskRecord>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let scope = if auth.user.is_superuser {
        None
    } else {
        Some(auth.user.id)
    };
    let (items, total) = state
        .download_tasks
        .list_page(scope, page, page_size)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Page::new(items, total, page, page_size)))
}

/// `POST /api/v1/downloads`：推送下载（201 + 任务详情与 info_hash）。
pub(crate) async fn create_download(
    State(state): State<AppState>,
    auth: AuthUser,
    _query: EmptyQuery,
    payload: Result<Json<DownloadCreateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let enclosure = validate_optional_text(
        request.enclosure.as_deref(),
        "enclosure",
        MAX_ENCLOSURE_BYTES,
    )?;
    let cache_hash = validate_optional_text(
        request.torrent_cache.as_deref(),
        "torrent_cache",
        MAX_CACHE_HASH_CHARS,
    )?;
    if enclosure.is_some() == cache_hash.is_some() {
        return Err(field_error(
            "body",
            "enclosure",
            "必须且只能提供 enclosure 或 torrent_cache 之一",
        ));
    }
    let site_id = validate_positive_id(request.site_id, "site_id")?;
    let downloader_id = validate_positive_id(request.downloader_id, "downloader_id")?;
    let media_type = parse_media_type_input(request.media_type.as_deref(), "media_type")?;
    let media_source = match request
        .media_source
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => None,
        Some(raw) => Some(
            normalize_media_source(raw)
                .ok_or_else(|| {
                    field_error("body", "media_source", "media_source 仅支持 tmdb 或 douban")
                })?
                .to_owned(),
        ),
    };
    let media_id =
        validate_optional_text(request.media_id.as_deref(), "media_id", MAX_MEDIA_ID_BYTES)?;
    if let Some(season) = request.season {
        if !(0..=10_000).contains(&season) {
            return Err(field_error(
                "body",
                "season",
                "season 必须在 0 至 10000 之间",
            ));
        }
    }
    let episodes =
        validate_optional_text(request.episodes.as_deref(), "episodes", MAX_EPISODES_BYTES)?;
    let title = validate_optional_text(request.title.as_deref(), "title", MAX_TITLE_CHARS * 4)?;
    let save_path =
        validate_optional_text(request.save_path.as_deref(), "save_path", MAX_PATH_BYTES)?;
    let category =
        validate_optional_text(request.category.as_deref(), "category", MAX_CATEGORY_BYTES)?;
    let tags = validate_tags(request.tags)?;
    let ratio_limit = validate_ratio(request.ratio_limit)?;
    let seeding_time_limit = validate_seeding(request.seeding_time_limit)?;
    let download_limit = validate_limit(request.download_limit, "download_limit")?;
    let upload_limit = validate_limit(request.upload_limit, "upload_limit")?;
    let input = SubmitDownloadInput {
        enclosure,
        torrent_cache_hash: cache_hash,
        site_id,
        downloader_id,
        media_type,
        media_source,
        media_id,
        season: request.season,
        episodes,
        title,
        save_path,
        category,
        tags,
        paused: request.paused.unwrap_or(false),
        ratio_limit,
        seeding_time_limit,
        download_limit,
        upload_limit,
    };
    let submission = state
        .downloads
        .submit_download(&auth.user, input)
        .await
        .map_err(map_download_error)?;
    Ok((StatusCode::CREATED, Json(submission)).into_response())
}

/// `POST /api/v1/downloads/{downloader_id}/{hash}/pause`。
pub(crate) async fn pause_download(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<(String, String)>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let (downloader_id, info_hash) = parse_task_path(path)?;
    state
        .downloads
        .pause_task(&auth.user, downloader_id, &info_hash)
        .await
        .map_err(map_download_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/downloads/{downloader_id}/{hash}/resume`。
pub(crate) async fn resume_download(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<(String, String)>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let (downloader_id, info_hash) = parse_task_path(path)?;
    state
        .downloads
        .resume_task(&auth.user, downloader_id, &info_hash)
        .await
        .map_err(map_download_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `PATCH /api/v1/downloads/{downloader_id}/{hash}`。
pub(crate) async fn update_download(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<(String, String)>, PathRejection>,
    _query: EmptyQuery,
    payload: Result<Json<DownloadUpdateRequest>, JsonRejection>,
) -> Result<Json<omni_storage::DownloadTaskRecord>, ApiError> {
    let (downloader_id, info_hash) = parse_task_path(path)?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let download_limit = validate_limit(request.download_limit, "download_limit")?;
    let upload_limit = validate_limit(request.upload_limit, "upload_limit")?;
    let category = match request.category {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.len() > MAX_CATEGORY_BYTES || trimmed.chars().any(char::is_control) {
                return Err(field_error(
                    "body",
                    "category",
                    format!("category 长度不能超过 {MAX_CATEGORY_BYTES} 且不能包含控制字符"),
                ));
            }
            Some(trimmed.to_owned())
        }
    };
    let tags = validate_tags(request.tags)?;
    let save_path = match request.save_path {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > MAX_PATH_BYTES
                || trimmed.chars().any(char::is_control)
            {
                return Err(field_error(
                    "body",
                    "save_path",
                    format!("save_path 长度须为 1 至 {MAX_PATH_BYTES} 且不能包含控制字符"),
                ));
            }
            Some(trimmed.to_owned())
        }
    };
    let ratio_limit = validate_ratio(request.ratio_limit)?;
    let seeding_time_limit = validate_seeding(request.seeding_time_limit)?;
    if download_limit.is_none()
        && upload_limit.is_none()
        && category.is_none()
        && tags.is_none()
        && save_path.is_none()
        && ratio_limit.is_none()
        && seeding_time_limit.is_none()
    {
        return Err(field_error("body", "request", "至少提供一个可更新字段"));
    }
    let updated = state
        .downloads
        .update_task(
            &auth.user,
            downloader_id,
            &info_hash,
            UpdateDownloadInput {
                download_limit,
                upload_limit,
                category,
                tags,
                save_path,
                ratio_limit,
                seeding_time_limit,
            },
        )
        .await
        .map_err(map_download_error)?;
    Ok(Json(updated))
}

/// `DELETE /api/v1/downloads/{downloader_id}/{hash}`。
pub(crate) async fn delete_download(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<DownloadDeleteQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let (downloader_id, info_hash) = parse_task_path(path)?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    let delete_files =
        parse_boolish_query(query.delete_files.as_deref(), "delete_files")?.unwrap_or(false);
    state
        .downloads
        .delete_task(&auth.user, downloader_id, &info_hash, delete_files)
        .await
        .map_err(map_download_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
