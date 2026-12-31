//! 独立原地影视刮削 API（`/api/v1/scrape/*` 与 `/api/v1/library/roots/{id}/scrape`）。
//!
//! 全部端点要求超级管理员鉴权（仅接受 Bearer / `X-API-Key`，不接受资源 Cookie），
//! 并发上限由共享的 `ScrapeService` 内置 2 并发门闩统一控制（HTTP 与 MCP 共用），
//! 饱和时返回 429。

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_core::MediaType;
use omni_emby::EmbyError;
use omni_engine::{DEFAULT_SCRAPE_LIMIT, ScrapeError, ScrapeOptions, ScrapeStorageMode};
use omni_storage::StorageError;
use serde::Deserialize;

use crate::api::validation::{body_rejection, path_rejection};
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

fn default_download_artwork() -> bool {
    true
}

fn default_scrape_limit() -> usize {
    DEFAULT_SCRAPE_LIMIT
}

/// `POST /api/v1/scrape/path` 请求体。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScrapePathRequest {
    path: String,
    #[serde(default)]
    media_type: Option<MediaType>,
    #[serde(default)]
    tmdb_id: Option<i64>,
    #[serde(default)]
    overwrite_nfo: bool,
    #[serde(default)]
    overwrite_artwork: bool,
    #[serde(default = "default_download_artwork")]
    download_artwork: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default = "default_scrape_limit")]
    limit: usize,
    #[serde(default)]
    storage_mode: ScrapeStorageMode,
}

/// `POST /api/v1/library/roots/{id}/scrape` 请求体（可省略或为空对象）。
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct LibraryRootScrapeRequest {
    overwrite_nfo: bool,
    overwrite_artwork: bool,
    download_artwork: bool,
    dry_run: bool,
    limit: usize,
    rescan_after: bool,
    storage_mode: ScrapeStorageMode,
}

impl Default for LibraryRootScrapeRequest {
    fn default() -> Self {
        Self {
            overwrite_nfo: false,
            overwrite_artwork: false,
            download_artwork: true,
            dry_run: false,
            limit: DEFAULT_SCRAPE_LIMIT,
            rescan_after: true,
            storage_mode: ScrapeStorageMode::Managed,
        }
    }
}

/// `POST /api/v1/scrape/path`（超管）：原地刮削指定路径。
pub(crate) async fn scrape_path(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<ScrapePathRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let options = ScrapeOptions {
        media_type: request.media_type,
        tmdb_id: request.tmdb_id,
        overwrite_nfo: request.overwrite_nfo,
        overwrite_artwork: request.overwrite_artwork,
        download_artwork: request.download_artwork,
        dry_run: request.dry_run,
        limit: request.limit,
        storage_mode: request.storage_mode,
    };
    let report = state
        .scrape
        .scrape_path(&request.path, options)
        .await
        .map_err(map_scrape_error)?;
    Ok(Json(report).into_response())
}

/// `POST /api/v1/library/roots/{id}/scrape`（超管）：按媒体库根目录原地刮削。
pub(crate) async fn scrape_library_root(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let request = if body.iter().all(u8::is_ascii_whitespace) {
        LibraryRootScrapeRequest::default()
    } else {
        serde_json::from_slice::<LibraryRootScrapeRequest>(&body).map_err(|_| body_rejection())?
    };
    let options = ScrapeOptions {
        media_type: None,
        tmdb_id: None,
        overwrite_nfo: request.overwrite_nfo,
        overwrite_artwork: request.overwrite_artwork,
        download_artwork: request.download_artwork,
        dry_run: request.dry_run,
        limit: request.limit,
        storage_mode: request.storage_mode,
    };
    let report = state
        .scrape
        .scrape_library_root(id, options, request.rescan_after)
        .await
        .map_err(map_scrape_error)?;
    Ok(Json(report).into_response())
}

pub(crate) fn map_scrape_error(error: ScrapeError) -> ApiError {
    match error {
        ScrapeError::InvalidInput { message, .. } => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
            message,
        ),
        ScrapeError::Forbidden(message) => ApiError::forbidden(message),
        ScrapeError::NotFound(message) => ApiError::not_found(message),
        ScrapeError::Busy => ApiError::rate_limited("刮削任务正忙，请稍后再试", Some(1)),
        ScrapeError::Storage(error) => match error {
            StorageError::Conflict(message) => ApiError::conflict("library_root_conflict", message),
            StorageError::NotFound(message) => ApiError::not_found(message),
            other => ApiError::internal(other),
        },
        ScrapeError::Emby(error) => match error {
            EmbyError::Busy => ApiError::rate_limited("媒体库扫描正忙，请稍后再试", Some(1)),
            EmbyError::ScanInProgress => {
                ApiError::conflict("library_scan_in_progress", "该根目录的扫描已在进行中")
            }
            other => ApiError::internal(other),
        },
        ScrapeError::Internal(message) => {
            tracing::error!("scrape internal error: {message}");
            ApiError::internal(message)
        }
    }
}
