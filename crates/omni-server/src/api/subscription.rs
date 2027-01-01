//! 订阅管理 API（`/api/v1/subscriptions/*`，按 `user_id` 隔离，超管全权）。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_core::{MediaType, Page};
use omni_engine::SubscribeError;
use omni_storage::{
    MAX_DOWNLOADED_EPISODES, MAX_EPISODE_NUMBER, MAX_TOTAL_EPISODES, NewSubscription, StorageError,
    SubscriptionPatch, SubscriptionStatus, unix_now,
};
use serde::Deserialize;

use crate::api::validation::{
    EmptyQuery, body_rejection, deserialize_double_option, field_error, normalize_media_source,
    parse_pagination, path_rejection, query_rejection,
};
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::AppState;

const MAX_TITLE_CHARS: usize = 256;
const MAX_MEDIA_ID_BYTES: usize = 128;
const MAX_FILTER_CHARS: usize = 128;
const MAX_SITE_IDS: usize = 200;
const MAX_SAVE_PATH_BYTES: usize = 1_024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubscriptionListQuery {
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    media_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubscriptionCreateRequest {
    title: String,
    media_type: MediaType,
    media_source: String,
    media_id: String,
    #[serde(default)]
    year: Option<i64>,
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    episode_offset: Option<i64>,
    #[serde(default)]
    total_episodes: Option<i64>,
    #[serde(default)]
    quality_filter: Option<String>,
    #[serde(default)]
    resolution_filter: Option<String>,
    #[serde(default)]
    site_ids: Option<Vec<i64>>,
    #[serde(default)]
    downloader_id: Option<i64>,
    #[serde(default)]
    save_path: Option<String>,
    #[serde(default)]
    priority_profile_id: Option<i64>,
    #[serde(default)]
    status: Option<SubscriptionStatus>,
    #[serde(default)]
    check_interval_secs: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubscriptionPatchRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    media_type: Option<MediaType>,
    #[serde(default)]
    media_source: Option<String>,
    #[serde(default)]
    media_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    year: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    season: Option<Option<i64>>,
    #[serde(default)]
    episode_offset: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    total_episodes: Option<Option<i64>>,
    #[serde(default)]
    downloaded_episodes: Option<Vec<u32>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    quality_filter: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    resolution_filter: Option<Option<String>>,
    #[serde(default)]
    site_ids: Option<Vec<i64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    downloader_id: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    save_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    priority_profile_id: Option<Option<i64>>,
    #[serde(default)]
    status: Option<SubscriptionStatus>,
    #[serde(default)]
    check_interval_secs: Option<i64>,
}

fn validate_title(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err(field_error(
            "body",
            "title",
            format!("title 长度须为 1 至 {MAX_TITLE_CHARS} 个字符"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error("body", "title", "title 不能包含控制字符"));
    }
    Ok(trimmed.to_owned())
}

fn validate_media_type(media_type: MediaType) -> Result<MediaType, ApiError> {
    match media_type {
        MediaType::Movie | MediaType::Tv => Ok(media_type),
        _ => Err(field_error(
            "body",
            "media_type",
            "media_type 只能为 movie 或 tv",
        )),
    }
}

fn validate_source(raw: &str) -> Result<String, ApiError> {
    normalize_media_source(raw)
        .map(str::to_owned)
        .ok_or_else(|| field_error("body", "media_source", "media_source 只能为 tmdb 或 douban"))
}

fn validate_media_id(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_MEDIA_ID_BYTES {
        return Err(field_error(
            "body",
            "media_id",
            format!("media_id 长度须为 1 至 {MAX_MEDIA_ID_BYTES} 字节"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error("body", "media_id", "media_id 不能包含控制字符"));
    }
    Ok(trimmed.to_owned())
}

fn validate_year(year: Option<i64>) -> Result<Option<i64>, ApiError> {
    match year {
        None => Ok(None),
        Some(value) if (1888..=2200).contains(&value) => Ok(Some(value)),
        Some(_) => Err(field_error("body", "year", "year 必须在 1888 到 2200 之间")),
    }
}

fn validate_season(media_type: MediaType, season: Option<i64>) -> Result<Option<i64>, ApiError> {
    match (media_type, season) {
        (MediaType::Movie, Some(_)) => {
            Err(field_error("body", "season", "电影订阅不能指定 season"))
        }
        (MediaType::Tv, None) => Err(field_error("body", "season", "剧集订阅必须指定季号")),
        (MediaType::Tv, Some(value)) if !(0..=10_000).contains(&value) => Err(field_error(
            "body",
            "season",
            "season 必须在 0 到 10000 之间",
        )),
        (_, value) => Ok(value),
    }
}

fn validate_total(total: Option<i64>) -> Result<Option<i64>, ApiError> {
    match total {
        None => Ok(None),
        Some(value) if (1..=MAX_TOTAL_EPISODES).contains(&value) => Ok(Some(value)),
        Some(_) => Err(field_error(
            "body",
            "total_episodes",
            format!("total_episodes 必须在 1 到 {MAX_TOTAL_EPISODES} 之间"),
        )),
    }
}

fn validate_filter(raw: Option<&str>, field: &str) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_FILTER_CHARS {
        return Err(field_error(
            "body",
            field,
            format!("{field} 不能超过 {MAX_FILTER_CHARS} 个字符"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error(
            "body",
            field,
            format!("{field} 不能包含控制字符"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_site_ids(site_ids: Option<Vec<i64>>) -> Result<Vec<i64>, ApiError> {
    let site_ids = site_ids.unwrap_or_default();
    if site_ids.len() > MAX_SITE_IDS {
        return Err(field_error(
            "body",
            "site_ids",
            format!("site_ids 不能超过 {MAX_SITE_IDS} 个"),
        ));
    }
    if site_ids.iter().any(|id| *id <= 0) {
        return Err(field_error("body", "site_ids", "site_ids 必须为正整数"));
    }
    Ok(site_ids)
}

fn validate_save_path(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_SAVE_PATH_BYTES {
        return Err(field_error(
            "body",
            "save_path",
            format!("save_path 不能超过 {MAX_SAVE_PATH_BYTES} 字节"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error(
            "body",
            "save_path",
            "save_path 不能包含控制字符",
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_interval(value: i64) -> Result<i64, ApiError> {
    if !(300..=604_800).contains(&value) {
        return Err(field_error(
            "body",
            "check_interval_secs",
            "check_interval_secs 必须在 300 到 604800 之间",
        ));
    }
    Ok(value)
}

fn validate_episodes(episodes: &[u32]) -> Result<Vec<u32>, ApiError> {
    if episodes.len() > MAX_DOWNLOADED_EPISODES {
        return Err(field_error(
            "body",
            "downloaded_episodes",
            format!("downloaded_episodes 不能超过 {MAX_DOWNLOADED_EPISODES} 条"),
        ));
    }
    if episodes
        .iter()
        .any(|episode| *episode == 0 || i64::from(*episode) > MAX_EPISODE_NUMBER)
    {
        return Err(field_error(
            "body",
            "downloaded_episodes",
            format!("downloaded_episodes 集号必须在 1 到 {MAX_EPISODE_NUMBER} 之间"),
        ));
    }
    let mut normalized = episodes.to_vec();
    normalized.sort_unstable();
    normalized.dedup();
    Ok(normalized)
}

fn map_subscribe_error(error: SubscribeError) -> ApiError {
    match error {
        SubscribeError::NotFound(message) => ApiError::not_found(message),
        SubscribeError::Conflict(message) => ApiError::conflict("conflict", message),
        SubscribeError::InvalidInput { field, message } => field_error("body", field, message),
        SubscribeError::Storage(StorageError::InvalidData(message)) => {
            if message.starts_with("priority_profile_id") {
                field_error(
                    "body",
                    "priority_profile_id",
                    "priority_profile_id 不存在或无效",
                )
            } else {
                match message.split_once(": ") {
                    Some((
                        field @ ("season"
                        | "episode_offset"
                        | "downloaded_episodes"
                        | "total_episodes"),
                        reason,
                    )) => field_error("body", field, reason),
                    _ => field_error("body", "request", message),
                }
            }
        }
        SubscribeError::Storage(StorageError::Conflict(message)) => {
            ApiError::conflict("conflict", message)
        }
        SubscribeError::Storage(other) => ApiError::internal(other),
        SubscribeError::Internal(_) => ApiError::internal("subscription error"),
    }
}

/// `GET /api/v1/subscriptions`。
pub(crate) async fn list_subscriptions(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<SubscriptionListQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let status = match query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        Some(raw) => Some(raw.parse::<SubscriptionStatus>().map_err(|_| {
            field_error("query", "status", "status 必须为 active/paused/completed")
        })?),
        None => None,
    };
    let media_type = match query
        .media_type
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "movie" => Some(MediaType::Movie),
            "tv" => Some(MediaType::Tv),
            _ => {
                return Err(field_error(
                    "query",
                    "media_type",
                    "media_type 只能为 movie 或 tv",
                ));
            }
        },
        None => None,
    };
    let (items, total) = state
        .subscription_service
        .list(&auth.user, status, media_type, page, page_size)
        .await
        .map_err(map_subscribe_error)?;
    Ok(Json(Page::new(items, total, page, page_size)).into_response())
}

/// `POST /api/v1/subscriptions`（201）。
///
/// 剧集必须指定季号；总集数按换算后的逻辑集号计数，必须大于正偏移。
pub(crate) async fn create_subscription(
    State(state): State<AppState>,
    auth: AuthUser,
    payload: Result<Json<SubscriptionCreateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let title = validate_title(&request.title)?;
    let media_type = validate_media_type(request.media_type)?;
    let media_source = validate_source(&request.media_source)?;
    let media_id = validate_media_id(&request.media_id)?;
    let year = validate_year(request.year)?;
    let season = validate_season(media_type, request.season)?;
    let total_episodes = validate_total(request.total_episodes)?;
    let quality_filter = validate_filter(request.quality_filter.as_deref(), "quality_filter")?;
    let resolution_filter =
        validate_filter(request.resolution_filter.as_deref(), "resolution_filter")?;
    let site_ids = validate_site_ids(request.site_ids)?;
    let save_path = validate_save_path(request.save_path.as_deref())?;
    if request.priority_profile_id.is_some_and(|id| id <= 0) {
        return Err(field_error(
            "body",
            "priority_profile_id",
            "priority_profile_id 必须为正整数",
        ));
    }
    let status = request.status.unwrap_or(SubscriptionStatus::Active);
    if status == SubscriptionStatus::Completed {
        return Err(field_error(
            "body",
            "status",
            "新建订阅不能直接设为 completed",
        ));
    }
    let check_interval_secs = validate_interval(request.check_interval_secs.unwrap_or(3_600))?;
    if let Some(downloader_id) = request.downloader_id {
        if downloader_id <= 0 {
            return Err(field_error(
                "body",
                "downloader_id",
                "downloader_id 必须为正整数",
            ));
        }
    }
    let created = state
        .subscription_service
        .create(
            &auth.user,
            NewSubscription {
                user_id: auth.user.id,
                title,
                media_type,
                media_source,
                media_id,
                year,
                season,
                episode_offset: request.episode_offset.unwrap_or(0),
                total_episodes,
                downloaded_episodes: Vec::new(),
                quality_filter,
                resolution_filter,
                site_ids,
                downloader_id: request.downloader_id,
                save_path,
                priority_profile_id: request.priority_profile_id,
                status,
                check_interval_secs,
                next_check_at: Some(unix_now()),
            },
        )
        .await
        .map_err(map_subscribe_error)?;
    Ok((StatusCode::CREATED, Json(created)).into_response())
}

/// `GET /api/v1/subscriptions/{id}`。
pub(crate) async fn get_subscription(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<i64>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = state
        .subscription_service
        .get(&auth.user, id)
        .await
        .map_err(map_subscribe_error)?;
    Ok(Json(record).into_response())
}

/// `PATCH /api/v1/subscriptions/{id}`。
///
/// 修改 `episode_offset`、`season`、`media_type`、`media_source` 或 `media_id`
/// 且已有下载历史时，必须同时提交 `downloaded_episodes`（新的一季没下过就提交空列表，
/// 旧记录仍然算数就原样提交，偏移填错了就按新偏移换算），否则返回 422
/// （字段 `downloaded_episodes`）。修改 `season`、`media_type`、`media_source` 或
/// `media_id` 且已有总集数时，还必须同时提交 `total_episodes`（不知道就传 `null`
/// 清空），否则返回 422（字段 `total_episodes`）；两个字段都缺时 `message` 一次说明两者，
/// `details` 只定位 `downloaded_episodes`。
/// 已完结订阅修改季、偏移或媒体身份返回 409（请新建订阅）；修改季、偏移或媒体身份
/// 且未指定 `next_check_at` 时立即进入检查。修改 `episode_offset` 后已有
/// `total_episodes` 不大于偏移时返回 422（字段 `total_episodes`）。
pub(crate) async fn patch_subscription(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<i64>, PathRejection>,
    payload: Result<Json<SubscriptionPatchRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let patch = SubscriptionPatch {
        title: request.title.as_deref().map(validate_title).transpose()?,
        media_type: request.media_type.map(validate_media_type).transpose()?,
        media_source: request
            .media_source
            .as_deref()
            .map(validate_source)
            .transpose()?,
        media_id: request
            .media_id
            .as_deref()
            .map(validate_media_id)
            .transpose()?,
        year: match request.year {
            None => None,
            Some(value) => Some(validate_year(value)?),
        },
        season: match request.season {
            None => None,
            Some(value) => {
                // 媒体类型可能在同一补丁中变更，最终一致性由存储层合并后校验。
                let media_type = request.media_type.unwrap_or(MediaType::Tv);
                Some(validate_season(media_type, value)?)
            }
        },
        episode_offset: request.episode_offset,
        total_episodes: match request.total_episodes {
            None => None,
            Some(value) => Some(validate_total(value)?),
        },
        downloaded_episodes: request
            .downloaded_episodes
            .as_deref()
            .map(validate_episodes)
            .transpose()?,
        quality_filter: match request.quality_filter {
            None => None,
            Some(value) => Some(validate_filter(value.as_deref(), "quality_filter")?),
        },
        resolution_filter: match request.resolution_filter {
            None => None,
            Some(value) => Some(validate_filter(value.as_deref(), "resolution_filter")?),
        },
        site_ids: request
            .site_ids
            .as_deref()
            .map(|ids| validate_site_ids(Some(ids.to_vec())))
            .transpose()?,
        downloader_id: match request.downloader_id {
            None => None,
            Some(Some(value)) if value <= 0 => {
                return Err(field_error(
                    "body",
                    "downloader_id",
                    "downloader_id 必须为正整数",
                ));
            }
            Some(value) => Some(value),
        },
        save_path: match request.save_path {
            None => None,
            Some(value) => Some(validate_save_path(value.as_deref())?),
        },
        priority_profile_id: match request.priority_profile_id {
            None => None,
            Some(Some(value)) if value <= 0 => {
                return Err(field_error(
                    "body",
                    "priority_profile_id",
                    "priority_profile_id 必须为正整数",
                ));
            }
            Some(value) => Some(value),
        },
        status: request.status,
        check_interval_secs: request
            .check_interval_secs
            .map(validate_interval)
            .transpose()?,
        last_checked_at: None,
        next_check_at: None,
        last_error: None,
    };
    let updated = state
        .subscription_service
        .update(&auth.user, id, &patch)
        .await
        .map_err(map_subscribe_error)?;
    Ok(Json(updated).into_response())
}

/// `DELETE /api/v1/subscriptions/{id}`（204）。
pub(crate) async fn delete_subscription(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    state
        .subscription_service
        .delete(&auth.user, id)
        .await
        .map_err(map_subscribe_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/subscriptions/{id}/pause`（204）。
pub(crate) async fn pause_subscription(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    state
        .subscription_service
        .pause(&auth.user, id)
        .await
        .map_err(map_subscribe_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/subscriptions/{id}/resume`（204）。
pub(crate) async fn resume_subscription(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    state
        .subscription_service
        .resume(&auth.user, id)
        .await
        .map_err(map_subscribe_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/subscriptions/{id}/check`：立即检查并返回结果。
pub(crate) async fn check_subscription(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let result = state
        .subscription_service
        .check_subscription(&auth.user, id)
        .await
        .map_err(map_subscribe_error)?;
    Ok(Json(result).into_response())
}

#[cfg(test)]
mod tests {
    use omni_core::MediaType;
    use omni_engine::SubscribeError;
    use omni_storage::StorageError;

    use super::{map_subscribe_error, validate_season};

    #[test]
    fn tv_subscription_requires_season() {
        let error = validate_season(MediaType::Tv, None).expect_err("tv must specify season");
        let debug = format!("{error:?}");
        assert!(debug.contains("剧集订阅必须指定季号"), "{debug}");
        assert!(validate_season(MediaType::Tv, Some(0)).is_ok());
        assert!(validate_season(MediaType::Movie, Some(1)).is_err());
    }

    #[test]
    fn storage_field_errors_keep_their_field() {
        for field in [
            "season",
            "episode_offset",
            "downloaded_episodes",
            "total_episodes",
        ] {
            let error = map_subscribe_error(SubscribeError::Storage(StorageError::InvalidData(
                format!("{field}: 原因"),
            )));
            let debug = format!("{error:?}");
            assert!(
                debug.contains(&format!("location: [\"body\", \"{field}\"]")),
                "{debug}"
            );
        }
    }
}
