//! 下载器管理 API（`/api/v1/downloaders/*`）。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_clients::validate_base_url;
use omni_core::Page;
use omni_storage::{
    DownloaderKind, DownloaderPatch, DownloaderPathMapping, DownloaderRecord, NewDownloader,
    StorageError,
};
use serde::{Deserialize, Serialize};

use crate::api::playback_throttle;
use crate::api::validation::{
    EmptyQuery, PageQuery, body_rejection, deserialize_double_option, field_error,
    parse_pagination, path_rejection, query_rejection,
};
use crate::auth::{AuthUser, Superuser};
use crate::error::ApiError;
use crate::state::AppState;

const MAX_NAME_CHARS: usize = 128;
const MAX_URL_BYTES: usize = 2_048;
const MAX_USERNAME_BYTES: usize = 256;
const MAX_PASSWORD_BYTES: usize = 1_024;
const MAX_PATH_BYTES: usize = 1_024;
const MAX_CATEGORY_BYTES: usize = 128;
const MAX_TAG_CHARS: usize = 128;
const MAX_TAGS: usize = 64;
const MAX_TIMEOUT_SECS: i64 = 120;

/// 普通用户可见的下载器选项。
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DownloaderOption {
    pub id: i64,
    pub name: String,
    pub kind: DownloaderKind,
    pub is_default: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DownloaderCreateRequest {
    name: String,
    kind: DownloaderKind,
    base_url: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    default_save_path: Option<String>,
    #[serde(default)]
    default_category: Option<String>,
    #[serde(default)]
    default_tags: Option<Vec<String>>,
    #[serde(default)]
    path_mappings: Vec<DownloaderPathMapping>,
    #[serde(default)]
    is_default: Option<bool>,
    #[serde(default)]
    is_active: Option<bool>,
    #[serde(default)]
    timeout_secs: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DownloaderPatchRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    kind: Option<DownloaderKind>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    username: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    password: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    default_save_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    default_category: Option<Option<String>>,
    #[serde(default)]
    default_tags: Option<Vec<String>>,
    #[serde(default)]
    path_mappings: Option<Vec<DownloaderPathMapping>>,
    #[serde(default)]
    is_default: Option<bool>,
    #[serde(default)]
    is_active: Option<bool>,
    #[serde(default)]
    timeout_secs: Option<i64>,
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

fn validate_base(raw: &str) -> Result<String, ApiError> {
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
            "base_url 必须为不含凭据/查询/片段的 http(s) 绝对地址",
        )
    })?;
    Ok(trimmed.to_owned())
}

fn validate_optional_text(
    raw: Option<&str>,
    field: &str,
    max_bytes: usize,
    location: &str,
) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_bytes {
        return Err(field_error(
            location,
            field,
            format!("{field} 长度不能超过 {max_bytes} 字节"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error(
            location,
            field,
            format!("{field} 不能包含控制字符"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_tags(raw: Option<Vec<String>>) -> Result<Vec<String>, ApiError> {
    let Some(tags) = raw else {
        return Ok(Vec::new());
    };
    if tags.len() > MAX_TAGS {
        return Err(field_error(
            "body",
            "default_tags",
            format!("default_tags 不能超过 {MAX_TAGS} 个"),
        ));
    }
    let mut result = Vec::with_capacity(tags.len());
    for tag in tags {
        let trimmed = tag.trim();
        if trimmed.is_empty() || trimmed.chars().count() > MAX_TAG_CHARS {
            return Err(field_error(
                "body",
                "default_tags",
                format!("每个标签长度须为 1 至 {MAX_TAG_CHARS} 个字符"),
            ));
        }
        if trimmed.chars().any(char::is_control) {
            return Err(field_error("body", "default_tags", "标签不能包含控制字符"));
        }
        if trimmed.contains(',') {
            return Err(field_error("body", "default_tags", "标签不能包含逗号"));
        }
        if !result.iter().any(|existing: &String| existing == trimmed) {
            result.push(trimmed.to_owned());
        }
    }
    Ok(result)
}

fn validate_timeout(raw: Option<i64>) -> Result<i64, ApiError> {
    let value = raw.unwrap_or(15);
    if !(1..=MAX_TIMEOUT_SECS).contains(&value) {
        return Err(field_error(
            "body",
            "timeout_secs",
            format!("timeout_secs 必须在 1 到 {MAX_TIMEOUT_SECS} 之间"),
        ));
    }
    Ok(value)
}

fn validate_password(raw: &str, location: &str) -> Result<Option<String>, ApiError> {
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.len() > MAX_PASSWORD_BYTES {
        return Err(field_error(
            location,
            "password",
            format!("password 长度不能超过 {MAX_PASSWORD_BYTES} 字节"),
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err(field_error(
            location,
            "password",
            "password 不能包含控制字符",
        ));
    }
    Ok(Some(raw.to_owned()))
}

fn map_downloader_storage_error(error: StorageError) -> ApiError {
    match error {
        StorageError::DownloaderNameConflict(_) => {
            ApiError::conflict("downloader_name_conflict", "下载器名称已存在")
        }
        StorageError::InvalidData(message) => {
            ApiError::field("body", "request", message, "value_error")
        }
        other => ApiError::internal(other),
    }
}

/// `GET /api/v1/downloaders`：超管返回脱敏完整记录，普通用户返回启用选项。
pub(crate) async fn list_downloaders(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    if auth.user.is_superuser {
        let (items, total) = state
            .downloaders
            .list_page(page, page_size)
            .await
            .map_err(ApiError::internal)?;
        Ok(Json(Page::new(items, total, page, page_size)).into_response())
    } else {
        let (records, total) = state
            .downloaders
            .list_active_page(page, page_size)
            .await
            .map_err(ApiError::internal)?;
        let items: Vec<DownloaderOption> = records
            .into_iter()
            .map(|record| DownloaderOption {
                id: record.id,
                name: record.name,
                kind: record.kind,
                is_default: record.is_default,
            })
            .collect();
        Ok(Json(Page::new(items, total, page, page_size)).into_response())
    }
}

/// `POST /api/v1/downloaders`。
pub(crate) async fn create_downloader(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<DownloaderCreateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = validate_name(&request.name)?;
    let base_url = validate_base(&request.base_url)?;
    let username = validate_optional_text(
        request.username.as_deref(),
        "username",
        MAX_USERNAME_BYTES,
        "body",
    )?;
    let password = request
        .password
        .as_deref()
        .map(|raw| validate_password(raw, "body"))
        .transpose()?
        .flatten();
    let default_save_path = validate_optional_text(
        request.default_save_path.as_deref(),
        "default_save_path",
        MAX_PATH_BYTES,
        "body",
    )?;
    let default_category = validate_optional_text(
        request.default_category.as_deref(),
        "default_category",
        MAX_CATEGORY_BYTES,
        "body",
    )?;
    let default_tags = validate_tags(request.default_tags)?;
    let timeout_secs = validate_timeout(request.timeout_secs)?;
    let new_downloader = NewDownloader {
        name,
        kind: request.kind,
        base_url,
        username,
        password,
        default_save_path,
        default_category,
        default_tags,
        path_mappings: request.path_mappings,
        is_default: request.is_default.unwrap_or(false),
        is_active: request.is_active.unwrap_or(true),
        timeout_secs,
    };
    let record = state
        .downloaders
        .create(&new_downloader)
        .await
        .map_err(map_downloader_storage_error)?;
    // 同一台之前登录被拒绝过也要重新登录：添加是用户的操作。
    state.http.downloader_controls().evict(&record);
    Ok((StatusCode::CREATED, Json(record)).into_response())
}

/// `GET /api/v1/downloaders/{id}`。
pub(crate) async fn get_downloader(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<DownloaderRecord>, ApiError> {
    let downloader_id = parse_id_path(path)?;
    state
        .downloaders
        .get_by_id(downloader_id)
        .await
        .map_err(ApiError::internal)?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("下载器不存在"))
}

/// `PATCH /api/v1/downloaders/{id}`：保留缺省/`[REDACTED]` password，`null` 显式清空。
pub(crate) async fn patch_downloader(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
    payload: Result<Json<DownloaderPatchRequest>, JsonRejection>,
) -> Result<Json<DownloaderRecord>, ApiError> {
    let downloader_id = parse_id_path(path)?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let password_patch = match request.password {
        None => None,
        Some(None) => Some(None),
        Some(Some(value)) if value == omni_core::REDACTED => None,
        Some(Some(value)) => Some(validate_password(&value, "body")?),
    };
    let username_patch = match request.username {
        None => None,
        Some(None) => Some(None),
        Some(Some(value)) => Some(validate_optional_text(
            Some(&value),
            "username",
            MAX_USERNAME_BYTES,
            "body",
        )?),
    };
    let save_path_patch = match request.default_save_path {
        None => None,
        Some(None) => Some(None),
        Some(Some(value)) => Some(validate_optional_text(
            Some(&value),
            "default_save_path",
            MAX_PATH_BYTES,
            "body",
        )?),
    };
    let category_patch = match request.default_category {
        None => None,
        Some(None) => Some(None),
        Some(Some(value)) => Some(validate_optional_text(
            Some(&value),
            "default_category",
            MAX_CATEGORY_BYTES,
            "body",
        )?),
    };
    let patch = DownloaderPatch {
        name: request.name.as_deref().map(validate_name).transpose()?,
        kind: request.kind,
        base_url: request.base_url.as_deref().map(validate_base).transpose()?,
        username: username_patch,
        password: password_patch,
        default_save_path: save_path_patch,
        default_category: category_patch,
        default_tags: request
            .default_tags
            .map(|tags| validate_tags(Some(tags)))
            .transpose()?,
        path_mappings: request.path_mappings,
        is_default: request.is_default,
        is_active: request.is_active,
        timeout_secs: request
            .timeout_secs
            .map(|value| validate_timeout(Some(value)))
            .transpose()?,
    };
    let updated = state
        .playback_throttle
        .update_downloader(downloader_id, &patch)
        .await
        .map_err(|error| match error {
            omni_engine::PlaybackThrottleError::Storage(error) => {
                map_downloader_storage_error(error)
            }
            other => playback_throttle::map_error(other),
        })?
        .ok_or_else(|| ApiError::not_found("下载器不存在"))?;
    Ok(Json(updated))
}

/// `DELETE /api/v1/downloaders/{id}`。
pub(crate) async fn delete_downloader(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let downloader_id = parse_id_path(path)?;
    // 同一把锁内先尽力释放播放限速再删除下载器；失败由服务层记 warn，不阻止删除。
    let removed = state
        .playback_throttle
        .delete_downloader(downloader_id)
        .await
        .map_err(playback_throttle::map_error)?;
    if !removed {
        return Err(ApiError::not_found("下载器不存在"));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/downloaders/{id}/test`。
pub(crate) async fn test_downloader(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<omni_engine::DownloaderTestResult>, ApiError> {
    let downloader_id = parse_id_path(path)?;
    let result = state
        .downloads
        .test_downloader(downloader_id)
        .await
        .map_err(map_download_error)?;
    Ok(Json(result))
}

fn parse_id_path(path: Result<Path<String>, PathRejection>) -> Result<i64, ApiError> {
    let Path(raw) = path.map_err(|_| path_rejection())?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 19 || !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(field_error("path", "id", "下载器 ID 必须为正整数"));
    }
    let id: i64 = trimmed
        .parse()
        .map_err(|_| field_error("path", "id", "下载器 ID 必须为正整数"))?;
    if id <= 0 {
        return Err(field_error("path", "id", "下载器 ID 必须为正整数"));
    }
    Ok(id)
}

/// 将引擎错误映射为 Route A 错误体。
pub(crate) fn map_download_error(error: omni_engine::DownloadError) -> ApiError {
    use omni_engine::DownloadError;
    match error {
        DownloadError::InvalidInput { field, message } => {
            let location = if field == "hash" { "path" } else { "body" };
            let field = if field.is_empty() { "request" } else { field };
            ApiError::field(location, field, message, "value_error")
        }
        DownloadError::Forbidden(message) => ApiError::forbidden(message),
        DownloadError::NotFound(message) => ApiError::not_found(message),
        DownloadError::Conflict(code, message) => ApiError::conflict(code, message),
        DownloadError::Upstream(code, message) => ApiError::bad_gateway(code, message),
        DownloadError::Storage(StorageError::InvalidData(message)) => {
            ApiError::field("body", "request", message, "value_error")
        }
        DownloadError::Storage(other) => ApiError::internal(other),
    }
}
