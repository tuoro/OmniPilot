//! `getCoverArt`：海报 → 内嵌封面 → 目录 `cover.jpg`/`folder.jpg` 的回退链。
//!
//! 认证与启用根/条目可见性校验在查询 [`CoverCache`] 之前完成。缓存键由数据库元数据
//! 派生（条目 ID、`updated_at`、变体、来源指纹）。任何缓存命中（包括 `If-None-Match`
//! 条件请求）都必须先获取 `file_read_semaphore` 并在 `spawn_blocking` 中复核来源文件
//! 元数据与更高优先级候选链；只有复核通过的条目才能返回 304/200，来源被删除、替换、
//! symlink 化或更高优先级候选出现/变化时一律重新读取并重算 ETag。强 ETag 由响应字节
//! 的 SHA-256 计算。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use axum::http::header::{self, HeaderName};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use omni_emby::{
    CoverCacheEntry, CoverCacheKey, CoverCandidateStamp, CoverEmbeddedRead, CoverImageRead,
    CoverSourceStamp, cached_bytes_body, if_none_match_matches, read_contained_image_candidate,
    read_embedded_cover_candidate, sniff_image_mime,
};
use omni_storage::{LibraryItem, LibraryRoot, LibraryRootKind};
use tokio::sync::OwnedSemaphorePermit;

use crate::SubsonicState;
use crate::dto::{resolve_album, resolve_track};
use crate::error::ApiError;
use crate::params::Params;
use crate::util::etag_for_bytes;

/// 单张封面图片读取上限（16 MiB）。
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
/// 封面缓存策略。
const CACHE_CONTROL_VALUE: &str = "private, max-age=3600";
/// 目录回退封面文件名（按顺序尝试）。
const FOLDER_COVERS: [&str; 2] = ["cover.jpg", "folder.jpg"];

/// 已加载的封面字节、魔数嗅探出的 MIME、来源文件快照与更高优先级候选链。
struct CoverBytes {
    bytes: Vec<u8>,
    mime: &'static str,
    source: Option<CoverSourceStamp>,
    skipped: Vec<CoverCandidateStamp>,
}

/// 单个封面候选（宿主路径只用于受约束的本地读取，绝不进入 DTO/日志/错误）。
struct CoverCandidate {
    root_path: PathBuf,
    poster_path: Option<PathBuf>,
    audio_path: Option<PathBuf>,
    folder_dir: Option<PathBuf>,
}

/// 封面请求的解析结果：候选链 + 数据库派生的缓存键。
struct ResolvedCover {
    candidates: Vec<CoverCandidate>,
    key: CoverCacheKey,
}

/// 阻塞任务返回的结果：缓存命中（已复核新鲜）或磁盘重新读取。
enum CoverTaskOutcome {
    Fresh(CoverCacheEntry),
    Loaded(Option<CoverBytes>),
}

/// 处理 `getCoverArt`：鉴权与可见性校验由调用方/解析阶段完成。
pub(crate) async fn cover_response(
    state: &SubsonicState,
    params: &Params,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let raw_id = params.required("id")?;
    let resolved = build_resolved(state, raw_id).await?;
    let key = resolved.key;
    let cached = state.cover_cache.get(&key);
    let had_cached = cached.is_some();
    // 缓存命中（含 304 条件请求）同样必须取得读取许可并在阻塞任务中复核磁盘元数据。
    let permit = state
        .file_read_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy())?;
    let candidates = resolved.candidates;
    let cached_for_task = cached;
    let joined = tokio::task::spawn_blocking(move || {
        if let Some(entry) = &cached_for_task {
            if entry.is_fresh() {
                return (CoverTaskOutcome::Fresh(entry.clone()), permit);
            }
        }
        (
            CoverTaskOutcome::Loaded(load_first_cover(&candidates)),
            permit,
        )
    })
    .await;
    let (outcome, permit) = joined.map_err(|_| ApiError::internal())?;
    match outcome {
        CoverTaskOutcome::Fresh(entry) => {
            if if_none_match_matches(headers, &entry.etag) {
                drop(permit);
                return Ok(not_modified_response(&entry.etag));
            }
            Ok(cover_ok_response(
                entry.bytes.clone(),
                entry.mime,
                &entry.etag,
                permit,
            ))
        }
        CoverTaskOutcome::Loaded(None) => {
            // 重新读取失败（文件被删除/替换为 symlink 等）时清掉陈旧缓存。
            state.cover_cache.remove(&key);
            drop(permit);
            Err(ApiError::not_found())
        }
        CoverTaskOutcome::Loaded(Some(cover)) => {
            if had_cached {
                state.cover_cache.remove(&key);
            }
            let etag = etag_for_bytes(&cover.bytes);
            let bytes = Bytes::from(cover.bytes);
            let entry = CoverCacheEntry::with_candidates(
                etag.clone(),
                cover.mime,
                bytes.clone(),
                cover.source,
                cover.skipped,
            );
            if entry.source.is_some() {
                state.cover_cache.insert(key, entry);
            }
            if if_none_match_matches(headers, &etag) {
                drop(permit);
                return Ok(not_modified_response(&etag));
            }
            Ok(cover_ok_response(bytes, cover.mime, &etag, permit))
        }
    }
}

fn cover_ok_response(
    bytes: Bytes,
    mime: &'static str,
    etag: &str,
    permit: OwnedSemaphorePermit,
) -> Response {
    let length = bytes.len();
    let mut response = Response::new(cached_bytes_body(bytes, permit));
    let response_headers = response.headers_mut();
    response_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL_VALUE),
    );
    set_header(response_headers, header::ETAG, etag);
    set_header(
        response_headers,
        header::CONTENT_LENGTH,
        &length.to_string(),
    );
    response_headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    response_headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    response
}

fn not_modified_response(etag: &str) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    let response_headers = response.headers_mut();
    set_header(response_headers, header::ETAG, etag);
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL_VALUE),
    );
    response_headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    response_headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    response
}

fn set_header(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

async fn enabled_music_roots(state: &SubsonicState) -> Result<Vec<LibraryRoot>, ApiError> {
    let roots = state
        .library
        .list_roots()
        .await
        .map_err(|_| ApiError::internal())?;
    Ok(roots
        .into_iter()
        .filter(|root| root.enabled && root.kind == LibraryRootKind::Music)
        .collect())
}

/// 解析 `al-` / `tr-` / `ar-`，校验可见性后构造候选链与缓存键。
async fn build_resolved(state: &SubsonicState, raw_id: &str) -> Result<ResolvedCover, ApiError> {
    if raw_id.starts_with("al-") {
        let (album, root) = resolve_album(state, raw_id).await?;
        let song = state
            .library
            .first_music_album_song(&[root.id], album.id)
            .await
            .map_err(|_| ApiError::internal())?;
        let audio_path = song.as_ref().map(|song| PathBuf::from(&song.path));
        let key = album_cache_key(raw_id, &album, song.as_ref(), "album");
        return Ok(ResolvedCover {
            candidates: vec![candidate_for_item(&album, &root, audio_path)],
            key,
        });
    }
    if raw_id.starts_with("tr-") {
        let (track, root) = resolve_track(state, raw_id).await?;
        let audio_path = Some(PathBuf::from(&track.path));
        let key = CoverCacheKey::new(
            raw_id,
            track.updated_at,
            "track",
            format!(
                "{}|{}",
                track.poster_path.as_deref().unwrap_or(""),
                track.path
            ),
            track.file_mtime,
        );
        return Ok(ResolvedCover {
            candidates: vec![candidate_for_item(&track, &root, audio_path)],
            key,
        });
    }
    if raw_id.starts_with("ar-") {
        let roots = enabled_music_roots(state).await?;
        let root_ids: Vec<i64> = roots.iter().map(|root| root.id).collect();
        // 直接按索引化的 artist_id 查询该艺术家的全部专辑，按排序键升序构建候选链；
        // 某张专辑没有封面时继续尝试下一张，直到找到可用封面。
        let albums = state
            .library
            .music_artist_albums_by_id(&root_ids, raw_id)
            .await
            .map_err(|_| ApiError::internal())?;
        if albums.is_empty() {
            return Err(ApiError::not_found());
        }
        let album_ids: Vec<i64> = albums.iter().map(|album| album.id).collect();
        let mut first_songs = state
            .library
            .first_music_songs_for_albums(&root_ids, &album_ids)
            .await
            .map_err(|_| ApiError::internal())?;
        let root_by_id: HashMap<i64, &LibraryRoot> =
            roots.iter().map(|root| (root.id, root)).collect();
        let mut candidates = Vec::with_capacity(albums.len());
        let mut entries = Vec::with_capacity(albums.len());
        for album in albums {
            let root = root_by_id
                .get(&album.root_id)
                .ok_or_else(ApiError::not_found)?;
            let song = first_songs.remove(&album.id);
            let audio_path = song.as_ref().map(|song| PathBuf::from(&song.path));
            candidates.push(candidate_for_item(&album, root, audio_path));
            entries.push((album, song));
        }
        let key = artist_cache_key(raw_id, &entries);
        return Ok(ResolvedCover { candidates, key });
    }
    Err(ApiError::not_found())
}

/// 专辑（含艺术家代表专辑）的缓存键：海报/目录路径 + 第一首歌的 ID/路径/更新时间。
fn album_cache_key(
    item_id: &str,
    album: &LibraryItem,
    first_song: Option<&LibraryItem>,
    variant: &'static str,
) -> CoverCacheKey {
    let song_fingerprint = first_song
        .map(|song| {
            format!(
                "{}:{}:{}:{}",
                song.id,
                song.updated_at,
                song.path,
                song.file_mtime.unwrap_or(0)
            )
        })
        .unwrap_or_default();
    CoverCacheKey::new(
        item_id,
        album.updated_at,
        variant,
        format!(
            "{}|{}|{}",
            album.poster_path.as_deref().unwrap_or(""),
            album.path,
            song_fingerprint
        ),
        first_song
            .and_then(|song| song.file_mtime)
            .or(album.file_mtime),
    )
}

/// 艺术家缓存键：覆盖该艺术家全部专辑及其第一首歌的数据库指纹。
fn artist_cache_key(
    item_id: &str,
    entries: &[(LibraryItem, Option<LibraryItem>)],
) -> CoverCacheKey {
    let mut source = String::new();
    let mut updated_at = 0_i64;
    let mut mtime = None;
    for (album, song) in entries {
        updated_at = updated_at.max(album.updated_at);
        source.push_str(&album.id.to_string());
        source.push('|');
        source.push_str(&album.updated_at.to_string());
        source.push('|');
        source.push_str(album.poster_path.as_deref().unwrap_or(""));
        source.push('|');
        source.push_str(&album.path);
        source.push('|');
        if let Some(song) = song {
            source.push_str(&song.id.to_string());
            source.push('|');
            source.push_str(&song.updated_at.to_string());
            source.push('|');
            source.push_str(&song.path);
            source.push('|');
            source.push_str(&song.file_mtime.unwrap_or(0).to_string());
        }
        source.push('\n');
        if mtime.is_none() {
            mtime = song
                .as_ref()
                .and_then(|song| song.file_mtime)
                .or(album.file_mtime);
        }
    }
    CoverCacheKey::new(item_id, updated_at, "artist", source, mtime)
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
    let folder_dir = if item.item_type == omni_storage::LibraryItemType::MusicAlbum {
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
    let mut skipped = Vec::new();
    for candidate in candidates {
        if let Some(cover) = load_cover_candidate(candidate, &mut skipped) {
            return Some(cover);
        }
    }
    None
}

fn push_skipped(
    skipped: &mut Vec<CoverCandidateStamp>,
    root: &Path,
    path: &Path,
    stamp: Option<CoverSourceStamp>,
) {
    match stamp {
        Some(stamp) => skipped.push(CoverCandidateStamp::present(root, path, &stamp)),
        None => skipped.push(CoverCandidateStamp::absent(root, path)),
    }
}

fn load_cover_candidate(
    candidate: &CoverCandidate,
    skipped: &mut Vec<CoverCandidateStamp>,
) -> Option<CoverBytes> {
    let root = candidate.root_path.as_path();
    if let Some(poster) = &candidate.poster_path {
        match read_contained_image_candidate(root, poster, MAX_IMAGE_BYTES) {
            CoverImageRead::OpenFailed(_) => {
                skipped.push(CoverCandidateStamp::absent(root, poster));
            }
            CoverImageRead::Unusable { stamp, .. } => {
                push_skipped(skipped, root, poster, stamp);
            }
            CoverImageRead::Loaded { bytes, stamp } => {
                if let Some(mime) = sniff_image_mime(&bytes) {
                    return Some(CoverBytes {
                        bytes,
                        mime,
                        source: stamp,
                        skipped: skipped.clone(),
                    });
                }
                push_skipped(skipped, root, poster, stamp);
            }
        }
    }
    if let Some(audio) = &candidate.audio_path {
        match read_embedded_cover_candidate(root, audio) {
            CoverEmbeddedRead::OpenFailed(_) => {
                skipped.push(CoverCandidateStamp::absent(root, audio));
            }
            CoverEmbeddedRead::Skipped(stamp) => {
                push_skipped(skipped, root, audio, stamp);
            }
            CoverEmbeddedRead::Loaded { bytes, mime, stamp } => {
                if !bytes.is_empty() {
                    return Some(CoverBytes {
                        bytes,
                        mime,
                        source: stamp,
                        skipped: skipped.clone(),
                    });
                }
                push_skipped(skipped, root, audio, stamp);
            }
        }
    }
    if let Some(directory) = &candidate.folder_dir {
        for name in FOLDER_COVERS {
            let path = directory.join(name);
            match read_contained_image_candidate(root, &path, MAX_IMAGE_BYTES) {
                CoverImageRead::OpenFailed(_) => {
                    skipped.push(CoverCandidateStamp::absent(root, &path));
                }
                CoverImageRead::Unusable { stamp, .. } => {
                    push_skipped(skipped, root, &path, stamp);
                }
                CoverImageRead::Loaded { bytes, stamp } => {
                    if let Some(mime) = sniff_image_mime(&bytes) {
                        return Some(CoverBytes {
                            bytes,
                            mime,
                            source: stamp,
                            skipped: skipped.clone(),
                        });
                    }
                    push_skipped(skipped, root, &path, stamp);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{CoverCandidate, load_cover_candidate};

    #[test]
    fn missing_files_return_none() {
        let candidate = CoverCandidate {
            root_path: "/nonexistent-root-for-subsonic-tests".into(),
            poster_path: Some("/nonexistent-root-for-subsonic-tests/poster.jpg".into()),
            audio_path: Some("/nonexistent-root-for-subsonic-tests/track.mp3".into()),
            folder_dir: Some("/nonexistent-root-for-subsonic-tests".into()),
        };
        let mut skipped = Vec::new();
        assert!(load_cover_candidate(&candidate, &mut skipped).is_none());
        assert_eq!(
            skipped.len(),
            4,
            "all higher-priority candidates are tracked"
        );
    }
}
