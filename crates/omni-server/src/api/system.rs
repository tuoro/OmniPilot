use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_core::Event;
use omni_storage::{is_sensitive_setting_key, validate_setting_key};
use serde_json::{Value, json};

use crate::api::validation::{EmptyQuery, body_rejection, field_error, path_rejection};
use crate::auth::{Superuser, validate_api_token};
use crate::error::ApiError;
use crate::state::{
    AppState, SettingOverride, get_setting_cached, invalidate_setting_cache, is_music_setting,
    prepare_music_update,
};

const MAX_CONFIG_VALUE_BYTES: usize = 64 * 1024;
const MAX_SECRET_BYTES: usize = 4096;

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
            Value::String(omni_core::REDACTED.to_owned())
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
///
/// 配置类键（`tmdb.*` / `douban.*` / `music.*`）先在锁内预构建并校验候选运行态，
/// 成功后才写库、清缓存、不可失败地安装并发布事件；预构建失败返回 422，
/// DB 与运行态保持原值且不发事件。
pub(crate) async fn put_setting(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
    payload: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Path(key) = path.map_err(|_| path_rejection())?;
    validate_config_key(&key)?;
    let Json(raw_value) = payload.map_err(|_| body_rejection())?;
    let value = normalize_setting_value(&key, raw_value);
    validate_setting_value(&state, &key, &value)?;

    let is_scraper = crate::scraper_config::is_scraper_setting(&key);
    let is_music = is_music_setting(&key);
    let _scraper_guard = if is_scraper {
        Some(state.scraper_config_lock.lock().await)
    } else {
        None
    };
    let _music_guard = if is_music {
        Some(state.music_config_lock.lock().await)
    } else {
        None
    };

    if is_scraper {
        let prepared = crate::scraper_config::prepare_scraper_update_with_override(
            &state,
            &key,
            SettingOverride::from_put(value.clone()),
        )
        .await?;
        state
            .system_settings
            .set(&key, &value)
            .await
            .map_err(ApiError::internal)?;
        invalidate_setting_cache(&state, &key).await;
        state.scraper.install_prepared(prepared);
        state.events.publish(Event::settings_updated(key));
        return Ok(StatusCode::NO_CONTENT.into_response());
    }

    if is_music {
        let clients =
            prepare_music_update(&state, &key, SettingOverride::from_put(value.clone())).await?;
        state
            .system_settings
            .set(&key, &value)
            .await
            .map_err(ApiError::internal)?;
        invalidate_setting_cache(&state, &key).await;
        state.music.install_clients(clients);
        state.events.publish(Event::settings_updated(key));
        return Ok(StatusCode::NO_CONTENT.into_response());
    }

    state
        .system_settings
        .set(&key, &value)
        .await
        .map_err(ApiError::internal)?;
    invalidate_setting_cache(&state, &key).await;
    state.events.publish(Event::settings_updated(key));
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `DELETE /api/v1/system/settings/{key}`：幂等删除并返回 204。
///
/// 配置类键在锁内先检查键是否存在（不存在直接 204，不刷新、不发事件），
/// 存在时按“移除该键”预构建候选；失败返回 422 且 DB/运行态不变。
pub(crate) async fn delete_setting(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(key) = path.map_err(|_| path_rejection())?;
    validate_config_key(&key)?;

    let is_scraper = crate::scraper_config::is_scraper_setting(&key);
    let is_music = is_music_setting(&key);
    let _scraper_guard = if is_scraper {
        Some(state.scraper_config_lock.lock().await)
    } else {
        None
    };
    let _music_guard = if is_music {
        Some(state.music_config_lock.lock().await)
    } else {
        None
    };

    if !state
        .system_settings
        .exists(&key)
        .await
        .map_err(ApiError::internal)?
    {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }

    if is_scraper {
        let prepared = crate::scraper_config::prepare_scraper_update_with_override(
            &state,
            &key,
            SettingOverride::Remove,
        )
        .await?;
        state
            .system_settings
            .delete(&key)
            .await
            .map_err(ApiError::internal)?;
        invalidate_setting_cache(&state, &key).await;
        state.scraper.install_prepared(prepared);
        state.events.publish(Event::settings_updated(key));
        return Ok(StatusCode::NO_CONTENT.into_response());
    }

    if is_music {
        let clients = prepare_music_update(&state, &key, SettingOverride::Remove).await?;
        state
            .system_settings
            .delete(&key)
            .await
            .map_err(ApiError::internal)?;
        invalidate_setting_cache(&state, &key).await;
        state.music.install_clients(clients);
        state.events.publish(Event::settings_updated(key));
        return Ok(StatusCode::NO_CONTENT.into_response());
    }

    let removed = state
        .system_settings
        .delete(&key)
        .await
        .map_err(ApiError::internal)?;
    if removed {
        invalidate_setting_cache(&state, &key).await;
        state.events.publish(Event::settings_updated(key));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// 敏感凭据空串/纯空白与 `null` 语义对齐：写入空串等价于清除（落库为 NULL，
/// 运行时回退 env/默认值），避免 GET 显示已配置而运行态实际未使用。
fn normalize_setting_value(key: &str, value: Value) -> Value {
    match (key, value) {
        (
            "tmdb.api_key" | "tmdb.bearer_token" | "music.theaudiodb_api_key",
            Value::String(text),
        ) if text.trim().is_empty() => Value::Null,
        (_, value) => value,
    }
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
                if key == "auth.api_token" {
                    validate_api_token(text)
                        .map_err(|message| field_error("body", "value", message))?;
                }
                if text.len() > MAX_SECRET_BYTES {
                    return Err(field_error("body", "value", "凭据长度不能超过 4096 字节"));
                }
                if text.chars().any(char::is_control) {
                    return Err(field_error("body", "value", "凭据不能包含控制字符"));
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
        crate::api::blacklist::validate_cookiecloud_blacklist(value)?;
    }
    Ok(())
}
