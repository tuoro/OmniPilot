use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{FromRequestParts, Request, State};
use axum::http::header::{AUTHORIZATION, COOKIE, SET_COOKIE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Uri};
use axum::middleware::Next;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use omni_storage::User;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::ApiError;
use crate::state::{AppState, get_setting_cached};

/// 访问令牌用途：普通 JSON API 认证。
pub(crate) const PURPOSE_AUTHENTICATION: &str = "authentication";
/// 访问令牌用途：SSE/图片/流端点资源 Cookie。
pub(crate) const PURPOSE_RESOURCE: &str = "resource";
/// 资源 Cookie 名称。
pub(crate) const RESOURCE_COOKIE_NAME: &str = "omnipilot_resource";

const JWT_HEADER_JSON: &str = r#"{"alg":"HS256","typ":"JWT"}"#;

type HmacSha256 = Hmac<Sha256>;

/// 已签发的 JWT 载荷（Route A 精简字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TokenClaims {
    /// 过期时间（Unix 秒）。
    pub exp: u64,
    /// 签发时间（Unix 秒）。
    pub iat: u64,
    /// 用户 ID，编码为字符串；解码时兼容字符串或整数。
    #[serde(deserialize_with = "deserialize_subject")]
    pub sub: String,
    /// 用户名。
    pub username: String,
    /// 签发时的超级管理员标记。
    pub super_user: bool,
    /// 令牌用途：`authentication` 或 `resource`。
    pub purpose: String,
    /// 签发时的用户 `token_version`；服务端撤销旧令牌时递增。
    pub tv: i64,
}

/// 普通 JSON API 的已认证用户 Extractor。
///
/// 认证优先级严格为：`Authorization: Bearer` JWT，其次 `X-API-Key` 请求头，
/// 最后 `omnipilot_resource` HttpOnly Cookie。绝不接受 URL 查询串凭据。
/// 任一显式凭据存在但无效时立即返回 401，不回退到其它凭据。
#[derive(Debug, Clone)]
pub struct AuthUser {
    /// 当前已认证且激活的用户。
    pub user: User,
}

/// 要求当前用户为启用超级管理员的 Extractor；普通用户返回 403。
#[derive(Debug, Clone)]
pub struct Superuser {
    /// 当前已认证的超级管理员。
    pub user: User,
}

/// 仅接受 `omnipilot_resource` 资源 Cookie 的 Extractor，供 SSE/流端点使用。
#[derive(Debug, Clone)]
pub struct ResourceAuth {
    /// 资源令牌对应的激活用户。
    pub user: User,
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let user = authenticate_request(parts, state).await?;
        Ok(Self { user })
    }
}

impl FromRequestParts<AppState> for Superuser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let AuthUser { user } = AuthUser::from_request_parts(parts, state).await?;
        if !user.is_superuser {
            return Err(ApiError::forbidden("用户权限不足"));
        }
        Ok(Self { user })
    }
}

impl FromRequestParts<AppState> for ResourceAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = cookie_value(&parts.headers, RESOURCE_COOKIE_NAME)
            .ok_or_else(|| ApiError::unauthorized("资源令牌无效或已过期"))?;
        let now = current_timestamp()?;
        let claims = decode_and_verify(
            &token,
            &state.security.resource_secret_key,
            PURPOSE_RESOURCE,
            now,
        )
        .ok_or_else(|| ApiError::unauthorized("资源令牌无效或已过期"))?;
        let user = load_user_from_claims(&claims, state).await?;
        Ok(Self { user })
    }
}

async fn authenticate_request(parts: &Parts, state: &AppState) -> Result<User, ApiError> {
    if let Some(value) = parts.headers.get(AUTHORIZATION) {
        let token = value
            .to_str()
            .ok()
            .and_then(bearer_token)
            .ok_or_else(|| ApiError::unauthorized("令牌无效或已过期"))?;
        let now = current_timestamp()?;
        let claims = decode_and_verify(
            token,
            &state.security.secret_key,
            PURPOSE_AUTHENTICATION,
            now,
        )
        .ok_or_else(|| ApiError::unauthorized("令牌无效或已过期"))?;
        return load_user_from_claims(&claims, state).await;
    }

    if let Some(value) = parts.headers.get("x-api-key") {
        let candidate = value
            .to_str()
            .map_err(|_| ApiError::unauthorized("API 凭据校验不通过"))?;
        return authenticate_api_token(candidate, state).await;
    }

    if let Some(token) = cookie_value(&parts.headers, RESOURCE_COOKIE_NAME) {
        let now = current_timestamp()?;
        let claims = decode_and_verify(
            &token,
            &state.security.resource_secret_key,
            PURPOSE_RESOURCE,
            now,
        )
        .ok_or_else(|| ApiError::unauthorized("资源令牌无效或已过期"))?;
        return load_user_from_claims(&claims, state).await;
    }

    Err(ApiError::unauthorized("未认证"))
}

fn bearer_token(header: &str) -> Option<&str> {
    let (scheme, token) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return None;
    }
    Some(token)
}

async fn authenticate_api_token(candidate: &str, state: &AppState) -> Result<User, ApiError> {
    let stored = get_setting_cached(state, "auth.api_token")
        .await
        .map_err(ApiError::internal)?;
    let stored_token = match stored {
        Some(Value::String(token)) if !token.is_empty() => Some(token),
        _ => None,
    };
    let env_token = state
        .security
        .env_api_token
        .as_deref()
        .filter(|token| !token.is_empty());

    let mut matched = false;
    let candidate_bytes = candidate.as_bytes();
    for expected in [stored_token.as_deref(), env_token].into_iter().flatten() {
        matched |= bool::from(candidate_bytes.ct_eq(expected.as_bytes()));
    }
    if !matched {
        return Err(ApiError::unauthorized("API 凭据校验不通过"));
    }

    state
        .users
        .get_active_superuser()
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::unauthorized("用户不存在或已禁用"))
}

async fn load_user_from_claims(claims: &TokenClaims, state: &AppState) -> Result<User, ApiError> {
    let user_id = claims
        .sub
        .parse::<i64>()
        .map_err(|_| ApiError::unauthorized("令牌无效或已过期"))?;
    let user = state
        .users
        .get_by_id(user_id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::unauthorized("用户不存在"))?;
    if !user.is_active {
        return Err(ApiError::unauthorized("用户未激活"));
    }
    if claims.tv != user.token_version {
        return Err(ApiError::unauthorized("令牌身份已失效"));
    }
    if claims.username != user.name || claims.super_user != user.is_superuser {
        return Err(ApiError::unauthorized("令牌身份已失效"));
    }
    Ok(user)
}

/// 可选认证：供 logout 等服务端撤销端点使用；无凭据或凭据失效时返回 `None`，
/// 绝不返回错误（仍允许调用方清除 Cookie）。
pub(crate) async fn authenticate_optional_headers(
    headers: &HeaderMap,
    state: &AppState,
) -> Option<User> {
    let bearer_user = match headers.get(AUTHORIZATION) {
        Some(value) => authenticate_bearer_optional(value, state).await,
        None => None,
    };
    if let Some(user) = bearer_user {
        return Some(user);
    }
    let token = cookie_value(headers, RESOURCE_COOKIE_NAME)?;
    let now = current_timestamp().ok()?;
    let claims = decode_and_verify(
        &token,
        &state.security.resource_secret_key,
        PURPOSE_RESOURCE,
        now,
    )?;
    load_user_from_claims(&claims, state).await.ok()
}

async fn authenticate_bearer_optional(value: &HeaderValue, state: &AppState) -> Option<User> {
    let token = value.to_str().ok().and_then(bearer_token)?;
    let now = current_timestamp().ok()?;
    let claims = decode_and_verify(
        token,
        &state.security.secret_key,
        PURPOSE_AUTHENTICATION,
        now,
    )?;
    load_user_from_claims(&claims, state).await.ok()
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(COOKIE)?.to_str().ok()?;
    for pair in raw.split(';') {
        let pair = pair.trim();
        if let Some((key, value)) = pair.split_once('=') {
            if key.trim() == name {
                return Some(value.trim().to_owned());
            }
        }
    }
    None
}

/// 返回当前 Unix 秒时间戳。
pub(crate) fn current_timestamp() -> Result<u64, ApiError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(ApiError::internal)
}

/// 为指定用户签发 HS256 JWT。
pub(crate) fn issue_token(
    user: &User,
    purpose: &str,
    secret: &str,
    ttl_seconds: u64,
    now: u64,
) -> Result<String, ApiError> {
    let claims = TokenClaims {
        exp: now.saturating_add(ttl_seconds),
        iat: now,
        sub: user.id.to_string(),
        username: user.name.clone(),
        super_user: user.is_superuser,
        purpose: purpose.to_owned(),
        tv: user.token_version,
    };
    sign_claims(&claims, secret)
}

fn sign_claims(claims: &TokenClaims, secret: &str) -> Result<String, ApiError> {
    let header = URL_SAFE_NO_PAD.encode(JWT_HEADER_JSON);
    let payload_json = serde_json::to_vec(claims).map_err(ApiError::internal)?;
    let payload = URL_SAFE_NO_PAD.encode(payload_json);
    let signing_input = format!("{header}.{payload}");
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).map_err(ApiError::internal)?;
    mac.update(signing_input.as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    Ok(format!("{signing_input}.{signature}"))
}

/// 校验 HS256 JWT 的签名、用途与过期时间。
pub(crate) fn decode_and_verify(
    token: &str,
    secret: &str,
    expected_purpose: &str,
    now: u64,
) -> Option<TokenClaims> {
    let mut segments = token.split('.');
    let header = segments.next()?;
    let payload = segments.next()?;
    let signature = segments.next()?;
    if segments.next().is_some() {
        return None;
    }

    let header_bytes = URL_SAFE_NO_PAD.decode(header).ok()?;
    let header_value: Value = serde_json::from_slice(&header_bytes).ok()?;
    if header_value.get("alg").and_then(Value::as_str) != Some("HS256") {
        return None;
    }

    let signing_input = format!("{header}.{payload}");
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(signing_input.as_bytes());
    let signature_bytes = URL_SAFE_NO_PAD.decode(signature).ok()?;
    mac.verify_slice(&signature_bytes).ok()?;

    let payload_bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let payload_value: Value = serde_json::from_slice(&payload_bytes).ok()?;
    if payload_value.as_object().is_some_and(|object| {
        object.contains_key("agent_authorization_id") || object.contains_key("level")
    }) {
        return None;
    }
    let claims: TokenClaims = serde_json::from_value(payload_value).ok()?;
    if claims.purpose != expected_purpose || claims.exp <= now {
        return None;
    }
    Some(claims)
}

/// 构造资源 Cookie 头；HTTPS 或 `X-Forwarded-Proto: https` 时追加 `Secure`。
pub(crate) fn resource_cookie_header(
    token: &str,
    secure: bool,
    max_age_seconds: u64,
) -> Result<HeaderValue, ApiError> {
    let secure_attribute = if secure { "; Secure" } else { "" };
    let value = format!(
        "{RESOURCE_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_seconds}{secure_attribute}"
    );
    HeaderValue::from_str(&value).map_err(ApiError::internal)
}

/// 构造清除资源 Cookie 的 `Set-Cookie` 头。
pub(crate) fn clear_resource_cookie_header(secure: bool) -> Result<HeaderValue, ApiError> {
    let secure_attribute = if secure { "; Secure" } else { "" };
    let value = format!(
        "{RESOURCE_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{secure_attribute}"
    );
    HeaderValue::from_str(&value).map_err(ApiError::internal)
}

/// 根据请求 URI scheme 或 `X-Forwarded-Proto` 判断是否应按 HTTPS 下发安全 Cookie。
pub(crate) fn request_is_secure(uri: &Uri, headers: &HeaderMap) -> bool {
    if uri
        .scheme_str()
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"))
    {
        return true;
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
}

/// 认证中间件：仅对携带有效 Bearer JWT 的请求检查资源 Cookie，必要时重签
/// 并追加 `Set-Cookie`。缺失/无效/身份不匹配/剩余 TTL 小于三分之一时刷新；
/// API Key 与 Cookie-only 请求不受影响。
pub(crate) async fn refresh_resource_cookie(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let Ok(now) = current_timestamp() else {
        return next.run(request).await;
    };
    let bearer = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token)
        .map(str::to_owned);
    let Some(token) = bearer else {
        return next.run(request).await;
    };
    let Some(claims) = decode_and_verify(
        &token,
        &state.security.secret_key,
        PURPOSE_AUTHENTICATION,
        now,
    ) else {
        return next.run(request).await;
    };
    let Ok(user) = load_user_from_claims(&claims, &state).await else {
        return next.run(request).await;
    };

    let ttl = state.security.resource_token_expire_seconds;
    let current_cookie = cookie_value(request.headers(), RESOURCE_COOKIE_NAME);
    let needs_refresh = match current_cookie.as_deref() {
        Some(cookie) => match decode_and_verify(
            cookie,
            &state.security.resource_secret_key,
            PURPOSE_RESOURCE,
            now,
        ) {
            Some(resource_claims) => {
                let identity_matches = resource_claims.sub == user.id.to_string()
                    && resource_claims.username == user.name
                    && resource_claims.super_user == user.is_superuser
                    && resource_claims.tv == user.token_version;
                let remaining = resource_claims.exp.saturating_sub(now);
                !identity_matches || remaining.saturating_mul(3) < ttl
            }
            None => true,
        },
        None => true,
    };
    let secure = request_is_secure(request.uri(), request.headers());
    let mut response = next.run(request).await;
    if needs_refresh && !response.headers().contains_key(SET_COOKIE) {
        if let Ok(resource_token) = issue_token(
            &user,
            PURPOSE_RESOURCE,
            &state.security.resource_secret_key,
            ttl,
            now,
        ) {
            if let Ok(cookie) = resource_cookie_header(&resource_token, secure, ttl) {
                response.headers_mut().append(SET_COOKIE, cookie);
            }
        }
    }
    response
}

fn deserialize_subject<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    struct SubjectVisitor;

    impl serde::de::Visitor<'_> for SubjectVisitor {
        type Value = String;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a user id string or non-negative integer")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(value.to_owned())
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(value)
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(value.to_string())
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            if value < 0 {
                return Err(E::custom("user id must be non-negative"));
            }
            Ok(value.to_string())
        }
    }

    deserializer.deserialize_any(SubjectVisitor)
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;
    use base64::Engine as _;
    use hmac::Mac as _;

    use super::{
        PURPOSE_AUTHENTICATION, PURPOSE_RESOURCE, RESOURCE_COOKIE_NAME, TokenClaims,
        clear_resource_cookie_header, decode_and_verify, issue_token, resource_cookie_header,
    };
    use omni_storage::User;
    use serde_json::json;

    fn user() -> User {
        User {
            id: 7,
            name: "alice".to_owned(),
            email: None,
            hashed_password: None,
            is_active: true,
            is_superuser: true,
            avatar: None,
            is_otp: false,
            otp_secret: None,
            token_version: 1,
        }
    }

    #[test]
    fn token_round_trip_and_purpose_expiry_enforced() {
        let token = issue_token(
            &user(),
            PURPOSE_AUTHENTICATION,
            "secret-key-0123456789abcdef",
            60,
            100,
        )
        .expect("token issues");
        let claims = decode_and_verify(
            &token,
            "secret-key-0123456789abcdef",
            PURPOSE_AUTHENTICATION,
            100,
        )
        .expect("token verifies");
        assert_eq!(claims.sub, "7");
        assert_eq!(claims.username, "alice");
        assert!(claims.super_user);
        assert_eq!(claims.tv, 1);
        assert!(
            decode_and_verify(&token, "secret-key-0123456789abcdef", PURPOSE_RESOURCE, 100)
                .is_none()
        );
        assert!(
            decode_and_verify(
                &token,
                "secret-key-0123456789abcdef",
                PURPOSE_AUTHENTICATION,
                160
            )
            .is_none()
        );
        assert!(
            decode_and_verify(
                &token,
                "wrong-secret-key-0123456789",
                PURPOSE_AUTHENTICATION,
                100
            )
            .is_none()
        );
    }

    #[test]
    fn legacy_claims_are_rejected() {
        let secret = "secret-key-0123456789abcdef";
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({
                "exp": 200,
                "iat": 100,
                "sub": "7",
                "username": "alice",
                "super_user": true,
                "level": 1,
                "purpose": "authentication"
            }))
            .expect("json"),
        );
        let signing_input = format!("{header}.{payload}");
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).expect("mac");
        hmac::Mac::update(&mut mac, signing_input.as_bytes());
        let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(hmac::Mac::finalize(mac).into_bytes());
        let token = format!("{signing_input}.{signature}");
        assert!(decode_and_verify(&token, secret, PURPOSE_AUTHENTICATION, 100).is_none());
    }

    #[test]
    fn resource_cookie_is_httponly_samesite_and_secure_aware() {
        let plain = resource_cookie_header("abc", false, 90).expect("cookie");
        let secure = resource_cookie_header("abc", true, 90).expect("cookie");
        let plain = plain.to_str().expect("ascii");
        let secure = secure.to_str().expect("ascii");
        assert!(plain.starts_with(&format!("{RESOURCE_COOKIE_NAME}=abc;")));
        assert!(plain.contains("HttpOnly"));
        assert!(plain.contains("SameSite=Lax"));
        assert!(plain.contains("Max-Age=90"));
        assert!(!plain.to_ascii_lowercase().contains("; secure"));
        assert!(secure.to_ascii_lowercase().contains("; secure"));
        let cleared = clear_resource_cookie_header(false).expect("cookie");
        assert!(cleared.to_str().expect("ascii").contains("Max-Age=0"));
        assert_eq!(RESOURCE_COOKIE_NAME, "omnipilot_resource");
        let _ = HeaderValue::from_static("x");
        let _: Option<TokenClaims> = None;
    }
}
