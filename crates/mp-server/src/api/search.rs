//! 搜索 API：一次性聚合搜索、SSE 流式搜索与最近搜索上下文。
//!
//! SSE 端点只接受资源 Cookie（[`ResourceAuth`]），并受全局 SSE 信号量约束；
//! 响应体通过 `futures_util::stream::unfold` 直接驱动 [`SearchStream`]，客户端
//! 断开时响应体被丢弃，`SearchStream` 内的 `FuturesUnordered` 随之取消全部在途
//! 站点请求，信号量许可也随流状态一起释放。

use std::convert::Infallible;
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
use serde_json::{Value, json};
use tokio::sync::OwnedSemaphorePermit;

use crate::api::media::attach_page_headers;
use crate::api::validation::{
    field_error, parse_count, parse_page, parse_query_text, parse_site_ids, path_rejection,
    query_rejection,
};
use crate::auth::{AuthUser, ResourceAuth};
use crate::error::ApiError;
use crate::state::AppState;

const MAX_KEYWORD_BYTES: usize = 512;
const MAX_MTYPE_BYTES: usize = 64;
const MAX_AREA_BYTES: usize = 32;
const MAX_MEDIA_ID_BYTES: usize = 128;

const DEFAULT_SEARCH_PAGE: u32 = 0;
const DEFAULT_MEDIA_COUNT: u32 = 20;
const MAX_SEARCH_COUNT: u32 = 200;
const DEFAULT_LAST_PAGE: u32 = 1;
const DEFAULT_LAST_COUNT: u32 = 20;
const SSE_RETRY_AFTER_SECONDS: u64 = 1;
const SSE_KEEP_ALIVE_SECONDS: u64 = 15;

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
}

#[derive(Debug, Deserialize)]
pub(crate) struct LastSearchParams {
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    count: Option<i64>,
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
    let mtype = parse_query_text(params.mtype.as_deref(), "mtype", MAX_MTYPE_BYTES)?;
    let page = parse_page(params.page, DEFAULT_SEARCH_PAGE, true)?;
    let site_ids = parse_site_ids(params.sites.as_deref())?;
    Ok(SearchQuery {
        keyword: keyword.to_owned(),
        mtype,
        page,
        site_ids,
        user_id: Some(user_id),
    })
}

fn build_media_query(
    media_id: &str,
    params: &MediaSearchParams,
    user_id: i64,
) -> Result<MediaSearchQuery, ApiError> {
    let media_id = media_id.trim();
    if media_id.is_empty() || media_id.len() > MAX_MEDIA_ID_BYTES {
        return Err(field_error(
            "path",
            "media_id",
            format!("media_id 不能为空且不能超过 {MAX_MEDIA_ID_BYTES} 字节"),
        ));
    }
    let media_source = params
        .media_source
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(media_source.as_str(), "tmdb" | "douban") {
        return Err(field_error(
            "query",
            "media_source",
            "media_source 仅支持 tmdb 或 douban",
        ));
    }
    let mtype = parse_query_text(params.mtype.as_deref(), "mtype", MAX_MTYPE_BYTES)?;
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
    let page = parse_page(params.page, DEFAULT_SEARCH_PAGE, true)?;
    let count = parse_count(params.count, DEFAULT_MEDIA_COUNT, MAX_SEARCH_COUNT)?;
    let site_ids = parse_site_ids(params.sites.as_deref())?;
    Ok(MediaSearchQuery {
        media_id: media_id.to_owned(),
        media_source,
        mtype,
        area,
        season,
        site_ids,
        page,
        count,
        user_id: Some(user_id),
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

/// `GET /api/v1/search/media/{media_id}`：一次性精确媒体搜索。
pub(crate) async fn search_media(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<MediaSearchParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Path(media_id) = path.map_err(|_| path_rejection())?;
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_media_query(&media_id, &params, auth.user.id)?;
    let page = search_query.page;
    let count = search_query.count;
    let outcome = state
        .search
        .search_media(search_query)
        .await
        .map_err(map_search_error)?;
    let total = outcome.results.len();
    contexts_response(outcome.results, total, page, count)
}

/// `GET /api/v1/search/last`：分页读取当前用户最近一次搜索结果。
pub(crate) async fn last_results(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<LastSearchParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(params) = query.map_err(|_| query_rejection())?;
    let page = match parse_page(params.page, DEFAULT_LAST_PAGE, true)? {
        0 => 1,
        page => page,
    };
    let page_size = parse_count(params.count, DEFAULT_LAST_COUNT, MAX_SEARCH_COUNT)?;
    let context = state.search.result_cache().get(auth.user.id);
    let results = context.map(|context| context.results).unwrap_or_default();
    let total = results.len();
    let offset = (page - 1) as usize * page_size as usize;
    let page_items: Vec<SearchContext> = results
        .into_iter()
        .skip(offset)
        .take(page_size as usize)
        .collect();
    contexts_response(page_items, total, page, page_size)
}

/// `GET /api/v1/search/last/context`：当前用户最近完成的搜索上下文（无记录时 data 为 null）。
pub(crate) async fn last_context(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Json<ApiResponse<Option<SearchLastContext>>> {
    Json(ApiResponse::ok(
        state.search.result_cache().get(auth.user.id),
    ))
}

fn acquire_sse_permit(state: &AppState) -> Result<OwnedSemaphorePermit, ApiError> {
    state
        .sse_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::rate_limited(SSE_RETRY_AFTER_SECONDS, "SSE 并发已满，请稍后重试"))
}

fn json_sse_event(name: &'static str, value: Option<Value>) -> Event {
    match value.and_then(|value| serde_json::to_string(&value).ok()) {
        Some(data) => Event::default().event(name).data(data),
        None => Event::default()
            .event("error")
            .data(r#"{"success":false,"message":"搜索事件序列化失败"}"#),
    }
}

/// 把引擎流事件映射为 SSE 事件：`start` / `site` / `result` / `done`。
fn encode_stream_event(event: SearchStreamEvent) -> Event {
    match &event {
        SearchStreamEvent::Start { .. } => {
            json_sse_event("start", serde_json::to_value(&event).ok())
        }
        SearchStreamEvent::Site { .. } => json_sse_event("site", serde_json::to_value(&event).ok()),
        SearchStreamEvent::SiteResults {
            site,
            results,
            diagnostics,
        } => json_sse_event(
            "result",
            Some(json!({
                "site": site,
                "results": results,
                "diagnostics": diagnostics,
            })),
        ),
        SearchStreamEvent::Done {
            search_id,
            results,
            diagnostics,
        } => json_sse_event(
            "done",
            Some(json!({
                "search_id": search_id,
                "results": results,
                "diagnostics": diagnostics,
            })),
        ),
    }
}

/// 构造 SSE 响应：流状态持有引擎流与 SSE 并发许可，任一方被丢弃都会立即释放。
fn sse_response(search_stream: SearchStream, permit: OwnedSemaphorePermit) -> Response {
    let body = stream::unfold(
        (search_stream, permit),
        |(mut search_stream, permit)| async move {
            let event = search_stream.next_event().await?;
            let item = Ok::<Event, Infallible>(encode_stream_event(event));
            Some((item, (search_stream, permit)))
        },
    );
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
pub(crate) async fn stream_title(
    State(state): State<AppState>,
    auth: ResourceAuth,
    query: Result<Query<TitleSearchParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_title_query(&params, auth.user.id)?;
    let permit = acquire_sse_permit(&state)?;
    let search_stream = state
        .search
        .stream_title(search_query)
        .map_err(map_search_error)?;
    Ok(sse_response(search_stream, permit))
}

/// `GET /api/v1/search/media/{media_id}/stream`：仅资源 Cookie 可访问的渐进式媒体搜索。
pub(crate) async fn stream_media(
    State(state): State<AppState>,
    auth: ResourceAuth,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<MediaSearchParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Path(media_id) = path.map_err(|_| path_rejection())?;
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_media_query(&media_id, &params, auth.user.id)?;
    let permit = acquire_sse_permit(&state)?;
    let search_stream = state
        .search
        .stream_media(search_query)
        .map_err(map_search_error)?;
    Ok(sse_response(search_stream, permit))
}
