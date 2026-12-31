//! Audiobookshelf Direct Play HTTP 路由与处理函数。
//!
//! 所有端点均为纯 Rust Direct Play：不调用 ffmpeg/ffprobe、不转码。文件读取复用
//! `omni-emby` 的根目录 containment 校验、Range 解析与信号量约束；所有 DTO 与错误
//! 都不输出宿主绝对路径。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, State};
use axum::http::header;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use omni_core::TrustedProxies;
use omni_emby::{
    CoverCacheEntry, CoverCacheKey, CoverCandidateStamp, CoverEmbeddedRead, CoverImageRead,
    CoverSourceStamp, EmbyError, PlaybackStreamGuard, build_stream_response, cached_bytes_body,
    if_none_match_matches, open_contained_file, read_contained_image_candidate,
    read_embedded_cover_candidate, sniff_image_mime, wrap_playback_stream_body,
};
use omni_storage::{
    AudiobookProgress, EmbyUser, LibraryItem, LibraryItemFilter, LibraryItemType, LibraryRoot,
    LibraryRootKind, LibrarySort, MAX_ABS_SESSIONS_PER_USER, NewAbsSession, User,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OwnedSemaphorePermit;

use crate::AbsState;
use crate::auth::{AbsAuth, AbsMediaAuth};
use crate::dto::{
    item_expanded_json, library_json, playback_session_json, progress_json, user_json,
};
use crate::error::AbsError;
use crate::util::{
    ProgressPatch, basename, compute_progress, now_unix_ms, optional_ticks_to_secs, parse_limit,
    parse_page, query_value, query_values, sanitize_filename, sha256_etag, validate_progress_patch,
};

/// JSON 请求体上限（8 KiB）。
const MAX_JSON_BODY_BYTES: usize = 8 * 1024;
/// 单张封面图片读取上限（16 MiB）。
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
/// `/api/libraries/{id}/items` 默认分页大小。
const DEFAULT_ITEMS_LIMIT: u64 = 50;
/// `/api/libraries/{id}/items` 最大分页大小。
const MAX_ITEMS_LIMIT: u64 = 200;
/// 搜索默认返回条数。
const DEFAULT_SEARCH_LIMIT: u64 = 10;
/// 搜索最大返回条数。
const MAX_SEARCH_LIMIT: u64 = 50;
/// `page` 查询参数上限（防止荒谬偏移）。
const MAX_PAGE: u64 = 1_000_000;
/// `recently-added` 书架返回的最新条目数。
const RECENTLY_ADDED_LIMIT: usize = 10;
/// `/api/me/items-in-progress` 单页返回条数。
const IN_PROGRESS_LIMIT: usize = 50;
/// 搜索关键字的字符数上限（超出部分截断）。
const MAX_SEARCH_QUERY_CHARS: usize = 200;
/// `/login`、`/authorize`、`/api/me` 与 `/personalized` 内嵌进度摘要时最多读取的
/// 最近更新进度行数（按 `last_update_ms` 倒序），防止单用户海量进度放大响应与查询。
const MAX_PROGRESS_ROWS: usize = 500;
/// 缺少 `ConnectInfo` 时使用的固定匿名限流键（绝不伪造 127.0.0.1，也不信任 XFF）。
const ANONYMOUS_CLIENT_IP: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
/// 封面响应的 Cache-Control（私有缓存一小时）。
const CACHE_CONTROL_PRIVATE: &str = "private, max-age=3600";

/// 构造 Audiobookshelf 路由（由 [`crate::build_abs_router`] 调用）。
pub(crate) fn build_router(state: AbsState) -> Router {
    Router::new()
        .route("/status", get(status))
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/api/authorize", post(authorize))
        .route("/api/me", get(me))
        .route("/api/me/items-in-progress", get(me_items_in_progress))
        .route(
            "/api/me/progress/{item_id}",
            get(me_progress_get)
                .patch(me_progress_patch)
                .delete(me_progress_delete),
        )
        .route("/api/libraries", get(libraries_list))
        .route("/api/libraries/{id}", get(library_get))
        .route("/api/libraries/{id}/items", get(library_items))
        .route(
            "/api/libraries/{id}/personalized",
            get(library_personalized),
        )
        .route("/api/libraries/{id}/search", get(library_search))
        .route("/api/items/{id}", get(item_get))
        .route("/api/items/{id}/cover", get(item_cover))
        .route("/api/items/{id}/play", post(item_play))
        .route("/api/items/{id}/file/{ino}", get(item_file))
        .fallback(abs_not_found)
        .with_state(state)
}

async fn abs_not_found() -> AbsError {
    AbsError::NotFound
}

fn server_settings_json() -> Value {
    json!({"id": "omnipilot", "language": "zh-cn"})
}

fn parse_item_id(raw: &str) -> Result<i64, AbsError> {
    raw.trim().parse::<i64>().map_err(|_| AbsError::NotFound)
}

/// 把 `EmbyAuth` 校验错误映射为协议层错误（绝不回显细节）。
///
/// Argon2 并发饱和/排队超时的 429 必须原样透传为 `RateLimited`（带 `Retry-After`），
/// 绝不能压平成 500；存储错误保持 `Storage`。
fn map_auth_error(error: EmbyError) -> AbsError {
    match error {
        EmbyError::Storage(storage) => AbsError::Storage(storage),
        EmbyError::RateLimited(seconds) => AbsError::RateLimited(seconds.max(1)),
        EmbyError::Busy => AbsError::Busy,
        _ => AbsError::Internal("authentication backend error".to_owned()),
    }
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

/// 读取受大小上限约束的请求体；超限/读取失败统一映射为 413。
async fn read_limited_body(body: Body) -> Result<Bytes, AbsError> {
    axum::body::to_bytes(body, MAX_JSON_BODY_BYTES)
        .await
        .map_err(|_| AbsError::PayloadTooLarge)
}

fn resolve_client_ip(
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
    trusted: &TrustedProxies,
) -> IpAddr {
    // 缺少 ConnectInfo 时使用固定匿名哨兵，绝不伪造 127.0.0.1，也不读取 XFF。
    let Some(Extension(ConnectInfo(address))) = peer else {
        return ANONYMOUS_CLIENT_IP;
    };
    let forwarded: Vec<&[u8]> = headers
        .get_all("x-forwarded-for")
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    trusted.resolve_client_ip_bytes(address.ip(), &forwarded)
}

/// 播放会话上报用的客户端 IP 解析：统一经过 `TrustedProxies`；缺少可靠
/// `ConnectInfo` 时返回 `None`（不上报），绝不把匿名哨兵或反代内网 peer 当 LAN。
fn resolve_playback_client_ip(
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
    trusted: &TrustedProxies,
) -> Option<IpAddr> {
    let ip = resolve_client_ip(peer, headers, trusted);
    (!ip.is_unspecified()).then_some(ip)
}

fn estimate_abs_item_bitrate(item: &LibraryItem) -> Option<u64> {
    item.file_size
        .zip(item.duration_ticks)
        .filter(|(size, ticks)| *size > 0 && *ticks > 0)
        .map(|(size, ticks)| {
            let seconds = ticks as f64 / 10_000_000.0;
            ((size as f64 * 8.0 / seconds).round() as u64).min(500_000_000)
        })
}

// ---------------------------------------------------------------------------
// 公共 / 认证端点
// ---------------------------------------------------------------------------

async fn status(State(state): State<AbsState>) -> Json<Value> {
    Json(json!({
        "app": "OmniPilot",
        "serverVersion": state.server_version,
        "isInit": true,
        "language": "zh-cn",
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginRequest {
    username: String,
    password: String,
}

async fn login(
    State(state): State<AbsState>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Body,
) -> Result<Response, AbsError> {
    let bytes = read_limited_body(body).await?;
    let request: LoginRequest = serde_json::from_slice(&bytes).map_err(|_| AbsError::BadRequest)?;
    let username = request.username.trim().to_owned();
    if username.is_empty() || username.chars().count() > 64 || request.password.len() > 512 {
        return Err(AbsError::BadRequest);
    }
    let ip = resolve_client_ip(peer, &headers, &state.trusted_proxies);
    let guard = state
        .login_throttle
        .begin_attempt(ip, &username)
        .map_err(AbsError::RateLimited)?;
    // 未结算的 guard 在内部错误/提前返回/客户端断开时由 Drop 自动释放预留名额。
    let verification: Result<Option<User>, AbsError> = async {
        let candidate = state
            .users
            .get_by_name(&username)
            .await
            .map_err(AbsError::Storage)?;
        match candidate {
            Some(user) if user.is_active => match user.hashed_password.clone() {
                Some(hash) => {
                    let ok = state
                        .auth
                        .verify_password(request.password.clone(), hash)
                        .await
                        .map_err(map_auth_error)?;
                    // OTP 用户必须通过主应用完成二次验证；ABS 仅口令登录按失败处理。
                    Ok(if ok && !user.is_otp { Some(user) } else { None })
                }
                None => {
                    state
                        .auth
                        .dummy_verify(request.password.clone())
                        .await
                        .map_err(map_auth_error)?;
                    Ok(None)
                }
            },
            _ => {
                state
                    .auth
                    .dummy_verify(request.password.clone())
                    .await
                    .map_err(map_auth_error)?;
                Ok(None)
            }
        }
    }
    .await;
    let user = match verification {
        Ok(Some(user)) => user,
        Ok(None) => {
            guard.record_failure();
            return Err(AbsError::Unauthorized);
        }
        Err(error) => {
            // 瞬时后端错误/限流/并发饱和只由 Drop 释放预留名额，绝不记为凭据失败：
            // 否则攻击者可借 Argon2 饱和把合法用户锁进登录限流。
            return Err(error);
        }
    };
    guard.clear();

    state.sessions.prune_expired().await?;
    let issued = state
        .sessions
        .issue(&NewAbsSession {
            user_id: user.id,
            token_version: user.token_version,
            ttl_secs: state.session_ttl_secs,
        })
        .await?;
    state
        .sessions
        .trim_user_sessions(user.id, MAX_ABS_SESSIONS_PER_USER)
        .await?;

    let roots = enabled_audiobook_roots(&state).await?;
    let progress = filtered_progress_values(&state, user.id).await?;
    let emby_user = emby_user_from_user(&user);
    let body = json!({
        "user": user_json(&emby_user, Some(&issued.token), Some(&progress)),
        "userDefaultLibraryId": roots.first().map(|root| root.id.to_string()),
        "serverSettings": server_settings_json(),
    });
    let mut response = (StatusCode::OK, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn logout(State(state): State<AbsState>, auth: AbsAuth) -> Result<Response, AbsError> {
    state.sessions.revoke(&auth.token).await?;
    Ok((StatusCode::OK, Json(json!({}))).into_response())
}

async fn authorize(State(state): State<AbsState>, auth: AbsAuth) -> Result<Response, AbsError> {
    let roots = enabled_audiobook_roots(&state).await?;
    let progress = filtered_progress_values(&state, auth.authenticated.user.id).await?;
    let body = json!({
        "user": user_json(&auth.authenticated.user, None, Some(&progress)),
        "userDefaultLibraryId": roots.first().map(|root| root.id.to_string()),
        "serverSettings": server_settings_json(),
    });
    let mut response = (StatusCode::OK, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

// ---------------------------------------------------------------------------
// 媒体库 / 条目
// ---------------------------------------------------------------------------

/// 全部已启用的有声书根目录（按 ID 升序）。
async fn enabled_audiobook_roots(state: &AbsState) -> Result<Vec<LibraryRoot>, AbsError> {
    let roots = state.library.list_roots().await?;
    Ok(roots
        .into_iter()
        .filter(|root| root.enabled && root.kind == LibraryRootKind::Audiobooks)
        .collect())
}

/// 解析并校验一个已启用的有声书根目录；其它情况一律 404。
async fn enabled_library_root(state: &AbsState, raw_id: &str) -> Result<LibraryRoot, AbsError> {
    let root_id = raw_id
        .trim()
        .parse::<i64>()
        .map_err(|_| AbsError::NotFound)?;
    let root = state
        .library
        .get_root(root_id)
        .await?
        .ok_or(AbsError::NotFound)?;
    if root.enabled && root.kind == LibraryRootKind::Audiobooks {
        Ok(root)
    } else {
        Err(AbsError::NotFound)
    }
}

/// 读取顶层 Audiobook 条目并校验其根目录已启用且为有声书库；否则 404。
async fn load_book(state: &AbsState, item_id: i64) -> Result<(LibraryItem, LibraryRoot), AbsError> {
    let item = state
        .library
        .get_visible_item(item_id)
        .await?
        .ok_or(AbsError::NotFound)?;
    if item.item_type != LibraryItemType::Audiobook {
        return Err(AbsError::NotFound);
    }
    let root = state
        .library
        .get_root(item.root_id)
        .await?
        .ok_or(AbsError::NotFound)?;
    if !(root.enabled && root.kind == LibraryRootKind::Audiobooks) {
        return Err(AbsError::NotFound);
    }
    Ok((item, root))
}

/// 按 `(season_number, episode_number, id)` 升序加载条目的 Audio 子条目。
///
/// 排序即音轨 `ino` 的 0 起始下标；`None` 的碟号/音轨号按 0 处理。
async fn load_children(state: &AbsState, item: &LibraryItem) -> Result<Vec<LibraryItem>, AbsError> {
    let filter = LibraryItemFilter {
        root_ids: Some(vec![item.root_id]),
        parent_id: Some(item.id),
        item_types: vec![LibraryItemType::Audio],
        ..LibraryItemFilter::default()
    };
    let mut children = state.library.list_items(&filter).await?;
    children.sort_by_key(|child| {
        (
            child.season_number.unwrap_or(0),
            child.episode_number.unwrap_or(0),
            child.id,
        )
    });
    Ok(children)
}

/// 批量加载一组顶层书目的全部 Audio 子条目（按 `parent_id` 分组，组内按
/// `(season_number, episode_number, id)` 升序），以 1–2 次 `IN (...)` 查询替代逐本
/// `load_children` 的 N+1。
async fn load_children_map(
    state: &AbsState,
    items: &[LibraryItem],
) -> Result<HashMap<i64, Vec<LibraryItem>>, AbsError> {
    if items.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<i64> = items.iter().map(|item| item.id).collect();
    let mut grouped = state.library.list_children_by_parent_ids(&ids).await?;
    for children in grouped.values_mut() {
        children.retain(|child| child.item_type == LibraryItemType::Audio);
    }
    Ok(grouped)
}

/// 用户最近更新的进度中，仅保留位于已启用有声书根目录内 Audiobook 条目的进度对象。
///
/// 可见性过滤已下推到存储层 SQL，先过滤再 `LIMIT`：禁用根目录、非有声书条目上的
/// 新近进度不会挤占 `MAX_PROGRESS_ROWS` 限额而截掉更早的可见进度。
async fn filtered_progress_values(state: &AbsState, user_id: i64) -> Result<Vec<Value>, AbsError> {
    let rows = state
        .progress
        .list_recent_visible_for_user(user_id, MAX_PROGRESS_ROWS)
        .await?;
    Ok(rows.iter().map(progress_json).collect())
}

async fn me(State(state): State<AbsState>, auth: AbsAuth) -> Result<Response, AbsError> {
    let progress = filtered_progress_values(&state, auth.authenticated.user.id).await?;
    let user = user_json(&auth.authenticated.user, None, Some(&progress));
    let mut response = Json(json!({"user": user, "mediaProgress": progress})).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn me_items_in_progress(
    State(state): State<AbsState>,
    auth: AbsAuth,
) -> Result<Json<Value>, AbsError> {
    let roots = enabled_audiobook_roots(&state).await?;
    let root_map: HashMap<i64, &LibraryRoot> = roots.iter().map(|root| (root.id, root)).collect();
    // 过滤（未完成、已播放、条目类型、根目录启用/种类）与排序全部在 SQL 内先于 LIMIT
    // 完成：大量已听完或不可见条目的新近进度不会挤掉更早的未完成有声书。
    let rows = state
        .progress
        .list_in_progress_for_user(
            auth.authenticated.user.id,
            None,
            i64::try_from(IN_PROGRESS_LIMIT).unwrap_or(50),
        )
        .await?;
    let page_items: Vec<LibraryItem> = rows.iter().map(|(_, item)| item.clone()).collect();
    let children_map = load_children_map(&state, &page_items).await?;
    let mut results = Vec::with_capacity(rows.len());
    for (row, item) in &rows {
        let Some(root) = root_map.get(&item.root_id) else {
            continue;
        };
        let children = children_map.get(&item.id).map(Vec::as_slice).unwrap_or(&[]);
        results.push(item_expanded_json(
            item,
            root,
            children,
            Some(row),
            true,
            true,
        ));
    }
    let total = results.len();
    Ok(Json(json!({
        "results": results,
        "total": total,
        "page": 0,
        "limit": IN_PROGRESS_LIMIT,
    })))
}

async fn libraries_list(
    State(state): State<AbsState>,
    _auth: AbsAuth,
) -> Result<Json<Value>, AbsError> {
    let roots = enabled_audiobook_roots(&state).await?;
    let libraries: Vec<Value> = roots.iter().map(library_json).collect();
    Ok(Json(json!({"libraries": libraries})))
}

async fn library_get(
    State(state): State<AbsState>,
    _auth: AbsAuth,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, AbsError> {
    let root = enabled_library_root(&state, &id).await?;
    Ok(Json(library_json(&root)))
}

async fn library_items(
    State(state): State<AbsState>,
    _auth: AbsAuth,
    AxumPath(id): AxumPath<String>,
    uri: Uri,
) -> Result<Json<Value>, AbsError> {
    let root = enabled_library_root(&state, &id).await?;
    let query = uri.query().unwrap_or_default();
    let limit = parse_limit(
        query_value(query, "limit").as_deref(),
        DEFAULT_ITEMS_LIMIT,
        MAX_ITEMS_LIMIT,
    );
    let page = parse_page(query_value(query, "page").as_deref(), MAX_PAGE);
    let filter = LibraryItemFilter {
        root_ids: Some(vec![root.id]),
        item_types: vec![LibraryItemType::Audiobook],
        top_level_only: true,
        sort_by: LibrarySort::DateCreated,
        descending: true,
        offset: page.saturating_mul(limit),
        limit: Some(limit),
        ..LibraryItemFilter::default()
    };
    let items = state.library.list_items(&filter).await?;
    let total = state.library.count_items(&filter).await?;
    let children_map = load_children_map(&state, &items).await?;
    let mut results = Vec::with_capacity(items.len());
    for item in &items {
        let children = children_map.get(&item.id).map(Vec::as_slice).unwrap_or(&[]);
        results.push(item_expanded_json(
            item, &root, children, None, false, false,
        ));
    }
    Ok(Json(json!({
        "results": results,
        "total": total,
        "page": page,
        "limit": limit,
    })))
}

async fn library_personalized(
    State(state): State<AbsState>,
    auth: AbsAuth,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, AbsError> {
    let root = enabled_library_root(&state, &id).await?;
    // Continue Listening：本库内用户未完成且已播放的进度，按 lastUpdate 倒序，最多 50 条。
    // 过滤（完成态、播放位置、条目类型、根目录）与排序都在 SQL 内先于 LIMIT 完成，
    // 其它库或已听完条目的新近进度不会挤占本库的 50 条限额。
    let continue_selected = state
        .progress
        .list_in_progress_for_user(
            auth.authenticated.user.id,
            Some(root.id),
            i64::try_from(IN_PROGRESS_LIMIT).unwrap_or(50),
        )
        .await?;

    // Recently Added：本库最新 10 本有声书。
    let filter = LibraryItemFilter {
        root_ids: Some(vec![root.id]),
        item_types: vec![LibraryItemType::Audiobook],
        top_level_only: true,
        sort_by: LibrarySort::DateCreated,
        descending: true,
        limit: Some(RECENTLY_ADDED_LIMIT as u64),
        ..LibraryItemFilter::default()
    };
    let recent = state.library.list_items(&filter).await?;
    // 一次批量加载 Continue Listening 与 Recently Added 两个书架的全部子条目。
    let mut batch_items: Vec<LibraryItem> = continue_selected
        .iter()
        .map(|(_, item)| item.clone())
        .collect();
    batch_items.extend(recent.iter().cloned());
    let children_map = load_children_map(&state, &batch_items).await?;

    let mut continue_entities = Vec::with_capacity(continue_selected.len());
    for (row, item) in &continue_selected {
        let children = children_map.get(&item.id).map(Vec::as_slice).unwrap_or(&[]);
        continue_entities.push(item_expanded_json(
            item,
            &root,
            children,
            Some(row),
            true,
            true,
        ));
    }

    let progress_rows = state
        .progress
        .list_recent_visible_for_user(auth.authenticated.user.id, MAX_PROGRESS_ROWS)
        .await?;
    let progress_by_item: HashMap<i64, &AudiobookProgress> =
        progress_rows.iter().map(|row| (row.item_id, row)).collect();
    let mut recent_entities = Vec::with_capacity(recent.len());
    for item in &recent {
        let children = children_map.get(&item.id).map(Vec::as_slice).unwrap_or(&[]);
        let progress = progress_by_item.get(&item.id).copied();
        recent_entities.push(item_expanded_json(
            item, &root, children, progress, true, true,
        ));
    }
    let continue_total = continue_entities.len();
    let recent_total = recent_entities.len();
    Ok(Json(json!({
        "shelves": [
            {
                "id": "continue-listening",
                "label": "Continue Listening",
                "type": "book",
                "entities": continue_entities,
                "total": continue_total,
            },
            {
                "id": "recently-added",
                "label": "Recently Added",
                "type": "book",
                "entities": recent_entities,
                "total": recent_total,
            },
        ],
    })))
}

async fn library_search(
    State(state): State<AbsState>,
    _auth: AbsAuth,
    AxumPath(id): AxumPath<String>,
    uri: Uri,
) -> Result<Json<Value>, AbsError> {
    let root = enabled_library_root(&state, &id).await?;
    let query = uri.query().unwrap_or_default();
    let raw_query = query_value(query, "q").unwrap_or_default();
    // SQLite LIKE 对 ASCII 大小写不敏感；`%`/`_`/`\` 由存储层 escape_like 转义，
    // 过滤与 LIMIT 全部下推到 SQL，不再把整个库读进 Rust 内存。
    let needle: String = raw_query
        .trim()
        .chars()
        .take(MAX_SEARCH_QUERY_CHARS)
        .collect();
    let limit = parse_limit(
        query_value(query, "limit").as_deref(),
        DEFAULT_SEARCH_LIMIT,
        MAX_SEARCH_LIMIT,
    );
    let mut books: Vec<Value> = Vec::new();
    if !needle.is_empty() {
        let filter = LibraryItemFilter {
            root_ids: Some(vec![root.id]),
            item_types: vec![LibraryItemType::Audiobook],
            top_level_only: true,
            search: Some(needle),
            sort_by: LibrarySort::DateCreated,
            descending: true,
            limit: Some(limit),
            ..LibraryItemFilter::default()
        };
        let items = state.library.list_items(&filter).await?;
        let children_map = load_children_map(&state, &items).await?;
        for item in &items {
            let children = children_map.get(&item.id).map(Vec::as_slice).unwrap_or(&[]);
            books.push(item_expanded_json(
                item, &root, children, None, false, false,
            ));
        }
    }
    Ok(Json(json!({
        "book": books,
        "authors": [],
        "series": [],
        "tags": [],
        "genres": [],
        "narrators": [],
    })))
}

async fn item_get(
    State(state): State<AbsState>,
    auth: AbsAuth,
    AxumPath(id): AxumPath<String>,
    uri: Uri,
) -> Result<Json<Value>, AbsError> {
    let item_id = parse_item_id(&id)?;
    let (item, root) = load_book(&state, item_id).await?;
    let include_progress = query_values(uri.query().unwrap_or_default(), "include")
        .iter()
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("progress"));
    let progress = if include_progress {
        state
            .progress
            .get(auth.authenticated.user.id, item_id)
            .await?
    } else {
        None
    };
    let children = load_children(&state, &item).await?;
    Ok(Json(item_expanded_json(
        &item,
        &root,
        &children,
        progress.as_ref(),
        include_progress,
        true,
    )))
}

// ---------------------------------------------------------------------------
// 封面 / 直连音频
// ---------------------------------------------------------------------------

/// 获取整文件读取许可；满载时返回 429（`AbsError::Busy`）。
fn acquire_file_read_permit(state: &AbsState) -> Result<OwnedSemaphorePermit, AbsError> {
    state
        .file_read_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| AbsError::Busy)
}

/// 获取并发直连流许可；满载时返回 429（`AbsError::Busy`）。许可随后移入响应体，
/// 直到流传输结束或客户端断开才释放。
fn acquire_stream_permit(state: &AbsState) -> Result<OwnedSemaphorePermit, AbsError> {
    state
        .stream_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| AbsError::Busy)
}

/// 把许可**移入** `spawn_blocking` 闭包并在阻塞工作完成后原样返回。
///
/// 即使 handler future 被取消，阻塞任务仍会完成，许可只在闭包真正返回后才释放，
/// 并发句柄/缓冲区始终受信号量额度约束。
async fn run_blocking_with_permit<T, F>(
    permit: OwnedSemaphorePermit,
    work: F,
) -> Result<(Result<T, AbsError>, OwnedSemaphorePermit), AbsError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, AbsError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let result = work();
        (result, permit)
    })
    .await
    .map_err(|_| AbsError::Internal("blocking task join failed".to_owned()))
}

/// 封面所在目录：目录型条目用条目路径本身，单文件条目用其父目录。
fn cover_directory(item: &LibraryItem) -> PathBuf {
    let path = FsPath::new(&item.path);
    if item.container.is_some() {
        path.parent().map(FsPath::to_path_buf).unwrap_or_default()
    } else {
        path.to_path_buf()
    }
}

/// 已加载的封面字节、来源快照与更高优先级候选链。
struct LoadedCover {
    bytes: Vec<u8>,
    source: Option<CoverSourceStamp>,
    skipped: Vec<CoverCandidateStamp>,
}

fn push_skipped_candidate(
    skipped: &mut Vec<CoverCandidateStamp>,
    root: &FsPath,
    path: &FsPath,
    stamp: Option<CoverSourceStamp>,
) {
    match stamp {
        Some(stamp) => skipped.push(CoverCandidateStamp::present(root, path, &stamp)),
        None => skipped.push(CoverCandidateStamp::absent(root, path)),
    }
}

/// 在阻塞任务中按优先级读取封面字节及其来源：
/// 1. `poster_path`（有界读取）；2. 音频文件内嵌封面（多文件取第一条音轨）；
/// 3. 同目录 `cover.jpg` / `folder.jpg`（有界读取）。全部失败返回 404。
///
/// 每个更高优先级候选在跳过时都会记录其状态（缺席或 `(len, mtime)` 快照），
/// 缓存命中复核时若其出现/变化则触发重新读取。
fn load_cover_bytes(
    root_path: &str,
    item: &LibraryItem,
    children: &[LibraryItem],
) -> Result<LoadedCover, AbsError> {
    let root = FsPath::new(root_path);
    let mut skipped = Vec::new();
    if let Some(poster) = item
        .poster_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let path = FsPath::new(poster);
        match read_contained_image_candidate(root, path, MAX_IMAGE_BYTES) {
            CoverImageRead::OpenFailed(_) => {
                skipped.push(CoverCandidateStamp::absent(root, path));
            }
            CoverImageRead::Unusable { stamp, .. } => {
                push_skipped_candidate(&mut skipped, root, path, stamp);
            }
            CoverImageRead::Loaded { bytes, stamp } => {
                return Ok(LoadedCover {
                    bytes,
                    source: stamp,
                    skipped,
                });
            }
        }
    }
    let embedded_path = children
        .first()
        .map(|child| child.path.as_str())
        .unwrap_or(item.path.as_str());
    if !embedded_path.trim().is_empty() {
        let path = FsPath::new(embedded_path);
        match read_embedded_cover_candidate(root, path) {
            CoverEmbeddedRead::OpenFailed(_) => {
                skipped.push(CoverCandidateStamp::absent(root, path));
            }
            CoverEmbeddedRead::Skipped(stamp) => {
                push_skipped_candidate(&mut skipped, root, path, stamp);
            }
            CoverEmbeddedRead::Loaded { bytes, stamp, .. } => {
                return Ok(LoadedCover {
                    bytes,
                    source: stamp,
                    skipped,
                });
            }
        }
    }
    let directory = cover_directory(item);
    for name in ["cover.jpg", "folder.jpg"] {
        let candidate = directory.join(name);
        let path = candidate.as_path();
        match read_contained_image_candidate(root, path, MAX_IMAGE_BYTES) {
            CoverImageRead::OpenFailed(_) => {
                skipped.push(CoverCandidateStamp::absent(root, path));
            }
            CoverImageRead::Unusable { stamp, .. } => {
                push_skipped_candidate(&mut skipped, root, path, stamp);
            }
            CoverImageRead::Loaded { bytes, stamp } => {
                return Ok(LoadedCover {
                    bytes,
                    source: stamp,
                    skipped,
                });
            }
        }
    }
    Err(AbsError::NotFound)
}

/// 封面缓存键的 DB 派生来源指纹：`poster_path` + `item.path` + 子条目
/// `id|updated_at|path`，换行连接。
fn audiobook_cover_source(item: &LibraryItem, children: &[LibraryItem]) -> String {
    let mut source = String::new();
    source.push_str(item.poster_path.as_deref().unwrap_or_default());
    source.push('\n');
    source.push_str(&item.path);
    source.push('\n');
    for child in children {
        source.push_str(&child.id.to_string());
        source.push('|');
        source.push_str(&child.updated_at.to_string());
        source.push('|');
        source.push_str(&child.path);
        source.push('\n');
    }
    source
}

fn cover_etag_header(etag: &str) -> Result<HeaderValue, AbsError> {
    HeaderValue::from_str(etag).map_err(|_| AbsError::Internal("etag".to_owned()))
}

/// 304 响应：空 body、强 ETag、私有缓存与 nosniff；不获取也不持有读取许可。
fn cover_not_modified_response(etag: &str) -> Result<Response, AbsError> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    let response_headers = response.headers_mut();
    response_headers.insert(header::ETAG, cover_etag_header(etag)?);
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL_PRIVATE),
    );
    response_headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

/// 200 响应：共享 `Bytes` 零拷贝惰性响应体（许可移入响应体直到消费/丢弃）。
fn cover_entry_response(
    entry: &CoverCacheEntry,
    permit: OwnedSemaphorePermit,
) -> Result<Response, AbsError> {
    let content_length = HeaderValue::from_str(&entry.bytes.len().to_string())
        .map_err(|_| AbsError::Internal("content length".to_owned()))?;
    let mut response = Response::new(cached_bytes_body(entry.bytes.clone(), permit));
    *response.status_mut() = StatusCode::OK;
    let response_headers = response.headers_mut();
    response_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(entry.mime));
    response_headers.insert(header::ETAG, cover_etag_header(&entry.etag)?);
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL_PRIVATE),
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
fn cover_entry_outcome(
    headers: &HeaderMap,
    entry: &CoverCacheEntry,
    permit: OwnedSemaphorePermit,
) -> Result<Response, AbsError> {
    if if_none_match_matches(headers, &entry.etag) {
        drop(permit);
        return cover_not_modified_response(&entry.etag);
    }
    cover_entry_response(entry, permit)
}

/// 在阻塞任务中按原有优先级读取封面字节并构建缓存条目；来源快照捕获实际产生
/// 字节的文件（poster / 内嵌音频 / cover.jpg / folder.jpg）。
async fn load_cover_entry(
    root_path: &str,
    item: &LibraryItem,
    children: &[LibraryItem],
    permit: OwnedSemaphorePermit,
) -> Result<(CoverCacheEntry, OwnedSemaphorePermit), AbsError> {
    let root_path = root_path.to_owned();
    let item = item.clone();
    let children = children.to_vec();
    let (loaded, permit) = run_blocking_with_permit(permit, move || {
        let loaded = load_cover_bytes(&root_path, &item, &children)?;
        let mime = sniff_image_mime(&loaded.bytes).ok_or(AbsError::NotFound)?;
        let etag = sha256_etag(&loaded.bytes);
        Ok(CoverCacheEntry::with_candidates(
            etag,
            mime,
            Bytes::from(loaded.bytes),
            loaded.source,
            loaded.skipped,
        ))
    })
    .await?;
    Ok((loaded?, permit))
}

async fn item_cover(
    State(state): State<AbsState>,
    _auth: AbsMediaAuth,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Response, AbsError> {
    let item_id = parse_item_id(&id)?;
    let (item, root) = load_book(&state, item_id).await?;
    let children = load_children(&state, &item).await?;
    // 认证 + 根目录可见性 + 子条目加载均在缓存查询之前完成；缓存键只由 DB 元数据派生。
    let key = CoverCacheKey::new(
        item.id.to_string(),
        item.updated_at,
        "audiobook",
        audiobook_cover_source(&item, &children),
        item.file_mtime
            .or_else(|| children.first().and_then(|child| child.file_mtime)),
    );

    if let Some(entry) = state.cover_cache.get(&key) {
        // 缓存命中（含 304 条件请求）同样必须取得读取许可并在阻塞任务中复核元数据；
        // 只有赢家来源与更高优先级候选链全部保持原状时才允许返回 304/200。
        let permit = acquire_file_read_permit(&state)?;
        let candidate = entry.clone();
        let (fresh, permit) =
            run_blocking_with_permit(permit, move || Ok(candidate.is_fresh())).await?;
        if fresh? {
            return cover_entry_outcome(&headers, &entry, permit);
        }
        state.cover_cache.remove(&key);
        // 来源已过期：沿用已持有的许可重新读取。
        return match load_cover_entry(&root.path, &item, &children, permit).await {
            Ok((entry, permit)) => {
                if entry.source.is_some() {
                    state.cover_cache.insert(key, entry.clone());
                }
                cover_entry_outcome(&headers, &entry, permit)
            }
            Err(error) => Err(error),
        };
    }

    let permit = acquire_file_read_permit(&state)?;
    match load_cover_entry(&root.path, &item, &children, permit).await {
        Ok((entry, permit)) => {
            if entry.source.is_some() {
                state.cover_cache.insert(key, entry.clone());
            }
            cover_entry_outcome(&headers, &entry, permit)
        }
        Err(error) => Err(error),
    }
}

async fn item_play(
    State(state): State<AbsState>,
    auth: AbsAuth,
    AxumPath(id): AxumPath<String>,
    body: Body,
) -> Result<Json<Value>, AbsError> {
    let item_id = parse_item_id(&id)?;
    let (item, root) = load_book(&state, item_id).await?;
    let bytes = read_limited_body(body).await?;
    if !bytes.iter().all(u8::is_ascii_whitespace) {
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| AbsError::BadRequest)?;
        if !value.is_object() {
            return Err(AbsError::BadRequest);
        }
    }
    let children = load_children(&state, &item).await?;
    let progress = state
        .progress
        .get(auth.authenticated.user.id, item_id)
        .await?;
    Ok(Json(playback_session_json(
        &item,
        &root,
        &children,
        &auth.authenticated.user,
        progress.as_ref(),
    )))
}

/// 解析 `ino` 对应的音频文件路径：单文件条目只允许 `ino = 0`；多文件条目取排序后
/// 第 `ino` 个子 Audio 条目。
async fn resolve_audio_path(
    state: &AbsState,
    item: &LibraryItem,
    ino: u32,
) -> Result<String, AbsError> {
    let children = load_children(state, item).await?;
    if children.is_empty() {
        return if ino == 0 {
            Ok(item.path.clone())
        } else {
            Err(AbsError::NotFound)
        };
    }
    let index = usize::try_from(ino).map_err(|_| AbsError::NotFound)?;
    children
        .get(index)
        .map(|child| child.path.clone())
        .ok_or(AbsError::NotFound)
}

async fn item_file(
    State(state): State<AbsState>,
    auth: AbsMediaAuth,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((id, ino)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, AbsError> {
    let item_id = parse_item_id(&id)?;
    let ino = ino.trim().parse::<u32>().map_err(|_| AbsError::NotFound)?;
    let (item, root) = load_book(&state, item_id).await?;
    let path = resolve_audio_path(&state, &item, ino).await?;
    let filename = sanitize_filename(&basename(&path));
    let permit = acquire_stream_permit(&state)?;
    let root_path = root.path.clone();
    let (opened, permit) = run_blocking_with_permit(permit, move || {
        open_contained_file(FsPath::new(&root_path), FsPath::new(&path)).map_err(AbsError::from)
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
        false,
        Some(permit),
    );
    let disposition = HeaderValue::from_str(&format!("inline; filename=\"{filename}\""))
        .map_err(|_| AbsError::Internal("content disposition".to_owned()))?;
    let response_headers = response.headers_mut();
    response_headers.insert(header::CONTENT_DISPOSITION, disposition);
    response_headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    if response.status().is_success() {
        if let (Some(ip), Some(tracker)) = (
            resolve_playback_client_ip(peer, &headers, &state.trusted_proxies),
            state.playback_sessions.as_ref(),
        ) {
            let session_key = format!("abs:{}:{}:{}", auth.authenticated.user.id, item_id, ino);
            let bitrate = estimate_abs_item_bitrate(&item);
            tracker.report(session_key.clone(), ip, bitrate);
            let mut guard = PlaybackStreamGuard::new(Arc::clone(tracker), session_key, ip, bitrate);
            // 分段 Range 响应结束后不立即结束会话，避免分段之间的空档误恢复。
            if response.status() == StatusCode::PARTIAL_CONTENT {
                guard = guard.without_end_on_finish();
            }
            let (parts, body) = response.into_parts();
            response = Response::from_parts(parts, wrap_playback_stream_body(body, guard));
        }
    }
    Ok(response)
}

// ---------------------------------------------------------------------------
// 有声书进度
// ---------------------------------------------------------------------------

async fn me_progress_get(
    State(state): State<AbsState>,
    auth: AbsAuth,
    AxumPath(item_id): AxumPath<String>,
) -> Result<Json<Value>, AbsError> {
    let item_id = parse_item_id(&item_id)?;
    let _ = load_book(&state, item_id).await?;
    let progress = state
        .progress
        .get(auth.authenticated.user.id, item_id)
        .await?
        .ok_or(AbsError::NotFound)?;
    Ok(Json(progress_json(&progress)))
}

async fn me_progress_patch(
    State(state): State<AbsState>,
    auth: AbsAuth,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(item_id): AxumPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, AbsError> {
    let item_id = parse_item_id(&item_id)?;
    let bytes = read_limited_body(body).await?;
    let patch: ProgressPatch = serde_json::from_slice(&bytes).map_err(|_| AbsError::BadRequest)?;
    validate_progress_patch(&patch)?;
    let (item, _root) = load_book(&state, item_id).await?;
    let existing = state
        .progress
        .get(auth.authenticated.user.id, item_id)
        .await?;
    let computed = compute_progress(
        auth.authenticated.user.id,
        item_id,
        existing.as_ref(),
        &patch,
        optional_ticks_to_secs(item.duration_ticks),
        now_unix_ms(),
    )?;
    let stored = state.progress.upsert(&computed).await?;
    if let Some(tracker) = state.playback_sessions.as_ref() {
        let prefix = format!("abs:{}:{}:", auth.authenticated.user.id, item_id);
        if stored.is_finished {
            tracker.end_with_prefix(&prefix);
        } else if let Some(ip) = resolve_playback_client_ip(peer, &headers, &state.trusted_proxies)
        {
            tracker.refresh_with_prefix(&prefix, ip, estimate_abs_item_bitrate(&item));
        }
    }
    Ok(Json(progress_json(&stored)))
}

async fn me_progress_delete(
    State(state): State<AbsState>,
    auth: AbsAuth,
    AxumPath(item_id): AxumPath<String>,
) -> Result<StatusCode, AbsError> {
    let item_id = parse_item_id(&item_id)?;
    let _ = load_book(&state, item_id).await?;
    state
        .progress
        .delete(auth.authenticated.user.id, item_id)
        .await?;
    if let Some(tracker) = state.playback_sessions.as_ref() {
        tracker.end_with_prefix(&format!("abs:{}:{}:", auth.authenticated.user.id, item_id));
    }
    Ok(StatusCode::NO_CONTENT)
}
