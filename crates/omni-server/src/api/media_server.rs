//! 媒体服务器管理 API（`/api/v1/media-servers/*`）。

use std::time::Instant;

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_clients::{MediaServerClient, validate_base_url};
use omni_core::Page;
use omni_storage::{MediaServerKind, MediaServerPatch, NewMediaServer, StorageError};
use serde::{Deserialize, Serialize};

use crate::api::validation::{
    EmptyQuery, PageQuery, body_rejection, deserialize_double_option, field_error,
    parse_pagination, path_rejection, query_rejection,
};
use crate::auth::{AuthUser, Superuser};
use crate::error::ApiError;
use crate::state::AppState;

const MAX_NAME_CHARS: usize = 128;
const MAX_URL_BYTES: usize = 2_048;
const MAX_API_KEY_BYTES: usize = 1_024;
const REDACTED_API_KEY: &str = "[REDACTED";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MediaServerCreateRequest {
    name: String,
    kind: MediaServerKind,
    base_url: String,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    is_active: Option<bool>,
    #[serde(default)]
    timeout_secs: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MediaServerPatchRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    kind: Option<MediaServerKind>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    api_key: Option<Option<String>>,
    #[serde(default)]
    is_active: Option<bool>,
    #[serde(default)]
    timeout_secs: Option<i64>,
}

/// 连接测试结果。
#[derive(Debug, Clone, Serialize)]
pub(crate) struct MediaServerTestResult {
    pub ok: bool,
    pub kind: MediaServerKind,
    pub server_name: Option<String>,
    pub version: Option<String>,
    pub elapsed_ms: u64,
    pub message: String,
}

fn validate_name(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(field_error(
            "body",
            "name",
            format!("name 长度须为 1 至 {MAX_NAME_CHARS} 个字符"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error("body", "name", "name 不能包含控制字符"));
    }
    Ok(trimmed.to_owned())
}

fn validate_url(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return Err(field_error(
            "body",
            "base_url",
            format!("base_url 长度须为 1 至 {MAX_URL_BYTES} 字节"),
        ));
    }
    validate_base_url(trimmed).map_err(|_| {
        field_error(
            "body",
            "base_url",
            "base_url 必须是不含 userinfo/query/fragment/控制字符的绝对 http(s) 地址",
        )
    })?;
    Ok(trimmed.to_owned())
}

fn validate_key_value(raw: &str) -> Result<String, ApiError> {
    if raw.len() > MAX_API_KEY_BYTES {
        return Err(field_error(
            "body",
            "api_key",
            format!("api_key 不能超过 {MAX_API_KEY_BYTES} 字节"),
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err(field_error("body", "api_key", "api_key 不能包含控制字符"));
    }
    if raw.trim().is_empty() {
        return Ok(String::new());
    }
    Ok(raw.to_owned())
}

fn validate_timeout(value: i64) -> Result<i64, ApiError> {
    if !(1..=120).contains(&value) {
        return Err(field_error(
            "body",
            "timeout_secs",
            "timeout_secs 必须在 1 到 120 之间",
        ));
    }
    Ok(value)
}

fn map_storage(error: StorageError) -> ApiError {
    match error {
        StorageError::Conflict(message) => ApiError::conflict("conflict", message),
        StorageError::InvalidData(message) => field_error("body", "request", message),
        other => ApiError::internal(other),
    }
}

fn client_error_message(error: &omni_clients::ClientError) -> String {
    let raw = error.to_string();
    raw.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(256)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// `GET /api/v1/media-servers`：超管返回脱敏完整分页记录，普通用户返回活跃选项。
pub(crate) async fn list_media_servers(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    if auth.user.is_superuser {
        let (items, total) = state
            .media_servers
            .list_page(page, page_size)
            .await
            .map_err(map_storage)?;
        Ok(Json(Page::new(items, total, page, page_size)).into_response())
    } else {
        let (items, total) = state
            .media_servers
            .list_active_options_page(page, page_size)
            .await
            .map_err(map_storage)?;
        Ok(Json(Page::new(items, total, page, page_size)).into_response())
    }
}

/// `POST /api/v1/media-servers`（超管）。
pub(crate) async fn create_media_server(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<MediaServerCreateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = validate_name(&request.name)?;
    let base_url = validate_url(&request.base_url)?;
    let api_key = match request.api_key.as_deref() {
        Some(raw) => {
            let value = validate_key_value(raw)?;
            if value.is_empty() { None } else { Some(value) }
        }
        None => None,
    };
    let timeout_secs = validate_timeout(request.timeout_secs.unwrap_or(15))?;
    let created = state
        .media_servers
        .create(&NewMediaServer {
            name,
            kind: request.kind,
            base_url,
            api_key,
            is_active: request.is_active.unwrap_or(true),
            timeout_secs,
        })
        .await
        .map_err(map_storage)?;
    Ok((StatusCode::CREATED, Json(created)).into_response())
}

/// `GET /api/v1/media-servers/{id}`（超管）。
pub(crate) async fn get_media_server(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = state
        .media_servers
        .get_by_id(id)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("媒体服务器不存在"))?;
    Ok(Json(record).into_response())
}

/// `PATCH /api/v1/media-servers/{id}`（超管）；成功后立即驱逐旧熔断/并发状态。
pub(crate) async fn patch_media_server(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    payload: Result<Json<MediaServerPatchRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let api_key = match request.api_key {
        None => None,
        Some(None) => Some(None),
        Some(Some(value)) if value == REDACTED_API_KEY => Some(Some(REDACTED_API_KEY.to_owned())),
        Some(Some(value)) => {
            let value = validate_key_value(&value)?;
            if value.is_empty() {
                Some(None)
            } else {
                Some(Some(value))
            }
        }
    };
    let patch = MediaServerPatch {
        name: request.name.as_deref().map(validate_name).transpose()?,
        kind: request.kind,
        base_url: request.base_url.as_deref().map(validate_url).transpose()?,
        api_key,
        is_active: request.is_active,
        timeout_secs: request.timeout_secs.map(validate_timeout).transpose()?,
    };
    let updated = state
        .media_servers
        .update(id, &patch)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("媒体服务器不存在"))?;
    state.http.evict_media_server(id);
    Ok(Json(updated).into_response())
}

/// `DELETE /api/v1/media-servers/{id}`（超管）。
pub(crate) async fn delete_media_server(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let deleted = state.media_servers.delete(id).await.map_err(map_storage)?;
    state.http.evict_media_server(id);
    if !deleted {
        return Err(ApiError::not_found("媒体服务器不存在"));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/media-servers/{id}/test`（超管）。
pub(crate) async fn test_media_server(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = state
        .media_servers
        .get_by_id(id)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("媒体服务器不存在"))?;
    let started = Instant::now();
    let result = match MediaServerClient::from_record(state.http.clone(), &record) {
        Ok(client) => match client.test_connection().await {
            Ok(identity) => MediaServerTestResult {
                ok: true,
                kind: record.kind,
                server_name: Some(identity.name),
                version: identity.version,
                elapsed_ms: elapsed_ms(started),
                message: "connection ok".to_owned(),
            },
            Err(error) => MediaServerTestResult {
                ok: false,
                kind: record.kind,
                server_name: None,
                version: None,
                elapsed_ms: elapsed_ms(started),
                message: client_error_message(&error),
            },
        },
        Err(error) => MediaServerTestResult {
            ok: false,
            kind: record.kind,
            server_name: None,
            version: None,
            elapsed_ms: elapsed_ms(started),
            message: client_error_message(&error),
        },
    };
    Ok(Json(result).into_response())
}

/// `POST /api/v1/media-servers/{id}/refresh`（超管）。
pub(crate) async fn refresh_media_server(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = state
        .media_servers
        .get_by_id(id)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("媒体服务器不存在"))?;
    let client = MediaServerClient::from_record(state.http.clone(), &record).map_err(|error| {
        ApiError::bad_gateway("media_server_error", client_error_message(&error))
    })?;
    client.refresh_library().await.map_err(|error| {
        ApiError::bad_gateway("media_server_error", client_error_message(&error))
    })?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
