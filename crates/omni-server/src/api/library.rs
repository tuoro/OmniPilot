//! 媒体库管理 API（`/api/v1/library/*`，全程超级管理员权限）。
//!
//! 提供根目录 CRUD、存量目录扫描触发与条目片头/片尾标记槽位写入。
//! Emby 协议端点由 [`crate::build_emby_app`] 单独挂载，不在本模块路由下。

use std::path::Component;

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_emby::{EmbyError, normalize_strm_allowed_hosts};
use omni_storage::{
    LibraryItemFilter, LibraryRoot, LibraryRootKind, LibraryRootPatch, NewLibraryRoot, StorageError,
};
use serde::Deserialize;

use crate::api::validation::{
    body_rejection, deserialize_double_option, field_error, path_rejection,
};
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

/// 根目录名称最大字符数。
const MAX_NAME_CHARS: usize = 128;
/// 根目录路径最大字节数。
const MAX_PATH_BYTES: usize = 4096;
/// `.strm` 主机白名单最大条目数。
const MAX_STRM_HOSTS: usize = 64;

/// `POST /api/v1/library/roots` 请求体。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LibraryRootCreateRequest {
    name: String,
    kind: LibraryRootKind,
    path: String,
    #[serde(default)]
    strm_enabled: Option<bool>,
    #[serde(default)]
    strm_allowed_hosts: Option<Vec<String>>,
    #[serde(default)]
    enabled: Option<bool>,
}

/// `PATCH /api/v1/library/roots/{id}` 请求体；缺省字段保持原值。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LibraryRootPatchRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    kind: Option<LibraryRootKind>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    strm_enabled: Option<bool>,
    #[serde(default)]
    strm_allowed_hosts: Option<Vec<String>>,
    #[serde(default)]
    enabled: Option<bool>,
}

/// `PATCH /api/v1/library/items/{id}/markers` 请求体。
///
/// 每个槽位三态：缺省（`None`）保持原值，`null`（`Some(None)`）清空，
/// 数值（`Some(Some(v))`）写入。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MarkersPatchRequest {
    #[serde(default, deserialize_with = "deserialize_double_option")]
    intro_start_ms: Option<Option<u64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    intro_end_ms: Option<Option<u64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    credits_start_ms: Option<Option<u64>>,
}

fn validate_name(raw: &str) -> Result<String, ApiError> {
    if raw.chars().any(char::is_control) {
        return Err(field_error("body", "name", "name 不能包含控制字符"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(field_error(
            "body",
            "name",
            format!("name 长度须为 1 至 {MAX_NAME_CHARS} 个字符"),
        ));
    }
    Ok(trimmed.to_owned())
}

/// 校验根目录路径：绝对路径、无 `..`、非 UNC/设备路径，必须存在且为目录；
/// 返回 `std::fs::canonicalize` 归一后的路径字符串。
fn validate_library_path(raw: &str) -> Result<String, ApiError> {
    if raw.chars().any(char::is_control) {
        return Err(field_error("body", "path", "path 不能包含控制字符"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(field_error("body", "path", "path 不能为空"));
    }
    if trimmed.len() > MAX_PATH_BYTES {
        return Err(field_error(
            "body",
            "path",
            format!("path 长度不能超过 {MAX_PATH_BYTES} 字节"),
        ));
    }
    let path = std::path::Path::new(trimmed);
    if is_unc_or_device_path(path) {
        return Err(field_error("body", "path", "path 不能是 UNC 或设备路径"));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(field_error("body", "path", "path 不能包含上级目录（..）"));
    }
    if !path.is_absolute() {
        return Err(field_error("body", "path", "path 必须为绝对路径"));
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|_| field_error("body", "path", "path 不存在或无法访问"))?;
    if !canonical.is_dir() {
        return Err(field_error("body", "path", "path 必须为目录"));
    }
    let canonical = canonical
        .to_str()
        .ok_or_else(|| field_error("body", "path", "path 不是有效的 UTF-8 路径"))?
        .to_owned();
    if canonical.len() > MAX_PATH_BYTES {
        return Err(field_error(
            "body",
            "path",
            format!("path 长度不能超过 {MAX_PATH_BYTES} 字节"),
        ));
    }
    Ok(canonical)
}

/// 组件级 UNC/设备路径判断：Windows 上放行 `Prefix::VerbatimDisk`（`\\?\C:\...`），
/// 仅拒绝 `UNC`、`VerbatimUNC`、`DeviceNS` 及非 VerbatimDisk 的 `\\`/`//` 原始前缀。
fn is_unc_or_device_path(path: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            match prefix.kind() {
                Prefix::VerbatimDisk(_) => return false,
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..) => return true,
                _ => {}
            }
        }
    }
    let raw = path.as_os_str().as_encoded_bytes();
    raw.starts_with(b"\\\\") || raw.starts_with(b"//")
}

/// 校验并归一化 `.strm` 主机白名单：与 `omni-emby` 的校验层共用同一套解析函数。
fn validate_strm_allowed_hosts(hosts: Vec<String>) -> Result<Vec<String>, ApiError> {
    // 在归一化之前先限制原始条目数，避免海量重复/畸形输入在解析阶段放大开销。
    if hosts.len() > MAX_STRM_HOSTS {
        return Err(field_error(
            "body",
            "strm_allowed_hosts",
            format!("strm_allowed_hosts 最多包含 {MAX_STRM_HOSTS} 项"),
        ));
    }
    normalize_strm_allowed_hosts(&hosts).map_err(|_| {
        field_error(
            "body",
            "strm_allowed_hosts",
            "主机名格式不合法：支持域名、IPv4、IPv6（如 ::1、[::1]:8080）及可选端口，或 \"*\"",
        )
    })
}

/// `.strm` 启用时白名单不得为空（fail-closed），必须显式配置主机或 `"*"`。
fn ensure_strm_whitelist_configured(strm_enabled: bool, hosts: &[String]) -> Result<(), ApiError> {
    if strm_enabled && hosts.is_empty() {
        return Err(field_error(
            "body",
            "strm_allowed_hosts",
            "启用 .strm 时必须配置允许主机，或显式配置 \"*\" 放行任意主机",
        ));
    }
    Ok(())
}

fn map_library_error(error: StorageError) -> ApiError {
    match error {
        StorageError::Conflict(message) => ApiError::conflict("library_root_conflict", message),
        StorageError::NotFound(message) => ApiError::not_found(message),
        other => ApiError::internal(other),
    }
}

fn map_emby_error(error: EmbyError) -> ApiError {
    match error {
        EmbyError::Busy => ApiError::rate_limited("媒体库扫描正忙，请稍后再试", Some(1)),
        EmbyError::ScanInProgress => {
            ApiError::conflict("library_scan_in_progress", "该根目录的扫描已在进行中")
        }
        other => ApiError::internal(other),
    }
}

/// `GET /api/v1/library/roots`（超管）：列出全部根目录。
pub(crate) async fn list_roots(
    State(state): State<AppState>,
    _admin: Superuser,
) -> Result<Json<Vec<LibraryRoot>>, ApiError> {
    let roots = state
        .library
        .list_roots()
        .await
        .map_err(map_library_error)?;
    Ok(Json(roots))
}

/// `POST /api/v1/library/roots`（超管，201）：创建根目录。
pub(crate) async fn create_root(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<LibraryRootCreateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = validate_name(&request.name)?;
    let path = validate_library_path(&request.path)?;
    let strm_allowed_hosts =
        validate_strm_allowed_hosts(request.strm_allowed_hosts.unwrap_or_default())?;
    let strm_enabled = request.strm_enabled.unwrap_or(false);
    if request.kind == LibraryRootKind::Audiobooks && strm_enabled {
        return Err(field_error(
            "body",
            "strm_enabled",
            "有声书根目录不支持 .strm",
        ));
    }
    ensure_strm_whitelist_configured(strm_enabled, &strm_allowed_hosts)?;
    let created = state
        .library
        .create_root(&NewLibraryRoot {
            name,
            kind: request.kind,
            path,
            strm_enabled,
            strm_allowed_hosts,
            enabled: request.enabled.unwrap_or(true),
        })
        .await
        .map_err(map_library_error)?;
    Ok((StatusCode::CREATED, Json(created)).into_response())
}

/// `PATCH /api/v1/library/roots/{id}`（超管）：部分更新根目录。
pub(crate) async fn patch_root(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    payload: Result<Json<LibraryRootPatchRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let existing = state
        .library
        .get_root(id)
        .await
        .map_err(map_library_error)?
        .ok_or_else(|| ApiError::not_found("媒体库根目录不存在"))?;
    let patch_hosts = request
        .strm_allowed_hosts
        .map(validate_strm_allowed_hosts)
        .transpose()?;
    let effective_enabled = request.strm_enabled.unwrap_or(existing.strm_enabled);
    let effective_kind = request.kind.unwrap_or(existing.kind);
    if effective_kind == LibraryRootKind::Audiobooks && effective_enabled {
        return Err(field_error(
            "body",
            "strm_enabled",
            "有声书根目录不支持 .strm",
        ));
    }
    let effective_hosts = patch_hosts
        .clone()
        .unwrap_or_else(|| existing.strm_allowed_hosts.clone());
    ensure_strm_whitelist_configured(effective_enabled, &effective_hosts)?;
    let patch = LibraryRootPatch {
        name: request.name.as_deref().map(validate_name).transpose()?,
        kind: request.kind,
        path: request
            .path
            .as_deref()
            .map(validate_library_path)
            .transpose()?,
        strm_enabled: request.strm_enabled,
        strm_allowed_hosts: patch_hosts,
        enabled: request.enabled,
    };
    let updated = state
        .library
        .update_root(id, &patch)
        .await
        .map_err(map_library_error)?;
    Ok(Json(updated).into_response())
}

/// `DELETE /api/v1/library/roots/{id}`（超管，204）。
///
/// 先列出该根下全部条目 ID，删除根（级联删除条目）后逐个 best-effort 清理
/// `{data_dir}/media/{artwork,subtitles}/{item_id}/` 托管目录；清理失败只记录日志，
/// 不影响删除成功响应。
pub(crate) async fn delete_root(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let items = state
        .library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![id]),
            include_missing: true,
            ..LibraryItemFilter::default()
        })
        .await
        .map_err(map_library_error)?;
    let deleted = state
        .library
        .delete_root(id)
        .await
        .map_err(map_library_error)?;
    if !deleted {
        return Err(ApiError::not_found("媒体库根目录不存在"));
    }
    let managed_media_dir = state.managed_media_dir.clone();
    let item_ids: Vec<i64> = items.into_iter().map(|item| item.id).collect();
    let cleanup = tokio::task::spawn_blocking(move || {
        for item_id in item_ids {
            if let Err(error) = omni_emby::remove_managed_item_dirs(&managed_media_dir, item_id) {
                tracing::error!(
                    "清理已删除媒体库根目录 {id} 的条目 {item_id} 托管目录失败: {error}"
                );
            }
        }
    })
    .await;
    if let Err(error) = cleanup {
        tracing::error!("托管目录清理任务失败（根目录 {id}）: {error}");
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/library/roots/{id}/scan`（超管）：扫描根目录并返回统计。
pub(crate) async fn scan_root(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let root = state
        .library
        .get_root(id)
        .await
        .map_err(map_library_error)?
        .ok_or_else(|| ApiError::not_found("媒体库根目录不存在"))?;
    let stats = omni_engine::scan_library_root_with_downloaders(
        &state.http,
        &state.downloaders,
        &state.library,
        &root,
        Some(&state.managed_media_dir),
    )
    .await
    .map_err(map_emby_error)?;
    Ok(Json(stats).into_response())
}

/// `PATCH /api/v1/library/items/{id}/markers`（超管）：三态写入片头/片尾标记槽位。
pub(crate) async fn patch_markers(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    payload: Result<Json<MarkersPatchRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let item = state
        .library
        .get_item(id)
        .await
        .map_err(map_library_error)?
        .ok_or_else(|| ApiError::not_found("媒体库条目不存在"))?;
    let mut merged = item.markers;
    if let Some(value) = request.intro_start_ms {
        merged.intro_start_ms = value;
    }
    if let Some(value) = request.intro_end_ms {
        merged.intro_end_ms = value;
    }
    if let Some(value) = request.credits_start_ms {
        merged.credits_start_ms = value;
    }
    if let (Some(start), Some(end)) = (merged.intro_start_ms, merged.intro_end_ms) {
        if start > end {
            return Err(field_error(
                "body",
                "intro_start_ms",
                "intro_start_ms 不能大于 intro_end_ms",
            ));
        }
    }
    let updated = state
        .library
        .update_markers(id, &merged)
        .await
        .map_err(map_library_error)?
        .ok_or_else(|| ApiError::not_found("媒体库条目不存在"))?;
    Ok(Json(serde_json::json!({ "id": updated.id, "markers": updated.markers })).into_response())
}

/// `PATCH /api/v1/library/items/{id}/identify` 请求体。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdentifyItemRequest {
    media_type: omni_core::MediaType,
    tmdb_id: i64,
    #[serde(default)]
    season_number: Option<i64>,
    #[serde(default)]
    episode_number: Option<i64>,
    #[serde(default = "default_identify_true")]
    download_artwork: bool,
    #[serde(default = "default_identify_true")]
    lock: bool,
}

fn default_identify_true() -> bool {
    true
}

/// `PATCH /api/v1/library/items/{id}/identify`（超管）：手动识别纠偏并锁定。
pub(crate) async fn identify_item(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    payload: Result<Json<IdentifyItemRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    // 手动识别纠偏：清空负缓存，保证立刻重新查询上游元数据。
    state.scraper.clear_negative_cache();
    if !matches!(
        request.media_type,
        omni_core::MediaType::Movie | omni_core::MediaType::Tv
    ) {
        return Err(field_error(
            "body",
            "media_type",
            "media_type 仅支持 movie 或 tv",
        ));
    }
    if request.tmdb_id <= 0 {
        return Err(field_error("body", "tmdb_id", "tmdb_id 必须为正整数"));
    }
    if request.season_number.is_some_and(|value| value < 0) {
        return Err(field_error(
            "body",
            "season_number",
            "season_number 必须为非负整数",
        ));
    }
    if request.episode_number.is_some_and(|value| value < 0) {
        return Err(field_error(
            "body",
            "episode_number",
            "episode_number 必须为非负整数",
        ));
    }
    // TV 识别必须得到明确的季/集号：请求缺省时沿用条目已有编号（对所有现有条目类型统一生效），
    // 二者都没有则拒绝，绝不让引擎用 `unwrap_or(0)` 静默生成 S00E00。Movie 分支不需要这两个字段。
    let mut season_number = request.season_number;
    let mut episode_number = request.episode_number;
    if request.media_type == omni_core::MediaType::Tv {
        let existing = state
            .library
            .get_item(id)
            .await
            .map_err(map_library_error)?
            .ok_or_else(|| ApiError::not_found("媒体库条目不存在"))?;
        season_number = season_number.or(existing.season_number);
        episode_number = episode_number.or(existing.episode_number);
        if season_number.is_none() {
            return Err(field_error(
                "body",
                "season_number",
                "TV 手动识别必须提供 season_number，或条目已有季号",
            ));
        }
        if episode_number.is_none() {
            return Err(field_error(
                "body",
                "episode_number",
                "TV 手动识别必须提供 episode_number，或条目已有集号",
            ));
        }
    }
    let updated = state
        .scrape
        .identify_item(
            id,
            omni_engine::IdentifyRequest {
                media_type: request.media_type,
                tmdb_id: request.tmdb_id,
                season_number,
                episode_number,
                download_artwork: request.download_artwork,
                lock: request.lock,
            },
        )
        .await
        .map_err(crate::api::scrape::map_scrape_error)?;
    Ok(Json(serde_json::json!({
        "id": updated.id,
        "root_id": updated.root_id,
        "parent_id": updated.parent_id,
        "item_type": updated.item_type,
        "title": updated.title,
        "original_title": updated.original_title,
        "overview": updated.overview,
        "year": updated.year,
        "premiere_date": updated.premiere_date,
        "season_number": updated.season_number,
        "episode_number": updated.episode_number,
        "tmdb_id": updated.tmdb_id,
        "imdb_id": updated.imdb_id,
        "metadata_locked": updated.metadata_locked,
        "has_poster": updated.poster_path.is_some(),
        "has_backdrop": updated.backdrop_path.is_some(),
        "updated_at": updated.updated_at,
    }))
    .into_response())
}
