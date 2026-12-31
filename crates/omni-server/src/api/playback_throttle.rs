//! 播放智能限速管理 API（全部端点仅允许启用超级管理员 Bearer / X-API-Key）。
//!
//! 响应仅包含脱敏配置、会话计数、限速/恢复状态与诊断码，绝不返回下载器
//! 地址、凭据或宿主机路径。

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use omni_engine::{
    PlaybackThrottleError, PlaybackThrottlePreflightEntry, PlaybackThrottleService,
    PlaybackThrottleStatus,
};
use omni_storage::{
    MAX_THROTTLE_DOWNLOADER_IDS, MAX_THROTTLE_KIB, PlaybackThrottleConfigPatch, StorageError,
};
use serde::Deserialize;
use serde_json::json;

use crate::api::validation::field_error;
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

const MIN_COOLDOWN_SECS: i64 = 5;
const MAX_COOLDOWN_SECS: i64 = 600;
const MIN_FLOOR_KIB: i64 = 1;

/// `PATCH /api/v1/system/playback-throttle` 请求体。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlaybackThrottlePatchRequest {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    total_upload_kib: Option<i64>,
    #[serde(default)]
    wan_safety_factor: Option<f64>,
    #[serde(default)]
    min_upload_floor_kib: Option<i64>,
    #[serde(default)]
    lan_download_limit_kib: Option<i64>,
    #[serde(default)]
    cooldown_secs: Option<i64>,
    #[serde(default)]
    downloader_ids: Option<Vec<i64>>,
}

/// `POST /api/v1/system/playback-throttle/preflight` 可选请求体。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlaybackThrottlePreflightRequest {
    #[serde(default)]
    downloader_ids: Option<Vec<i64>>,
}

/// `POST /api/v1/system/playback-throttle/restore` 可选空请求体（拒绝未知字段）。
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlaybackThrottleRestoreRequest {}

fn validate_kib(field: &'static str, value: i64, minimum: i64) -> Result<i64, ApiError> {
    if !(minimum..=MAX_THROTTLE_KIB).contains(&value) {
        return Err(field_error(
            "body",
            field,
            format!("{field} 必须在 {minimum} 到 {MAX_THROTTLE_KIB} 之间"),
        ));
    }
    Ok(value)
}

fn validate_safety_factor(value: f64) -> Result<f64, ApiError> {
    if !value.is_finite() || !(1.0..=3.0).contains(&value) {
        return Err(field_error(
            "body",
            "wan_safety_factor",
            "wan_safety_factor 必须在 1.0 到 3.0 之间",
        ));
    }
    Ok(value)
}

fn validate_cooldown(value: i64) -> Result<i64, ApiError> {
    if !(MIN_COOLDOWN_SECS..=MAX_COOLDOWN_SECS).contains(&value) {
        return Err(field_error(
            "body",
            "cooldown_secs",
            format!("cooldown_secs 必须在 {MIN_COOLDOWN_SECS} 到 {MAX_COOLDOWN_SECS} 之间"),
        ));
    }
    Ok(value)
}

fn validate_downloader_ids(ids: &[i64]) -> Result<Vec<i64>, ApiError> {
    if ids.len() > MAX_THROTTLE_DOWNLOADER_IDS {
        return Err(field_error(
            "body",
            "downloader_ids",
            format!("downloader_ids 不能超过 {MAX_THROTTLE_DOWNLOADER_IDS} 项"),
        ));
    }
    let mut normalized = Vec::with_capacity(ids.len());
    for id in ids {
        if *id <= 0 {
            return Err(field_error(
                "body",
                "downloader_ids",
                "downloader_ids 必须为正整数",
            ));
        }
        if !normalized.contains(id) {
            normalized.push(*id);
        }
    }
    Ok(normalized)
}

fn parse_optional_body<T: Default + for<'de> Deserialize<'de>>(
    body: &Bytes,
    field: &'static str,
) -> Result<T, ApiError> {
    if body.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice::<T>(body)
        .map_err(|_| field_error("body", field, "请求体不是合法 JSON 或包含未知字段"))
}

fn map_error(error: PlaybackThrottleError) -> ApiError {
    match error {
        PlaybackThrottleError::NotFound(message) => ApiError::not_found(message),
        PlaybackThrottleError::InvalidInput { field, message } => {
            field_error("body", field, message)
        }
        PlaybackThrottleError::Storage(StorageError::InvalidData(message)) => {
            let field = if message.starts_with("downloader_ids") {
                "downloader_ids"
            } else if message.starts_with("total_upload_kib") {
                "total_upload_kib"
            } else if message.starts_with("wan_safety_factor") {
                "wan_safety_factor"
            } else if message.starts_with("min_upload_floor_kib") {
                "min_upload_floor_kib"
            } else if message.starts_with("lan_download_limit_kib") {
                "lan_download_limit_kib"
            } else if message.starts_with("cooldown_secs") {
                "cooldown_secs"
            } else {
                "request"
            };
            field_error("body", field, message)
        }
        PlaybackThrottleError::Storage(other) => ApiError::internal(other),
        PlaybackThrottleError::Internal(_) => ApiError::internal("playback throttle error"),
    }
}

fn map_storage(error: StorageError) -> ApiError {
    match error {
        StorageError::InvalidData(message) => field_error("body", "request", message),
        other => ApiError::internal(other),
    }
}

fn service(state: &AppState) -> PlaybackThrottleService {
    state.playback_throttle.clone()
}

/// `GET /api/v1/system/playback-throttle`。
pub(crate) async fn get_playback_throttle(
    State(state): State<AppState>,
    _admin: Superuser,
) -> Result<Response, ApiError> {
    let status = service(&state).status().await.map_err(map_error)?;
    Ok(Json(status).into_response())
}

/// `PATCH /api/v1/system/playback-throttle`。
pub(crate) async fn patch_playback_throttle(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<PlaybackThrottlePatchRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload
        .map_err(|_| field_error("body", "request", "请求体不是合法 JSON 或包含未知字段"))?;
    let total_upload_kib = request
        .total_upload_kib
        .map(|value| validate_kib("total_upload_kib", value, 0))
        .transpose()?;
    let min_upload_floor_kib = request
        .min_upload_floor_kib
        .map(|value| validate_kib("min_upload_floor_kib", value, MIN_FLOOR_KIB))
        .transpose()?;
    let lan_download_limit_kib = request
        .lan_download_limit_kib
        .map(|value| validate_kib("lan_download_limit_kib", value, 0))
        .transpose()?;
    let wan_safety_factor = request
        .wan_safety_factor
        .map(validate_safety_factor)
        .transpose()?;
    let cooldown_secs = request.cooldown_secs.map(validate_cooldown).transpose()?;
    let current = service(&state).status().await.map_err(map_error)?.config;
    let merged_enabled = request.enabled.unwrap_or(current.enabled);
    let merged_total = total_upload_kib.unwrap_or(current.total_upload_kib);
    let merged_floor = min_upload_floor_kib.unwrap_or(current.min_upload_floor_kib);
    if merged_enabled && merged_total > 0 && merged_floor > merged_total {
        return Err(field_error(
            "body",
            "min_upload_floor_kib",
            "min_upload_floor_kib 必须不大于 total_upload_kib",
        ));
    }
    let downloader_ids = request
        .downloader_ids
        .as_deref()
        .map(validate_downloader_ids)
        .transpose()?;
    if let Some(ids) = &downloader_ids {
        for id in ids {
            let exists = state
                .downloaders
                .get_by_id(*id)
                .await
                .map_err(map_storage)?
                .is_some();
            if !exists {
                return Err(field_error(
                    "body",
                    "downloader_ids",
                    format!("downloader_ids 包含不存在的下载器 {id}"),
                ));
            }
        }
    }
    let patch = PlaybackThrottleConfigPatch {
        enabled: request.enabled,
        total_upload_kib,
        wan_safety_factor,
        min_upload_floor_kib,
        lan_download_limit_kib,
        cooldown_secs,
        downloader_ids,
    };
    let status = service(&state)
        .update_config(patch)
        .await
        .map_err(map_error)?;
    Ok(Json(status).into_response())
}

/// `POST /api/v1/system/playback-throttle/preflight`。
pub(crate) async fn preflight_playback_throttle(
    State(state): State<AppState>,
    _admin: Superuser,
    body: Bytes,
) -> Result<Response, ApiError> {
    let request: PlaybackThrottlePreflightRequest = parse_optional_body(&body, "request")?;
    if let Some(ids) = request.downloader_ids.as_deref() {
        validate_downloader_ids(ids)?;
    }
    let entries: Vec<PlaybackThrottlePreflightEntry> = service(&state)
        .preflight(request.downloader_ids)
        .await
        .map_err(map_error)?;
    Ok(Json(json!({ "downloaders": entries })).into_response())
}

/// `POST /api/v1/system/playback-throttle/restore`。
pub(crate) async fn restore_playback_throttle(
    State(state): State<AppState>,
    _admin: Superuser,
    body: Bytes,
) -> Result<Response, ApiError> {
    let _request: PlaybackThrottleRestoreRequest = parse_optional_body(&body, "request")?;
    service(&state).restore_all().await.map_err(map_error)?;
    let status: PlaybackThrottleStatus = service(&state).status().await.map_err(map_error)?;
    Ok(Json(status).into_response())
}
