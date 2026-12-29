//! 通知渠道管理 API（`/api/v1/notifications/*`，全部超管）。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use omni_core::Page;
use omni_plugin::{
    NotificationDispatcher, config_has_secret, redact_config, validate_channel_config,
};
use omni_storage::{
    NewNotificationChannel, NotificationChannelPatch, NotificationChannelRecord, NotificationKind,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::validation::{
    EmptyQuery, PageQuery, body_rejection, field_error, paginate, parse_pagination, path_rejection,
    query_rejection,
};
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NotificationCreateRequest {
    name: String,
    kind: NotificationKind,
    #[serde(alias = "config_json")]
    config: Value,
    #[serde(default, alias = "events_json")]
    events: Vec<String>,
    #[serde(default = "default_true")]
    enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NotificationPatchRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    kind: Option<NotificationKind>,
    #[serde(default, alias = "config_json")]
    config: Option<Value>,
    #[serde(default, alias = "events_json")]
    events: Option<Vec<String>>,
    #[serde(default)]
    enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct NotificationView {
    id: i64,
    name: String,
    kind: NotificationKind,
    config: Value,
    config_keys: Vec<String>,
    has_secret: bool,
    events: Vec<String>,
    enabled: bool,
    created_at: i64,
    updated_at: i64,
}

fn notification_view(record: &NotificationChannelRecord) -> NotificationView {
    let mut config_keys: Vec<String> = record
        .config
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    config_keys.sort();
    NotificationView {
        id: record.id,
        name: record.name.clone(),
        kind: record.kind,
        config: redact_config(&record.config),
        config_keys,
        has_secret: config_has_secret(&record.config),
        events: record.events.clone(),
        enabled: record.enabled,
        created_at: record.created_at,
        updated_at: record.updated_at,
    }
}

fn map_storage(error: omni_storage::StorageError) -> ApiError {
    match error {
        omni_storage::StorageError::Conflict(message) => {
            ApiError::conflict("notification_conflict", message)
        }
        omni_storage::StorageError::InvalidData(message) => field_error("body", "input", message),
        other => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            other.to_string(),
        ),
    }
}

/// `GET /api/v1/notifications`（1-based 分页）。
pub(crate) async fn list_notifications(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page<NotificationView>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let records = state.notifications.list_all().await.map_err(map_storage)?;
    let views: Vec<NotificationView> = records.iter().map(notification_view).collect();
    Ok(Json(paginate(&views, page, page_size)))
}

/// `POST /api/v1/notifications`（201 Created）。
pub(crate) async fn create_notification(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<NotificationCreateRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<NotificationView>), ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    validate_channel_config(request.kind, &request.config)
        .map_err(|message| field_error("body", "config", message))?;
    let record = state
        .notifications
        .create(&NewNotificationChannel {
            name: request.name,
            kind: request.kind,
            config: request.config,
            events: request.events,
            enabled: request.enabled,
        })
        .await
        .map_err(map_storage)?;
    Ok((StatusCode::CREATED, Json(notification_view(&record))))
}

/// `GET /api/v1/notifications/{id}`。
pub(crate) async fn get_notification(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<NotificationView>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = state
        .notifications
        .get_by_id(id)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("通知渠道不存在"))?;
    Ok(Json(notification_view(&record)))
}

/// `PATCH /api/v1/notifications/{id}`。
pub(crate) async fn patch_notification(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
    payload: Result<Json<NotificationPatchRequest>, JsonRejection>,
) -> Result<Json<NotificationView>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let current = state
        .notifications
        .get_by_id(id)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("通知渠道不存在"))?;
    let effective_kind = request.kind.unwrap_or(current.kind);
    let effective_config = request.config.as_ref().unwrap_or(&current.config);
    validate_channel_config(effective_kind, effective_config)
        .map_err(|message| field_error("body", "config", message))?;
    let record = state
        .notifications
        .update(
            id,
            &NotificationChannelPatch {
                name: request.name,
                kind: request.kind,
                config: request.config,
                events: request.events,
                enabled: request.enabled,
            },
        )
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("通知渠道不存在"))?;
    Ok(Json(notification_view(&record)))
}

/// `DELETE /api/v1/notifications/{id}`（204）。
pub(crate) async fn delete_notification(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<StatusCode, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let deleted = state.notifications.delete(id).await.map_err(map_storage)?;
    if !deleted {
        return Err(ApiError::not_found("通知渠道不存在"));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/notifications/{id}/test`。
pub(crate) async fn test_notification(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = state
        .notifications
        .get_by_id(id)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("通知渠道不存在"))?;
    let dispatcher = NotificationDispatcher::new(state.plugin_context.clone());
    match dispatcher.send_test(&record).await {
        Ok(()) => Ok(Json(
            serde_json::json!({"ok": true, "message": "test notification delivered"}),
        )),
        Err(message) => Ok(Json(serde_json::json!({"ok": false, "message": message}))),
    }
}
