use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use mp_core::ApiResponse;
use mp_storage::{NewUser, StorageError, UserPatch};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::api::validation::{normalize_object, validate_password};
use crate::auth::{AuthUser, Superuser};
use crate::error::ApiError;
use crate::state::{AppState, hash_password_bounded};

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
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    email: Option<Option<String>>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    is_active: Option<bool>,
    #[serde(default)]
    is_superuser: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_some")]
    avatar: Option<Option<String>>,
    #[serde(default)]
    is_otp: Option<bool>,
    #[serde(default)]
    permissions: Option<Value>,
    #[serde(default)]
    settings: Option<Value>,
}

fn deserialize_some<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

const fn default_true() -> bool {
    true
}

fn empty_object() -> Value {
    json!({})
}

fn body_rejection() -> ApiError {
    ApiError::validation(vec![json!("body")], "请求参数不正确", "value_error")
}

fn path_rejection() -> ApiError {
    ApiError::validation(vec![json!("path")], "请求参数不正确", "value_error")
}

fn query_rejection() -> ApiError {
    ApiError::validation(vec![json!("query")], "请求参数不正确", "value_error")
}

pub(crate) async fn list_users(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<PaginationQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    if let Some(page) = query.page {
        if page == 0 {
            return Err(ApiError::validation(
                vec![json!("query"), json!("page")],
                "page 必须大于等于 1",
                "value_error",
            ));
        }
    }
    if let Some(count) = query.count {
        if !(1..=MAX_PAGE_SIZE).contains(&count) {
            return Err(ApiError::validation(
                vec![json!("query"), json!("count")],
                "count 必须在 1 至 200 之间",
                "value_error",
            ));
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
    let Json(payload) = payload.map_err(|_| body_rejection())?;
    if payload.is_otp {
        return Err(otp_unsupported());
    }
    let name = validate_name(&payload.name)?;
    let permissions = normalize_object(payload.permissions, "permissions")?;
    let settings = normalize_object(payload.settings, "settings")?;
    let hashed_password = match payload.password.as_deref() {
        Some(password) => {
            validate_password(password)?;
            Some(hash_password_bounded(&state, password.to_owned()).await?)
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
        is_otp: false,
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
    let Json(payload) = payload.map_err(|_| body_rejection())?;
    if payload.is_otp == Some(true) {
        return Err(otp_unsupported());
    }
    let mut patch = UserPatch::default();
    if let Some(name) = payload.name.as_deref() {
        patch.name = Some(validate_name(name)?.to_owned());
    }
    patch.email = payload.email;
    patch.is_active = payload.is_active;
    patch.is_superuser = payload.is_superuser;
    patch.avatar = payload.avatar;
    patch.is_otp = payload.is_otp;
    if let Some(value) = payload.permissions {
        patch.permissions = Some(normalize_object(value, "permissions")?);
    }
    if let Some(value) = payload.settings {
        patch.settings = Some(normalize_object(value, "settings")?);
    }
    if let Some(password) = payload
        .password
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        validate_password(password)?;
        patch.hashed_password = Some(hash_password_bounded(&state, password.to_owned()).await?);
    }

    let existing = state
        .users
        .get_by_id(payload.id)
        .await
        .map_err(ApiError::internal)?;
    if existing.is_none() {
        return Err(ApiError::not_found("用户不存在"));
    }
    match state.users.update(payload.id, &patch).await {
        Ok(_) => Ok(Json(ApiResponse::success())),
        Err(StorageError::UserNotFound(_)) => Err(ApiError::not_found("用户不存在")),
        Err(StorageError::UserNameConflict(_)) => Err(ApiError::conflict("用户名已被使用")),
        Err(StorageError::LastActiveSuperuser) => {
            Err(ApiError::conflict("必须保留至少一个启用的超级管理员"))
        }
        Err(error) => Err(ApiError::internal(error)),
    }
}

pub(crate) async fn current_user(
    AuthUser { user }: AuthUser,
) -> Json<ApiResponse<mp_storage::User>> {
    Json(ApiResponse::ok(user))
}

pub(crate) async fn delete_user(
    State(state): State<AppState>,
    Superuser { user: admin }: Superuser,
    path: Result<Path<i64>, PathRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Path(user_id) = path.map_err(|_| path_rejection())?;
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
        return Err(ApiError::validation(
            vec![json!("body"), json!("name")],
            "用户名不能为空",
            "value_error",
        ));
    }
    Ok(trimmed)
}

fn otp_unsupported() -> ApiError {
    ApiError::validation(
        vec![json!("body"), json!("is_otp")],
        "Phase 1 暂不支持启用 OTP",
        "value_error",
    )
}
