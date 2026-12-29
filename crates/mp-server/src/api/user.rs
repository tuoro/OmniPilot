use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use mp_core::ApiResponse;
use mp_storage::{NewUser, StorageError, User};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::{AuthUser, Superuser};
use crate::error::ApiError;
use crate::state::AppState;

const DEFAULT_PAGE: u32 = 1;
const DEFAULT_PAGE_SIZE: u32 = 50;
const MAX_PAGE_SIZE: u32 = 200;

#[derive(Debug, Deserialize)]
pub(crate) struct PaginationQuery {
    page: Option<u32>,
    count: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UserCreateRequest {
    name: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default = "default_true")]
    is_active: bool,
    #[serde(default)]
    is_superuser: bool,
    #[serde(default)]
    avatar: Option<String>,
    #[serde(default)]
    is_otp: bool,
    #[serde(default = "empty_object")]
    permissions: Value,
    #[serde(default = "empty_object")]
    settings: Value,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UserUpdateRequest {
    id: i64,
    name: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default = "default_true")]
    is_active: bool,
    #[serde(default)]
    is_superuser: bool,
    #[serde(default)]
    avatar: Option<String>,
    #[serde(default)]
    is_otp: bool,
    #[serde(default = "empty_object")]
    permissions: Value,
    #[serde(default = "empty_object")]
    settings: Value,
}

const fn default_true() -> bool {
    true
}

fn empty_object() -> Value {
    json!({})
}

pub(crate) async fn list_users(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<PaginationQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::unprocessable("请求参数不正确"))?;
    if let Some(page) = query.page {
        if page == 0 {
            return Err(ApiError::unprocessable("page 必须大于等于 1"));
        }
    }
    if let Some(count) = query.count {
        if !(1..=MAX_PAGE_SIZE).contains(&count) {
            return Err(ApiError::unprocessable("count 必须在 1 至 200 之间"));
        }
    }

    let paginated = query.page.is_some() || query.count.is_some();
    let page = query.page.unwrap_or(DEFAULT_PAGE);
    let page_size = query.count.unwrap_or(DEFAULT_PAGE_SIZE);
    let list = if paginated {
        state
            .users
            .list(Some(page), Some(page_size))
            .await
            .map_err(ApiError::internal)?
    } else {
        state
            .users
            .list(None, None)
            .await
            .map_err(ApiError::internal)?
    };

    let result_count = list.users.len();
    let mut response = Json(ApiResponse::ok(list.users)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        "x-total-count",
        HeaderValue::from_str(&list.total.to_string()).map_err(ApiError::internal)?,
    );
    headers.insert(
        "x-result-count",
        HeaderValue::from_str(&result_count.to_string()).map_err(ApiError::internal)?,
    );
    if paginated {
        headers.insert(
            "x-page",
            HeaderValue::from_str(&page.to_string()).map_err(ApiError::internal)?,
        );
        headers.insert(
            "x-page-size",
            HeaderValue::from_str(&page_size.to_string()).map_err(ApiError::internal)?,
        );
    }
    Ok(response)
}

pub(crate) async fn create_user(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<UserCreateRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Json(payload) = payload.map_err(|_| ApiError::unprocessable("请求参数不正确"))?;
    let name = validate_name(&payload.name)?;
    let permissions = normalize_object(payload.permissions, "permissions")?;
    let settings = normalize_object(payload.settings, "settings")?;
    let hashed_password = match payload
        .password
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        Some(password) => {
            validate_password(password)?;
            Some(hash_password_async(password.to_owned()).await?)
        }
        None => None,
    };
    let new_user = NewUser {
        name: name.to_owned(),
        email: payload.email,
        hashed_password,
        is_active: payload.is_active,
        is_superuser: payload.is_superuser,
        avatar: payload.avatar,
        is_otp: payload.is_otp,
        otp_secret: None,
        permissions,
        settings,
    };
    match state.users.create(&new_user).await {
        Ok(_) => Ok(Json(ApiResponse::success())),
        Err(StorageError::UserNameConflict(_)) => Err(ApiError::conflict("用户名已被使用")),
        Err(error) => Err(ApiError::internal(error)),
    }
}

pub(crate) async fn update_user(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<UserUpdateRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Json(payload) = payload.map_err(|_| ApiError::unprocessable("请求参数不正确"))?;
    let name = validate_name(&payload.name)?;
    let permissions = normalize_object(payload.permissions, "permissions")?;
    let settings = normalize_object(payload.settings, "settings")?;
    let existing = state
        .users
        .get_by_id(payload.id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("用户不存在"))?;

    let hashed_password = match payload
        .password
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        Some(password) => {
            validate_password(password)?;
            Some(hash_password_async(password.to_owned()).await?)
        }
        None => existing.hashed_password.clone(),
    };
    let updated = User {
        id: existing.id,
        name: name.to_owned(),
        email: payload.email,
        hashed_password,
        is_active: payload.is_active,
        is_superuser: payload.is_superuser,
        avatar: payload.avatar,
        is_otp: payload.is_otp,
        otp_secret: existing.otp_secret,
        permissions,
        settings,
    };
    match state.users.update(&updated).await {
        Ok(_) => Ok(Json(ApiResponse::success())),
        Err(StorageError::UserNotFound(_)) => Err(ApiError::not_found("用户不存在")),
        Err(StorageError::UserNameConflict(_)) => Err(ApiError::conflict("用户名已被使用")),
        Err(StorageError::LastActiveSuperuser) => {
            Err(ApiError::conflict("必须保留至少一个启用的超级管理员"))
        }
        Err(error) => Err(ApiError::internal(error)),
    }
}

pub(crate) async fn current_user(AuthUser { user }: AuthUser) -> Json<ApiResponse<User>> {
    Json(ApiResponse::ok(user))
}

pub(crate) async fn delete_user(
    State(state): State<AppState>,
    Superuser { user: admin }: Superuser,
    path: Result<Path<i64>, PathRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Path(user_id) = path.map_err(|_| ApiError::unprocessable("用户 ID 不合法"))?;
    if user_id == admin.id {
        return Err(ApiError::bad_request("不能删除当前登录用户"));
    }
    match state.users.delete(user_id).await {
        Ok(true) => Ok(Json(ApiResponse::success())),
        Ok(false) => Err(ApiError::not_found("用户不存在")),
        Err(StorageError::LastActiveSuperuser) => {
            Err(ApiError::conflict("必须保留至少一个启用的超级管理员"))
        }
        Err(error) => Err(ApiError::internal(error)),
    }
}

fn validate_name(name: &str) -> Result<&str, ApiError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ApiError::unprocessable("用户名不能为空"));
    }
    Ok(trimmed)
}

fn validate_password(password: &str) -> Result<(), ApiError> {
    let length = password.chars().count();
    if !(6..=50).contains(&length) {
        return Err(ApiError::unprocessable("密码长度须为6至50位"));
    }
    Ok(())
}

fn normalize_object(value: Value, field: &str) -> Result<Value, ApiError> {
    if value.is_object() {
        Ok(value)
    } else if value.is_null() {
        Ok(json!({}))
    } else {
        Err(ApiError::unprocessable(format!("{field} 必须为 JSON 对象")))
    }
}

async fn hash_password_async(password: String) -> Result<String, ApiError> {
    tokio::task::spawn_blocking(move || mp_storage::hash_password(&password))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)
}
