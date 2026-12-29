//! 内置模块管理 API（`/api/v1/modules/*`，全部超管）。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use omni_core::Page;
use omni_plugin::{ModuleRunOutcome, config_has_secret, redact_config};
use omni_storage::{BuiltinModulePatch, BuiltinModuleRecord, is_builtin_module_id};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::validation::{
    EmptyQuery, PageQuery, body_rejection, field_error, paginate, parse_pagination, path_rejection,
    query_rejection,
};
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModulePatchRequest {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default, alias = "config_json")]
    config: Option<Value>,
    #[serde(default)]
    interval_secs: Option<i64>,
}

/// 模块脱敏视图（绝不输出明文凭据）。
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ModuleView {
    id: String,
    enabled: bool,
    config: Value,
    config_keys: Vec<String>,
    has_config: bool,
    has_secret: bool,
    interval_secs: i64,
    last_run_at: Option<i64>,
    last_status: Option<String>,
    last_summary: Option<String>,
    updated_at: i64,
}

fn module_view(record: &BuiltinModuleRecord) -> ModuleView {
    let mut config_keys: Vec<String> = record
        .config
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    config_keys.sort();
    let config = redact_config(&record.config);
    ModuleView {
        id: record.id.clone(),
        enabled: record.enabled,
        has_config: !record.config.is_null(),
        has_secret: config_has_secret(&record.config),
        config,
        config_keys,
        interval_secs: record.interval_secs,
        last_run_at: record.last_run_at,
        last_status: record.last_status.clone(),
        last_summary: record.last_summary.clone(),
        updated_at: record.updated_at,
    }
}

fn map_module_error(error: omni_storage::StorageError) -> ApiError {
    match error {
        omni_storage::StorageError::InvalidData(message) => field_error("body", "config", message),
        other => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            other.to_string(),
        ),
    }
}

fn ensure_module(id: &str) -> Result<(), ApiError> {
    if is_builtin_module_id(id) {
        Ok(())
    } else {
        Err(ApiError::not_found("内置模块不存在"))
    }
}

/// `GET /api/v1/modules`。
pub(crate) async fn list_modules(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page<ModuleView>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let records = state.modules.list_all().await.map_err(map_module_error)?;
    let views: Vec<ModuleView> = records.iter().map(module_view).collect();
    Ok(Json(paginate(&views, page, page_size)))
}

/// `GET /api/v1/modules/{id}`。
pub(crate) async fn get_module(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<ModuleView>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    ensure_module(&id)?;
    let record = state
        .modules
        .get_by_id(&id)
        .await
        .map_err(map_module_error)?
        .ok_or_else(|| ApiError::not_found("内置模块不存在"))?;
    Ok(Json(module_view(&record)))
}

/// `PATCH /api/v1/modules/{id}`。
pub(crate) async fn patch_module(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
    payload: Result<Json<ModulePatchRequest>, JsonRejection>,
) -> Result<Json<ModuleView>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    ensure_module(&id)?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    if let Some(config) = &request.config {
        if !config.is_null() && !config.is_object() {
            return Err(field_error(
                "body",
                "config",
                "config 必须为 JSON 对象或 null",
            ));
        }
    }
    let patch = BuiltinModulePatch {
        enabled: request.enabled,
        config: request.config,
        interval_secs: request.interval_secs,
    };
    let record = state
        .modules
        .update(&id, &patch)
        .await
        .map_err(map_module_error)?
        .ok_or_else(|| ApiError::not_found("内置模块不存在"))?;
    state.module_runtime.reload().await.map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "runtime_error",
            error.to_string(),
        )
    })?;
    Ok(Json(module_view(&record)))
}

#[derive(Debug, Serialize)]
pub(crate) struct ModuleRunResponse {
    #[serde(flatten)]
    outcome: ModuleRunOutcome,
    module: ModuleView,
}

/// `POST /api/v1/modules/{id}/run`（立即执行一次，无论是否启用）。
pub(crate) async fn run_module(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<ModuleRunResponse>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    ensure_module(&id)?;
    let outcome = state
        .module_runtime
        .run_now(&id)
        .await
        .map_err(|error| match error {
            omni_plugin::PluginError::InvalidInput(message) => ApiError::not_found(message),
            omni_plugin::PluginError::Busy(message) => {
                ApiError::conflict("module_busy", format!("模块正在运行：{message}"))
            }
            other => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "module_error",
                other.to_string(),
            ),
        })?;
    let record = state
        .modules
        .get_by_id(&id)
        .await
        .map_err(map_module_error)?
        .ok_or_else(|| ApiError::not_found("内置模块不存在"))?;
    Ok(Json(ModuleRunResponse {
        outcome,
        module: module_view(&record),
    }))
}
