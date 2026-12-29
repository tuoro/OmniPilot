use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use omni_clients::{EpisodeInfo, SeasonInfo};
use omni_core::Page;

use crate::api::media::map_client_error;
use crate::api::validation::{
    EmptyQuery, PageQuery, field_error, paginate, parse_pagination, path_rejection, query_rejection,
};
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::AppState;

/// `GET /api/v1/media/tmdb/{id}/seasons`
pub(crate) async fn seasons(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page<SeasonInfo>>, ApiError> {
    let Path(raw_id) = path.map_err(|_| path_rejection())?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let tmdb_id = raw_id
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| field_error("path", "id", "TMDB ID 必须为正整数"))?;
    let seasons = state
        .scraper
        .tmdb_seasons(tmdb_id)
        .await
        .map_err(map_client_error)?;
    Ok(Json(paginate(&seasons, page, page_size)))
}

/// `GET /api/v1/media/tmdb/{id}/seasons/{season}`：返回合并后的季详情（含分集）。
pub(crate) async fn season_detail(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<(String, String)>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<SeasonInfo>, ApiError> {
    let Path((raw_id, raw_season)) = path.map_err(|_| path_rejection())?;
    let tmdb_id = raw_id
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| field_error("path", "id", "TMDB ID 必须为正整数"))?;
    let season = raw_season
        .trim()
        .parse::<u32>()
        .map_err(|_| field_error("path", "season", "季号必须为非负整数"))?;
    let mut seasons = state
        .scraper
        .tmdb_seasons(tmdb_id)
        .await
        .map_err(map_client_error)?;
    let mut detail = seasons
        .iter_mut()
        .find(|item| item.season_number == season)
        .cloned()
        .unwrap_or_else(|| SeasonInfo {
            season_number: season,
            ..SeasonInfo::default()
        });
    let episodes: Vec<EpisodeInfo> = state
        .scraper
        .tmdb_season_episodes(tmdb_id, season)
        .await
        .map_err(map_client_error)?;
    detail.episode_count = Some(u32::try_from(episodes.len()).unwrap_or(u32::MAX));
    detail.episodes = episodes;
    Ok(Json(detail))
}
