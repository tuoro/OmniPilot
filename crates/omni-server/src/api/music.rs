//! 音乐库 API（`/api/v1/music/*`）：搜索/发行版/扫描/标签/整理。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use omni_music::{
    MusicError, MusicSearchKind, MusicTagPatch, OrganizeMode, OrganizeRequest,
    sanitize_audio_filename,
};
use serde::Deserialize;

use crate::api::validation::{
    EmptyQuery, body_rejection, field_error, path_rejection, query_rejection,
};
use crate::auth::{AuthUser, Superuser};
use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MusicSearchQuery {
    #[serde(default, alias = "query")]
    q: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MusicScanRequest {
    path: String,
    #[serde(default)]
    max_files: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MusicTagRequest {
    path: String,
    #[serde(default)]
    tags: Option<MusicTagPatch>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    album_artist: Option<String>,
    #[serde(default)]
    track: Option<u32>,
    #[serde(default)]
    disc: Option<u32>,
    #[serde(default)]
    year: Option<u16>,
    #[serde(default)]
    genre: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MusicOrganizeRequest {
    source: String,
    target_dir: String,
    mode: OrganizeMode,
    #[serde(default)]
    filename: Option<String>,
}

pub(crate) fn map_music_error(error: MusicError) -> ApiError {
    match error {
        MusicError::Busy => ApiError::rate_limited("音乐文件 I/O 繁忙，请稍后重试", Some(1)),
        MusicError::RateLimited(message) => ApiError::rate_limited(&message, Some(1)),
        MusicError::InvalidInput(message) => field_error("body", "input", message),
        MusicError::InvalidPath(message) => field_error("body", "path", message),
        MusicError::InvalidExtension => field_error("body", "path", "不支持的音频扩展名"),
        MusicError::NotFound(message) => ApiError::not_found(message),
        MusicError::Conflict(message) => ApiError::conflict("music_conflict", message),
        MusicError::Scrape(message) => {
            ApiError::new(StatusCode::BAD_GATEWAY, "music_upstream_error", message)
        }
        MusicError::Io(message) | MusicError::Tag(message) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "music_error", message)
        }
    }
}

fn validate_path_text(field: &str, raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return Err(field_error("body", field, "路径长度不合法"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error("body", field, "路径不能包含控制字符"));
    }
    Ok(trimmed.to_owned())
}

/// `GET /api/v1/music/search`（登录用户）。
pub(crate) async fn search_music(
    State(state): State<AppState>,
    _auth: AuthUser,
    query: Result<Query<MusicSearchQuery>, QueryRejection>,
) -> Result<Json<omni_music::MusicSearchResponse>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let raw = query.q.as_deref().unwrap_or("");
    let kind = match query.kind.as_deref() {
        Some(raw) => raw
            .parse::<MusicSearchKind>()
            .map_err(|error| field_error("query", "kind", error.to_string()))?,
        None => MusicSearchKind::Recording,
    };
    let limit = query.limit.unwrap_or(20).clamp(1, 50);
    let response = state
        .music
        .search_musicbrainz(raw, kind, limit)
        .await
        .map_err(map_music_error)?;
    Ok(Json(response))
}

/// `GET /api/v1/music/releases/{mbid}`（登录用户）。
pub(crate) async fn get_release(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<omni_music::MusicRelease>, ApiError> {
    let Path(mbid) = path.map_err(|_| path_rejection())?;
    let release = state
        .music
        .musicbrainz_release(&mbid)
        .await
        .map_err(map_music_error)?;
    Ok(Json(release))
}

/// `POST /api/v1/music/scan`（超管）。
pub(crate) async fn scan_music(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<MusicScanRequest>, JsonRejection>,
) -> Result<Json<omni_music::ScanResult>, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let path = validate_path_text("path", &request.path)?;
    let max_files = request.max_files.unwrap_or(omni_music::MAX_SCAN_FILES);
    if max_files == 0 || max_files > omni_music::MAX_SCAN_FILES {
        return Err(field_error(
            "body",
            "max_files",
            format!("max_files 须在 1..={} 之间", omni_music::MAX_SCAN_FILES),
        ));
    }
    let result = state
        .music
        .scan(std::path::Path::new(&path), max_files)
        .await
        .map_err(map_music_error)?;
    Ok(Json(result))
}

/// `POST /api/v1/music/tag`（超管）。
pub(crate) async fn tag_music(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<MusicTagRequest>, JsonRejection>,
) -> Result<Json<omni_music::MusicTag>, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let path = validate_path_text("path", &request.path)?;
    let mut patch = request.tags.unwrap_or_default();
    if let Some(value) = request.title {
        patch.title = Some(value);
    }
    if let Some(value) = request.artist {
        patch.artist = Some(value);
    }
    if let Some(value) = request.album {
        patch.album = Some(value);
    }
    if let Some(value) = request.album_artist {
        patch.album_artist = Some(value);
    }
    if let Some(value) = request.track {
        patch.track = Some(value);
    }
    if let Some(value) = request.disc {
        patch.disc = Some(value);
    }
    if let Some(value) = request.year {
        patch.year = Some(value);
    }
    if let Some(value) = request.genre {
        patch.genre = Some(value);
    }
    let tag = state
        .music
        .write_tags(std::path::Path::new(&path), &patch)
        .await
        .map_err(map_music_error)?;
    Ok(Json(tag))
}

/// `POST /api/v1/music/organize`（超管）。
pub(crate) async fn organize_music(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<MusicOrganizeRequest>, JsonRejection>,
) -> Result<Json<omni_music::OrganizeResult>, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let source = validate_path_text("source", &request.source)?;
    let target_dir = validate_path_text("target_dir", &request.target_dir)?;
    let source_path = std::path::Path::new(&source);
    let extension = source_path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    if let Some(filename) = request.filename.as_deref() {
        sanitize_audio_filename(filename, extension).map_err(map_music_error)?;
    }
    let request = OrganizeRequest {
        source: source_path.to_path_buf(),
        target_dir: std::path::PathBuf::from(target_dir),
        mode: request.mode,
        filename: request.filename,
    };
    let result = state
        .music
        .organize(&request)
        .await
        .map_err(map_music_error)?;
    Ok(Json(result))
}
