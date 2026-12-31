//! 托管外挂字幕 CRUD API（`/api/v1/library/items/{id}/subtitles`，全程超级管理员权限）。
//!
//! 物理文件存放于 `{data_dir}/media/subtitles/{item_id}/{uuid}.{ext}`，数据库记录
//! 存于 `library_subtitles`。所有响应均不暴露宿主机绝对路径。

use std::path::Path;

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use omni_emby::{
    MAX_MANAGED_SUBTITLE_BYTES, discover_subtitles, normalize_subtitle_extension,
    remove_managed_file, subtitle_relative_path, validate_stored_name, write_managed_file,
};
use omni_storage::{
    LibraryItem, LibraryItemType, LibrarySubtitle, LibrarySubtitlePatch, LibrarySubtitleRepo,
    NewLibrarySubtitle, StorageError,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::validation::{
    body_rejection, deserialize_double_option, field_error, path_rejection,
};
use crate::auth::Superuser;
use crate::error::ApiError;
use crate::state::AppState;

fn map_subtitle_storage_error(error: StorageError) -> ApiError {
    match error {
        StorageError::Conflict(message) => ApiError::conflict("subtitle_conflict", message),
        StorageError::NotFound(message) => ApiError::not_found(message),
        other => ApiError::internal(other),
    }
}

async fn load_video_item(state: &AppState, id: i64) -> Result<LibraryItem, ApiError> {
    let item = state
        .library
        .get_item(id)
        .await
        .map_err(map_subtitle_storage_error)?
        .ok_or_else(|| ApiError::not_found("媒体库条目不存在"))?;
    if !matches!(
        item.item_type,
        LibraryItemType::Movie | LibraryItemType::Episode
    ) {
        return Err(field_error(
            "path",
            "id",
            "仅视频条目（Movie / Episode）支持外挂字幕管理",
        ));
    }
    Ok(item)
}

fn subtitle_json(subtitle: &LibrarySubtitle) -> Value {
    json!({
        "id": subtitle.id,
        "item_id": subtitle.item_id,
        "stored_name": subtitle.stored_name,
        "format": subtitle.format,
        "language": subtitle.language,
        "title": subtitle.title,
        "is_default": subtitle.is_default,
        "is_forced": subtitle.is_forced,
        "file_size": subtitle.file_size,
        "created_at": subtitle.created_at,
    })
}

/// `GET /api/v1/library/items/{id}/subtitles`（超管）：托管字幕 + 同目录本地字幕。
pub(crate) async fn list_subtitles(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<AxumPath<i64>, PathRejection>,
) -> Result<Response, ApiError> {
    let AxumPath(id) = path.map_err(|_| path_rejection())?;
    let item = load_video_item(&state, id).await?;
    let managed = LibrarySubtitleRepo::new(state.library.pools())
        .list_subtitles(item.id)
        .await
        .map_err(map_subtitle_storage_error)?;
    let managed_json: Vec<Value> = managed.iter().map(subtitle_json).collect();

    let mut local_json: Vec<Value> = Vec::new();
    if !item.path.starts_with("virtual://") {
        let root = state
            .library
            .get_root(item.root_id)
            .await
            .map_err(map_subtitle_storage_error)?
            .ok_or_else(|| ApiError::not_found("媒体库根目录不存在"))?;
        let item_path = item.path.clone();
        let root_path = root.path.clone();
        let local = tokio::task::spawn_blocking(move || {
            let mut entries = Vec::new();
            for subtitle in discover_subtitles(Path::new(&item_path), Path::new(&root_path)) {
                let file_name = Path::new(&subtitle.path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let file_size = std::fs::metadata(&subtitle.path)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                entries.push(json!({
                    "file_name": file_name,
                    "format": subtitle.format,
                    "language": subtitle.language,
                    "title": subtitle.title,
                    "is_default": subtitle.is_default,
                    "is_forced": subtitle.is_forced,
                    "file_size": file_size,
                }));
            }
            entries.sort_by(|left, right| {
                let left_name = left
                    .get("file_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let right_name = right
                    .get("file_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                left_name.cmp(right_name)
            });
            entries
        })
        .await
        .map_err(ApiError::internal)?;
        local_json = local;
    }
    Ok(Json(json!({
        "item_id": item.id,
        "managed": managed_json,
        "local": local_json,
    }))
    .into_response())
}

/// `POST /api/v1/library/items/{id}/subtitles` 请求体（JSON `content_base64`）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateSubtitleRequest {
    file_name: String,
    content_base64: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    is_default: bool,
    #[serde(default)]
    is_forced: bool,
}

fn validate_file_name(file_name: &str) -> Result<&'static str, ApiError> {
    if file_name.is_empty()
        || file_name.len() > 255
        || file_name.chars().any(char::is_control)
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.contains("..")
        || file_name.contains('\0')
    {
        return Err(field_error(
            "body",
            "file_name",
            "file_name 必须为不含路径分隔符或 .. 的普通文件名",
        ));
    }
    let Some((stem, extension)) = file_name.rsplit_once('.') else {
        return Err(field_error(
            "body",
            "file_name",
            "file_name 必须包含受支持的字幕扩展名（ass/ssa/srt/vtt/sup）",
        ));
    };
    if stem.trim().is_empty() {
        return Err(field_error("body", "file_name", "file_name 缺少文件名主干"));
    }
    normalize_subtitle_extension(extension)
        .ok_or_else(|| field_error("body", "file_name", "仅支持 ass/ssa/srt/vtt/sup 字幕扩展名"))
}

fn random_stored_name(extension: &str) -> Result<String, ApiError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(ApiError::internal)?;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(format!("{hex}.{extension}"))
}

/// `POST /api/v1/library/items/{id}/subtitles`（超管，201）：上传托管外挂字幕。
pub(crate) async fn create_subtitle(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<AxumPath<i64>, PathRejection>,
    payload: Result<Json<CreateSubtitleRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let AxumPath(id) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let item = load_video_item(&state, id).await?;
    let format = validate_file_name(&request.file_name)?;
    let bytes = STANDARD
        .decode(request.content_base64.trim().as_bytes())
        .map_err(|_| field_error("body", "content_base64", "content_base64 不是合法的 Base64"))?;
    if bytes.len() as u64 > MAX_MANAGED_SUBTITLE_BYTES {
        return Err(field_error(
            "body",
            "content_base64",
            "字幕文件不能超过 8 MiB",
        ));
    }
    if format != "sup" && bytes.contains(&0) {
        return Err(field_error(
            "body",
            "content_base64",
            "文本字幕不能包含 NUL 字节",
        ));
    }
    let stored_name = random_stored_name(format)?;
    let relative = subtitle_relative_path(item.id, &stored_name);
    let managed_dir = state.managed_media_dir.clone();
    let bytes_for_write = bytes.clone();
    let write_result = tokio::task::spawn_blocking(move || {
        write_managed_file(&managed_dir, &relative, &bytes_for_write)
    })
    .await
    .map_err(ApiError::internal)?;
    if let Err(error) = write_result {
        tracing::error!("write managed subtitle failed: {error}");
        return Err(ApiError::internal("写入托管字幕失败"));
    }
    let created = LibrarySubtitleRepo::new(state.library.pools())
        .create_subtitle(&NewLibrarySubtitle {
            item_id: item.id,
            stored_name: stored_name.clone(),
            format: format.to_owned(),
            language: request.language,
            title: request.title,
            is_default: request.is_default,
            is_forced: request.is_forced,
            file_size: i64::try_from(bytes.len()).unwrap_or(i64::MAX),
        })
        .await;
    let created = match created {
        Ok(created) => created,
        Err(error) => {
            let managed_dir = state.managed_media_dir.clone();
            let relative = subtitle_relative_path(item.id, &stored_name);
            let _ =
                tokio::task::spawn_blocking(move || remove_managed_file(&managed_dir, &relative))
                    .await;
            return Err(map_subtitle_storage_error(error));
        }
    };
    Ok((StatusCode::CREATED, Json(subtitle_json(&created))).into_response())
}

/// `PATCH /api/v1/library/items/{id}/subtitles/{sub_id}` 请求体。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchSubtitleRequest {
    #[serde(default, deserialize_with = "deserialize_double_option")]
    language: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    title: Option<Option<String>>,
    #[serde(default)]
    is_default: Option<bool>,
    #[serde(default)]
    is_forced: Option<bool>,
}

/// `PATCH /api/v1/library/items/{id}/subtitles/{sub_id}`（超管）：更新字幕元数据。
pub(crate) async fn patch_subtitle(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<AxumPath<(i64, i64)>, PathRejection>,
    payload: Result<Json<PatchSubtitleRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let AxumPath((item_id, sub_id)) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let item = load_video_item(&state, item_id).await?;
    let repo = LibrarySubtitleRepo::new(state.library.pools());
    let existing = repo
        .get_subtitle(sub_id)
        .await
        .map_err(map_subtitle_storage_error)?
        .ok_or_else(|| ApiError::not_found("字幕不存在"))?;
    if existing.item_id != item.id {
        return Err(ApiError::not_found("字幕不存在"));
    }
    let patch = LibrarySubtitlePatch {
        language: request.language,
        title: request.title,
        is_default: request.is_default,
        is_forced: request.is_forced,
    };
    let updated = repo
        .update_subtitle(sub_id, &patch)
        .await
        .map_err(map_subtitle_storage_error)?
        .ok_or_else(|| ApiError::not_found("字幕不存在"))?;
    Ok(Json(subtitle_json(&updated)).into_response())
}

/// `DELETE /api/v1/library/items/{id}/subtitles/{sub_id}`（超管，204）。
pub(crate) async fn delete_subtitle(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<AxumPath<(i64, i64)>, PathRejection>,
) -> Result<Response, ApiError> {
    let AxumPath((item_id, sub_id)) = path.map_err(|_| path_rejection())?;
    let item = load_video_item(&state, item_id).await?;
    let repo = LibrarySubtitleRepo::new(state.library.pools());
    let existing = repo
        .get_subtitle(sub_id)
        .await
        .map_err(map_subtitle_storage_error)?
        .ok_or_else(|| ApiError::not_found("字幕不存在"))?;
    if existing.item_id != item.id {
        return Err(ApiError::not_found("字幕不存在"));
    }
    if !validate_stored_name(&existing.stored_name) {
        return Err(ApiError::internal("托管字幕文件名非法"));
    }
    let managed_dir = state.managed_media_dir.clone();
    let relative = subtitle_relative_path(item.id, &existing.stored_name);
    let remove_result =
        tokio::task::spawn_blocking(move || remove_managed_file(&managed_dir, &relative))
            .await
            .map_err(ApiError::internal)?;
    if let Err(error) = remove_result {
        tracing::error!("remove managed subtitle failed: {error}");
        return Err(ApiError::internal("删除托管字幕文件失败"));
    }
    let deleted = repo
        .delete_subtitle(sub_id)
        .await
        .map_err(map_subtitle_storage_error)?;
    if deleted.is_none() {
        return Err(ApiError::not_found("字幕不存在"));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}
