use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_core::Event;
use omni_storage::{is_sensitive_setting_key, validate_setting_key};
use serde_json::{Value, json};

use crate::api::validation::{EmptyQuery, body_rejection, field_error, path_rejection};
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::{AppState, get_setting_cached, invalidate_setting_cache};

const MAX_CONFIG_VALUE_BYTES: usize = 64 * 1024;
const MAX_SECRET_BYTES: usize = 4096;
const MAX_API_TOKEN_CHARS: usize = 256;
const MIN_API_TOKEN_CHARS: usize = 16;
const REDACTED: &str = "[REDACTED]";

/// `GET /api/v1/system/info`：公开非敏感实例信息。
pub(crate) async fn info(
    State(state): State<AppState>,
    _query: EmptyQuery,
) -> Result<Json<Value>, ApiError> {
    let initialized = state.users.has_users().await.map_err(ApiError::internal)?;
    Ok(Json(json!({
        "name": "OmniPilot",
        "version": env!("CARGO_PKG_VERSION"),
        "initialized": initialized,
    })))
}

pub(crate) async fn get_setting(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<Value>, ApiError> {
    let Path(key) = path.map_err(|_| path_rejection())?;
    validate_config_key(&key)?;
    let value = get_setting_cached(&state, &key)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("设置不存在"))?;
    let sensitive = is_sensitive_setting_key(&key);
    let configured = !value.is_null();
    let rendered = if sensitive {
        if configured {
            Value::String(REDACTED.to_owned())
        } else {
            Value::Null
        }
    } else {
        value
    };
    Ok(Json(json!({
        "key": key,
        "value": rendered,
        "sensitive": sensitive,
        "configured": configured,
    })))
}

/// `PUT /api/v1/system/settings/{key}`：写入 JSON 值，敏感键透明加密落盘，返回 204。
pub(crate) async fn put_setting(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
    payload: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Path(key) = path.map_err(|_| path_rejection())?;
    validate_config_key(&key)?;
    let Json(value) = payload.map_err(|_| body_rejection())?;
    validate_setting_value(&state, &key, &value)?;

    let _guard = if crate::scraper_config::is_scraper_setting(&key) {
        Some(state.scraper_config_lock.lock().await)
    } else {
        None
    };
    state
        .system_settings
        .set(&key, &value)
        .await
        .map_err(ApiError::internal)?;
    invalidate_setting_cache(&state, &key).await;
    if crate::scraper_config::is_scraper_setting(&key) {
        crate::scraper_config::reload_scraper_config(&state).await;
    }
    if key.starts_with("music.") {
        state
            .refresh_music_service()
            .await
            .map_err(|error| field_error("body", "value", error.to_string()))?;
    }
    state.events.publish(Event::settings_updated(key));
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `DELETE /api/v1/system/settings/{key}`：幂等删除并返回 204。
pub(crate) async fn delete_setting(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(key) = path.map_err(|_| path_rejection())?;
    validate_config_key(&key)?;
    let _guard = if crate::scraper_config::is_scraper_setting(&key) {
        Some(state.scraper_config_lock.lock().await)
    } else {
        None
    };
    let removed = state
        .system_settings
        .delete(&key)
        .await
        .map_err(ApiError::internal)?;
    if removed {
        invalidate_setting_cache(&state, &key).await;
        if crate::scraper_config::is_scraper_setting(&key) {
            crate::scraper_config::reload_scraper_config(&state).await;
        }
        if key.starts_with("music.") {
            state
                .refresh_music_service()
                .await
                .map_err(|error| field_error("body", "value", error.to_string()))?;
        }
        state.events.publish(Event::settings_updated(key));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn validate_config_key(key: &str) -> Result<(), ApiError> {
    validate_setting_key(key).map_err(|message| field_error("path", "key", message))
}

fn validate_setting_value(state: &AppState, key: &str, value: &Value) -> Result<(), ApiError> {
    let encoded = serde_json::to_vec(value).map_err(ApiError::internal)?;
    if encoded.len() > MAX_CONFIG_VALUE_BYTES {
        return Err(field_error("body", "value", "设置值不能超过 65536 字节"));
    }
    if is_sensitive_setting_key(key) {
        match value {
            Value::Null => return Ok(()),
            Value::String(text) => {
                if text.len() > MAX_SECRET_BYTES {
                    return Err(field_error("body", "value", "凭据长度不能超过 4096 字节"));
                }
                if text.chars().any(char::is_control) {
                    return Err(field_error("body", "value", "凭据不能包含控制字符"));
                }
                if key == "auth.api_token" {
                    let length = text.chars().count();
                    if !(MIN_API_TOKEN_CHARS..=MAX_API_TOKEN_CHARS).contains(&length) {
                        return Err(field_error(
                            "body",
                            "value",
                            "auth.api_token 长度须为 16 至 256 个字符",
                        ));
                    }
                }
            }
            _ => {
                return Err(field_error("body", "value", "敏感设置必须为字符串或 null"));
            }
        }
    }
    if matches!(
        key,
        "music.musicbrainz_base_url" | "music.theaudiodb_base_url"
    ) {
        match value {
            Value::Null => {}
            Value::String(raw) => {
                omni_music::validate_music_base_url(
                    raw.trim(),
                    state.music.allow_private_network(),
                )
                .map_err(|_| {
                    field_error("body", "value", "音乐刮削 base URL 必须为公网 http(s) 地址")
                })?;
            }
            _ => {
                return Err(field_error(
                    "body",
                    "value",
                    "音乐刮削 base URL 必须为字符串或 null",
                ));
            }
        }
    }
    crate::scraper_config::validate_scraper_setting(key, value)
        .map_err(|message| field_error("body", "value", message))?;
    if key == "cookiecloud.host" {
        match value {
            Value::Null => {}
            Value::String(raw) => {
                if raw.trim().is_empty() || raw.len() > 2048 {
                    return Err(field_error(
                        "body",
                        "value",
                        "cookiecloud.host 必须为有效 URL",
                    ));
                }
                omni_clients::validate_site_url(raw.trim())
                    .map_err(|_| field_error("body", "value", "cookiecloud.host 必须为有效 URL"))?;
            }
            _ => {
                return Err(field_error(
                    "body",
                    "value",
                    "cookiecloud.host 必须为字符串或 null",
                ));
            }
        }
    }
    if key == "cookiecloud.blacklist" {
        match value {
            Value::Null | Value::String(_) | Value::Array(_) => {}
            _ => {
                return Err(field_error(
                    "body",
                    "value",
                    "cookiecloud.blacklist 必须为字符串、数组或 null",
                ));
            }
        }
    }
    Ok(())
}
