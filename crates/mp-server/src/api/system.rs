use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use mp_core::{ApiResponse, Event};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::{AppState, get_config_cached, invalidate_config_cache};

const MAX_CONFIG_KEY_BYTES: usize = 128;
const MAX_CONFIG_VALUE_BYTES: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
pub(crate) struct GlobalQuery {
    token: Option<String>,
}

pub(crate) async fn global(
    State(state): State<AppState>,
    query: Result<Query<GlobalQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Value>>, ApiError> {
    let Query(query) = query
        .map_err(|_| ApiError::validation(vec![json!("query")], "请求参数不正确", "value_error"))?;
    if query.token.as_deref() != Some("moviepilot") {
        return Err(ApiError::forbidden("Forbidden"));
    }
    let version = env!("CARGO_PKG_VERSION");
    let defaults = [
        ("BANGUMI_PROXY_ENABLE", json!(false)),
        ("BANGUMI_IMAGE_DOMAIN", json!("")),
        ("FANART_IMAGE_DOMAIN", json!("")),
        ("TMDB_IMAGE_DOMAIN", json!("image.tmdb.org")),
        ("GLOBAL_IMAGE_CACHE", json!(false)),
        ("WALLPAPER_ROTATION_INTERVAL", json!(60)),
    ];
    let mut data = serde_json::Map::new();
    for (key, default) in defaults {
        let value = get_config_cached(&state, key)
            .await
            .map_err(ApiError::internal)?
            .unwrap_or(default);
        data.insert(key.to_owned(), value);
    }
    data.insert("FRONTEND_VERSION".to_owned(), json!(version));
    data.insert("BACKEND_VERSION".to_owned(), json!(version));
    Ok(Json(ApiResponse::ok(Value::Object(data))))
}

pub(crate) async fn get_setting(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ApiResponse<Value>>, ApiError> {
    let Path(key) = path.map_err(|_| path_rejection())?;
    validate_config_key(&key)?;
    let value = get_config_cached(&state, &key)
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
    let Path(key) = path.map_err(|_| path_rejection())?;
    validate_config_key(&key)?;
    let Json(value) = payload
        .map_err(|_| ApiError::validation(vec![json!("body")], "请求参数不正确", "value_error"))?;
    let serialized = serde_json::to_vec(&value).map_err(ApiError::internal)?;
    if serialized.len() > MAX_CONFIG_VALUE_BYTES {
        return Err(ApiError::validation(
            vec![json!("body")],
            "配置值大小不能超过64KB",
            "value_error",
        ));
    }
    let stored = if key == "API_TOKEN" {
        let Value::String(token) = &value else {
            return Err(ApiError::validation(
                vec![json!("body")],
                "API_TOKEN 必须为字符串",
                "value_error",
            ));
        };
        let trimmed = token.trim();
        let length = trimmed.chars().count();
        if !(16..=256).contains(&length) {
            return Err(ApiError::validation(
                vec![json!("body")],
                "API_TOKEN 长度须为16至256位",
                "value_error",
            ));
        }
        Value::String(trimmed.to_owned())
    } else {
        value
    };
    let scraper_setting = crate::scraper_config::is_scraper_setting(&key);
    if scraper_setting {
        if let Err(message) = crate::scraper_config::validate_scraper_setting(&key, &stored) {
            return Err(ApiError::validation(
                vec![json!("body"), json!(key)],
                message,
                "value_error",
            ));
        }
    }

    if scraper_setting {
        let _guard = state.scraper_config_lock.lock().await;
        state
            .system_config
            .set(&key, &stored)
            .await
            .map_err(ApiError::internal)?;
        invalidate_config_cache(&state, &key).await;
        crate::scraper_config::reload_scraper_config(&state).await;
    } else {
        state
            .system_config
            .set(&key, &stored)
            .await
            .map_err(ApiError::internal)?;
        invalidate_config_cache(&state, &key).await;
    }
    let upper = key.to_ascii_uppercase();
    let sensitive = upper.contains("TOKEN")
        || upper.contains("SECRET")
        || upper.contains("PASSWORD")
        || upper.ends_with("_KEY");
    let event_value = if sensitive {
        Value::String("[REDACTED]".to_owned())
    } else {
        stored
    };
    let _ = state
        .events
        .publish(Event::config_changed(key, event_value));
    Ok(Json(ApiResponse::success()))
}

fn path_rejection() -> ApiError {
    ApiError::validation(
        vec![json!("path"), json!("key")],
        "配置键不合法",
        "value_error",
    )
}

fn validate_config_key(key: &str) -> Result<(), ApiError> {
    if key.is_empty() || key.len() > MAX_CONFIG_KEY_BYTES {
        return Err(ApiError::validation(
            vec![json!("path"), json!("key")],
            "配置键长度须为1至128位",
            "value_error",
        ));
    }
    if !key
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return Err(ApiError::validation(
            vec![json!("path"), json!("key")],
            "配置键只能包含字母、数字、下划线、点和连字符",
            "value_error",
        ));
    }
    Ok(())
}
