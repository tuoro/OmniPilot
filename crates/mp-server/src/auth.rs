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
use mp_storage::User;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::ApiError;
use crate::state::{AppState, get_config_cached};

/// 访问令牌用途：普通 JSON API 认证。
pub(crate) const PURPOSE_AUTHENTICATION: &str = "authentication";
/// 访问令牌用途：SSE/图片/流端点资源 Cookie。
pub(crate) const PURPOSE_RESOURCE: &str = "resource";
/// 资源 Cookie 名称，与上游 `PROJECT_NAME` 默认值一致。
pub(crate) const RESOURCE_COOKIE_NAME: &str = "MoviePilot";
/// Phase 1 的权限等级默认值。
pub(crate) const TOKEN_LEVEL: u32 = 1;

const JWT_HEADER_JSON: &str = r#"{"alg":"HS256","typ":"JWT"}"#;

type HmacSha256 = Hmac<Sha256>;

/// 已签发的 JWT 载荷，字段与上游 `TokenPayload` 对齐。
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
    /// 权限级别。
    pub level: u32,
    /// 令牌用途：`authentication` 或 `resource`。
    pub purpose: String,
    /// 上游渠道授权 ID；Phase 1 不接受该字段，普通签发始终省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_authorization_id: Option<String>,
}

/// 普通 JSON API 的已认证用户 Extractor。
///
/// 认证优先级严格为：`Authorization: Bearer` JWT，其次 `X-API-KEY`/`?apikey=`，
/// 最后 `?token=`。JWT 存在但无效时立即返回 401，绝不回退到 API Key 或 Token；
/// 仅携带资源 Cookie 的请求不会被该 Extractor 接受。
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

/// 仅接受 `MoviePilot` 资源 Cookie 的 Extractor，供后续 SSE/图片/流端点复用。
///
/// 普通 JSON API 不应使用该 Extractor。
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
            .and_then(|header| bearer_token(header))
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

    if let Some(candidate) = credential_from_header_or_query(parts, "x-api-key", "apikey") {
        return authenticate_api_token(&candidate, state).await;
    }
    if let Some(candidate) = query_param(&parts.uri, "token") {
        return authenticate_api_token(&candidate, state).await;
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

fn credential_from_header_or_query(
    parts: &Parts,
    header_name: &str,
    query_name: &str,
) -> Option<String> {
    if let Some(value) = parts.headers.get(header_name) {
        match value.to_str() {
            Ok(text) if !text.is_empty() => return Some(text.to_owned()),
            Ok(_) => {}
            Err(_) => return Some(String::new()),
        }
    }
    query_param(&parts.uri, query_name)
}

fn query_param(uri: &Uri, name: &str) -> Option<String> {
    let query = uri.query()?;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(raw_key) == name {
            return Some(percent_decode(raw_value));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                if let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
                {
                    output.push(high * 16 + low);
                    index += 3;
                } else {
                    output.push(b'%');
                    index += 1;
                }
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

async fn authenticate_api_token(candidate: &str, state: &AppState) -> Result<User, ApiError> {
    let stored = get_config_cached(state, "API_TOKEN")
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
    if claims.username != user.name || claims.super_user != user.is_superuser {
        return Err(ApiError::unauthorized("令牌身份已失效"));
    }
    Ok(user)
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
        level: TOKEN_LEVEL,
        purpose: purpose.to_owned(),
        agent_authorization_id: None,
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
    if payload_value
        .as_object()
        .is_some_and(|object| object.contains_key("agent_authorization_id"))
    {
        return None;
    }
    let claims: TokenClaims = serde_json::from_value(payload_value).ok()?;
    if claims.purpose != expected_purpose || claims.exp <= now {
        return None;
    }
    Some(claims)
}

/// 构造资源 Cookie 头；HTTPS 或 `X-Forwarded-Proto: https` 时追加 `Secure`。
pub(crate) fn resource_cookie_header(token: &str, secure: bool) -> Result<HeaderValue, ApiError> {
    let secure_attribute = if secure { "; Secure" } else { "" };
    let value =
        format!("{RESOURCE_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/{secure_attribute}");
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
                    && resource_claims.super_user == user.is_superuser;
                let remaining = resource_claims.exp.saturating_sub(now);
                !identity_matches || remaining.saturating_mul(3) < ttl
            }
            None => true,
        },
        None => true,
    };
    let secure = request_is_secure(request.uri(), request.headers());
    let mut response = next.run(request).await;
    // 处理器（如登录）已下发资源 Cookie 时，不再追加基于旧 Bearer 身份刷新出的
    // Set-Cookie，避免同名 Cookie 被旧账号身份覆盖。
    if needs_refresh && !response.headers().contains_key(SET_COOKIE) {
        if let Ok(resource_token) = issue_token(
            &user,
            PURPOSE_RESOURCE,
            &state.security.resource_secret_key,
            ttl,
            now,
        ) {
            if let Ok(cookie) = resource_cookie_header(&resource_token, secure) {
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
    use base64::Engine as _;
    use hmac::Mac as _;
    use mp_storage::User;
    use serde_json::json;

    use super::{
        PURPOSE_AUTHENTICATION, PURPOSE_RESOURCE, TokenClaims, cookie_value, decode_and_verify,
        issue_token, sign_claims,
    };

    fn sample_user() -> User {
        User {
            id: 7,
            name: "alice".to_owned(),
            email: None,
            hashed_password: Some("hidden".to_owned()),
            is_active: true,
            is_superuser: true,
            avatar: None,
            is_otp: false,
            otp_secret: Some("hidden".to_owned()),
            permissions: json!({}),
            settings: json!({}),
        }
    }

    #[test]
    fn issued_token_round_trips_and_encodes_subject_as_string() {
        let user = sample_user();
        let token = issue_token(&user, PURPOSE_AUTHENTICATION, "secret-key", 3600, 1_000)
            .expect("token is issued");
        let claims = decode_and_verify(&token, "secret-key", PURPOSE_AUTHENTICATION, 1_000)
            .expect("token verifies");
        assert_eq!(claims.sub, "7");
        assert_eq!(claims.username, "alice");
        assert!(claims.super_user);
        assert_eq!(claims.level, 1);
        assert_eq!(claims.exp, 4_600);
        assert_eq!(claims.iat, 1_000);
        assert_eq!(claims.purpose, PURPOSE_AUTHENTICATION);

        let payload_segment = token.split('.').nth(1).expect("payload segment exists");
        let payload: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload_segment)
                .expect("payload is base64url"),
        )
        .expect("payload is JSON");
        assert_eq!(payload["sub"], "7");
        assert_eq!(payload["purpose"], "authentication");
        assert!(payload.get("agent_authorization_id").is_none());
    }

    #[test]
    fn token_validation_rejects_expired_wrong_purpose_and_tampering() {
        let user = sample_user();
        let token = issue_token(&user, PURPOSE_AUTHENTICATION, "secret-key", 60, 1_000)
            .expect("token is issued");
        assert!(decode_and_verify(&token, "secret-key", PURPOSE_AUTHENTICATION, 1_060).is_none());
        assert!(decode_and_verify(&token, "secret-key", PURPOSE_RESOURCE, 1_000).is_none());
        assert!(decode_and_verify(&token, "other-secret", PURPOSE_AUTHENTICATION, 1_000).is_none());
        let tampered = format!("{token}x");
        assert!(
            decode_and_verify(&tampered, "secret-key", PURPOSE_AUTHENTICATION, 1_000).is_none()
        );

        let resource = issue_token(&user, PURPOSE_RESOURCE, "resource-key", 60, 1_000)
            .expect("resource token is issued");
        assert!(decode_and_verify(&resource, "resource-key", PURPOSE_RESOURCE, 1_000).is_some());
        assert!(
            decode_and_verify(&resource, "resource-key", PURPOSE_AUTHENTICATION, 1_000).is_none()
        );
    }

    #[test]
    fn numeric_subject_is_accepted_for_upstream_compatibility() {
        let claims = TokenClaims {
            exp: 2_000,
            iat: 1_000,
            sub: "42".to_owned(),
            username: "bob".to_owned(),
            super_user: false,
            level: 1,
            purpose: PURPOSE_AUTHENTICATION.to_owned(),
            agent_authorization_id: None,
        };
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).expect("claims encode"));
        let signing_input = format!("{header}.{payload}");
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(b"secret-key")
            .expect("hmac key is accepted");
        hmac::Mac::update(&mut mac, signing_input.as_bytes());
        let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(hmac::Mac::finalize(mac).into_bytes());
        let token = format!("{signing_input}.{signature}");
        let decoded = decode_and_verify(&token, "secret-key", PURPOSE_AUTHENTICATION, 1_000)
            .expect("numeric subject verifies");
        assert_eq!(decoded.sub, "42");
    }

    #[test]
    fn sign_claims_keeps_expected_header_algorithm() {
        let claims = TokenClaims {
            exp: 2_000,
            iat: 1_000,
            sub: "1".to_owned(),
            username: "admin".to_owned(),
            super_user: true,
            level: 1,
            purpose: PURPOSE_AUTHENTICATION.to_owned(),
            agent_authorization_id: None,
        };
        let token = sign_claims(&claims, "secret-key").expect("token is signed");
        let header = token.split('.').next().expect("header segment exists");
        let header_json: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(header)
                .expect("header is base64url"),
        )
        .expect("header is JSON");
        assert_eq!(header_json["alg"], "HS256");
        assert_eq!(header_json["typ"], "JWT");
    }

    #[test]
    fn cookie_parser_reads_named_cookie_only() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_static("theme=dark; MoviePilot=abc.def.ghi; other=1"),
        );
        assert_eq!(
            cookie_value(&headers, "MoviePilot"),
            Some("abc.def.ghi".to_owned())
        );
        assert_eq!(cookie_value(&headers, "missing"), None);
    }

    #[tokio::test]
    async fn resource_auth_extractor_accepts_only_valid_resource_cookie() {
        use axum::extract::FromRequestParts as _;
        use mp_core::AppConfig;
        use mp_storage::NewUser;

        use super::{
            PURPOSE_AUTHENTICATION, PURPOSE_RESOURCE, ResourceAuth, current_timestamp, issue_token,
        };
        use crate::state::init_state;

        let dir = std::env::temp_dir().join(format!(
            "omnipilot-resource-auth-{}-{}",
            std::process::id(),
            current_timestamp().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("test temp dir is created");
        let config = AppConfig {
            data_dir: dir.clone(),
            ..AppConfig::default()
        };
        let state = init_state(config).await.expect("state initializes");
        let user = state
            .users
            .create(&NewUser {
                name: "admin".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: true,
                avatar: None,
                is_otp: false,
                otp_secret: None,
                permissions: json!({}),
                settings: json!({}),
            })
            .await
            .expect("admin user is created");
        let now = current_timestamp().expect("timestamp is available");
        let resource_token = issue_token(
            &user,
            PURPOSE_RESOURCE,
            &state.security.resource_secret_key,
            60,
            now,
        )
        .expect("resource token is issued");
        let authentication_token = issue_token(
            &user,
            PURPOSE_AUTHENTICATION,
            &state.security.secret_key,
            60,
            now,
        )
        .expect("authentication token is issued");

        let request = axum::http::Request::builder()
            .uri("/")
            .body(())
            .expect("request builds");
        let (mut parts, _) = request.into_parts();
        parts.headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str(&format!("MoviePilot={resource_token}"))
                .expect("cookie header is valid"),
        );
        let authenticated = ResourceAuth::from_request_parts(&mut parts, &state)
            .await
            .expect("resource cookie is accepted");
        assert_eq!(authenticated.user.id, user.id);

        let request = axum::http::Request::builder()
            .uri("/")
            .body(())
            .expect("request builds");
        let (mut parts, _) = request.into_parts();
        assert!(
            ResourceAuth::from_request_parts(&mut parts, &state)
                .await
                .is_err()
        );

        let request = axum::http::Request::builder()
            .uri("/")
            .body(())
            .expect("request builds");
        let (mut parts, _) = request.into_parts();
        parts.headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str(&format!("MoviePilot={authentication_token}"))
                .expect("cookie header is valid"),
        );
        assert!(
            ResourceAuth::from_request_parts(&mut parts, &state)
                .await
                .is_err()
        );

        state.db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn query_parameter_parser_handles_percent_encoding_and_unrelated_params() {
        use super::query_param;
        let uri: axum::http::Uri = "/path?bad=%ZZ&other&token=abc%2Bdef+ghi&apikey=my%20key%2F1"
            .parse()
            .expect("uri parses");
        assert_eq!(query_param(&uri, "token").as_deref(), Some("abc+def ghi"));
        assert_eq!(query_param(&uri, "apikey").as_deref(), Some("my key/1"));
        assert_eq!(query_param(&uri, "missing"), None);
    }

    #[test]
    fn tokens_with_agent_authorization_key_are_rejected_even_when_null() {
        let user = sample_user();
        let token = issue_token(&user, PURPOSE_AUTHENTICATION, "secret-key", 3600, 1_000)
            .expect("token is issued");
        let mut segments = token.split('.');
        let header = segments.next().expect("header");
        let payload = segments.next().expect("payload");
        assert!(segments.next().is_some());
        let mut payload_value: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload)
                .expect("payload decodes"),
        )
        .expect("payload parses");
        for agent_value in [serde_json::json!("agent-1"), serde_json::Value::Null] {
            payload_value["agent_authorization_id"] = agent_value;
            let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(&payload_value).expect("payload encodes"));
            let signing_input = format!("{header}.{encoded}");
            let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(b"secret-key")
                .expect("hmac key is accepted");
            hmac::Mac::update(&mut mac, signing_input.as_bytes());
            let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(hmac::Mac::finalize(mac).into_bytes());
            let forged = format!("{signing_input}.{signature}");
            assert!(
                decode_and_verify(&forged, "secret-key", PURPOSE_AUTHENTICATION, 1_000).is_none()
            );
        }
    }

    #[test]
    fn request_secure_detection_uses_scheme_or_forwarded_proto() {
        use super::request_is_secure;
        let mut headers = axum::http::HeaderMap::new();
        let plain: axum::http::Uri = "http://example.test/api".parse().expect("uri parses");
        assert!(!request_is_secure(&plain, &headers));
        let secure: axum::http::Uri = "https://example.test/api".parse().expect("uri parses");
        assert!(request_is_secure(&secure, &headers));
        headers.insert(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("https, http"),
        );
        assert!(request_is_secure(&plain, &headers));
        headers.insert(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("http"),
        );
        assert!(!request_is_secure(&plain, &headers));
    }

    #[test]
    fn secure_cookie_flag_is_appended_only_when_requested() {
        use super::resource_cookie_header;
        let plain = resource_cookie_header("abc", false).expect("cookie builds");
        let secure = resource_cookie_header("abc", true).expect("cookie builds");
        let plain = plain.to_str().expect("cookie is ascii");
        let secure = secure.to_str().expect("cookie is ascii");
        assert!(!plain.to_ascii_lowercase().contains("secure"));
        assert!(secure.to_ascii_lowercase().contains("; secure"));
        assert!(secure.contains("HttpOnly") || secure.contains("HttpOnly"));
        assert!(secure.contains("Path=/"));
    }
}
