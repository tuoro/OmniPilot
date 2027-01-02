//! Emby / Jellyfin Direct Play HTTP 协议层。
//!
//! 所有端点同时挂载在根路径与 `/emby` 前缀下；认证支持
//! `X-Emby-Authorization`、`Authorization: MediaBrowser ...`、`X-Emby-Token`、
//! `X-MediaBrowser-Token` 与 `?api_key=`（仅在本独立路由内解析）。
//! 100% Pure Direct Play：`SupportsDirectPlay: true, SupportsDirectStream: true,
//! SupportsTranscoding: false`；`.strm` 仅返回 302 且永不暴露原始 URL。

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path as FsPath, PathBuf};
#[cfg(test)]
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Extension, FromRequestParts, Path as AxumPath, Query, State};
use axum::http::header;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
#[cfg(test)]
use omni_core::TrustedProxies;
use omni_storage::{
    Chapter, EmbySession, EmbyUser, LibraryItem, LibraryItemFilter, LibraryItemType, LibraryRoot,
    LibraryRootKind, LibrarySort, LibrarySubtitleRepo, Markers, MediaStream, MediaStreamType,
    NewEmbySession, User, UserPlayState,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

#[cfg(test)]
use crate::playback::ANONYMOUS_CLIENT_IP;
use crate::playback::{
    estimate_bitrate_bps, resolve_client_ip, resolve_playback_client_ip, wrap_playback_response,
};
use crate::stream::{
    build_stream_response, open_contained_file, permit_bytes_body, read_contained_bounded,
    resolve_strm_target, sniff_image_mime,
};
use crate::{
    CoverCacheEntry, CoverCacheKey, CoverCandidateStamp, CoverEmbeddedRead, CoverImageRead,
    CoverSourceStamp, EmbyError, EmbyState, cached_bytes_body, cover_etag, discover_subtitles,
    if_none_match_matches, is_managed_artwork_path, is_managed_subtitle_path,
    read_contained_image_candidate, read_embedded_cover_candidate, subtitle_content_type,
    subtitle_format_from_extension,
};

/// 单个外挂字幕文件读取上限（8 MiB）。
const MAX_SUBTITLE_BYTES: u64 = 8 * 1024 * 1024;
/// 单个本地图片读取上限（16 MiB）。
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
/// 列表默认分页大小。
const DEFAULT_PAGE_LIMIT: u64 = 100;
/// 列表最大分页大小。
const MAX_PAGE_LIMIT: u64 = 5_000;
/// `/Shows/{id}/Seasons` 与 `/Shows/{id}/Episodes` 的最大分页大小。
const MAX_SHOW_PAGE_LIMIT: u64 = 500;
/// 单用户最多保留的活跃 Emby 会话数。
const MAX_SESSIONS_PER_USER: usize = 32;

/// Emby 播放会话键（同一登录会话共享，Stopped 时显式结束）。
fn playback_session_key(auth: &EmbyAuthContext) -> String {
    format!("emby:{}", auth.session.id)
}

type OptString = Option<String>;
type OptStr<'a> = Option<&'a str>;

/// 已认证的 Emby 请求上下文。
#[derive(Debug, Clone)]
struct EmbyAuthContext {
    user: EmbyUser,
    session: EmbySession,
    token: String,
}

impl FromRequestParts<EmbyState> for EmbyAuthContext {
    type Rejection = EmbyError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &EmbyState,
    ) -> Result<Self, Self::Rejection> {
        let headers = &parts.headers;
        // 显式认证头一旦携带令牌即 fail-closed：为空、非 UTF-8、重复、scheme 非法或彼此
        // 冲突时直接 401，绝不静默回退到 `?api_key=`；只出现不带 Token 键的信息头时仍回退。
        let token = match extract_explicit_token(headers)? {
            Some(token) => token,
            None => unique_query_param(parts.uri.query().unwrap_or_default(), "api_key")?
                .filter(|value| !value.is_empty())
                .ok_or(EmbyError::Unauthorized)?,
        };
        let authenticated = state
            .sessions
            .authenticate(&token)
            .await
            .map_err(EmbyError::Storage)?
            .ok_or(EmbyError::Unauthorized)?;
        Ok(Self {
            user: authenticated.user,
            session: authenticated.session,
            token,
        })
    }
}

/// `X-Emby-Authorization` / `Authorization: MediaBrowser ...` 解析结果。
#[derive(Debug, Default, Clone)]
struct AuthHeaderInfo {
    token: OptString,
    client: OptString,
    device: OptString,
    device_id: OptString,
}

fn header_string(headers: &HeaderMap, name: &str) -> OptString {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// 显式认证头列表；出现其中任一项即进入 fail-closed 解析路径。
const AUTH_HEADERS: [&str; 4] = [
    "x-emby-authorization",
    "authorization",
    "x-emby-token",
    "x-mediabrowser-token",
];

/// 从显式认证头提取令牌。
///
/// 返回 `Ok(None)` 表示没有提供令牌（四个认证头均未出现，或只出现不带 `Token`
/// 键的信息头），调用方可以继续查看其他头并回退 `?api_key=`；任一认证头为空值、
/// 非 UTF-8、重复出现、scheme 非法、信息头语法非法或彼此令牌冲突时返回
/// `Err(Unauthorized)`。
fn extract_explicit_token(headers: &HeaderMap) -> Result<Option<String>, EmbyError> {
    let mut tokens: Vec<String> = Vec::new();
    for name in AUTH_HEADERS {
        let values: Vec<&HeaderValue> = headers.get_all(name).iter().collect();
        if values.is_empty() {
            continue;
        }
        if values.len() != 1 {
            return Err(EmbyError::Unauthorized);
        }
        let raw = values[0].to_str().map_err(|_| EmbyError::Unauthorized)?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(EmbyError::Unauthorized);
        }
        match name {
            "x-emby-token" | "x-mediabrowser-token" => tokens.push(trimmed.to_owned()),
            _ => {
                let info = parse_auth_header(trimmed).ok_or(EmbyError::Unauthorized)?;
                if let Some(value) = info.token {
                    let token = value.trim();
                    if token.is_empty() {
                        return Err(EmbyError::Unauthorized);
                    }
                    tokens.push(token.to_owned());
                }
            }
        }
    }
    let Some(first) = tokens.first().cloned() else {
        return Ok(None);
    };
    if tokens.iter().any(|token| token != &first) {
        return Err(EmbyError::Unauthorized);
    }
    Ok(Some(first))
}

/// 解析 `MediaBrowser Client="...", Device="...", DeviceId="...", Token="..."`、
/// `Emby ...` 或 `Bearer <token>`；其它 scheme 或缺少令牌返回 `None`。
fn parse_auth_header(raw: &str) -> Option<AuthHeaderInfo> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("bearer ") {
        let offset = trimmed.len() - rest.len();
        let token = trimmed[offset..].trim();
        if token.is_empty() {
            return None;
        }
        return Some(AuthHeaderInfo {
            token: Some(token.to_owned()),
            ..AuthHeaderInfo::default()
        });
    }
    let rest = if lower.starts_with("mediabrowser ") {
        trimmed.get("mediabrowser ".len()..)?
    } else if lower.starts_with("emby ") {
        trimmed.get("emby ".len()..)?
    } else {
        return None;
    };
    let mut info = AuthHeaderInfo::default();
    let mut token_seen = false;
    let bytes = rest.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index] == b',' || bytes[index].is_ascii_whitespace()) {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let key_start = index;
        while index < bytes.len() && bytes[index] != b'=' && bytes[index] != b',' {
            index += 1;
        }
        let key = rest[key_start..index].trim().to_ascii_lowercase();
        let mut value = String::new();
        if index < bytes.len() && bytes[index] == b'=' {
            index += 1;
            if index < bytes.len() && bytes[index] == b'"' {
                index += 1;
                let mut closed = false;
                while index < bytes.len() {
                    let byte = bytes[index];
                    if byte == b'\\' && index + 1 < bytes.len() {
                        value.push(bytes[index + 1] as char);
                        index += 2;
                        continue;
                    }
                    if byte == b'"' {
                        index += 1;
                        closed = true;
                        break;
                    }
                    value.push(byte as char);
                    index += 1;
                }
                if !closed {
                    // 未闭合引号：整段认证头按非法处理，绝不接受半截令牌。
                    return None;
                }
            } else {
                let value_start = index;
                while index < bytes.len() && bytes[index] != b',' {
                    index += 1;
                }
                value = rest[value_start..index].trim().to_owned();
            }
        }
        match key.as_str() {
            "token" => {
                if token_seen {
                    // 同一认证头内重复 `Token` 键：拒绝（防止多值混淆/走私）。
                    return None;
                }
                token_seen = true;
                info.token = Some(value);
            }
            "client" => info.client = Some(value),
            "device" => info.device = Some(value),
            "deviceid" => info.device_id = Some(value),
            _ => {}
        }
        while index < bytes.len() && bytes[index] != b',' {
            index += 1;
        }
    }
    Some(info)
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0_usize;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let high = (bytes[index + 1] as char).to_digit(16);
                let low = (bytes[index + 2] as char).to_digit(16);
                if let (Some(high), Some(low)) = (high, low) {
                    output.push((high * 16 + low) as u8);
                    index += 3;
                    continue;
                }
                output.push(bytes[index]);
                index += 1;
            }
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// 读取唯一的 query 参数；同一参数出现多次（重复 `api_key` 等）返回
/// [`EmbyError::Unauthorized`]，防止多值歧义/参数走私。比较原始查询串中的参数名。
fn unique_query_param(query: &str, key: &str) -> Result<OptString, EmbyError> {
    let mut found: OptString = None;
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if name == key {
            if found.is_some() {
                return Err(EmbyError::Unauthorized);
            }
            found = Some(percent_decode(value));
        }
    }
    Ok(found)
}

impl IntoResponse for EmbyError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            Self::NotFound => (StatusCode::NOT_FOUND, "Not Found"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "Forbidden"),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "Unauthorized"),
            Self::BadRequest => (StatusCode::BAD_REQUEST, "Bad Request"),
            Self::RateLimited(_) | Self::Busy => {
                (StatusCode::TOO_MANY_REQUESTS, "Too Many Requests")
            }
            Self::ScanInProgress => (StatusCode::CONFLICT, "Conflict"),
            Self::Storage(_) | Self::Io(_) | Self::Internal(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
            }
        };
        let retry_after = match &self {
            Self::RateLimited(seconds) => Some(*seconds),
            _ => None,
        };
        let mut response = (
            status,
            Json(json!({"Message": message, "StatusCode": status.as_u16()})),
        )
            .into_response();
        if let Some(seconds) = retry_after {
            if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
        response
    }
}

async fn emby_not_found() -> EmbyError {
    EmbyError::NotFound
}

/// 构造同时支持根路径与 `/emby` 前缀的 Emby 路由。
///
/// 生产挂载必须使用 `into_make_service_with_connect_info::<SocketAddr>()` 提供
/// `ConnectInfo<SocketAddr>`；`serve()` 已强制如此。缺失 `ConnectInfo` 时
/// [`resolve_client_ip`] 会回退到固定匿名哨兵 `0.0.0.0`（绝不信任 XFF），
/// 登录限流仍按用户名生效，但 IP 级限流将合并为同一桶。
pub fn build_emby_router(state: EmbyState) -> Router {
    let inner = Router::new()
        .route("/System/Info/Public", get(system_info_public))
        .route("/System/Info", get(system_info))
        .route("/System/Ping", get(system_ping).post(system_ping))
        .route("/Users/AuthenticateByName", post(authenticate_by_name))
        .route("/Users/Me", get(users_me))
        .route("/Users/{uid}", get(user_by_id))
        .route("/Users/{uid}/Views", get(user_views))
        .route("/Users/{uid}/Items", get(user_items))
        .route("/Users/{uid}/Items/Latest", get(user_latest))
        .route("/Users/{uid}/Items/Resume", get(user_resume))
        .route("/Users/{uid}/Items/Counts", get(user_counts))
        .route("/Users/{uid}/Items/{id}", get(user_item))
        .route(
            "/Users/{uid}/PlayedItems/{id}",
            post(mark_played).delete(unmark_played),
        )
        .route("/Shows/{id}/Seasons", get(show_seasons))
        .route("/Shows/{id}/Episodes", get(show_episodes))
        .route("/Artists/AlbumArtists", get(album_artists))
        .route("/Audio/{id}/stream", get(audio_stream).head(audio_stream))
        .route(
            "/Audio/{id}/universal",
            get(audio_stream).head(audio_stream),
        )
        .route(
            "/Items/{id}/PlaybackInfo",
            get(playback_info_get).post(playback_info_post),
        )
        .route("/Items/{id}/Images/{image_type}", get(item_image))
        .route("/Videos/{id}/stream", get(video_stream).head(video_stream))
        .route(
            "/Videos/{id}/{stream_name}",
            get(video_stream_variant).head(video_stream_variant),
        )
        .route(
            "/Videos/{id}/{source_id}/Subtitles/{index}/{stream_name}",
            get(subtitle_stream).head(subtitle_stream),
        )
        .route("/Sessions/Capabilities/Full", post(session_capabilities))
        .route("/Sessions/Logout", post(session_logout))
        .route("/Users/{uid}/Logout", post(user_logout))
        .route("/Sessions/Playing", post(session_playing))
        .route("/Sessions/Playing/Progress", post(session_progress))
        .route("/Sessions/Playing/Stopped", post(session_stopped))
        .fallback(emby_not_found)
        .with_state(state);
    Router::new().nest("/emby", inner.clone()).merge(inner)
}

fn ensure_self(auth: &EmbyAuthContext, raw_uid: &str) -> Result<i64, EmbyError> {
    match raw_uid.trim().parse::<i64>() {
        Ok(uid) if uid == auth.user.id => Ok(uid),
        _ => Err(EmbyError::Forbidden),
    }
}

fn parse_i64_id(raw: &str) -> Option<i64> {
    raw.trim().parse::<i64>().ok().filter(|value| *value > 0)
}

fn parse_bool_param(raw: OptStr<'_>, default: bool) -> bool {
    match raw
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("true" | "1" | "yes") => true,
        Some("false" | "0" | "no") => false,
        _ => default,
    }
}

fn parse_u64_param(raw: OptStr<'_>, default: u64) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn parse_min_date(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = trimmed.parse::<i64>() {
        if value > 10_000_000_000 {
            return Some(value / 10_000_000);
        }
        return Some(value);
    }
    parse_iso8601_unix(trimmed)
}

fn parse_iso8601_unix(raw: &str) -> Option<i64> {
    if raw.len() < 19 {
        return None;
    }
    let year: i64 = raw.get(0..4)?.parse().ok()?;
    let month: i64 = raw.get(5..7)?.parse().ok()?;
    let day: i64 = raw.get(8..10)?.parse().ok()?;
    let hour: i64 = raw.get(11..13)?.parse().ok()?;
    let minute: i64 = raw.get(14..16)?.parse().ok()?;
    let second: i64 = raw.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    } / 400;
    let year_of_era = adjusted_year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn random_hex(byte_len: usize) -> String {
    let mut bytes = vec![0_u8; byte_len];
    let _ = getrandom::fill(&mut bytes);
    let mut output = String::with_capacity(byte_len * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

// ---------------------------------------------------------------------------
// System / Users
// ---------------------------------------------------------------------------

async fn system_info_public(State(state): State<EmbyState>) -> Json<Value> {
    Json(json!({
        "ServerName": state.server_name,
        "Version": state.server_version,
        "ProductName": "OmniPilot",
        "Id": state.server_id,
        "OperatingSystem": std::env::consts::OS,
        "StartupWizardCompleted": true,
        "LocalAddress": "",
        "WanAddress": ""
    }))
}

async fn system_info(State(state): State<EmbyState>, _auth: EmbyAuthContext) -> Json<Value> {
    Json(json!({
        "ServerName": state.server_name,
        "Version": state.server_version,
        "ProductName": "OmniPilot",
        "Id": state.server_id,
        "OperatingSystem": std::env::consts::OS,
        "HasPendingRestart": false,
        "IsShuttingDown": false,
        "SupportsLibraryMonitor": false,
        "StartupWizardCompleted": true,
        "CompletedInstallations": []
    }))
}

async fn system_ping() -> (StatusCode, &'static str) {
    (StatusCode::OK, "Emby Server")
}

#[derive(Debug, Default, Deserialize)]
struct AuthenticateRequest {
    #[serde(rename = "Username", alias = "username", default)]
    username: String,
    #[serde(
        rename = "Pw",
        alias = "pw",
        alias = "Password",
        alias = "password",
        default
    )]
    pw: String,
}

fn user_json(state: &EmbyState, user: &EmbyUser) -> Value {
    json!({
        "Id": user.id.to_string(),
        "Name": user.name,
        "ServerId": state.server_id,
        "HasPassword": true,
        "HasConfiguredPassword": true,
        "IsAdministrator": user.is_superuser,
        "Policy": {
            "IsAdministrator": user.is_superuser,
            "EnableAllFolders": true,
            "EnableRemoteAccess": true
        }
    })
}

async fn authenticate_by_name(
    State(state): State<EmbyState>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    payload: Result<Json<AuthenticateRequest>, JsonRejection>,
) -> Result<Response, EmbyError> {
    let request = payload.map_err(|_| EmbyError::BadRequest)?.0;
    let username = request.username.trim().to_owned();
    if username.is_empty() || username.chars().count() > 64 || request.pw.len() > 512 {
        return Err(EmbyError::BadRequest);
    }
    let ip = resolve_client_ip(peer, &headers, &state.trusted_proxies);
    let guard = match state.login_throttle.begin_attempt(ip, &username) {
        Ok(guard) => guard,
        Err(retry_after) => return Err(EmbyError::RateLimited(retry_after)),
    };
    // 未结算的 guard 在内部错误/提前返回/客户端断开时由 Drop 自动释放预留名额，
    // 不会把用户名/ IP 的并发额度永久占满。
    let verification: Result<Option<User>, EmbyError> = async {
        let candidate = state
            .users
            .get_by_name(&username)
            .await
            .map_err(EmbyError::Storage)?;
        match candidate {
            Some(user) if user.is_active => match user.hashed_password.clone() {
                Some(hash) => {
                    let ok = state.auth.verify_password(request.pw.clone(), hash).await?;
                    Ok(if ok && !user.is_otp { Some(user) } else { None })
                }
                None => {
                    state.auth.dummy_verify(request.pw.clone()).await?;
                    Ok(None)
                }
            },
            _ => {
                state.auth.dummy_verify(request.pw.clone()).await?;
                Ok(None)
            }
        }
    }
    .await;
    let user = match verification {
        Ok(Some(user)) => user,
        Ok(None) => {
            guard.record_failure();
            return Err(EmbyError::Unauthorized);
        }
        Err(error) => return Err(error),
    };
    guard.clear();

    let header_info = header_string(&headers, "x-emby-authorization")
        .and_then(|value| parse_auth_header(&value))
        .unwrap_or_default();
    let user_agent = header_string(&headers, "user-agent");
    state
        .sessions
        .prune_expired()
        .await
        .map_err(EmbyError::Storage)?;
    let issued = state
        .sessions
        .issue(&NewEmbySession {
            user_id: user.id,
            token_version: user.token_version,
            client_name: header_info.client.or(user_agent),
            device_id: header_info.device_id,
            device_name: header_info.device,
            ttl_secs: state.session_ttl_secs,
        })
        .await
        .map_err(EmbyError::Storage)?;
    state
        .sessions
        .trim_user_sessions(user.id, MAX_SESSIONS_PER_USER)
        .await
        .map_err(EmbyError::Storage)?;
    let emby_user = emby_user_from_user(&user);
    let body = json!({
        "AccessToken": issued.token,
        "ServerId": state.server_id,
        "SessionInfo": {
            "Id": issued.session.id.to_string(),
            "UserId": user.id.to_string(),
            "Client": issued.session.client_name,
            "DeviceName": issued.session.device_name,
            "DeviceId": issued.session.device_id,
            "ApplicationVersion": state.server_version
        },
        "User": user_json(&state, &emby_user),
        "UserId": user.id.to_string()
    });
    let mut response = (StatusCode::OK, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn emby_user_from_user(user: &User) -> EmbyUser {
    EmbyUser {
        id: user.id,
        name: user.name.clone(),
        is_active: user.is_active,
        is_superuser: user.is_superuser,
        token_version: user.token_version,
        avatar: user.avatar.clone(),
    }
}

async fn users_me(State(state): State<EmbyState>, auth: EmbyAuthContext) -> Json<Value> {
    Json(user_json(&state, &auth.user))
}

async fn user_by_id(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(uid): AxumPath<String>,
) -> Result<Json<Value>, EmbyError> {
    ensure_self(&auth, &uid)?;
    Ok(Json(user_json(&state, &auth.user)))
}

// ---------------------------------------------------------------------------
// Library browsing
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ItemsQuery {
    #[serde(rename = "ParentId", default)]
    parent_id: OptString,
    #[serde(rename = "IncludeItemTypes", default)]
    include_item_types: OptString,
    #[serde(rename = "Recursive", default)]
    recursive: OptString,
    #[serde(rename = "SortBy", default)]
    sort_by: OptString,
    #[serde(rename = "SortOrder", default)]
    sort_order: OptString,
    #[serde(rename = "StartIndex", default)]
    start_index: OptString,
    #[serde(rename = "Limit", default)]
    limit: OptString,
    #[serde(rename = "SearchTerm", default)]
    search_term: OptString,
    #[serde(rename = "MinDateLastSavedForUser", default)]
    min_date_last_saved_for_user: OptString,
    #[serde(rename = "SeasonId", default)]
    season_id: OptString,
}

struct ResolvedParent {
    root_ids: Vec<i64>,
    parent_id: Option<i64>,
    recursive: bool,
    top_level_only: bool,
}

/// Emby 协议面默认提供的条目类型（不含有声书：有声书仅由 Audiobookshelf 协议面提供）。
const EMBY_ITEM_TYPES: [LibraryItemType; 6] = [
    LibraryItemType::Movie,
    LibraryItemType::Series,
    LibraryItemType::Season,
    LibraryItemType::Episode,
    LibraryItemType::MusicAlbum,
    LibraryItemType::Audio,
];

/// 根目录是否由 Emby 协议面提供：必须已启用，且不是有声书库。
fn emby_serves_root(root: &LibraryRoot) -> bool {
    root.enabled && root.kind != LibraryRootKind::Audiobooks
}

/// 把 `IncludeItemTypes` 解析结果收敛到 Emby 提供的类型集合：未指定时默认全部
/// Emby 类型（不含有声书）；显式指定时也绝不放行 `Audiobook`。
fn emby_item_types(types: Option<Vec<LibraryItemType>>) -> Vec<LibraryItemType> {
    match types {
        Some(types) => types
            .into_iter()
            .filter(|item_type| *item_type != LibraryItemType::Audiobook)
            .collect(),
        None => EMBY_ITEM_TYPES.to_vec(),
    }
}

async fn enabled_root_ids(state: &EmbyState) -> Result<Vec<i64>, EmbyError> {
    let roots = state.library.list_roots().await?;
    Ok(roots
        .into_iter()
        .filter(emby_serves_root)
        .map(|root| root.id)
        .collect())
}

async fn resolve_parent(
    state: &EmbyState,
    parent_raw: OptStr<'_>,
    recursive: bool,
) -> Result<ResolvedParent, EmbyError> {
    let enabled = enabled_root_ids(state).await?;
    let Some(raw) = parent_raw.filter(|value| !value.trim().is_empty()) else {
        return Ok(ResolvedParent {
            root_ids: enabled,
            parent_id: None,
            recursive: false,
            top_level_only: false,
        });
    };
    let parent_id = parse_i64_id(raw).ok_or(EmbyError::BadRequest)?;
    if enabled.contains(&parent_id) {
        return Ok(ResolvedParent {
            root_ids: vec![parent_id],
            parent_id: None,
            recursive: false,
            top_level_only: !recursive,
        });
    }
    // 根目录 ID 与条目 ID 分属两张表、数值空间重叠：`ParentId` 命中任何不可见的
    // 根目录（已禁用或有声书库）一律 404，绝不回退到同号的可见条目。
    if state.library.get_root(parent_id).await?.is_some() {
        return Err(EmbyError::NotFound);
    }
    let item = state
        .library
        .get_visible_item(parent_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    if !enabled.contains(&item.root_id) {
        return Err(EmbyError::NotFound);
    }
    Ok(ResolvedParent {
        root_ids: vec![item.root_id],
        parent_id: Some(item.id),
        recursive,
        top_level_only: false,
    })
}

fn parse_item_types(raw: OptStr<'_>) -> Result<Option<Vec<LibraryItemType>>, EmbyError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut types = Vec::new();
    for part in trimmed.split(',') {
        match part.trim() {
            "Movie" => types.push(LibraryItemType::Movie),
            "Series" => types.push(LibraryItemType::Series),
            "Season" => types.push(LibraryItemType::Season),
            "Episode" => types.push(LibraryItemType::Episode),
            "MusicAlbum" => types.push(LibraryItemType::MusicAlbum),
            "Audio" | "Song" => types.push(LibraryItemType::Audio),
            "Video" => {
                types.push(LibraryItemType::Movie);
                types.push(LibraryItemType::Episode);
            }
            _ => {}
        }
    }
    Ok(Some(types))
}

fn parse_sort(raw: OptStr<'_>) -> LibrarySort {
    let first = raw
        .unwrap_or("SortName")
        .split(',')
        .next()
        .unwrap_or("SortName")
        .trim();
    match first {
        "ProductionYear" => LibrarySort::ProductionYear,
        "PremiereDate" => LibrarySort::PremiereDate,
        "DateCreated" => LibrarySort::DateCreated,
        "DateUpdated" | "DateLastSaved" | "DateLastSavedForUser" => LibrarySort::DateUpdated,
        "IndexNumber" => LibrarySort::IndexNumber,
        _ => LibrarySort::SortName,
    }
}

async fn user_views(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(uid): AxumPath<String>,
) -> Result<Json<Value>, EmbyError> {
    ensure_self(&auth, &uid)?;
    let roots = state.library.list_roots().await?;
    let items: Vec<Value> = roots
        .into_iter()
        .filter(emby_serves_root)
        .map(|root| {
            json!({
                "Name": root.name,
                "Id": root.id.to_string(),
                "Type": "CollectionFolder",
                "CollectionType": root.kind.as_str(),
                "IsFolder": true,
                "ImageTags": {},
                "BackdropImageTags": []
            })
        })
        .collect();
    let total = items.len();
    Ok(Json(query_result(items, total, 0)))
}

fn query_result(items: Vec<Value>, total: usize, start_index: u64) -> Value {
    json!({
        "Items": items,
        "TotalRecordCount": total,
        "StartIndex": start_index
    })
}

async fn query_items(
    state: &EmbyState,
    query: &ItemsQuery,
) -> Result<(Vec<LibraryItem>, u64, u64), EmbyError> {
    let start_index = parse_u64_param(query.start_index.as_deref(), 0);
    let limit = parse_u64_param(query.limit.as_deref(), DEFAULT_PAGE_LIMIT).min(MAX_PAGE_LIMIT);
    let recursive = parse_bool_param(query.recursive.as_deref(), false);
    let resolved = resolve_parent(state, query.parent_id.as_deref(), recursive).await?;
    // SeasonId 先于空结果短路校验：归属禁用根目录或不存在都返回统一 404，
    // 避免通过 200/404 差异探测禁用根目录内的条目存在性。
    let requested_season = match query
        .season_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        Some(season_raw) => {
            let season_id = parse_i64_id(season_raw).ok_or(EmbyError::BadRequest)?;
            let season = state
                .library
                .get_visible_item(season_id)
                .await?
                .ok_or(EmbyError::NotFound)?;
            if !resolved.root_ids.contains(&season.root_id) {
                return Err(EmbyError::NotFound);
            }
            Some(season)
        }
        None => None,
    };
    if resolved.root_ids.is_empty() {
        return Ok((Vec::new(), 0, start_index));
    }
    let types = parse_item_types(query.include_item_types.as_deref())?;
    if let Some(types) = &types {
        if types.is_empty() {
            return Ok((Vec::new(), 0, start_index));
        }
    }
    let mut filter = LibraryItemFilter {
        root_ids: Some(resolved.root_ids),
        parent_id: resolved.parent_id,
        recursive: resolved.recursive,
        top_level_only: resolved.top_level_only,
        item_types: emby_item_types(types),
        search: query.search_term.clone(),
        min_updated_at: query
            .min_date_last_saved_for_user
            .as_deref()
            .and_then(parse_min_date),
        sort_by: parse_sort(query.sort_by.as_deref()),
        descending: query
            .sort_order
            .as_deref()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("Descending")),
        offset: start_index,
        limit: Some(limit),
        include_missing: false,
    };
    if let Some(season) = requested_season {
        filter.parent_id = Some(season.id);
        filter.recursive = false;
        filter.top_level_only = false;
    }
    let total = state.library.count_items(&filter).await?;
    let items = state.library.list_items(&filter).await?;
    Ok((items, total, start_index))
}

async fn user_items(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(uid): AxumPath<String>,
    Query(query): Query<ItemsQuery>,
) -> Result<Json<Value>, EmbyError> {
    ensure_self(&auth, &uid)?;
    let (items, total, start_index) = query_items(&state, &query).await?;
    let dtos = build_item_dtos(&state, auth.user.id, &items).await?;
    Ok(Json(query_result(
        dtos,
        usize::try_from(total).unwrap_or(usize::MAX),
        start_index,
    )))
}

async fn user_latest(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(uid): AxumPath<String>,
    Query(query): Query<ItemsQuery>,
) -> Result<Json<Value>, EmbyError> {
    ensure_self(&auth, &uid)?;
    let limit = parse_u64_param(query.limit.as_deref(), 20).clamp(1, 200);
    let resolved = resolve_parent(&state, query.parent_id.as_deref(), true).await?;
    if resolved.root_ids.is_empty() {
        return Ok(Json(Value::Array(Vec::new())));
    }
    let types = parse_item_types(query.include_item_types.as_deref())?;
    if let Some(types) = &types {
        if types.is_empty() {
            return Ok(Json(Value::Array(Vec::new())));
        }
    }
    let filter = LibraryItemFilter {
        root_ids: Some(resolved.root_ids),
        parent_id: resolved.parent_id,
        recursive: resolved.recursive,
        top_level_only: false,
        item_types: emby_item_types(types),
        search: query.search_term.clone(),
        min_updated_at: None,
        sort_by: LibrarySort::DateCreated,
        descending: true,
        offset: 0,
        limit: Some(limit),
        include_missing: false,
    };
    let items = state.library.list_items(&filter).await?;
    let dtos = build_item_dtos(&state, auth.user.id, &items).await?;
    Ok(Json(Value::Array(dtos)))
}

async fn user_resume(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(uid): AxumPath<String>,
    Query(query): Query<ItemsQuery>,
) -> Result<Json<Value>, EmbyError> {
    ensure_self(&auth, &uid)?;
    let limit = parse_u64_param(query.limit.as_deref(), 20).clamp(1, 200);
    let entries = state
        .play_states
        .list_resume(auth.user.id, limit)
        .await
        .map_err(EmbyError::Storage)?;
    let enabled: HashSet<i64> = enabled_root_ids(&state).await?.into_iter().collect();
    let mut items = Vec::new();
    let mut states = HashMap::new();
    for entry in entries {
        if enabled.contains(&entry.item.root_id) {
            states.insert(entry.item.id, entry.state);
            items.push(entry.item);
        }
    }
    let dtos = build_item_dtos_with_states(&state, &items, &states).await?;
    let total = dtos.len();
    Ok(Json(query_result(dtos, total, 0)))
}

async fn user_counts(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(uid): AxumPath<String>,
) -> Result<Json<Value>, EmbyError> {
    ensure_self(&auth, &uid)?;
    let roots = enabled_root_ids(&state).await?;
    let counts = state
        .library
        .item_counts(Some(&roots))
        .await
        .map_err(EmbyError::Storage)?;
    Ok(Json(json!({
        "MovieCount": counts.movies,
        "SeriesCount": counts.series,
        "EpisodeCount": counts.episodes,
        "SeasonCount": counts.seasons,
        "ArtistCount": 0,
        "SongCount": counts.audio,
        "AlbumCount": counts.music_albums,
        "BoxSetCount": 0,
        "BookCount": 0,
        "ItemCount": counts.total
    })))
}

async fn user_item(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath((uid, id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, EmbyError> {
    ensure_self(&auth, &uid)?;
    let item_id = parse_i64_id(&id).ok_or(EmbyError::NotFound)?;
    let item = state
        .library
        .get_visible_item(item_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    ensure_item_root_enabled(&state, &item).await?;
    let play = state
        .play_states
        .get(auth.user.id, item.id)
        .await
        .map_err(EmbyError::Storage)?;
    let parents = load_parent_items(&state, std::slice::from_ref(&item)).await?;
    let dto = item_dto(&item, play.as_ref(), &parents);
    Ok(Json(dto))
}

fn is_playable_item(item: &LibraryItem) -> bool {
    matches!(
        item.item_type,
        LibraryItemType::Movie | LibraryItemType::Episode | LibraryItemType::Audio
    )
}

/// 读取条目所属且由 Emby 提供的根目录：有声书条目、有声书根目录内的任何子条目
/// （如 `Audio` 音轨）与已禁用根目录一律 404，避免泄漏存在性。
async fn visible_item_root(
    state: &EmbyState,
    item: &LibraryItem,
) -> Result<LibraryRoot, EmbyError> {
    if item.item_type == LibraryItemType::Audiobook {
        return Err(EmbyError::NotFound);
    }
    let root = state
        .library
        .get_root(item.root_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    if !emby_serves_root(&root) {
        return Err(EmbyError::NotFound);
    }
    Ok(root)
}

async fn ensure_item_root_enabled(state: &EmbyState, item: &LibraryItem) -> Result<(), EmbyError> {
    visible_item_root(state, item).await.map(|_| ())
}

async fn build_item_dtos(
    state: &EmbyState,
    user_id: i64,
    items: &[LibraryItem],
) -> Result<Vec<Value>, EmbyError> {
    let ids: Vec<i64> = items.iter().map(|item| item.id).collect();
    let states = state
        .play_states
        .list_for_items(user_id, &ids)
        .await
        .map_err(EmbyError::Storage)?;
    build_item_dtos_with_states(state, items, &states).await
}

/// 批量加载一组条目的父级/祖父级（最多两层：Episode -> Season -> Series 等），
/// 以 1–2 次 `IN (...)` 查询替代逐条 `get_item` 的 N+1。
///
/// 只接受「根目录仍启用且 `parent.root_id == child.root_id`」的父级：跨根或来自
/// 已禁用根的父级不会进入 DTO（避免通过 SeasonId/SeriesName 等字段泄漏其它根
/// 或已禁用根的元数据）。
async fn load_parent_items(
    state: &EmbyState,
    items: &[LibraryItem],
) -> Result<HashMap<i64, LibraryItem>, EmbyError> {
    let mut parents: HashMap<i64, LibraryItem> = HashMap::new();
    let mut expected_root: HashMap<i64, i64> = HashMap::new();
    for item in items {
        if let Some(parent_id) = item.parent_id {
            expected_root.insert(parent_id, item.root_id);
        }
    }
    if expected_root.is_empty() {
        return Ok(parents);
    }
    let enabled_roots: HashSet<i64> = enabled_root_ids(state).await?.into_iter().collect();
    let mut wanted: HashSet<i64> = expected_root.keys().copied().collect();
    for _ in 0..2 {
        wanted.retain(|id| !parents.contains_key(id));
        if wanted.is_empty() {
            break;
        }
        let ids: Vec<i64> = wanted.iter().copied().collect();
        let fetched = state.library.get_items_by_ids(&ids).await?;
        let mut next: HashMap<i64, i64> = HashMap::new();
        for parent in fetched {
            let Some(&expected) = expected_root.get(&parent.id) else {
                continue;
            };
            if parent.root_id != expected || !enabled_roots.contains(&parent.root_id) {
                continue;
            }
            if let Some(grandparent) = parent.parent_id {
                if !parents.contains_key(&grandparent) {
                    next.entry(grandparent).or_insert(parent.root_id);
                }
            }
            parents.insert(parent.id, parent);
        }
        expected_root = next;
        wanted = expected_root.keys().copied().collect();
    }
    Ok(parents)
}

async fn build_item_dtos_with_states(
    state: &EmbyState,
    items: &[LibraryItem],
    states: &HashMap<i64, UserPlayState>,
) -> Result<Vec<Value>, EmbyError> {
    let parents = load_parent_items(state, items).await?;
    let mut dtos = Vec::with_capacity(items.len());
    for item in items {
        dtos.push(item_dto(item, states.get(&item.id), &parents));
    }
    Ok(dtos)
}

fn item_dto(
    item: &LibraryItem,
    play: Option<&UserPlayState>,
    parents: &HashMap<i64, LibraryItem>,
) -> Value {
    let mut map = Map::new();
    map.insert("Name".to_owned(), json!(item.title));
    map.insert("Id".to_owned(), json!(item.id.to_string()));
    map.insert("Type".to_owned(), json!(item.item_type.as_str()));
    let media_type = match item.item_type {
        LibraryItemType::Movie
        | LibraryItemType::Episode
        | LibraryItemType::Series
        | LibraryItemType::Season => "Video",
        LibraryItemType::MusicAlbum | LibraryItemType::Audio | LibraryItemType::Audiobook => {
            "Audio"
        }
    };
    map.insert("MediaType".to_owned(), json!(media_type));
    if let Some(parent_id) = item.parent_id {
        map.insert("ParentId".to_owned(), json!(parent_id.to_string()));
    }
    if let Some(year) = item.year {
        map.insert("ProductionYear".to_owned(), json!(year));
    }
    if let Some(date) = &item.premiere_date {
        map.insert("PremiereDate".to_owned(), json!(date));
    }
    if let Some(overview) = &item.overview {
        map.insert("Overview".to_owned(), json!(overview));
    }
    if let Some(duration) = item.duration_ticks {
        map.insert("RunTimeTicks".to_owned(), json!(duration));
    }
    if let Some(original) = &item.original_title {
        map.insert("OriginalTitle".to_owned(), json!(original));
    }
    map.insert("SortName".to_owned(), json!(item.sort_title));
    match item.item_type {
        LibraryItemType::Season => {
            if let Some(number) = item.season_number {
                map.insert("IndexNumber".to_owned(), json!(number));
            }
        }
        LibraryItemType::Episode | LibraryItemType::Audio => {
            if let Some(number) = item.episode_number {
                map.insert("IndexNumber".to_owned(), json!(number));
            }
            if let Some(number) = item.season_number {
                map.insert("ParentIndexNumber".to_owned(), json!(number));
            }
        }
        _ => {}
    }
    let mut providers = Map::new();
    if let Some(value) = &item.tmdb_id {
        providers.insert("Tmdb".to_owned(), json!(value));
    }
    if let Some(value) = &item.imdb_id {
        providers.insert("Imdb".to_owned(), json!(value));
    }
    if let Some(value) = &item.douban_id {
        providers.insert("Douban".to_owned(), json!(value));
    }
    if !providers.is_empty() {
        map.insert("ProviderIds".to_owned(), Value::Object(providers));
    }
    match item.item_type {
        LibraryItemType::Episode => {
            if let Some(season_id) = item.parent_id {
                if let Some(season) = parents.get(&season_id) {
                    map.insert("SeasonId".to_owned(), json!(season.id.to_string()));
                    map.insert("SeasonName".to_owned(), json!(season.title));
                    if let Some(series_id) = season.parent_id {
                        if let Some(series) = parents.get(&series_id) {
                            map.insert("SeriesId".to_owned(), json!(series.id.to_string()));
                            map.insert("SeriesName".to_owned(), json!(series.title));
                        }
                    }
                }
            }
        }
        LibraryItemType::Season => {
            if let Some(series_id) = item.parent_id {
                if let Some(series) = parents.get(&series_id) {
                    map.insert("SeriesId".to_owned(), json!(series.id.to_string()));
                    map.insert("SeriesName".to_owned(), json!(series.title));
                }
            }
        }
        _ => {}
    }
    let mut image_tags = Map::new();
    if item.poster_path.is_some() || item.poster_url.is_some() {
        image_tags.insert(
            "Primary".to_owned(),
            json!(item.etag.clone().unwrap_or_else(|| "0".to_owned())),
        );
    }
    if !image_tags.is_empty() {
        map.insert("ImageTags".to_owned(), Value::Object(image_tags));
    }
    if item.backdrop_path.is_some() || item.backdrop_url.is_some() {
        map.insert(
            "BackdropImageTags".to_owned(),
            json!([item.etag.clone().unwrap_or_else(|| "0".to_owned())]),
        );
    }
    map.insert("LocationType".to_owned(), json!("FileSystem"));
    map.insert(
        "IsFolder".to_owned(),
        json!(matches!(
            item.item_type,
            LibraryItemType::Series | LibraryItemType::Season | LibraryItemType::MusicAlbum
        )),
    );
    map.insert(
        "UserData".to_owned(),
        user_data_json(play.map(|state| (state.position_ticks, state.played, state.play_count))),
    );
    Value::Object(map)
}

fn user_data_json(state: Option<(i64, bool, i64)>) -> Value {
    let (position, played, play_count) = state.unwrap_or((0, false, 0));
    json!({
        "PlaybackPositionTicks": position,
        "PlayCount": play_count,
        "IsFavorite": false,
        "Played": played
    })
}

async fn show_seasons(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ItemsQuery>,
) -> Result<Json<Value>, EmbyError> {
    let show_id = parse_i64_id(&id).ok_or(EmbyError::NotFound)?;
    let show = state
        .library
        .get_visible_item(show_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    if show.item_type != LibraryItemType::Series {
        return Err(EmbyError::NotFound);
    }
    ensure_item_root_enabled(&state, &show).await?;
    let start_index = parse_u64_param(query.start_index.as_deref(), 0);
    let limit =
        parse_u64_param(query.limit.as_deref(), DEFAULT_PAGE_LIMIT).min(MAX_SHOW_PAGE_LIMIT);
    let filter = LibraryItemFilter {
        root_ids: Some(vec![show.root_id]),
        parent_id: Some(show.id),
        item_types: vec![LibraryItemType::Season],
        sort_by: LibrarySort::IndexNumber,
        offset: start_index,
        limit: Some(limit),
        ..LibraryItemFilter::default()
    };
    let total = state.library.count_items(&filter).await?;
    let items = state.library.list_items(&filter).await?;
    let dtos = build_item_dtos(&state, auth.user.id, &items).await?;
    Ok(Json(query_result(
        dtos,
        usize::try_from(total).unwrap_or(usize::MAX),
        start_index,
    )))
}

async fn show_episodes(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ItemsQuery>,
) -> Result<Json<Value>, EmbyError> {
    let show_id = parse_i64_id(&id).ok_or(EmbyError::NotFound)?;
    let show = state
        .library
        .get_visible_item(show_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    if show.item_type != LibraryItemType::Series {
        return Err(EmbyError::NotFound);
    }
    ensure_item_root_enabled(&state, &show).await?;
    let start_index = parse_u64_param(query.start_index.as_deref(), 0);
    let limit =
        parse_u64_param(query.limit.as_deref(), DEFAULT_PAGE_LIMIT).min(MAX_SHOW_PAGE_LIMIT);
    let mut filter = LibraryItemFilter {
        root_ids: Some(vec![show.root_id]),
        parent_id: Some(show.id),
        recursive: true,
        item_types: vec![LibraryItemType::Episode],
        sort_by: LibrarySort::IndexNumber,
        offset: start_index,
        limit: Some(limit),
        ..LibraryItemFilter::default()
    };
    if let Some(season_raw) = query
        .season_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        let season_id = parse_i64_id(season_raw).ok_or(EmbyError::BadRequest)?;
        let season = state
            .library
            .get_visible_item(season_id)
            .await?
            .ok_or(EmbyError::NotFound)?;
        if season.item_type != LibraryItemType::Season
            || season.parent_id != Some(show.id)
            || season.root_id != show.root_id
        {
            return Err(EmbyError::NotFound);
        }
        filter.parent_id = Some(season.id);
        filter.recursive = false;
    }
    let total = state.library.count_items(&filter).await?;
    let items = state.library.list_items(&filter).await?;
    let dtos = build_item_dtos(&state, auth.user.id, &items).await?;
    Ok(Json(query_result(
        dtos,
        usize::try_from(total).unwrap_or(usize::MAX),
        start_index,
    )))
}

async fn album_artists(_auth: EmbyAuthContext) -> Json<Value> {
    Json(query_result(Vec::new(), 0, 0))
}

// ---------------------------------------------------------------------------
// PlaybackInfo
// ---------------------------------------------------------------------------

fn marker_ticks(value: Option<u64>) -> Option<i64> {
    value.map(|ms| i64::try_from(ms).unwrap_or(i64::MAX).saturating_mul(10_000))
}

/// 将根目录内绝对路径映射为虚拟路径 `/library/{root_id}/{relative}`，不暴露宿主机绝对路径。
fn virtual_library_path(root: &LibraryRoot, path: &str) -> Option<String> {
    let relative = FsPath::new(path)
        .strip_prefix(FsPath::new(&root.path))
        .ok()?;
    let mut parts: Vec<String> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!("/library/{}/{}", root.id, parts.join("/")))
}

fn emby_stream_json(stream: &MediaStream, root: &LibraryRoot) -> Value {
    let mut map = Map::new();
    map.insert("Index".to_owned(), json!(stream.index));
    map.insert("Type".to_owned(), json!(stream.stream_type.as_str()));
    map.insert("Codec".to_owned(), json!(stream.codec));
    if let Some(language) = &stream.language {
        map.insert("Language".to_owned(), json!(language));
    }
    if let Some(title) = &stream.title {
        map.insert("Title".to_owned(), json!(title));
    }
    let display_title = stream.title.clone().unwrap_or_else(|| stream.codec.clone());
    map.insert("DisplayTitle".to_owned(), json!(display_title));
    if let Some(width) = stream.width {
        map.insert("Width".to_owned(), json!(width));
    }
    if let Some(height) = stream.height {
        map.insert("Height".to_owned(), json!(height));
    }
    if let Some(channels) = stream.channels {
        map.insert("Channels".to_owned(), json!(channels));
    }
    if let Some(sample_rate) = stream.sample_rate {
        map.insert("SampleRate".to_owned(), json!(sample_rate));
    }
    if let Some(bit_depth) = stream.bit_depth {
        map.insert("BitDepth".to_owned(), json!(bit_depth));
    }
    map.insert("IsDefault".to_owned(), json!(stream.is_default));
    map.insert("IsForced".to_owned(), json!(stream.is_forced));
    map.insert("IsExternal".to_owned(), json!(stream.is_external));
    if stream.stream_type == MediaStreamType::Subtitle {
        map.insert(
            "DeliveryMethod".to_owned(),
            json!(if stream.is_external {
                "External"
            } else {
                "Embed"
            }),
        );
        map.insert(
            "IsTextSubtitleStream".to_owned(),
            json!(matches!(
                stream.codec.as_str(),
                "ass" | "ssa" | "srt" | "webvtt" | "vtt"
            )),
        );
        if stream.is_external {
            if let Some(path) = &stream.external_path {
                if let Some(virtual_path) = virtual_library_path(root, path) {
                    map.insert("Path".to_owned(), json!(virtual_path));
                }
            }
        }
    }
    if let Some(range) = &stream.video_range {
        map.insert("VideoRange".to_owned(), json!(range));
    }
    if let Some(range_type) = &stream.video_range_type {
        map.insert("VideoRangeType".to_owned(), json!(range_type));
    }
    if let Some(profile) = stream.dv_profile {
        map.insert("DvProfile".to_owned(), json!(profile));
    }
    Value::Object(map)
}

fn chapters_json(chapters: &[Chapter]) -> Vec<Value> {
    chapters
        .iter()
        .enumerate()
        .map(|(index, chapter)| {
            let mut map = Map::new();
            map.insert("ChapterIndex".to_owned(), json!(index));
            map.insert("StartTicks".to_owned(), json!(chapter.start_ticks));
            if let Some(end_ticks) = chapter.end_ticks {
                map.insert("EndTicks".to_owned(), json!(end_ticks));
            }
            map.insert("Name".to_owned(), json!(chapter.title));
            Value::Object(map)
        })
        .collect()
}

fn markers_list(markers: &Markers) -> Vec<Value> {
    let mut entries = Vec::new();
    if let Some(start) = marker_ticks(markers.intro_start_ms) {
        entries.push(json!({"Type": "IntroStart", "StartTicks": start}));
    }
    if let Some(end) = marker_ticks(markers.intro_end_ms) {
        entries.push(json!({"Type": "IntroEnd", "StartTicks": end}));
    }
    if let Some(start) = marker_ticks(markers.credits_start_ms) {
        entries.push(json!({"Type": "CreditsStart", "StartTicks": start}));
    }
    entries
}

async fn playback_info_get(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, EmbyError> {
    let value = build_playback_info(&state, &auth, &id).await?;
    Ok(playback_info_response(value))
}

async fn playback_info_post(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, EmbyError> {
    let value = build_playback_info(&state, &auth, &id).await?;
    Ok(playback_info_response(value))
}

fn playback_info_response(value: Value) -> Response {
    let mut response = Json(value).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// 托管字幕流索引基址：与嵌入式/本地外挂字幕索引区间隔离，且由数据库 ID 决定，
/// 上传/删除其他托管字幕后已存在托管字幕的索引保持稳定。
pub(crate) const MANAGED_SUBTITLE_INDEX_BASE: i64 = 1_000_000;

/// 为已发现的本地外挂字幕分配 `stream_index`（P1-7）。
///
/// 两阶段分配，保证已持久化的本地字幕索引在新增/删除其他字幕文件后保持稳定：
/// 1. 先为仍在磁盘上的本地字幕预留其既有 `stored_local` 索引（`< MANAGED_SUBTITLE_INDEX_BASE`
///    且未与内嵌流或其他已预留索引冲突）；
/// 2. 再为剩余字幕从 `next_index`（内嵌流最大索引 + 1）起顺序分配未被占用的索引；
///    `next_index` 到达 [`MANAGED_SUBTITLE_INDEX_BASE`] 即停止（返回 `None` 槽位），
///    调用方记录告警并跳过，绝不在 `saturating_add` 上死循环。
///
/// 返回与 `local_paths` 同序的分配结果，以及是否存在因上界保护而未分配的字幕。
fn allocate_local_subtitle_indexes(
    embedded_indexes: &HashSet<i64>,
    stored_local: &HashMap<String, i64>,
    local_paths: &[&str],
) -> (Vec<Option<i64>>, bool) {
    let mut used = embedded_indexes.clone();
    let mut assigned: Vec<Option<i64>> = vec![None; local_paths.len()];
    // 阶段一：为仍在磁盘上且未与内嵌流冲突的旧索引预留，先到先得（重复旧索引只保留首个）。
    for (slot, path) in local_paths.iter().enumerate() {
        let Some(index) = stored_local.get(*path).copied() else {
            continue;
        };
        if index < MANAGED_SUBTITLE_INDEX_BASE && used.insert(index) {
            assigned[slot] = Some(index);
        }
    }
    // 阶段二：为没有有效旧索引的字幕分配新索引，严格上界保护。
    let mut next_index = embedded_indexes
        .iter()
        .copied()
        .max()
        .map_or(0, |index| index.saturating_add(1));
    let mut exhausted = false;
    for slot in &mut assigned {
        if slot.is_some() {
            continue;
        }
        let Some(index) = take_next_local_index(&mut next_index, &used) else {
            exhausted = true;
            break;
        };
        used.insert(index);
        *slot = Some(index);
    }
    (assigned, exhausted)
}

/// 从 `next_index` 起取出下一个未占用且小于托管字幕基址的本地字幕索引。
///
/// 到达上界时返回 `None`（此后不再自增，绝不因 `saturating_add` 死循环）。
fn take_next_local_index(next_index: &mut i64, used: &HashSet<i64>) -> Option<i64> {
    while *next_index < MANAGED_SUBTITLE_INDEX_BASE {
        let candidate = *next_index;
        *next_index = next_index.saturating_add(1);
        if !used.contains(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// 实时合并嵌入式流 + 同目录本地外挂字幕 + `library_subtitles` 托管字幕。
///
/// 托管字幕直接读取数据库，上传完成即生效，无需等待媒体库重扫。
async fn effective_media_streams(
    state: &EmbyState,
    item: &LibraryItem,
    root: &LibraryRoot,
) -> Result<Vec<MediaStream>, EmbyError> {
    if !matches!(
        item.item_type,
        LibraryItemType::Movie | LibraryItemType::Episode
    ) {
        return Ok(item.media_streams.clone());
    }
    let mut streams: Vec<MediaStream> = item
        .media_streams
        .iter()
        .filter(|stream| !(stream.stream_type == MediaStreamType::Subtitle && stream.is_external))
        .cloned()
        .collect();
    let used: HashSet<i64> = streams.iter().map(|stream| stream.index).collect();
    let stored_local: HashMap<String, i64> = item
        .media_streams
        .iter()
        .filter(|stream| stream.stream_type == MediaStreamType::Subtitle && stream.is_external)
        .filter_map(|stream| {
            stream
                .external_path
                .clone()
                .map(|path| (path, stream.index))
        })
        .collect();
    if !item.path.starts_with("virtual://") && item.path != root.path {
        let item_path = item.path.clone();
        let root_path = root.path.clone();
        let discovered = tokio::task::spawn_blocking(move || {
            discover_subtitles(FsPath::new(&item_path), FsPath::new(&root_path))
        })
        .await
        .map_err(|_| EmbyError::Internal("blocking task join failed".to_owned()))?;
        match discovered {
            Ok(local) => {
                let local_paths: Vec<&str> = local
                    .iter()
                    .map(|subtitle| subtitle.path.as_str())
                    .collect();
                let (assignments, exhausted) =
                    allocate_local_subtitle_indexes(&used, &stored_local, &local_paths);
                if exhausted {
                    tracing::warn!(
                        item_id = item.id,
                        "本地外挂字幕索引已到达保留区上界，剩余字幕未暴露"
                    );
                }
                for (subtitle, index) in local.into_iter().zip(assignments) {
                    let Some(index) = index else {
                        continue;
                    };
                    let mut stream =
                        MediaStream::new(index, MediaStreamType::Subtitle, subtitle.format.clone());
                    stream.language = subtitle.language;
                    stream.title = subtitle.title;
                    stream.is_forced = subtitle.is_forced;
                    stream.is_default = subtitle.is_default;
                    stream.is_external = true;
                    stream.external_path = Some(subtitle.path);
                    stream.subtitle_format = Some(subtitle.format);
                    streams.push(stream);
                }
            }
            Err(error) => {
                // 发现失败（权限/IO 等）不得当作“本地字幕已全部删除”：沿用已持久化的外挂字幕流。
                tracing::warn!(
                    item_id = item.id,
                    error = ?error.kind(),
                    "发现本地外挂字幕失败，沿用已持久化的字幕流"
                );
                streams.extend(
                    item.media_streams
                        .iter()
                        .filter(|stream| {
                            stream.stream_type == MediaStreamType::Subtitle && stream.is_external
                        })
                        .cloned(),
                );
            }
        }
    }
    if let Some(managed_root) = state.managed_media_dir.as_ref() {
        let subtitles = LibrarySubtitleRepo::new(state.library.pools())
            .list_subtitles(item.id)
            .await?;
        for subtitle in subtitles {
            let index = MANAGED_SUBTITLE_INDEX_BASE.saturating_add(subtitle.id);
            let mut stream =
                MediaStream::new(index, MediaStreamType::Subtitle, subtitle.format.clone());
            stream.language = subtitle.language;
            stream.title = subtitle.title;
            stream.is_default = subtitle.is_default;
            stream.is_forced = subtitle.is_forced;
            stream.is_external = true;
            stream.external_path = Some(
                managed_root
                    .join("subtitles")
                    .join(item.id.to_string())
                    .join(&subtitle.stored_name)
                    .to_string_lossy()
                    .into_owned(),
            );
            stream.subtitle_format = Some(subtitle.format);
            streams.push(stream);
        }
    }
    streams.sort_by_key(|stream| stream.index);
    Ok(streams)
}

async fn build_playback_info(
    state: &EmbyState,
    auth: &EmbyAuthContext,
    id_raw: &str,
) -> Result<Value, EmbyError> {
    let item_id = parse_i64_id(id_raw).ok_or(EmbyError::NotFound)?;
    let item = state
        .library
        .get_visible_item(item_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    if !matches!(
        item.item_type,
        LibraryItemType::Movie | LibraryItemType::Episode | LibraryItemType::Audio
    ) {
        return Err(EmbyError::NotFound);
    }
    let root = visible_item_root(state, &item).await?;
    let media_streams = effective_media_streams(state, &item, &root).await?;
    let streams: Vec<Value> = media_streams
        .iter()
        .map(|stream| emby_stream_json(stream, &root))
        .collect();
    let chapters = chapters_json(&item.chapters);
    let markers = markers_list(&item.markers);
    let intro_start = marker_ticks(item.markers.intro_start_ms);
    let intro_end = marker_ticks(item.markers.intro_end_ms);
    let credits_start = marker_ticks(item.markers.credits_start_ms);
    let default_audio = media_streams
        .iter()
        .find(|stream| stream.stream_type == MediaStreamType::Audio)
        .map(|stream| stream.index);
    let default_subtitle = media_streams
        .iter()
        .filter(|stream| stream.stream_type == MediaStreamType::Subtitle)
        .find(|stream| stream.is_default)
        .or_else(|| {
            media_streams
                .iter()
                .find(|stream| stream.stream_type == MediaStreamType::Subtitle)
        })
        .map(|stream| stream.index);
    let stream_path = match item.item_type {
        LibraryItemType::Audio => format!("/Audio/{}/stream", item.id),
        _ => format!("/Videos/{}/stream", item.id),
    };
    let direct_stream_url = format!(
        "{stream_path}?Static=true&MediaSourceId={}&api_key={}",
        item.id, auth.token
    );
    let container = item.container.clone().unwrap_or_default();
    let mut source = Map::new();
    source.insert("Id".to_owned(), json!(item.id.to_string()));
    source.insert("Name".to_owned(), json!(item.title));
    source.insert(
        "Path".to_owned(),
        json!(
            virtual_library_path(&root, &item.path)
                .unwrap_or_else(|| format!("/library/{}", root.id))
        ),
    );
    source.insert("Container".to_owned(), json!(container));
    source.insert("Protocol".to_owned(), json!("File"));
    if let Some(size) = item.file_size {
        source.insert("Size".to_owned(), json!(size));
    }
    source.insert("SupportsDirectPlay".to_owned(), json!(true));
    source.insert("SupportsDirectStream".to_owned(), json!(true));
    source.insert("SupportsTranscoding".to_owned(), json!(false));
    source.insert("IsRemote".to_owned(), json!(false));
    source.insert("DirectStreamUrl".to_owned(), json!(direct_stream_url));
    source.insert("MediaStreams".to_owned(), Value::Array(streams.clone()));
    source.insert("DefaultAudioStreamIndex".to_owned(), json!(default_audio));
    source.insert(
        "DefaultSubtitleStreamIndex".to_owned(),
        json!(default_subtitle),
    );
    source.insert("Chapters".to_owned(), Value::Array(chapters.clone()));
    source.insert("IntroStart".to_owned(), json!(intro_start));
    source.insert("IntroEnd".to_owned(), json!(intro_end));
    source.insert("CreditsStart".to_owned(), json!(credits_start));
    source.insert("Markers".to_owned(), Value::Array(markers.clone()));
    if let Some(duration) = item.duration_ticks {
        source.insert("RunTimeTicks".to_owned(), json!(duration));
    }
    if let Some(etag) = &item.etag {
        source.insert("ETag".to_owned(), json!(etag));
    }
    Ok(json!({
        "MediaSources": [Value::Object(source)],
        "MediaStreams": streams,
        "PlaySessionId": format!("{}-{}", auth.session.id, random_hex(8)),
        "SupportsDirectPlay": true,
        "SupportsDirectStream": true,
        "SupportsTranscoding": false,
        "IntroStart": intro_start,
        "IntroEnd": intro_end,
        "CreditsStart": credits_start,
        "Markers": markers,
        "Chapters": chapters
    }))
}

// ---------------------------------------------------------------------------
// Streams / Subtitles / Images
// ---------------------------------------------------------------------------

async fn video_stream(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    method: Method,
) -> Result<Response, EmbyError> {
    let client_ip = resolve_playback_client_ip(peer, &headers, &state.trusted_proxies);
    stream_item(
        &state,
        &auth,
        &id,
        &headers,
        method == Method::HEAD,
        client_ip,
    )
    .await
}

async fn audio_stream(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    method: Method,
) -> Result<Response, EmbyError> {
    let client_ip = resolve_playback_client_ip(peer, &headers, &state.trusted_proxies);
    stream_item(
        &state,
        &auth,
        &id,
        &headers,
        method == Method::HEAD,
        client_ip,
    )
    .await
}

async fn video_stream_variant(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((id, stream_name)): AxumPath<(String, String)>,
    headers: HeaderMap,
    method: Method,
) -> Result<Response, EmbyError> {
    let client_ip = resolve_playback_client_ip(peer, &headers, &state.trusted_proxies);
    let lower = stream_name.to_ascii_lowercase();
    let extension = lower.strip_prefix("stream.").ok_or(EmbyError::NotFound)?;
    if !matches!(
        extension,
        "mkv"
            | "mp4"
            | "m4v"
            | "mov"
            | "webm"
            | "avi"
            | "ts"
            | "m4b"
            | "mp3"
            | "flac"
            | "aac"
            | "opus"
            | "ogg"
            | "wav"
    ) {
        return Err(EmbyError::NotFound);
    }
    stream_item(
        &state,
        &auth,
        &id,
        &headers,
        method == Method::HEAD,
        client_ip,
    )
    .await
}

async fn stream_item(
    state: &EmbyState,
    auth: &EmbyAuthContext,
    id_raw: &str,
    headers: &HeaderMap,
    head_only: bool,
    client_ip: Option<IpAddr>,
) -> Result<Response, EmbyError> {
    let item_id = parse_i64_id(id_raw).ok_or(EmbyError::NotFound)?;
    let item = state
        .library
        .get_visible_item(item_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    if !matches!(
        item.item_type,
        LibraryItemType::Movie | LibraryItemType::Episode | LibraryItemType::Audio
    ) {
        return Err(EmbyError::NotFound);
    }
    let root = visible_item_root(state, &item).await?;
    if item.is_strm {
        let root_for_strm = root.clone();
        let item_path = item.path.clone();
        let permit = acquire_file_read_permit(state)?;
        let (target, permit) = run_blocking_with_permit(permit, move || {
            resolve_strm_target(&root_for_strm, FsPath::new(&item_path))
        })
        .await?;
        drop(permit);
        let target = target?;
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::FOUND;
        let location = HeaderValue::from_str(&target.url).map_err(|_| EmbyError::BadRequest)?;
        let response_headers = response.headers_mut();
        response_headers.insert(header::LOCATION, location);
        response_headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        response_headers.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        return Ok(response);
    }
    let permit = acquire_stream_permit(state)?;
    let root_path = root.path.clone();
    let item_path = item.path.clone();
    let (opened, permit) = run_blocking_with_permit(permit, move || {
        open_contained_file(FsPath::new(&root_path), FsPath::new(&item_path))
    })
    .await?;
    let opened = opened?;
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let mut response = build_stream_response(
        opened.file,
        opened.len,
        opened.content_type,
        range,
        head_only,
        Some(permit),
    );
    if !head_only && response.status().is_success() {
        let session_key = playback_session_key(auth);
        let bitrate = estimate_bitrate_bps(&item);
        response = wrap_playback_response(
            response,
            state.playback_sessions.as_ref(),
            &session_key,
            client_ip,
            bitrate,
        );
    }
    Ok(response)
}

/// 获取本地整文件读取许可；满载时返回 429（`EmbyError::Busy`）。
fn acquire_file_read_permit(
    state: &EmbyState,
) -> Result<tokio::sync::OwnedSemaphorePermit, EmbyError> {
    state
        .file_read_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| EmbyError::Busy)
}

/// 获取并发直连流许可；满载时返回 429（`EmbyError::Busy`）。许可随后移入响应体，
/// 直到流传输结束或客户端断开才释放。
fn acquire_stream_permit(
    state: &EmbyState,
) -> Result<tokio::sync::OwnedSemaphorePermit, EmbyError> {
    state
        .stream_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| EmbyError::Busy)
}

/// 把 `OwnedSemaphorePermit` **移入** `spawn_blocking` 闭包，并在阻塞工作完成后
/// 把许可原样返回给调用方（用于移入响应体或随错误释放）。
///
/// 即使客户端断开导致 handler future 被取消/丢弃，`JoinHandle` 被丢弃也不会取消
/// 正在执行的阻塞任务；许可只在闭包真正返回后才随返回值/析构释放，因此并发文件
/// 句柄与 256 KiB 缓冲区始终受信号量额度约束。
async fn run_blocking_with_permit<T, F>(
    permit: tokio::sync::OwnedSemaphorePermit,
    work: F,
) -> Result<(Result<T, EmbyError>, tokio::sync::OwnedSemaphorePermit), EmbyError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, EmbyError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let result = work();
        (result, permit)
    })
    .await
    .map_err(|_| EmbyError::Internal("blocking task join failed".to_owned()))
}

async fn subtitle_stream(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath((id, source_id, index, stream_name)): AxumPath<(String, String, String, String)>,
) -> Result<Response, EmbyError> {
    let _ = &auth;
    let item_id = parse_i64_id(&id).ok_or(EmbyError::NotFound)?;
    if source_id.trim() != item_id.to_string() {
        return Err(EmbyError::NotFound);
    }
    let lower = stream_name.to_ascii_lowercase();
    let format = lower.strip_prefix("stream.").ok_or(EmbyError::NotFound)?;
    if subtitle_format_from_extension(format).is_none() {
        return Err(EmbyError::BadRequest);
    }
    let index: i64 = index.trim().parse().map_err(|_| EmbyError::BadRequest)?;
    let item = state
        .library
        .get_visible_item(item_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    let root = visible_item_root(&state, &item).await?;
    let media_streams = effective_media_streams(&state, &item, &root).await?;
    let stream = media_streams
        .iter()
        .find(|stream| {
            stream.index == index
                && stream.stream_type == MediaStreamType::Subtitle
                && stream.is_external
        })
        .cloned()
        .ok_or(EmbyError::NotFound)?;
    let external_path = stream.external_path.clone().ok_or(EmbyError::NotFound)?;
    let permit = acquire_file_read_permit(&state)?;
    let anchor_path = match state.managed_media_dir.as_ref() {
        Some(managed)
            if is_managed_subtitle_path(managed, item.id, FsPath::new(&external_path)) =>
        {
            managed.clone()
        }
        _ => PathBuf::from(&root.path),
    };
    let (bytes, permit) = run_blocking_with_permit(permit, move || {
        read_contained_bounded(
            FsPath::new(&anchor_path),
            FsPath::new(&external_path),
            MAX_SUBTITLE_BYTES,
        )
    })
    .await?;
    let bytes = bytes?;
    let format = stream
        .subtitle_format
        .as_deref()
        .unwrap_or(stream.codec.as_str());
    let mut response = Response::new(permit_bytes_body(bytes, permit));
    *response.status_mut() = StatusCode::OK;
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(subtitle_content_type(format)),
    );
    response_headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

fn image_etag_value(etag: &str) -> Result<HeaderValue, EmbyError> {
    HeaderValue::from_str(etag).map_err(|_| EmbyError::Internal("etag".to_owned()))
}

/// 304 响应：空 body、强 ETag、私有缓存与 nosniff；不获取也不持有读取许可。
fn image_not_modified_response(etag: &str) -> Result<Response, EmbyError> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    let response_headers = response.headers_mut();
    response_headers.insert(header::ETAG, image_etag_value(etag)?);
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    response_headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

/// 200 响应：共享 `Bytes` 零拷贝惰性响应体（许可移入响应体直到消费/丢弃）。
fn image_entry_response(
    entry: &CoverCacheEntry,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response, EmbyError> {
    let content_length = HeaderValue::from_str(&entry.bytes.len().to_string())
        .map_err(|_| EmbyError::Internal("content length".to_owned()))?;
    let mut response = Response::new(cached_bytes_body(entry.bytes.clone(), permit));
    *response.status_mut() = StatusCode::OK;
    let response_headers = response.headers_mut();
    response_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(entry.mime));
    response_headers.insert(header::ETAG, image_etag_value(&entry.etag)?);
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    response_headers.insert(header::CONTENT_LENGTH, content_length);
    response_headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    response_headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    Ok(response)
}

/// 用刚加载（或命中后已复核）的条目生成最终响应：`If-None-Match` 命中时丢弃许可
/// 并返回 304，否则把许可移入 200 响应体。
fn image_entry_outcome(
    headers: &HeaderMap,
    entry: &CoverCacheEntry,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response, EmbyError> {
    if if_none_match_matches(headers, &entry.etag) {
        drop(permit);
        return image_not_modified_response(&entry.etag);
    }
    image_entry_response(entry, permit)
}

/// 本地图片的可缓存来源（由 DB 元数据决定，不含磁盘 stat）。
enum ImageCacheSource {
    /// `poster_path` / `backdrop_path` 指向的本地图片文件。
    LocalFile { path: String },
    /// Audio 条目自身的内嵌封面。
    AudioEmbedded { path: String },
    /// MusicAlbum 前 4 个非 strm 子 Audio 条目的内嵌封面（按顺序尝试）。
    AlbumEmbedded { children: Vec<LibraryItem> },
}

impl ImageCacheSource {
    /// DB 派生来源指纹（缓存键的 `source` 字段）。
    fn fingerprint(&self) -> String {
        match self {
            Self::LocalFile { path } | Self::AudioEmbedded { path } => path.clone(),
            Self::AlbumEmbedded { children } => album_children_fingerprint(children),
        }
    }

    /// DB 派生 mtime（缓存键的 `mtime` 字段）。
    fn db_mtime(&self, item: &LibraryItem) -> Option<i64> {
        match self {
            Self::LocalFile { .. } | Self::AudioEmbedded { .. } => item.file_mtime,
            Self::AlbumEmbedded { children } => children.first().and_then(|child| child.file_mtime),
        }
    }
}

/// MusicAlbum 内嵌封面来源指纹：每个子条目 `id|updated_at|path`，换行连接。
fn album_children_fingerprint(children: &[LibraryItem]) -> String {
    let mut fingerprint = String::new();
    for child in children {
        fingerprint.push_str(&child.id.to_string());
        fingerprint.push('|');
        fingerprint.push_str(&child.updated_at.to_string());
        fingerprint.push('|');
        fingerprint.push_str(&child.path);
        fingerprint.push('\n');
    }
    fingerprint
}

/// 在阻塞任务中按来源读取图片并构建缓存条目（保持原有的安全读取/嗅探语义）。
///
/// 返回 `Ok(None)` 表示该来源没有可用封面（调用方继续走受信任的远程 302 / 404）；
/// 本地文件读取/嗅探失败按原有行为作为错误返回。
enum AlbumCandidateOutcome {
    Skipped(CoverCandidateStamp),
    Loaded {
        bytes: Vec<u8>,
        mime: &'static str,
        stamp: Option<CoverSourceStamp>,
    },
}

async fn load_image_entry(
    root_path: &FsPath,
    source: &ImageCacheSource,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<(Option<CoverCacheEntry>, tokio::sync::OwnedSemaphorePermit), EmbyError> {
    let root_path = root_path.to_path_buf();
    match source {
        ImageCacheSource::LocalFile { path } => {
            let path = path.clone();
            let (loaded, permit) = run_blocking_with_permit(permit, move || {
                match read_contained_image_candidate(
                    FsPath::new(&root_path),
                    FsPath::new(&path),
                    MAX_IMAGE_BYTES,
                ) {
                    CoverImageRead::OpenFailed(error) | CoverImageRead::Unusable { error, .. } => {
                        Err(error)
                    }
                    CoverImageRead::Loaded { bytes, stamp } => {
                        let mime = sniff_image_mime(&bytes).ok_or(EmbyError::NotFound)?;
                        let etag = cover_etag(&bytes);
                        Ok(CoverCacheEntry::new(etag, mime, Bytes::from(bytes), stamp))
                    }
                }
            })
            .await?;
            Ok((Some(loaded?), permit))
        }
        ImageCacheSource::AudioEmbedded { path } => {
            let path = path.clone();
            let (loaded, permit) = run_blocking_with_permit(permit, move || {
                match read_embedded_cover_candidate(FsPath::new(&root_path), FsPath::new(&path)) {
                    // 打开失败/没有内嵌封面：返回 Ok(None) 以回退到受信任的远程 poster_url。
                    CoverEmbeddedRead::OpenFailed(_) | CoverEmbeddedRead::Skipped(_) => Ok(None),
                    CoverEmbeddedRead::Loaded { bytes, stamp, .. } => {
                        let mime = sniff_image_mime(&bytes).ok_or(EmbyError::NotFound)?;
                        let etag = cover_etag(&bytes);
                        Ok(Some(CoverCacheEntry::new(
                            etag,
                            mime,
                            Bytes::from(bytes),
                            stamp,
                        )))
                    }
                }
            })
            .await?;
            Ok((loaded?, permit))
        }
        ImageCacheSource::AlbumEmbedded { children } => {
            let mut permit = permit;
            let mut skipped: Vec<CoverCandidateStamp> = Vec::new();
            for child in children {
                let root_path = root_path.clone();
                let child_path = child.path.clone();
                let (outcome, returned) = run_blocking_with_permit(permit, move || {
                    let root_fs = FsPath::new(&root_path);
                    let path_fs = FsPath::new(&child_path);
                    let skipped_candidate = |stamp: Option<CoverSourceStamp>| match stamp {
                        Some(stamp) => CoverCandidateStamp::present(root_fs, path_fs, &stamp),
                        None => CoverCandidateStamp::absent(root_fs, path_fs),
                    };
                    match read_embedded_cover_candidate(root_fs, path_fs) {
                        CoverEmbeddedRead::OpenFailed(_) => Ok(AlbumCandidateOutcome::Skipped(
                            CoverCandidateStamp::absent(root_fs, path_fs),
                        )),
                        CoverEmbeddedRead::Skipped(stamp) => {
                            Ok(AlbumCandidateOutcome::Skipped(skipped_candidate(stamp)))
                        }
                        CoverEmbeddedRead::Loaded { bytes, mime, stamp } => {
                            if sniff_image_mime(&bytes).is_none() {
                                Ok(AlbumCandidateOutcome::Skipped(skipped_candidate(stamp)))
                            } else {
                                Ok(AlbumCandidateOutcome::Loaded { bytes, mime, stamp })
                            }
                        }
                    }
                })
                .await?;
                permit = returned;
                match outcome? {
                    AlbumCandidateOutcome::Skipped(stamp) => skipped.push(stamp),
                    AlbumCandidateOutcome::Loaded { bytes, mime, stamp } => {
                        let etag = cover_etag(&bytes);
                        return Ok((
                            Some(CoverCacheEntry::with_candidates(
                                etag,
                                mime,
                                Bytes::from(bytes),
                                stamp,
                                skipped,
                            )),
                            permit,
                        ));
                    }
                }
            }
            Ok((None, permit))
        }
    }
}

/// 无本地封面时的远程 302 / 404 行为（不缓存）。
fn remote_image_or_not_found(item: &LibraryItem, kind: &str) -> Result<Response, EmbyError> {
    let remote = match kind {
        "primary" => item.poster_url.as_deref(),
        "backdrop" | "art" => item.backdrop_url.as_deref(),
        _ => None,
    };
    if let Some(url) = remote {
        if is_trusted_tmdb_image_url(url) {
            let location = HeaderValue::from_str(url).map_err(|_| EmbyError::BadRequest)?;
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::FOUND;
            let response_headers = response.headers_mut();
            response_headers.insert(header::LOCATION, location);
            response_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response_headers.insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            return Ok(response);
        }
    }
    Err(EmbyError::NotFound)
}

fn is_trusted_tmdb_image_url(raw: &str) -> bool {
    if raw.len() > 2048 || raw.chars().any(char::is_control) {
        return false;
    }
    if !raw.starts_with("https://image.tmdb.org/") {
        return false;
    }
    match url::Url::parse(raw) {
        Ok(parsed) => {
            parsed.scheme() == "https"
                && parsed.host_str() == Some("image.tmdb.org")
                && parsed.port().is_none()
                && parsed.username().is_empty()
                && parsed.password().is_none()
        }
        Err(_) => false,
    }
}

async fn item_image(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath((id, image_type)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, EmbyError> {
    let _ = &auth;
    let item_id = parse_i64_id(&id).ok_or(EmbyError::NotFound)?;
    let item = state
        .library
        .get_visible_item(item_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    let root = visible_item_root(&state, &item).await?;
    let kind = image_type.to_ascii_lowercase();
    let local_path = match kind.as_str() {
        "primary" => item.poster_path.clone(),
        "backdrop" | "art" | "banner" | "thumb" => item
            .backdrop_path
            .clone()
            .or_else(|| item.poster_path.clone()),
        _ => None,
    };

    // 认证与可见性检查已通过；缓存键完全由 DB 元数据派生，且必须在任何缓存查询前
    // 完成（MusicAlbum 的子条目查询也属于键派生的一部分）。
    let source = if let Some(path) = local_path {
        Some(ImageCacheSource::LocalFile { path })
    } else if kind == "primary" && item.item_type == LibraryItemType::Audio && !item.is_strm {
        Some(ImageCacheSource::AudioEmbedded {
            path: item.path.clone(),
        })
    } else if kind == "primary" && item.item_type == LibraryItemType::MusicAlbum {
        let filter = LibraryItemFilter {
            root_ids: Some(vec![item.root_id]),
            parent_id: Some(item.id),
            item_types: vec![LibraryItemType::Audio],
            limit: Some(4),
            ..LibraryItemFilter::default()
        };
        match state.library.list_items(&filter).await {
            Ok(children) => {
                let children: Vec<LibraryItem> = children
                    .into_iter()
                    .filter(|child| !child.is_strm)
                    .collect();
                if children.is_empty() {
                    None
                } else {
                    Some(ImageCacheSource::AlbumEmbedded { children })
                }
            }
            // 保持原有行为：子条目查询失败时继续尝试受信任的远程 URL。
            Err(_) => None,
        }
    } else {
        None
    };

    let Some(source) = source else {
        return remote_image_or_not_found(&item, &kind);
    };
    // 托管封面（`managed_media_dir/artwork/`）以托管根目录为 containment 锚点；
    // 源目录本地图片仍以媒体库根目录为锚点，两者都走 fd-relative 校验。
    let image_anchor = match (&source, state.managed_media_dir.as_ref()) {
        (ImageCacheSource::LocalFile { path }, Some(managed))
            if is_managed_artwork_path(managed, path) =>
        {
            managed.clone()
        }
        _ => PathBuf::from(&root.path),
    };
    let variant = if kind == "primary" {
        "primary"
    } else {
        "backdrop"
    };
    let key = CoverCacheKey::new(
        item.id.to_string(),
        item.updated_at,
        variant,
        source.fingerprint(),
        source.db_mtime(&item),
    );

    if let Some(entry) = state.cover_cache.get(&key) {
        // 缓存命中（含 304 条件请求）同样必须取得读取许可并在阻塞任务中复核元数据；
        // 只有赢家来源与更高优先级候选链全部保持原状时才允许返回 304/200。
        let permit = acquire_file_read_permit(&state)?;
        let candidate = entry.clone();
        let (fresh, permit) =
            run_blocking_with_permit(permit, move || Ok(candidate.is_fresh())).await?;
        if fresh? {
            return image_entry_outcome(&headers, &entry, permit);
        }
        state.cover_cache.remove(&key);
        // 来源已过期：沿用已持有的许可重新读取。
        let reloaded = load_image_entry(&image_anchor, &source, permit).await;
        return match reloaded {
            Ok((Some(entry), permit)) => {
                if entry.source.is_some() {
                    state.cover_cache.insert(key, entry.clone());
                }
                image_entry_outcome(&headers, &entry, permit)
            }
            Ok((None, permit)) => {
                drop(permit);
                remote_image_or_not_found(&item, &kind)
            }
            Err(error) => Err(error),
        };
    }

    let permit = acquire_file_read_permit(&state)?;
    match load_image_entry(&image_anchor, &source, permit).await {
        Ok((Some(entry), permit)) => {
            if entry.source.is_some() {
                state.cover_cache.insert(key, entry.clone());
            }
            image_entry_outcome(&headers, &entry, permit)
        }
        // 没有本地封面（内嵌读取失败）：保持原有行为，继续尝试受信任的远程 URL。
        Ok((None, permit)) => {
            drop(permit);
            remote_image_or_not_found(&item, &kind)
        }
        Err(error) => Err(error),
    }
}

// ---------------------------------------------------------------------------
// Playback sessions / played state
// ---------------------------------------------------------------------------

async fn session_capabilities(_auth: EmbyAuthContext) -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn session_logout(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
) -> Result<StatusCode, EmbyError> {
    state
        .sessions
        .revoke(&auth.token)
        .await
        .map_err(EmbyError::Storage)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn user_logout(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath(uid): AxumPath<String>,
) -> Result<StatusCode, EmbyError> {
    ensure_self(&auth, &uid)?;
    state
        .sessions
        .revoke(&auth.token)
        .await
        .map_err(EmbyError::Storage)?;
    Ok(StatusCode::NO_CONTENT)
}

fn deserialize_optional_id<'de, D>(deserializer: D) -> Result<OptString, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(Value::String(text)) => Some(text),
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    })
}

#[derive(Debug, Default, Deserialize)]
struct PlaybackReport {
    #[serde(
        rename = "ItemId",
        default,
        deserialize_with = "deserialize_optional_id"
    )]
    item_id: OptString,
    #[serde(rename = "PositionTicks", default)]
    position_ticks: Option<i64>,
    #[serde(rename = "Played", default)]
    played: Option<bool>,
    #[serde(rename = "IsPaused", default)]
    is_paused: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportKind {
    Playing,
    Progress,
    Stopped,
}

async fn session_playing(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    payload: Result<Json<PlaybackReport>, JsonRejection>,
) -> Result<StatusCode, EmbyError> {
    let client_ip = resolve_playback_client_ip(peer, &headers, &state.trusted_proxies);
    report_progress(&state, &auth, payload, ReportKind::Playing, client_ip).await
}

async fn session_progress(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    payload: Result<Json<PlaybackReport>, JsonRejection>,
) -> Result<StatusCode, EmbyError> {
    let client_ip = resolve_playback_client_ip(peer, &headers, &state.trusted_proxies);
    report_progress(&state, &auth, payload, ReportKind::Progress, client_ip).await
}

async fn session_stopped(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    payload: Result<Json<PlaybackReport>, JsonRejection>,
) -> Result<StatusCode, EmbyError> {
    let client_ip = resolve_playback_client_ip(peer, &headers, &state.trusted_proxies);
    report_progress(&state, &auth, payload, ReportKind::Stopped, client_ip).await
}

fn auto_played(duration_ticks: Option<i64>, position_ticks: i64) -> bool {
    duration_ticks
        .is_some_and(|duration| duration > 0 && position_ticks >= duration - duration / 10)
}

async fn report_progress(
    state: &EmbyState,
    auth: &EmbyAuthContext,
    payload: Result<Json<PlaybackReport>, JsonRejection>,
    kind: ReportKind,
    client_ip: Option<IpAddr>,
) -> Result<StatusCode, EmbyError> {
    let report = payload.map_err(|_| EmbyError::BadRequest)?.0;
    let item_id = report
        .item_id
        .as_deref()
        .and_then(parse_i64_id)
        .ok_or(EmbyError::BadRequest)?;
    let item = state
        .library
        .get_visible_item(item_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    if !is_playable_item(&item) {
        return Err(EmbyError::NotFound);
    }
    ensure_item_root_enabled(state, &item).await?;
    if kind == ReportKind::Stopped {
        if let Some(tracker) = state.playback_sessions.as_ref() {
            tracker.end(&playback_session_key(auth));
        }
    } else if report.is_paused.as_bool() != Some(true) {
        if let (Some(tracker), Some(ip)) = (state.playback_sessions.as_ref(), client_ip) {
            tracker.report(playback_session_key(auth), ip, estimate_bitrate_bps(&item));
        }
    }
    let position = match kind {
        ReportKind::Playing => report.position_ticks.filter(|ticks| *ticks > 0),
        ReportKind::Progress | ReportKind::Stopped => report.position_ticks,
    };
    let completed = kind == ReportKind::Stopped
        && (report.played == Some(true)
            || position.is_some_and(|ticks| auto_played(item.duration_ticks, ticks)));
    if completed {
        let _ = state
            .play_states
            .set_played(auth.user.id, item_id, true)
            .await
            .map_err(EmbyError::Storage)?;
    } else {
        let _ = state
            .play_states
            .upsert_progress(auth.user.id, item_id, position)
            .await
            .map_err(EmbyError::Storage)?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn mark_played(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath((uid, id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, EmbyError> {
    let user_id = ensure_self(&auth, &uid)?;
    let item_id = parse_i64_id(&id).ok_or(EmbyError::NotFound)?;
    let item = state
        .library
        .get_visible_item(item_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    if !is_playable_item(&item) {
        return Err(EmbyError::NotFound);
    }
    ensure_item_root_enabled(&state, &item).await?;
    let play = state
        .play_states
        .set_played(user_id, item_id, true)
        .await
        .map_err(EmbyError::Storage)?;
    Ok(Json(user_data_json(Some((
        play.position_ticks,
        play.played,
        play.play_count,
    )))))
}

async fn unmark_played(
    State(state): State<EmbyState>,
    auth: EmbyAuthContext,
    AxumPath((uid, id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, EmbyError> {
    let user_id = ensure_self(&auth, &uid)?;
    let item_id = parse_i64_id(&id).ok_or(EmbyError::NotFound)?;
    let item = state
        .library
        .get_visible_item(item_id)
        .await?
        .ok_or(EmbyError::NotFound)?;
    if !is_playable_item(&item) {
        return Err(EmbyError::NotFound);
    }
    ensure_item_root_enabled(&state, &item).await?;
    let play = state
        .play_states
        .set_played(user_id, item_id, false)
        .await
        .map_err(EmbyError::Storage)?;
    Ok(Json(user_data_json(Some((
        play.position_ticks,
        play.played,
        play.play_count,
    )))))
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::http::Request;
    use omni_core::PlaybackSessionTracker;
    use tower::ServiceExt as _;

    #[test]
    fn auto_played_uses_exact_ninety_percent_threshold_without_overflow() {
        assert!(!auto_played(None, 540_000_000));
        assert!(!auto_played(Some(0), 0));
        assert!(!auto_played(Some(600_000_000), 539_999_999));
        assert!(auto_played(Some(600_000_000), 540_000_000));
        let duration = i64::MAX;
        let threshold = duration - duration / 10;
        assert!(!auto_played(Some(duration), threshold - 1));
        assert!(auto_played(Some(duration), threshold));
    }

    #[tokio::test]
    async fn dropping_handler_future_keeps_permit_until_blocking_work_finishes() {
        use std::sync::Arc;
        use std::time::Duration;

        use tokio::sync::Semaphore;

        let semaphore = Arc::new(Semaphore::new(1));
        let permit = semaphore.clone().acquire_owned().await.expect("permit");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let handle = tokio::spawn(async move {
            let _ = run_blocking_with_permit(permit, move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok::<(), EmbyError>(())
            })
            .await;
        });
        started_rx.await.expect("blocking closure started");
        handle.abort();
        let _ = handle.await;
        // 给 abort 后的 future 析构留出时间：阻塞闭包仍在运行，许可必须仍被持有。
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            semaphore.available_permits(),
            0,
            "permit must stay held while the blocking closure is still running"
        );
        release_tx.send(()).expect("release blocking closure");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while semaphore.available_permits() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "permit was never released after the blocking closure finished"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[test]
    fn explicit_auth_headers_fail_closed() {
        let empty = HeaderMap::new();
        assert_eq!(
            extract_explicit_token(&empty).expect("no explicit header"),
            None
        );

        let mut token_header = HeaderMap::new();
        token_header.insert("x-emby-token", HeaderValue::from_static("tok-1"));
        assert_eq!(
            extract_explicit_token(&token_header).expect("token header"),
            Some("tok-1".to_owned())
        );

        let mut empty_value = HeaderMap::new();
        empty_value.insert("x-emby-token", HeaderValue::from_static("   "));
        assert!(matches!(
            extract_explicit_token(&empty_value),
            Err(EmbyError::Unauthorized)
        ));

        let mut duplicate = HeaderMap::new();
        duplicate.append("x-emby-token", HeaderValue::from_static("tok-1"));
        duplicate.append("x-emby-token", HeaderValue::from_static("tok-1"));
        assert!(matches!(
            extract_explicit_token(&duplicate),
            Err(EmbyError::Unauthorized)
        ));

        let mut non_utf8 = HeaderMap::new();
        non_utf8.insert(
            "authorization",
            HeaderValue::from_bytes(b"Bearer \xff\xfe").expect("header value bytes"),
        );
        assert!(matches!(
            extract_explicit_token(&non_utf8),
            Err(EmbyError::Unauthorized)
        ));

        for bad in [
            "Basic dXNlcjpwYXNz",
            "MediaBrowser",
            "Bearer",
            "Bearer   ",
            "Token=\"tok\"",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                "authorization",
                HeaderValue::from_str(bad).expect("header value"),
            );
            assert!(
                matches!(
                    extract_explicit_token(&headers),
                    Err(EmbyError::Unauthorized)
                ),
                "should reject Authorization: {bad}"
            );
        }

        for (name, value, expected) in [
            ("authorization", "Bearer tok-1", "tok-1"),
            (
                "x-emby-authorization",
                "MediaBrowser Client=\"c\", Token=\"tok-1\"",
                "tok-1",
            ),
            (
                "x-emby-authorization",
                "Emby Client=\"c\", DeviceId=\"d\", Token=tok-1",
                "tok-1",
            ),
            ("x-mediabrowser-token", "tok-1", "tok-1"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(name, HeaderValue::from_str(value).expect("header value"));
            assert_eq!(
                extract_explicit_token(&headers).expect("valid explicit header"),
                Some(expected.to_owned()),
                "header {name}: {value}"
            );
        }

        let mut conflict = HeaderMap::new();
        conflict.insert("x-emby-token", HeaderValue::from_static("tok-1"));
        conflict.insert("authorization", HeaderValue::from_static("Bearer tok-2"));
        assert!(matches!(
            extract_explicit_token(&conflict),
            Err(EmbyError::Unauthorized)
        ));

        let mut same = HeaderMap::new();
        same.insert("x-emby-token", HeaderValue::from_static("tok-1"));
        same.insert("authorization", HeaderValue::from_static("Bearer tok-1"));
        assert_eq!(
            extract_explicit_token(&same).expect("consistent headers"),
            Some("tok-1".to_owned())
        );
    }

    #[test]
    fn missing_connect_info_uses_anonymous_sentinel_without_trusting_xff() {
        let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted proxies");
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.7"));
        assert_eq!(
            resolve_client_ip(None, &headers, &trusted),
            ANONYMOUS_CLIENT_IP
        );
        let peer = Some(Extension(ConnectInfo(SocketAddr::from((
            [10, 0, 0, 1],
            1234,
        )))));
        assert_eq!(
            resolve_client_ip(peer, &headers, &trusted),
            "203.0.113.7".parse::<IpAddr>().expect("ip")
        );
    }

    #[test]
    fn info_auth_header_without_token_falls_back_to_other_sources() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-emby-authorization",
            HeaderValue::from_static(
                "MediaBrowser Client=\"c\", Device=\"d\", DeviceId=\"id\", Version=\"1\"",
            ),
        );
        assert_eq!(
            extract_explicit_token(&headers).expect("info header without token"),
            None,
            "info header alone does not provide a token"
        );

        let mut with_token = headers.clone();
        with_token.insert("x-emby-token", HeaderValue::from_static("tok-1"));
        assert_eq!(
            extract_explicit_token(&with_token).expect("token header"),
            Some("tok-1".to_owned())
        );

        let mut with_bearer = headers.clone();
        with_bearer.insert("authorization", HeaderValue::from_static("Bearer tok-2"));
        assert_eq!(
            extract_explicit_token(&with_bearer).expect("bearer header"),
            Some("tok-2".to_owned())
        );
    }

    #[test]
    fn auth_header_rejects_duplicate_token_keys_and_unterminated_quotes() {
        for bad in [
            "MediaBrowser Client=\"c\", Token=\"tok-1\", Token=\"tok-2\"",
            "MediaBrowser Token=tok-1, Token=tok-2",
            "MediaBrowser Token=\"\", Token=\"tok-2\"",
            "MediaBrowser Client=\"c\", Token=\"tok-1",
            "MediaBrowser Client=\"unterminated",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                "x-emby-authorization",
                HeaderValue::from_str(bad).expect("header value"),
            );
            assert!(
                matches!(
                    extract_explicit_token(&headers),
                    Err(EmbyError::Unauthorized)
                ),
                "should reject malformed auth header: {bad}"
            );
        }
        assert!(parse_auth_header("MediaBrowser Token=\"a\", Token=\"b\"").is_none());
        assert!(parse_auth_header("MediaBrowser Token=\"unterminated").is_none());
        let parsed =
            parse_auth_header("MediaBrowser Client=\"c\", Token=\"tok-1\"").expect("valid");
        assert_eq!(parsed.token.as_deref(), Some("tok-1"));
        assert_eq!(parsed.client.as_deref(), Some("c"));
    }

    #[test]
    fn duplicate_api_key_query_parameters_are_rejected() {
        assert_eq!(
            unique_query_param("api_key=one", "api_key").expect("single"),
            Some("one".to_owned())
        );
        assert!(matches!(
            unique_query_param("api_key=one&api_key=two", "api_key"),
            Err(EmbyError::Unauthorized)
        ));
        assert!(matches!(
            unique_query_param("api_key=one&api_key=", "api_key"),
            Err(EmbyError::Unauthorized)
        ));
        assert_eq!(
            unique_query_param("foo=1&bar=2", "api_key").expect("absent"),
            None
        );
        assert_eq!(
            unique_query_param("api_key=a%2Fb", "api_key").expect("encoded"),
            Some("a/b".to_owned())
        );
    }

    #[tokio::test]
    async fn image_cache_validates_before_304_and_revalidates_sources() {
        use std::sync::Arc;

        use omni_storage::vault::CredentialVault;
        use omni_storage::{
            Database, EmbySessionRepo, LibraryRepo, NewEmbySession, NewLibraryItem, NewLibraryRoot,
            NewUser, PlayStateRepo, UserRepo,
        };
        use tokio::sync::Semaphore;
        use tower::ServiceExt as _;

        use axum::http::Request;

        struct AcceptAllAuth;
        impl crate::EmbyAuth for AcceptAllAuth {
            fn verify_password<'a>(
                &'a self,
                password: String,
                encoded_hash: String,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<bool, EmbyError>> + Send + 'a>,
            > {
                Box::pin(async move { Ok(password == encoded_hash) })
            }

            fn dummy_verify<'a>(
                &'a self,
                _password: String,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<(), EmbyError>> + Send + 'a>,
            > {
                Box::pin(async move { Ok(()) })
            }
        }

        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let base = std::env::temp_dir().join(format!(
            "omni-emby-image-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).expect("temp dir creates");
        let _cleanup = Cleanup(base.clone());
        let database = Database::init(&format!("sqlite://{}", base.join("test.db").display()), 1)
            .await
            .expect("database initializes");
        let pool = database.pool().clone();
        let vault = CredentialVault::from_master_key(&[7_u8; 32]).expect("vault key");
        let users = UserRepo::new(pool.clone(), vault);
        let library = LibraryRepo::new(pool.clone());
        let play_states = PlayStateRepo::new(pool.clone());
        let sessions = EmbySessionRepo::new(pool.clone());
        let user = users
            .create(&NewUser {
                name: "alice".to_owned(),
                email: None,
                hashed_password: Some("stored-hash".to_owned()),
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user creates");
        let issued = sessions
            .issue(&NewEmbySession {
                user_id: user.id,
                token_version: user.token_version,
                client_name: Some("test".to_owned()),
                device_id: Some("device".to_owned()),
                device_name: Some("device".to_owned()),
                ttl_secs: 3600,
            })
            .await
            .expect("session issues");

        let root_dir = base.join("library");
        std::fs::create_dir_all(&root_dir).expect("root dir creates");
        let root = library
            .create_root(&NewLibraryRoot {
                name: "Movies".to_owned(),
                kind: LibraryRootKind::Movies,
                path: root_dir.to_string_lossy().into_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root creates");
        let movie_path = root_dir.join("movie.mkv");
        std::fs::write(&movie_path, b"not-a-real-video").expect("movie writes");
        let poster_path = root_dir.join("poster.jpg");
        let poster_jpeg: Vec<u8> = vec![
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00,
            0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xD9,
        ];
        std::fs::write(&poster_path, &poster_jpeg).expect("poster writes");
        let mut draft = NewLibraryItem::new(
            root.id,
            LibraryItemType::Movie,
            "Cached Movie",
            movie_path.to_string_lossy().into_owned(),
        );
        draft.poster_path = Some(poster_path.to_string_lossy().into_owned());
        draft.file_mtime = Some(1);
        let item = library.upsert_item(&draft).await.expect("item upserts");

        let state = EmbyState::new(
            users,
            library,
            play_states,
            sessions,
            Arc::new(AcceptAllAuth),
        )
        .with_file_read_semaphore(Arc::new(Semaphore::new(1)));
        let router = crate::build_emby_router(state.clone());
        let image_uri = format!("/Items/{}/Images/Primary", item.id);
        let request = |if_none_match: Option<&str>| {
            let mut builder = Request::builder()
                .method(Method::GET)
                .uri(&image_uri)
                .header("x-emby-token", issued.token.as_str());
            if let Some(etag) = if_none_match {
                builder = builder.header(header::IF_NONE_MATCH, etag);
            }
            builder.body(Body::empty()).expect("request builds")
        };

        // 首次 GET：本地 poster_path 读取并填充缓存。
        let first = router
            .clone()
            .oneshot(request(None))
            .await
            .expect("first response");
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(
            first
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("image/jpeg")
        );
        assert_eq!(
            first
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("private, max-age=3600")
        );
        assert_eq!(
            first
                .headers()
                .get("x-content-type-options")
                .and_then(|value| value.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            first
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .and_then(|value| value.to_str().ok()),
            Some("sandbox")
        );
        let first_len = poster_jpeg.len().to_string();
        assert_eq!(
            first
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some(first_len.as_str())
        );
        let first_etag = first
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .expect("etag")
            .to_owned();
        assert_eq!(first_etag, cover_etag(&poster_jpeg));
        assert_eq!(
            axum::body::to_bytes(first.into_body(), usize::MAX)
                .await
                .expect("first body")
                .as_ref(),
            poster_jpeg.as_slice()
        );
        assert_eq!(state.cover_cache.len(), 1);
        assert_eq!(state.cover_cache.total_bytes(), poster_jpeg.len());

        // 读取许可耗尽：缓存命中同样必须取得许可；条件 GET 返回 429，绝不未复核就返回 304。
        let held = state
            .file_read_semaphore
            .clone()
            .try_acquire_owned()
            .expect("sole read permit");
        let busy = router
            .clone()
            .oneshot(request(Some(first_etag.as_str())))
            .await
            .expect("busy response");
        assert_eq!(busy.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            state.file_read_semaphore.available_permits(),
            0,
            "busy conditional GET must not leak permits"
        );

        // 释放许可：文件未变化 → 复核通过 → 304，且许可归还。
        drop(held);
        let hits_before = state.cover_cache.hits();
        let conditional = router
            .clone()
            .oneshot(request(Some(first_etag.as_str())))
            .await
            .expect("conditional response");
        assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            conditional
                .headers()
                .get(header::ETAG)
                .and_then(|value| value.to_str().ok()),
            Some(first_etag.as_str())
        );
        assert_eq!(
            conditional
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("private, max-age=3600")
        );
        assert!(
            axum::body::to_bytes(conditional.into_body(), usize::MAX)
                .await
                .expect("304 body")
                .is_empty()
        );
        assert_eq!(state.cover_cache.hits(), hits_before + 1);
        assert_eq!(
            state.file_read_semaphore.available_permits(),
            1,
            "304 must return the read permit after validation"
        );

        // 删除源文件（数据库 updated_at 未变）：条件 GET 必须重新读取并返回 404，绝不返回陈旧 304。
        std::fs::remove_file(&poster_path).expect("remove poster");
        let after_delete = router
            .clone()
            .oneshot(request(Some(first_etag.as_str())))
            .await
            .expect("conditional after delete");
        assert_eq!(
            after_delete.status(),
            StatusCode::NOT_FOUND,
            "deleted poster must not return stale 304"
        );
        assert!(state.cover_cache.is_empty());

        // 重建 poster（不同长度/内容）：旧 ETag 不再匹配 → 200 新字节 + 新 ETag。
        let second_jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1, 0, 1, 2, 3, 4, 5, 6, 7, 0xFF, 0xD9];
        std::fs::write(&poster_path, &second_jpeg).expect("rewrite poster");
        let reloaded = router
            .clone()
            .oneshot(request(Some(first_etag.as_str())))
            .await
            .expect("reloaded response");
        assert_eq!(reloaded.status(), StatusCode::OK);
        let second_etag = cover_etag(&second_jpeg);
        assert_eq!(
            reloaded
                .headers()
                .get(header::ETAG)
                .and_then(|value| value.to_str().ok()),
            Some(second_etag.as_str())
        );
        assert_eq!(
            axum::body::to_bytes(reloaded.into_body(), usize::MAX)
                .await
                .expect("reloaded body")
                .as_ref(),
            second_jpeg.as_slice()
        );

        // 再次修改内容（长度变化）→ 缓存命中后来源复核为过期 → 返回新字节/新 ETag。
        let third_jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE2, 9, 9, 9, 0xFF, 0xD9];
        std::fs::write(&poster_path, &third_jpeg).expect("rewrite poster again");
        let refreshed = router
            .clone()
            .oneshot(request(Some(second_etag.as_str())))
            .await
            .expect("refreshed response");
        assert_eq!(refreshed.status(), StatusCode::OK);
        let third_etag = cover_etag(&third_jpeg);
        assert_eq!(
            refreshed
                .headers()
                .get(header::ETAG)
                .and_then(|value| value.to_str().ok()),
            Some(third_etag.as_str())
        );
        assert_eq!(
            axum::body::to_bytes(refreshed.into_body(), usize::MAX)
                .await
                .expect("refreshed body")
                .as_ref(),
            third_jpeg.as_slice()
        );
        assert!(state.cover_cache.hits() >= 2);

        // 新 ETag 与当前文件匹配：下一次条件 GET 返回 304。
        let fresh = router
            .clone()
            .oneshot(request(Some(third_etag.as_str())))
            .await
            .expect("fresh conditional response");
        assert_eq!(fresh.status(), StatusCode::NOT_MODIFIED);

        // symlink 替换 → 缓存复核失败，重读按 containment 拒绝（403 Forbidden，与未缓存前一致）。
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let alternate = root_dir.join("alternate.jpg");
            std::fs::write(&alternate, &third_jpeg).expect("alternate writes");
            std::fs::remove_file(&poster_path).expect("remove poster before symlink");
            symlink(&alternate, &poster_path).expect("symlink poster");
            let rejected = router
                .clone()
                .oneshot(request(Some(third_etag.as_str())))
                .await
                .expect("symlink response");
            assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
            assert!(state.cover_cache.is_empty());
        }
    }

    fn syncsafe_size(value: usize) -> [u8; 4] {
        let value = value as u32;
        [
            ((value >> 21) & 0x7f) as u8,
            ((value >> 14) & 0x7f) as u8,
            ((value >> 7) & 0x7f) as u8,
            (value & 0x7f) as u8,
        ]
    }

    fn apic_frame(mime: &str, picture_type: u8, data: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(0);
        body.extend_from_slice(mime.as_bytes());
        body.push(0);
        body.push(picture_type);
        body.push(0);
        body.extend_from_slice(data);
        let mut frame = Vec::new();
        frame.extend_from_slice(b"APIC");
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&body);
        frame
    }

    fn tit2_frame(title: &str) -> Vec<u8> {
        let mut body = vec![0_u8];
        body.extend_from_slice(title.as_bytes());
        let mut frame = Vec::new();
        frame.extend_from_slice(b"TIT2");
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&body);
        frame
    }

    fn id3v2_tag(frames: &[Vec<u8>]) -> Vec<u8> {
        let frames_len: usize = frames.iter().map(Vec::len).sum();
        let mut tag = Vec::with_capacity(10 + frames_len);
        tag.extend_from_slice(b"ID3");
        tag.extend_from_slice(&[3, 0, 0]);
        tag.extend_from_slice(&syncsafe_size(frames_len));
        for frame in frames {
            tag.extend_from_slice(frame);
        }
        tag
    }

    fn mpeg_frames() -> Vec<u8> {
        let mut bytes = Vec::new();
        for _ in 0..2 {
            let mut frame = vec![0_u8; 417];
            frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            bytes.extend_from_slice(&frame);
        }
        bytes
    }

    fn write_mp3_with_cover(path: &std::path::Path, image: &[u8], title: &str) {
        let tag = id3v2_tag(&[apic_frame("image/jpeg", 3, image), tit2_frame(title)]);
        let mut bytes = tag;
        bytes.extend_from_slice(&mpeg_frames());
        std::fs::write(path, bytes).expect("write mp3");
    }

    struct AcceptAllAuth;
    impl crate::EmbyAuth for AcceptAllAuth {
        fn verify_password<'a>(
            &'a self,
            password: String,
            encoded_hash: String,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, EmbyError>> + Send + 'a>>
        {
            Box::pin(async move { Ok(password == encoded_hash) })
        }

        fn dummy_verify<'a>(
            &'a self,
            _password: String,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), EmbyError>> + Send + 'a>>
        {
            Box::pin(async move { Ok(()) })
        }
    }

    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn image_test_setup(
        label: &str,
        root_kind: LibraryRootKind,
    ) -> (
        EmbyState,
        axum::Router,
        String,
        std::path::PathBuf,
        i64,
        i64,
        Cleanup,
    ) {
        use std::sync::Arc;

        use omni_storage::vault::CredentialVault;
        use omni_storage::{
            Database, EmbySessionRepo, LibraryRepo, NewEmbySession, NewLibraryRoot, NewUser,
            PlayStateRepo, UserRepo,
        };
        use tokio::sync::Semaphore;

        let base = std::env::temp_dir().join(format!(
            "omni-emby-image-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).expect("temp dir creates");
        let cleanup = Cleanup(base.clone());
        let database = Database::init(&format!("sqlite://{}", base.join("test.db").display()), 1)
            .await
            .expect("database initializes");
        let pool = database.pool().clone();
        let vault = CredentialVault::from_master_key(&[7_u8; 32]).expect("vault key");
        let users = UserRepo::new(pool.clone(), vault);
        let library = LibraryRepo::new(pool.clone());
        let play_states = PlayStateRepo::new(pool.clone());
        let sessions = EmbySessionRepo::new(pool.clone());
        let user = users
            .create(&NewUser {
                name: "alice".to_owned(),
                email: None,
                hashed_password: Some("stored-hash".to_owned()),
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user creates");
        let issued = sessions
            .issue(&NewEmbySession {
                user_id: user.id,
                token_version: user.token_version,
                client_name: Some("test".to_owned()),
                device_id: Some("device".to_owned()),
                device_name: Some("device".to_owned()),
                ttl_secs: 3600,
            })
            .await
            .expect("session issues");
        let root_dir = base.join("library");
        std::fs::create_dir_all(&root_dir).expect("root dir creates");
        let root = library
            .create_root(&NewLibraryRoot {
                name: "Library".to_owned(),
                kind: root_kind,
                path: root_dir.to_string_lossy().into_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root creates");
        let state = EmbyState::new(
            users,
            library,
            play_states,
            sessions,
            Arc::new(AcceptAllAuth),
        )
        .with_file_read_semaphore(Arc::new(Semaphore::new(1)));
        let router = crate::build_emby_router(state.clone());
        (
            state,
            router,
            issued.token,
            root_dir,
            root.id,
            user.id,
            cleanup,
        )
    }

    #[tokio::test]
    async fn audio_embedded_open_failure_falls_back_to_trusted_poster_url() {
        use omni_storage::NewLibraryItem;

        use axum::http::Request;
        use tower::ServiceExt as _;

        let (state, router, token, root_dir, root_id, _user_id, _cleanup) =
            image_test_setup("audio-fallback", LibraryRootKind::Music).await;
        let missing_audio = root_dir.join("missing.mp3");
        let mut draft = NewLibraryItem::new(
            root_id,
            LibraryItemType::Audio,
            "Missing Audio",
            missing_audio.to_string_lossy().into_owned(),
        );
        draft.poster_url = Some("https://image.tmdb.org/t/p/w500/poster.jpg".to_owned());
        let item = state.library.upsert_item(&draft).await.expect("audio item");
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/Items/{}/Images/Primary", item.id))
                    .header("x-emby-token", token.as_str())
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("image response");
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok()),
            Some("https://image.tmdb.org/t/p/w500/poster.jpg")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        assert!(state.cover_cache.is_empty());

        // 非受信任 URL 仍然 404（绝不重定向到任意外部主机）。
        let mut untrusted = NewLibraryItem::new(
            root_id,
            LibraryItemType::Audio,
            "Untrusted Audio",
            root_dir
                .join("missing-2.mp3")
                .to_string_lossy()
                .into_owned(),
        );
        untrusted.poster_url = Some("https://evil.example/poster.jpg".to_owned());
        let untrusted = state
            .library
            .upsert_item(&untrusted)
            .await
            .expect("untrusted audio item");
        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/Items/{}/Images/Primary", untrusted.id))
                    .header("x-emby-token", token.as_str())
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("untrusted image response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn album_embedded_cache_revalidates_higher_priority_child_changes() {
        use omni_storage::NewLibraryItem;

        use axum::http::Request;
        use tower::ServiceExt as _;

        let (state, router, token, root_dir, root_id, _user_id, _cleanup) =
            image_test_setup("album-priority", LibraryRootKind::Music).await;
        let album_dir = root_dir.join("album");
        std::fs::create_dir_all(&album_dir).expect("album dir");
        let mut album = NewLibraryItem::new(
            root_id,
            LibraryItemType::MusicAlbum,
            "Album",
            album_dir.to_string_lossy().into_owned(),
        );
        album.album_artist = Some("Artist".to_owned());
        let album = state.library.upsert_item(&album).await.expect("album item");
        let first_path = album_dir.join("01.mp3");
        let second_path = album_dir.join("02.mp3");
        // 第一首暂为无效音频（被跳过并记录存在戳）；第二首含封面 B。
        std::fs::write(&first_path, b"not-an-audio-file").expect("write invalid first");
        let cover_b = vec![
            0xFF_u8, 0xD8, 0xFF, 0xE0, b'C', b'O', b'V', b'E', b'R', b'B',
        ];
        write_mp3_with_cover(&second_path, &cover_b, "Second");
        for (index, path) in [(1_i64, &first_path), (2_i64, &second_path)] {
            let mut child = NewLibraryItem::new(
                root_id,
                LibraryItemType::Audio,
                format!("Track {index}"),
                path.to_string_lossy().into_owned(),
            );
            child.parent_id = Some(album.id);
            child.artist = Some("Artist".to_owned());
            state.library.upsert_item(&child).await.expect("child item");
        }

        let uri = format!("/Items/{}/Images/Primary", album.id);
        let request = |if_none_match: Option<&str>| {
            let mut builder = Request::builder()
                .method(Method::GET)
                .uri(&uri)
                .header("x-emby-token", token.as_str());
            if let Some(etag) = if_none_match {
                builder = builder.header(header::IF_NONE_MATCH, etag);
            }
            builder.body(Body::empty()).expect("request builds")
        };
        let first = router
            .clone()
            .oneshot(request(None))
            .await
            .expect("first response");
        assert_eq!(first.status(), StatusCode::OK);
        let first_etag = first
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .expect("etag")
            .to_owned();
        assert_eq!(
            axum::body::to_bytes(first.into_body(), usize::MAX)
                .await
                .expect("first body")
                .as_ref(),
            cover_b.as_slice()
        );

        // 不更新数据库 updated_at：把更高优先级的 01.mp3 换成含封面 A 的有效音频。
        let cover_a = vec![
            0xFF_u8, 0xD8, 0xFF, 0xE0, b'C', b'O', b'V', b'E', b'R', b'A',
        ];
        write_mp3_with_cover(&first_path, &cover_a, "First");
        let hits_before = state.cover_cache.hits();
        let refreshed = router
            .clone()
            .oneshot(request(Some(first_etag.as_str())))
            .await
            .expect("refreshed response");
        assert_eq!(
            refreshed.status(),
            StatusCode::OK,
            "changed higher-priority child must invalidate cached cover"
        );
        assert!(state.cover_cache.hits() > hits_before);
        let new_etag = refreshed
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .expect("new etag")
            .to_owned();
        assert_ne!(new_etag, first_etag);
        assert_eq!(
            axum::body::to_bytes(refreshed.into_body(), usize::MAX)
                .await
                .expect("refreshed body")
                .as_ref(),
            cover_a.as_slice()
        );

        // 内容改写但保持相同长度与 mtime：缓存命中只做 metadata 复核，必须返回 304。
        // 若命中路径解析了音频标签，01.mp3 已损坏会失败并回退到 02.mp3（ETag 不同）。
        let metadata = std::fs::metadata(&first_path).expect("first metadata");
        let original_modified = metadata.modified().expect("first mtime");
        let same_stamp_bytes = vec![0_u8; usize::try_from(metadata.len()).expect("len fits")];
        std::fs::write(&first_path, &same_stamp_bytes).expect("overwrite same length");
        std::fs::File::options()
            .write(true)
            .open(&first_path)
            .expect("open first")
            .set_modified(original_modified)
            .expect("restore mtime");
        let hits_before = state.cover_cache.hits();
        let conditional = router
            .oneshot(request(Some(new_etag.as_str())))
            .await
            .expect("conditional response");
        assert_eq!(
            conditional.status(),
            StatusCode::NOT_MODIFIED,
            "unchanged metadata must return cached 304 without audio tag parsing"
        );
        assert_eq!(state.cover_cache.hits(), hits_before + 1);
    }

    fn local_subtitle_alloc(
        embedded: &[i64],
        stored: &[(&str, i64)],
        local: &[&str],
    ) -> (Vec<Option<i64>>, bool) {
        let embedded: HashSet<i64> = embedded.iter().copied().collect();
        let stored: HashMap<String, i64> = stored
            .iter()
            .map(|(path, index)| ((*path).to_owned(), *index))
            .collect();
        allocate_local_subtitle_indexes(&embedded, &stored, local)
    }

    #[test]
    fn local_subtitle_indexes_keep_stored_slot_when_new_file_sorts_first() {
        // 已有 zh=2；新增 chs 按路径排序在前 → chs 取新索引 3，zh 保持 2（不得被抢占）。
        let (assigned, exhausted) = local_subtitle_alloc(
            &[0, 1],
            &[("/m/Movie.zh.srt", 2)],
            &["/m/Movie.chs.srt", "/m/Movie.zh.srt"],
        );
        assert!(!exhausted);
        assert_eq!(assigned, vec![Some(3), Some(2)]);
    }

    #[test]
    fn local_subtitle_indexes_reserve_existing_before_filling_gaps() {
        // 旧索引可高于 next_index；阶段一先预留 4/5，阶段二只用空隙里的 2。
        let (assigned, exhausted) = local_subtitle_alloc(
            &[0, 1],
            &[("/m/Movie.a.srt", 5), ("/m/Movie.b.srt", 4)],
            &["/m/Movie.a.srt", "/m/Movie.b.srt", "/m/Movie.c.srt"],
        );
        assert!(!exhausted);
        assert_eq!(assigned, vec![Some(5), Some(4), Some(2)]);
    }

    #[test]
    fn local_subtitle_indexes_skip_conflicting_or_duplicate_stored_slots() {
        // 旧索引与内嵌流冲突 → 重新分配；两个路径共享旧索引 → 先到先得，后者重新分配。
        let (assigned, exhausted) = local_subtitle_alloc(
            &[0, 1, 2],
            &[
                ("/m/Movie.a.srt", 2),
                ("/m/Movie.b.srt", 3),
                ("/m/Movie.c.srt", 3),
            ],
            &["/m/Movie.a.srt", "/m/Movie.b.srt", "/m/Movie.c.srt"],
        );
        assert!(!exhausted);
        assert_eq!(assigned, vec![Some(4), Some(3), Some(5)]);
    }

    #[test]
    fn local_subtitle_indexes_ignore_stored_slots_in_managed_range() {
        let (assigned, exhausted) = local_subtitle_alloc(
            &[0],
            &[("/m/Movie.a.srt", MANAGED_SUBTITLE_INDEX_BASE)],
            &["/m/Movie.a.srt"],
        );
        assert!(!exhausted);
        assert_eq!(assigned, vec![Some(1)]);
    }

    #[test]
    fn local_subtitle_indexes_stop_at_managed_base_without_looping() {
        // 内嵌流逼近托管基址：只分配仍小于基址的索引，其余为 None 并立即停止。
        let (assigned, exhausted) = local_subtitle_alloc(
            &[0, MANAGED_SUBTITLE_INDEX_BASE - 2],
            &[],
            &["/m/Movie.a.srt", "/m/Movie.b.srt", "/m/Movie.c.srt"],
        );
        assert!(exhausted);
        assert_eq!(
            assigned,
            vec![Some(MANAGED_SUBTITLE_INDEX_BASE - 1), None, None]
        );

        // 内嵌流最大索引 = i64::MAX：saturating_add 仍越界，立即停止（绝不无限循环）。
        let (assigned, exhausted) = local_subtitle_alloc(&[i64::MAX], &[], &["/m/Movie.a.srt"]);
        assert!(exhausted);
        assert_eq!(assigned, vec![None]);
    }

    async fn playback_info_streams(router: &axum::Router, token: &str, item_id: i64) -> Vec<Value> {
        use axum::http::Request;
        use tower::ServiceExt as _;

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/Items/{item_id}/PlaybackInfo"))
                    .header("x-emby-token", token)
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("playback info response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("playback info body");
        let value: Value = serde_json::from_slice(&body).expect("playback info json");
        value["MediaStreams"]
            .as_array()
            .expect("media streams array")
            .clone()
    }

    fn external_subtitle_titles(streams: &[Value]) -> Vec<(i64, String)> {
        let mut found: Vec<(i64, String)> = streams
            .iter()
            .filter(|stream| stream["Type"] == "Subtitle" && stream["IsExternal"] == true)
            .map(|stream| {
                (
                    stream["Index"].as_i64().expect("subtitle index"),
                    stream["Title"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        found.sort();
        found
    }

    async fn stream_test_setup(
        label: &str,
        trusted: TrustedProxies,
        tracker: PlaybackSessionTracker,
        payload: Vec<u8>,
    ) -> (
        axum::Router,
        String,
        i64,
        PlaybackSessionTracker,
        Cleanup,
        crate::EmbyState,
    ) {
        use omni_storage::NewLibraryItem;

        let (mut state, _router, token, root_dir, root_id, _user_id, cleanup) =
            image_test_setup(label, LibraryRootKind::Movies).await;
        let movie_path = root_dir.join("Movie.mkv");
        std::fs::write(&movie_path, &payload).expect("movie writes");
        let mut draft = NewLibraryItem::new(
            root_id,
            LibraryItemType::Movie,
            "Movie",
            movie_path.to_string_lossy().into_owned(),
        );
        draft.file_size = Some(payload.len() as i64);
        draft.duration_ticks = Some(600_000_000);
        draft.media_streams = vec![MediaStream::new(0, MediaStreamType::Video, "mkv")];
        let item = state
            .library
            .upsert_item(&draft)
            .await
            .expect("movie item creates");
        state.trusted_proxies = trusted;
        state.playback_sessions = Some(Arc::new(tracker.clone()));
        let router = crate::build_emby_router(state.clone());
        (router, token, item.id, tracker, cleanup, state)
    }

    fn emby_request(
        method: Method,
        uri: &str,
        token: &str,
        peer: SocketAddr,
        xff: Option<&str>,
        body: Option<&str>,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-emby-token", token);
        if let Some(xff) = xff {
            builder = builder.header("x-forwarded-for", xff);
        }
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let mut request = builder
            .body(body.map_or_else(Body::empty, |value| Body::from(value.to_owned())))
            .expect("request builds");
        request.extensions_mut().insert(ConnectInfo(peer));
        request
    }

    #[tokio::test]
    async fn trusted_proxy_forwarded_for_marks_wan_and_stream_keeps_session() {
        let tracker = PlaybackSessionTracker::new();
        let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted proxies");
        let (router, token, item_id, tracker, _cleanup, _state) = stream_test_setup(
            "proxy-trusted",
            trusted,
            tracker,
            b"0123456789abcdef".to_vec(),
        )
        .await;
        let request = emby_request(
            Method::GET,
            &format!("/Videos/{item_id}/stream"),
            &token,
            SocketAddr::from(([10, 0, 0, 5], 40_000)),
            Some("203.0.113.10"),
            None,
        );
        let response = router.oneshot(request).await.expect("stream responds");
        assert_eq!(response.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("stream body");
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(
            snapshot[0].client_ip,
            "203.0.113.10".parse::<IpAddr>().expect("ip")
        );
        assert!(!snapshot[0].is_lan, "forwarded public IP must be WAN");
    }

    #[tokio::test]
    async fn untrusted_peer_cannot_spoof_lan_with_forwarded_for() {
        let tracker = PlaybackSessionTracker::new();
        let (router, token, item_id, tracker, _cleanup, _state) = stream_test_setup(
            "proxy-untrusted",
            TrustedProxies::empty(),
            tracker,
            b"0123456789abcdef".to_vec(),
        )
        .await;
        let request = emby_request(
            Method::GET,
            &format!("/Videos/{item_id}/stream"),
            &token,
            SocketAddr::from(([198, 51, 100, 9], 40_000)),
            Some("127.0.0.1"),
            None,
        );
        let response = router.oneshot(request).await.expect("stream responds");
        assert_eq!(response.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("stream body");
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(
            snapshot[0].client_ip,
            "198.51.100.9".parse::<IpAddr>().expect("ip")
        );
        assert!(
            !snapshot[0].is_lan,
            "untrusted X-Forwarded-For must be ignored"
        );
    }

    #[tokio::test]
    async fn trusted_proxy_missing_or_invalid_xff_and_head_register_no_session() {
        let tracker = PlaybackSessionTracker::new();
        let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted proxies");
        let (router, token, item_id, tracker, _cleanup, _state) = stream_test_setup(
            "proxy-fail-closed",
            trusted,
            tracker,
            b"0123456789abcdef".to_vec(),
        )
        .await;
        let peer = SocketAddr::from(([10, 0, 0, 5], 40_000));
        let me = router
            .clone()
            .oneshot(emby_request(
                Method::GET,
                "/Users/Me",
                &token,
                peer,
                Some("203.0.113.10"),
                None,
            ))
            .await
            .expect("me responds");
        let me_body = axum::body::to_bytes(me.into_body(), usize::MAX)
            .await
            .expect("me body");
        let user_id = serde_json::from_slice::<Value>(&me_body).expect("me json")["Id"]
            .as_str()
            .expect("user id")
            .to_owned();
        for bad_xff in [None, Some("bad-ip"), Some("10.0.0.9, bad"), Some("0.0.0.0")] {
            let request = emby_request(
                Method::GET,
                &format!("/Videos/{item_id}/stream"),
                &token,
                peer,
                bad_xff,
                None,
            );
            let response = router
                .clone()
                .oneshot(request)
                .await
                .expect("stream responds");
            assert_eq!(response.status(), StatusCode::OK);
            let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            assert!(
                tracker.is_empty(),
                "trusted proxy with missing/invalid XFF must not register session: {bad_xff:?}"
            );
        }
        let head = emby_request(
            Method::HEAD,
            &format!("/Videos/{item_id}/stream"),
            &token,
            peer,
            Some("203.0.113.10"),
            None,
        );
        let response = router.clone().oneshot(head).await.expect("HEAD responds");
        assert_eq!(response.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert!(
            tracker.is_empty(),
            "HEAD must not register a playback session"
        );
        let mut unsatisfiable = emby_request(
            Method::GET,
            &format!("/Videos/{item_id}/stream"),
            &token,
            peer,
            Some("203.0.113.10"),
            None,
        );
        unsatisfiable
            .headers_mut()
            .insert(header::RANGE, HeaderValue::from_static("bytes=999999999-"));
        let response = router
            .clone()
            .oneshot(unsatisfiable)
            .await
            .expect("range responds");
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("range body");
        assert!(
            tracker.is_empty(),
            "unsatisfiable range must not register a playback session"
        );

        let stream = emby_request(
            Method::GET,
            &format!("/Videos/{item_id}/stream"),
            &token,
            peer,
            Some("203.0.113.10"),
            None,
        );
        let response = router
            .clone()
            .oneshot(stream)
            .await
            .expect("stream responds");
        assert_eq!(response.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.len(), 1, "EOF must not end session");
        assert_eq!(snapshot[0].bitrate_bps, Some(2));
        assert!(
            snapshot[0].session_key.starts_with("emby:")
                && snapshot[0].session_key.matches(':').count() == 1,
            "Emby key must stay device-only emby:<session.id>, got {}",
            snapshot[0].session_key
        );
        let played = emby_request(
            Method::POST,
            &format!("/Users/{user_id}/PlayedItems/{item_id}"),
            &token,
            peer,
            Some("203.0.113.10"),
            None,
        );
        let response = router.oneshot(played).await.expect("mark played responds");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            tracker.len(),
            1,
            "mark played must keep the active playback session"
        );
    }

    #[tokio::test]
    async fn playback_sessions_are_keyed_per_login_session() {
        let tracker = PlaybackSessionTracker::new();
        let (router, token, item_id, tracker, _cleanup, state) = stream_test_setup(
            "two-devices",
            TrustedProxies::empty(),
            tracker,
            b"0123456789abcdef".to_vec(),
        )
        .await;
        let user = state
            .users
            .get_by_name("alice")
            .await
            .expect("user lookup")
            .expect("alice exists");
        let second = state
            .sessions
            .issue(&NewEmbySession {
                user_id: user.id,
                token_version: user.token_version,
                client_name: Some("second".to_owned()),
                device_id: Some("device-2".to_owned()),
                device_name: Some("device-2".to_owned()),
                ttl_secs: 3600,
            })
            .await
            .expect("second session issues");
        let peer = SocketAddr::from(([203, 0, 113, 20], 40_000));
        for device_token in [&token, &second.token] {
            let response = router
                .clone()
                .oneshot(emby_request(
                    Method::GET,
                    &format!("/Videos/{item_id}/stream"),
                    device_token,
                    peer,
                    None,
                    None,
                ))
                .await
                .expect("stream responds");
            assert_eq!(response.status(), StatusCode::OK);
            let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("stream body");
        }
        assert_eq!(
            tracker.len(),
            2,
            "two logins of one user must be two playback sessions"
        );
        let stop = emby_request(
            Method::POST,
            "/Sessions/Playing/Stopped",
            &token,
            peer,
            None,
            Some(&format!("{{\"ItemId\": {item_id}}}")),
        );
        let response = router.oneshot(stop).await.expect("stopped responds");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let snapshot = tracker.snapshot();
        assert_eq!(
            snapshot.len(),
            1,
            "stopping one device must keep the other device playing"
        );
        assert_eq!(
            snapshot[0].session_key,
            format!("emby:{}", second.session.id),
            "the surviving session must be the other login"
        );
    }

    #[tokio::test]
    async fn playback_info_does_not_register_playback_session() {
        let tracker = PlaybackSessionTracker::new();
        let (router, token, item_id, tracker, _cleanup, _state) = stream_test_setup(
            "playback-info-no-session",
            TrustedProxies::empty(),
            tracker,
            b"0123456789abcdef".to_vec(),
        )
        .await;
        for method in [Method::GET, Method::POST] {
            let request = emby_request(
                method,
                &format!("/Items/{item_id}/PlaybackInfo"),
                &token,
                SocketAddr::from(([203, 0, 113, 20], 40_000)),
                None,
                None,
            );
            let response = router
                .clone()
                .oneshot(request)
                .await
                .expect("playback info responds");
            assert_eq!(response.status(), StatusCode::OK);
            let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("playback info body");
            assert!(
                tracker.is_empty(),
                "PlaybackInfo must not register a playback session"
            );
        }
    }

    #[tokio::test]
    async fn long_emby_stream_renews_session_past_ttl_and_stopped_ends_it() {
        let tracker =
            PlaybackSessionTracker::with_limits(std::time::Duration::from_millis(240), 16);
        let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted proxies");
        let payload = vec![0xAB_u8; 1024 * 1024];
        let (router, token, item_id, tracker, _cleanup, _state) =
            stream_test_setup("long-stream-ttl", trusted, tracker, payload).await;
        let request = emby_request(
            Method::GET,
            &format!("/Videos/{item_id}/stream"),
            &token,
            SocketAddr::from(([10, 0, 0, 5], 40_000)),
            Some("203.0.113.10"),
            None,
        );
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("stream responds");
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.into_body().into_data_stream();
        let started = std::time::Instant::now();
        let mut chunks = 0usize;
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            chunk.expect("stream chunk");
            chunks += 1;
            assert!(
                !tracker.is_empty(),
                "session expired mid-stream at chunk {chunks}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        }
        assert!(chunks >= 4, "expected multiple chunks, got {chunks}");
        assert!(
            started.elapsed() > std::time::Duration::from_millis(240),
            "stream must outlive TTL to exercise guard renewal"
        );
        let stop = emby_request(
            Method::POST,
            "/Sessions/Playing/Stopped",
            &token,
            SocketAddr::from(([10, 0, 0, 5], 40_000)),
            Some("203.0.113.10"),
            Some(&format!("{{\"ItemId\": {item_id}}}")),
        );
        let response = router.oneshot(stop).await.expect("stopped responds");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(tracker.is_empty(), "Stopped must end playback session");
    }

    #[tokio::test]
    async fn local_subtitle_indexes_stay_aligned_between_playback_info_and_stream() {
        use omni_storage::NewLibraryItem;

        use axum::http::Request;
        use tower::ServiceExt as _;

        let (state, router, token, root_dir, root_id, _user_id, _cleanup) =
            image_test_setup("subtitle-index", LibraryRootKind::Movies).await;
        let movie_path = root_dir.join("Movie.mkv");
        std::fs::write(&movie_path, b"not-a-real-video").expect("movie writes");
        let zh_path = root_dir.join("Movie.zh.srt");
        std::fs::write(&zh_path, b"zh subtitle").expect("zh subtitle writes");

        let mut draft = NewLibraryItem::new(
            root_id,
            LibraryItemType::Movie,
            "Movie",
            movie_path.to_string_lossy().into_owned(),
        );
        let mut zh_stream = MediaStream::new(2, MediaStreamType::Subtitle, "srt");
        zh_stream.language = Some("zh".to_owned());
        zh_stream.title = Some("zh".to_owned());
        zh_stream.is_external = true;
        zh_stream.external_path = Some(zh_path.to_string_lossy().into_owned());
        zh_stream.subtitle_format = Some("srt".to_owned());
        draft.media_streams = vec![
            MediaStream::new(0, MediaStreamType::Video, "h264"),
            MediaStream::new(1, MediaStreamType::Audio, "aac"),
            zh_stream,
        ];
        let item = state.library.upsert_item(&draft).await.expect("movie item");

        // 上次扫描后：zh 本地字幕索引 = 2。
        let before = playback_info_streams(&router, &token, item.id).await;
        assert_eq!(
            external_subtitle_titles(&before),
            vec![(2, "zh".to_owned())],
            "stored local subtitle must keep its persisted index"
        );

        // 新增按路径字母序排在前面的 chs 字幕（Movie.chs.srt < Movie.zh.srt）。
        let chs_path = root_dir.join("Movie.chs.srt");
        std::fs::write(&chs_path, b"chs subtitle").expect("chs subtitle writes");

        let after = playback_info_streams(&router, &token, item.id).await;
        assert_eq!(
            external_subtitle_titles(&after),
            vec![(2, "zh".to_owned()), (3, "chs".to_owned())],
            "inserting a new subtitle must not steal the stored index"
        );

        // Stream 端点按 PlaybackInfo 的索引取到的必须是同一个文件。
        for (index, expected) in [
            (2_i64, b"zh subtitle".as_slice()),
            (3_i64, b"chs subtitle".as_slice()),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!(
                            "/Videos/{}/{}/Subtitles/{index}/stream.srt",
                            item.id, item.id
                        ))
                        .header("x-emby-token", token.as_str())
                        .body(Body::empty())
                        .expect("request builds"),
                )
                .await
                .expect("subtitle stream response");
            assert_eq!(response.status(), StatusCode::OK, "index {index}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("subtitle body");
            assert_eq!(
                body.as_ref(),
                expected,
                "index {index} must map to its own subtitle file"
            );
        }
    }
}
