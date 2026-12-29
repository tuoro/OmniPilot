use axum::Json;
use axum::extract::rejection::{FormRejection, JsonRejection};
use axum::extract::{Form, State};
use axum::http::StatusCode;
use axum::http::header::SET_COOKIE;
use axum::response::{IntoResponse, Response};
use mp_core::ApiResponse;
use mp_storage::{InitializationOutcome, NewUser, User};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{
    PURPOSE_AUTHENTICATION, PURPOSE_RESOURCE, TOKEN_LEVEL, current_timestamp, issue_token,
    resource_cookie_header,
};
use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Serialize)]
pub(crate) struct InitializationStatus {
    initialized: bool,
    configured_username: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct InitializationRequest {
    username: String,
    password: String,
    confirm_password: String,
    api_key: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LoginForm {
    username: String,
    password: String,
    #[serde(default, rename = "grant_type")]
    _grant_type: Option<String>,
    #[serde(default, rename = "otp_password")]
    _otp_password: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct TokenResponse {
    access_token: String,
    token_type: String,
    super_user: bool,
    user_id: i64,
    user_name: String,
    avatar: Option<String>,
    level: u32,
    permissions: Value,
}

pub(crate) async fn get_initialization(
    State(state): State<AppState>,
) -> Result<Json<ApiResponse<InitializationStatus>>, ApiError> {
    let initialized = state.users.has_users().await.map_err(ApiError::internal)?;
    Ok(Json(ApiResponse::ok(InitializationStatus {
        initialized,
        configured_username: None,
    })))
}

pub(crate) async fn post_initialization(
    State(state): State<AppState>,
    payload: Result<Json<InitializationRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Json(payload) = payload.map_err(|_| ApiError::unprocessable("请求参数不正确"))?;
    let username = payload.username.trim();
    let api_key = payload.api_key.trim();
    let password_length = payload.password.chars().count();

    if username.is_empty() || username.chars().count() > 50 {
        return Err(ApiError::unprocessable("用户名长度须为1至50位"));
    }
    if !(6..=50).contains(&password_length) {
        return Err(ApiError::unprocessable("密码长度须为6至50位"));
    }
    if payload.confirm_password != payload.password {
        return Err(ApiError::bad_request("两次输入的密码不一致"));
    }
    let api_key_length = api_key.chars().count();
    if !(16..=256).contains(&api_key_length) {
        return Err(ApiError::unprocessable("API Key 长度须为16至256位"));
    }
    if state.users.has_users().await.map_err(ApiError::internal)? {
        return Err(ApiError::conflict("系统已经完成初始化"));
    }

    let hashed_password = hash_password_async(payload.password).await?;
    let admin = NewUser {
        name: username.to_owned(),
        email: Some("admin@movie-pilot.org".to_owned()),
        hashed_password: Some(hashed_password),
        is_active: true,
        is_superuser: true,
        avatar: Some(String::new()),
        is_otp: false,
        otp_secret: None,
        permissions: json!({}),
        settings: json!({}),
    };

    match state
        .users
        .initialize(&admin, api_key)
        .await
        .map_err(ApiError::internal)?
    {
        InitializationOutcome::Initialized => Ok(Json(ApiResponse::success())),
        InitializationOutcome::AlreadyInitialized => Err(ApiError::conflict("系统已经完成初始化")),
    }
}

pub(crate) async fn access_token(
    State(state): State<AppState>,
    form: Result<Form<LoginForm>, FormRejection>,
) -> Result<Response, ApiError> {
    let Form(form) = form.map_err(|_| ApiError::unprocessable("请求参数不正确"))?;

    let user = state
        .users
        .get_by_name(&form.username)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::unauthorized("用户名或密码错误"))?;
    if !user.is_active {
        return Err(ApiError::unauthorized("用户未激活"));
    }
    let Some(password_hash) = user.hashed_password.clone() else {
        return Err(ApiError::unauthorized("用户名或密码错误"));
    };
    let password = form.password;
    let verified =
        tokio::task::spawn_blocking(move || mp_storage::verify_password(&password, &password_hash))
            .await
            .map_err(ApiError::internal)?;
    if !verified {
        return Err(ApiError::unauthorized("用户名或密码错误"));
    }
    if user.is_otp {
        // Phase 1 不实现 TOTP 绑定/校验；对启用 OTP 的账号安全失败并提示二次验证。
        return Err(ApiError::mfa_required());
    }

    let now = current_timestamp()?;
    let access_ttl = state
        .security
        .access_token_expire_minutes
        .checked_mul(60)
        .ok_or_else(|| ApiError::internal("access token TTL overflow"))?;
    let access_token = issue_token(
        &user,
        PURPOSE_AUTHENTICATION,
        &state.security.secret_key,
        access_ttl,
        now,
    )?;
    let resource_token = issue_token(
        &user,
        PURPOSE_RESOURCE,
        &state.security.resource_secret_key,
        state.security.resource_token_expire_seconds,
        now,
    )?;
    let cookie = resource_cookie_header(&resource_token)?;
    let response_body = token_response(&user, access_token);
    let mut response = (StatusCode::OK, Json(response_body)).into_response();
    response.headers_mut().insert(SET_COOKIE, cookie);
    Ok(response)
}

fn token_response(user: &User, access_token: String) -> TokenResponse {
    TokenResponse {
        access_token,
        token_type: "bearer".to_owned(),
        super_user: user.is_superuser,
        user_id: user.id,
        user_name: user.name.clone(),
        avatar: user.avatar.clone(),
        level: TOKEN_LEVEL,
        permissions: if user.permissions.is_null() {
            json!({})
        } else {
            user.permissions.clone()
        },
    }
}

async fn hash_password_async(password: String) -> Result<String, ApiError> {
    tokio::task::spawn_blocking(move || mp_storage::hash_password(&password))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)
}
