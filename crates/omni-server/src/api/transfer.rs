//! 转移记录与手动转移 API（`/api/v1/transfers/*`）。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use omni_core::Page;
use omni_engine::TransferError;
use omni_storage::{StorageError, TransferRecord, TransferStatus};
use serde::Deserialize;

use crate::api::validation::{
    EmptyQuery, body_rejection, field_error, parse_pagination, path_rejection, query_rejection,
};
use crate::auth::{AuthUser, Superuser};
use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TransferListQuery {
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TransferRunRequest {
    watch_directory_id: i64,
    source_path: String,
}

fn map_transfer_error(error: TransferError) -> ApiError {
    match error {
        TransferError::NotFound(message) => ApiError::not_found(message),
        TransferError::InvalidInput { field, message } => field_error("body", field, message),
        TransferError::Conflict(message) => ApiError::conflict("conflict", message),
        TransferError::Storage(StorageError::InvalidData(message)) => {
            field_error("body", "request", message)
        }
        TransferError::Storage(other) => ApiError::internal(other),
        TransferError::Internal(_) => ApiError::internal("transfer error"),
    }
}

/// `GET /api/v1/transfers`：超管全量，普通用户仅自己的记录；支持 `status` 过滤。
pub(crate) async fn list_transfers(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<TransferListQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let status = match query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        Some(raw) => Some(raw.parse::<TransferStatus>().map_err(|_| {
            field_error(
                "query",
                "status",
                "status 必须为 pending/completed/skipped/failed/rolled_back",
            )
        })?),
        None => None,
    };
    let user_filter = if auth.user.is_superuser {
        None
    } else {
        Some(auth.user.id)
    };
    let (items, total) = state
        .transfer_records
        .list_page(user_filter, status, page, page_size)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Page::new(items, total, page, page_size)).into_response())
}

/// `POST /api/v1/transfers/run`（超管）：执行单文件转移并返回记录。
pub(crate) async fn run_transfer(
    State(state): State<AppState>,
    admin: Superuser,
    payload: Result<Json<TransferRunRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    if request.watch_directory_id <= 0 {
        return Err(field_error(
            "body",
            "watch_directory_id",
            "watch_directory_id 必须为正整数",
        ));
    }
    let record: TransferRecord = state
        .transfers
        .transfer_file(
            request.watch_directory_id,
            &request.source_path,
            Some(admin.user.id),
        )
        .await
        .map_err(map_transfer_error)?;
    Ok(Json(record).into_response())
}

/// `POST /api/v1/transfers/{id}/rollback`（超管）。
pub(crate) async fn rollback_transfer(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = state
        .transfers
        .rollback_transfer(id)
        .await
        .map_err(map_transfer_error)?;
    Ok(Json(record).into_response())
}
