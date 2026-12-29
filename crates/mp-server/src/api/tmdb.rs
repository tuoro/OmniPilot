use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use mp_clients::{EpisodeInfo, SeasonInfo};
use mp_core::ApiResponse;
use serde::Deserialize;
use serde_json::json;

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::AppState;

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
}

/// `GET /api/v1/tmdb/seasons/{tmdbid}`
pub(crate) async fn seasons(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<u64>, PathRejection>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Vec<SeasonInfo>>>, ApiError> {
    let Path(tmdb_id) = path.map_err(|_| path_rejection())?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    let page = query.page.unwrap_or(1).max(1);
    let count = query.count.unwrap_or(50).clamp(1, 200);
    if !state.scraper.has_tmdb() {
        return Ok(Json(ApiResponse::ok(Vec::new())));
    }
    let mut seasons = state.scraper.tmdb_seasons(tmdb_id).await.map_err(|error| {
        eprintln!("tmdb seasons failed: {error}");
        ApiError::upstream("TMDB 季列表获取失败")
    })?;
    let start = (page.saturating_sub(1) as usize).saturating_mul(count as usize);
    seasons = seasons
        .into_iter()
        .skip(start)
        .take(count as usize)
        .collect();
    Ok(Json(ApiResponse::ok(seasons)))
}

/// `GET /api/v1/tmdb/{tmdbid}/{season}`
pub(crate) async fn season_episodes(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<(u64, u32)>, PathRejection>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Vec<EpisodeInfo>>>, ApiError> {
    let Path((tmdb_id, season)) = path.map_err(|_| path_rejection())?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    let page = query.page.unwrap_or(1).max(1);
    let count = query.count.unwrap_or(50).clamp(1, 200);
    if !state.scraper.has_tmdb() {
        return Ok(Json(ApiResponse::ok(Vec::new())));
    }
    let mut episodes = state
        .scraper
        .tmdb_season_episodes(tmdb_id, season)
        .await
        .map_err(|error| {
            eprintln!("tmdb season episodes failed: {error}");
            ApiError::upstream("TMDB 分集列表获取失败")
        })?;
    let start = (page.saturating_sub(1) as usize).saturating_mul(count as usize);
    episodes = episodes
        .into_iter()
        .skip(start)
        .take(count as usize)
        .collect();
    Ok(Json(ApiResponse::ok(episodes)))
}
