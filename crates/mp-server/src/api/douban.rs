use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use mp_clients::MediaInfo;
use mp_core::ApiResponse;
use serde::Deserialize;
use serde_json::json;

use crate::api::media::{log_client_error, map_client_error, parse_type_name, validation};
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
pub(crate) struct DoubanDetailQuery {
    #[serde(default)]
    type_name: Option<String>,
}

/// `GET /api/v1/douban/{doubanid}`
pub(crate) async fn detail(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<DoubanDetailQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<MediaInfo>>, ApiError> {
    let Path(douban_id) = path.map_err(|_| path_rejection())?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    let type_name = parse_type_name(query.type_name.as_deref())?;
    let id = douban_id.trim();
    if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(validation("path", "doubanid", "douban ID 必须为数字"));
    }
    state
        .scraper
        .douban_detail(id, type_name)
        .await
        .map(|info| Json(ApiResponse::ok(info)))
        .map_err(|error| {
            log_client_error("douban detail failed", &error);
            map_client_error(error)
        })
}
