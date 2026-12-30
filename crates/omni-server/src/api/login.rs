use std::net::SocketAddr;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Extension, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use omni_storage::{InitializationOutcome, NewUser, User};
use serde::{Deserialize, Serialize};

use crate::api::user::validate_name;
use crate::api::validation::{EmptyQuery, body_rejection, field_error, validate_password};
use crate::auth::{
    PURPOSE_AUTHENTICATION, PURPOSE_RESOURCE, RequestOrigin, authenticate_optional_headers,
    clear_resource_cookie_header, current_timestamp, issue_token, resource_cookie_header,
    validate_api_token,
};
use crate::error::ApiError;
use crate::state::{
    AppState, hash_password_bounded, invalidate_setting_cache, verify_password_bounded,
};

const MAX_USERNAME_CHARS: usize = 50;
/// 登录接口在进入 Argon2 校验前拒绝超长密码，避免无界 CPU 消耗。
const MAX_LOGIN_PASSWORD_CHARS: usize = 128;

#[derive(Debug, Serialize)]
pub(crate) struct InitializationStatus {
    initialized: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InitializationRequest {
    username: String,
    password: String,
    confirm_password: String,
    api_key: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LoginRequest {
    username: String,
    password: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct TokenResponse {
    access_token: String,
    token_type: &'static str,
    expires_in: u64,
    user: User,
}

/// `GET /api/v1/auth/initialization`
pub(crate) async fn get_initialization(
    State(state): State<AppState>,
    _query: EmptyQuery,
) -> Result<Json<InitializationStatus>, ApiError> {
    let initialized = state.users.has_users().await.map_err(ApiError::internal)?;
    Ok(Json(InitializationStatus { initialized }))
}

/// `POST /api/v1/auth/initialization`：原子创建首个超级管理员并加密保存 API Token。
pub(crate) async fn post_initialization(
    State(state): State<AppState>,
    _query: EmptyQuery,
    payload: Result<Json<InitializationRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(payload) = payload.map_err(|_| body_rejection())?;
    let username = validate_name(&payload.username)?;
    validate_password(&payload.password)?;
    if payload.confirm_password != payload.password {
        return Err(field_error(
            "body",
            "confirm_password",
            "两次输入的密码不一致",
        ));
    }
    validate_api_token(&payload.api_key)
        .map_err(|message| field_error("body", "api_key", message))?;

    let _guard = state.initialization_lock.lock().await;
    if state.users.has_users().await.map_err(ApiError::internal)? {
        return Err(ApiError::conflict(
            "already_initialized",
            "系统已完成初始化",
        ));
    }
    let hashed_password = hash_password_bounded(&state, payload.password.clone()).await?;
    let admin = NewUser {
        name: username.to_owned(),
        email: None,
        hashed_password: Some(hashed_password),
        is_active: true,
        is_superuser: true,
        avatar: None,
        is_otp: false,
        otp_secret: None,
    };
    match state
        .users
        .initialize(&admin, &payload.api_key)
        .await
        .map_err(ApiError::internal)?
    {
        InitializationOutcome::Initialized => {
            invalidate_setting_cache(&state, "auth.api_token").await;
            let user = state
                .users
                .get_by_name(username)
                .await
                .map_err(ApiError::internal)?
                .ok_or_else(|| ApiError::internal("initialized user missing"))?;
            Ok((StatusCode::CREATED, Json(user)).into_response())
        }
        InitializationOutcome::AlreadyInitialized => Err(ApiError::conflict(
            "already_initialized",
            "系统已完成初始化",
        )),
    }
}

/// `POST /api/v1/auth/login`：JSON 凭据登录，返回 Bearer 令牌并下发资源 Cookie。
pub(crate) async fn login(
    State(state): State<AppState>,
    connect_info: ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    _query: EmptyQuery,
    payload: Result<Json<LoginRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(payload) = payload.map_err(|_| body_rejection())?;
    let username = payload.username.trim().to_owned();
    if username.is_empty() || username.chars().count() > MAX_USERNAME_CHARS {
        return Err(field_error(
            "body",
            "username",
            "用户名不能为空且不能超过 50 个字符",
        ));
    }
    let origin = RequestOrigin::resolve_with_peer(
        connect_info.0,
        &uri,
        &headers,
        &state.security.trusted_proxies,
    );
    let client_ip = origin
        .client_ip
        .unwrap_or_else(|| connect_info.0.ip().to_canonical());
    let guard = match state.login_throttle.begin_attempt(client_ip, &username) {
        Ok(guard) => guard,
        Err(retry_after) => {
            return Err(ApiError::rate_limited(
                "登录尝试过于频繁，请稍后重试",
                Some(retry_after),
            ));
        }
    };
    if payload.password.chars().count() > MAX_LOGIN_PASSWORD_CHARS {
        guard.record_failure();
        return Err(ApiError::unauthorized("用户名或密码错误"));
    }

    let candidate = match state.users.get_by_name(&username).await {
        Ok(candidate) => candidate,
        // 未结算的 guard 在提前返回时由 Drop 自动释放预留名额。
        Err(error) => return Err(ApiError::internal(error)),
    };
    let verified_result: Result<bool, ApiError> = async {
        match candidate.as_ref() {
            Some(user) if user.is_active => match user.hashed_password.as_deref() {
                Some(password_hash) => {
                    verify_password_bounded(
                        &state,
                        payload.password.clone(),
                        password_hash.to_owned(),
                    )
                    .await
                }
                None => {
                    dummy_verify(&state, &payload.password).await?;
                    Ok(false)
                }
            },
            _ => {
                dummy_verify(&state, &payload.password).await?;
                Ok(false)
            }
        }
    }
    .await;
    let verified = match verified_result {
        Ok(verified) => verified,
        // 内部错误未结算：guard 被丢弃，自动释放预留名额。
        Err(error) => return Err(error),
    };
    let Some(user) = candidate.filter(|user| user.is_active && verified) else {
        guard.record_failure();
        return Err(ApiError::unauthorized("用户名或密码错误"));
    };
    if user.is_otp {
        // 密码已验证成功：清除失败记录并释放本次预留。
        guard.clear();
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "mfa_required",
            "账号已启用二次验证，当前版本暂不支持 OTP 登录",
        ));
    }
    guard.clear();

    let now = current_timestamp()?;
    let access_ttl = state
        .security
        .access_token_expire_minutes
        .saturating_mul(60);
    let resource_ttl = state.security.resource_token_expire_seconds;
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
        resource_ttl,
        now,
    )?;
    let secure = origin.is_secure;
    let cookie = resource_cookie_header(&resource_token, secure, resource_ttl)?;
    let response_body = TokenResponse {
        access_token,
        token_type: "Bearer",
        expires_in: access_ttl,
        user,
    };
    let mut response = (StatusCode::OK, Json(response_body)).into_response();
    response.headers_mut().insert(SET_COOKIE, cookie);
    Ok(response)
}

/// `POST /api/v1/auth/logout`：服务端原子撤销当前用户全部旧令牌并清除资源 Cookie。
///
/// 无凭据或凭据已失效时保持幂等：仍返回 204 并清除 Cookie；携带有效 Bearer 或
/// 资源 Cookie 时递增 `token_version`，使该用户此前签发的所有 JWT / Cookie 立即 401。
/// 若携带重复、非 UTF-8 或无效的显式认证头，则按 fail-closed 处理：仅清除 Cookie，
/// 不递增 `token_version`。
pub(crate) async fn logout(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
    headers: HeaderMap,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    if let Some(user) = authenticate_optional_headers(&headers, &state).await {
        state
            .users
            .bump_token_version(user.id)
            .await
            .map_err(ApiError::internal)?;
    }
    // axum 0.8 的 `ConnectInfo` 未实现 `OptionalFromRequestParts`；用 `Extension`
    // 包装等价读取扩展，嵌入 `build_app` 未注入 `ConnectInfo` 时返回 `None` 而非 500。
    let peer: Option<ConnectInfo<SocketAddr>> = peer.map(|Extension(info)| info);
    let peer = peer.map(|ConnectInfo(address)| address.ip());
    let secure =
        RequestOrigin::resolve(peer, &uri, &headers, &state.security.trusted_proxies).is_secure;
    let cookie = clear_resource_cookie_header(secure)?;
    let mut response = StatusCode::NO_CONTENT.into_response();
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
