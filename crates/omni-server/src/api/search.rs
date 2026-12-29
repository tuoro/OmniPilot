//! 搜索 API：一次性聚合搜索、SSE 流式搜索与最近搜索上下文。

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONNECTION};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use omni_core::{Event, EventBus, Page};
use omni_engine::{
    MediaSearchQuery, SearchContext, SearchError, SearchLastContext, SearchQuery, SearchStream,
    SearchStreamEvent,
};
use serde::Deserialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::api::validation::{
    EmptyQuery, MAX_PAGE, PageQuery, field_error, normalize_media_source, parse_boolish_query,
    parse_media_type_input, parse_pagination, parse_query_text, parse_site_ids, path_rejection,
    query_rejection,
};
use crate::auth::{AuthUser, ResourceAuth};
use crate::error::ApiError;
use crate::state::{AppState, SseUserSlotGuard};

const MAX_KEYWORD_BYTES: usize = 512;
const MAX_AREA_BYTES: usize = 32;
const MAX_MEDIA_ID_BYTES: usize = 128;
const SSE_RETRY_AFTER_SECONDS: u64 = 1;
const SSE_KEEP_ALIVE_SECONDS: u64 = 15;
const SSE_CHANNEL_CAPACITY: usize = 8;
const SSE_NON_TERMINAL_SLOTS: usize = 7;
const SSE_TIMEOUT_EVENT_DATA: &str =
    r#"{"type":"error","code":"stream_timeout","message":"搜索流超过最大时长"}"#;
const SSE_FAILED_EVENT_DATA: &str =
    r#"{"type":"error","code":"stream_failed","message":"搜索流意外结束"}"#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TitleSearchParams {
    #[serde(default)]
    keyword: Option<String>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
    #[serde(default)]
    source_page: Option<u32>,
    #[serde(default)]
    sites: Option<String>,
    #[serde(default)]
    include_candidates: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MediaSearchParams {
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    area: Option<String>,
    #[serde(default)]
    season: Option<u32>,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
    #[serde(default)]
    source_page: Option<u32>,
    #[serde(default)]
    sites: Option<String>,
    #[serde(default)]
    include_candidates: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TitleStreamParams {
    #[serde(default)]
    keyword: Option<String>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    source_page: Option<u32>,
    #[serde(default)]
    sites: Option<String>,
    #[serde(default)]
    include_candidates: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MediaStreamParams {
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    area: Option<String>,
    #[serde(default)]
    season: Option<u32>,
    #[serde(default)]
    source_page: Option<u32>,
    #[serde(default)]
    sites: Option<String>,
    #[serde(default)]
    include_candidates: Option<String>,
}

fn parse_source_page(raw: Option<u32>) -> Result<u32, ApiError> {
    let page = raw.unwrap_or(1);
    if page == 0 {
        return Err(field_error(
            "query",
            "source_page",
            "source_page 必须大于等于 1",
        ));
    }
    if page > MAX_PAGE {
        return Err(field_error(
            "query",
            "source_page",
            format!("source_page 不能超过 {MAX_PAGE}"),
        ));
    }
    Ok(page)
}

fn build_title_query(
    params: &TitleSearchParams,
    user_id: i64,
) -> Result<(SearchQuery, u32, u32), ApiError> {
    let keyword = params.keyword.as_deref().unwrap_or("").trim();
    if keyword.len() > MAX_KEYWORD_BYTES {
        return Err(field_error(
            "query",
            "keyword",
            "keyword 长度不能超过 512 字节",
        ));
    }
    let (page, page_size) = parse_pagination(params.page, params.page_size)?;
    let source_page = parse_source_page(params.source_page)?;
    let media_type = parse_media_type_input(params.media_type.as_deref(), "media_type")?;
    let site_ids = parse_site_ids(params.sites.as_deref())?;
    let include_candidates =
        parse_boolish_query(params.include_candidates.as_deref(), "include_candidates")?
            .unwrap_or(true);
    Ok((
        SearchQuery {
            keyword: keyword.to_owned(),
            media_type,
            site_page: source_page - 1,
            site_ids,
            user_id: Some(user_id),
            include_candidates,
        },
        page,
        page_size,
    ))
}

fn build_media_query(
    source_raw: &str,
    id_raw: &str,
    params: &MediaSearchParams,
    user_id: i64,
) -> Result<(MediaSearchQuery, u32, u32), ApiError> {
    let source = normalize_media_source(source_raw)
        .ok_or_else(|| field_error("path", "source", "media source 仅支持 tmdb 或 douban"))?;
    let media_id = id_raw.trim();
    if media_id.is_empty() || media_id.len() > MAX_MEDIA_ID_BYTES {
        return Err(field_error(
            "path",
            "id",
            "媒体 ID 不能为空且不能超过 128 字节",
        ));
    }
    if media_id.parse::<u64>().ok().filter(|id| *id > 0).is_none() {
        return Err(field_error("path", "id", "媒体 ID 必须为正整数"));
    }
    let (page, page_size) = parse_pagination(params.page, params.page_size)?;
    let source_page = parse_source_page(params.source_page)?;
    let media_type = parse_media_type_input(params.media_type.as_deref(), "media_type")?;
    let area = parse_query_text(params.area.as_deref(), "area", MAX_AREA_BYTES)?
        .unwrap_or_else(|| "title".to_owned());
    if !matches!(area.as_str(), "title" | "imdbid") {
        return Err(field_error("query", "area", "area 仅支持 title 或 imdbid"));
    }
    let site_ids = parse_site_ids(params.sites.as_deref())?;
    let include_candidates =
        parse_boolish_query(params.include_candidates.as_deref(), "include_candidates")?
            .unwrap_or(true);
    Ok((
        MediaSearchQuery {
            media_id: media_id.to_owned(),
            media_source: source.to_owned(),
            media_type,
            area: Some(area),
            season: params.season,
            site_ids,
            site_page: source_page - 1,
            user_id: Some(user_id),
            include_candidates,
        },
        page,
        page_size,
    ))
}

fn build_title_stream_query(
    params: &TitleStreamParams,
    user_id: i64,
) -> Result<SearchQuery, ApiError> {
    let keyword = params.keyword.as_deref().unwrap_or("").trim();
    if keyword.len() > MAX_KEYWORD_BYTES {
        return Err(field_error(
            "query",
            "keyword",
            "keyword 长度不能超过 512 字节",
        ));
    }
    let source_page = parse_source_page(params.source_page)?;
    let media_type = parse_media_type_input(params.media_type.as_deref(), "media_type")?;
    let site_ids = parse_site_ids(params.sites.as_deref())?;
    let include_candidates =
        parse_boolish_query(params.include_candidates.as_deref(), "include_candidates")?
            .unwrap_or(true);
    Ok(SearchQuery {
        keyword: keyword.to_owned(),
        media_type,
        site_page: source_page - 1,
        site_ids,
        user_id: Some(user_id),
        include_candidates,
    })
}

fn build_media_stream_query(
    source_raw: &str,
    id_raw: &str,
    params: &MediaStreamParams,
    user_id: i64,
) -> Result<MediaSearchQuery, ApiError> {
    let source = normalize_media_source(source_raw)
        .ok_or_else(|| field_error("path", "source", "media source 仅支持 tmdb 或 douban"))?;
    let media_id = id_raw.trim();
    if media_id.is_empty() || media_id.len() > MAX_MEDIA_ID_BYTES {
        return Err(field_error(
            "path",
            "id",
            "媒体 ID 不能为空且不能超过 128 字节",
        ));
    }
    if media_id.parse::<u64>().ok().filter(|id| *id > 0).is_none() {
        return Err(field_error("path", "id", "媒体 ID 必须为正整数"));
    }
    let source_page = parse_source_page(params.source_page)?;
    let media_type = parse_media_type_input(params.media_type.as_deref(), "media_type")?;
    let area = parse_query_text(params.area.as_deref(), "area", MAX_AREA_BYTES)?
        .unwrap_or_else(|| "title".to_owned());
    if !matches!(area.as_str(), "title" | "imdbid") {
        return Err(field_error("query", "area", "area 仅支持 title 或 imdbid"));
    }
    let site_ids = parse_site_ids(params.sites.as_deref())?;
    let include_candidates =
        parse_boolish_query(params.include_candidates.as_deref(), "include_candidates")?
            .unwrap_or(true);
    Ok(MediaSearchQuery {
        media_id: media_id.to_owned(),
        media_source: source.to_owned(),
        media_type,
        area: Some(area),
        season: params.season,
        site_ids,
        site_page: source_page - 1,
        user_id: Some(user_id),
        include_candidates,
    })
}

/// `GET /api/v1/search/title`
pub(crate) async fn search_title(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<TitleSearchParams>, QueryRejection>,
) -> Result<Json<Page<SearchContext>>, ApiError> {
    let Query(params) = query.map_err(|_| query_rejection())?;
    let (search_query, page, page_size) = build_title_query(&params, auth.user.id)?;
    let outcome = state
        .search
        .search_title(search_query)
        .await
        .map_err(map_search_error)?;
    state
        .events
        .publish(Event::search_completed("title", outcome.results.len()));
    let total = u64::try_from(outcome.total_results).unwrap_or(u64::MAX);
    let mut result = crate::api::validation::paginate(&outcome.results, page, page_size);
    result.total = total;
    Ok(Json(result))
}

/// `GET /api/v1/search/media/{source}/{id}`
pub(crate) async fn search_media(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<MediaSearchParams>, QueryRejection>,
) -> Result<Json<Page<SearchContext>>, ApiError> {
    let Path((source, id)) = path.map_err(|_| path_rejection())?;
    let Query(params) = query.map_err(|_| query_rejection())?;
    let (search_query, page, page_size) = build_media_query(&source, &id, &params, auth.user.id)?;
    let outcome = state
        .search
        .search_media(search_query)
        .await
        .map_err(map_search_error)?;
    state
        .events
        .publish(Event::search_completed("media", outcome.results.len()));
    let total = u64::try_from(outcome.total_results).unwrap_or(u64::MAX);
    let mut result = crate::api::validation::paginate(&outcome.results, page, page_size);
    result.total = total;
    Ok(Json(result))
}

/// `GET /api/v1/search/last`
pub(crate) async fn search_last(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page<SearchContext>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let context = state
        .search
        .result_cache()
        .get(auth.user.id)
        .unwrap_or_else(|| Arc::new(SearchLastContext::empty()));
    Ok(Json(crate::api::validation::paginate(
        &context.results,
        page,
        page_size,
    )))
}

/// `GET /api/v1/search/last/context`
pub(crate) async fn search_last_context(
    State(state): State<AppState>,
    auth: AuthUser,
    _query: EmptyQuery,
) -> Json<SearchLastContext> {
    let context = state
        .search
        .result_cache()
        .get(auth.user.id)
        .unwrap_or_else(|| Arc::new(SearchLastContext::empty()));
    Json(context.as_ref().clone())
}

/// `GET /api/v1/search/title/stream`
pub(crate) async fn stream_title(
    State(state): State<AppState>,
    auth: ResourceAuth,
    query: Result<Query<TitleStreamParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_title_stream_query(&params, auth.user.id)?;
    let started = tokio::time::Instant::now();
    let permit = acquire_sse_permit(&state)?;
    let user_slot = SseUserSlotGuard::acquire(&state, auth.user.id)?;
    let timeout_ms = state.sse_absolute_timeout_ms.load(Ordering::SeqCst);
    let deadline = started + Duration::from_millis(timeout_ms.max(1));
    let search_stream =
        match tokio::time::timeout_at(deadline, state.search.prepare_title_stream(search_query))
            .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => return Err(map_search_error(error)),
            Err(_) => return Err(stream_timeout_error()),
        };
    Ok(sse_response_with_timeout(
        search_stream,
        permit,
        user_slot,
        deadline,
        state.events.clone(),
    ))
}

/// `GET /api/v1/search/media/{source}/{id}/stream`
pub(crate) async fn stream_media(
    State(state): State<AppState>,
    auth: ResourceAuth,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<MediaStreamParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Path((source, id)) = path.map_err(|_| path_rejection())?;
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_media_stream_query(&source, &id, &params, auth.user.id)?;
    let started = tokio::time::Instant::now();
    let permit = acquire_sse_permit(&state)?;
    let user_slot = SseUserSlotGuard::acquire(&state, auth.user.id)?;
    let timeout_ms = state.sse_absolute_timeout_ms.load(Ordering::SeqCst);
    let deadline = started + Duration::from_millis(timeout_ms.max(1));
    let search_stream =
        match tokio::time::timeout_at(deadline, state.search.prepare_media_stream(search_query))
            .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => return Err(map_search_error(error)),
            Err(_) => return Err(stream_timeout_error()),
        };
    Ok(sse_response_with_timeout(
        search_stream,
        permit,
        user_slot,
        deadline,
        state.events.clone(),
    ))
}

fn stream_timeout_error() -> ApiError {
    ApiError::new(
        StatusCode::GATEWAY_TIMEOUT,
        "stream_timeout",
        "搜索流超过最大时长",
    )
}

pub(crate) fn map_search_error(error: SearchError) -> ApiError {
    match error {
        SearchError::NotFound(_) => ApiError::not_found("资源不存在"),
        SearchError::InvalidQuery(_) => {
            ApiError::field("query", "query", "请求参数不正确", "value_error")
        }
        SearchError::Storage(_) => ApiError::internal("search storage error"),
        SearchError::Client(code) if code == "config_error" => {
            ApiError::service_unavailable("provider_unavailable", "媒体数据源未配置或不可用")
        }
        SearchError::Client(_) | SearchError::StreamFailed(_) => {
            ApiError::bad_gateway("upstream_error", "上游站点请求失败")
        }
    }
}

fn acquire_sse_permit(state: &AppState) -> Result<OwnedSemaphorePermit, ApiError> {
    state
        .sse_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiError::rate_limited("SSE 并发已满，请稍后重试", Some(SSE_RETRY_AFTER_SECONDS))
        })
}

fn encode_stream_event(event: SearchStreamEvent) -> SseEvent {
    match serde_json::to_string(&event) {
        Ok(data) => SseEvent::default().data(data),
        Err(_) => SseEvent::default()
            .data(r#"{"type":"error","code":"serialize_failed","message":"搜索事件序列化失败"}"#),
    }
}

struct SseChannelItem {
    event: SseEvent,
    _slot: Option<OwnedSemaphorePermit>,
}

fn sse_timeout_item() -> SseChannelItem {
    SseChannelItem {
        event: SseEvent::default().data(SSE_TIMEOUT_EVENT_DATA),
        _slot: None,
    }
}

async fn send_sse_terminal(
    tx: &mpsc::Sender<SseChannelItem>,
    event: SseEvent,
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

async fn send_sse_non_terminal(
    tx: &mpsc::Sender<SseChannelItem>,
    event: SseEvent,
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

fn sse_response_with_timeout(
    mut search_stream: SearchStream,
    permit: OwnedSemaphorePermit,
    user_slot: SseUserSlotGuard,
    deadline: tokio::time::Instant,
    events: EventBus,
) -> Response {
    let (tx, rx) = mpsc::channel::<SseChannelItem>(SSE_CHANNEL_CAPACITY);
    let event_slots = Arc::new(Semaphore::new(SSE_NON_TERMINAL_SLOTS));
    tokio::spawn(async move {
        let _permit = permit;
        let _user_slot = user_slot;
        loop {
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
            let next = tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => {
                    let _ = tx.try_send(sse_timeout_item());
                    break;
                }
                () = tx.closed() => break,
                event = search_stream.next_event() => event,
            };
            let Some(event) = next else {
                let _ = send_sse_terminal(
                    &tx,
                    SseEvent::default().data(SSE_FAILED_EVENT_DATA),
                    deadline,
                )
                .await;
                break;
            };
            let terminal = matches!(
                event,
                SearchStreamEvent::Done { .. } | SearchStreamEvent::Error { .. }
            );
            if let SearchStreamEvent::Done { results, .. } = &event {
                events.publish(Event::search_completed("stream", results.len()));
            }
            let encoded = encode_stream_event(event);
            if terminal {
                let _ = send_sse_terminal(&tx, encoded, deadline).await;
                break;
            }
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
            (Ok::<SseEvent, Infallible>(event), rx)
        })
    });
    let sse = Sse::new(body).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(SSE_KEEP_ALIVE_SECONDS))
            .text("keep-alive"),
    );
    let mut response = sse.into_response();
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}
