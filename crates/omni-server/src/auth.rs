use std::net::{IpAddr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::header::{AUTHORIZATION, COOKIE, SET_COOKIE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Uri};
use axum::middleware::Next;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use omni_core::TrustedProxies;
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

/// 单个请求头的 fail-closed 解析结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SingleHeader<'a> {
    /// 请求头不存在。
    Absent,
    /// 恰好存在一个且值为合法 UTF-8。
    Single(&'a str),
    /// 存在多个同名头或值不是合法 UTF-8。
    Invalid,
}

/// 按“恰好一个且 UTF-8 合法”的语义读取请求头；重复头或非 UTF-8 一律视为
/// [`SingleHeader::Invalid`]，调用方必须 fail-closed，绝不挑选其中一个值。
pub(crate) fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> SingleHeader<'a> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (None, _) => SingleHeader::Absent,
        (Some(value), None) => match value.to_str() {
            Ok(text) => SingleHeader::Single(text),
            Err(_) => SingleHeader::Invalid,
        },
        _ => SingleHeader::Invalid,
    }
}

/// 校验 API Token：16–256 个可见 ASCII 字符（`0x21..=0x7E`），不允许空白、
/// 控制字符或非 ASCII，确保可直接作为 HTTP `X-API-Key` 请求头值。
pub(crate) fn validate_api_token(raw: &str) -> Result<(), &'static str> {
    if !(16..=256).contains(&raw.len()) {
        return Err("API Token 长度须为 16 至 256 个 ASCII 字符");
    }
    if raw.bytes().any(|byte| !(0x21..=0x7E).contains(&byte)) {
        return Err("API Token 不能包含空白、控制字符或非 ASCII 字符");
    }
    Ok(())
}

/// 经可信代理边界解析后的请求来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RequestOrigin {
    /// 归一化后的客户端 IP；无直连地址时为 `None`。
    pub(crate) client_ip: Option<IpAddr>,
    /// 是否应按 HTTPS 处理（决定资源 Cookie 的 `Secure` 属性）。
    pub(crate) is_secure: bool,
}

impl RequestOrigin {
    /// 从可选直连地址、请求 URI 与请求头解析来源。
    ///
    /// `X-Forwarded-For` 与 `X-Forwarded-Proto` 仅在 `peer` 命中
    /// [`TrustedProxies`] 时才被采信；否则完全忽略（fail-closed）。
    pub(crate) fn resolve(
        peer: Option<IpAddr>,
        uri: &Uri,
        headers: &HeaderMap,
        trusted: &TrustedProxies,
    ) -> Self {
        // 保留原始字节逐头逆序解析：左侧伪造的非 UTF-8 XFF 头不应影响右侧
        // 可信代理追加的合法客户端 IP；只有真正走到脏头时才停止并回退 current。
        let xff_values: Vec<&[u8]> = headers
            .get_all("x-forwarded-for")
            .iter()
            .map(HeaderValue::as_bytes)
            .collect();
        let client_ip = peer.map(|peer| trusted.resolve_client_ip_bytes(peer, &xff_values));
        let is_secure = is_secure_origin(peer, uri, headers, trusted);
        Self {
            client_ip,
            is_secure,
        }
    }

    /// 从确定的 `SocketAddr` 解析来源。
    pub(crate) fn resolve_with_peer(
        peer: SocketAddr,
        uri: &Uri,
        headers: &HeaderMap,
        trusted: &TrustedProxies,
    ) -> Self {
        Self::resolve(Some(peer.ip()), uri, headers, trusted)
    }
}

fn is_secure_origin(
    peer: Option<IpAddr>,
    uri: &Uri,
    headers: &HeaderMap,
    trusted: &TrustedProxies,
) -> bool {
    if uri
        .scheme_str()
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"))
    {
        return true;
    }
    let Some(peer) = peer else {
        return false;
    };
    if !trusted.is_trusted(peer) {
        return false;
    }
    let mut tokens: Vec<&str> = Vec::new();
    for value in headers.get_all("x-forwarded-proto").iter() {
        let Ok(raw) = value.to_str() else {
            return false;
        };
        for token in raw.split(',') {
            if tokens.len() >= 16 {
                return false;
            }
            tokens.push(token.trim());
        }
    }
    if tokens.is_empty() {
        return false;
    }
    if !tokens
        .iter()
        .all(|token| token.eq_ignore_ascii_case("http") || token.eq_ignore_ascii_case("https"))
    {
        return false;
    }
    // `X-Forwarded-For` 与 `X-Forwarded-Proto` 必须按同一套可信代理边界解析：
    // 右起可信跳数包含直连 `peer` 本身以及连续的受信 XFF 跳。
    // - 单个 XFP token：按覆盖模式处理（标准反向代理会覆盖为单值，多级
    //   CDN→Nginx 链中内层代理也会转发外层单一值），直接采用该 token；
    // - 多个 XFP token：取 `tokens[len - trusted_hops]`，忽略客户端在左侧
    //   伪造的 token；若 `trusted_hops > tokens.len()`（追加链短于可信 XFF
    //   跳链），无法定位可信 token，fail-closed 返回 false，绝不回退到最左端。
    let xff_values: Vec<&[u8]> = headers
        .get_all("x-forwarded-for")
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    let trusted_hops = trusted.trusted_proxy_hops(peer, &xff_values);
    let selected = if tokens.len() == 1 {
        tokens.first()
    } else if trusted_hops > tokens.len() {
        return false;
    } else {
        tokens.get(tokens.len() - trusted_hops)
    };
    selected.is_some_and(|token| token.eq_ignore_ascii_case("https"))
}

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
/// 认证优先级严格为：`Authorization: Bearer` JWT，其次 `X-API-Key` 请求头。
/// 绝不接受 `omnipilot_resource` 资源 Cookie 或 URL 查询串凭据（资源 Cookie
/// 仅供 [`ResourceAuth`] / [`ResourceCookieAuth`] 的只读资源与 SSE 端点使用）。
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

/// 资源访问 Extractor：支持 `Authorization: Bearer` 访问令牌与 `omnipilot_resource`
/// 资源 Cookie（显式 Bearer 无效时 fail-closed，不回退 Cookie；本端点不接受 `X-API-Key`，
/// 出现任意 `X-API-Key`（含重复/非 UTF-8/无效）一律 401，不回退 Cookie），供封面等资源端点使用。
/// 经 Cookie 认证时还要求 `Sec-Fetch-Site` 缺失或为 `same-origin` / `none`，
/// `cross-site` 与 `same-site` 一律 403。
#[derive(Debug, Clone)]
pub struct ResourceAuth {
    /// 令牌对应的激活用户。
    pub user: User,
}

/// 仅接受 `omnipilot_resource` 资源 Cookie 的 Extractor，供 SSE/流端点使用。
/// 经 Cookie 认证时要求 `Sec-Fetch-Site` 缺失或为 `same-origin` / `none`，
/// `cross-site` 与 `same-site` 一律 403。
#[derive(Debug, Clone)]
pub struct ResourceCookieAuth {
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
        let api_key = single_header(&parts.headers, "x-api-key");
        if !matches!(api_key, SingleHeader::Absent) {
            return Err(ApiError::unauthorized("API 凭据校验不通过"));
        }
        let authorization = single_header(&parts.headers, AUTHORIZATION.as_str());
        if matches!(authorization, SingleHeader::Invalid) {
            return Err(ApiError::unauthorized("令牌无效或已过期"));
        }
        if let SingleHeader::Single(value) = authorization {
            let token =
                bearer_token(value).ok_or_else(|| ApiError::unauthorized("令牌无效或已过期"))?;
            let now = current_timestamp()?;
            let claims = decode_and_verify(
                token,
                &state.security.secret_key,
                PURPOSE_AUTHENTICATION,
                now,
            )
            .ok_or_else(|| ApiError::unauthorized("令牌无效或已过期"))?;
            let user = load_user_from_claims(&claims, state).await?;
            return Ok(Self { user });
        }
        let user = resource_cookie_user(&parts.headers, state).await?;
        Ok(Self { user })
    }
}

impl FromRequestParts<AppState> for ResourceCookieAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let user = resource_cookie_user(&parts.headers, state).await?;
        Ok(Self { user })
    }
}

async fn resource_cookie_user(headers: &HeaderMap, state: &AppState) -> Result<User, ApiError> {
    let token = cookie_value(headers, RESOURCE_COOKIE_NAME)
        .ok_or_else(|| ApiError::unauthorized("资源令牌无效或已过期"))?;
    if !resource_cookie_fetch_site_allowed(headers) {
        return Err(ApiError::forbidden("跨站请求禁止使用资源 Cookie"));
    }
    let now = current_timestamp()?;
    let claims = decode_and_verify(
        &token,
        &state.security.resource_secret_key,
        PURPOSE_RESOURCE,
        now,
    )
    .ok_or_else(|| ApiError::unauthorized("资源令牌无效或已过期"))?;
    load_user_from_claims(&claims, state).await
}

/// 资源 Cookie 只允许同源（`same-origin`）或无来源（`none`）的浏览器请求，
/// 以及不带 `Sec-Fetch-Site` 的非浏览器客户端；`cross-site`、`same-site`、
/// 重复头、非 UTF-8 值与未知值一律拒绝，避免兄弟子域滥用资源 Cookie。
fn resource_cookie_fetch_site_allowed(headers: &HeaderMap) -> bool {
    match single_header(headers, "sec-fetch-site") {
        SingleHeader::Absent => true,
        SingleHeader::Single(value) => {
            let value = value.trim();
            value.eq_ignore_ascii_case("same-origin") || value.eq_ignore_ascii_case("none")
        }
        SingleHeader::Invalid => false,
    }
}

async fn authenticate_request(parts: &Parts, state: &AppState) -> Result<User, ApiError> {
    let bearer_header = single_header(&parts.headers, AUTHORIZATION.as_str());
    let api_key_header = single_header(&parts.headers, "x-api-key");
    if matches!(bearer_header, SingleHeader::Invalid) {
        return Err(ApiError::unauthorized("令牌无效或已过期"));
    }
    if matches!(api_key_header, SingleHeader::Invalid) {
        return Err(ApiError::unauthorized("API 凭据校验不通过"));
    }
    match (bearer_header, api_key_header) {
        (SingleHeader::Single(value), SingleHeader::Single(candidate)) => {
            // 同时携带 Bearer 与 X-API-Key 时两种显式凭据都必须有效；
            // 任一无效立即拒绝，绝不静默忽略 X-API-Key 或回退到其它凭据。
            authenticate_api_token(candidate, state).await?;
            return authenticate_bearer(value, state).await;
        }
        (SingleHeader::Single(value), SingleHeader::Absent) => {
            return authenticate_bearer(value, state).await;
        }
        (SingleHeader::Absent, SingleHeader::Single(candidate)) => {
            return authenticate_api_token(candidate, state).await;
        }
        (SingleHeader::Absent, SingleHeader::Absent) => {}
        _ => return Err(ApiError::unauthorized("令牌无效或已过期")),
    }

    // 资源 Cookie 仅用于只读资源 / SSE 端点，绝不能认证普通 JSON API。
    Err(ApiError::unauthorized("未认证"))
}

async fn authenticate_bearer(value: &str, state: &AppState) -> Result<User, ApiError> {
    let token = bearer_token(value).ok_or_else(|| ApiError::unauthorized("令牌无效或已过期"))?;
    let now = current_timestamp()?;
    let claims = decode_and_verify(
        token,
        &state.security.secret_key,
        PURPOSE_AUTHENTICATION,
        now,
    )
    .ok_or_else(|| ApiError::unauthorized("令牌无效或已过期"))?;
    load_user_from_claims(&claims, state).await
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
    let bearer_header = single_header(headers, AUTHORIZATION.as_str());
    let api_key_header = single_header(headers, "x-api-key");
    if matches!(bearer_header, SingleHeader::Invalid)
        || matches!(api_key_header, SingleHeader::Invalid)
    {
        return None;
    }
    match (bearer_header, api_key_header) {
        (SingleHeader::Single(bearer), SingleHeader::Single(api_key)) => {
            // 同时携带 Bearer 与 X-API-Key 时任一无效都拒绝，不回退到 Cookie。
            authenticate_api_token(api_key, state).await.ok()?;
            return authenticate_bearer_optional(bearer, state).await;
        }
        (SingleHeader::Single(bearer), SingleHeader::Absent) => {
            if let Some(user) = authenticate_bearer_optional(bearer, state).await {
                return Some(user);
            }
            // 单个失效 Bearer 保留既有语义：仍允许回退到有效资源 Cookie。
        }
        (SingleHeader::Absent, SingleHeader::Single(api_key)) => {
            // 显式 X-API-Key 无效时 fail-closed，不再回退到 Cookie。
            return authenticate_api_token(api_key, state).await.ok();
        }
        (SingleHeader::Absent, SingleHeader::Absent) => {}
        _ => return None,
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

async fn authenticate_bearer_optional(value: &str, state: &AppState) -> Option<User> {
    let token = bearer_token(value)?;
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

/// 构造资源 Cookie 头；`RequestOrigin` 判定请求为 HTTPS 时追加 `Secure`。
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

/// 认证中间件：仅对携带有效 Bearer JWT 的请求检查资源 Cookie，必要时重签
/// 并追加 `Set-Cookie`。缺失/无效/身份不匹配/剩余 TTL 小于三分之一时刷新；
/// API Key 与 Cookie-only 请求不受影响。
pub(crate) async fn refresh_resource_cookie(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    // 仅 API 前缀下的请求可能携带需要刷新的资源 Cookie；静态 UI 资源与 HTML
    // 页面绝不附加 `Set-Cookie`，避免污染 `Cache-Control: public` 缓存。
    let path = request.uri().path();
    let api_prefix = state.security.api_prefix.trim_end_matches('/');
    if path != api_prefix && !path.starts_with(&format!("{api_prefix}/")) {
        return next.run(request).await;
    }
    let Ok(now) = current_timestamp() else {
        return next.run(request).await;
    };
    let bearer_header = single_header(request.headers(), AUTHORIZATION.as_str());
    let api_key_header = single_header(request.headers(), "x-api-key");
    if matches!(bearer_header, SingleHeader::Invalid)
        || matches!(api_key_header, SingleHeader::Invalid)
    {
        return next.run(request).await;
    }
    let bearer = match bearer_header {
        SingleHeader::Single(value) => bearer_token(value).map(str::to_owned),
        SingleHeader::Absent | SingleHeader::Invalid => None,
    };
    let Some(token) = bearer else {
        return next.run(request).await;
    };
    if let SingleHeader::Single(candidate) = api_key_header {
        if authenticate_api_token(candidate, &state).await.is_err() {
            return next.run(request).await;
        }
    }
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
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip());
    let secure = RequestOrigin::resolve(
        peer,
        request.uri(),
        request.headers(),
        &state.security.trusted_proxies,
    )
    .is_secure;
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
    use std::net::{IpAddr, SocketAddr};

    use axum::http::header::AUTHORIZATION;
    use axum::http::{HeaderMap, HeaderValue, Uri};
    use base64::Engine as _;
    use hmac::Mac as _;

    use super::{
        PURPOSE_AUTHENTICATION, PURPOSE_RESOURCE, RESOURCE_COOKIE_NAME, RequestOrigin,
        SingleHeader, TokenClaims, clear_resource_cookie_header, decode_and_verify, issue_token,
        resource_cookie_header, single_header, validate_api_token,
    };
    use omni_core::TrustedProxies;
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

    #[test]
    fn api_token_validator_accepts_visible_ascii_and_rejects_unsafe_forms() {
        for valid in [
            "a".repeat(16),
            "A".repeat(256),
            "abc-_.~+/=0123456789".to_owned(),
        ] {
            assert!(validate_api_token(&valid).is_ok(), "{valid:?}");
        }
        for invalid in [
            String::new(),
            "short".to_owned(),
            "a".repeat(15),
            "a".repeat(257),
            format!(" {}", "a".repeat(16)),
            format!("{} ", "a".repeat(16)),
            format!("{} {}", "a".repeat(8), "b".repeat(8)),
            format!("{}\n{}", "a".repeat(8), "b".repeat(8)),
            format!("{}\t{}", "a".repeat(8), "b".repeat(8)),
            format!("{}\u{0001}{}", "a".repeat(8), "b".repeat(8)),
            format!("{}\u{007f}{}", "a".repeat(8), "b".repeat(8)),
            "é".repeat(16),
            "令牌".repeat(8),
        ] {
            assert!(validate_api_token(&invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn single_header_is_fail_closed_on_duplicates_and_non_utf8() {
        let mut headers = HeaderMap::new();
        assert_eq!(
            single_header(&headers, AUTHORIZATION.as_str()),
            SingleHeader::Absent
        );
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer one"));
        assert_eq!(
            single_header(&headers, AUTHORIZATION.as_str()),
            SingleHeader::Single("Bearer one")
        );
        headers.append(AUTHORIZATION, HeaderValue::from_static("Bearer two"));
        assert_eq!(
            single_header(&headers, AUTHORIZATION.as_str()),
            SingleHeader::Invalid
        );

        let mut invalid = HeaderMap::new();
        invalid.insert(
            "x-api-key",
            HeaderValue::from_bytes(&[0xff, 0xfe]).expect("opaque header"),
        );
        assert_eq!(single_header(&invalid, "x-api-key"), SingleHeader::Invalid);
    }

    #[test]
    fn request_origin_ignores_forwarded_headers_from_untrusted_peer() {
        let trusted = TrustedProxies::empty();
        let uri: Uri = "/api/v1/auth/login".parse().expect("uri");
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.7"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let peer: SocketAddr = "203.0.113.9:40000".parse().expect("peer");
        let origin = RequestOrigin::resolve_with_peer(peer, &uri, &headers, &trusted);
        assert_eq!(
            origin.client_ip,
            Some("203.0.113.9".parse::<IpAddr>().expect("ip"))
        );
        assert!(!origin.is_secure);

        // 即使 URI 自带 https scheme 也应直接视为安全，不依赖 XFP。
        let absolute: Uri = "https://example.com/api/v1/auth/login"
            .parse()
            .expect("uri");
        let origin = RequestOrigin::resolve_with_peer(peer, &absolute, &headers, &trusted);
        assert!(origin.is_secure);
    }

    #[test]
    fn request_origin_trusts_chain_and_enforces_xfp_fail_closed() {
        let trusted = TrustedProxies::parse("10.0.0.0/8, ::ffff:127.0.0.1").expect("trusted");
        let uri: Uri = "/api/v1/auth/login".parse().expect("uri");
        let peer: SocketAddr = "10.0.0.2:40000".parse().expect("peer");
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.7, 10.0.0.1"),
        );
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https, http"));
        let origin = RequestOrigin::resolve_with_peer(peer, &uri, &headers, &trusted);
        assert_eq!(
            origin.client_ip,
            Some("198.51.100.7".parse::<IpAddr>().expect("ip"))
        );
        assert!(origin.is_secure);

        // 多 XFF 头逆序解析；多 XFP 头合并后按可信跳数选择对应 token，
        // 且所有 token 仍必须合法。
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", HeaderValue::from_static("198.51.100.9"));
        headers.append("x-forwarded-for", HeaderValue::from_static("10.0.0.1"));
        headers.append("x-forwarded-proto", HeaderValue::from_static("HTTPS"));
        headers.append("x-forwarded-proto", HeaderValue::from_static("http"));
        let origin = RequestOrigin::resolve_with_peer(peer, &uri, &headers, &trusted);
        assert_eq!(
            origin.client_ip,
            Some("198.51.100.9".parse::<IpAddr>().expect("ip"))
        );
        assert!(origin.is_secure);

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-proto",
            HeaderValue::from_static("https, unknown"),
        );
        let origin = RequestOrigin::resolve_with_peer(peer, &uri, &headers, &trusted);
        assert!(!origin.is_secure);

        let mut headers = HeaderMap::new();
        let many = std::iter::repeat_n("https", 17)
            .collect::<Vec<_>>()
            .join(",");
        headers.insert(
            "x-forwarded-proto",
            HeaderValue::from_str(&many).expect("header"),
        );
        let origin = RequestOrigin::resolve_with_peer(peer, &uri, &headers, &trusted);
        assert!(!origin.is_secure);

        // 无直连地址时 XFP 不可信。
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let origin = RequestOrigin::resolve(None, &uri, &headers, &trusted);
        assert_eq!(origin.client_ip, None);
        assert!(!origin.is_secure);

        // IPv4-mapped IPv6 peer 归一化并命中 IPv4 信任集合。
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:40000".parse().expect("peer");
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.7"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let origin = RequestOrigin::resolve_with_peer(mapped, &uri, &headers, &trusted);
        assert_eq!(
            origin.client_ip,
            Some("203.0.113.7".parse::<IpAddr>().expect("ip"))
        );
        assert!(origin.is_secure);

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, unknown"),
        );
        let origin = RequestOrigin::resolve_with_peer(peer, &uri, &headers, &trusted);
        assert_eq!(
            origin.client_ip,
            Some("10.0.0.2".parse::<IpAddr>().expect("ip"))
        );

        // 左侧伪造的非 UTF-8 XFF 头不影响右侧可信代理追加的合法客户端 IP。
        let mut headers = HeaderMap::new();
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_bytes(&[0xff, 0xfe]).expect("opaque header"),
        );
        headers.append("x-forwarded-for", HeaderValue::from_static("203.0.113.7"));
        let origin = RequestOrigin::resolve_with_peer(peer, &uri, &headers, &trusted);
        assert_eq!(
            origin.client_ip,
            Some("203.0.113.7".parse::<IpAddr>().expect("ip"))
        );
    }

    #[test]
    fn xfp_selects_token_at_trusted_hop_depth() {
        let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted");
        let uri: Uri = "/api/v1/users/me".parse().expect("uri");
        let secure = |peer: &str, xff: &[&str], xfp: &[&str]| {
            let mut headers = HeaderMap::new();
            for value in xff {
                headers.append(
                    "x-forwarded-for",
                    HeaderValue::from_str(value).expect("xff"),
                );
            }
            for value in xfp {
                headers.append(
                    "x-forwarded-proto",
                    HeaderValue::from_str(value).expect("xfp"),
                );
            }
            let peer = SocketAddr::new(peer.parse::<IpAddr>().expect("peer ip"), 40_000);
            RequestOrigin::resolve_with_peer(peer, &uri, &headers, &trusted).is_secure
        };

        // 1) 单个可信代理 + 单个 https token。
        assert!(secure("10.0.0.2", &["198.51.100.7"], &["https"]));
        // 2) 客户端伪造左端 https：1 个可信跳只能取到右端 http。
        assert!(!secure("10.0.0.2", &["198.51.100.7"], &["https, http"]));
        // 3) 客户端伪造左端 http 不能把 https 降级。
        assert!(secure("10.0.0.2", &["198.51.100.7"], &["http, https"]));
        // 4) CDN(https) -> Nginx(http) -> OmniPilot：两个可信跳取左端 https。
        assert!(secure(
            "10.0.0.2",
            &["198.51.100.7, 10.0.0.1"],
            &["https, http"]
        ));
        // 5) 两个可信跳下客户端伪造 http 不能降级。
        assert!(secure(
            "10.0.0.2",
            &["198.51.100.7, 10.0.0.1"],
            &["http, https, http"]
        ));
        // 6) 两个可信跳下客户端伪造 https 被右端 http 击败。
        assert!(!secure(
            "10.0.0.2",
            &["198.51.100.7, 10.0.0.1"],
            &["https, http, http"]
        ));
        // 7) 不可信 peer 完全忽略 XFP。
        assert!(!secure("203.0.113.9", &["198.51.100.7"], &["https"]));

        // 多 XFP 头合并后按可信跳数选择，所有 token 仍须合法。
        assert!(secure(
            "10.0.0.2",
            &["198.51.100.7", "10.0.0.1"],
            &["HTTPS", "http"]
        ));
        assert!(!secure(
            "10.0.0.2",
            &["198.51.100.7", "10.0.0.1"],
            &["https", "http, unknown"]
        ));
        // 右侧 XFF 不可信时只有 peer 一跳：只能取最右 token。
        assert!(!secure("10.0.0.2", &["198.51.100.7"], &["https, http"]));
    }

    #[test]
    fn xfp_single_token_supports_overwrite_proxy_and_short_chain_fails_closed() {
        let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted");
        let uri: Uri = "/api/v1/users/me".parse().expect("uri");
        let secure = |peer: &str, xff: &[&str], xfp: &[&str]| {
            let mut headers = HeaderMap::new();
            for value in xff {
                headers.append(
                    "x-forwarded-for",
                    HeaderValue::from_str(value).expect("xff"),
                );
            }
            for value in xfp {
                headers.append(
                    "x-forwarded-proto",
                    HeaderValue::from_str(value).expect("xfp"),
                );
            }
            let peer = SocketAddr::new(peer.parse::<IpAddr>().expect("peer ip"), 40_000);
            RequestOrigin::resolve_with_peer(peer, &uri, &headers, &trusted).is_secure
        };

        // 两级可信跳（CDN -> Nginx -> OmniPilot）但内层代理以覆盖模式写入单个
        // `https` token：单 token 直接采用，仍判定为安全来源。
        assert!(secure("10.0.0.2", &["198.51.100.7, 10.0.0.1"], &["https"]));
        // 三级可信跳（peer + 两个受信 XFF 跳）而 XFP 追加链只有两个 token：
        // trusted_hops(3) > tokens.len()(2)，无法定位可信 token，必须 fail-closed，
        // 绝不能回退到最左端被客户端伪造的 `https`。
        assert!(!secure(
            "10.0.0.2",
            &["198.51.100.7, 10.0.0.1, 10.0.0.3"],
            &["https, http"]
        ));
    }
}
