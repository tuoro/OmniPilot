use std::net::SocketAddr;

use axum::Json;
use axum::extract::rejection::{FormRejection, JsonRejection};
use axum::extract::{ConnectInfo, Form, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use mp_core::ApiResponse;
use mp_storage::{InitializationOutcome, NewUser, User};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::validation::validate_password;
use crate::auth::{
    PURPOSE_AUTHENTICATION, PURPOSE_RESOURCE, TOKEN_LEVEL, current_timestamp, issue_token,
    request_is_secure, resource_cookie_header,
};
use crate::error::ApiError;
use crate::state::{
    AppState, hash_password_bounded, invalidate_config_cache, verify_password_bounded,
};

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
    let Json(payload) = payload
        .map_err(|_| ApiError::validation(vec![json!("body")], "请求参数不正确", "value_error"))?;
    let username = payload.username.trim();
    let api_key = payload.api_key.trim();

    if username.is_empty() || username.chars().count() > 50 {
        return Err(ApiError::validation(
            vec![json!("body"), json!("username")],
            "用户名长度须为1至50位",
            "value_error",
        ));
    }
    validate_password(&payload.password)?;
    if payload.confirm_password != payload.password {
        return Err(ApiError::bad_request("两次输入的密码不一致"));
    }
    let api_key_length = api_key.chars().count();
    if !(16..=256).contains(&api_key_length) {
        return Err(ApiError::validation(
            vec![json!("body"), json!("api_key")],
            "API Key 长度须为16至256位",
            "value_error",
        ));
    }

    let _guard = state.initialization_lock.lock().await;
    if state.users.has_users().await.map_err(ApiError::internal)? {
        return Err(ApiError::conflict("系统已经完成初始化"));
    }

    let hashed_password = hash_password_bounded(&state, payload.password).await?;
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
        InitializationOutcome::Initialized => {
            invalidate_config_cache(&state, "API_TOKEN").await;
            Ok(Json(ApiResponse::success()))
        }
        InitializationOutcome::AlreadyInitialized => Err(ApiError::conflict("系统已经完成初始化")),
    }
}

pub(crate) async fn access_token(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    form: Result<Form<LoginForm>, FormRejection>,
) -> Result<Response, ApiError> {
    let Form(form) = form
        .map_err(|_| ApiError::validation(vec![json!("body")], "请求参数不正确", "value_error"))?;

    let client_ip = peer.ip();
    // 同一 (IP, 规范化用户名) 的登录尝试串行化，避免多个并发请求同时通过
    // 限流检查后在 Argon2 校验期间绕过第 5 次失败锁定或清掉刚设置的锁。
    let _attempt_guard = state
        .login_throttle
        .lock_attempt(client_ip, &form.username)
        .await;
    if let Some(retry_after) = state.login_throttle.check(client_ip, &form.username) {
        return Err(ApiError::too_many_requests(retry_after));
    }

    let candidate = state
        .users
        .get_by_name(&form.username)
        .await
        .map_err(ApiError::internal)?;
    let verified = match candidate.as_ref() {
        Some(user) if user.is_active => match user.hashed_password.as_deref() {
            Some(password_hash) => {
                verify_password_bounded(&state, form.password.clone(), password_hash.to_owned())
                    .await?
            }
            None => {
                dummy_verify(&state, &form.password).await?;
                false
            }
        },
        _ => {
            dummy_verify(&state, &form.password).await?;
            false
        }
    };
    let Some(user) = candidate else {
        state
            .login_throttle
            .record_failure(client_ip, &form.username);
        return Err(ApiError::unauthorized("用户名或密码错误"));
    };
    if !user.is_active || !verified {
        state
            .login_throttle
            .record_failure(client_ip, &form.username);
        return Err(ApiError::unauthorized("用户名或密码错误"));
    }
    state.login_throttle.clear(client_ip, &form.username);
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
    let secure = request_is_secure(&uri, &headers);
    let cookie = resource_cookie_header(&resource_token, secure)?;
    let response_body = token_response(&user, access_token);
    let mut response = (StatusCode::OK, Json(response_body)).into_response();
    response.headers_mut().insert(SET_COOKIE, cookie);
    Ok(response)
}

async fn dummy_verify(state: &AppState, password: &str) -> Result<(), ApiError> {
    let _ = verify_password_bounded(
        state,
        password.to_owned(),
        (*state.dummy_password_hash).clone(),
    )
    .await?;
    Ok(())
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
