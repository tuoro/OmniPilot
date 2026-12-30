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
    MediaSearchQuery, PriorityProfileRules, ResourceFilter, SearchContext,
    SearchDiagnosticRejection, SearchDiagnostics, SearchError, SearchLastContext, SearchQuery,
    SearchSort, SearchSortBy, SearchStream, SearchStreamEvent, SortOrder, filter_and_sort,
    parse_hdr_format_list, parse_keyword_list, parse_priority_profile_rules, parse_resolution_list,
    parse_video_source_list,
};
use serde::Deserialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::api::validation::{
    EmptyQuery, MAX_PAGE, field_error, normalize_media_source, parse_boolish_query,
    parse_media_type_input, parse_pagination, parse_query_text, parse_site_ids, path_rejection,
    query_rejection,
};
use crate::auth::{AuthUser, ResourceCookieAuth};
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
    #[serde(default)]
    profile_id: Option<i64>,
    #[serde(default)]
    resolution: Option<String>,
    #[serde(default)]
    exclude_resolution: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    exclude_source: Option<String>,
    #[serde(default)]
    hdr: Option<String>,
    #[serde(default)]
    exclude_hdr: Option<String>,
    #[serde(default)]
    free_only: Option<String>,
    #[serde(default)]
    exclude_hr: Option<String>,
    #[serde(default)]
    min_seeders: Option<i64>,
    #[serde(default)]
    min_size_gb: Option<f64>,
    #[serde(default)]
    max_size_gb: Option<f64>,
    #[serde(default)]
    include: Option<String>,
    #[serde(default)]
    exclude: Option<String>,
    #[serde(default)]
    sort_by: Option<String>,
    #[serde(default)]
    sort_order: Option<String>,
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
    #[serde(default)]
    profile_id: Option<i64>,
    #[serde(default)]
    resolution: Option<String>,
    #[serde(default)]
    exclude_resolution: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    exclude_source: Option<String>,
    #[serde(default)]
    hdr: Option<String>,
    #[serde(default)]
    exclude_hdr: Option<String>,
    #[serde(default)]
    free_only: Option<String>,
    #[serde(default)]
    exclude_hr: Option<String>,
    #[serde(default)]
    min_seeders: Option<i64>,
    #[serde(default)]
    min_size_gb: Option<f64>,
    #[serde(default)]
    max_size_gb: Option<f64>,
    #[serde(default)]
    include: Option<String>,
    #[serde(default)]
    exclude: Option<String>,
    #[serde(default)]
    sort_by: Option<String>,
    #[serde(default)]
    sort_order: Option<String>,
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
    #[serde(default)]
    profile_id: Option<i64>,
    #[serde(default)]
    resolution: Option<String>,
    #[serde(default)]
    exclude_resolution: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    exclude_source: Option<String>,
    #[serde(default)]
    hdr: Option<String>,
    #[serde(default)]
    exclude_hdr: Option<String>,
    #[serde(default)]
    free_only: Option<String>,
    #[serde(default)]
    exclude_hr: Option<String>,
    #[serde(default)]
    min_seeders: Option<i64>,
    #[serde(default)]
    min_size_gb: Option<f64>,
    #[serde(default)]
    max_size_gb: Option<f64>,
    #[serde(default)]
    include: Option<String>,
    #[serde(default)]
    exclude: Option<String>,
    #[serde(default)]
    sort_by: Option<String>,
    #[serde(default)]
    sort_order: Option<String>,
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
    #[serde(default)]
    profile_id: Option<i64>,
    #[serde(default)]
    resolution: Option<String>,
    #[serde(default)]
    exclude_resolution: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    exclude_source: Option<String>,
    #[serde(default)]
    hdr: Option<String>,
    #[serde(default)]
    exclude_hdr: Option<String>,
    #[serde(default)]
    free_only: Option<String>,
    #[serde(default)]
    exclude_hr: Option<String>,
    #[serde(default)]
    min_seeders: Option<i64>,
    #[serde(default)]
    min_size_gb: Option<f64>,
    #[serde(default)]
    max_size_gb: Option<f64>,
    #[serde(default)]
    include: Option<String>,
    #[serde(default)]
    exclude: Option<String>,
    #[serde(default)]
    sort_by: Option<String>,
    #[serde(default)]
    sort_order: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LastSearchParams {
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
    #[serde(default)]
    profile_id: Option<i64>,
    #[serde(default)]
    resolution: Option<String>,
    #[serde(default)]
    exclude_resolution: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    exclude_source: Option<String>,
    #[serde(default)]
    hdr: Option<String>,
    #[serde(default)]
    exclude_hdr: Option<String>,
    #[serde(default)]
    free_only: Option<String>,
    #[serde(default)]
    exclude_hr: Option<String>,
    #[serde(default)]
    min_seeders: Option<i64>,
    #[serde(default)]
    min_size_gb: Option<f64>,
    #[serde(default)]
    max_size_gb: Option<f64>,
    #[serde(default)]
    include: Option<String>,
    #[serde(default)]
    exclude: Option<String>,
    #[serde(default)]
    sites: Option<String>,
    #[serde(default)]
    sort_by: Option<String>,
    #[serde(default)]
    sort_order: Option<String>,
}

/// 所有搜索入口共享的轻量筛选/排序参数视图。
#[derive(Debug, Default)]
struct SearchViewParams {
    profile_id: Option<i64>,
    resolution: Option<String>,
    exclude_resolution: Option<String>,
    source: Option<String>,
    exclude_source: Option<String>,
    hdr: Option<String>,
    exclude_hdr: Option<String>,
    free_only: Option<String>,
    exclude_hr: Option<String>,
    min_seeders: Option<i64>,
    min_size_gb: Option<f64>,
    max_size_gb: Option<f64>,
    include: Option<String>,
    exclude: Option<String>,
    sort_by: Option<String>,
    sort_order: Option<String>,
}

macro_rules! view_params {
    ($params:expr) => {
        SearchViewParams {
            profile_id: $params.profile_id,
            resolution: $params.resolution.clone(),
            exclude_resolution: $params.exclude_resolution.clone(),
            source: $params.source.clone(),
            exclude_source: $params.exclude_source.clone(),
            hdr: $params.hdr.clone(),
            exclude_hdr: $params.exclude_hdr.clone(),
            free_only: $params.free_only.clone(),
            exclude_hr: $params.exclude_hr.clone(),
            min_seeders: $params.min_seeders,
            min_size_gb: $params.min_size_gb,
            max_size_gb: $params.max_size_gb,
            include: $params.include.clone(),
            exclude: $params.exclude.clone(),
            sort_by: $params.sort_by.clone(),
            sort_order: $params.sort_order.clone(),
        }
    };
}

/// 一次搜索响应的统一视图：方案 + 本次 ad-hoc 过滤 + 排序。
struct SearchView {
    profile: Option<PriorityProfileRules>,
    filter: ResourceFilter,
    sort: SearchSort,
}

async fn resolve_profile_rules(
    state: &AppState,
    profile_id: Option<i64>,
) -> Result<Option<PriorityProfileRules>, ApiError> {
    let record = match profile_id {
        Some(id) => {
            if id <= 0 {
                return Err(field_error(
                    "query",
                    "profile_id",
                    "profile_id 必须为正整数",
                ));
            }
            state
                .priority_profiles
                .get_by_id(id)
                .await
                .map_err(ApiError::internal)?
                .ok_or_else(|| ApiError::not_found("优先级方案不存在"))?
        }
        None => match state
            .priority_profiles
            .get_default()
            .await
            .map_err(ApiError::internal)?
        {
            Some(record) => record,
            None => return Ok(None),
        },
    };
    parse_priority_profile_rules(&record.rules_json)
        .map(Some)
        .map_err(|error| ApiError::internal(format!("priority profile rules invalid: {error}")))
}

fn build_resource_filter(
    params: &SearchViewParams,
    sites: Option<&str>,
) -> Result<ResourceFilter, ApiError> {
    let mut filter = ResourceFilter::default();
    if let Some(raw) = params.resolution.as_deref() {
        filter.resolutions = parse_resolution_list(raw)
            .map_err(|message| field_error("query", "resolution", message))?;
    }
    if let Some(raw) = params.exclude_resolution.as_deref() {
        filter.exclude_resolutions = parse_resolution_list(raw)
            .map_err(|message| field_error("query", "exclude_resolution", message))?;
    }
    if let Some(raw) = params.source.as_deref() {
        filter.video_sources = parse_video_source_list(raw)
            .map_err(|message| field_error("query", "source", message))?;
    }
    if let Some(raw) = params.exclude_source.as_deref() {
        filter.exclude_video_sources = parse_video_source_list(raw)
            .map_err(|message| field_error("query", "exclude_source", message))?;
    }
    if let Some(raw) = params.hdr.as_deref() {
        filter.hdr_formats =
            parse_hdr_format_list(raw).map_err(|message| field_error("query", "hdr", message))?;
    }
    if let Some(raw) = params.exclude_hdr.as_deref() {
        filter.exclude_hdr_formats = parse_hdr_format_list(raw)
            .map_err(|message| field_error("query", "exclude_hdr", message))?;
    }
    filter.free_only =
        parse_boolish_query(params.free_only.as_deref(), "free_only")?.unwrap_or(false);
    filter.exclude_hr =
        parse_boolish_query(params.exclude_hr.as_deref(), "exclude_hr")?.unwrap_or(false);
    if let Some(min_seeders) = params.min_seeders {
        let min_seeders = u32::try_from(min_seeders).map_err(|_| {
            field_error(
                "query",
                "min_seeders",
                "min_seeders 必须在 0 到 4294967295 之间",
            )
        })?;
        filter.min_seeders = Some(min_seeders);
    }
    filter.min_size_gb = params.min_size_gb;
    filter.max_size_gb = params.max_size_gb;
    if let Some(raw) = params.include.as_deref() {
        filter.include_keywords =
            parse_keyword_list(raw).map_err(|message| field_error("query", "include", message))?;
    }
    if let Some(raw) = params.exclude.as_deref() {
        filter.exclude_keywords =
            parse_keyword_list(raw).map_err(|message| field_error("query", "exclude", message))?;
    }
    if let Some(raw) = sites {
        filter.site_ids = parse_site_ids(Some(raw))?;
    }
    filter.normalized().map_err(|error| {
        let field = match error.field.as_str() {
            "resolutions" => "resolution",
            "exclude_resolutions" => "exclude_resolution",
            "video_sources" => "source",
            "exclude_video_sources" => "exclude_source",
            "hdr_formats" => "hdr",
            "exclude_hdr_formats" => "exclude_hdr",
            "include_keywords" => "include",
            "exclude_keywords" => "exclude",
            "site_ids" => "sites",
            other => other,
        };
        field_error("query", field, error.message)
    })
}

fn build_sort(params: &SearchViewParams) -> Result<SearchSort, ApiError> {
    let sort_by = match params.sort_by.as_deref() {
        Some(raw) => SearchSortBy::parse(raw).ok_or_else(|| {
            field_error(
                "query",
                "sort_by",
                "sort_by 仅支持 score、seeders、size、pubdate",
            )
        })?,
        None => SearchSortBy::Score,
    };
    let sort_order = match params.sort_order.as_deref() {
        Some(raw) => SortOrder::parse(raw)
            .ok_or_else(|| field_error("query", "sort_order", "sort_order 仅支持 desc、asc"))?,
        None => SortOrder::Desc,
    };
    Ok(SearchSort {
        sort_by,
        sort_order,
    })
}

impl SearchView {
    async fn resolve(
        state: &AppState,
        params: &SearchViewParams,
        sites: Option<&str>,
    ) -> Result<Self, ApiError> {
        let profile = resolve_profile_rules(state, params.profile_id).await?;
        let filter = build_resource_filter(params, sites)?;
        let sort = build_sort(params)?;
        Ok(Self {
            profile,
            filter,
            sort,
        })
    }

    /// 对完整结果集做过滤/重评分/重排（克隆视图，绝不修改缓存原始对象）。
    fn apply(&self, results: &[SearchContext]) -> Vec<SearchContext> {
        filter_and_sort(results, self.profile.as_ref(), &self.filter, self.sort)
    }
}

/// 流式搜索中跨站点累计的视图诊断状态。
#[derive(Debug, Default)]
struct ViewDiagnosticsState {
    /// 截至当前站点已保留的过滤后结果总数。
    cumulative_retained: usize,
    /// 截至当前站点被视图（方案/临时过滤）淘汰的结果总数。
    cumulative_view_rejected: usize,
}

/// 将 `priority_filter` 拒绝计数写为给定累计值（替换已有条目，保持按 code 排序）。
fn set_priority_filter_rejection(diagnostics: &mut SearchDiagnostics, count: usize) {
    if count == 0 {
        return;
    }
    if let Some(existing) = diagnostics
        .rejection_reasons
        .iter_mut()
        .find(|entry| entry.code == "priority_filter")
    {
        existing.count = count;
    } else {
        diagnostics
            .rejection_reasons
            .push(SearchDiagnosticRejection {
                code: "priority_filter".to_owned(),
                count,
            });
        diagnostics
            .rejection_reasons
            .sort_by(|left, right| left.code.cmp(&right.code));
    }
}

/// 应用视图过滤并同步诊断计数。
///
/// - `result` 事件：`retained` 与 `priority_filter` 使用跨站点累计值，使多站点
///   场景下每个中间事件都与引擎的累计 `candidates` 口径一致；
/// - `done` 事件：`retained` 为全局过滤后结果数，`priority_filter` 取累计淘汰数
///   与全局淘汰数的较大值，保证与前面 `result` 事件及全局结果自洽。
fn apply_view_to_event(
    event: SearchStreamEvent,
    view: &SearchView,
    state: &mut ViewDiagnosticsState,
) -> SearchStreamEvent {
    match event {
        SearchStreamEvent::SiteResults {
            site,
            results,
            mut diagnostics,
        } => {
            let before = results.len();
            let results = view.apply(&results);
            let after = results.len();
            let dropped = before.saturating_sub(after);
            state.cumulative_retained = state.cumulative_retained.saturating_add(after);
            state.cumulative_view_rejected = state.cumulative_view_rejected.saturating_add(dropped);
            diagnostics.stage_counts.retained = state.cumulative_retained;
            set_priority_filter_rejection(&mut diagnostics, state.cumulative_view_rejected);
            SearchStreamEvent::SiteResults {
                site,
                results,
                diagnostics,
            }
        }
        SearchStreamEvent::Done {
            search_id,
            results,
            mut diagnostics,
        } => {
            let before = results.len();
            let results = view.apply(&results);
            let after = results.len();
            let dropped = before.saturating_sub(after);
            diagnostics.stage_counts.retained = after;
            let total_rejected = state.cumulative_view_rejected.max(dropped);
            set_priority_filter_rejection(&mut diagnostics, total_rejected);
            SearchStreamEvent::Done {
                search_id,
                results,
                diagnostics,
            }
        }
        other => other,
    }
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
    let view = SearchView::resolve(&state, &view_params!(params), None).await?;
    let outcome = state
        .search
        .search_title(search_query)
        .await
        .map_err(map_search_error)?;
    // 缓存由引擎写入完整候选集；这里只过滤/重排本次响应视图。
    let results = view.apply(&outcome.results);
    state
        .events
        .publish(Event::search_completed("title", results.len()));
    let total = u64::try_from(results.len()).unwrap_or(u64::MAX);
    let mut result = crate::api::validation::paginate(&results, page, page_size);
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
    let view = SearchView::resolve(&state, &view_params!(params), None).await?;
    let outcome = state
        .search
        .search_media(search_query)
        .await
        .map_err(map_search_error)?;
    let results = view.apply(&outcome.results);
    state
        .events
        .publish(Event::search_completed("media", results.len()));
    let total = u64::try_from(results.len()).unwrap_or(u64::MAX);
    let mut result = crate::api::validation::paginate(&results, page, page_size);
    result.total = total;
    Ok(Json(result))
}

/// `GET /api/v1/search/last`
pub(crate) async fn search_last(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<LastSearchParams>, QueryRejection>,
) -> Result<Json<Page<SearchContext>>, ApiError> {
    let Query(params) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(params.page, params.page_size)?;
    let view = SearchView::resolve(&state, &view_params!(params), params.sites.as_deref()).await?;
    let context = state
        .search
        .result_cache()
        .get(auth.user.id)
        .unwrap_or_else(|| Arc::new(SearchLastContext::empty()));
    // 0 次上游请求：在内存缓存完整结果上按方案 + 本次参数重算并 1-based 分页。
    let results = view.apply(&context.results);
    Ok(Json(crate::api::validation::paginate(
        &results, page, page_size,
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
    auth: ResourceCookieAuth,
    query: Result<Query<TitleStreamParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_title_stream_query(&params, auth.user.id)?;
    let view = SearchView::resolve(&state, &view_params!(params), None).await?;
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
        view,
    ))
}

/// `GET /api/v1/search/media/{source}/{id}/stream`
pub(crate) async fn stream_media(
    State(state): State<AppState>,
    auth: ResourceCookieAuth,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<MediaStreamParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Path((source, id)) = path.map_err(|_| path_rejection())?;
    let Query(params) = query.map_err(|_| query_rejection())?;
    let search_query = build_media_stream_query(&source, &id, &params, auth.user.id)?;
    let view = SearchView::resolve(&state, &view_params!(params), None).await?;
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
        view,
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
    view: SearchView,
) -> Response {
    let mut view_state = ViewDiagnosticsState::default();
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
            let event = apply_view_to_event(event, &view, &mut view_state);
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
