//! `getCoverArt`：海报 → 内嵌封面 → 目录 `cover.jpg`/`folder.jpg` 的回退链。
//!
//! 所有本地图片读取都持有 `file_read_semaphore` 许可：许可被移入 `spawn_blocking`，
//! 成功时再随字节移入响应体（`permit_bytes_body`），直到响应体被消费/丢弃才释放。
//! 强 ETag 由响应字节的 SHA-256 计算，命中 `If-None-Match` 时返回 304 空响应体。

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::header::{self, HeaderName};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use omni_emby::{
    if_none_match_matches, open_contained_handle, permit_bytes_body, read_contained_bounded,
    sniff_image_mime,
};
use omni_music::read_cover_from_file;
use omni_storage::{LibraryItem, LibraryItemFilter, LibraryItemType, LibraryRoot, LibrarySort};
use tokio::sync::OwnedSemaphorePermit;

use crate::SubsonicState;
use crate::dto::{MusicView, artist_groups, compare_songs, resolve_album, resolve_track};
use crate::error::ApiError;
use crate::params::Params;
use crate::util::etag_for_bytes;

/// 单张封面图片读取上限（16 MiB）。
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
/// 封面缓存策略。
const CACHE_CONTROL_VALUE: &str = "private, max-age=3600";
/// 目录回退封面文件名（按顺序尝试）。
const FOLDER_COVERS: [&str; 2] = ["cover.jpg", "folder.jpg"];

/// 已加载的封面字节与魔数嗅探出的 MIME。
struct CoverBytes {
    bytes: Vec<u8>,
    mime: &'static str,
}

/// 单个封面候选（宿主路径只用于受约束的本地读取，绝不进入 DTO/日志/错误）。
struct CoverCandidate {
    root_path: PathBuf,
    poster_path: Option<PathBuf>,
    audio_path: Option<PathBuf>,
    folder_dir: Option<PathBuf>,
}

/// 处理 `getCoverArt`：鉴权由调用方完成。
pub(crate) async fn cover_response(
    state: &SubsonicState,
    params: &Params,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let raw_id = params.required("id")?;
    let permit = state
        .file_read_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy())?;
    let candidates = build_candidates(state, raw_id).await?;
    let joined = tokio::task::spawn_blocking(move || {
        let found = load_first_cover(&candidates);
        (found, permit)
    })
    .await;
    let (found, permit): (Option<CoverBytes>, OwnedSemaphorePermit) =
        joined.map_err(|_| ApiError::internal())?;
    let Some(cover) = found else {
        drop(permit);
        return Err(ApiError::not_found());
    };
    let etag = etag_for_bytes(&cover.bytes);
    if if_none_match_matches(headers, &etag) {
        drop(permit);
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        let response_headers = response.headers_mut();
        set_header(response_headers, header::ETAG, &etag);
        response_headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(CACHE_CONTROL_VALUE),
        );
        return Ok(response);
    }
    let length = cover.bytes.len();
    let mut response = Response::new(permit_bytes_body(cover.bytes, permit));
    let response_headers = response.headers_mut();
    response_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(cover.mime));
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL_VALUE),
    );
    set_header(response_headers, header::ETAG, &etag);
    set_header(
        response_headers,
        header::CONTENT_LENGTH,
        &length.to_string(),
    );
    Ok(response)
}

fn set_header(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

/// 解析 `al-` / `tr-` / `ar-` 并构造按优先级排列的封面候选。
async fn build_candidates(
    state: &SubsonicState,
    raw_id: &str,
) -> Result<Vec<CoverCandidate>, ApiError> {
    if raw_id.starts_with("al-") {
        let (album, root) = resolve_album(state, raw_id).await?;
        let mut children = state
            .library
            .list_items(&LibraryItemFilter {
                root_ids: Some(vec![root.id]),
                parent_id: Some(album.id),
                item_types: vec![LibraryItemType::Audio],
                sort_by: LibrarySort::IndexNumber,
                ..LibraryItemFilter::default()
            })
            .await
            .map_err(|_| ApiError::internal())?;
        children.sort_by(compare_songs);
        let audio_path = children.first().map(|song| PathBuf::from(&song.path));
        return Ok(vec![candidate_for_item(&album, &root, audio_path)]);
    }
    if raw_id.starts_with("tr-") {
        let (track, root) = resolve_track(state, raw_id).await?;
        let audio_path = Some(PathBuf::from(&track.path));
        return Ok(vec![candidate_for_item(&track, &root, audio_path)]);
    }
    if raw_id.starts_with("ar-") {
        let view = MusicView::load(state).await?;
        let groups = artist_groups(&view);
        let Some(group) = groups.iter().find(|group| group.id == raw_id) else {
            return Err(ApiError::not_found());
        };
        let mut candidates = Vec::new();
        for album in &group.albums {
            let Some(root) = view.root(album.root_id) else {
                continue;
            };
            let audio_path = view
                .songs_of(album.id)
                .first()
                .map(|song| PathBuf::from(&song.path));
            candidates.push(candidate_for_item(album, root, audio_path));
        }
        if candidates.is_empty() {
            return Err(ApiError::not_found());
        }
        return Ok(candidates);
    }
    Err(ApiError::not_found())
}

fn candidate_for_item(
    item: &LibraryItem,
    root: &LibraryRoot,
    audio_path: Option<PathBuf>,
) -> CoverCandidate {
    let poster_path = item
        .poster_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    // 专辑条目的 path 是专辑目录本身；音频条目的 path 是文件，目录取其父目录。
    let folder_dir = if item.item_type == LibraryItemType::MusicAlbum {
        let directory = Path::new(&item.path);
        if directory.as_os_str().is_empty() {
            None
        } else {
            Some(directory.to_path_buf())
        }
    } else {
        Path::new(&item.path)
            .parent()
            .filter(|directory| !directory.as_os_str().is_empty())
            .map(Path::to_path_buf)
    };
    CoverCandidate {
        root_path: PathBuf::from(&root.path),
        poster_path,
        audio_path,
        folder_dir,
    }
}

fn load_first_cover(candidates: &[CoverCandidate]) -> Option<CoverBytes> {
    candidates.iter().find_map(load_cover_candidate)
}

fn load_cover_candidate(candidate: &CoverCandidate) -> Option<CoverBytes> {
    let root = candidate.root_path.as_path();
    if let Some(poster) = &candidate.poster_path {
        if let Ok(bytes) = read_contained_bounded(root, poster, MAX_IMAGE_BYTES) {
            if let Some(mime) = sniff_image_mime(&bytes) {
                return Some(CoverBytes { bytes, mime });
            }
        }
    }
    if let Some(audio) = &candidate.audio_path {
        if let Ok(file) = open_contained_handle(root, audio) {
            if let Ok(cover) = read_cover_from_file(file, audio) {
                if !cover.bytes.is_empty() {
                    return Some(CoverBytes {
                        bytes: cover.bytes,
                        mime: cover.mime,
                    });
                }
            }
        }
    }
    if let Some(directory) = &candidate.folder_dir {
        for name in FOLDER_COVERS {
            let path = directory.join(name);
            if let Ok(bytes) = read_contained_bounded(root, &path, MAX_IMAGE_BYTES) {
                if let Some(mime) = sniff_image_mime(&bytes) {
                    return Some(CoverBytes { bytes, mime });
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::CoverCandidate;
    use super::load_cover_candidate;

    #[test]
    fn missing_files_produce_no_cover() {
        let candidate = CoverCandidate {
            root_path: "/nonexistent-root-for-subsonic-tests".into(),
            poster_path: Some("/nonexistent-root-for-subsonic-tests/poster.jpg".into()),
            audio_path: Some("/nonexistent-root-for-subsonic-tests/track.mp3".into()),
            folder_dir: Some("/nonexistent-root-for-subsonic-tests".into()),
        };
        assert!(load_cover_candidate(&candidate).is_none());
    }
}
