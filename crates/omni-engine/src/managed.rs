//! 托管媒体（`{data_dir}/media`）写盘与虚拟剧集层级维护的共享逻辑。
//!
//! 供统一刮削（`ScrapeService` 的 `managed` 模式）与手动识别纠偏 API / MCP 复用。

use std::path::Path;

use omni_clients::MediaInfo;
use omni_emby::{MAX_MANAGED_IMAGE_BYTES, artwork_path, artwork_relative_path, write_managed_file};
use omni_storage::{
    LibraryIdentityUpdate, LibraryItem, LibraryItemType, LibraryRepo, NewLibraryItem,
    virtual_season_path, virtual_series_path,
};

use crate::scrape::{ScrapeError, validate_image};

/// 解析媒体年份（优先 `MediaInfo.year`，其次本地识别年份）。
#[must_use]
pub(crate) fn media_year(media: Option<&MediaInfo>, meta_year: Option<&str>) -> Option<i64> {
    media
        .and_then(|info| info.year.as_deref())
        .and_then(|year| year.trim().parse::<i64>().ok())
        .or_else(|| meta_year.and_then(|year| year.trim().parse::<i64>().ok()))
}

/// 非空字符串裁剪。
#[must_use]
pub(crate) fn trimmed_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn check_artwork_size(bytes: &[u8], label: &str) -> Result<(), String> {
    if bytes.len() as u64 > MAX_MANAGED_IMAGE_BYTES {
        return Err(format!(
            "{label}超过 {} MiB 上限",
            MAX_MANAGED_IMAGE_BYTES / (1024 * 1024)
        ));
    }
    Ok(())
}

/// 写入严格校验后的托管封面 / 背景图；返回是否分别写入成功。
///
/// 图片字节必须通过 [`validate_image`] 容器校验且不超过
/// [`MAX_MANAGED_IMAGE_BYTES`]；写入以 `managed_media_dir` 为锚点
/// 走 fd-relative 原子替换（`artwork/{item_id}/poster.jpg` / `fanart.jpg`）。
pub(crate) fn write_validated_artwork(
    managed_media_dir: &Path,
    item_id: i64,
    poster: Option<&[u8]>,
    backdrop: Option<&[u8]>,
) -> Result<(bool, bool), String> {
    let mut poster_written = false;
    let mut backdrop_written = false;
    if let Some(bytes) = poster {
        check_artwork_size(bytes, "海报图片")?;
        if validate_image(bytes).is_none() {
            return Err("海报图片校验失败（仅支持 JPEG/PNG/WebP）".to_owned());
        }
        write_managed_file(
            managed_media_dir,
            &artwork_relative_path(item_id, false),
            bytes,
        )?;
        poster_written = true;
    }
    if let Some(bytes) = backdrop {
        check_artwork_size(bytes, "背景图图片")?;
        if validate_image(bytes).is_none() {
            return Err("背景图图片校验失败（仅支持 JPEG/PNG/WebP）".to_owned());
        }
        write_managed_file(
            managed_media_dir,
            &artwork_relative_path(item_id, true),
            bytes,
        )?;
        backdrop_written = true;
    }
    Ok((poster_written, backdrop_written))
}

/// 组装剧集/单集元数据身份更新。
#[must_use]
#[allow(clippy::too_many_arguments)]
pub(crate) fn identity_from_media(
    media: &MediaInfo,
    parent_id: Option<i64>,
    item_type: LibraryItemType,
    title: String,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    tmdb_id: Option<String>,
    metadata_locked: bool,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
) -> LibraryIdentityUpdate {
    let original_title = trimmed_non_empty(media.original_title.as_deref());
    let overview = trimmed_non_empty(media.overview.as_deref());
    let imdb_id = trimmed_non_empty(media.imdb_id.as_deref());
    let year = media
        .year
        .as_deref()
        .and_then(|value| value.trim().parse::<i64>().ok());
    LibraryIdentityUpdate {
        parent_id,
        item_type,
        sort_title: title.trim().to_lowercase(),
        title,
        original_title,
        overview,
        year,
        premiere_date: None,
        season_number,
        episode_number,
        tmdb_id,
        imdb_id,
        poster_path,
        backdrop_path,
        poster_url: None,
        backdrop_url: None,
        metadata_locked,
    }
}

/// 将已有条目的元数据字段复制进身份更新（保留锁定元数据）。
#[must_use]
#[allow(clippy::too_many_arguments)]
pub(crate) fn identity_preserving(
    existing: &LibraryItem,
    parent_id: Option<i64>,
    item_type: LibraryItemType,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    metadata_locked: bool,
) -> LibraryIdentityUpdate {
    LibraryIdentityUpdate {
        parent_id,
        item_type,
        title: existing.title.clone(),
        sort_title: existing.sort_title.clone(),
        original_title: existing.original_title.clone(),
        overview: existing.overview.clone(),
        year: existing.year,
        premiere_date: existing.premiere_date.clone(),
        season_number,
        episode_number,
        tmdb_id: existing.tmdb_id.clone(),
        imdb_id: existing.imdb_id.clone(),
        poster_path,
        backdrop_path,
        poster_url: existing.poster_url.clone(),
        backdrop_url: existing.backdrop_url.clone(),
        metadata_locked,
    }
}

/// 创建/更新虚拟 TMDB `Series` 与 `Season` 节点。
///
/// - `overwrite_metadata` 为真（显式 `overwrite_nfo` / 手动 `tmdb_id` / 识别纠偏）时
///   覆盖剧集元数据；否则保留已锁定元数据，仅补齐缺失的虚拟节点与托管封面。
/// - `lock` 是创建/更新后的 `metadata_locked` 目标值：手动识别传 `request.lock`；
///   自动刮削传入既有节点的锁定状态（新节点为 `false`，不强制锁定）。
/// - `overwrite_artwork` 为假时只为缺失的封面变体写盘，不重写已存在的另一张。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ensure_virtual_tv_hierarchy(
    library: &LibraryRepo,
    root_id: i64,
    tmdb_id: &str,
    media: &MediaInfo,
    managed_media_dir: &Path,
    season_number: i64,
    overwrite_metadata: bool,
    lock: bool,
    overwrite_artwork: bool,
    poster: Option<&[u8]>,
    backdrop: Option<&[u8]>,
) -> Result<(LibraryItem, LibraryItem), ScrapeError> {
    let series_path = virtual_series_path(tmdb_id);
    let existing_series = library.find_item_by_path(root_id, &series_path).await?;
    let series_title = {
        let title = media.title.trim();
        if title.is_empty() {
            existing_series
                .as_ref()
                .map(|item| item.title.clone())
                .unwrap_or_else(|| format!("TMDB {tmdb_id}"))
        } else {
            title.to_owned()
        }
    };
    let overwrite_series = overwrite_metadata
        || existing_series
            .as_ref()
            .is_none_or(|item| !item.metadata_locked);
    let series_item = if let Some(existing) = existing_series.as_ref() {
        let poster_disk = artwork_path(managed_media_dir, existing.id, false);
        let backdrop_disk = artwork_path(managed_media_dir, existing.id, true);
        let poster_exists = poster_disk.is_file();
        let backdrop_exists = backdrop_disk.is_file();
        let poster_to_write = if overwrite_artwork || !poster_exists {
            poster
        } else {
            None
        };
        let backdrop_to_write = if overwrite_artwork || !backdrop_exists {
            backdrop
        } else {
            None
        };
        let (poster_written, backdrop_written) =
            if poster_to_write.is_some() || backdrop_to_write.is_some() {
                write_validated_artwork(
                    managed_media_dir,
                    existing.id,
                    poster_to_write,
                    backdrop_to_write,
                )
                .map_err(ScrapeError::Internal)?
            } else {
                (false, false)
            };
        let mut poster_path = existing.poster_path.clone();
        let mut backdrop_path = existing.backdrop_path.clone();
        if poster_written || poster_exists {
            poster_path = Some(poster_disk.to_string_lossy().into_owned());
        }
        if backdrop_written || backdrop_exists {
            backdrop_path = Some(backdrop_disk.to_string_lossy().into_owned());
        }
        let update = if overwrite_series {
            identity_from_media(
                media,
                None,
                LibraryItemType::Series,
                series_title.clone(),
                None,
                None,
                Some(tmdb_id.to_owned()),
                lock,
                poster_path,
                backdrop_path,
            )
        } else {
            identity_preserving(
                existing,
                None,
                LibraryItemType::Series,
                None,
                None,
                poster_path,
                backdrop_path,
                lock,
            )
        };
        library
            .update_identity_locked(existing.id, &update)
            .await?
            .ok_or_else(|| ScrapeError::Internal("虚拟剧集条目更新失败".to_owned()))?
    } else {
        let mut draft = NewLibraryItem::new(
            root_id,
            LibraryItemType::Series,
            series_title.clone(),
            series_path.clone(),
        );
        draft.original_title = trimmed_non_empty(media.original_title.as_deref());
        draft.overview = trimmed_non_empty(media.overview.as_deref());
        draft.year = media
            .year
            .as_deref()
            .and_then(|value| value.trim().parse::<i64>().ok());
        draft.tmdb_id = Some(tmdb_id.to_owned());
        draft.imdb_id = trimmed_non_empty(media.imdb_id.as_deref());
        draft.metadata_locked = lock;
        let created = library.upsert_item(&draft).await?;
        let mut poster_path = None;
        let mut backdrop_path = None;
        if poster.is_some() || backdrop.is_some() {
            let (poster_written, backdrop_written) =
                write_validated_artwork(managed_media_dir, created.id, poster, backdrop)
                    .map_err(ScrapeError::Internal)?;
            if poster_written {
                poster_path = Some(
                    artwork_path(managed_media_dir, created.id, false)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            if backdrop_written {
                backdrop_path = Some(
                    artwork_path(managed_media_dir, created.id, true)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        if poster_path.is_some() || backdrop_path.is_some() {
            let update = identity_preserving(
                &created,
                None,
                LibraryItemType::Series,
                None,
                None,
                poster_path,
                backdrop_path,
                lock,
            );
            library
                .update_identity_locked(created.id, &update)
                .await?
                .unwrap_or(created)
        } else {
            created
        }
    };

    let season_path = virtual_season_path(tmdb_id, season_number);
    let existing_season = library.find_item_by_path(root_id, &season_path).await?;
    let season_title = if season_number == 0 {
        "Specials".to_owned()
    } else {
        format!("Season {season_number}")
    };
    let season_poster = series_item.poster_path.clone();
    let season_item = if let Some(existing) = existing_season.as_ref() {
        let mut update = identity_preserving(
            existing,
            Some(series_item.id),
            LibraryItemType::Season,
            Some(season_number),
            None,
            existing.poster_path.clone().or(season_poster),
            existing.backdrop_path.clone(),
            lock,
        );
        update.tmdb_id = Some(tmdb_id.to_owned());
        if update.title.trim().is_empty() {
            update.title = season_title.clone();
            update.sort_title = season_title.trim().to_lowercase();
        }
        library
            .update_identity_locked(existing.id, &update)
            .await?
            .ok_or_else(|| ScrapeError::Internal("虚拟季条目更新失败".to_owned()))?
    } else {
        let mut draft = NewLibraryItem::new(
            root_id,
            LibraryItemType::Season,
            season_title.clone(),
            season_path.clone(),
        );
        draft.parent_id = Some(series_item.id);
        draft.season_number = Some(season_number);
        draft.tmdb_id = Some(tmdb_id.to_owned());
        draft.poster_path = season_poster;
        draft.metadata_locked = lock;
        library.upsert_item(&draft).await?
    };
    Ok((series_item, season_item))
}

/// 逐级清理已无子条目的孤儿 Series / Season 父节点，并尽力清理其托管封面/字幕目录。
pub(crate) async fn cleanup_empty_parents(
    library: &LibraryRepo,
    managed_media_dir: Option<&Path>,
    mut parent_id: Option<i64>,
) -> Result<(), ScrapeError> {
    let mut depth = 0;
    while let Some(id) = parent_id {
        depth += 1;
        if depth > 4 {
            break;
        }
        let Some(item) = library.get_item(id).await? else {
            break;
        };
        parent_id = item.parent_id;
        if matches!(
            item.item_type,
            LibraryItemType::Series | LibraryItemType::Season
        ) {
            if !library.delete_item_if_childless(id).await? {
                break;
            }
            if let Some(dir) = managed_media_dir.map(Path::to_path_buf) {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = omni_emby::remove_managed_item_dirs(&dir, id);
                })
                .await;
            }
        } else {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_validated_artwork_rejects_oversized_payload_before_writing() {
        let dir = std::env::temp_dir().join(format!(
            "omnipilot-engine-managed-size-{}",
            std::process::id()
        ));
        let oversized = vec![0_u8; usize::try_from(MAX_MANAGED_IMAGE_BYTES).expect("limit") + 1];
        let poster_error = write_validated_artwork(&dir, 1, Some(&oversized), None)
            .expect_err("oversized poster must be rejected");
        assert!(poster_error.contains("16 MiB"), "{poster_error}");
        let backdrop_error = write_validated_artwork(&dir, 1, None, Some(&oversized))
            .expect_err("oversized backdrop must be rejected");
        assert!(backdrop_error.contains("16 MiB"), "{backdrop_error}");
        assert!(
            !dir.exists(),
            "oversized payloads must not create managed dirs"
        );
    }
}
