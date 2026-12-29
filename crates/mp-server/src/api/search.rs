//! 搜索 API：一次性聚合搜索、SSE 流式搜索与最近搜索上下文。
//!
//! SSE 端点只接受资源 Cookie（[`ResourceAuth`]），并受全局 SSE 信号量约束；
//! 每个响应启动独立的驱动任务持有 [`SearchStream`]、并发许可与有界 channel
//! 发送端，响应体仅消费 channel。固定墙钟 deadline 到期或客户端断开（接收端关闭）
//! 时驱动任务立即退出并丢弃流与许可，`SearchStream` 内的 `FuturesUnordered`
//! 随之取消全部在途站点请求；慢消费者不会阻塞 deadline，也不会泄漏许可。
//!
//! 流式端点先调用 `prepare_*_stream` 完成参数、目标媒体与站点列表初始化，
//! 失败直接返回对应 4xx/5xx JSON；只有准备成功后才占用 SSE 并发许可。SSE 帧
//! 使用默认 `data: {...}` 消息帧，JSON 的 `type` 字段区分
//! `start` / `site` / `result` / `done` / `error` 事件。

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::HeaderValue;
use axum::http::header::CONNECTION;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use mp_core::ApiResponse;
use mp_engine::{
    MediaSearchQuery, SearchContext, SearchError, SearchLastContext, SearchQuery, SearchStream,
    SearchStreamEvent,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::api::media::attach_page_headers;
use crate::api::validation::{
    field_error, normalize_media_source, paginate, paginated_response, parse_boolish_query,
    parse_page, parse_query_text, parse_query_token, parse_site_ids, path_rejection,
    query_rejection,
};
use crate::auth::{AuthUser, ResourceAuth};
use crate::error::ApiError;
use crate::state::AppState;

const MAX_KEYWORD_BYTES: usize = 512;
const MAX_AREA_BYTES: usize = 32;
const MAX_MEDIA_ID_BYTES: usize = 128;
const MAX_SOURCE_BYTES: usize = 128;
const MAX_MUSIC_TYPE_BYTES: usize = 32;

const DEFAULT_SEARCH_PAGE: u32 = 0;
const DEFAULT_MEDIA_COUNT: u32 = 20;
const MAX_SEARCH_COUNT: u32 = 200;
const DEFAULT_LAST_COUNT: u32 = 20;
const SSE_RETRY_AFTER_SECONDS: u64 = 1;
const SSE_KEEP_ALIVE_SECONDS: u64 = 15;
const SSE_CHANNEL_CAPACITY: usize = 8;
const SSE_TIMEOUT_EVENT_DATA: &str =
    r#"{"type":"error","code":"stream_timeout","message":"搜索流超过最大时长"}"#;
const SSE_FAILED_EVENT_DATA: &str =
    r#"{"type":"error","code":"stream_failed","message":"搜索流意外结束"}"#;

#[derive(Debug, Deserialize)]
pub(crate) struct TitleSearchParams {
    #[serde(default)]
    keyword: Option<String>,
    #[serde(default)]
    mtype: Option<String>,
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    sites: Option<String>,
    #[serde(default)]
    manual_paging: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    include_candidates: Option<String>,
    #[serde(default)]
    music_type: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MediaSearchParams {
    #[serde(default)]
    media_source: Option<String>,
    #[serde(default)]
    mtype: Option<String>,
    #[serde(default)]
    area: Option<String>,
    #[serde(default)]
    season: Option<String>,
    #[serde(default)]
    sites: Option<String>,
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    count: Option<i64>,
    #[serde(default)]
    manual_paging: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    include_candidates: Option<String>,
    #[serde(default)]
    music_type: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LastSearchParams {
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    count: Option<i64>,
}

/// 透传给引擎的可选搜索标志（server 校验后原样传递）。
struct SearchFlags {
    manual_paging: Option<bool>,
    source: Option<String>,
    include_candidates: bool,
    music_type: Option<String>,
}

fn parse_search_flags(
    manual_paging: Option<&str>,
    source: Option<&str>,
    include_candidates: Option<&str>,
    music_type: Option<&str>,
) -> Result<SearchFlags, ApiError> {
    Ok(SearchFlags {
        manual_paging: parse_boolish_query(manual_paging, "manual_paging")?,
        source: parse_query_token(source, "source", MAX_SOURCE_BYTES)?,
        include_candidates: parse_boolish_query(include_candidates, "include_candidates")?
            .unwrap_or(false),
        music_type: parse_query_token(music_type, "music_type", MAX_MUSIC_TYPE_BYTES)?,
    })
}

/// 严格校验并规范化 `mtype`：规范值 电影/电视剧/音乐/系列/未知 与别名
/// movie/tv/film/series/collection/unknown/music；其它值返回 422。
fn normalize_mtype(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let canonical = match trimmed.to_ascii_lowercase().as_str() {
        "电影" | "movie" | "film" => "电影",
        "电视剧" | "tv" | "series" => "电视剧",
        "音乐" | "music" => "音乐",
        "系列" | "collection" => "系列",
        "未知" | "unknown" => "未知",
        _ => {
            return Err(field_error(
                "query",
                "mtype",
                "mtype 仅支持 电影/电视剧/音乐/系列/未知 或 movie/tv/film/series/collection/unknown/music",
            ));
        }
    };
    Ok(Some(canonical.to_owned()))
}

/// 解析必填的媒体来源并规范化（themoviedb/tmdb → tmdb，douban → douban）。
fn parse_media_source_field(raw: Option<&str>) -> Result<String, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
        return Err(field_error(
            "query",
            "media_source",
            "media_source 为必填项，仅支持 tmdb、themoviedb 或 douban",
        ));
    };
    normalize_media_source(raw)
        .map(str::to_owned)
        .ok_or_else(|| {
            field_error(
                "query",
                "media_source",
                "media_source 仅支持 tmdb、themoviedb 或 douban",
            )
        })
}

fn build_title_query(params: &TitleSearchParams, user_id: i64) -> Result<SearchQuery, ApiError> {
    let keyword = params.keyword.as_deref().map(str::trim).unwrap_or_default();
    if keyword.len() > MAX_KEYWORD_BYTES {
        return Err(field_error(
            "query",
            "keyword",
            format!("keyword 长度不能超过 {MAX_KEYWORD_BYTES} 字节"),
        ));
    }
    let mtype = normalize_mtype(params.mtype.as_deref())?;
    let page = parse_page(params.page, DEFAULT_SEARCH_PAGE, true)?;
    let site_ids = parse_site_ids(params.sites.as_deref())?;
    let flags = parse_search_flags(
        params.manual_paging.as_deref(),
        params.source.as_deref(),
        params.include_candidates.as_deref(),
        params.music_type.as_deref(),
    )?;
    Ok(SearchQuery {
        keyword: keyword.to_owned(),
        mtype,
        page,
        site_ids,
        user_id: Some(user_id),
        manual_paging: flags.manual_paging,
        source: flags.source,
        include_candidates: flags.include_candidates,
        music_type: flags.music_type,
    })
}

/// 媒体搜索在 title/stream 之间共享的校验结果。
struct MediaBase {
    media_id: String,
    media_source: String,
    mtype: Option<String>,
    area: Option<String>,
    season: Option<u32>,
    site_ids: Option<Vec<i64>>,
    flags: SearchFlags,
}

fn build_media_base(media_id: &str, params: &MediaSearchParams) -> Result<MediaBase, ApiError> {
    let media_id = media_id.trim();
    if media_id.is_empty() || media_id.len() > MAX_MEDIA_ID_BYTES {
        return Err(field_error(
            "path",
            "media_id",
            format!("media_id 不能为空且不能超过 {MAX_MEDIA_ID_BYTES} 字节"),
        ));
    }
    if media_id.parse::<u64>().ok().filter(|id| *id > 0).is_none() {
        return Err(field_error("path", "media_id", "media_id 必须为正整数"));
    }
    let media_source = parse_media_source_field(params.media_source.as_deref())?;
    let mtype = normalize_mtype(params.mtype.as_deref())?;
    let area = match parse_query_text(params.area.as_deref(), "area", MAX_AREA_BYTES)? {
        Some(area) => Some(area),
        None => Some("title".to_owned()),
    };
    let season = match params.season.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(raw) => Some(
            raw.parse::<u32>()
                .map_err(|_| field_error("query", "season", "season 必须为非负整数"))?,
        ),
    };
    let site_ids = parse_site_ids(params.sites.as_deref())?;
    let flags = parse_search_flags(
        params.manual_paging.as_deref(),
        params.source.as_deref(),
        params.include_candidates.as_deref(),
        params.music_type.as_deref(),
    )?;
    Ok(MediaBase {
        media_id: media_id.to_owned(),
        media_source,
        mtype,
        area,
        season,
        site_ids,
        flags,
    })
}

/// 一次性媒体搜索请求：引擎返回全量（`count=0`/`page=1`），集合分页由 server
/// 用共享 `paginate` 完成；站点抓取页固定从 0 开始。
fn build_media_query(
    media_id: &str,
    params: &MediaSearchParams,
    user_id: i64,
) -> Result<MediaSearchQuery, ApiError> {
    let base = build_media_base(media_id, params)?;
    Ok(MediaSearchQuery {
        media_id: base.media_id,
        media_source: base.media_source,
        mtype: base.mtype,
        area: base.area,
        season: base.season,
        site_ids: base.site_ids,
        page: 1,
        count: 0,
        site_page: 0,
        user_id: Some(user_id),
        manual_paging: base.flags.manual_paging,
        source: base.flags.source,
        include_candidates: base.flags.include_candidates,
        music_type: base.flags.music_type,
    })
}

/// SSE 媒体搜索请求：契约里的 `page` 是站点抓取页（0-based，允许 0），集合不
/// 切片（`page=1`/`count=0`）。
fn build_media_stream_query(
    media_id: &str,
    params: &MediaSearchParams,
    user_id: i64,
) -> Result<MediaSearchQuery, ApiError> {
    let base = build_media_base(media_id, params)?;
    let site_page = parse_page(params.page, DEFAULT_SEARCH_PAGE, true)?;
    Ok(MediaSearchQuery {
        media_id: base.media_id,
        media_source: base.media_source,
        mtype: base.mtype,
        area: base.area,
        season: base.season,
        site_ids: base.site_ids,
        page: 1,
        count: 0,
        site_page,
        user_id: Some(user_id),
        manual_paging: base.flags.manual_paging,
        source: base.flags.source,
        include_candidates: base.flags.include_candidates,
        music_type: base.flags.music_type,
    })
}

/// 把搜索引擎错误映射为稳定的 HTTP 语义：不存在 404、非法查询 422、
/// 存储错误 500、上游站点/流失败 502。错误消息不回显凭据。
pub(crate) fn map_search_error(error: SearchError) -> ApiError {
    match error {
        SearchError::NotFound(_) => ApiError::not_found("资源不存在"),
        SearchError::InvalidQuery(_) => {
            ApiError::validation(vec![json!("query")], "请求参数不正确", "value_error")
        }
        SearchError::Storage(_) => ApiError::internal(error),
        SearchError::Client(_) | SearchError::StreamFailed(_) => {
            ApiError::upstream("上游站点请求失败")
        }
    }
}

/// 把页面内搜索结果包装成 `ApiResponse` 并写入分页头。
fn contexts_response(
    results: Vec<SearchContext>,
    total: usize,
    page: u32,
    page_size: u32,
) -> Result<Response, ApiError> {
    let result_count = results.len();
    let mut response = Json(ApiResponse::ok(results)).into_response();
    attach_page_headers(&mut response, total as u64, result_count, page, page_size)?;
    Ok(response)
}

/// `GET /api/v1/search/title`：一次性模糊聚合搜索。
pub(crate) async fn search_title(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<TitleSearchParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_title_query(&params, auth.user.id)?;
    let page = search_query.page;
    let outcome = state
        .search
        .search_title(search_query)
        .await
        .map_err(map_search_error)?;
    let total = outcome.results.len();
    let page_size = u32::try_from(total).unwrap_or(u32::MAX);
    contexts_response(outcome.results, total, page, page_size)
}

/// `GET /api/v1/search/media/{media_id}`：一次性精确媒体搜索（集合分页 1-based）。
pub(crate) async fn search_media(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<MediaSearchParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Path(media_id) = path.map_err(|_| path_rejection())?;
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_media_query(&media_id, &params, auth.user.id)?;
    let outcome = state
        .search
        .search_media(search_query)
        .await
        .map_err(map_search_error)?;
    let total_results = outcome.total_results;
    let mut window = paginate(
        outcome.results,
        params.page,
        params.count,
        DEFAULT_MEDIA_COUNT,
        MAX_SEARCH_COUNT,
    )?;
    window.total = total_results;
    paginated_response(window)
}

/// `GET /api/v1/search/last`：分页读取当前用户最近一次搜索结果。
pub(crate) async fn last_results(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<LastSearchParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(params) = query.map_err(|_| query_rejection())?;
    let context = state
        .search
        .result_cache()
        .get(auth.user.id)
        .unwrap_or_else(SearchLastContext::empty);
    let window = paginate(
        context.results,
        params.page,
        params.count,
        DEFAULT_LAST_COUNT,
        MAX_SEARCH_COUNT,
    )?;
    paginated_response(window)
}

/// `GET /api/v1/search/last/context`：当前用户最近完成的搜索上下文；无历史时
/// 返回空上下文对象（`params: {}`、`results: []`、`diagnostics: null`）。
pub(crate) async fn last_context(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Json<ApiResponse<SearchLastContext>> {
    let context = state
        .search
        .result_cache()
        .get(auth.user.id)
        .unwrap_or_else(SearchLastContext::empty);
    Json(ApiResponse::ok(context))
}

fn acquire_sse_permit(state: &AppState) -> Result<OwnedSemaphorePermit, ApiError> {
    state
        .sse_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::rate_limited(SSE_RETRY_AFTER_SECONDS, "SSE 并发已满，请稍后重试"))
}

/// 把引擎流事件直接序列化为默认 `data:` 消息帧（JSON 内 `type` 区分事件）。
fn encode_stream_event(event: SearchStreamEvent) -> Event {
    match serde_json::to_string(&event) {
        Ok(data) => Event::default().data(data),
        Err(_) => Event::default()
            .data(r#"{"type":"error","code":"serialize_failed","message":"搜索事件序列化失败"}"#),
    }
}

/// SSE 驱动任务发给响应体的 channel 项；非终止事件携带一个槽位许可，
/// 消费端取出后释放，保证 channel 始终至少保留一个槽位给终止事件。
struct SseChannelItem {
    event: Event,
    _slot: Option<OwnedSemaphorePermit>,
}

fn sse_timeout_item() -> SseChannelItem {
    SseChannelItem {
        event: Event::default().data(SSE_TIMEOUT_EVENT_DATA),
        _slot: None,
    }
}

/// 发送终止事件（`done`/`error`/`stream_timeout`/`stream_failed`）。
///
/// 非终止事件最多占用 7 个槽位（容量 8），因此这里始终有一个保留槽位，
/// 慢消费者不会导致终止事件被 `try_send` 丢弃。
async fn send_sse_terminal(
    tx: &mpsc::Sender<SseChannelItem>,
    event: Event,
    deadline: tokio::time::Instant,
) -> Result<(), ()> {
    let item = SseChannelItem { event, _slot: None };
    tokio::select! {
        biased;
        () = tokio::time::sleep_until(deadline) => {
            let _ = tx.try_send(sse_timeout_item());
            Err(())
        }
        () = tx.closed() => Err(()),
        result = tx.send(item) => result.map_err(|_| ()),
    }
}

/// 发送非终止事件：调用方先取得非终止槽位许可，再在固定 deadline 与接收端
/// 存活约束下写入 channel；deadline 到期时改发保留槽位的 `stream_timeout`。
async fn send_sse_non_terminal(
    tx: &mpsc::Sender<SseChannelItem>,
    event: Event,
    slot: OwnedSemaphorePermit,
    deadline: tokio::time::Instant,
) -> Result<(), ()> {
    let item = SseChannelItem {
        event,
        _slot: Some(slot),
    };
    tokio::select! {
        biased;
        () = tokio::time::sleep_until(deadline) => {
            let _ = tx.try_send(sse_timeout_item());
            Err(())
        }
        () = tx.closed() => Err(()),
        result = tx.send(item) => result.map_err(|_| ()),
    }
}

/// 构造 SSE 响应：独立驱动任务持有引擎流与 SSE 并发许可，响应体只读有界 channel。
///
/// 固定墙钟 deadline（默认 120 秒，可由 `AppState::sse_absolute_timeout_ms` 注入）
/// 到期时任务丢弃引擎流与许可并补发 `stream_timeout` 错误事件；客户端断开
/// 时 `tx.closed()` 立即唤醒任务并释放资源；channel 容量 8，其中 7 个槽位由
/// 信号量限制给非终止事件、1 个槽位保留给终止事件，慢消费者不会阻塞 deadline
/// 也不会导致 `stream_timeout`/`stream_failed` 被丢弃。收到 `done`/`error`
/// 后立即结束；引擎流在未给出终止事件时意外结束时补发一条 `stream_failed`
/// 错误事件，绝不静默 EOF。
fn sse_response_with_timeout(
    search_stream: SearchStream,
    permit: OwnedSemaphorePermit,
    timeout: Duration,
) -> Response {
    let (tx, rx) = mpsc::channel::<SseChannelItem>(SSE_CHANNEL_CAPACITY);
    let event_slots = Arc::new(Semaphore::new(SSE_CHANNEL_CAPACITY - 1));
    let deadline = tokio::time::Instant::now() + timeout;
    tokio::spawn(async move {
        let _permit = permit;
        let mut stream = search_stream;
        loop {
            let event = tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => {
                    let _ = tx.try_send(sse_timeout_item());
                    break;
                }
                () = tx.closed() => break,
                event = stream.next_event() => event,
            };
            let Some(event) = event else {
                let _ =
                    send_sse_terminal(&tx, Event::default().data(SSE_FAILED_EVENT_DATA), deadline)
                        .await;
                break;
            };
            let terminal = matches!(
                event,
                SearchStreamEvent::Done { .. } | SearchStreamEvent::Error { .. }
            );
            let encoded = encode_stream_event(event);
            if terminal {
                let _ = send_sse_terminal(&tx, encoded, deadline).await;
                break;
            }
            let slot = tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => {
                    let _ = tx.try_send(sse_timeout_item());
                    break;
                }
                () = tx.closed() => break,
                result = event_slots.clone().acquire_owned() => match result {
                    Ok(slot) => slot,
                    Err(_) => break,
                },
            };
            if send_sse_non_terminal(&tx, encoded, slot, deadline)
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let body = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| {
            let SseChannelItem { event, _slot } = item;
            (Ok::<Event, Infallible>(event), rx)
        })
    });
    let mut response = Sse::new(body)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(SSE_KEEP_ALIVE_SECONDS))
                .text("keep-alive"),
        )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// `GET /api/v1/search/title/stream`：仅资源 Cookie 可访问的渐进式标题搜索。
///
/// 先完成参数校验与站点初始化（`prepare_title_stream`），成功后才占用 SSE 许可。
pub(crate) async fn stream_title(
    State(state): State<AppState>,
    auth: ResourceAuth,
    query: Result<Query<TitleSearchParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_title_query(&params, auth.user.id)?;
    let search_stream = state
        .search
        .prepare_title_stream(search_query)
        .await
        .map_err(map_search_error)?;
    let permit = acquire_sse_permit(&state)?;
    let timeout_ms = state.sse_absolute_timeout_ms.load(Ordering::SeqCst);
    Ok(sse_response_with_timeout(
        search_stream,
        permit,
        Duration::from_millis(timeout_ms.max(1)),
    ))
}

/// `GET /api/v1/search/media/{media_id}/stream`：仅资源 Cookie 可访问的渐进式
/// 媒体搜索。`page` 为站点抓取页（0-based）。
pub(crate) async fn stream_media(
    State(state): State<AppState>,
    auth: ResourceAuth,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<MediaSearchParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Path(media_id) = path.map_err(|_| path_rejection())?;
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_media_stream_query(&media_id, &params, auth.user.id)?;
    let search_stream = state
        .search
        .prepare_media_stream(search_query)
        .await
        .map_err(map_search_error)?;
    let permit = acquire_sse_permit(&state)?;
    let timeout_ms = state.sse_absolute_timeout_ms.load(Ordering::SeqCst);
    Ok(sse_response_with_timeout(
        search_stream,
        permit,
        Duration::from_millis(timeout_ms.max(1)),
    ))
}
