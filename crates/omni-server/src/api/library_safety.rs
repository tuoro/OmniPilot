//! 媒体库安全删除与孤儿巡检/显式清理 API（`/api/v1/library/*`，全部超管）。
//!
//! 所有端点仅接受 Bearer / `X-API-Key`（`Superuser` 提取器拒绝资源 Cookie）。
//! 护栏拦截时返回声明的响应体并携带 `blocked_reason`，响应与错误均不含宿主机
//! 绝对路径或下载器凭据。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_engine::{CleanOrphansRequest, DeleteItemRequest, LibrarySafetyError};

use crate::api::validation::{body_rejection, field_error, path_rejection};
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

/// `POST /api/v1/library/items/{id}/delete`（超管）：PT 级五重护栏显式安全删除。
pub(crate) async fn delete_item(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    payload: Result<Json<DeleteItemRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    if id <= 0 {
        return Err(field_error("path", "id", "id 必须为正整数"));
    }
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let response = state
        .library_safety
        .delete_item(id, &request)
        .await
        .map_err(map_safety_error)?;
    let status = match response.blocked_reason.as_deref() {
        None => StatusCode::OK,
        Some(
            "downloader_unreachable" | "downloader_delete_failed" | "downloader_snapshot_too_large",
        ) => StatusCode::SERVICE_UNAVAILABLE,
        Some("local_delete_failed") => StatusCode::INTERNAL_SERVER_ERROR,
        Some(_) => StatusCode::CONFLICT,
    };
    Ok((status, Json(response)).into_response())
}

/// `GET /api/v1/library/health/orphans`（超管）：纯只读孤儿巡检。
pub(crate) async fn inspect_orphans(
    State(state): State<AppState>,
    _admin: Superuser,
) -> Result<Response, ApiError> {
    let response = state
        .library_safety
        .inspect_orphans()
        .await
        .map_err(map_safety_error)?;
    Ok(Json(response).into_response())
}

/// `POST /api/v1/library/health/orphans/clean`（超管）：显式手动清理失联条目/孤立种子。
pub(crate) async fn clean_orphans(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<CleanOrphansRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let response = state
        .library_safety
        .clean_orphans(&request)
        .await
        .map_err(map_safety_error)?;
    let status = match response.blocked_reason.as_deref() {
        None => StatusCode::OK,
        Some("pt_hr_guard_blocked") => StatusCode::CONFLICT,
        Some(_) => StatusCode::CONFLICT,
    };
    Ok((status, Json(response)).into_response())
}

fn map_safety_error(error: LibrarySafetyError) -> ApiError {
    match error {
        LibrarySafetyError::NotFound(message) => ApiError::not_found(message),
        LibrarySafetyError::InvalidInput { field, message } => field_error("body", field, message),
        LibrarySafetyError::Conflict { code, message } => ApiError::conflict(code, message),
        LibrarySafetyError::Unavailable { code, message } => {
            ApiError::service_unavailable(code, message)
        }
        LibrarySafetyError::Storage(error) => {
            tracing::error!(%error, "library safety storage operation failed");
            ApiError::internal(error)
        }
        LibrarySafetyError::Internal(error) => {
            tracing::error!(%error, "library safety internal error");
            ApiError::internal(error)
        }
    }
}
