use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_core::Page;
use omni_storage::{NewUser, StorageError, User, UserPatch};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::validation::{
    PageQuery, body_rejection, deserialize_double_option, field_error, parse_pagination,
    path_rejection, query_rejection, validate_password,
};
use crate::auth::{AuthUser, Superuser};
use crate::error::ApiError;
use crate::state::{AppState, hash_password_bounded};

const MAX_USERNAME_CHARS: usize = 50;
const MAX_EMAIL_BYTES: usize = 254;
const MAX_AVATAR_BYTES: usize = 1024;
const MAX_JSON_SETTING_BYTES: usize = 16 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UserCreateRequest {
    name: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    is_active: Option<bool>,
    #[serde(default)]
    is_superuser: Option<bool>,
    #[serde(default)]
    avatar: Option<String>,
    #[serde(default)]
    is_otp: Option<bool>,
    #[serde(default)]
    otp_secret: Option<String>,
    #[serde(default)]
    permissions: Option<Value>,
    #[serde(default)]
    settings: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UserPatchRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    email: Option<Option<String>>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    is_active: Option<bool>,
    #[serde(default)]
    is_superuser: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    avatar: Option<Option<String>>,
    #[serde(default)]
    is_otp: Option<bool>,
    #[serde(default)]
    otp_secret: Option<String>,
    #[serde(default)]
    permissions: Option<Value>,
    #[serde(default)]
    settings: Option<Value>,
}

/// `GET /api/v1/users`：1-based 分页用户列表。
pub(crate) async fn list_users(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page<User>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let list = state
        .users
        .list(Some(page), Some(page_size))
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Page::new(list.users, list.total, page, page_size)))
}

/// `GET /api/v1/users/me`：当前认证用户。
pub(crate) async fn get_me(auth: AuthUser) -> Json<User> {
    Json(auth.user)
}

/// `GET /api/v1/users/{id}`：按主键查询用户。
pub(crate) async fn get_user(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<User>, ApiError> {
    let user_id = parse_user_id_path(path)?;
    state
        .users
        .get_by_id(user_id)
        .await
        .map_err(ApiError::internal)?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("用户不存在"))
}

/// `POST /api/v1/users`：创建用户，返回 201 Created 与已创建资源。
pub(crate) async fn create_user(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<UserCreateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = validate_name(&request.name)?;
    let email = validate_optional_text(request.email.as_deref(), "email", MAX_EMAIL_BYTES, true)?;
    let avatar =
        validate_optional_text(request.avatar.as_deref(), "avatar", MAX_AVATAR_BYTES, true)?;
    let is_otp = request.is_otp.unwrap_or(false);
    if is_otp {
        return Err(field_error("body", "is_otp", "OTP 登录尚未启用"));
    }
    let hashed_password = match request.password.as_deref() {
        Some(password) => {
            validate_password(password)?;
            Some(hash_password_bounded(&state, password.to_owned()).await?)
        }
        None => None,
    };
    let permissions = validate_json_object(request.permissions, "permissions")?;
    let settings = validate_json_object(request.settings, "settings")?;
    let new_user = NewUser {
        name: name.to_owned(),
        email,
        hashed_password,
        is_active: request.is_active.unwrap_or(true),
        is_superuser: request.is_superuser.unwrap_or(false),
        avatar,
        is_otp,
        otp_secret: validate_optional_text(
            request.otp_secret.as_deref(),
            "otp_secret",
            MAX_EMAIL_BYTES,
            false,
        )?,
        permissions,
        settings,
    };
    let user = state
        .users
        .create(&new_user)
        .await
        .map_err(map_user_storage_error)?;
    Ok((StatusCode::CREATED, Json(user)).into_response())
}

/// `PATCH /api/v1/users/{id}`：部分更新用户，返回更新后的资源。
pub(crate) async fn patch_user(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    payload: Result<Json<UserPatchRequest>, JsonRejection>,
) -> Result<Json<User>, ApiError> {
    let user_id = parse_user_id_path(path)?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = request.name.as_deref().map(validate_name).transpose()?;
    let email = match request.email {
        Some(value) => Some(validate_optional_text(
            value.as_deref(),
            "email",
            MAX_EMAIL_BYTES,
            true,
        )?),
        None => None,
    };
    let avatar = match request.avatar {
        Some(value) => Some(validate_optional_text(
            value.as_deref(),
            "avatar",
            MAX_AVATAR_BYTES,
            true,
        )?),
        None => None,
    };
    if request.is_otp == Some(true) {
        return Err(field_error("body", "is_otp", "OTP 登录尚未启用"));
    }
    let hashed_password = match request.password.as_deref() {
        Some(password) => {
            validate_password(password)?;
            Some(hash_password_bounded(&state, password.to_owned()).await?)
        }
        None => None,
    };
    let permissions = request
        .permissions
        .map(|value| validate_json_object(Some(value), "permissions"))
        .transpose()?;
    let settings = request
        .settings
        .map(|value| validate_json_object(Some(value), "settings"))
        .transpose()?;
    let patch = UserPatch {
        name: name.map(str::to_owned),
        email,
        hashed_password,
        is_active: request.is_active,
        is_superuser: request.is_superuser,
        avatar,
        is_otp: request.is_otp,
        otp_secret: validate_optional_text(
            request.otp_secret.as_deref(),
            "otp_secret",
            MAX_EMAIL_BYTES,
            false,
        )?,
        permissions,
        settings,
    };
    let updated = state
        .users
        .update(user_id, &patch)
        .await
        .map_err(map_user_storage_error)?;
    Ok(Json(updated))
}

/// `DELETE /api/v1/users/{id}`：删除用户并返回 204。
pub(crate) async fn delete_user(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
) -> Result<Response, ApiError> {
    let user_id = parse_user_id_path(path)?;
    let removed = state
        .users
        .delete(user_id)
        .await
        .map_err(map_user_storage_error)?;
    if !removed {
        return Err(ApiError::not_found("用户不存在"));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn parse_user_id_path(path: Result<Path<String>, PathRejection>) -> Result<i64, ApiError> {
    let Path(raw) = path.map_err(|_| path_rejection())?;
    raw.trim()
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| field_error("path", "id", "用户 ID 必须为正整数"))
}

fn validate_name(name: &str) -> Result<&str, ApiError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_USERNAME_CHARS {
        return Err(field_error(
            "body",
            "name",
            format!("用户名长度须为 1 至 {MAX_USERNAME_CHARS} 个字符"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error("body", "name", "用户名不能包含控制字符"));
    }
    Ok(trimmed)
}

fn validate_optional_text(
    raw: Option<&str>,
    field: &str,
    max_bytes: usize,
    reject_control: bool,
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
            "body",
            field,
            format!("{field} 长度不能超过 {max_bytes} 字节"),
        ));
    }
    if reject_control && trimmed.chars().any(char::is_control) {
        return Err(field_error(
            "body",
            field,
            format!("{field} 不能包含控制字符"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_json_object(value: Option<Value>, field: &str) -> Result<Value, ApiError> {
    let value = value.unwrap_or_else(|| json!({}));
    if !value.is_object() {
        return Err(field_error(
            "body",
            field,
            format!("{field} 必须为 JSON 对象"),
        ));
    }
    let encoded = serde_json::to_vec(&value).map_err(ApiError::internal)?;
    if encoded.len() > MAX_JSON_SETTING_BYTES {
        return Err(field_error(
            "body",
            field,
            format!("{field} 不能超过 {MAX_JSON_SETTING_BYTES} 字节"),
        ));
    }
    Ok(value)
}

fn map_user_storage_error(error: StorageError) -> ApiError {
    match error {
        StorageError::UserNotFound(_) => ApiError::not_found("用户不存在"),
        StorageError::UserNameConflict(name) => {
            ApiError::conflict("user_name_conflict", format!("用户名已存在: {name}"))
        }
        StorageError::LastActiveSuperuser => ApiError::conflict(
            "last_active_superuser",
            "不能删除、停用或降权最后一个启用的超级管理员",
        ),
        StorageError::InvalidData(message) => {
            ApiError::field("body", "value", message, "value_error")
        }
        other => ApiError::internal(other),
    }
}
