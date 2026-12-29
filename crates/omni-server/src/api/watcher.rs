//! 监控目录管理 API（`/api/v1/watchers/*`，全程超级管理员权限）。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_core::{MediaType, Page};
use omni_engine::WatcherError;
use omni_storage::{
    NewWatchDirectory, OverwriteMode, StorageError, TransferMode, WatchDirectoryPatch,
    WatchDirectoryRecord,
};
use serde::Deserialize;

use crate::api::validation::{
    EmptyQuery, PageQuery, body_rejection, deserialize_double_option, field_error,
    parse_pagination, path_rejection, query_rejection,
};
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WatcherCreateRequest {
    name: String,
    source_dir: String,
    target_dir: String,
    #[serde(default)]
    transfer_mode: Option<TransferMode>,
    #[serde(default)]
    media_type: Option<MediaType>,
    #[serde(default)]
    rename_template: Option<String>,
    #[serde(default)]
    overwrite_mode: Option<OverwriteMode>,
    #[serde(default)]
    scrape_nfo: Option<bool>,
    #[serde(default)]
    download_artwork: Option<bool>,
    #[serde(default)]
    auto_refresh_media_servers: Option<bool>,
    #[serde(default)]
    is_active: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WatcherPatchRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    source_dir: Option<String>,
    #[serde(default)]
    target_dir: Option<String>,
    #[serde(default)]
    transfer_mode: Option<TransferMode>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    media_type: Option<Option<MediaType>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    rename_template: Option<Option<String>>,
    #[serde(default)]
    overwrite_mode: Option<OverwriteMode>,
    #[serde(default)]
    scrape_nfo: Option<bool>,
    #[serde(default)]
    download_artwork: Option<bool>,
    #[serde(default)]
    auto_refresh_media_servers: Option<bool>,
    #[serde(default)]
    is_active: Option<bool>,
}

fn validate_name(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 128 {
        return Err(field_error("body", "name", "name 长度须为 1 至 128 个字符"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error("body", "name", "name 不能包含控制字符"));
    }
    Ok(trimmed.to_owned())
}

fn validate_path_field(raw: &str, field: &str) -> Result<String, ApiError> {
    omni_storage::validate_watch_path(raw, field).map_err(|error| match error {
        StorageError::InvalidData(message) => field_error("body", field, message),
        other => ApiError::internal(other),
    })
}

fn validate_template(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    omni_storage::validate_rename_template(raw).map_err(|error| match error {
        StorageError::InvalidData(message) => field_error("body", "rename_template", message),
        other => ApiError::internal(other),
    })
}

fn validate_media_type(media_type: MediaType) -> Result<MediaType, ApiError> {
    match media_type {
        MediaType::Movie | MediaType::Tv => Ok(media_type),
        _ => Err(field_error(
            "body",
            "media_type",
            "media_type 只能为 movie 或 tv",
        )),
    }
}

fn map_storage(error: StorageError) -> ApiError {
    match error {
        StorageError::Conflict(message) => ApiError::conflict("conflict", message),
        StorageError::InvalidData(message) => field_error("body", "request", message),
        other => ApiError::internal(other),
    }
}

fn map_watcher_error(error: WatcherError) -> ApiError {
    match error {
        WatcherError::NotFound(message) => ApiError::not_found(message),
        WatcherError::InvalidDirectory(message) => field_error("body", "source_dir", message),
        WatcherError::Storage(error) => map_storage(error),
        WatcherError::Internal(_) => ApiError::internal("watcher error"),
    }
}

/// `GET /api/v1/watchers`（超管）。
pub(crate) async fn list_watchers(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let (items, total) = state
        .watch_directories
        .list_page(page, page_size)
        .await
        .map_err(map_storage)?;
    Ok(Json(Page::new(items, total, page, page_size)).into_response())
}

/// `POST /api/v1/watchers`（超管，201；创建后立即 reload watcher）。
pub(crate) async fn create_watcher(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<WatcherCreateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = validate_name(&request.name)?;
    let source_dir = validate_path_field(&request.source_dir, "source_dir")?;
    let target_dir = validate_path_field(&request.target_dir, "target_dir")?;
    let media_type = request.media_type.map(validate_media_type).transpose()?;
    let rename_template = validate_template(request.rename_template.as_deref())?;
    let created = state
        .watch_directories
        .create(&NewWatchDirectory {
            name,
            source_dir,
            target_dir,
            transfer_mode: request.transfer_mode.unwrap_or(TransferMode::Hardlink),
            media_type,
            rename_template,
            overwrite_mode: request.overwrite_mode.unwrap_or(OverwriteMode::Skip),
            scrape_nfo: request.scrape_nfo.unwrap_or(true),
            download_artwork: request.download_artwork.unwrap_or(false),
            auto_refresh_media_servers: request.auto_refresh_media_servers.unwrap_or(true),
            is_active: request.is_active.unwrap_or(true),
        })
        .await
        .map_err(map_storage)?;
    state.watcher.reload().await.map_err(map_watcher_error)?;
    Ok((StatusCode::CREATED, Json(created)).into_response())
}

/// `GET /api/v1/watchers/{id}`（超管）。
pub(crate) async fn get_watcher(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = load_watcher(&state, id).await?;
    Ok(Json(record).into_response())
}

/// `PATCH /api/v1/watchers/{id}`（超管；更新后立即 reload watcher）。
pub(crate) async fn patch_watcher(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    payload: Result<Json<WatcherPatchRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let patch = WatchDirectoryPatch {
        name: request.name.as_deref().map(validate_name).transpose()?,
        source_dir: request
            .source_dir
            .as_deref()
            .map(|raw| validate_path_field(raw, "source_dir"))
            .transpose()?,
        target_dir: request
            .target_dir
            .as_deref()
            .map(|raw| validate_path_field(raw, "target_dir"))
            .transpose()?,
        transfer_mode: request.transfer_mode,
        media_type: match request.media_type {
            None => None,
            Some(None) => Some(None),
            Some(Some(value)) => Some(Some(validate_media_type(value)?)),
        },
        rename_template: match request.rename_template {
            None => None,
            Some(None) => Some(None),
            Some(Some(raw)) => Some(validate_template(Some(&raw))?),
        },
        overwrite_mode: request.overwrite_mode,
        scrape_nfo: request.scrape_nfo,
        download_artwork: request.download_artwork,
        auto_refresh_media_servers: request.auto_refresh_media_servers,
        is_active: request.is_active,
    };
    let updated = state
        .watch_directories
        .update(id, &patch)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("监控目录不存在"))?;
    state.watcher.reload().await.map_err(map_watcher_error)?;
    Ok(Json(updated).into_response())
}

/// `DELETE /api/v1/watchers/{id}`（超管；删除后立即 reload watcher）。
pub(crate) async fn delete_watcher(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let deleted = state
        .watch_directories
        .delete(id)
        .await
        .map_err(map_storage)?;
    if !deleted {
        return Err(ApiError::not_found("监控目录不存在"));
    }
    state.watcher.reload().await.map_err(map_watcher_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/watchers/{id}/scan`（超管；主动扫描并返回统计）。
pub(crate) async fn scan_watcher(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let result = state
        .watcher
        .scan_directory(id)
        .await
        .map_err(map_watcher_error)?;
    Ok(Json(result).into_response())
}

async fn load_watcher(state: &AppState, id: i64) -> Result<WatchDirectoryRecord, ApiError> {
    state
        .watch_directories
        .get_by_id(id)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("监控目录不存在"))
}
