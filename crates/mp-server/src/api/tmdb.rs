use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use mp_clients::EpisodeInfo;
use mp_core::ApiResponse;
use serde::Deserialize;
use serde_json::json;

use crate::api::media::{attach_page_headers, log_client_error, map_client_error, validation};
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::AppState;

const DEFAULT_PAGE: u32 = 1;
const DEFAULT_COUNT: u32 = 50;
const MAX_COUNT: u32 = 200;

fn path_rejection() -> ApiError {
    ApiError::validation(vec![json!("path")], "请求参数不正确", "value_error")
}

fn query_rejection() -> ApiError {
    ApiError::validation(vec![json!("query")], "请求参数不正确", "value_error")
}

#[derive(Debug, Deserialize)]
pub(crate) struct PageQuery {
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    count: Option<u32>,
    /// TMDB episode group 过滤；Phase 2 尚未实现，非空时明确返回 501。
    #[serde(default)]
    episode_group: Option<String>,
}

/// `episode_group` 是上游契约字段，但 Phase 2 尚未实现 `/tv/episode_group/{id}`
/// 聚合语义；非空时必须明确拒绝，不能静默忽略后返回普通季/集列表。
fn reject_episode_group(query: &PageQuery) -> Result<(), ApiError> {
    if query
        .episode_group
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return Err(ApiError::not_implemented(
            "episode_group 暂未实现（Phase 2 不支持 episode group 聚合）",
        ));
    }
    Ok(())
}

type PageMeta = (u64, u32, u32);

/// Upstream-compatible optional pagination: if both `page` and `count` are omitted,
/// return the complete list without truncation or pagination headers. If either is
/// present, slice with defaults `page=1`, `count=50` and attach all pagination headers.
fn paginate<T>(items: Vec<T>, query: &PageQuery) -> Result<(Vec<T>, Option<PageMeta>), ApiError> {
    if query.page.is_none() && query.count.is_none() {
        return Ok((items, None));
    }
    let page = query.page.unwrap_or(DEFAULT_PAGE);
    if page == 0 {
        return Err(validation("query", "page", "page 必须大于等于 1"));
    }
    let count = query.count.unwrap_or(DEFAULT_COUNT);
    if !(1..=MAX_COUNT).contains(&count) {
        return Err(validation("query", "count", "count 必须在 1 至 200 之间"));
    }
    let total = items.len() as u64;
    let start = (page.saturating_sub(1) as usize).saturating_mul(count as usize);
    let sliced = items.into_iter().skip(start).take(count as usize).collect();
    Ok((sliced, Some((total, page, count))))
}

fn paged_response<T: serde::Serialize>(
    items: Vec<T>,
    query: &PageQuery,
) -> Result<Response, ApiError> {
    let (items, pagination) = paginate(items, query)?;
    let result_count = items.len();
    let mut response = Json(ApiResponse::ok(items)).into_response();
    if let Some((total, page, count)) = pagination {
        attach_page_headers(&mut response, total, result_count, page, count)?;
    }
    Ok(response)
}

/// `GET /api/v1/tmdb/seasons/{tmdbid}`
pub(crate) async fn seasons(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<u64>, PathRejection>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Path(tmdb_id) = path.map_err(|_| path_rejection())?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    reject_episode_group(&query)?;
    // Validate pagination before touching the upstream provider.
    let _ = paginate(Vec::<()>::new(), &query)?;
    let seasons = state.scraper.tmdb_seasons(tmdb_id).await.map_err(|error| {
        log_client_error("tmdb seasons failed", &error);
        map_client_error(error)
    })?;
    paged_response(seasons, &query)
}

/// `GET /api/v1/tmdb/{tmdbid}/{season}`
pub(crate) async fn season_episodes(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<(u64, u32)>, PathRejection>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Path((tmdb_id, season)) = path.map_err(|_| path_rejection())?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    reject_episode_group(&query)?;
    let _ = paginate(Vec::<()>::new(), &query)?;
    let episodes: Vec<EpisodeInfo> = state
        .scraper
        .tmdb_season_episodes(tmdb_id, season)
        .await
        .map_err(|error| {
            log_client_error("tmdb season episodes failed", &error);
            map_client_error(error)
        })?;
    paged_response(episodes, &query)
}

#[cfg(test)]
mod tests {
    use super::{PageQuery, paginate};

    #[test]
    fn pagination_is_optional_and_validated() {
        let items: Vec<u32> = (1..=5).collect();
        let (all, meta) = paginate(
            items.clone(),
            &PageQuery {
                page: None,
                count: None,
                episode_group: None,
            },
        )
        .expect("full list");
        assert_eq!(all.len(), 5);
        assert!(meta.is_none());

        let (page, meta) = paginate(
            items.clone(),
            &PageQuery {
                page: Some(2),
                count: Some(2),
                episode_group: None,
            },
        )
        .expect("sliced list");
        assert_eq!(page, vec![3, 4]);
        assert_eq!(meta, Some((5, 2, 2)));

        let (default_count, meta) = paginate(
            items.clone(),
            &PageQuery {
                page: None,
                count: Some(3),
                episode_group: None,
            },
        )
        .expect("default page");
        assert_eq!(default_count, vec![1, 2, 3]);
        assert_eq!(meta, Some((5, 1, 3)));

        assert!(
            paginate(
                items.clone(),
                &PageQuery {
                    page: Some(0),
                    count: None,
                    episode_group: None,
                }
            )
            .is_err()
        );
        assert!(
            paginate(
                items.clone(),
                &PageQuery {
                    page: None,
                    count: Some(0),
                    episode_group: None,
                }
            )
            .is_err()
        );
        assert!(
            paginate(
                items,
                &PageQuery {
                    page: None,
                    count: Some(201),
                    episode_group: None,
                }
            )
            .is_err()
        );
    }
}
