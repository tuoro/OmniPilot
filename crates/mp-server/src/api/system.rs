use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use mp_core::{ApiResponse, Event};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub(crate) struct GlobalQuery {
    token: Option<String>,
}

pub(crate) async fn global(
    query: Result<Query<GlobalQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Value>>, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::forbidden("Forbidden"))?;
    if query.token.as_deref() != Some("moviepilot") {
        return Err(ApiError::forbidden("Forbidden"));
    }
    let version = env!("CARGO_PKG_VERSION");
    let data = json!({
        "BANGUMI_PROXY_ENABLE": false,
        "BANGUMI_IMAGE_DOMAIN": "",
        "FANART_IMAGE_DOMAIN": "",
        "TMDB_IMAGE_DOMAIN": "",
        "GLOBAL_IMAGE_CACHE": false,
        "WALLPAPER_ROTATION_INTERVAL": 0,
        "FRONTEND_VERSION": version,
        "BACKEND_VERSION": version,
    });
    Ok(Json(ApiResponse::ok(data)))
}

pub(crate) async fn get_setting(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ApiResponse<Value>>, ApiError> {
    let Path(key) = path.map_err(|_| ApiError::unprocessable("配置键不合法"))?;
    let value = state
        .system_config
        .get(&key)
        .await
        .map_err(ApiError::internal)?
        .unwrap_or(Value::Null);
    Ok(Json(ApiResponse::ok(json!({ "value": value }))))
}

pub(crate) async fn set_setting(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Path(key) = path.map_err(|_| ApiError::unprocessable("配置键不合法"))?;
    let Json(value) = payload.map_err(|_| ApiError::unprocessable("请求参数不正确"))?;
    state
        .system_config
        .set(&key, &value)
        .await
        .map_err(ApiError::internal)?;
    let _ = state.events.publish(Event::config_changed(key, value));
    Ok(Json(ApiResponse::success()))
}
