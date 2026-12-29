//! 外部 Webhook 管理 API（`/api/v1/webhooks/*`，全部超管）。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use omni_clients::validate_external_url_text;
use omni_core::Page;
use omni_plugin::{WebhookDispatcher, redact_url};
use omni_storage::{NewWebhook, WebhookPatch, WebhookRecord};
use serde::{Deserialize, Serialize};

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

fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

fn default_timeout() -> i64 {
    10
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WebhookCreateRequest {
    name: String,
    url: String,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default, alias = "events_json")]
    events: Vec<String>,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_timeout")]
    timeout_secs: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WebhookPatchRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    secret: Option<Option<String>>,
    #[serde(default, alias = "events_json")]
    events: Option<Vec<String>>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    timeout_secs: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct WebhookView {
    id: i64,
    name: String,
    url: String,
    has_secret: bool,
    events: Vec<String>,
    enabled: bool,
    timeout_secs: i64,
    created_at: i64,
    updated_at: i64,
}

fn webhook_view(record: &WebhookRecord) -> WebhookView {
    WebhookView {
        id: record.id,
        name: record.name.clone(),
        url: redact_url(&record.url),
        has_secret: record
            .secret
            .as_deref()
            .is_some_and(|secret| !secret.is_empty()),
        events: record.events.clone(),
        enabled: record.enabled,
        timeout_secs: record.timeout_secs,
        created_at: record.created_at,
        updated_at: record.updated_at,
    }
}

fn map_storage(error: omni_storage::StorageError) -> ApiError {
    match error {
        omni_storage::StorageError::Conflict(message) => {
            ApiError::conflict("webhook_conflict", message)
        }
        omni_storage::StorageError::InvalidData(message) => field_error("body", "input", message),
        other => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            other.to_string(),
        ),
    }
}

fn validate_webhook_url_input(raw: &str) -> Result<(), ApiError> {
    validate_external_url_text(raw)
        .map_err(|error| field_error("body", "url", error.to_string()))?;
    Ok(())
}

async fn sync_webhook_runtime(state: &AppState) -> Result<(), ApiError> {
    state
        .module_runtime
        .sync_webhook_listener()
        .await
        .map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime_error",
                error.to_string(),
            )
        })
}

/// `GET /api/v1/webhooks`（1-based 分页）。
pub(crate) async fn list_webhooks(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page<WebhookView>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let records = state.webhooks.list_all().await.map_err(map_storage)?;
    let views: Vec<WebhookView> = records.iter().map(webhook_view).collect();
    Ok(Json(paginate(&views, page, page_size)))
}

/// `POST /api/v1/webhooks`（201 Created）。
pub(crate) async fn create_webhook(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<WebhookCreateRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<WebhookView>), ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    validate_webhook_url_input(&request.url)?;
    let record = state
        .webhooks
        .create(&NewWebhook {
            name: request.name,
            url: request.url,
            secret: request.secret,
            events: request.events,
            enabled: request.enabled,
            timeout_secs: request.timeout_secs,
        })
        .await
        .map_err(map_storage)?;
    sync_webhook_runtime(&state).await?;
    Ok((StatusCode::CREATED, Json(webhook_view(&record))))
}

/// `GET /api/v1/webhooks/{id}`。
pub(crate) async fn get_webhook(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<WebhookView>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = state
        .webhooks
        .get_by_id(id)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("Webhook 不存在"))?;
    Ok(Json(webhook_view(&record)))
}

/// `PATCH /api/v1/webhooks/{id}`。
pub(crate) async fn patch_webhook(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
    payload: Result<Json<WebhookPatchRequest>, JsonRejection>,
) -> Result<Json<WebhookView>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    if let Some(url) = request.url.as_deref() {
        validate_webhook_url_input(url)?;
    }
    let record = state
        .webhooks
        .update(
            id,
            &WebhookPatch {
                name: request.name,
                url: request.url,
                secret: request.secret,
                events: request.events,
                enabled: request.enabled,
                timeout_secs: request.timeout_secs,
            },
        )
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("Webhook 不存在"))?;
    sync_webhook_runtime(&state).await?;
    Ok(Json(webhook_view(&record)))
}

/// `DELETE /api/v1/webhooks/{id}`（204）。
pub(crate) async fn delete_webhook(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<StatusCode, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let deleted = state.webhooks.delete(id).await.map_err(map_storage)?;
    if !deleted {
        return Err(ApiError::not_found("Webhook 不存在"));
    }
    sync_webhook_runtime(&state).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/webhooks/{id}/test`。
pub(crate) async fn test_webhook(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<omni_plugin::WebhookDeliveryResult>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = state
        .webhooks
        .get_by_id(id)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("Webhook 不存在"))?;
    let dispatcher = WebhookDispatcher::new(state.plugin_context.clone());
    Ok(Json(dispatcher.send_test(&record).await))
}
