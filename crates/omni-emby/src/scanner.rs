//! 媒体库根目录扫描器：有界目录遍历、增量跳过、本地元数据解析与条目清理。
//!
//! 扫描全程不触网：`.strm` 仅做主机白名单校验，远程图片 URL 恒为空。所有目录
//! 遍历、容器探测与 `.nfo`/字幕/本地图片发现均在 `spawn_blocking` 中执行，并受
//! crate 级 `Semaphore(2)` 约束；满载立即返回 [`EmbyError::Busy`]。音乐标签读取
//! 复用 `omni_music::read_tags`（其自身同样有界），绝不在持有本模块信号量时
//! `await`。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::UNIX_EPOCH;

use omni_meta::{CustomWordRules, recognize_path};
use omni_storage::{
    Chapter, DownloaderPathMapping, LIBRARY_UPSERT_BATCH_SIZE, LibraryItem, LibraryItemFilter,
    LibraryItemType, LibraryRepo, LibraryRoot, LibraryRootKind, Markers, MediaStream,
    MediaStreamType, NewLibraryItem, virtual_season_path, virtual_series_path,
};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::EmbyError;
use crate::nfo::{NfoKind, NfoMetadata, read_nfo_file_contained};
use crate::probe::{detect_markers, probe_contained_file};
use crate::strm::read_strm_file_contained;
use crate::subtitles::discover_subtitles;

/// 单次扫描最多处理的文件数。
pub const MAX_SCAN_FILES: usize = 20_000;
/// 单次扫描最多访问的目录数。
pub const MAX_SCAN_DIRS: usize = 2_000;
/// 单次扫描最大目录深度。
pub const MAX_SCAN_DEPTH: usize = 16;
/// 单次扫描最多访问的目录条目数。
pub const MAX_SCAN_ENTRIES: usize = 100_000;

/// 扫描统计。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ScanStats {
    /// 根目录 ID。
    pub root_id: i64,
    /// 发现的目标文件数。
    pub files_seen: u64,
    /// 实际解析的文件数。
    pub files_scanned: u64,
    /// 因大小与修改时间未变化而跳过的文件数。
    pub skipped_unchanged: u64,
    /// 新增条目数。
    pub items_added: u64,
    /// 更新条目数。
    pub items_updated: u64,
    /// 删除条目数。
    pub items_removed: u64,
    /// 错误数（含目录遍历错误与单文件解析错误）。
    pub errors: u64,
    /// 瞬时单文件读取错误数（`.strm` I/O/权限/containment 失败、媒体探测 I/O/containment
    /// 失败、标签读取失败等）。
    ///
    /// 任一此类错误都会阻止清理陈旧条目，避免瞬时权限/挂载错误把既有条目、锁定标记与
    /// 用户播放状态一并删除；非法 `.strm` 内容（`BadRequest`）只保留自身旧条目，不计入此数。
    pub file_errors: u64,
    /// 目录遍历错误数（`read_dir` / `symlink_metadata` / `canonicalize` 失败）。
    pub traversal_errors: u64,
    /// 是否因预算截断、遍历错误或空挂载保护而跳过陈旧条目清理。
    pub prune_skipped: bool,
    /// 是否因预算上限截断。
    pub truncated: bool,
}

/// 文件 I/O 并发上限（与音乐库共享同一设计：满载立即返回 Busy）。
const FILE_IO_CONCURRENCY: usize = 2;
/// 电影/剧集库支持的视频容器扩展名（小写）。
const VIDEO_EXTENSIONS: [&str; 8] = ["mkv", "webm", "mp4", "m4v", "mov", "m4b", "avi", "ts"];
/// 本地图片候选扩展名（按优先级）。
const IMAGE_EXTENSIONS: [&str; 4] = ["jpg", "jpeg", "png", "webp"];

fn global_file_io() -> Arc<Semaphore> {
    static GLOBAL: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(Semaphore::new(FILE_IO_CONCURRENCY))))
}

async fn run_blocking<T, F>(work: F) -> Result<T, EmbyError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, EmbyError> + Send + 'static,
{
    let permit = global_file_io()
        .try_acquire_owned()
        .map_err(|_| EmbyError::Busy)?;
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(EmbyError::Internal(format!(
            "blocking task failed: {error}"
        ))),
    }
}

/// 目录遍历得到的一个候选媒体文件（路径已 canonicalize）。
#[derive(Debug, Clone)]
struct ScannedFile {
    path: PathBuf,
    path_string: String,
    size: i64,
    mtime: i64,
    container: String,
    is_strm: bool,
    source_dev: Option<i64>,
    source_ino: Option<i64>,
}

/// 一次有界目录遍历的结果。
struct WalkOutcome {
    canonical_root: PathBuf,
    /// Unix：根目录 inode 身份，用于清理前复核根目录未被替换。
    #[cfg(unix)]
    root_identity: crate::stream::RootIdentity,
    /// 根目录挂载设备号（Unix `st_dev`；PR B 掉盘熔断预留）。
    root_dev: Option<i64>,
    files: Vec<ScannedFile>,
    traversal_errors: u64,
    truncated: bool,
}

fn unix_mtime(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn is_supported_extension(extension: &str, kind: LibraryRootKind, strm_enabled: bool) -> bool {
    match kind {
        LibraryRootKind::Movies | LibraryRootKind::TvShows | LibraryRootKind::Mixed => {
            VIDEO_EXTENSIONS.contains(&extension) || (strm_enabled && extension == "strm")
        }
        LibraryRootKind::Music => omni_music::AUDIO_EXTENSIONS.contains(&extension),
        LibraryRootKind::Audiobooks => {
            omni_music::AUDIO_EXTENSIONS.contains(&extension) || extension == "m4b"
        }
    }
}

/// 视频类根目录（需要 PT 下载目录过滤、混合分类与 inode 继承）。
fn is_video_root(kind: LibraryRootKind) -> bool {
    matches!(
        kind,
        LibraryRootKind::Movies | LibraryRootKind::TvShows | LibraryRootKind::Mixed
    )
}

/// 未完成下载临时后缀（大小写不敏感）。
const UNFINISHED_SUFFIXES: [&str; 6] = [".!qb", ".part", ".aria2", ".ut!", ".tmp", ".crdownload"];

/// 文件名是否以未完成下载临时后缀结尾。
fn is_unfinished_download_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    UNFINISHED_SUFFIXES
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

/// 需要整体跳过的下载附属目录名（大小写不敏感）。
fn is_skipped_directory_name(name: &str) -> bool {
    ["sample", "samples", "extras", "featurettes", "trailers"]
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// 文件名主干是否以尾部发布标记 `sample` 结尾（如 `-sample` / `.sample` /
/// `_sample`）。空格分隔的 `The Sample.mkv`、单 token 的 `Sample.mkv` 与
/// `The Sample (2019).mkv` 不算发布标记，避免误伤片名含 Sample 的正常影片。
fn is_sample_release_marker(stem: &str) -> bool {
    let trimmed = stem.trim_end_matches(|character: char| !character.is_ascii_alphanumeric());
    if trimmed.len() <= "sample".len() {
        return false;
    }
    let split_at = trimmed.len() - "sample".len();
    if !trimmed.is_char_boundary(split_at) {
        return false;
    }
    let (prefix, suffix) = trimmed.split_at(split_at);
    if !suffix.eq_ignore_ascii_case("sample") {
        return false;
    }
    let Some(separator) = prefix.chars().last() else {
        return false;
    };
    matches!(separator, '-' | '.' | '_')
        && prefix
            .trim_end_matches(|character: char| !character.is_ascii_alphanumeric())
            .chars()
            .any(|character| character.is_ascii_alphanumeric())
}

/// 路径是否为可入库的普通主视频文件（非临时文件、非 sample 发布标记）。
fn is_main_video_candidate(path: &Path, kind: LibraryRootKind, strm_enabled: bool) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if metadata.file_type().is_symlink()
        || crate::stream::has_reparse_point(&metadata)
        || !metadata.is_file()
    {
        return false;
    }
    let Some(extension) = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
    else {
        return false;
    };
    if !is_supported_extension(&extension, kind, strm_enabled) || extension == "strm" {
        return false;
    }
    if is_unfinished_download_name(path) {
        return false;
    }
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_none_or(|stem| !is_sample_release_marker(stem))
}

/// 辅助目录（Extras/Sample 等）是否位于已有主影片的影视目录中：父目录直接包含
/// 主视频，或任一非辅助兄弟目录直接包含主视频。仅检查一层，绝不递归/跟随链接。
fn directory_has_main_video(directory: &Path, kind: LibraryRootKind, strm_enabled: bool) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    let mut sibling_directories: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || crate::stream::has_reparse_point(&metadata) {
            continue;
        }
        if metadata.is_file() {
            if is_main_video_candidate(&path, kind, strm_enabled) {
                return true;
            }
        } else if metadata.is_dir() {
            let is_auxiliary = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_skipped_directory_name);
            if !is_auxiliary {
                sibling_directories.push(path);
            }
        }
    }
    for sibling in sibling_directories {
        let Ok(entries) = std::fs::read_dir(&sibling) else {
            continue;
        };
        for entry in entries.flatten() {
            if is_main_video_candidate(&entry.path(), kind, strm_enabled) {
                return true;
            }
        }
    }
    false
}

/// 同目录是否存在明显更大的主视频文件。
fn has_larger_main_video(
    path: &Path,
    size: u64,
    kind: LibraryRootKind,
    strm_enabled: bool,
) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    for entry in entries.flatten() {
        let candidate = entry.path();
        if candidate == path {
            continue;
        }
        if !is_main_video_candidate(&candidate, kind, strm_enabled) {
            continue;
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&candidate) {
            if metadata.len() >= size.saturating_mul(2) {
                return true;
            }
        }
    }
    false
}

/// 小于 100 MiB 的 sample 视频才跳过；必须命中尾部发布标记，或同目录存在明显更大
/// 的主视频，不能仅凭任意 `sample` token 误伤片名含 Sample 的正常影片。
fn is_sample_video(path: &Path, size: u64, kind: LibraryRootKind, strm_enabled: bool) -> bool {
    const SAMPLE_MAX_BYTES: u64 = 100 * 1024 * 1024;
    if size >= SAMPLE_MAX_BYTES {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    if is_sample_release_marker(stem) {
        return true;
    }
    let tokens: Vec<&str> = stem
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let sample_named = tokens.len() == 1 && tokens[0].eq_ignore_ascii_case("sample")
        || tokens
            .first()
            .is_some_and(|token| token.eq_ignore_ascii_case("sample"));
    sample_named && has_larger_main_video(path, size, kind, strm_enabled)
}

/// 读取文件 `(st_dev, st_ino)` 身份（非 Unix 恒为 `None`）。
fn file_identity(metadata: &std::fs::Metadata) -> (Option<i64>, Option<i64>) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        (
            i64::try_from(metadata.dev()).ok(),
            i64::try_from(metadata.ino()).ok(),
        )
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        (None, None)
    }
}

/// 有界迭代遍历根目录：跳过全部符号链接、对每个目录重新 canonicalize 并做
/// containment 校验，命中任一预算上限即标记 `truncated` 并停止。
fn walk_library_root(
    root_path: &Path,
    kind: LibraryRootKind,
    strm_enabled: bool,
    skip_paths: &HashSet<PathBuf>,
) -> Result<WalkOutcome, EmbyError> {
    // 先去掉末尾分隔符：Unix 上带 `/` 的 symlink 根会被 `openat(O_NOFOLLOW)` 跟随。
    let root_path = crate::stream::normalize_root_path(root_path);
    // 根目录自身若被替换为 symlink/reparse point 直接拒绝（祖先 symlink 如
    // macOS `/var -> /private/var` 不受影响）。
    let root_link_metadata = std::fs::symlink_metadata(&root_path)?;
    if root_link_metadata.file_type().is_symlink()
        || crate::stream::has_reparse_point(&root_link_metadata)
    {
        return Err(EmbyError::Forbidden);
    }
    let mut canonical_root = std::fs::canonicalize(&root_path)?;
    if !std::fs::metadata(&canonical_root)?.is_dir() {
        return Err(EmbyError::BadRequest);
    }
    #[cfg(unix)]
    let (root_identity, _root_fd) = {
        use std::os::unix::fs::MetadataExt as _;
        let opened = crate::stream::open_root_dir(&root_path)?;
        let mut verified = false;
        for _ in 0..3 {
            let metadata = std::fs::metadata(&canonical_root)?;
            if metadata.dev() == opened.identity.dev && metadata.ino() == opened.identity.ino {
                verified = true;
                break;
            }
            // 打开根目录与 canonicalize 之间路径被替换：重新解析并再次比较 inode，
            // 仍不一致则 fail-closed，绝不把新目录当成旧库扫描。
            canonical_root = std::fs::canonicalize(&root_path)?;
        }
        if !verified {
            return Err(EmbyError::Forbidden);
        }
        (opened.identity, opened.fd)
    };

    let video_root = is_video_root(kind);
    let mut stack: Vec<(PathBuf, usize)> = vec![(canonical_root.clone(), 0)];
    let mut directories_visited: usize = 0;
    let mut entries_seen: usize = 0;
    let mut files: Vec<ScannedFile> = Vec::new();
    let mut traversal_errors: u64 = 0;
    let mut truncated = false;

    'walk: while let Some((directory, depth)) = stack.pop() {
        if directories_visited >= MAX_SCAN_DIRS {
            truncated = true;
            break;
        }
        directories_visited += 1;
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => {
                traversal_errors = traversal_errors.saturating_add(1);
                continue;
            }
        };
        for entry in entries {
            if entries_seen >= MAX_SCAN_ENTRIES {
                truncated = true;
                break 'walk;
            }
            entries_seen += 1;
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    traversal_errors = traversal_errors.saturating_add(1);
                    continue;
                }
            };
            let path = entry.path();
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => {
                    traversal_errors = traversal_errors.saturating_add(1);
                    continue;
                }
            };
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                // 符号链接目录（或无法解析且不像媒体文件的损坏 symlink）被跳过时计入
                // 遍历错误：子目录被替换为 symlink 会让其下条目从 seen 消失，必须阻止
                // 清理以免误删锁定标记与播放状态。指向普通文件的 symlink（含悬空的
                // `.mkv`/`.strm` 等媒体文件链接）仍按普通跳过处理，不阻断清理。
                let extension = path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(str::to_ascii_lowercase);
                let looks_like_media_file = extension
                    .as_deref()
                    .is_some_and(|extension| is_supported_extension(extension, kind, strm_enabled));
                match std::fs::metadata(&path) {
                    Ok(target) if !target.is_dir() => {}
                    Ok(_) => {
                        traversal_errors = traversal_errors.saturating_add(1);
                    }
                    Err(_) if looks_like_media_file => {}
                    Err(_) => {
                        traversal_errors = traversal_errors.saturating_add(1);
                    }
                }
                continue;
            }
            if file_type.is_dir() {
                let child_depth = depth.saturating_add(1);
                if video_root
                    && child_depth >= 2
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(is_skipped_directory_name)
                    && directory_has_main_video(&directory, kind, strm_enabled)
                {
                    continue;
                }
                if depth >= MAX_SCAN_DEPTH {
                    truncated = true;
                    continue;
                }
                let canonical = match std::fs::canonicalize(&path) {
                    Ok(canonical) => canonical,
                    Err(_) => {
                        traversal_errors = traversal_errors.saturating_add(1);
                        continue;
                    }
                };
                if !canonical.starts_with(&canonical_root) {
                    continue;
                }
                stack.push((canonical, depth + 1));
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            if video_root && is_unfinished_download_name(&path) {
                continue;
            }
            let Some(extension) = path
                .extension()
                .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
            else {
                continue;
            };
            if !is_supported_extension(&extension, kind, strm_enabled) {
                continue;
            }
            if files.len() >= MAX_SCAN_FILES {
                truncated = true;
                break 'walk;
            }
            let canonical = match std::fs::canonicalize(&path) {
                Ok(canonical) => canonical,
                Err(_) => {
                    traversal_errors = traversal_errors.saturating_add(1);
                    continue;
                }
            };
            if !canonical.starts_with(&canonical_root) {
                continue;
            }
            if video_root
                && (skip_paths.contains(&path)
                    || skip_paths.contains(&canonical)
                    || skip_paths.contains(&canonical_root.join(&path)))
            {
                continue;
            }
            if video_root
                && extension != "strm"
                && is_sample_video(&canonical, metadata.len(), kind, strm_enabled)
            {
                continue;
            }
            let (source_dev, source_ino) = file_identity(&metadata);
            files.push(ScannedFile {
                path_string: canonical.to_string_lossy().into_owned(),
                path: canonical,
                size: i64::try_from(metadata.len()).unwrap_or(i64::MAX),
                mtime: unix_mtime(&metadata),
                is_strm: extension == "strm",
                container: extension,
                source_dev,
                source_ino,
            });
        }
    }

    files.sort_by(|left, right| left.path_string.cmp(&right.path_string));
    #[cfg(unix)]
    let root_dev = i64::try_from(root_identity.dev).ok();
    #[cfg(not(unix))]
    let root_dev = None;
    Ok(WalkOutcome {
        canonical_root,
        #[cfg(unix)]
        root_identity,
        root_dev,
        files,
        traversal_errors,
        truncated,
    })
}

/// 文件名中的 `SxxExx` / `NxM` 剧集标记（字节区间与季/集号）。
#[derive(Debug, Clone, Copy)]
struct EpisodeMarker {
    start: usize,
    end: usize,
    season: i64,
    episode: i64,
}

/// 从文件主干中查找首个季/集标记（大小写不敏感，不依赖正则）。
fn find_episode_marker(stem: &str) -> Option<EpisodeMarker> {
    let bytes = stem.as_bytes();
    for (index, _) in stem.char_indices() {
        let byte = bytes[index];
        if byte == b's' || byte == b'S' {
            let mut cursor = index + 1;
            let Some(season) = read_ascii_digits(bytes, &mut cursor, 2) else {
                continue;
            };
            if cursor >= bytes.len() || (bytes[cursor] != b'e' && bytes[cursor] != b'E') {
                continue;
            }
            cursor += 1;
            let Some(episode) = read_ascii_digits(bytes, &mut cursor, 3) else {
                continue;
            };
            return Some(EpisodeMarker {
                start: index,
                end: cursor,
                season,
                episode,
            });
        }
        if !byte.is_ascii_digit() {
            continue;
        }
        // 纯数字的 `NxM` 形态若前面紧跟数字则属于更长的数字串（例如
        // `1080x720` 的尾部），不得误判为剧集标记。
        if index > 0 && bytes[index - 1].is_ascii_digit() {
            continue;
        }
        let mut cursor = index;
        let Some(season) = read_ascii_digits(bytes, &mut cursor, 2) else {
            continue;
        };
        if cursor >= bytes.len() || (bytes[cursor] != b'x' && bytes[cursor] != b'X') {
            continue;
        }
        cursor += 1;
        let Some(episode) = read_ascii_digits(bytes, &mut cursor, 3) else {
            continue;
        };
        return Some(EpisodeMarker {
            start: index,
            end: cursor,
            season,
            episode,
        });
    }
    None
}

/// 读取不超过 `max_digits` 位的 ASCII 数字；若后续仍紧跟数字则视为不匹配。
fn read_ascii_digits(bytes: &[u8], cursor: &mut usize, max_digits: usize) -> Option<i64> {
    let mut value: i64 = 0;
    let mut count = 0;
    while *cursor < bytes.len() && bytes[*cursor].is_ascii_digit() && count < max_digits {
        value = value * 10 + i64::from(bytes[*cursor] - b'0');
        *cursor += 1;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    if *cursor < bytes.len() && bytes[*cursor].is_ascii_digit() {
        return None;
    }
    Some(value)
}

/// 提取字符串中首个连续数字串（溢出时返回 None）。
fn leading_number(raw: &str) -> Option<i64> {
    let digits: String = raw
        .chars()
        .skip_while(|character| !character.is_ascii_digit())
        .take_while(|character| character.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<i64>().ok()
    }
}

/// 判断目录名是否为季目录（`Season 01` / `S01` / `Specials`）。
fn parse_season_directory_name(name: &str) -> Option<i64> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.starts_with("specials") {
        return Some(0);
    }
    if let Some(rest) = lower.strip_prefix("season") {
        return Some(leading_number(rest).unwrap_or(1));
    }
    if let Some(rest) = lower.strip_prefix('s') {
        if rest
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_digit())
        {
            return leading_number(rest);
        }
    }
    None
}

/// 由季号生成季目录名，同时也是季条目的展示标题。
fn season_directory_name(season_number: i64) -> String {
    if season_number == 0 {
        "Specials".to_owned()
    } else {
        format!("Season {season_number}")
    }
}

/// 由剧集文件路径推导出的剧集/季/集信息。
#[derive(Debug, Clone)]
struct TvFileInfo {
    season_number: i64,
    episode_number: i64,
    fallback_episode_title: String,
    /// 从单集文件名（标记前前缀）解析出的剧名；用于虚拟 Series 标题回退。
    series_title: Option<String>,
    series_dir: PathBuf,
    season_dir: PathBuf,
}

/// 从剧集文件路径推导系列目录、季目录与季/集号。
///
/// 当文件直接位于系列目录（没有季子目录）时，季条目的路径使用系列目录下的
/// 规范季名（`Season {n}` / `Specials`）作为稳定合成路径，避免与系列条目
/// 共用同一 `root_id + path`。`series_dir` 永远被钳制在配置根目录 `root` 内：
/// 若根目录自身名为 `Season 1` / `S01` / `Specials`，不会在 `root.parent()` 合成 Series。
fn derive_tv_file_info(file_path: &Path, root: &Path) -> Option<TvFileInfo> {
    let stem = file_path.file_stem()?.to_string_lossy().into_owned();
    let marker = find_episode_marker(&stem)?;
    let parent = file_path.parent()?;
    if !parent.starts_with(root) {
        return None;
    }
    let parent_name = parent
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (series_dir, season_dir) = if parse_season_directory_name(&parent_name).is_some() {
        match parent.parent() {
            Some(candidate) if candidate.starts_with(root) => {
                (candidate.to_path_buf(), parent.to_path_buf())
            }
            _ => (
                parent.to_path_buf(),
                parent.join(season_directory_name(marker.season)),
            ),
        }
    } else {
        (
            parent.to_path_buf(),
            parent.join(season_directory_name(marker.season)),
        )
    };
    let tail = clean_name(&stem[marker.end..]);
    let fallback_episode_title = if tail.is_empty() {
        clean_name(&stem)
    } else {
        tail
    };
    let prefix = clean_name(&strip_bracketed(&stem[..marker.start]));
    Some(TvFileInfo {
        season_number: marker.season,
        episode_number: marker.episode,
        fallback_episode_title,
        series_title: non_empty(Some(prefix)),
        series_dir,
        season_dir,
    })
}

/// 清理文件名文本：`.`/`_` 转空格、折叠空白并去掉首尾的空白与连字符。
fn clean_name(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut pending_space = false;
    for character in raw.chars() {
        let mapped = if character == '.' || character == '_' {
            ' '
        } else {
            character
        };
        if mapped.is_whitespace() {
            pending_space = !output.is_empty();
            continue;
        }
        if pending_space {
            output.push(' ');
            pending_space = false;
        }
        output.push(mapped);
    }
    output
        .trim_matches(|character: char| character.is_whitespace() || character == '-')
        .to_owned()
}

/// 去掉成对的 `[...]` 分组（支持嵌套；未闭合时丢弃到结尾）。
fn strip_bracketed(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut depth: usize = 0;
    for character in raw.chars() {
        match character {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => output.push(character),
            _ => {}
        }
    }
    output
}

/// 从电影文件名主干推断标题与年份：去除方括号分组后寻找 1900..=2100 的四位年份。
fn parse_movie_name(stem: &str) -> (String, Option<i64>) {
    let cleaned = clean_name(&strip_bracketed(stem));
    let bytes = cleaned.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index - start != 4 {
            continue;
        }
        let Ok(year) = cleaned[start..index].parse::<i64>() else {
            continue;
        };
        if !(1900..=2100).contains(&year) {
            continue;
        }
        let title = cleaned[..start]
            .trim_matches(|character: char| {
                character.is_whitespace()
                    || character == '-'
                    || character == '('
                    || character == '['
            })
            .to_owned();
        if !title.is_empty() {
            return (title, Some(year));
        }
    }
    (cleaned, None)
}

/// 单条目的可覆盖文本元数据（电影/剧集/单集共用）。
#[derive(Debug, Clone, Default)]
struct ItemMetadata {
    title: String,
    original_title: Option<String>,
    overview: Option<String>,
    year: Option<i64>,
    tmdb_id: Option<String>,
    imdb_id: Option<String>,
    premiere_date: Option<String>,
}

/// 剧集扫描时额外产生的系列/季元数据。
#[derive(Debug, Clone)]
struct TvExtras {
    series: ItemMetadata,
    series_has_explicit_title: bool,
    series_has_nfo_title: bool,
    series_poster_path: Option<String>,
    series_backdrop_path: Option<String>,
    season_poster_path: Option<String>,
}

/// 单个视频文件（或 `.strm`）在阻塞任务中解析出的全部内容。
#[derive(Debug, Clone)]
struct ParsedVideo {
    is_strm: bool,
    container: String,
    duration_ticks: Option<i64>,
    streams: Vec<MediaStream>,
    chapters: Vec<Chapter>,
    markers: Markers,
    etag: String,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    metadata: ItemMetadata,
    tv: Option<TvExtras>,
    /// 本次解析生效的剧集季/集号（单集 NFO 的 `<season>/<episode>` 可覆盖文件名）。
    tv_season_number: Option<i64>,
    tv_episode_number: Option<i64>,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.and_then(|text| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

fn movie_metadata(stem: &str, nfo: Option<&NfoMetadata>) -> ItemMetadata {
    let (mut title, mut year) = parse_movie_name(stem);
    let mut metadata = ItemMetadata::default();
    if let Some(nfo) = nfo {
        if let Some(value) = non_empty(nfo.title.clone()) {
            title = value;
        }
        if let Some(value) = nfo.year {
            year = Some(value);
        }
        metadata.original_title = non_empty(nfo.original_title.clone());
        metadata.overview = non_empty(nfo.plot.clone());
        metadata.tmdb_id = non_empty(nfo.tmdb_id.clone());
        metadata.imdb_id = non_empty(nfo.imdb_id.clone());
        metadata.premiere_date = non_empty(nfo.premiered.clone());
    }
    if title.trim().is_empty() {
        title = clean_name(stem);
    }
    if title.trim().is_empty() {
        title = "Untitled".to_owned();
    }
    metadata.title = title;
    metadata.year = year;
    metadata
}

fn episode_metadata(nfo: Option<&NfoMetadata>, tv: &TvFileInfo) -> ItemMetadata {
    let mut metadata = ItemMetadata::default();
    let mut title = tv.fallback_episode_title.clone();
    if let Some(nfo) = nfo {
        if let Some(value) = non_empty(nfo.title.clone()) {
            title = value;
        }
        metadata.original_title = non_empty(nfo.original_title.clone());
        metadata.overview = non_empty(nfo.plot.clone());
        metadata.year = nfo.year;
        metadata.tmdb_id = non_empty(nfo.tmdb_id.clone());
        metadata.imdb_id = non_empty(nfo.imdb_id.clone());
        metadata.premiere_date = non_empty(nfo.premiered.clone());
    }
    if title.trim().is_empty() {
        title = "Untitled".to_owned();
    }
    metadata.title = title;
    metadata
}

#[cfg(test)]
static TVSHOW_NFO_READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 剧集级元数据与“标题是否来自 tvshow.nfo/单集文件名”的显式性标记。
#[derive(Debug, Clone)]
struct SeriesMetadata {
    metadata: ItemMetadata,
    explicit_title: bool,
    nfo_title: bool,
}

/// 读取可选 NFO：仅 `NotFound` 视为“不存在”，权限/IO/超限等错误必须上抛，避免
/// 增量扫描把读取失败误判为 NFO 被删除而覆盖旧元数据。
fn read_optional_nfo(root: &Path, path: &Path) -> Result<Option<NfoMetadata>, EmbyError> {
    match read_nfo_file_contained(root, path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(EmbyError::NotFound) => Ok(None),
        Err(EmbyError::Io(error)) => Err(EmbyError::Io(error)),
        Err(EmbyError::BadRequest) => Err(EmbyError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "NFO file is invalid or exceeds 256 KiB",
        ))),
        Err(error) => Err(EmbyError::Io(std::io::Error::other(format!(
            "NFO read failed: {error}"
        )))),
    }
}

fn series_metadata(
    series_dir: &Path,
    root: &Path,
    fallback_title: Option<&str>,
) -> Result<SeriesMetadata, EmbyError> {
    #[cfg(test)]
    TVSHOW_NFO_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nfo = read_optional_nfo(root, &series_dir.join("tvshow.nfo"))?;
    let directory_name = series_dir
        .file_name()
        .map(|name| clean_name(&name.to_string_lossy()))
        .unwrap_or_default();
    let nfo_title_value = nfo.as_ref().and_then(|nfo| non_empty(nfo.title.clone()));
    let has_nfo_title = nfo_title_value.is_some();
    let fallback_title = non_empty(fallback_title.map(str::to_owned));
    let explicit_title = has_nfo_title || fallback_title.is_some();
    let title = nfo_title_value.or(fallback_title).unwrap_or(directory_name);
    let mut metadata = ItemMetadata {
        title,
        ..ItemMetadata::default()
    };
    if let Some(nfo) = nfo.as_ref() {
        metadata.original_title = non_empty(nfo.original_title.clone());
        metadata.overview = non_empty(nfo.plot.clone());
        metadata.year = nfo.year;
        metadata.tmdb_id = non_empty(nfo.tmdb_id.clone());
        metadata.imdb_id = non_empty(nfo.imdb_id.clone());
        metadata.premiere_date = non_empty(nfo.premiered.clone());
    }
    if metadata.title.trim().is_empty() {
        metadata.title = "Untitled".to_owned();
    }
    Ok(SeriesMetadata {
        metadata,
        explicit_title,
        nfo_title: has_nfo_title,
    })
}

/// 本地图片发现结果。
struct LocalImages {
    poster: Option<String>,
    backdrop: Option<String>,
}

/// 仅接受根目录内的普通非符号链接文件，返回其 canonical 路径字符串。
fn find_contained_file(root: &Path, candidate: &Path) -> Option<String> {
    // fd-relative 打开即完成“根目录/中间目录/叶子均非 symlink 且为普通文件”校验。
    crate::stream::open_contained_handle(root, candidate).ok()?;
    let canonical = std::fs::canonicalize(candidate).ok()?;
    let canonical_root = std::fs::canonicalize(root).ok()?;
    if canonical == canonical_root || !canonical.starts_with(&canonical_root) {
        return None;
    }
    Some(canonical.to_string_lossy().into_owned())
}

fn discover_image(directory: &Path, names: &[String], root: &Path) -> Option<String> {
    for name in names {
        for extension in IMAGE_EXTENSIONS {
            let candidate = directory.join(format!("{name}.{extension}"));
            if let Some(path) = find_contained_file(root, &candidate) {
                return Some(path);
            }
        }
    }
    None
}

/// 海报候选顺序：`<stem>-poster`、`poster`、`folder`、`cover`（每个按扩展名优先）。
fn discover_poster(directory: &Path, stem: Option<&str>, root: &Path) -> Option<String> {
    let mut names: Vec<String> = Vec::new();
    if let Some(stem) = stem {
        names.push(format!("{stem}-poster"));
    }
    names.extend(["poster", "folder", "cover"].map(str::to_owned));
    discover_image(directory, &names, root)
}

/// 背景图候选顺序：`<stem>-fanart`、`<stem>-backdrop`、`fanart`、`backdrop`。
fn discover_backdrop(directory: &Path, stem: Option<&str>, root: &Path) -> Option<String> {
    let mut names: Vec<String> = Vec::new();
    if let Some(stem) = stem {
        names.push(format!("{stem}-fanart"));
        names.push(format!("{stem}-backdrop"));
    }
    names.extend(["fanart", "backdrop"].map(str::to_owned));
    discover_image(directory, &names, root)
}

fn discover_album_images(directory: &Path, root: &Path) -> LocalImages {
    let poster = discover_image(
        directory,
        &["cover".to_owned(), "folder".to_owned(), "poster".to_owned()],
        root,
    );
    let backdrop = discover_backdrop(directory, None, root);
    LocalImages { poster, backdrop }
}

/// `sha256("path|size|mtime")` 十六进制摘要截断为 32 字符。
fn compute_etag(path: &str, size: i64, mtime: i64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{path}|{size}|{mtime}").as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex.truncate(32);
    hex
}

/// 追加已发现的本地外挂字幕流，并保持既有持久化字幕索引稳定。
///
/// 与 router 的读时两阶段分配一致：先为仍在磁盘上的既有本地字幕预留其旧索引
/// （`< MANAGED_SUBTITLE_INDEX_BASE` 且未与内嵌流/其它已预留索引冲突），再从内嵌流
/// 最大索引 + 1 起为新增字幕分配未占用索引；到达上界立即停止并告警。
fn append_local_subtitle_streams(
    streams: &mut Vec<MediaStream>,
    existing: Option<&LibraryItem>,
    file: &ScannedFile,
    canonical_root: &Path,
) -> Result<(), EmbyError> {
    let discovered = discover_subtitles(&file.path, canonical_root).map_err(EmbyError::Io)?;
    let existing_local: HashMap<&str, i64> = existing
        .map(|item| {
            item.media_streams
                .iter()
                .filter(|stream| {
                    stream.stream_type == MediaStreamType::Subtitle && stream.is_external
                })
                .filter_map(|stream| {
                    stream
                        .external_path
                        .as_deref()
                        .map(|path| (path, stream.index))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut used: HashSet<i64> = streams.iter().map(|stream| stream.index).collect();
    let mut next_index = streams
        .iter()
        .map(|stream| stream.index)
        .max()
        .map_or(0, |index| index.saturating_add(1));
    let mut assigned: Vec<Option<i64>> = vec![None; discovered.len()];
    // 阶段一：预留仍存在的旧字幕索引。
    for (slot, subtitle) in discovered.iter().enumerate() {
        if let Some(&old_index) = existing_local.get(subtitle.path.as_str()) {
            if old_index < crate::router::MANAGED_SUBTITLE_INDEX_BASE && used.insert(old_index) {
                assigned[slot] = Some(old_index);
            }
        }
    }
    // 阶段二：为新增字幕分配未占用索引；严格上界保护，绝不 saturating_add 死循环。
    for assigned_slot in &mut assigned {
        if assigned_slot.is_some() {
            continue;
        }
        while next_index < crate::router::MANAGED_SUBTITLE_INDEX_BASE && used.contains(&next_index)
        {
            next_index = next_index.saturating_add(1);
        }
        if next_index >= crate::router::MANAGED_SUBTITLE_INDEX_BASE {
            tracing::warn!(
                path = %file.path_string,
                "local subtitle stream index limit reached; skipping remaining subtitle streams"
            );
            break;
        }
        let index = next_index;
        next_index = next_index.saturating_add(1);
        used.insert(index);
        *assigned_slot = Some(index);
    }
    for (subtitle, index) in discovered.into_iter().zip(assigned) {
        let Some(index) = index else {
            continue;
        };
        let mut stream =
            MediaStream::new(index, MediaStreamType::Subtitle, subtitle.format.clone());
        stream.language = subtitle.language;
        stream.title = subtitle.title;
        stream.is_default = subtitle.is_default;
        stream.is_forced = subtitle.is_forced;
        stream.is_external = true;
        stream.external_path = Some(subtitle.path);
        stream.subtitle_format = Some(subtitle.format);
        streams.push(stream);
    }
    Ok(())
}

/// 在阻塞任务中解析单个视频文件：`.strm` 仅校验主机白名单，其余通过
/// [`probe_contained_file`] 复用已打开句柄探测；随后补齐 NFO、外挂字幕、本地
/// 海报/背景图与剧集层级元数据。绝不访问网络。
///
/// 任何读取/权限/containment/内容错误都返回 `Err`，调用方必须保留旧条目，绝不把失败
/// 当成空媒体覆盖入库；其中 I/O/权限/containment 等瞬时错误计入 `file_errors` 阻止清理，
/// 非法内容（`BadRequest`）只保留候选路径而不全局阻断清理。
fn parse_video_file(
    file: &ScannedFile,
    tv: Option<&TvFileInfo>,
    series_meta: Option<&SeriesMetadata>,
    canonical_root: &Path,
    allowed_hosts: &[String],
    existing: Option<&LibraryItem>,
) -> Result<ParsedVideo, EmbyError> {
    let Some(directory) = file.path.parent() else {
        return Err(EmbyError::BadRequest);
    };
    let stem = file
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();

    let (container, duration_ticks, mut streams, chapters, markers) = if file.is_strm {
        let target = match read_strm_file_contained(canonical_root, &file.path, allowed_hosts) {
            Ok(target) => target,
            Err(error) => {
                // 区分 I/O/权限/containment 失败与非法 `.strm` 内容：前者是可能瞬时的
                // 文件系统错误（计入 file_errors 阻止清理），后者是内容错误（仅保留候选
                // 路径，不全局阻断清理）；两者都返回 Err 并由调用方保留旧条目。
                return Err(match error {
                    crate::strm::StrmError::Io(error) => EmbyError::Io(error),
                    crate::strm::StrmError::NotRegular => EmbyError::Forbidden,
                    crate::strm::StrmError::TooLarge
                    | crate::strm::StrmError::InvalidUtf8
                    | crate::strm::StrmError::InvalidContent
                    | crate::strm::StrmError::HostNotAllowed
                    | crate::strm::StrmError::InvalidAllowedHost => EmbyError::BadRequest,
                });
            }
        };
        let container = target
            .container
            .map(|container| container.trim().to_ascii_lowercase())
            .filter(|container| !container.is_empty())
            .unwrap_or_else(|| "strm".to_owned());
        (container, None, Vec::new(), Vec::new(), Markers::default())
    } else {
        // 打开/读取/containment 失败返回 Err（由调用方计入 file_errors 并保留旧行）；
        // 只有容器内容畸形才会得到带默认值的 ProbeResult。
        let probe = probe_contained_file(canonical_root, &file.path, &file.container)?;
        (
            file.container.clone(),
            probe.duration_ticks,
            probe.streams,
            probe.chapters,
            probe.markers,
        )
    };

    append_local_subtitle_streams(&mut streams, existing, file, canonical_root)?;

    let etag = compute_etag(&file.path_string, file.size, file.mtime);

    if let Some(tv) = tv {
        let episode_nfo =
            read_optional_nfo(canonical_root, &directory.join(format!("{stem}.nfo")))?;
        let metadata = episode_metadata(episode_nfo.as_ref(), tv);
        let is_locked = existing.is_some_and(|item| item.metadata_locked);
        let season_number = if is_locked {
            existing
                .and_then(|item| item.season_number)
                .unwrap_or(tv.season_number)
        } else {
            episode_nfo
                .as_ref()
                .and_then(|nfo| nfo.season)
                .unwrap_or(tv.season_number)
        };
        let episode_number = if is_locked {
            existing
                .and_then(|item| item.episode_number)
                .unwrap_or(tv.episode_number)
        } else {
            episode_nfo
                .as_ref()
                .and_then(|nfo| nfo.episode)
                .unwrap_or(tv.episode_number)
        };
        let series = match series_meta {
            Some(series) => series.clone(),
            None => series_metadata(&tv.series_dir, canonical_root, tv.series_title.as_deref())?,
        };
        let extras = TvExtras {
            series: series.metadata,
            series_has_explicit_title: series.explicit_title,
            series_has_nfo_title: series.nfo_title,
            series_poster_path: discover_poster(&tv.series_dir, None, canonical_root),
            series_backdrop_path: discover_backdrop(&tv.series_dir, None, canonical_root),
            season_poster_path: discover_poster(&tv.season_dir, None, canonical_root),
        };
        return Ok(ParsedVideo {
            is_strm: file.is_strm,
            container,
            duration_ticks,
            streams,
            chapters,
            markers,
            etag,
            poster_path: discover_poster(directory, Some(&stem), canonical_root),
            backdrop_path: discover_backdrop(directory, Some(&stem), canonical_root),
            metadata,
            tv: Some(extras),
            tv_season_number: Some(season_number),
            tv_episode_number: Some(episode_number),
        });
    }

    let stem_nfo = read_optional_nfo(canonical_root, &directory.join(format!("{stem}.nfo")))?;
    let movie_nfo = if stem_nfo.is_some() {
        stem_nfo
    } else {
        read_optional_nfo(canonical_root, &directory.join("movie.nfo"))?
    };
    let metadata = movie_metadata(&stem, movie_nfo.as_ref());
    Ok(ParsedVideo {
        is_strm: file.is_strm,
        container,
        duration_ticks,
        streams,
        chapters,
        markers,
        etag,
        poster_path: discover_poster(directory, Some(&stem), canonical_root),
        backdrop_path: discover_backdrop(directory, Some(&stem), canonical_root),
        metadata,
        tv: None,
        tv_season_number: None,
        tv_episode_number: None,
    })
}

/// 音频扩展名到 Emby 编码名的映射。
fn audio_codec(container: &str) -> &'static str {
    match container {
        "flac" => "flac",
        "mp3" => "mp3",
        "m4a" => "aac",
        "opus" => "opus",
        "ogg" => "vorbis",
        "wav" => "pcm_s16le",
        _ => "unknown",
    }
}

/// 扫描过程中的可变状态：已有条目快照、已见路径集合、层级 ID 缓存与统计。
struct ScanContext<'a> {
    library: &'a LibraryRepo,
    root_id: i64,
    existing: HashMap<String, LibraryItem>,
    seen: HashSet<String>,
    series_ids: HashMap<String, i64>,
    season_ids: HashMap<String, i64>,
    album_ids: HashMap<String, i64>,
    series_metadata_cache: HashMap<PathBuf, SeriesMetadata>,
    /// 通过同盘 inode 继承更新过路径的条目 ID：必须强制走 persist 重算父级与季集号。
    inode_moved_ids: HashSet<i64>,
    /// 托管媒体根（`{data_dir}/media`）：用于精确区分托管封面与源目录本地封面。
    managed_media_dir: Option<PathBuf>,
    stats: ScanStats,
    /// 叶子条目草稿缓冲：攒满 `LIBRARY_UPSERT_BATCH_SIZE` 或扫描结束时一次性批量 upsert。
    pending_leaves: Vec<NewLibraryItem>,
}

impl ScanContext<'_> {
    /// 立即 upsert 一个条目（父条目：剧集/季/专辑/目录书）并按「不存在 → added /
    /// 内容变化 → updated」计数，返回其 ID 供子条目引用。
    async fn upsert(&mut self, draft: &NewLibraryItem) -> Result<i64, EmbyError> {
        let previous = self.existing.get(&draft.path).cloned();
        let item = self.library.upsert_item(draft).await?;
        self.record_upserted(previous, item.clone());
        Ok(item.id)
    }

    /// 缓冲一个叶子条目（电影/单集/音频曲目/单文件有声书），由 [`Self::flush_leaves`]
    /// 批量写入；父条目已在入队前完成 upsert，`parent_id` 有效。
    fn queue_leaf(&mut self, draft: NewLibraryItem) {
        self.pending_leaves.push(draft);
    }

    /// 批量写入缓冲的叶子条目，并按输入顺序更新统计、`seen` 与 `existing`。
    async fn flush_leaves(&mut self) -> Result<(), EmbyError> {
        if self.pending_leaves.is_empty() {
            return Ok(());
        }
        let drafts = std::mem::take(&mut self.pending_leaves);
        let items = self.library.upsert_items_batch(&drafts).await?;
        for (draft, item) in drafts.iter().zip(items) {
            let previous = self.existing.get(&draft.path).cloned();
            self.record_upserted(previous, item);
        }
        Ok(())
    }

    fn record_upserted(&mut self, previous: Option<LibraryItem>, item: LibraryItem) {
        match previous {
            None => self.stats.items_added = self.stats.items_added.saturating_add(1),
            Some(previous) if previous != item => {
                self.stats.items_updated = self.stats.items_updated.saturating_add(1);
            }
            Some(_) => {}
        }
        self.seen.insert(item.path.clone());
        self.existing.insert(item.path.clone(), item);
    }
}

fn build_movie_draft(
    root_id: i64,
    path: &str,
    parsed: &ParsedVideo,
    file: &ScannedFile,
) -> NewLibraryItem {
    let mut item = NewLibraryItem::new(
        root_id,
        LibraryItemType::Movie,
        parsed.metadata.title.clone(),
        path,
    );
    item.sort_title = parsed.metadata.title.trim().to_lowercase();
    item.original_title = parsed.metadata.original_title.clone();
    item.overview = parsed.metadata.overview.clone();
    item.year = parsed.metadata.year;
    item.premiere_date = parsed.metadata.premiere_date.clone();
    item.tmdb_id = parsed.metadata.tmdb_id.clone();
    item.imdb_id = parsed.metadata.imdb_id.clone();
    item.is_strm = parsed.is_strm;
    item.container = Some(parsed.container.clone());
    item.file_size = Some(file.size);
    item.file_mtime = Some(file.mtime);
    item.duration_ticks = parsed.duration_ticks;
    item.media_streams = parsed.streams.clone();
    item.chapters = parsed.chapters.clone();
    item.markers = parsed.markers;
    item.poster_path = parsed.poster_path.clone();
    item.backdrop_path = parsed.backdrop_path.clone();
    item.poster_url = None;
    item.backdrop_url = None;
    item.etag = Some(parsed.etag.clone());
    item.source_dev = file.source_dev;
    item.source_ino = file.source_ino;
    item
}

fn build_episode_draft(
    root_id: i64,
    path: &str,
    parsed: &ParsedVideo,
    file: &ScannedFile,
    season_id: i64,
    season_number: i64,
    episode_number: i64,
) -> NewLibraryItem {
    let mut item = NewLibraryItem::new(
        root_id,
        LibraryItemType::Episode,
        parsed.metadata.title.clone(),
        path,
    );
    item.sort_title = parsed.metadata.title.trim().to_lowercase();
    item.parent_id = Some(season_id);
    item.season_number = Some(season_number);
    item.episode_number = Some(episode_number);
    item.original_title = parsed.metadata.original_title.clone();
    item.overview = parsed.metadata.overview.clone();
    item.year = parsed.metadata.year;
    item.premiere_date = parsed.metadata.premiere_date.clone();
    item.tmdb_id = parsed.metadata.tmdb_id.clone();
    item.imdb_id = parsed.metadata.imdb_id.clone();
    item.is_strm = parsed.is_strm;
    item.container = Some(parsed.container.clone());
    item.file_size = Some(file.size);
    item.file_mtime = Some(file.mtime);
    item.duration_ticks = parsed.duration_ticks;
    item.media_streams = parsed.streams.clone();
    item.chapters = parsed.chapters.clone();
    item.markers = parsed.markers;
    item.poster_path = parsed.poster_path.clone();
    item.backdrop_path = parsed.backdrop_path.clone();
    item.poster_url = None;
    item.backdrop_url = None;
    item.etag = Some(parsed.etag.clone());
    item.source_dev = file.source_dev;
    item.source_ino = file.source_ino;
    item
}

fn build_series_draft(
    root_id: i64,
    path: &str,
    series: &ItemMetadata,
    poster_path: Option<&str>,
    backdrop_path: Option<&str>,
) -> NewLibraryItem {
    let mut item =
        NewLibraryItem::new(root_id, LibraryItemType::Series, series.title.clone(), path);
    item.sort_title = series.title.trim().to_lowercase();
    item.original_title = series.original_title.clone();
    item.overview = series.overview.clone();
    item.year = series.year;
    item.premiere_date = series.premiere_date.clone();
    item.tmdb_id = series.tmdb_id.clone();
    item.imdb_id = series.imdb_id.clone();
    item.poster_path = poster_path.map(str::to_owned);
    item.backdrop_path = backdrop_path.map(str::to_owned);
    item
}

fn build_season_draft(
    root_id: i64,
    path: &str,
    season_number: i64,
    poster_path: Option<&str>,
    series_id: i64,
) -> NewLibraryItem {
    let mut item = NewLibraryItem::new(
        root_id,
        LibraryItemType::Season,
        season_directory_name(season_number),
        path,
    );
    item.parent_id = Some(series_id);
    item.season_number = Some(season_number);
    item.poster_path = poster_path.map(str::to_owned);
    item
}

/// 视频候选是否可因大小与修改时间未变化而跳过；剧集还要求系列/季条目仍存在。
fn video_is_unchanged(
    context: &ScanContext<'_>,
    file: &ScannedFile,
    tv: Option<&TvFileInfo>,
    series_path: Option<&str>,
    season_path: Option<&str>,
) -> bool {
    let Some(existing) = context.existing.get(&file.path_string) else {
        return false;
    };
    let expected_type = if tv.is_some() {
        LibraryItemType::Episode
    } else {
        LibraryItemType::Movie
    };
    if existing.item_type != expected_type {
        return false;
    }
    if existing.file_size != Some(file.size) || existing.file_mtime != Some(file.mtime) {
        return false;
    }
    if existing.missing_since.is_some() {
        return false;
    }
    match tv {
        Some(_) => {
            series_path.is_some_and(|path| context.existing.contains_key(path))
                && season_path.is_some_and(|path| context.existing.contains_key(path))
        }
        None => true,
    }
}

fn music_is_unchanged(context: &ScanContext<'_>, file: &ScannedFile, album_path: &str) -> bool {
    let Some(existing) = context.existing.get(&file.path_string) else {
        return false;
    };
    existing.item_type == LibraryItemType::Audio
        && existing.file_size == Some(file.size)
        && existing.file_mtime == Some(file.mtime)
        && context.existing.contains_key(album_path)
}

/// 从已有锁定条目或显式季/集号合成 `TvFileInfo`（野生文件名无 SxxExx 时仍可归组）。
fn synthesize_tv_info(
    file: &Path,
    root: &Path,
    season: i64,
    episode: i64,
    fallback_title: String,
) -> Option<TvFileInfo> {
    let parent = file.parent()?;
    if !parent.starts_with(root) {
        return None;
    }
    let parent_name = parent
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (series_dir, season_dir) = if parse_season_directory_name(&parent_name).is_some() {
        match parent.parent() {
            Some(candidate) if candidate.starts_with(root) => {
                (candidate.to_path_buf(), parent.to_path_buf())
            }
            _ => (
                parent.to_path_buf(),
                parent.join(season_directory_name(season)),
            ),
        }
    } else {
        (
            parent.to_path_buf(),
            parent.join(season_directory_name(season)),
        )
    };
    Some(TvFileInfo {
        season_number: season,
        episode_number: episode,
        fallback_episode_title: fallback_title,
        series_title: None,
        series_dir,
        season_dir,
    })
}

/// 混合根单文件分类：`None` = 电影，`Some(TvFileInfo)` = 剧集单集。
///
/// 优先级：① 已有 `metadata_locked = 1` 条目保持原类型；② 本地 `.nfo`
/// （`<movie>` / `<episodedetails>`）；③ `derive_tv_file_info` 命中 `SxxExx`/`NxM`；
/// ④ 明确季目录 / 动漫集数标记。绝不单独信任 `recognize_path` 的启发式
/// `media_type == Tv`（纯数字片名、方括号年份/分辨率都会被它误判）。
fn classify_mixed_video(
    context: &ScanContext<'_>,
    canonical_root: &Path,
    file: &ScannedFile,
) -> Option<TvFileInfo> {
    if let Some(existing) = context.existing.get(&file.path_string) {
        if existing.metadata_locked {
            match existing.item_type {
                LibraryItemType::Movie => return None,
                LibraryItemType::Episode => {
                    if let Some(mut info) = derive_tv_file_info(&file.path, canonical_root) {
                        if let (Some(season), Some(episode)) =
                            (existing.season_number, existing.episode_number)
                        {
                            info.season_number = season;
                            info.episode_number = episode;
                        }
                        return Some(info);
                    }
                    let season = existing.season_number.unwrap_or(1);
                    let episode = existing.episode_number.unwrap_or(1);
                    return synthesize_tv_info(
                        &file.path,
                        canonical_root,
                        season,
                        episode,
                        existing.title.clone(),
                    );
                }
                _ => {}
            }
        }
    }
    let directory = file.path.parent()?;
    let stem = file
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nfo = read_optional_nfo(canonical_root, &directory.join(format!("{stem}.nfo")))
        .ok()
        .flatten()
        .or_else(|| {
            read_optional_nfo(canonical_root, &directory.join("movie.nfo"))
                .ok()
                .flatten()
        });
    if let Some(nfo) = nfo.as_ref() {
        if nfo.kind == Some(NfoKind::Movie) {
            return None;
        }
    }
    let nfo_season = nfo.as_ref().and_then(|nfo| nfo.season);
    let nfo_episode = nfo.as_ref().and_then(|nfo| nfo.episode);
    // 先尝试文件名里的 SxxExx / NxM 标记，避免 `Show.1x02.mkv` 被 recognize_path
    // 的 Movie 结论提前短路。
    if let Some(mut info) = derive_tv_file_info(&file.path, canonical_root) {
        if let Some(season) = nfo_season {
            info.season_number = season;
        }
        if let Some(episode) = nfo_episode {
            info.episode_number = episode;
        }
        return Some(info);
    }
    let relative = file.path.strip_prefix(canonical_root).unwrap_or(&file.path);
    let relative_path = relative.to_string_lossy().replace('\\', "/");
    let meta = recognize_path(&relative_path, &CustomWordRules::empty());
    let parent_season = directory
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parse_season_directory_name);
    let nfo_episode_details = nfo
        .as_ref()
        .is_some_and(|nfo| nfo.kind == Some(NfoKind::Episode));
    let explicit_anime_episode = meta.is_anime
        && meta.begin_episode.is_some()
        && !(stem.len() < 5 && stem.chars().all(|character| character.is_ascii_digit()));
    if !nfo_episode_details && parent_season.is_none() && !explicit_anime_episode {
        return None;
    }
    let season = nfo_season
        .or(parent_season)
        .or(meta.begin_season)
        .unwrap_or(1);
    let episode = nfo_episode.or(meta.begin_episode).unwrap_or(1);
    let title = nfo
        .as_ref()
        .and_then(|nfo| non_empty(nfo.title.clone()))
        .unwrap_or_else(|| clean_name(&stem));
    let mut info = synthesize_tv_info(&file.path, canonical_root, season, episode, title)?;
    info.series_title = non_empty(Some(meta.name.clone()));
    Some(info)
}

/// 已有 `metadata_locked = 1` 条目在电影库/剧集库根下的分类保持。
///
/// 返回 `None` 表示无锁定条目；`Some(None)` 表示锁定为电影；`Some(Some(tv))` 表示锁定为剧集。
fn locked_tv_info(
    context: &ScanContext<'_>,
    file: &ScannedFile,
    canonical_root: &Path,
) -> Option<Option<TvFileInfo>> {
    let existing = context.existing.get(&file.path_string)?;
    if !existing.metadata_locked {
        return None;
    }
    match existing.item_type {
        LibraryItemType::Movie => Some(None),
        LibraryItemType::Episode => {
            if let Some(mut info) = derive_tv_file_info(&file.path, canonical_root) {
                if let (Some(season), Some(episode)) =
                    (existing.season_number, existing.episode_number)
                {
                    info.season_number = season;
                    info.episode_number = episode;
                }
                Some(Some(info))
            } else {
                let season = existing.season_number.unwrap_or(1);
                let episode = existing.episode_number.unwrap_or(1);
                synthesize_tv_info(
                    &file.path,
                    canonical_root,
                    season,
                    episode,
                    existing.title.clone(),
                )
                .map(Some)
            }
        }
        _ => None,
    }
}

/// 从已有条目的父链推断 series 级 TMDB 剧集 ID。
///
/// 单集行自身的 `tmdb_id` 默认来自单集 NFO，不能当作 Series 主键；仅当单集已被
/// 手动识别锁定（其 tmdb_id 表示显式指定的剧集 TMDB）时才允许采用。
fn existing_series_tmdb(context: &ScanContext<'_>, path: &str) -> Option<String> {
    let existing = context.existing.get(path)?;
    if existing.metadata_locked {
        if let Some(tmdb) = existing
            .tmdb_id
            .clone()
            .filter(|value| !value.trim().is_empty())
        {
            return Some(tmdb);
        }
    }
    let mut parent_id = existing.parent_id;
    let mut depth = 0;
    while let Some(pid) = parent_id {
        depth += 1;
        if depth > 4 {
            break;
        }
        let Some(parent) = context.existing.values().find(|item| item.id == pid) else {
            break;
        };
        if matches!(
            parent.item_type,
            LibraryItemType::Series | LibraryItemType::Season
        ) {
            if let Some(tmdb) = parent
                .tmdb_id
                .clone()
                .filter(|value| !value.trim().is_empty())
            {
                return Some(tmdb);
            }
        }
        parent_id = parent.parent_id;
    }
    None
}

/// 本次扫描用于虚拟 Series 归并的 series 级 TMDB：锁定单集 > `tvshow.nfo` >
/// 既有父 Series（不含未锁定单集 NFO 的 `<tmdbid>`）。
fn effective_series_tmdb(
    context: &ScanContext<'_>,
    existing_leaf: Option<&LibraryItem>,
    file_path: &str,
    extras: &TvExtras,
) -> Option<String> {
    if let Some(locked) = existing_leaf
        .filter(|item| item.metadata_locked)
        .and_then(|item| item.tmdb_id.clone())
        .filter(|value| !value.trim().is_empty())
    {
        return Some(locked);
    }
    extras
        .series
        .tmdb_id
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| existing_series_tmdb(context, file_path))
}

fn artwork_path_is_source_local(
    canonical_root: &Path,
    managed_media_dir: Option<&Path>,
    path: Option<&str>,
) -> bool {
    let Some(path) = path else {
        return false;
    };
    if managed_media_dir
        .is_some_and(|managed| crate::managed::is_managed_artwork_path(managed, path))
    {
        return false;
    }
    Path::new(path).starts_with(canonical_root)
}

/// 计算某个封面变体的生效路径：`metadata_locked` 只冻结托管封面；源目录本地
/// 封面允许随同盘移动/重扫更新，新路径缺失时清空旧本地路径。
fn resolved_artwork_path(
    canonical_root: &Path,
    managed_media_dir: Option<&Path>,
    existing_locked: bool,
    existing_path: Option<&str>,
    discovered: Option<&str>,
) -> Option<String> {
    if existing_locked {
        if existing_path.is_none()
            || artwork_path_is_source_local(canonical_root, managed_media_dir, existing_path)
        {
            discovered.map(str::to_owned)
        } else {
            existing_path.map(str::to_owned)
        }
    } else if let Some(discovered) = discovered {
        Some(discovered.to_owned())
    } else if artwork_path_is_source_local(canonical_root, managed_media_dir, existing_path) {
        None
    } else {
        existing_path.map(str::to_owned)
    }
}

/// 合并当前扫描的 series 级元数据与既有（未锁定）Series：显式 tvshow/文件名标题
/// 可更新，缺失字段保留既有值，绝不把下载包/库根目录名固化成虚拟 Series 标题。
fn resolved_series_metadata(
    existing: Option<&LibraryItem>,
    extras: &TvExtras,
    effective_tmdb: Option<&str>,
    is_virtual: bool,
) -> ItemMetadata {
    let mut metadata = extras.series.clone();
    if let Some(existing) = existing {
        if existing.metadata_locked {
            metadata.title = existing.title.clone();
            metadata.original_title = existing.original_title.clone();
            metadata.overview = existing.overview.clone();
            metadata.year = existing.year;
            metadata.premiere_date = existing.premiere_date.clone();
            metadata.tmdb_id = existing.tmdb_id.clone();
            metadata.imdb_id = existing.imdb_id.clone();
            return metadata;
        }
        // 未锁定虚拟 Series 的标题可能来自 TMDB 刮削（比文件名更权威）；只有 tvshow.nfo
        // 的显式标题才允许覆盖它，单集文件名前缀只在首次创建/非虚拟目录剧集时采用。
        let use_scanned_title =
            extras.series_has_nfo_title || (!is_virtual && extras.series_has_explicit_title);
        if !use_scanned_title {
            metadata.title = existing.title.clone();
        }
        if metadata.original_title.is_none() {
            metadata.original_title = existing.original_title.clone();
        }
        if metadata.overview.is_none() {
            metadata.overview = existing.overview.clone();
        }
        if metadata.year.is_none() {
            metadata.year = existing.year;
        }
        if metadata.premiere_date.is_none() {
            metadata.premiere_date = existing.premiere_date.clone();
        }
        if metadata.imdb_id.is_none() {
            metadata.imdb_id = existing.imdb_id.clone();
        }
    } else if is_virtual && !extras.series_has_explicit_title {
        metadata.title = "Untitled".to_owned();
    }
    if let Some(tmdb) = effective_tmdb.filter(|value| !value.trim().is_empty()) {
        metadata.tmdb_id = Some(tmdb.to_owned());
    } else if metadata
        .tmdb_id
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        metadata.tmdb_id = existing.and_then(|item| item.tmdb_id.clone());
    }
    if metadata.title.trim().is_empty() {
        metadata.title = "Untitled".to_owned();
    }
    metadata
}

/// 计算剧集父节点路径：拥有 TMDB ID 时归并到虚拟节点，否则沿用目录聚合。
fn tv_paths(
    tv: Option<&TvFileInfo>,
    tmdb_id: Option<&str>,
    _canonical_root: &Path,
) -> (Option<String>, Option<String>) {
    match tv {
        None => (None, None),
        Some(info) => {
            if let Some(tmdb_id) = tmdb_id.filter(|value| !value.trim().is_empty()) {
                (
                    Some(virtual_series_path(tmdb_id)),
                    Some(virtual_season_path(tmdb_id, info.season_number)),
                )
            } else {
                (
                    Some(info.series_dir.to_string_lossy().into_owned()),
                    Some(info.season_dir.to_string_lossy().into_owned()),
                )
            }
        }
    }
}

fn series_draft_from_existing(root_id: i64, existing: &LibraryItem) -> NewLibraryItem {
    let mut item = NewLibraryItem::new(
        root_id,
        LibraryItemType::Series,
        existing.title.clone(),
        existing.path.clone(),
    );
    item.sort_title = existing.sort_title.clone();
    item.original_title = existing.original_title.clone();
    item.overview = existing.overview.clone();
    item.year = existing.year;
    item.premiere_date = existing.premiere_date.clone();
    item.tmdb_id = existing.tmdb_id.clone();
    item.imdb_id = existing.imdb_id.clone();
    item.poster_path = existing.poster_path.clone();
    item.backdrop_path = existing.backdrop_path.clone();
    item
}

/// 外挂字幕签名（忽略 index，仅比较可观察属性）。
type SubtitleSignature = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    bool,
);

fn subtitle_signature(streams: &[MediaStream]) -> Vec<SubtitleSignature> {
    let mut values: Vec<SubtitleSignature> = streams
        .iter()
        .filter(|stream| stream.stream_type == MediaStreamType::Subtitle && stream.is_external)
        .map(|stream| {
            (
                stream.external_path.clone(),
                stream
                    .subtitle_format
                    .clone()
                    .or_else(|| Some(stream.codec.clone())),
                stream.language.clone(),
                stream.title.clone(),
                stream.is_default,
                stream.is_forced,
            )
        })
        .collect();
    values.sort();
    values
}

fn metadata_matches(existing: &LibraryItem, meta: &ItemMetadata) -> bool {
    existing.title == meta.title
        && existing.original_title == meta.original_title
        && existing.overview == meta.overview
        && existing.year == meta.year
        && existing.tmdb_id == meta.tmdb_id
        && existing.imdb_id == meta.imdb_id
        && existing.premiere_date == meta.premiere_date
}

/// 剧集单集忽略 `tmdb_id` 比较：单集行的 tmdb_id 可能是归并用的剧集 TMDB ID。
fn episode_metadata_matches(existing: &LibraryItem, meta: &ItemMetadata) -> bool {
    existing.title == meta.title
        && existing.original_title == meta.original_title
        && existing.overview == meta.overview
        && existing.year == meta.year
        && existing.imdb_id == meta.imdb_id
        && existing.premiere_date == meta.premiere_date
}

/// 不探测视频容器，仅重新解析 NFO / 外挂字幕 / 本地图片。
fn parse_video_sidecar(
    file: &ScannedFile,
    tv: Option<&TvFileInfo>,
    series_meta: Option<&SeriesMetadata>,
    canonical_root: &Path,
    existing: Option<&LibraryItem>,
) -> Result<ParsedVideo, EmbyError> {
    let directory = file.path.parent().map(Path::to_path_buf);
    let stem = file
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut streams: Vec<MediaStream> = existing
        .map(|item| {
            item.media_streams
                .iter()
                .filter(|stream| {
                    !(stream.stream_type == MediaStreamType::Subtitle && stream.is_external)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    append_local_subtitle_streams(&mut streams, existing, file, canonical_root)?;
    let etag = compute_etag(&file.path_string, file.size, file.mtime);
    let container = existing
        .and_then(|item| item.container.clone())
        .unwrap_or_else(|| file.container.clone());
    let duration_ticks = existing.and_then(|item| item.duration_ticks);
    let chapters = existing
        .map(|item| item.chapters.clone())
        .unwrap_or_default();
    let markers = existing.map(|item| item.markers).unwrap_or_default();
    if let (Some(tv), Some(directory)) = (tv, directory.as_deref()) {
        let episode_nfo =
            read_optional_nfo(canonical_root, &directory.join(format!("{stem}.nfo")))?;
        let metadata = episode_metadata(episode_nfo.as_ref(), tv);
        let is_locked = existing.is_some_and(|item| item.metadata_locked);
        let season_number = if is_locked {
            existing
                .and_then(|item| item.season_number)
                .unwrap_or(tv.season_number)
        } else {
            episode_nfo
                .as_ref()
                .and_then(|nfo| nfo.season)
                .unwrap_or(tv.season_number)
        };
        let episode_number = if is_locked {
            existing
                .and_then(|item| item.episode_number)
                .unwrap_or(tv.episode_number)
        } else {
            episode_nfo
                .as_ref()
                .and_then(|nfo| nfo.episode)
                .unwrap_or(tv.episode_number)
        };
        let series = match series_meta {
            Some(series) => series.clone(),
            None => series_metadata(&tv.series_dir, canonical_root, tv.series_title.as_deref())?,
        };
        let extras = TvExtras {
            series: series.metadata,
            series_has_explicit_title: series.explicit_title,
            series_has_nfo_title: series.nfo_title,
            series_poster_path: discover_poster(&tv.series_dir, None, canonical_root),
            series_backdrop_path: discover_backdrop(&tv.series_dir, None, canonical_root),
            season_poster_path: discover_poster(&tv.season_dir, None, canonical_root),
        };
        return Ok(ParsedVideo {
            is_strm: file.is_strm,
            container,
            duration_ticks,
            streams,
            chapters,
            markers,
            etag,
            poster_path: discover_poster(directory, Some(&stem), canonical_root),
            backdrop_path: discover_backdrop(directory, Some(&stem), canonical_root),
            metadata,
            tv: Some(extras),
            tv_season_number: Some(season_number),
            tv_episode_number: Some(episode_number),
        });
    }
    let movie_nfo = match directory.as_deref() {
        Some(directory) => {
            let stem_nfo =
                read_optional_nfo(canonical_root, &directory.join(format!("{stem}.nfo")))?;
            if stem_nfo.is_some() {
                stem_nfo
            } else {
                read_optional_nfo(canonical_root, &directory.join("movie.nfo"))?
            }
        }
        None => None,
    };
    let metadata = movie_metadata(&stem, movie_nfo.as_ref());
    Ok(ParsedVideo {
        is_strm: file.is_strm,
        container,
        duration_ticks,
        streams,
        chapters,
        markers,
        etag,
        poster_path: directory
            .as_deref()
            .and_then(|directory| discover_poster(directory, Some(&stem), canonical_root)),
        backdrop_path: directory
            .as_deref()
            .and_then(|directory| discover_backdrop(directory, Some(&stem), canonical_root)),
        metadata,
        tv: None,
        tv_season_number: None,
        tv_episode_number: None,
    })
}

/// 判断视频未变化时，附属文件（字幕 / NFO / 本地封面 / 剧集父节点）是否发生变化。
fn sidecar_is_unchanged(
    context: &ScanContext<'_>,
    existing: &LibraryItem,
    parsed: &ParsedVideo,
    tv: Option<&TvFileInfo>,
    series_path: Option<&str>,
    season_path: Option<&str>,
    canonical_root: &Path,
) -> bool {
    if subtitle_signature(&existing.media_streams) != subtitle_signature(&parsed.streams) {
        return false;
    }
    let metadata_ok = if parsed.tv.is_some() {
        episode_metadata_matches(existing, &parsed.metadata)
    } else {
        metadata_matches(existing, &parsed.metadata)
    };
    if !existing.metadata_locked && !metadata_ok {
        return false;
    }
    if parsed.tv.is_none()
        && (existing.parent_id.is_some()
            || existing.season_number.is_some()
            || existing.episode_number.is_some())
    {
        return false;
    }
    let expected_poster = if existing.metadata_locked {
        resolved_artwork_path(
            canonical_root,
            context.managed_media_dir.as_deref(),
            true,
            existing.poster_path.as_deref(),
            parsed.poster_path.as_deref(),
        )
    } else {
        parsed.poster_path.clone()
    };
    let expected_backdrop = if existing.metadata_locked {
        resolved_artwork_path(
            canonical_root,
            context.managed_media_dir.as_deref(),
            true,
            existing.backdrop_path.as_deref(),
            parsed.backdrop_path.as_deref(),
        )
    } else {
        parsed.backdrop_path.clone()
    };
    if existing.poster_path != expected_poster || existing.backdrop_path != expected_backdrop {
        return false;
    }
    if let Some(tv) = tv {
        let Some(extras) = parsed.tv.as_ref() else {
            return false;
        };
        let expected_season = if existing.metadata_locked {
            existing.season_number.unwrap_or(tv.season_number)
        } else {
            parsed.tv_season_number.unwrap_or(tv.season_number)
        };
        let expected_episode = if existing.metadata_locked {
            existing.episode_number.unwrap_or(tv.episode_number)
        } else {
            parsed.tv_episode_number.unwrap_or(tv.episode_number)
        };
        if existing.season_number != Some(expected_season)
            || existing.episode_number != Some(expected_episode)
        {
            return false;
        }
        let effective_tmdb = effective_series_tmdb(context, Some(existing), &existing.path, extras);
        let mut expected_tv = tv.clone();
        expected_tv.season_number = expected_season;
        expected_tv.episode_number = expected_episode;
        let (expected_series_path, expected_season_path) = tv_paths(
            Some(&expected_tv),
            effective_tmdb.as_deref(),
            canonical_root,
        );
        if expected_series_path.as_deref() != series_path
            || expected_season_path.as_deref() != season_path
        {
            return false;
        }
        let Some(series_path) = series_path else {
            return false;
        };
        let Some(season_path) = season_path else {
            return false;
        };
        let Some(series) = context.existing.get(series_path) else {
            return false;
        };
        let Some(season) = context.existing.get(season_path) else {
            return false;
        };
        if existing.parent_id != Some(season.id) {
            return false;
        }
        let expected_episode_tmdb = if existing.metadata_locked {
            existing.tmdb_id.clone()
        } else {
            parsed
                .metadata
                .tmdb_id
                .clone()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| effective_tmdb.clone())
        };
        if existing.tmdb_id != expected_episode_tmdb {
            return false;
        }
        let is_virtual = series_path.starts_with("virtual://");
        let resolved_series =
            resolved_series_metadata(Some(series), extras, effective_tmdb.as_deref(), is_virtual);
        if !series.metadata_locked && !metadata_matches(series, &resolved_series) {
            return false;
        }
        let expected_series_poster = resolved_artwork_path(
            canonical_root,
            context.managed_media_dir.as_deref(),
            series.metadata_locked,
            series.poster_path.as_deref(),
            extras.series_poster_path.as_deref(),
        );
        let expected_series_backdrop = resolved_artwork_path(
            canonical_root,
            context.managed_media_dir.as_deref(),
            series.metadata_locked,
            series.backdrop_path.as_deref(),
            extras.series_backdrop_path.as_deref(),
        );
        if series.poster_path != expected_series_poster
            || series.backdrop_path != expected_series_backdrop
        {
            return false;
        }
        let expected_season_poster = resolved_artwork_path(
            canonical_root,
            context.managed_media_dir.as_deref(),
            season.metadata_locked,
            season.poster_path.as_deref(),
            extras.season_poster_path.as_deref(),
        );
        if season.poster_path != expected_season_poster {
            return false;
        }
        if !season.metadata_locked
            && (season.season_number != Some(expected_season)
                || season.parent_id != Some(series.id))
        {
            return false;
        }
    }
    true
}

/// 在 `metadata_locked` 下仅刷新源目录本地封面；托管封面路径不变时不写库。
async fn refresh_locked_local_artwork(
    context: &mut ScanContext<'_>,
    existing: &LibraryItem,
    canonical_root: &Path,
    discovered_poster: Option<&str>,
    discovered_backdrop: Option<&str>,
) -> Result<(), EmbyError> {
    if !existing.metadata_locked {
        return Ok(());
    }
    let poster = resolved_artwork_path(
        canonical_root,
        context.managed_media_dir.as_deref(),
        true,
        existing.poster_path.as_deref(),
        discovered_poster,
    );
    let backdrop = resolved_artwork_path(
        canonical_root,
        context.managed_media_dir.as_deref(),
        true,
        existing.backdrop_path.as_deref(),
        discovered_backdrop,
    );
    if poster != existing.poster_path || backdrop != existing.backdrop_path {
        context
            .library
            .update_item_artwork_paths(existing.id, poster.as_deref(), backdrop.as_deref())
            .await?;
    }
    Ok(())
}

/// 落库视频候选：剧集先 upsert 虚拟/目录父节点，再缓冲叶子条目。
async fn persist_video_candidate(
    context: &mut ScanContext<'_>,
    file: &ScannedFile,
    tv: Option<&TvFileInfo>,
    parsed: &ParsedVideo,
    canonical_root: &Path,
) -> Result<(), EmbyError> {
    let existing_leaf = context.existing.get(&file.path_string).cloned();
    if let Some(tv) = tv {
        let extras = parsed
            .tv
            .as_ref()
            .ok_or_else(|| EmbyError::Internal("missing series metadata for episode".to_owned()))?;
        let mut effective_tv = tv.clone();
        if existing_leaf
            .as_ref()
            .is_some_and(|item| item.metadata_locked)
        {
            if let Some(season) = existing_leaf.as_ref().and_then(|item| item.season_number) {
                effective_tv.season_number = season;
            }
            if let Some(episode) = existing_leaf.as_ref().and_then(|item| item.episode_number) {
                effective_tv.episode_number = episode;
            }
        } else {
            if let Some(season) = parsed.tv_season_number {
                effective_tv.season_number = season;
            }
            if let Some(episode) = parsed.tv_episode_number {
                effective_tv.episode_number = episode;
            }
        }
        let effective_tmdb =
            effective_series_tmdb(context, existing_leaf.as_ref(), &file.path_string, extras);
        let (series_path, season_path) = tv_paths(
            Some(&effective_tv),
            effective_tmdb.as_deref(),
            canonical_root,
        );
        let series_path =
            series_path.ok_or_else(|| EmbyError::Internal("missing series path".to_owned()))?;
        let season_path =
            season_path.ok_or_else(|| EmbyError::Internal("missing season path".to_owned()))?;
        let series_id = match context.series_ids.get(&series_path) {
            Some(id) => *id,
            None => {
                let existing_series = context.existing.get(&series_path).cloned();
                if let Some(existing_series) = existing_series.as_ref() {
                    if existing_series.metadata_locked {
                        refresh_locked_local_artwork(
                            context,
                            existing_series,
                            canonical_root,
                            extras.series_poster_path.as_deref(),
                            extras.series_backdrop_path.as_deref(),
                        )
                        .await?;
                    }
                }
                let draft = if let Some(existing_series) = existing_series.as_ref() {
                    if existing_series.metadata_locked {
                        series_draft_from_existing(context.root_id, existing_series)
                    } else {
                        let is_virtual = series_path.starts_with("virtual://");
                        let meta = resolved_series_metadata(
                            Some(existing_series),
                            extras,
                            effective_tmdb.as_deref(),
                            is_virtual,
                        );
                        let poster = resolved_artwork_path(
                            canonical_root,
                            context.managed_media_dir.as_deref(),
                            false,
                            existing_series.poster_path.as_deref(),
                            extras.series_poster_path.as_deref(),
                        );
                        let backdrop = resolved_artwork_path(
                            canonical_root,
                            context.managed_media_dir.as_deref(),
                            false,
                            existing_series.backdrop_path.as_deref(),
                            extras.series_backdrop_path.as_deref(),
                        );
                        build_series_draft(
                            context.root_id,
                            &series_path,
                            &meta,
                            poster.as_deref(),
                            backdrop.as_deref(),
                        )
                    }
                } else {
                    let is_virtual = series_path.starts_with("virtual://");
                    let meta = resolved_series_metadata(
                        None,
                        extras,
                        effective_tmdb.as_deref(),
                        is_virtual,
                    );
                    let poster = resolved_artwork_path(
                        canonical_root,
                        context.managed_media_dir.as_deref(),
                        false,
                        None,
                        extras.series_poster_path.as_deref(),
                    );
                    let backdrop = resolved_artwork_path(
                        canonical_root,
                        context.managed_media_dir.as_deref(),
                        false,
                        None,
                        extras.series_backdrop_path.as_deref(),
                    );
                    build_series_draft(
                        context.root_id,
                        &series_path,
                        &meta,
                        poster.as_deref(),
                        backdrop.as_deref(),
                    )
                };
                let id = context.upsert(&draft).await?;
                context.series_ids.insert(series_path.clone(), id);
                id
            }
        };
        let season_id = match context.season_ids.get(&season_path) {
            Some(id) => *id,
            None => {
                let existing_season = context.existing.get(&season_path).cloned();
                if let Some(existing_season) = existing_season.as_ref() {
                    if existing_season.metadata_locked {
                        let backdrop = existing_season.backdrop_path.clone();
                        refresh_locked_local_artwork(
                            context,
                            existing_season,
                            canonical_root,
                            extras.season_poster_path.as_deref(),
                            backdrop.as_deref(),
                        )
                        .await?;
                    }
                }
                let poster = resolved_artwork_path(
                    canonical_root,
                    context.managed_media_dir.as_deref(),
                    existing_season
                        .as_ref()
                        .is_some_and(|season| season.metadata_locked),
                    existing_season
                        .as_ref()
                        .and_then(|season| season.poster_path.as_deref()),
                    extras.season_poster_path.as_deref(),
                );
                let draft = build_season_draft(
                    context.root_id,
                    &season_path,
                    effective_tv.season_number,
                    poster.as_deref(),
                    series_id,
                );
                let id = context.upsert(&draft).await?;
                context.season_ids.insert(season_path.clone(), id);
                id
            }
        };
        if let Some(existing) = existing_leaf.as_ref() {
            refresh_locked_local_artwork(
                context,
                existing,
                canonical_root,
                parsed.poster_path.as_deref(),
                parsed.backdrop_path.as_deref(),
            )
            .await?;
        }
        let mut draft = build_episode_draft(
            context.root_id,
            &file.path_string,
            parsed,
            file,
            season_id,
            effective_tv.season_number,
            effective_tv.episode_number,
        );
        let locked_existing_tmdb = existing_leaf
            .as_ref()
            .filter(|item| item.metadata_locked)
            .and_then(|item| item.tmdb_id.clone())
            .filter(|value| !value.trim().is_empty());
        if let Some(tmdb_id) = locked_existing_tmdb {
            draft.tmdb_id = Some(tmdb_id);
        } else if draft
            .tmdb_id
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        {
            draft.tmdb_id = effective_tmdb.clone();
        }
        context.queue_leaf(draft);
        return Ok(());
    }
    if let Some(existing) = existing_leaf.as_ref() {
        refresh_locked_local_artwork(
            context,
            existing,
            canonical_root,
            parsed.poster_path.as_deref(),
            parsed.backdrop_path.as_deref(),
        )
        .await?;
    }
    let draft = build_movie_draft(context.root_id, &file.path_string, parsed, file);
    context.queue_leaf(draft);
    Ok(())
}

async fn process_video_candidate(
    context: &mut ScanContext<'_>,
    canonical_root: &Path,
    allowed_hosts: &[String],
    file: ScannedFile,
    tv: Option<TvFileInfo>,
) -> Result<(), EmbyError> {
    let existing_leaf = context.existing.get(&file.path_string).cloned();
    let guessed_tmdb = existing_series_tmdb(context, &file.path_string);
    let (guessed_series_path, guessed_season_path) =
        tv_paths(tv.as_ref(), guessed_tmdb.as_deref(), canonical_root);

    // 同一剧集目录的 tvshow.nfo 只读取/解析一次，后续集复用缓存（未变化分支也需要，
    // 以便感知 tvshow.nfo / 剧集封面的变化）。读取失败必须保留旧条目并阻止清理。
    let series_meta = if let Some(info) = tv.as_ref() {
        if !context.series_metadata_cache.contains_key(&info.series_dir) {
            let series_dir = info.series_dir.clone();
            let root = canonical_root.to_path_buf();
            let fallback_title = info.series_title.clone();
            let loaded = run_blocking(move || {
                Ok::<_, EmbyError>(series_metadata(
                    &series_dir,
                    &root,
                    fallback_title.as_deref(),
                ))
            })
            .await?;
            match loaded {
                Ok(metadata) => {
                    context
                        .series_metadata_cache
                        .insert(info.series_dir.clone(), metadata);
                }
                Err(error) => {
                    context.stats.errors = context.stats.errors.saturating_add(1);
                    context.stats.file_errors = context.stats.file_errors.saturating_add(1);
                    context.seen.insert(file.path_string.clone());
                    if let Some(path) = &guessed_series_path {
                        context.seen.insert(path.clone());
                    }
                    if let Some(path) = &guessed_season_path {
                        context.seen.insert(path.clone());
                    }
                    tracing::warn!(
                        path = %file.path_string,
                        error = %error,
                        "tvshow.nfo read failed; existing item preserved and pruning disabled"
                    );
                    return Ok(());
                }
            }
        }
        context.series_metadata_cache.get(&info.series_dir).cloned()
    } else {
        None
    };

    let moved_inode = existing_leaf
        .as_ref()
        .is_some_and(|item| context.inode_moved_ids.contains(&item.id));

    if !moved_inode
        && video_is_unchanged(
            context,
            &file,
            tv.as_ref(),
            guessed_series_path.as_deref(),
            guessed_season_path.as_deref(),
        )
    {
        if let Some(existing) = existing_leaf.as_ref() {
            let parse_file = file.clone();
            let parse_tv = tv.clone();
            let parse_series_meta = series_meta.clone();
            let root = canonical_root.to_path_buf();
            let existing_for_parse = existing.clone();
            let parsed_result = run_blocking(move || {
                Ok::<_, EmbyError>(parse_video_sidecar(
                    &parse_file,
                    parse_tv.as_ref(),
                    parse_series_meta.as_ref(),
                    &root,
                    Some(&existing_for_parse),
                ))
            })
            .await?;
            let parsed = match parsed_result {
                Ok(parsed) => parsed,
                Err(error) => {
                    // 增量 sidecar 刷新读取失败（NFO 权限/超限、字幕目录 read_dir 失败等）：
                    // 绝不回退文件名覆盖旧元数据，也不清空旧字幕；保留旧行并阻止 prune。
                    context.stats.errors = context.stats.errors.saturating_add(1);
                    context.stats.file_errors = context.stats.file_errors.saturating_add(1);
                    context.seen.insert(file.path_string.clone());
                    if let Some(path) = &guessed_series_path {
                        context.seen.insert(path.clone());
                    }
                    if let Some(path) = &guessed_season_path {
                        context.seen.insert(path.clone());
                    }
                    tracing::warn!(
                        path = %file.path_string,
                        error = %error,
                        "sidecar refresh failed; existing metadata and subtitles preserved and pruning disabled"
                    );
                    return Ok(());
                }
            };
            if !sidecar_is_unchanged(
                context,
                existing,
                &parsed,
                tv.as_ref(),
                guessed_series_path.as_deref(),
                guessed_season_path.as_deref(),
                canonical_root,
            ) {
                context.stats.files_scanned = context.stats.files_scanned.saturating_add(1);
                persist_video_candidate(context, &file, tv.as_ref(), &parsed, canonical_root)
                    .await?;
                return Ok(());
            }
        }
        context.stats.skipped_unchanged = context.stats.skipped_unchanged.saturating_add(1);
        context.seen.insert(file.path_string.clone());
        if let Some(path) = &guessed_series_path {
            context.seen.insert(path.clone());
        }
        if let Some(path) = &guessed_season_path {
            context.seen.insert(path.clone());
        }
        return Ok(());
    }
    context.stats.files_scanned = context.stats.files_scanned.saturating_add(1);

    let parse_file = file.clone();
    let parse_tv = tv.clone();
    let parse_existing = existing_leaf.clone();
    let root = canonical_root.to_path_buf();
    let hosts = allowed_hosts.to_vec();
    let outcome = run_blocking(move || {
        Ok::<_, EmbyError>(parse_video_file(
            &parse_file,
            parse_tv.as_ref(),
            series_meta.as_ref(),
            &root,
            &hosts,
            parse_existing.as_ref(),
        ))
    })
    .await?;
    let parsed = match outcome {
        Ok(parsed) => parsed,
        Err(error) => {
            // 单文件读取/解析失败：保留旧 DB 行（跳过 upsert）并把候选路径加入 seen，
            // 绝不让既有条目被清理删除。I/O/权限/containment 等可能瞬时的错误额外计入
            // file_errors 全局阻止清理；非法 `.strm`/路径内容（BadRequest）只保留该路径，
            // 不因无关的非法内容让整个库永远无法清理陈旧条目。
            let transient = !matches!(error, EmbyError::BadRequest);
            context.stats.errors = context.stats.errors.saturating_add(1);
            if transient {
                context.stats.file_errors = context.stats.file_errors.saturating_add(1);
            }
            context.seen.insert(file.path_string.clone());
            if let Some(path) = &guessed_series_path {
                context.seen.insert(path.clone());
            }
            if let Some(path) = &guessed_season_path {
                context.seen.insert(path.clone());
            }
            if transient {
                tracing::warn!(
                    path = %file.path_string,
                    error = %error,
                    "skipping unreadable media file; existing item preserved and pruning disabled"
                );
            } else {
                tracing::warn!(
                    path = %file.path_string,
                    error = %error,
                    "skipping invalid media file content; existing item preserved"
                );
            }
            return Ok(());
        }
    };

    persist_video_candidate(context, &file, tv.as_ref(), &parsed, canonical_root).await
}

async fn process_music_candidate(
    context: &mut ScanContext<'_>,
    canonical_root: &Path,
    file: ScannedFile,
) -> Result<(), EmbyError> {
    let Some(album_directory) = file.path.parent() else {
        context.stats.errors = context.stats.errors.saturating_add(1);
        return Ok(());
    };
    let album_path = album_directory.to_string_lossy().into_owned();
    let album_directory_name = album_directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = file
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();

    if music_is_unchanged(context, &file, &album_path) {
        context.stats.skipped_unchanged = context.stats.skipped_unchanged.saturating_add(1);
        context.seen.insert(file.path_string.clone());
        context.seen.insert(album_path);
        return Ok(());
    }
    context.stats.files_scanned = context.stats.files_scanned.saturating_add(1);

    let tag_path = file.path.clone();
    let tag_root = canonical_root.to_path_buf();
    let tag = match run_blocking(move || {
        let handle = crate::stream::open_contained_handle(&tag_root, &tag_path)?;
        omni_music::read_tags_from_file(handle, &tag_path).map_err(|_| EmbyError::BadRequest)
    })
    .await
    {
        Ok(tag) => Some(tag),
        Err(EmbyError::Busy) => return Err(EmbyError::Busy),
        Err(error) => {
            // 标签读取失败：候选路径加入 seen 并计入 file_errors 阻止清理。若该路径
            // 已有条目则跳过 upsert，保留旧行/旧元数据与播放状态，绝不用 fallback
            // 标题覆盖；新文件仍按 fallback 标题入库（保持原有可用性）。
            context.stats.errors = context.stats.errors.saturating_add(1);
            context.stats.file_errors = context.stats.file_errors.saturating_add(1);
            context.seen.insert(file.path_string.clone());
            context.seen.insert(album_path.clone());
            if context.existing.contains_key(&file.path_string) {
                tracing::warn!(
                    path = %file.path_string,
                    error = %error,
                    "skipping unreadable audio file; existing item preserved and pruning disabled"
                );
                return Ok(());
            }
            tracing::warn!(
                path = %file.path_string,
                error = %error,
                "audio tag read failed; indexing new file with fallback metadata and disabling pruning"
            );
            None
        }
    };

    let images = {
        let directory = album_directory.to_path_buf();
        let root = canonical_root.to_path_buf();
        run_blocking(move || -> Result<LocalImages, EmbyError> {
            Ok(discover_album_images(&directory, &root))
        })
        .await?
    };

    let title = tag
        .as_ref()
        .and_then(|tag| non_empty(tag.title.clone()))
        .unwrap_or_else(|| fallback_title(&stem));
    let album_title = tag
        .as_ref()
        .and_then(|tag| non_empty(tag.album.clone()))
        .unwrap_or_else(|| fallback_title(&album_directory_name));
    let album_year = tag.as_ref().and_then(|tag| tag.year).map(i64::from);

    let album_id = match context.album_ids.get(&album_path) {
        Some(id) => *id,
        None => {
            let mut album = NewLibraryItem::new(
                context.root_id,
                LibraryItemType::MusicAlbum,
                album_title,
                album_path.clone(),
            );
            album.year = album_year;
            album.poster_path = images.poster.clone();
            album.backdrop_path = images.backdrop.clone();
            let id = context.upsert(&album).await?;
            context.album_ids.insert(album_path, id);
            id
        }
    };

    let mut stream = MediaStream::new(0, MediaStreamType::Audio, audio_codec(&file.container));
    stream.sample_rate = tag
        .as_ref()
        .and_then(|tag| tag.sample_rate_hz)
        .map(i64::from);
    stream.title = tag.as_ref().and_then(|tag| non_empty(tag.title.clone()));
    stream.is_default = true;

    let mut audio = NewLibraryItem::new(
        context.root_id,
        LibraryItemType::Audio,
        title,
        file.path_string.clone(),
    );
    audio.parent_id = Some(album_id);
    audio.year = album_year;
    audio.season_number = tag.as_ref().and_then(|tag| tag.disc).map(i64::from);
    audio.episode_number = tag.as_ref().and_then(|tag| tag.track).map(i64::from);
    audio.container = Some(file.container.clone());
    audio.file_size = Some(file.size);
    audio.file_mtime = Some(file.mtime);
    audio.duration_ticks = tag
        .as_ref()
        .and_then(|tag| tag.duration_secs)
        .and_then(|seconds| i64::try_from(seconds).ok())
        .map(|seconds| seconds.saturating_mul(10_000_000));
    audio.media_streams = vec![stream];
    audio.chapters = Vec::new();
    audio.markers = Markers::default();
    audio.poster_path = images.poster;
    audio.backdrop_path = images.backdrop;
    audio.etag = Some(compute_etag(&file.path_string, file.size, file.mtime));
    context.queue_leaf(audio);
    Ok(())
}

fn fallback_title(raw: &str) -> String {
    let cleaned = clean_name(raw);
    if cleaned.is_empty() {
        "Untitled".to_owned()
    } else {
        cleaned
    }
}

/// 有声书扫描的一个工作单元：单文件书，或一个多文件书目录。
#[derive(Debug, Clone)]
enum AudiobookUnit {
    /// 单个音频文件直接成书。
    Single(ScannedFile),
    /// 目录内含多个音频文件：父条目路径为目录，`tracks` 为目录子树内全部音频文件。
    Folder {
        /// 多文件书目录（canonical 路径）。
        directory: PathBuf,
        /// 目录路径字符串（父条目 `path`）。
        directory_path: String,
        /// 目录子树内的全部音频文件（按 `path_string` 排序）。
        tracks: Vec<ScannedFile>,
    },
}

/// 把遍历得到的有声书音频候选分成单文件书与多文件目录书。
///
/// 规则：
/// - 根目录下的音频文件永远是单文件书（根目录自身不能作为条目路径）；
/// - 非根目录**直接**包含至少 2 个音频文件时，该目录与它子树内的全部音频文件组成一个
///   多文件书（disc 子目录里的曲目一并归入），子目录不再单独成书；
/// - 其余文件各自为单文件书（只含 1 个音频文件的目录即单文件书）。
fn plan_audiobook_units(canonical_root: &Path, files: Vec<ScannedFile>) -> Vec<AudiobookUnit> {
    let mut direct_counts: HashMap<PathBuf, usize> = HashMap::new();
    for file in &files {
        if let Some(parent) = file.path.parent() {
            if parent != canonical_root {
                *direct_counts.entry(parent.to_path_buf()).or_default() += 1;
            }
        }
    }
    let mut folder_dirs: Vec<PathBuf> = direct_counts
        .into_iter()
        .filter(|(_, count)| *count >= 2)
        .map(|(directory, _)| directory)
        .collect();
    // 浅层目录先处理：父目录成为多文件书后，其子目录已被消费，不再单独成书。
    folder_dirs.sort();
    let mut consumed = vec![false; files.len()];
    let mut units: Vec<AudiobookUnit> = Vec::new();
    let mut chosen: Vec<PathBuf> = Vec::new();
    for directory in folder_dirs {
        if chosen
            .iter()
            .any(|parent| directory.starts_with(parent.as_path()))
        {
            continue;
        }
        let mut tracks: Vec<ScannedFile> = Vec::new();
        for (index, file) in files.iter().enumerate() {
            if !consumed[index] && file.path.starts_with(&directory) {
                consumed[index] = true;
                tracks.push(file.clone());
            }
        }
        tracks.sort_by(|left, right| left.path_string.cmp(&right.path_string));
        units.push(AudiobookUnit::Folder {
            directory_path: directory.to_string_lossy().into_owned(),
            directory: directory.clone(),
            tracks,
        });
        chosen.push(directory);
    }
    for (index, file) in files.into_iter().enumerate() {
        if !consumed[index] {
            units.push(AudiobookUnit::Single(file));
        }
    }
    units
}

/// 单个有声书音频文件（单文件书或目录书曲目）在阻塞任务中的解析结果。
#[derive(Debug, Clone)]
struct ParsedAudiobookTrack {
    /// 时长（ticks）：probe 优先，其次标签秒数。
    duration_ticks: Option<i64>,
    /// probe 得到的媒体流。
    streams: Vec<MediaStream>,
    /// 曲目内嵌章节（相对曲目起点）。
    chapters: Vec<Chapter>,
    /// 由曲目章节派生的片头/片尾标记。
    markers: Markers,
    /// 音频标签。
    tag: omni_music::MusicTag,
    /// 文件内容 ETag。
    etag: String,
}

/// 单文件书在阻塞任务中的解析结果。
#[derive(Debug, Clone)]
struct ParsedAudiobookFile {
    track: ParsedAudiobookTrack,
    nfo: Option<NfoMetadata>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
}

/// 多文件目录书在阻塞任务中的解析结果（曲目顺序与输入文件一致，排序在非阻塞侧完成）。
#[derive(Debug, Clone)]
struct ParsedAudiobookFolder {
    tracks: Vec<ParsedAudiobookTrack>,
    nfo: Option<NfoMetadata>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
}

/// 标签读取使用的路径：`omni_music::read_tags_from_file` 只用它校验扩展名白名单
/// （绝不重新打开该路径）。`.m4b` 与 `.m4a` 同为 MP4 音频容器，这里统一按 `.m4a`
/// 通过白名单校验，不依赖 `omni_music::AUDIO_EXTENSIONS` 是否收录 `m4b`；真正读取的
/// 仍是已经过 containment 校验并打开的同一个文件句柄。
fn audiobook_tag_path(file: &ScannedFile) -> PathBuf {
    if file.container == "m4b" {
        let mut alias = file.path.clone();
        alias.set_extension("m4a");
        alias
    } else {
        file.path.clone()
    }
}

/// 标签时长（秒）换算为 100ns ticks。
fn tag_duration_ticks(tag: &omni_music::MusicTag) -> Option<i64> {
    tag.duration_secs
        .and_then(|seconds| i64::try_from(seconds).ok())
        .map(|seconds| seconds.saturating_mul(10_000_000))
}

/// 由文件大小与时长（ticks）估算码率（kbps）；时长非正或结果不足 1 kbps 时返回 None。
fn estimate_bitrate_kbps(size: i64, duration_ticks: Option<i64>) -> Option<i64> {
    let ticks = duration_ticks?;
    if ticks <= 0 || size <= 0 {
        return None;
    }
    // 1 tick = 100ns → 1 秒 = 10_000_000 ticks；kbps = size * 8 * 10_000 / ticks。
    let kbps = i128::from(size) * 80_000 / i128::from(ticks);
    i64::try_from(kbps).ok().filter(|value| *value > 0)
}

/// 标签读取失败中哪些可以安全降级为「无标签」：2 GiB 读取上限（`InvalidInput`）、
/// 标签/容器结构不受支持或损坏（`Tag`/`InvalidExtension`）都属于文件内容属性，probe
/// 已确认文件可读且可探测，不应让整次扫描失败并阻止清理。`Io`/`InvalidPath`/
/// `NotFound`/`Busy`/`RateLimited` 等真实 I/O、权限、containment 或资源错误仍必须作为
/// `Err` 上抛（调用方计入 `file_errors`）。
fn tag_read_failure_is_optional(error: &omni_music::MusicError) -> bool {
    matches!(
        error,
        omni_music::MusicError::InvalidInput(_)
            | omni_music::MusicError::Tag(_)
            | omni_music::MusicError::InvalidExtension
    )
}

/// 在阻塞任务中解析单个有声书音频文件：先 probe（fd-relative 打开并复用同一句柄），
/// 再从已 containment 打开的句柄读取标签。标签是可选元数据：超过 2 GiB 读取上限、容器/
/// 标签结构不受支持或损坏时降级为默认空标签（时长/章节来自 probe，标题回退到文件名），
/// 绝不因此计入 `file_errors`；打开、探测或真实 I/O/权限/containment 失败仍返回 `Err`，
/// 调用方保留旧条目、计入 `file_errors` 并阻止清理。
fn parse_audiobook_track(
    canonical_root: &Path,
    file: &ScannedFile,
) -> Result<ParsedAudiobookTrack, EmbyError> {
    let probe = probe_contained_file(canonical_root, &file.path, &file.container)?;
    let tag_path = audiobook_tag_path(file);
    let handle = crate::stream::open_contained_handle(canonical_root, &file.path)?;
    let tag = match omni_music::read_tags_from_file(handle, &tag_path) {
        Ok(tag) => tag,
        Err(error) if tag_read_failure_is_optional(&error) => {
            tracing::warn!(
                path = %file.path_string,
                error = %error,
                "audio tags unavailable; indexing audiobook with probe metadata only"
            );
            omni_music::MusicTag::default()
        }
        Err(_) => return Err(EmbyError::BadRequest),
    };
    let duration_ticks = probe
        .duration_ticks
        .filter(|ticks| *ticks > 0)
        .or_else(|| tag_duration_ticks(&tag));
    let markers = detect_markers(&probe.chapters);
    Ok(ParsedAudiobookTrack {
        duration_ticks,
        streams: probe.streams,
        chapters: probe.chapters,
        markers,
        tag,
        etag: compute_etag(&file.path_string, file.size, file.mtime),
    })
}

/// 在阻塞任务中解析单文件书：probe + 标签 + 同名 `.nfo` + 本地海报/背景图。
fn parse_single_audiobook(
    canonical_root: &Path,
    file: &ScannedFile,
) -> Result<ParsedAudiobookFile, EmbyError> {
    let track = parse_audiobook_track(canonical_root, file)?;
    let directory = file.path.parent().ok_or(EmbyError::BadRequest)?;
    let stem = file
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nfo = read_optional_nfo(canonical_root, &directory.join(format!("{stem}.nfo")))?;
    let poster_path = discover_poster(directory, Some(&stem), canonical_root);
    let backdrop_path = discover_backdrop(directory, Some(&stem), canonical_root);
    Ok(ParsedAudiobookFile {
        track,
        nfo,
        poster_path,
        backdrop_path,
    })
}

/// 目录书 NFO 候选（按优先级）：目录内 `<目录名>.nfo`、目录内 `folder.nfo`、与目录同级的
/// `<目录名>.nfo`（与单文件书 `<stem>.nfo` 的兄弟文件约定一致）。
fn read_audiobook_folder_nfo(
    canonical_root: &Path,
    directory: &Path,
    folder_name: &str,
) -> Result<Option<NfoMetadata>, EmbyError> {
    let mut candidates = vec![
        directory.join(format!("{folder_name}.nfo")),
        directory.join("folder.nfo"),
    ];
    if let Some(parent) = directory.parent() {
        candidates.push(parent.join(format!("{folder_name}.nfo")));
    }
    for candidate in candidates {
        if let Some(nfo) = read_optional_nfo(canonical_root, &candidate)? {
            return Ok(Some(nfo));
        }
    }
    Ok(None)
}

/// 在阻塞任务中解析多文件目录书：逐曲目 probe + 读标签，再读目录 NFO 与本地封面。
/// 任一曲目解析失败即整体返回 `Err`，绝不写入缺曲的章节偏移。
fn parse_folder_audiobook(
    canonical_root: &Path,
    directory: &Path,
    folder_name: &str,
    tracks: &[ScannedFile],
) -> Result<ParsedAudiobookFolder, EmbyError> {
    let mut parsed_tracks = Vec::with_capacity(tracks.len());
    for file in tracks {
        parsed_tracks.push(parse_audiobook_track(canonical_root, file)?);
    }
    let nfo = read_audiobook_folder_nfo(canonical_root, directory, folder_name)?;
    let images = discover_album_images(directory, canonical_root);
    Ok(ParsedAudiobookFolder {
        tracks: parsed_tracks,
        nfo,
        poster_path: images.poster,
        backdrop_path: images.backdrop,
    })
}

/// 曲目标题：标签标题优先，否则由文件名主干清理得到（与音乐曲目一致）。
fn audiobook_track_title(file: &ScannedFile, track: &ParsedAudiobookTrack) -> String {
    non_empty(track.tag.title.clone()).unwrap_or_else(|| {
        let stem = file
            .path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        fallback_title(&stem)
    })
}

/// 曲目排序键：`(disc 或 1, track 或 u32::MAX, 文件路径字符串)`。标签缺失时按文件名排序。
fn audiobook_track_sort_key<'a>(
    file: &'a ScannedFile,
    track: &ParsedAudiobookTrack,
) -> (u32, u32, &'a str) {
    (
        track.tag.disc.unwrap_or(1),
        track.tag.track.unwrap_or(u32::MAX),
        file.path_string.as_str(),
    )
}

/// 为已排序的曲目分配唯一连续的 1 起始 `episode_number`（与 `ordered` 一一对应）：按最终
/// 排序顺序编号 1..=N。不能用 track 标签值编号——重复的 track 标签会产生重复集数，使 ABS
/// 按 `(season_number, episode_number, id)` 取子条目时与父条目章节的合成顺序错位。
/// `season_number` 仍保留 disc（默认 1）。
fn audiobook_episode_numbers(ordered: &[(&ScannedFile, &ParsedAudiobookTrack)]) -> Vec<i64> {
    (1..=i64::try_from(ordered.len()).unwrap_or(i64::MAX)).collect()
}

/// 合成整本有声书的绝对章节：按排序后的曲目累计时长作为 offset；曲目有内嵌章节时
/// 平移为绝对时间，否则生成一个 `[offset, offset + 曲目时长)` 的回退章节。
/// 返回 `(chapters, 总时长)`；任一曲目时长缺失时总时长为 None。
fn synthesize_audiobook_chapters(
    ordered: &[(&ScannedFile, &ParsedAudiobookTrack)],
) -> (Vec<Chapter>, Option<i64>) {
    let mut chapters: Vec<Chapter> = Vec::new();
    let mut offset: i64 = 0;
    let mut total: Option<i64> = Some(0);
    for (file, track) in ordered {
        let duration = track.duration_ticks;
        if track.chapters.is_empty() {
            chapters.push(Chapter {
                start_ticks: offset,
                end_ticks: duration.map(|value| offset.saturating_add(value)),
                title: audiobook_track_title(file, track),
            });
        } else {
            for chapter in &track.chapters {
                chapters.push(Chapter {
                    start_ticks: offset.saturating_add(chapter.start_ticks),
                    end_ticks: chapter.end_ticks.map(|value| offset.saturating_add(value)),
                    title: chapter.title.clone(),
                });
            }
        }
        total = match (total, duration) {
            (Some(sum), Some(duration)) => Some(sum.saturating_add(duration)),
            _ => None,
        };
        if let Some(duration) = duration {
            offset = offset.saturating_add(duration);
        }
    }
    (chapters, total)
}

/// 多文件书父条目的确定性 ETag：按曲目顺序串接子文件 ETag（子 ETag 已含
/// `path|size|mtime`）后取 SHA-256 十六进制摘要并截断为 32 字符，任一曲目变化都会
/// 改变父条目 ETag。
fn compute_folder_etag<'a>(track_etags: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    for etag in track_etags {
        hasher.update(etag.as_bytes());
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex.truncate(32);
    hex
}

/// 单文件书是否可因大小与修改时间未变化而跳过。
fn audiobook_single_is_unchanged(context: &ScanContext<'_>, file: &ScannedFile) -> bool {
    let Some(existing) = context.existing.get(&file.path_string) else {
        return false;
    };
    existing.item_type == LibraryItemType::Audiobook
        && existing.file_size == Some(file.size)
        && existing.file_mtime == Some(file.mtime)
}

/// 多文件目录书是否可整体跳过：父条目仍是目录书，每个曲目行都是它的 `Audio` 子条目且
/// 大小/修改时间未变，并且现存 `Audio` 子条目数量与当前曲目数量一致（检测曲目增删，
/// 避免沿用已失效的章节偏移）。
fn audiobook_folder_is_unchanged(
    context: &ScanContext<'_>,
    directory_path: &str,
    tracks: &[ScannedFile],
) -> bool {
    let Some(parent) = context.existing.get(directory_path) else {
        return false;
    };
    if parent.item_type != LibraryItemType::Audiobook
        || parent.file_size.is_some()
        || parent.file_mtime.is_some()
    {
        return false;
    }
    for track in tracks {
        let Some(existing) = context.existing.get(&track.path_string) else {
            return false;
        };
        if existing.item_type != LibraryItemType::Audio
            || existing.parent_id != Some(parent.id)
            || existing.file_size != Some(track.size)
            || existing.file_mtime != Some(track.mtime)
        {
            return false;
        }
    }
    let stored_children = context
        .existing
        .values()
        .filter(|item| {
            item.parent_id == Some(parent.id) && item.item_type == LibraryItemType::Audio
        })
        .count();
    stored_children == tracks.len()
}

/// 由解析结果构建单文件 `Audiobook` 条目草稿。
fn build_single_audiobook_draft(
    root_id: i64,
    file: &ScannedFile,
    parsed: &ParsedAudiobookFile,
) -> NewLibraryItem {
    let track = &parsed.track;
    let tag = &track.tag;
    let mut item = NewLibraryItem::new(
        root_id,
        LibraryItemType::Audiobook,
        audiobook_track_title(file, track),
        file.path_string.clone(),
    );
    item.overview = parsed
        .nfo
        .as_ref()
        .and_then(|nfo| non_empty(nfo.plot.clone()));
    item.year = tag.year.map(i64::from);
    item.artist = non_empty(tag.artist.clone());
    item.album_artist = non_empty(tag.album_artist.clone());
    item.genre = non_empty(tag.genre.clone());
    item.bitrate_kbps = tag
        .bitrate_kbps
        .map(i64::from)
        .or_else(|| estimate_bitrate_kbps(file.size, track.duration_ticks));
    item.container = Some(file.container.clone());
    item.file_size = Some(file.size);
    item.file_mtime = Some(file.mtime);
    item.duration_ticks = track.duration_ticks;
    item.media_streams = track.streams.clone();
    item.chapters = track.chapters.clone();
    item.markers = track.markers;
    item.poster_path = parsed.poster_path.clone();
    item.backdrop_path = parsed.backdrop_path.clone();
    item.etag = Some(track.etag.clone());
    item
}

/// 处理一个单文件有声书候选：未变化则跳过；否则阻塞解析并 upsert 一个 `Audiobook`。
async fn process_single_audiobook(
    context: &mut ScanContext<'_>,
    canonical_root: &Path,
    file: ScannedFile,
) -> Result<(), EmbyError> {
    if audiobook_single_is_unchanged(context, &file) {
        context.stats.skipped_unchanged = context.stats.skipped_unchanged.saturating_add(1);
        context.seen.insert(file.path_string.clone());
        return Ok(());
    }
    context.stats.files_scanned = context.stats.files_scanned.saturating_add(1);

    let parse_file = file.clone();
    let root = canonical_root.to_path_buf();
    let outcome = run_blocking(move || parse_single_audiobook(&root, &parse_file)).await;
    let parsed = match outcome {
        Ok(parsed) => parsed,
        Err(EmbyError::Busy) => return Err(EmbyError::Busy),
        Err(error) => {
            // 单文件读取/解析失败：保留旧 DB 行（跳过 upsert）、把候选路径加入 seen，
            // 计入 errors 与 file_errors 阻止清理，绝不用空媒体覆盖既有条目。
            context.stats.errors = context.stats.errors.saturating_add(1);
            context.stats.file_errors = context.stats.file_errors.saturating_add(1);
            context.seen.insert(file.path_string.clone());
            tracing::warn!(
                path = %file.path_string,
                error = %error,
                "skipping unreadable audiobook file; existing item preserved and pruning disabled"
            );
            return Ok(());
        }
    };

    let draft = build_single_audiobook_draft(context.root_id, &file, &parsed);
    context.queue_leaf(draft);
    Ok(())
}

/// 处理一个多文件有声书目录：未变化则整体跳过；否则阻塞解析全部曲目，按
/// disc/track/文件名排序后先 upsert 父条目（路径为目录），再 upsert 每个曲目 `Audio`
/// （`parent_id` 指向父条目）。任一曲目解析失败则整个目录书保留旧行并阻止清理。
async fn process_folder_audiobook(
    context: &mut ScanContext<'_>,
    canonical_root: &Path,
    directory: PathBuf,
    directory_path: String,
    tracks: Vec<ScannedFile>,
) -> Result<(), EmbyError> {
    if audiobook_folder_is_unchanged(context, &directory_path, &tracks) {
        context.stats.skipped_unchanged = context
            .stats
            .skipped_unchanged
            .saturating_add(u64::try_from(tracks.len()).unwrap_or(u64::MAX));
        context.seen.insert(directory_path);
        for track in &tracks {
            context.seen.insert(track.path_string.clone());
        }
        return Ok(());
    }
    context.stats.files_scanned = context
        .stats
        .files_scanned
        .saturating_add(u64::try_from(tracks.len()).unwrap_or(u64::MAX));

    let folder_name = directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let parse_tracks = tracks.clone();
    let parse_directory = directory.clone();
    let parse_folder_name = folder_name.clone();
    let root = canonical_root.to_path_buf();
    let outcome = run_blocking(move || {
        parse_folder_audiobook(&root, &parse_directory, &parse_folder_name, &parse_tracks)
    })
    .await;
    let parsed = match outcome {
        Ok(parsed) => parsed,
        Err(EmbyError::Busy) => return Err(EmbyError::Busy),
        Err(error) => {
            // 任一曲目读取/解析失败：整个目录书保留旧行，父目录与全部曲目路径加入
            // seen，计入 errors 与 file_errors 阻止清理；绝不用缺曲的章节覆盖父条目。
            context.stats.errors = context.stats.errors.saturating_add(1);
            context.stats.file_errors = context.stats.file_errors.saturating_add(1);
            context.seen.insert(directory_path.clone());
            for track in &tracks {
                context.seen.insert(track.path_string.clone());
            }
            tracing::warn!(
                path = %directory_path,
                error = %error,
                "skipping unreadable audiobook folder; existing items preserved and pruning disabled"
            );
            return Ok(());
        }
    };

    let mut ordered: Vec<(&ScannedFile, &ParsedAudiobookTrack)> =
        tracks.iter().zip(parsed.tracks.iter()).collect();
    ordered.sort_by(|left, right| {
        audiobook_track_sort_key(left.0, left.1).cmp(&audiobook_track_sort_key(right.0, right.1))
    });
    let (chapters, duration_ticks) = synthesize_audiobook_chapters(&ordered);
    let markers = detect_markers(&chapters);
    let etag = compute_folder_etag(
        ordered
            .iter()
            .map(|(_, track)| track.etag.as_str())
            .collect::<Vec<_>>(),
    );

    let nfo = parsed.nfo.as_ref();
    let tag_album = ordered
        .iter()
        .find_map(|(_, track)| non_empty(track.tag.album.clone()));
    let tag_year = ordered
        .iter()
        .find_map(|(_, track)| track.tag.year.map(i64::from));
    let title = nfo
        .and_then(|nfo| non_empty(nfo.title.clone()))
        .or(tag_album)
        .unwrap_or_else(|| fallback_title(&folder_name));
    let year = nfo.and_then(|nfo| nfo.year).or(tag_year);

    let mut parent = NewLibraryItem::new(
        context.root_id,
        LibraryItemType::Audiobook,
        title,
        directory_path,
    );
    parent.year = year;
    parent.overview = nfo.and_then(|nfo| non_empty(nfo.plot.clone()));
    parent.artist = ordered
        .iter()
        .find_map(|(_, track)| non_empty(track.tag.artist.clone()));
    parent.album_artist = ordered
        .iter()
        .find_map(|(_, track)| non_empty(track.tag.album_artist.clone()));
    parent.genre = ordered
        .iter()
        .find_map(|(_, track)| non_empty(track.tag.genre.clone()));
    parent.duration_ticks = duration_ticks;
    parent.chapters = chapters;
    parent.markers = markers;
    parent.poster_path = parsed.poster_path.clone();
    parent.backdrop_path = parsed.backdrop_path.clone();
    parent.etag = Some(etag);
    let parent_id = context.upsert(&parent).await?;

    let episode_numbers = audiobook_episode_numbers(&ordered);
    for ((file, track), episode_number) in ordered.iter().zip(episode_numbers) {
        let mut audio = NewLibraryItem::new(
            context.root_id,
            LibraryItemType::Audio,
            audiobook_track_title(file, track),
            file.path_string.clone(),
        );
        audio.parent_id = Some(parent_id);
        audio.year = track.tag.year.map(i64::from).or(year);
        audio.season_number = Some(i64::from(track.tag.disc.unwrap_or(1)));
        audio.episode_number = Some(episode_number);
        audio.artist = non_empty(track.tag.artist.clone());
        audio.album_artist = non_empty(track.tag.album_artist.clone());
        audio.genre = non_empty(track.tag.genre.clone());
        audio.bitrate_kbps = track
            .tag
            .bitrate_kbps
            .map(i64::from)
            .or_else(|| estimate_bitrate_kbps(file.size, track.duration_ticks));
        audio.container = Some(file.container.clone());
        audio.file_size = Some(file.size);
        audio.file_mtime = Some(file.mtime);
        audio.duration_ticks = track.duration_ticks;
        audio.media_streams = track.streams.clone();
        audio.chapters = track.chapters.clone();
        audio.markers = track.markers;
        audio.poster_path = parsed.poster_path.clone();
        audio.backdrop_path = parsed.backdrop_path.clone();
        audio.etag = Some(track.etag.clone());
        context.queue_leaf(audio);
    }
    Ok(())
}

/// 每个根目录一把扫描互斥锁：同一根目录并发扫描以 `try_lock` 快速返回
/// [`EmbyError::ScanInProgress`]，不同根目录互不阻塞。
///
/// 删除/孤儿清理等写操作可通过本函数按 `root_id` 获取同一把锁，与根扫描互斥。
#[must_use]
pub fn library_root_scan_lock(root_id: i64) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<std::sync::Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    let locks = LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = locks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(
        guard
            .entry(root_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

fn scan_root_lock(root_id: i64) -> Arc<tokio::sync::Mutex<()>> {
    library_root_scan_lock(root_id)
}

/// 清理前复核根目录身份：canonical 路径与 Unix `(dev, ino)` 都必须与遍历开始时一致。
fn revalidate_root_before_prune(
    root_path: &Path,
    canonical_root: &Path,
    #[cfg(unix)] root_identity: crate::stream::RootIdentity,
) -> Result<(), EmbyError> {
    let current_canonical = std::fs::canonicalize(root_path).map_err(|_| EmbyError::NotFound)?;
    if current_canonical != canonical_root {
        return Err(EmbyError::Forbidden);
    }
    #[cfg(unix)]
    {
        let reopened = crate::stream::open_root_dir(root_path)?;
        if reopened.identity != root_identity {
            return Err(EmbyError::Forbidden);
        }
    }
    Ok(())
}

/// 下载器实时扫描快照中的单个文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentScanFile {
    /// 相对种子保存目录的受控相对路径。
    pub relative_path: String,
    /// 文件是否已完成。
    pub is_complete: bool,
}

/// 下载器实时扫描快照中的单个种子。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentScanEntry {
    /// 下载器 ID。
    pub downloader_id: i64,
    /// 统一小写十六进制 info hash。
    pub torrent_hash: String,
    /// 种子是否已完成。
    pub is_complete: bool,
    /// 下载器保存目录。
    pub save_path: String,
    /// 文件列表。
    pub files: Vec<TorrentScanFile>,
    /// 下载器报告的原始文件总数（含被安全清洗丢弃的条目）。
    pub raw_file_count: usize,
}

/// 扫描前从全部已启用下载器收集的实时快照；离线下载器不在 `online_downloader_ids` 中，
/// 扫描器因此永不清理其既有绑定。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloaderScanState {
    /// 本次成功返回完整种子列表的下载器 ID。
    pub online_downloader_ids: Vec<i64>,
    /// 在线下载器的全部种子与文件列表。
    pub torrents: Vec<TorrentScanEntry>,
    /// 每下载器的显式远程路径到本地路径映射（键为下载器 ID）。
    pub path_mappings_by_downloader: HashMap<i64, Vec<DownloaderPathMapping>>,
}

/// 扫描单个媒体库根目录并增量入库。
///
/// 根目录不存在或不可 canonicalize 时返回 [`EmbyError::Io`]；不是目录时返回
/// [`EmbyError::BadRequest`]。即使 `root.enabled == false` 也允许显式扫描。
/// 同一根目录已有扫描进行中时立即返回 [`EmbyError::ScanInProgress`]。
pub async fn scan_library_root(
    library: &LibraryRepo,
    root: &LibraryRoot,
) -> Result<ScanStats, EmbyError> {
    scan_library_root_internal(library, root, &HashSet::new(), None, None).await
}

/// 扫描单个媒体库根目录，并清理 prune 删除条目对应的托管封面/字幕目录。
pub async fn scan_library_root_with_managed_media(
    library: &LibraryRepo,
    root: &LibraryRoot,
    managed_media_dir: &Path,
) -> Result<ScanStats, EmbyError> {
    scan_library_root_internal(
        library,
        root,
        &HashSet::new(),
        Some(managed_media_dir),
        None,
    )
    .await
}

/// 扫描单个媒体库根目录，并跳过调用方提供的未完成下载文件路径集合
/// （例如 qBittorrent / Transmission 当前未完成任务列表；PR B 将实时接入）。
pub async fn scan_library_root_with_skip_paths(
    library: &LibraryRepo,
    root: &LibraryRoot,
    skip_paths: &HashSet<PathBuf>,
) -> Result<ScanStats, EmbyError> {
    scan_library_root_internal(library, root, skip_paths, None, None).await
}

/// 扫描单个媒体库根目录，并应用下载器实时种子/文件快照：未完成文件进入 skip，
/// 已完成匹配文件回填绑定，在线下载器确认缺失的种子清理陈旧绑定。
pub async fn scan_library_root_with_downloader_state(
    library: &LibraryRepo,
    root: &LibraryRoot,
    managed_media_dir: Option<&Path>,
    downloader_state: &DownloaderScanState,
) -> Result<ScanStats, EmbyError> {
    scan_library_root_internal(
        library,
        root,
        &HashSet::new(),
        managed_media_dir,
        Some(downloader_state),
    )
    .await
}

fn sanitize_scan_relative_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in trimmed.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        if part.chars().any(char::is_control) {
            return None;
        }
        if part.as_bytes().get(1) == Some(&b':') || (cfg!(windows) && part.contains(':')) {
            return None;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn normalize_mapping_prefix(raw: &str) -> String {
    let mut normalized = raw.trim().replace('\\', "/");
    while normalized.len() > 1
        && normalized.ends_with('/')
        && !is_windows_drive_root_prefix(&normalized)
    {
        normalized.pop();
    }
    normalized
}

fn is_windows_drive_root_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

fn join_remote_path(save_path: &str, relative: &str) -> String {
    let base = save_path.replace('\\', "/");
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        relative.to_owned()
    } else {
        format!("{base}/{relative}")
    }
}

/// 按下载器显式 `remote_prefix -> local_prefix` 映射远程完整路径。
///
/// 统一分隔符为 `/` 后做**组件边界最长前缀匹配**：`/downloads` 可匹配
/// `/downloads/movies/a.mkv`，但绝不误匹配 `/downloads2/a.mkv`。命中时返回
/// `local_prefix + 剩余相对路径`；未命中时原样返回 `remote_full_path`。
/// 本函数只做显式前缀替换，不做任何目录后缀/文件名猜测。
#[must_use]
pub fn map_remote_path(remote_full_path: &str, mappings: &[DownloaderPathMapping]) -> String {
    let path = remote_full_path.replace('\\', "/");
    let mut best: Option<(usize, String)> = None;
    for mapping in mappings {
        let remote_prefix = normalize_mapping_prefix(&mapping.remote_prefix);
        if remote_prefix.is_empty() {
            continue;
        }
        let matched = if remote_prefix == "/" || is_windows_drive_root_prefix(&remote_prefix) {
            path.starts_with(&remote_prefix)
        } else {
            path == remote_prefix
                || (path.starts_with(&remote_prefix)
                    && path.as_bytes().get(remote_prefix.len()) == Some(&b'/'))
        };
        if !matched {
            continue;
        }
        if best
            .as_ref()
            .is_some_and(|(best_len, _)| *best_len >= remote_prefix.len())
        {
            continue;
        }
        let remainder = if path.len() == remote_prefix.len() {
            ""
        } else {
            let rest = &path[remote_prefix.len()..];
            rest.strip_prefix('/').unwrap_or(rest)
        };
        let local_prefix = normalize_mapping_prefix(&mapping.local_prefix);
        let local_prefix = if local_prefix.is_empty() {
            "/".to_owned()
        } else {
            local_prefix
        };
        let mapped = if remainder.is_empty() {
            local_prefix
        } else if local_prefix == "/" {
            format!("/{remainder}")
        } else if local_prefix.ends_with('/') {
            format!("{local_prefix}{remainder}")
        } else {
            format!("{local_prefix}/{remainder}")
        };
        best = Some((remote_prefix.len(), mapped));
    }
    match best {
        Some((_, mapped)) => mapped,
        None => remote_full_path.to_owned(),
    }
}

fn subtree_item_ids(existing: &HashMap<String, LibraryItem>, root_id: i64) -> Vec<i64> {
    let mut ids: HashSet<i64> = HashSet::from([root_id]);
    loop {
        let mut added = false;
        for item in existing.values() {
            if item
                .parent_id
                .is_some_and(|parent_id| ids.contains(&parent_id))
                && ids.insert(item.id)
            {
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    ids.into_iter().collect()
}

async fn scan_library_root_internal(
    library: &LibraryRepo,
    root: &LibraryRoot,
    skip_paths: &HashSet<PathBuf>,
    managed_media_dir: Option<&Path>,
    downloader_state: Option<&DownloaderScanState>,
) -> Result<ScanStats, EmbyError> {
    let lock = scan_root_lock(root.id);
    let _scan_guard = lock.try_lock().map_err(|_| EmbyError::ScanInProgress)?;

    // 先取已有条目快照，再遍历/写入：并发新增的条目不会因为快照过旧被误清理。
    let existing_items = library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root.id]),
            limit: None,
            include_missing: true,
            ..LibraryItemFilter::default()
        })
        .await?;

    let root_path = crate::stream::normalize_root_path(Path::new(&root.path));
    let kind = root.kind;
    let strm_enabled = root.strm_enabled;
    let walk_root = root_path.clone();
    // 相对 skip_paths 必须先相对媒体库根解析，绝不能相对服务端进程 CWD。
    // 文件可能尚不存在/已消失导致 canonicalize 失败，此时用 canonical 根 + 词法归一化，
    // 保证与数据库里的 canonical 条目路径仍能匹配（例如 macOS /var -> /private/var）。
    let canonical_root_base =
        std::fs::canonicalize(&root_path).unwrap_or_else(|_| root_path.clone());
    let walk_skip: HashSet<PathBuf> = skip_paths
        .iter()
        .map(|path| {
            let resolved = if path.is_absolute() {
                path.clone()
            } else {
                canonical_root_base.join(path)
            };
            std::fs::canonicalize(&resolved).unwrap_or_else(|_| normalize_lexical_path(&resolved))
        })
        .collect();
    let skip_for_seen = walk_skip.clone();
    let walk =
        run_blocking(move || walk_library_root(&walk_root, kind, strm_enabled, &walk_skip)).await?;
    let WalkOutcome {
        canonical_root,
        #[cfg(unix)]
        root_identity,
        root_dev,
        mut files,
        traversal_errors,
        truncated,
    } = walk;

    // 同盘挪动无损继承：旧路径消失但同根内出现相同 (st_dev, st_ino) 的新路径时，
    // 原地更新旧条目的 path，保留条目 ID、锁定标记、播放进度、托管封面与字幕。
    // 安全约束：同一 inode 若对应多条既有记录（活跃硬链接共存）或多个扫描路径共享，
    // 直接放弃继承，绝不猜测/劫持某一条活跃硬链接；size/mtime 不一致视为 inode 复用。
    let mut existing_items = existing_items;
    let mut inode_moved_ids: HashSet<i64> = HashSet::new();
    if is_video_root(kind) {
        let scanned_paths: HashSet<String> =
            files.iter().map(|file| file.path_string.clone()).collect();
        let mut existing_index: HashMap<String, usize> = HashMap::new();
        for (index, item) in existing_items.iter().enumerate() {
            existing_index.insert(item.path.clone(), index);
        }
        let mut existing_inode_counts: HashMap<(i64, i64), usize> = HashMap::new();
        for item in &existing_items {
            if !matches!(
                item.item_type,
                LibraryItemType::Movie | LibraryItemType::Episode
            ) {
                continue;
            }
            if let (Some(dev), Some(ino)) = (item.source_dev, item.source_ino) {
                *existing_inode_counts.entry((dev, ino)).or_insert(0) += 1;
            }
        }
        let mut scanned_inode_counts: HashMap<(i64, i64), usize> = HashMap::new();
        for file in &files {
            let (Some(dev), Some(ino)) = (file.source_dev, file.source_ino) else {
                continue;
            };
            *scanned_inode_counts.entry((dev, ino)).or_insert(0) += 1;
        }
        let mut inode_map: HashMap<(i64, i64), usize> = HashMap::new();
        for (index, item) in existing_items.iter().enumerate() {
            if !matches!(
                item.item_type,
                LibraryItemType::Movie | LibraryItemType::Episode
            ) {
                continue;
            }
            if scanned_paths.contains(&item.path) {
                continue;
            }
            if let (Some(dev), Some(ino)) = (item.source_dev, item.source_ino) {
                if existing_inode_counts.get(&(dev, ino)).copied().unwrap_or(0) > 1
                    || scanned_inode_counts.get(&(dev, ino)).copied().unwrap_or(0) > 1
                {
                    continue;
                }
                inode_map.entry((dev, ino)).or_insert(index);
            }
        }
        let mut moved: HashSet<usize> = HashSet::new();
        for file in &files {
            if existing_index.contains_key(&file.path_string) {
                continue;
            }
            let (Some(dev), Some(ino)) = (file.source_dev, file.source_ino) else {
                continue;
            };
            if existing_inode_counts.get(&(dev, ino)).copied().unwrap_or(0) > 1
                || scanned_inode_counts.get(&(dev, ino)).copied().unwrap_or(0) > 1
            {
                continue;
            }
            let Some(&index) = inode_map.get(&(dev, ino)) else {
                continue;
            };
            if moved.contains(&index) {
                continue;
            }
            let candidate = existing_items[index].clone();
            let old_path = candidate.path.clone();
            if scanned_paths.contains(&old_path) {
                continue;
            }
            if candidate.file_size != Some(file.size) || candidate.file_mtime != Some(file.mtime) {
                tracing::warn!(
                    old_path = %old_path,
                    new_path = %file.path_string,
                    "inode path inheritance skipped: size or mtime changed (possible inode reuse)"
                );
                continue;
            }
            match library
                .update_item_path_for_inode(
                    candidate.id,
                    root.id,
                    dev,
                    ino,
                    &old_path,
                    &file.path_string,
                )
                .await
            {
                Ok(Some(updated)) => {
                    if updated.id != candidate.id {
                        return Err(EmbyError::Internal(format!(
                            "inode path inheritance returned item {} instead of {}",
                            updated.id, candidate.id
                        )));
                    }
                    moved.insert(index);
                    inode_moved_ids.insert(updated.id);
                    existing_index.remove(&old_path);
                    existing_index.insert(updated.path.clone(), index);
                    existing_items[index] = updated;
                }
                Ok(None) => {}
                Err(omni_storage::StorageError::Conflict(_)) => {
                    tracing::warn!(
                        old_path = %old_path,
                        new_path = %file.path_string,
                        "inode path inheritance skipped: target path already exists"
                    );
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    let mut torrent_bindings: HashMap<String, Vec<(i64, String)>> = HashMap::new();
    let mut skip_paths_effective = skip_for_seen.clone();
    let mut effective_downloader_state = downloader_state;
    if let Some(state) = downloader_state {
        // 防御性快照聚合预算：超限时整份下载器快照按 Fail-Open 忽略（保留既有绑定，
        // 不误清理），与 omni-clients / library_safety 的聚合上限保持一致。
        const MAX_SCAN_SNAPSHOT_FILES: usize = 50_000;
        const MAX_SCAN_SNAPSHOT_PATH_BYTES: usize = 32 * 1024 * 1024;
        let mut snapshot_files = 0usize;
        let mut snapshot_path_bytes = 0usize;
        let mut snapshot_oversized = false;
        for torrent in &state.torrents {
            snapshot_files =
                snapshot_files.saturating_add(torrent.files.len().max(torrent.raw_file_count));
            for file in &torrent.files {
                snapshot_path_bytes = snapshot_path_bytes.saturating_add(file.relative_path.len());
            }
        }
        if snapshot_files > MAX_SCAN_SNAPSHOT_FILES
            || snapshot_path_bytes > MAX_SCAN_SNAPSHOT_PATH_BYTES
        {
            snapshot_oversized = true;
            tracing::warn!(
                snapshot_files,
                snapshot_path_bytes,
                "下载器快照超过安全上限，已按 Fail-Open 忽略本次快照并保留既有绑定"
            );
        }
        if !snapshot_oversized {
            let scanned_by_path: HashMap<String, usize> = files
                .iter()
                .enumerate()
                .map(|(index, item)| (item.path_string.clone(), index))
                .collect();
            let mut incomplete_paths: HashSet<String> = HashSet::new();
            for torrent in &state.torrents {
                let hash = torrent.torrent_hash.to_ascii_lowercase();
                let mappings = state
                    .path_mappings_by_downloader
                    .get(&torrent.downloader_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                for file in &torrent.files {
                    let Some(relative) = sanitize_scan_relative_path(&file.relative_path) else {
                        continue;
                    };
                    // 先做每下载器显式远程路径映射，再做精确规范化路径匹配：
                    // 映射后的完整路径必须精确命中当前 canonical_root 下的真实文件；
                    // 绝不按文件名/后缀跨目录猜测。
                    let remote_full = join_remote_path(&torrent.save_path, &relative);
                    let mapped = map_remote_path(&remote_full, mappings);
                    let direct = normalize_lexical_path(Path::new(&mapped));
                    let direct = std::fs::canonicalize(&direct).unwrap_or(direct);
                    if !direct.starts_with(&canonical_root) {
                        continue;
                    }
                    let direct_string = direct.to_string_lossy().into_owned();
                    let incomplete = !torrent.is_complete || !file.is_complete;
                    if incomplete {
                        incomplete_paths.insert(direct_string);
                    } else if let Some(&index) = scanned_by_path.get(&direct_string) {
                        torrent_bindings
                            .entry(files[index].path_string.clone())
                            .or_default()
                            .push((torrent.downloader_id, hash.clone()));
                    }
                }
            }
            if !incomplete_paths.is_empty() {
                files.retain(|file| !incomplete_paths.contains(&file.path_string));
                for path in &incomplete_paths {
                    torrent_bindings.remove(path);
                }
                skip_paths_effective.extend(incomplete_paths.iter().map(PathBuf::from));
            }
            for candidates in torrent_bindings.values_mut() {
                candidates.sort();
                candidates.dedup();
            }
        } else {
            effective_downloader_state = None;
        }
    }
    let downloader_state = effective_downloader_state;

    let existing_was_empty = existing_items.is_empty();
    let saw_scanned_files = !files.is_empty();
    let mut context = ScanContext {
        library,
        root_id: root.id,
        existing: existing_items
            .into_iter()
            .map(|item| (item.path.clone(), item))
            .collect(),
        seen: HashSet::new(),
        series_ids: HashMap::new(),
        season_ids: HashMap::new(),
        album_ids: HashMap::new(),
        series_metadata_cache: HashMap::new(),
        inode_moved_ids,
        managed_media_dir: managed_media_dir.map(Path::to_path_buf),
        pending_leaves: Vec::new(),
        stats: ScanStats {
            root_id: root.id,
            files_seen: u64::try_from(files.len()).unwrap_or(u64::MAX),
            errors: traversal_errors,
            traversal_errors,
            truncated,
            ..ScanStats::default()
        },
    };

    // skip_paths 命中的既有数据库路径必须视为本次扫描仍存在：不探测、不 upsert，
    // 也不被 prune 误删。
    for item in context.existing.values() {
        if skip_paths_effective.contains(Path::new(&item.path)) {
            context.seen.insert(item.path.clone());
        }
    }

    let allowed_hosts = root.strm_allowed_hosts.clone();
    match kind {
        LibraryRootKind::Audiobooks => {
            // 有声书按「工作单元」扫描：单文件书，或目录书（父条目 + 曲目）。
            for unit in plan_audiobook_units(&canonical_root, files) {
                match unit {
                    AudiobookUnit::Single(file) => {
                        process_single_audiobook(&mut context, &canonical_root, file).await?;
                    }
                    AudiobookUnit::Folder {
                        directory,
                        directory_path,
                        tracks,
                    } => {
                        process_folder_audiobook(
                            &mut context,
                            &canonical_root,
                            directory,
                            directory_path,
                            tracks,
                        )
                        .await?;
                    }
                }
                if context.pending_leaves.len() >= LIBRARY_UPSERT_BATCH_SIZE {
                    context.flush_leaves().await?;
                }
            }
        }
        LibraryRootKind::Music => {
            for file in files {
                process_music_candidate(&mut context, &canonical_root, file).await?;
                if context.pending_leaves.len() >= LIBRARY_UPSERT_BATCH_SIZE {
                    context.flush_leaves().await?;
                }
            }
        }
        LibraryRootKind::Movies | LibraryRootKind::TvShows | LibraryRootKind::Mixed => {
            for file in files {
                let tv = match kind {
                    LibraryRootKind::Movies => {
                        locked_tv_info(&context, &file, &canonical_root).unwrap_or(None)
                    }
                    LibraryRootKind::TvShows => {
                        if let Some(locked) = locked_tv_info(&context, &file, &canonical_root) {
                            locked
                        } else {
                            match derive_tv_file_info(&file.path, &canonical_root) {
                                Some(info) => Some(info),
                                None => {
                                    // 非剧集命名：计入已扫描与错误，但绝不入库。若该路径已有
                                    // 条目（例如改名后失去剧集标记），保留其路径避免被清理删除。
                                    context.stats.files_scanned =
                                        context.stats.files_scanned.saturating_add(1);
                                    context.stats.errors = context.stats.errors.saturating_add(1);
                                    if context.existing.contains_key(&file.path_string) {
                                        context.seen.insert(file.path_string.clone());
                                    }
                                    continue;
                                }
                            }
                        }
                    }
                    LibraryRootKind::Mixed => {
                        classify_mixed_video(&context, &canonical_root, &file)
                    }
                    _ => None,
                };
                process_video_candidate(&mut context, &canonical_root, &allowed_hosts, file, tv)
                    .await?;
                if context.pending_leaves.len() >= LIBRARY_UPSERT_BATCH_SIZE {
                    context.flush_leaves().await?;
                }
            }
        }
    }

    // 所有叶子条目必须在清理判定前落库并计入 `seen`（否则新库会被误判为空挂载）。
    context.flush_leaves().await?;

    // 挂载盘号基线（root_dev）：只在健康扫描且确实见到文件时持久化，绝不把首次
    // 空目录/未挂载时的父盘 st_dev 写入而永久锁死根目录。若当前盘号与基线不一致，
    // 但该根在 DB 中没有任何条目且本次健康见到文件，则允许重新建立基线。
    let scan_healthy = !context.stats.truncated
        && context.stats.traversal_errors == 0
        && context.stats.file_errors == 0;
    let saw_files = saw_scanned_files;
    let root_dev_consistent = root.root_dev.is_none()
        || root.root_dev == root_dev
        || (existing_was_empty && scan_healthy && saw_files);
    if root_dev_consistent && scan_healthy && saw_files && root.root_dev != root_dev {
        library.set_root_dev(root.id, root_dev).await?;
    }

    // 下载器绑定回填与陈旧绑定清理：只处理在线下载器；离线下载器的绑定原样保留。
    if let Some(state) = downloader_state {
        let mut online_hashes: HashMap<i64, HashSet<String>> = HashMap::new();
        for id in &state.online_downloader_ids {
            online_hashes.insert(*id, HashSet::new());
        }
        for torrent in &state.torrents {
            online_hashes
                .entry(torrent.downloader_id)
                .or_default()
                .insert(torrent.torrent_hash.to_ascii_lowercase());
        }
        let reconcile_bindings = root_dev_consistent
            && !context.stats.truncated
            && context.stats.traversal_errors == 0
            && context.stats.file_errors == 0;
        let current_items = library
            .list_items(&LibraryItemFilter {
                root_ids: Some(vec![root.id]),
                limit: None,
                include_missing: true,
                ..LibraryItemFilter::default()
            })
            .await?;
        for item in current_items {
            let mut effective_downloader = item.downloader_id;
            let mut effective_hash = item.torrent_hash.clone();
            if let (Some(downloader_id), Some(hash)) =
                (effective_downloader, effective_hash.as_deref())
            {
                let normalized_hash = hash.to_ascii_lowercase();
                if let Some(hashes) = online_hashes.get(&downloader_id) {
                    if !hashes.contains(&normalized_hash)
                        && library
                            .clear_item_torrent_binding(item.id, downloader_id, hash)
                            .await?
                    {
                        effective_downloader = None;
                        effective_hash = None;
                    }
                }
            }
            if !reconcile_bindings || item.missing_since.is_some() {
                continue;
            }
            let Some(candidates) = torrent_bindings.get(&item.path) else {
                continue;
            };
            if candidates.len() != 1 {
                tracing::warn!(
                    item_id = item.id,
                    candidate_count = candidates.len(),
                    "ambiguous torrent binding skipped"
                );
                continue;
            }
            let (downloader_id, hash) = &candidates[0];
            if effective_downloader == Some(*downloader_id)
                && effective_hash.as_deref() == Some(hash.as_str())
            {
                continue;
            }
            if let (Some(old_downloader), Some(old_hash)) =
                (effective_downloader, effective_hash.as_deref())
            {
                let old_still_present = online_hashes
                    .get(&old_downloader)
                    .is_none_or(|hashes| hashes.contains(&old_hash.to_ascii_lowercase()));
                if old_still_present {
                    continue;
                }
            }
            library
                .set_item_torrent_binding(item.id, root.id, *downloader_id, hash)
                .await?;
        }
    }

    // 清理保护：截断、目录遍历错误（如无权限子目录/子目录被替换为 symlink）、任何
    // 单文件读取/解析错误或空挂载（root 为空但库里仍有条目，典型于 NFS/SMB 挂载
    // 掉线）时绝不删除任何条目与用户播放状态。
    let empty_mount = context.seen.is_empty() && !context.existing.is_empty();
    if root_dev_consistent
        && !context.stats.truncated
        && context.stats.traversal_errors == 0
        && context.stats.file_errors == 0
        && !empty_mount
    {
        // 清理前复核根目录身份：canonical 路径与 Unix (dev, ino) 都必须与遍历开始时
        // 一致，否则 abort prune 并返回错误。
        #[cfg(unix)]
        revalidate_root_before_prune(&root_path, &canonical_root, root_identity)?;
        #[cfg(not(unix))]
        revalidate_root_before_prune(&root_path, &canonical_root)?;
        let root_ids = [root.id];
        let before = library.item_counts(Some(&root_ids)).await?.total;
        // 视频条目源文件消失：不硬删行（保留观看进度/托管封面/字幕），原子写入
        // missing_since；后续健康扫描若文件恢复则 upsert 自动清空。
        let soft_missing_ids: HashSet<i64> = context
            .existing
            .values()
            .filter(|item| {
                matches!(
                    item.item_type,
                    LibraryItemType::Movie | LibraryItemType::Episode
                ) && item.missing_since.is_none()
                    && !item.path.starts_with("virtual://")
                    && !context.seen.contains(&item.path)
            })
            .map(|item| item.id)
            .collect();
        if !soft_missing_ids.is_empty() {
            let ids: Vec<i64> = soft_missing_ids.iter().copied().collect();
            library
                .mark_items_missing(root.id, &ids, omni_storage::unix_now())
                .await?;
        }
        // 保护所有活跃/失联条目的祖先父行（Series/Season）：即使父行自身路径不在本次
        // seen 中（例如锁定单集/跨季移动后的旧季），也绝不删除仍被活跃或失联子条目引用的
        // 父行，避免 ON DELETE CASCADE 级联误删 Episode 与失联记录。
        let mut protected_parent_ids: HashSet<i64> = HashSet::new();
        for item in context.existing.values() {
            let kept = context.seen.contains(&item.path)
                || soft_missing_ids.contains(&item.id)
                || (matches!(
                    item.item_type,
                    LibraryItemType::Movie | LibraryItemType::Episode
                ) && item.missing_since.is_some());
            if !kept {
                continue;
            }
            let mut parent_id = item.parent_id;
            let mut depth = 0usize;
            while let Some(pid) = parent_id {
                depth += 1;
                if depth > 16 || !protected_parent_ids.insert(pid) {
                    break;
                }
                let Some(parent) = context
                    .existing
                    .values()
                    .find(|candidate| candidate.id == pid)
                else {
                    break;
                };
                parent_id = parent.parent_id;
            }
        }
        let stale: Vec<String> = context
            .existing
            .keys()
            .filter(|path| !context.seen.contains(path.as_str()))
            .cloned()
            .collect();
        let mut virtual_stale: Vec<(String, i64)> = Vec::new();
        let mut removed_ids: HashSet<i64> = HashSet::new();
        for path in stale {
            let Some(item) = context.existing.get(&path) else {
                continue;
            };
            if matches!(
                item.item_type,
                LibraryItemType::Movie | LibraryItemType::Episode
            ) && (soft_missing_ids.contains(&item.id) || item.missing_since.is_some())
            {
                continue;
            }
            if path.starts_with("virtual://") {
                if !protected_parent_ids.contains(&item.id) {
                    virtual_stale.push((path, item.id));
                }
            } else {
                if matches!(
                    item.item_type,
                    LibraryItemType::Series | LibraryItemType::Season
                ) && protected_parent_ids.contains(&item.id)
                {
                    continue;
                }
                let subtree_ids = subtree_item_ids(&context.existing, item.id);
                if library.delete_item_by_path(root.id, &path).await? {
                    removed_ids.extend(subtree_ids);
                }
            }
        }
        // 清理空的孤儿虚拟父节点：仅在没有任何子条目时删除，多轮直到稳定。
        loop {
            let mut removed_any = false;
            let mut remaining = Vec::new();
            for (path, id) in virtual_stale {
                if library.delete_item_if_childless(id).await? {
                    removed_any = true;
                    removed_ids.insert(id);
                } else {
                    remaining.push((path, id));
                }
            }
            virtual_stale = remaining;
            if !removed_any || virtual_stale.is_empty() {
                break;
            }
        }
        if let Some(managed_media_dir) = managed_media_dir {
            for item_id in removed_ids {
                if let Err(error) =
                    crate::managed::remove_managed_item_dirs(managed_media_dir, item_id)
                {
                    tracing::warn!(
                        item_id,
                        error = %error,
                        "failed to clean managed artwork/subtitle directories for pruned item"
                    );
                }
            }
        }
        let after = library.item_counts(Some(&root_ids)).await?.total;
        context.stats.items_removed = before.saturating_sub(after);
    } else {
        context.stats.prune_skipped = true;
        tracing::warn!(
            root_id = root.id,
            truncated = context.stats.truncated,
            traversal_errors = context.stats.traversal_errors,
            file_errors = context.stats.file_errors,
            empty_mount,
            root_dev_consistent,
            "library scan skipped stale item pruning"
        );
    }

    Ok(context.stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_storage::{
        CredentialVault, Database, LibraryIdentityUpdate, LibrarySubtitleRepo, NewLibraryRoot,
        NewLibrarySubtitle, NewUser, PlayStateRepo, UserRepo,
    };

    /// 全局扫描信号量只有 2 个 permit：测试并行运行时第三个并发扫描会立即
    /// 返回 `Busy`，因此仅测试侧用互斥锁把扫描用例串行化（生产行为不变）。
    static SCAN_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn temp_dir(tag: &str) -> TempDir {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "omni-emby-scanner-{tag}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir is created");
        TempDir { path }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent directory is created");
        }
        std::fs::write(path, bytes).expect("test file is written");
    }

    async fn setup(
        tag: &str,
        kind: LibraryRootKind,
        strm_enabled: bool,
        hosts: &[&str],
    ) -> (TempDir, Database, LibraryRepo, LibraryRoot) {
        let dir = temp_dir(tag);
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("test database initializes");
        let library = LibraryRepo::new(database.pool().clone());
        let root_dir = dir.path().join("library");
        std::fs::create_dir_all(&root_dir).expect("library root directory is created");
        let root = library
            .create_root(&NewLibraryRoot {
                name: "Test Library".to_owned(),
                kind,
                path: root_dir.to_string_lossy().into_owned(),
                strm_enabled,
                strm_allowed_hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
                enabled: true,
            })
            .await
            .expect("library root is created");
        (dir, database, library, root)
    }

    async fn all_items(library: &LibraryRepo, root: &LibraryRoot) -> Vec<LibraryItem> {
        library
            .list_items(&LibraryItemFilter {
                root_ids: Some(vec![root.id]),
                limit: None,
                ..LibraryItemFilter::default()
            })
            .await
            .expect("items are listed")
    }

    fn canonical_string(path: &Path) -> String {
        std::fs::canonicalize(path)
            .expect("fixture path canonicalizes")
            .to_string_lossy()
            .into_owned()
    }

    fn minimal_wav() -> Vec<u8> {
        let mut bytes = Vec::with_capacity(44);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&36_u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&8_000_u32.to_le_bytes());
        bytes.extend_from_slice(&8_000_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&8_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes
    }

    #[test]
    fn movie_name_cleanup_and_year_detection() {
        assert_eq!(
            parse_movie_name("Inception (2010)"),
            ("Inception".to_owned(), Some(2010))
        );
        assert_eq!(
            parse_movie_name("The.Matrix.1999.1080p.BluRay"),
            ("The Matrix".to_owned(), Some(1999))
        );
        assert_eq!(
            parse_movie_name("Some_Movie_[Directors Cut]"),
            ("Some Movie".to_owned(), None)
        );
        assert_eq!(
            parse_movie_name("No Year Here"),
            ("No Year Here".to_owned(), None)
        );
        assert_eq!(
            parse_movie_name("1800 Early Film 1900"),
            ("1800 Early Film".to_owned(), Some(1900))
        );
    }

    #[test]
    fn episode_markers_are_case_insensitive_and_bounded() {
        let marker = find_episode_marker("My Show s01e02").expect("sxxexx marker");
        assert_eq!((marker.season, marker.episode), (1, 2));
        let marker = find_episode_marker("My Show 2X03").expect("nxm marker");
        assert_eq!((marker.season, marker.episode), (2, 3));
        assert!(find_episode_marker("My Show 1080x720").is_none());
        assert!(find_episode_marker("My Show Season 1").is_none());
        let marker = find_episode_marker("Show S01E02 - The Title").expect("marker");
        assert_eq!(
            clean_name(&"Show S01E02 - The Title"[marker.end..]),
            "The Title"
        );
    }

    #[test]
    fn season_directory_names() {
        assert_eq_season("Season 01", Some(1));
        assert_eq!(parse_season_directory_name("season 2"), Some(2));
        assert_eq!(parse_season_directory_name("Specials"), Some(0));
        assert_eq!(parse_season_directory_name("S03"), Some(3));
        assert_eq!(parse_season_directory_name("My Show"), None);
    }

    fn assert_eq_season(name: &str, expected: Option<i64>) {
        assert_eq!(parse_season_directory_name(name), expected);
    }

    #[tokio::test]
    async fn movies_scan_uses_nfo_local_images_subtitles_and_strm() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("movies", LibraryRootKind::Movies, true, &["nas.local"]).await;
        let root_dir = PathBuf::from(&root.path);
        let movie_dir = root_dir.join("Movies").join("Inception (2010)");
        let movie_path = movie_dir.join("Inception (2010).mkv");
        write_file(&movie_path, b"not a real matroska file");
        write_file(
            &movie_dir.join("Inception (2010).nfo"),
            br#"<?xml version="1.0" encoding="UTF-8"?>
<movie>
  <title>Inception NFO</title>
  <originaltitle>Inception Original</originaltitle>
  <year>2010</year>
  <plot>Dreams within dreams.</plot>
  <tmdbid>27205</tmdbid>
  <imdbid>tt1375666</imdbid>
  <premiered>2010-07-16</premiered>
</movie>"#,
        );
        write_file(
            &movie_dir.join("poster.jpg"),
            &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10],
        );
        write_file(
            &movie_dir.join("Inception (2010).zh.ass"),
            b"[Script Info]\n",
        );
        let strm_path = root_dir.join("Remote.strm");
        write_file(&strm_path, b"http://nas.local:8080/media/remote.mkv\n");

        let first = scan_library_root(&library, &root)
            .await
            .expect("first scan succeeds");
        assert_eq!(first.root_id, root.id);
        assert_eq!(first.files_seen, 2);
        assert_eq!(first.files_scanned, 2);
        assert_eq!(first.skipped_unchanged, 0);
        assert_eq!(first.items_added, 2);
        assert_eq!(first.items_updated, 0);
        assert_eq!(first.items_removed, 0);
        assert_eq!(first.errors, 0);
        assert!(!first.truncated);

        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 2);

        let movie = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Movie && !item.is_strm)
            .expect("movie item exists");
        let canonical_movie_dir = canonical_string(&movie_dir);
        assert_eq!(movie.path, canonical_string(&movie_path));
        assert_eq!(movie.parent_id, None);
        assert_eq!(movie.title, "Inception NFO");
        assert_eq!(movie.sort_title, "inception nfo");
        assert_eq!(movie.original_title.as_deref(), Some("Inception Original"));
        assert_eq!(movie.overview.as_deref(), Some("Dreams within dreams."));
        assert_eq!(movie.year, Some(2010));
        assert_eq!(movie.premiere_date.as_deref(), Some("2010-07-16"));
        assert_eq!(movie.tmdb_id.as_deref(), Some("27205"));
        assert_eq!(movie.imdb_id.as_deref(), Some("tt1375666"));
        assert_eq!(movie.container.as_deref(), Some("mkv"));
        assert!(!movie.is_strm);
        let movie_size = i64::try_from(std::fs::metadata(&movie_path).expect("metadata").len())
            .expect("movie size fits i64");
        assert_eq!(movie.file_size, Some(movie_size));
        assert!(movie.file_mtime.is_some());
        let expected_poster = format!("{canonical_movie_dir}/poster.jpg");
        assert_eq!(movie.poster_path.as_deref(), Some(expected_poster.as_str()));
        assert_eq!(movie.backdrop_path, None);
        assert_eq!(movie.poster_url, None);
        assert_eq!(movie.backdrop_url, None);
        assert_eq!(movie.etag.as_ref().map(String::len), Some(32));

        let subtitle = movie
            .media_streams
            .iter()
            .find(|stream| stream.stream_type == MediaStreamType::Subtitle)
            .expect("external subtitle stream exists");
        assert_eq!(subtitle.language.as_deref(), Some("zh"));
        assert_eq!(subtitle.codec, "ass");
        assert!(subtitle.is_external);
        assert_eq!(subtitle.subtitle_format.as_deref(), Some("ass"));
        let expected_subtitle = format!("{canonical_movie_dir}/Inception (2010).zh.ass");
        assert_eq!(
            subtitle.external_path.as_deref(),
            Some(expected_subtitle.as_str())
        );

        let strm = items
            .iter()
            .find(|item| item.is_strm)
            .expect("strm item exists");
        assert_eq!(strm.title, "Remote");
        assert_eq!(strm.container.as_deref(), Some("mkv"));
        assert_eq!(strm.path, canonical_string(&strm_path));
        assert!(strm.media_streams.is_empty());
        assert!(strm.chapters.is_empty());
        assert_eq!(strm.markers, Markers::default());
        let strm_size = i64::try_from(std::fs::metadata(&strm_path).expect("metadata").len())
            .expect("strm size fits i64");
        assert_eq!(strm.file_size, Some(strm_size));
        let rendered = serde_json::to_string(&strm).expect("strm item serializes");
        assert!(!rendered.contains("nas.local"));
        assert!(!rendered.contains("http://"));
        assert!(!rendered.contains("remote.mkv"));

        let second = scan_library_root(&library, &root)
            .await
            .expect("second scan succeeds");
        assert_eq!(second.files_seen, 2);
        assert_eq!(second.files_scanned, 0);
        assert_eq!(second.skipped_unchanged, 2);
        assert_eq!(second.items_added, 0);
        assert_eq!(second.items_updated, 0);
        assert_eq!(second.items_removed, 0);
        assert_eq!(second.errors, 0);

        std::fs::remove_file(&movie_path).expect("movie file is removed");
        let third = scan_library_root(&library, &root)
            .await
            .expect("cleanup scan succeeds");
        assert_eq!(third.files_seen, 1);
        assert_eq!(third.files_scanned, 0);
        assert_eq!(third.skipped_unchanged, 1);
        assert_eq!(third.items_added, 0);
        assert_eq!(third.items_updated, 0);
        assert_eq!(third.items_removed, 1);
        assert_eq!(third.errors, 0);
        let remaining = all_items(&library, &root).await;
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].is_strm);
    }

    #[tokio::test]
    async fn tv_scan_builds_series_season_episode_hierarchy() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        TVSHOW_NFO_READS.store(0, Ordering::Relaxed);
        let (_dir, _database, library, root) =
            setup("tv", LibraryRootKind::TvShows, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let show_dir = root_dir.join("TV").join("My Show");
        write_file(
            &show_dir.join("tvshow.nfo"),
            br#"<tvshow>
  <title>My Show</title>
  <originaltitle>My Show Original</originaltitle>
  <year>2020</year>
  <plot>Series plot.</plot>
  <tmdbid>12345</tmdbid>
  <imdbid>tt0000123</imdbid>
  <premiered>2020-01-02</premiered>
</tvshow>"#,
        );
        write_file(&show_dir.join("poster.jpg"), &[0xFF, 0xD8, 0xFF, 0xE0]);
        let season_one = show_dir.join("Season 01");
        let episode_one = season_one.join("My Show S01E01.mkv");
        write_file(&episode_one, b"episode one bytes");
        write_file(
            &season_one.join("My Show S01E01.nfo"),
            br#"<episodedetails>
  <title>Pilot</title>
  <plot>First episode.</plot>
  <tmdbid>9001</tmdbid>
  <imdbid>tt9000001</imdbid>
  <premiered>2020-01-02</premiered>
</episodedetails>"#,
        );
        write_file(&season_one.join("poster.png"), b"\x89PNG\r\n\x1a\n");
        let episode_two = season_one.join("My Show S01E02.mkv");
        write_file(&episode_two, b"episode two bytes");
        let season_two = show_dir.join("Season 02");
        let episode_three = season_two.join("My Show 2x03.mkv");
        write_file(&episode_three, b"episode three bytes");
        let specials = show_dir.join("Specials");
        let episode_special = specials.join("My Show S00E01.mkv");
        write_file(&episode_special, b"special bytes");

        let stats = scan_library_root(&library, &root)
            .await
            .expect("tv scan succeeds");
        assert_eq!(
            TVSHOW_NFO_READS.load(Ordering::Relaxed),
            1,
            "tvshow.nfo must be read once per series directory across all episodes"
        );
        assert_eq!(stats.files_seen, 4);
        assert_eq!(stats.files_scanned, 4);
        assert_eq!(stats.items_added, 8);
        assert_eq!(stats.items_updated, 0);
        assert_eq!(stats.items_removed, 0);
        assert_eq!(stats.errors, 0);
        assert!(!stats.truncated);

        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 8);

        let series_items: Vec<&LibraryItem> = items
            .iter()
            .filter(|item| item.item_type == LibraryItemType::Series)
            .collect();
        assert_eq!(series_items.len(), 1);
        let series = series_items[0];
        let canonical_show = canonical_string(&show_dir);
        assert_eq!(series.path, "virtual://series/tmdb/12345");
        assert_eq!(series.title, "My Show");
        assert_eq!(series.sort_title, "my show");
        assert_eq!(series.original_title.as_deref(), Some("My Show Original"));
        assert_eq!(series.overview.as_deref(), Some("Series plot."));
        assert_eq!(series.year, Some(2020));
        assert_eq!(series.tmdb_id.as_deref(), Some("12345"));
        assert_eq!(series.imdb_id.as_deref(), Some("tt0000123"));
        assert_eq!(series.premiere_date.as_deref(), Some("2020-01-02"));
        assert_eq!(series.parent_id, None);
        let expected_series_poster = format!("{canonical_show}/poster.jpg");
        assert_eq!(
            series.poster_path.as_deref(),
            Some(expected_series_poster.as_str())
        );

        let season_one_item = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Season && item.season_number == Some(1))
            .expect("season 1 exists");
        let canonical_season_one = canonical_string(&season_one);
        assert_eq!(season_one_item.path, "virtual://season/tmdb/12345/1");
        assert_eq!(season_one_item.title, "Season 1");
        assert_eq!(season_one_item.sort_title, "season 1");
        assert_eq!(season_one_item.parent_id, Some(series.id));
        let expected_season_poster = format!("{canonical_season_one}/poster.png");
        assert_eq!(
            season_one_item.poster_path.as_deref(),
            Some(expected_season_poster.as_str())
        );

        let season_two_item = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Season && item.season_number == Some(2))
            .expect("season 2 exists");
        assert_eq!(season_two_item.title, "Season 2");
        assert_eq!(season_two_item.parent_id, Some(series.id));
        assert_eq!(season_two_item.path, "virtual://season/tmdb/12345/2");

        let specials_item = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Season && item.season_number == Some(0))
            .expect("specials exists");
        assert_eq!(specials_item.title, "Specials");
        assert_eq!(specials_item.parent_id, Some(series.id));
        assert_eq!(specials_item.path, "virtual://season/tmdb/12345/0");

        let episode_one_item = items
            .iter()
            .find(|item| item.path == canonical_string(&episode_one))
            .expect("episode 1 exists");
        assert_eq!(episode_one_item.item_type, LibraryItemType::Episode);
        assert_eq!(episode_one_item.title, "Pilot");
        assert_eq!(episode_one_item.sort_title, "pilot");
        assert_eq!(episode_one_item.parent_id, Some(season_one_item.id));
        assert_eq!(episode_one_item.season_number, Some(1));
        assert_eq!(episode_one_item.episode_number, Some(1));
        assert_eq!(episode_one_item.overview.as_deref(), Some("First episode."));
        assert_eq!(episode_one_item.tmdb_id.as_deref(), Some("9001"));
        assert_eq!(episode_one_item.imdb_id.as_deref(), Some("tt9000001"));
        assert_eq!(
            episode_one_item.premiere_date.as_deref(),
            Some("2020-01-02")
        );
        assert_eq!(episode_one_item.container.as_deref(), Some("mkv"));

        let episode_two_item = items
            .iter()
            .find(|item| item.path == canonical_string(&episode_two))
            .expect("episode 2 exists");
        assert_eq!(episode_two_item.item_type, LibraryItemType::Episode);
        assert_eq!(episode_two_item.title, "My Show S01E02");
        assert_eq!(episode_two_item.parent_id, Some(season_one_item.id));
        assert_eq!(episode_two_item.season_number, Some(1));
        assert_eq!(episode_two_item.episode_number, Some(2));

        let episode_three_item = items
            .iter()
            .find(|item| item.path == canonical_string(&episode_three))
            .expect("episode 3 exists");
        assert_eq!(episode_three_item.parent_id, Some(season_two_item.id));
        assert_eq!(episode_three_item.season_number, Some(2));
        assert_eq!(episode_three_item.episode_number, Some(3));
        assert_eq!(episode_three_item.title, "My Show 2x03");

        let special_item = items
            .iter()
            .find(|item| item.path == canonical_string(&episode_special))
            .expect("special episode exists");
        assert_eq!(special_item.parent_id, Some(specials_item.id));
        assert_eq!(special_item.season_number, Some(0));
        assert_eq!(special_item.episode_number, Some(1));

        let second = scan_library_root(&library, &root)
            .await
            .expect("tv rescan succeeds");
        assert_eq!(second.files_seen, 4);
        assert_eq!(second.files_scanned, 0);
        assert_eq!(second.skipped_unchanged, 4);
        assert_eq!(second.items_added, 0);
        assert_eq!(second.items_updated, 0);
        assert_eq!(second.items_removed, 0);
        assert_eq!(second.errors, 0);
    }

    #[tokio::test]
    async fn music_scan_creates_album_and_audio_items() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("music", LibraryRootKind::Music, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let album_dir = root_dir
            .join("Music")
            .join("Album Artist")
            .join("Album Name");
        let track_path = album_dir.join("track01.wav");
        write_file(&track_path, &minimal_wav());
        write_file(&album_dir.join("cover.jpg"), &[0xFF, 0xD8, 0xFF, 0xE0]);

        let stats = scan_library_root(&library, &root)
            .await
            .expect("music scan succeeds");
        assert_eq!(stats.files_seen, 1);
        assert_eq!(stats.files_scanned, 1);
        assert_eq!(stats.skipped_unchanged, 0);
        assert_eq!(stats.items_added, 2);
        assert_eq!(stats.items_updated, 0);
        assert_eq!(stats.items_removed, 0);
        assert!(stats.errors <= 1, "a minimal wav may fail tag reading");
        assert!(!stats.truncated);

        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 2);
        let album = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::MusicAlbum)
            .expect("album item exists");
        let audio = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Audio)
            .expect("audio item exists");
        let canonical_album_dir = canonical_string(&album_dir);
        assert_eq!(album.path, canonical_album_dir);
        assert_eq!(album.parent_id, None);
        assert_eq!(album.title, "Album Name");
        let expected_cover = format!("{canonical_album_dir}/cover.jpg");
        assert_eq!(album.poster_path.as_deref(), Some(expected_cover.as_str()));
        assert_eq!(audio.path, canonical_string(&track_path));
        assert_eq!(audio.parent_id, Some(album.id));
        assert_eq!(audio.title, "track01");
        assert_eq!(audio.container.as_deref(), Some("wav"));
        assert_eq!(audio.media_streams.len(), 1);
        let stream = &audio.media_streams[0];
        assert_eq!(stream.index, 0);
        assert_eq!(stream.stream_type, MediaStreamType::Audio);
        assert_eq!(stream.codec, "pcm_s16le");
        assert!(stream.is_default);
        assert_eq!(audio.poster_path.as_deref(), Some(expected_cover.as_str()));
        assert_eq!(audio.etag.as_ref().map(String::len), Some(32));
        assert!(audio.file_size.is_some());
        assert!(audio.file_mtime.is_some());

        let second = scan_library_root(&library, &root)
            .await
            .expect("music rescan succeeds");
        assert_eq!(second.files_seen, 1);
        assert_eq!(second.files_scanned, 0);
        assert_eq!(second.skipped_unchanged, 1);
        assert_eq!(second.items_added, 0);
        assert_eq!(second.items_updated, 0);
        assert_eq!(second.items_removed, 0);
    }

    #[tokio::test]
    async fn music_scan_batches_600_leaves_across_chunks_and_rescans_idempotently() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("music-batch", LibraryRootKind::Music, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let album_dir = root_dir.join("Batch Artist").join("Batch Album");
        std::fs::create_dir_all(&album_dir).expect("album dir");
        let wav = minimal_wav();
        for index in 0..600 {
            write_file(&album_dir.join(format!("track-{index:03}.wav")), &wav);
        }

        let first = scan_library_root(&library, &root)
            .await
            .expect("batched music scan succeeds");
        assert_eq!(first.files_seen, 600);
        assert_eq!(first.files_scanned, 600);
        assert_eq!(
            first.items_added, 601,
            "1 album parent + 600 leaf audio items across three 250-item flushes"
        );
        assert_eq!(first.items_updated, 0);
        assert_eq!(first.items_removed, 0);

        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 601);
        let album = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::MusicAlbum)
            .expect("album parent exists");
        let audio: Vec<&LibraryItem> = items
            .iter()
            .filter(|item| item.item_type == LibraryItemType::Audio)
            .collect();
        assert_eq!(audio.len(), 600);
        assert!(audio.iter().all(|item| item.parent_id == Some(album.id)));
        let mut ids: Vec<i64> = audio.iter().map(|item| item.id).collect();
        ids.sort_unstable();
        assert_eq!(
            ids.last().copied().unwrap_or(0) - ids.first().copied().unwrap_or(0) + 1,
            600,
            "batched leaf rows must be contiguous in input order"
        );
        let mut paths: Vec<&str> = audio.iter().map(|item| item.path.as_str()).collect();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(paths.len(), 600);

        let second = scan_library_root(&library, &root)
            .await
            .expect("music rescan succeeds");
        assert_eq!(second.files_seen, 600);
        assert_eq!(second.files_scanned, 0, "unchanged files must skip probing");
        assert_eq!(second.skipped_unchanged, 600);
        assert_eq!(second.items_added, 0, "unchanged files must skip upserts");
        assert_eq!(second.items_updated, 0);
        assert_eq!(second.items_removed, 0);
        assert_eq!(all_items(&library, &root).await.len(), 601);
    }

    #[tokio::test]
    async fn strm_with_disallowed_host_is_an_error_and_not_stored() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("strm-host", LibraryRootKind::Movies, true, &["nas.local"]).await;
        let root_dir = PathBuf::from(&root.path);
        write_file(
            &root_dir.join("Bad.strm"),
            b"http://evil.example:8080/media/remote.mkv\n",
        );

        let stats = scan_library_root(&library, &root)
            .await
            .expect("scan completes");
        assert_eq!(stats.files_seen, 1);
        assert_eq!(stats.files_scanned, 1);
        assert_eq!(stats.errors, 1);
        assert_eq!(stats.items_added, 0);
        assert_eq!(stats.items_updated, 0);
        assert_eq!(stats.items_removed, 0);
        assert!(all_items(&library, &root).await.is_empty());
    }

    #[tokio::test]
    async fn tv_files_without_episode_marker_are_errors_and_not_stored() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("tv-invalid", LibraryRootKind::TvShows, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        write_file(&root_dir.join("My Show").join("random clip.mkv"), b"bytes");

        let stats = scan_library_root(&library, &root)
            .await
            .expect("scan completes");
        assert_eq!(stats.files_seen, 1);
        assert_eq!(stats.files_scanned, 1);
        assert_eq!(stats.errors, 1);
        assert_eq!(stats.items_added, 0);
        assert!(all_items(&library, &root).await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_files_and_directories_are_skipped() {
        use std::os::unix::fs::symlink;

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("symlinks", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let outside_dir = dir.path().join("outside");
        let outside_file = outside_dir.join("secret.mkv");
        write_file(&outside_file, b"outside bytes");
        write_file(&outside_dir.join("nested.mkv"), b"outside nested bytes");
        write_file(&root_dir.join("real.mkv"), b"inside bytes");
        symlink(&outside_file, root_dir.join("linked.mkv")).expect("file symlink is created");
        symlink(&outside_dir, root_dir.join("linked-dir")).expect("dir symlink is created");
        symlink(&root_dir, root_dir.join("loop")).expect("self symlink is created");

        let stats = scan_library_root(&library, &root)
            .await
            .expect("scan completes");
        assert_eq!(stats.files_seen, 1);
        assert_eq!(stats.files_scanned, 1);
        assert_eq!(stats.items_added, 1);
        assert!(
            stats.traversal_errors >= 2,
            "symlinked directories must be counted as traversal errors"
        );
        assert!(stats.errors >= 2);
        assert!(stats.prune_skipped);

        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "real");
        assert_eq!(items[0].path, canonical_string(&root_dir.join("real.mkv")));
    }

    fn ebml_size(length: usize) -> Vec<u8> {
        if length < 0x7F {
            vec![0x80 | u8::try_from(length).unwrap_or(0)]
        } else {
            vec![
                0x40 | u8::try_from((length >> 8) & 0x3F).unwrap_or(0),
                u8::try_from(length & 0xFF).unwrap_or(0),
            ]
        }
    }

    fn ebml(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend(ebml_size(payload.len()));
        out.extend_from_slice(payload);
        out
    }

    fn ebml_uint(id: &[u8], value: u64) -> Vec<u8> {
        let bytes = value.to_be_bytes();
        let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(7);
        ebml(id, &bytes[start..])
    }

    fn ebml_float(id: &[u8], value: f64) -> Vec<u8> {
        ebml(id, &value.to_be_bytes())
    }

    fn ebml_text(id: &[u8], value: &str) -> Vec<u8> {
        ebml(id, value.as_bytes())
    }

    fn chapter_atom(start_ns: u64, end_ns: u64, name: &str) -> Vec<u8> {
        let mut atom = Vec::new();
        atom.extend(ebml_uint(&[0x91], start_ns));
        atom.extend(ebml_uint(&[0x92], end_ns));
        let display = ebml_text(&[0x85], name);
        atom.extend(ebml(&[0x80], &display));
        ebml(&[0xB6], &atom)
    }

    /// 最小可解析 MKV：120 秒、H.264 视频流、AAC 音频流、ASS 字幕流与两个章节。
    fn valid_mkv_fixture() -> Vec<u8> {
        let mut info = Vec::new();
        info.extend(ebml_uint(&[0x2A, 0xD7, 0xB1], 1_000_000));
        info.extend(ebml_float(&[0x44, 0x89], 120_000.0));
        let info_element = ebml(&[0x15, 0x49, 0xA9, 0x66], &info);

        let mut video = Vec::new();
        video.extend(ebml_uint(&[0xD7], 1));
        video.extend(ebml_uint(&[0x83], 1));
        video.extend(ebml_text(&[0x86], "V_MPEG4/ISO/AVC"));
        let mut video_settings = Vec::new();
        video_settings.extend(ebml_uint(&[0xB0], 1920));
        video_settings.extend(ebml_uint(&[0xBA], 1080));
        video.extend(ebml(&[0xE0], &video_settings));
        let video_entry = ebml(&[0xAE], &video);

        let mut audio = Vec::new();
        audio.extend(ebml_uint(&[0xD7], 2));
        audio.extend(ebml_uint(&[0x83], 2));
        audio.extend(ebml_text(&[0x86], "A_AAC"));
        let mut audio_settings = Vec::new();
        audio_settings.extend(ebml_float(&[0xB5], 48_000.0));
        audio_settings.extend(ebml_uint(&[0x9F], 2));
        audio.extend(ebml(&[0xE1], &audio_settings));
        let audio_entry = ebml(&[0xAE], &audio);

        let mut subtitle = Vec::new();
        subtitle.extend(ebml_uint(&[0xD7], 3));
        subtitle.extend(ebml_uint(&[0x83], 17));
        subtitle.extend(ebml_text(&[0x86], "S_TEXT/ASS"));
        subtitle.extend(ebml_text(&[0x22, 0xB5, 0x9C], "eng"));
        subtitle.extend(ebml_uint(&[0x88], 1));
        let subtitle_entry = ebml(&[0xAE], &subtitle);

        let mut tracks = Vec::new();
        tracks.extend(video_entry);
        tracks.extend(audio_entry);
        tracks.extend(subtitle_entry);
        let tracks_element = ebml(&[0x16, 0x54, 0xAE, 0x6B], &tracks);

        let mut chapter_atoms = Vec::new();
        chapter_atoms.extend(chapter_atom(0, 60_000_000_000, "Opening"));
        chapter_atoms.extend(chapter_atom(110_000_000_000, 120_000_000_000, "Ending"));
        let chapters_element = ebml(
            &[0x10, 0x43, 0xA1, 0x29],
            &ebml(&[0x45, 0xB9], &chapter_atoms),
        );

        let mut segment = Vec::new();
        segment.extend(info_element);
        segment.extend(tracks_element);
        segment.extend(chapters_element);

        let mut out = Vec::new();
        out.extend(ebml(&[0x1A, 0x45, 0xDF, 0xA3], &[]));
        out.extend([
            0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ]);
        out.extend(segment);
        out.extend(ebml(&[0xEC], &[0u8; 64]));
        out
    }

    #[cfg(unix)]
    struct RestorePermissions(PathBuf);

    #[cfg(unix)]
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_or_invalid_strm_preserves_item_locked_markers_and_play_state() {
        use std::os::unix::fs::PermissionsExt as _;

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, database, library, root) = setup(
            "strm-preserve",
            LibraryRootKind::Movies,
            true,
            &["nas.local"],
        )
        .await;
        let root_dir = PathBuf::from(&root.path);
        write_file(&root_dir.join("ok.mkv"), b"not a real matroska file");
        let strm_path = root_dir.join("remote.strm");
        write_file(&strm_path, b"http://nas.local:8080/media/remote.mkv\n");
        let first = scan_library_root(&library, &root)
            .await
            .expect("first scan");
        assert_eq!(first.items_added, 2);
        let items = all_items(&library, &root).await;
        let strm = items
            .iter()
            .find(|item| item.is_strm)
            .expect("strm item indexed");
        let custom = Markers {
            intro_start_ms: Some(1_000),
            intro_end_ms: Some(2_000),
            credits_start_ms: Some(3_000),
        };
        let locked = library
            .update_markers(strm.id, &custom)
            .await
            .expect("lock markers")
            .expect("strm item exists");
        assert!(locked.markers_locked);
        let (play_states, user_id) = mark_first_item_played(&database, strm.id).await;

        // 1) 内容变为非法 URL：必须保留既有条目/锁定标记/播放状态；非法内容不应全局阻止清理。
        write_file(&strm_path, b"not a valid strm target\n");
        let invalid = scan_library_root(&library, &root)
            .await
            .expect("scan with invalid strm completes");
        assert!(invalid.errors >= 1);
        assert_eq!(
            invalid.file_errors, 0,
            "invalid .strm content is not a transient I/O error and must not block pruning"
        );
        assert!(!invalid.prune_skipped);
        assert_eq!(invalid.items_removed, 0);
        let after_invalid = all_items(&library, &root).await;
        assert_eq!(after_invalid.len(), 2);
        let preserved = after_invalid
            .iter()
            .find(|item| item.id == strm.id)
            .expect("strm item preserved");
        assert_eq!(preserved.markers, custom);
        assert!(preserved.markers_locked);
        let state = play_states
            .get(user_id, strm.id)
            .await
            .expect("get play state")
            .expect("play state preserved after invalid strm");
        assert!(state.played);

        // 2) 文件权限变为 000（瞬时 I/O 错误）：同样必须保留全部状态。
        std::fs::set_permissions(&strm_path, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let restore = RestorePermissions(strm_path.clone());
        if std::fs::File::open(&strm_path).is_err() {
            let unreadable = scan_library_root(&library, &root)
                .await
                .expect("scan with unreadable strm completes");
            assert!(unreadable.errors >= 1);
            assert!(unreadable.file_errors >= 1);
            assert!(unreadable.prune_skipped);
            assert_eq!(unreadable.items_removed, 0);
            let after_unreadable = all_items(&library, &root).await;
            assert_eq!(after_unreadable.len(), 2);
            let preserved = after_unreadable
                .iter()
                .find(|item| item.id == strm.id)
                .expect("strm item preserved after unreadable");
            assert_eq!(preserved.markers, custom);
            assert!(preserved.markers_locked);
            let state = play_states
                .get(user_id, strm.id)
                .await
                .expect("get play state")
                .expect("play state preserved after unreadable strm");
            assert!(state.played);
        }
        drop(restore);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_media_probe_preserves_metadata_and_mtime_then_recovers() {
        use std::os::unix::fs::PermissionsExt as _;

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("probe-preserve", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let movie_path = root_dir.join("Movie (2020).mkv");
        write_file(&movie_path, &valid_mkv_fixture());
        let first = scan_library_root(&library, &root)
            .await
            .expect("first scan");
        assert_eq!(first.errors, 0);
        let original = all_items(&library, &root)
            .await
            .into_iter()
            .next()
            .expect("movie indexed");
        assert!(original.duration_ticks.is_some(), "fixture parses duration");
        assert!(!original.media_streams.is_empty());
        assert!(!original.chapters.is_empty());
        let original_mtime = original.file_mtime;

        // touch：把 mtime 推到未来，强制扫描器重新探测该文件。
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(120);
        std::fs::File::options()
            .read(true)
            .open(&movie_path)
            .expect("open for set_modified")
            .set_modified(future)
            .expect("touch mtime");
        std::fs::set_permissions(&movie_path, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let restore = RestorePermissions(movie_path.clone());
        if std::fs::File::open(&movie_path).is_err() {
            let second = scan_library_root(&library, &root)
                .await
                .expect("scan with unreadable media completes");
            assert!(second.errors > 0);
            assert!(second.file_errors > 0);
            assert!(second.prune_skipped);
            assert_eq!(second.items_removed, 0);
            let after = all_items(&library, &root).await;
            assert_eq!(after.len(), 1);
            assert_eq!(after[0].id, original.id);
            assert_eq!(after[0].duration_ticks, original.duration_ticks);
            assert_eq!(after[0].media_streams, original.media_streams);
            assert_eq!(after[0].chapters, original.chapters);
            assert_eq!(
                after[0].file_mtime, original_mtime,
                "failed probe must not overwrite file_mtime"
            );
            assert_eq!(after[0].file_size, original.file_size);
        }
        drop(restore);

        let third = scan_library_root(&library, &root)
            .await
            .expect("scan after restoring permissions");
        assert_eq!(third.errors, 0);
        assert_eq!(third.file_errors, 0);
        let final_items = all_items(&library, &root).await;
        assert_eq!(final_items.len(), 1);
        assert_eq!(final_items[0].id, original.id);
        assert_eq!(final_items[0].duration_ticks, original.duration_ticks);
        assert_ne!(
            final_items[0].file_mtime, original_mtime,
            "successful rescan updates file_mtime"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_subdirectory_replacement_preserves_items_locked_markers_and_play_states() {
        use std::os::unix::fs::symlink;

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, database, library, root) =
            setup("symlink-subdir", LibraryRootKind::TvShows, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let show_dir = root_dir.join("Show");
        write_file(
            &show_dir.join("Show S01E01.mkv"),
            b"not a real matroska file",
        );
        let first = scan_library_root(&library, &root)
            .await
            .expect("first scan");
        assert_eq!(first.items_added, 3);
        let items = all_items(&library, &root).await;
        let episode = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Episode)
            .expect("episode indexed");
        let custom = Markers {
            intro_start_ms: Some(500),
            intro_end_ms: Some(900),
            credits_start_ms: None,
        };
        let locked = library
            .update_markers(episode.id, &custom)
            .await
            .expect("lock markers")
            .expect("episode exists");
        assert!(locked.markers_locked);
        let (play_states, user_id) = mark_first_item_played(&database, episode.id).await;

        // 将真实子目录移走并在原路径放一个指向它的 symlink：遍历必须计入错误并跳过清理。
        let outside = dir.path().join("outside-show");
        std::fs::rename(&show_dir, &outside).expect("move show dir");
        symlink(&outside, &show_dir).expect("symlink show dir");

        let second = scan_library_root(&library, &root)
            .await
            .expect("second scan completes");
        assert!(second.traversal_errors >= 1);
        assert_eq!(second.items_removed, 0);
        assert!(second.prune_skipped);
        let after = all_items(&library, &root).await;
        assert_eq!(after.len(), 3);
        let preserved = after
            .iter()
            .find(|item| item.id == episode.id)
            .expect("episode preserved");
        assert_eq!(preserved.markers, custom);
        assert!(preserved.markers_locked);
        let state = play_states
            .get(user_id, episode.id)
            .await
            .expect("get state")
            .expect("play state preserved");
        assert!(state.played);
    }

    #[cfg(unix)]
    #[test]
    fn revalidate_root_before_prune_detects_replaced_root_inode() {
        let base = temp_dir("revalidate-root");
        let root = base.path().join("root");
        std::fs::create_dir_all(&root).expect("root dir");
        let opened = crate::stream::open_root_dir(&root).expect("open root");
        let canonical = std::fs::canonicalize(&root).expect("canonical root");
        assert!(revalidate_root_before_prune(&root, &canonical, opened.identity).is_ok());

        let moved = base.path().join("moved");
        std::fs::rename(&root, &moved).expect("move original root");
        std::fs::create_dir_all(&root).expect("replacement root at same path");
        let new_canonical = std::fs::canonicalize(&root).expect("canonical new root");
        assert!(matches!(
            revalidate_root_before_prune(&root, &canonical, opened.identity),
            Err(EmbyError::Forbidden)
        ));
        assert!(
            matches!(
                revalidate_root_before_prune(&root, &new_canonical, opened.identity),
                Err(EmbyError::Forbidden)
            ),
            "even matching canonical path must be rejected when inode changed"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_root_with_trailing_separator_is_rejected() {
        use std::os::unix::fs::symlink;

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, _root) =
            setup("trailing-root", LibraryRootKind::Movies, false, &[]).await;
        let real_root = dir.path().join("real-root");
        std::fs::create_dir_all(&real_root).expect("real root");
        let link = dir.path().join("link-root");
        symlink(&real_root, &link).expect("root symlink");
        let root = library
            .create_root(&NewLibraryRoot {
                name: "Trailing Symlink Root".to_owned(),
                kind: LibraryRootKind::Movies,
                path: format!("{}/", link.display()),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root created");
        let result = scan_library_root(&library, &root).await;
        assert!(
            matches!(result, Err(EmbyError::Forbidden)),
            "trailing slash must not let O_NOFOLLOW follow a symlink root: {result:?}"
        );
    }

    async fn mark_first_item_played(
        database: &Database,
        item_id: i64,
    ) -> (omni_storage::PlayStateRepo, i64) {
        let users = omni_storage::UserRepo::new(
            database.pool().clone(),
            omni_storage::CredentialVault::generate().expect("vault"),
        );
        let user = users
            .create(&omni_storage::NewUser {
                name: "alice".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user");
        let play_states = omni_storage::PlayStateRepo::new(database.pool().clone());
        play_states
            .set_played(user.id, item_id, true)
            .await
            .expect("mark played");
        (play_states, user.id)
    }

    #[tokio::test]
    async fn empty_root_scan_skips_prune_and_preserves_items_and_play_states() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, database, library, root) =
            setup("empty-mount", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        write_file(
            &root_dir.join("Movie (2020).mkv"),
            b"not a real matroska file",
        );
        let first = scan_library_root(&library, &root)
            .await
            .expect("first scan");
        assert_eq!(first.items_added, 1);
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1);
        let (play_states, user_id) = mark_first_item_played(&database, items[0].id).await;

        // 模拟 NFS/SMB 挂载掉线：根目录仍在但变空。
        std::fs::remove_file(root_dir.join("Movie (2020).mkv")).expect("remove media");
        let second = scan_library_root(&library, &root)
            .await
            .expect("second scan");
        assert_eq!(second.files_seen, 0);
        assert_eq!(second.items_removed, 0);
        assert!(second.prune_skipped, "empty mount must skip pruning");

        let after = all_items(&library, &root).await;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, items[0].id);
        let state = play_states
            .get(user_id, items[0].id)
            .await
            .expect("get state")
            .expect("play state preserved");
        assert!(state.played);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_subdirectory_skips_prune_and_preserves_items_and_play_states() {
        use std::os::unix::fs::PermissionsExt as _;

        struct RestorePermissions(PathBuf);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, database, library, root) =
            setup("locked-subdir", LibraryRootKind::TvShows, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let show_dir = root_dir.join("Show");
        write_file(
            &show_dir.join("Show S01E01.mkv"),
            b"not a real matroska file",
        );
        let first = scan_library_root(&library, &root)
            .await
            .expect("first scan");
        assert_eq!(first.items_added, 3);
        let items = all_items(&library, &root).await;
        let episode = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Episode)
            .expect("episode indexed");
        let (play_states, user_id) = mark_first_item_played(&database, episode.id).await;

        std::fs::set_permissions(&show_dir, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let _restore = RestorePermissions(show_dir.clone());
        if std::fs::read_dir(&show_dir).is_ok() {
            // 以 root 身份运行时权限位被忽略，无法复现该场景。
            return;
        }
        let second = scan_library_root(&library, &root)
            .await
            .expect("second scan");
        assert!(
            second.traversal_errors >= 1,
            "read_dir failure must be tracked"
        );
        assert_eq!(second.items_removed, 0);
        assert!(second.prune_skipped, "traversal error must skip pruning");
        drop(_restore);

        let after = all_items(&library, &root).await;
        assert_eq!(after.len(), 3);
        let state = play_states
            .get(user_id, episode.id)
            .await
            .expect("get state")
            .expect("play state preserved");
        assert!(state.played);
    }

    #[tokio::test]
    async fn concurrent_scan_of_same_root_returns_scan_in_progress() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("scan-lock", LibraryRootKind::Movies, false, &[]).await;
        let lock = scan_root_lock(root.id);
        let guard = lock.try_lock().expect("lock is free");
        let result = scan_library_root(&library, &root).await;
        assert!(matches!(result, Err(EmbyError::ScanInProgress)));
        drop(guard);
        let stats = scan_library_root(&library, &root)
            .await
            .expect("scan succeeds after unlock");
        assert_eq!(stats.items_added, 0);
    }

    #[tokio::test]
    async fn root_named_like_season_never_synthesizes_series_outside_root() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let dir = temp_dir("season-root");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("test database initializes");
        let library = LibraryRepo::new(database.pool().clone());
        let root_dir = dir.path().join("Season 1");
        std::fs::create_dir_all(&root_dir).expect("root directory is created");
        let root = library
            .create_root(&NewLibraryRoot {
                name: "Season Root".to_owned(),
                kind: LibraryRootKind::TvShows,
                path: root_dir.to_string_lossy().into_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("library root is created");
        write_file(
            &root_dir.join("Show S01E01.mkv"),
            b"not a real matroska file",
        );
        let stats = scan_library_root(&library, &root).await.expect("scan");
        assert_eq!(stats.items_added, 3);
        let canonical_root = canonical_string(&root_dir);
        let escaped = Path::new(&canonical_root)
            .parent()
            .expect("root has a parent")
            .to_string_lossy()
            .into_owned();
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 3);
        for item in &items {
            assert!(
                item.path.starts_with(&canonical_root),
                "item escaped configured root: {}",
                item.path
            );
            assert_ne!(item.path, escaped);
        }
        let series = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Series)
            .expect("series");
        assert_eq!(series.path, canonical_root);
        let season = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Season)
            .expect("season");
        assert_eq!(season.path, format!("{canonical_root}/Season 1"));
        assert_eq!(season.parent_id, Some(series.id));
        let episode = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Episode)
            .expect("episode");
        assert_eq!(episode.parent_id, Some(season.id));
    }

    #[tokio::test]
    async fn unchanged_check_reprocesses_item_when_item_type_drifted() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("type-drift", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        write_file(
            &root_dir.join("Movie (2020).mkv"),
            b"not a real matroska file",
        );
        let first = scan_library_root(&library, &root)
            .await
            .expect("first scan");
        assert_eq!(first.items_added, 1);
        let items = all_items(&library, &root).await;
        let original = &items[0];
        let mut drifted = NewLibraryItem::new(
            root.id,
            LibraryItemType::Episode,
            original.title.clone(),
            original.path.clone(),
        );
        drifted.file_size = original.file_size;
        drifted.file_mtime = original.file_mtime;
        drifted.duration_ticks = original.duration_ticks;
        drifted.media_streams = original.media_streams.clone();
        drifted.chapters = original.chapters.clone();
        drifted.markers = original.markers;
        let replaced = library.upsert_item(&drifted).await.expect("drift upsert");
        assert_eq!(replaced.id, original.id);
        assert_eq!(replaced.item_type, LibraryItemType::Episode);

        let second = scan_library_root(&library, &root)
            .await
            .expect("second scan");
        assert_eq!(second.skipped_unchanged, 0);
        assert_eq!(second.files_scanned, 1);
        let after = all_items(&library, &root).await;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, original.id);
        assert_eq!(after[0].item_type, LibraryItemType::Movie);
    }

    // ---- 有声书（Audiobooks）扫描 -------------------------------------------

    fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 8).expect("box fits u32");
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    fn mp4_language(code: &str) -> u16 {
        let mut value = 0u16;
        for byte in &code.as_bytes()[..3] {
            value = (value << 5) | u16::from(byte - 0x60);
        }
        value
    }

    /// `ilst` 文本 item：`©nam` / `©ART` / `aART` / `©alb` / `©gen` / `©day` 等。
    fn mp4_text_atom(fourcc: &[u8; 4], value: &str) -> Vec<u8> {
        let mut payload = vec![0, 0, 0, 1, 0, 0, 0, 0];
        payload.extend_from_slice(value.as_bytes());
        mp4_box(fourcc, &mp4_box(b"data", &payload))
    }

    /// `trkn` / `disk` 数值 item（`number` 为 track/disc，`total` 为总数）。
    fn mp4_number_atom(fourcc: &[u8; 4], number: u16, total: u16) -> Vec<u8> {
        let mut payload = vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        payload.extend_from_slice(&number.to_be_bytes());
        payload.extend_from_slice(&total.to_be_bytes());
        mp4_box(fourcc, &mp4_box(b"data", &payload))
    }

    /// 合成最小可探测/可读标签的 M4B：`ftyp + moov(mvhd + trak(音频 mp4a) + udta(chpl +
    /// 可选 meta/ilst))`。`duration_secs` 为总时长（秒）；`chapters` 为
    /// `(start_ticks, title)`（ticks 为 100ns，末章结束时间由 probe 补全）。
    fn audiobook_m4b_fixture(
        duration_secs: u32,
        chapters: &[(u64, &str)],
        tag_atoms: &[Vec<u8>],
    ) -> Vec<u8> {
        let duration_units = duration_secs.saturating_mul(1_000);

        let mut mvhd = vec![0u8; 4];
        mvhd.extend_from_slice(&0u32.to_be_bytes());
        mvhd.extend_from_slice(&0u32.to_be_bytes());
        mvhd.extend_from_slice(&1_000u32.to_be_bytes());
        mvhd.extend_from_slice(&duration_units.to_be_bytes());

        let mut mdhd = vec![0u8; 4];
        mdhd.extend_from_slice(&0u32.to_be_bytes());
        mdhd.extend_from_slice(&0u32.to_be_bytes());
        mdhd.extend_from_slice(&1_000u32.to_be_bytes());
        mdhd.extend_from_slice(&duration_units.to_be_bytes());
        mdhd.extend_from_slice(&mp4_language("eng").to_be_bytes());
        mdhd.extend_from_slice(&0u16.to_be_bytes());

        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(b"soun");
        hdlr.extend_from_slice(&[0u8; 12]);

        let mut mp4a = vec![0u8; 16];
        mp4a.extend_from_slice(&2u16.to_be_bytes());
        mp4a.extend_from_slice(&16u16.to_be_bytes());
        mp4a.extend_from_slice(&0u16.to_be_bytes());
        mp4a.extend_from_slice(&0u16.to_be_bytes());
        mp4a.extend_from_slice(&(48_000u32 << 16).to_be_bytes());
        let mut stsd = vec![0u8; 4];
        stsd.extend_from_slice(&1u32.to_be_bytes());
        stsd.extend_from_slice(&mp4_box(b"mp4a", &mp4a));

        let stbl = mp4_box(b"stbl", &mp4_box(b"stsd", &stsd));
        let minf = mp4_box(b"minf", &stbl);
        let mut mdia = mp4_box(b"mdhd", &mdhd);
        mdia.extend(mp4_box(b"hdlr", &hdlr));
        mdia.extend(minf);
        let trak = mp4_box(b"trak", &mp4_box(b"mdia", &mdia));

        let mut chpl = vec![0u8; 4];
        chpl.push(u8::try_from(chapters.len()).expect("chapter count fits u8"));
        for (start, title) in chapters {
            chpl.extend_from_slice(&start.to_be_bytes());
            let title_bytes = title.as_bytes();
            chpl.push(u8::try_from(title_bytes.len()).expect("chapter title fits u8"));
            chpl.extend_from_slice(title_bytes);
        }
        let mut udta = mp4_box(b"chpl", &chpl);
        if !tag_atoms.is_empty() {
            let mut ilst = Vec::new();
            for atom in tag_atoms {
                ilst.extend_from_slice(atom);
            }
            let mut meta = vec![0u8; 4];
            meta.extend_from_slice(&mp4_box(b"ilst", &ilst));
            udta.extend(mp4_box(b"meta", &meta));
        }

        let mut moov = mp4_box(b"mvhd", &mvhd);
        moov.extend(trak);
        moov.extend(mp4_box(b"udta", &udta));

        let mut bytes = mp4_box(b"ftyp", b"M4B \0\0\0\0isommp42");
        bytes.extend(mp4_box(b"moov", &moov));
        bytes
    }

    fn scanned_file(path: &str) -> ScannedFile {
        ScannedFile {
            path: PathBuf::from(path),
            path_string: path.to_owned(),
            size: 1,
            mtime: 1,
            container: "m4b".to_owned(),
            is_strm: false,
            source_dev: None,
            source_ino: None,
        }
    }

    #[test]
    fn audiobook_units_group_multi_file_directories_and_keep_root_files_single() {
        let root = Path::new("/library");
        let files = vec![
            scanned_file("/library/root-a.m4b"),
            scanned_file("/library/root-b.m4b"),
            scanned_file("/library/Author/Book/solo.m4b"),
            scanned_file("/library/Author/Series/01.m4b"),
            scanned_file("/library/Author/Series/02.m4b"),
            scanned_file("/library/Author/Series/disc2/03.m4b"),
            scanned_file("/library/Author/Series/disc2/04.m4b"),
            scanned_file("/library/Author/Other/01.m4b"),
            scanned_file("/library/Author/Other/02.m4b"),
        ];
        let units = plan_audiobook_units(root, files);
        let mut folders: Vec<(String, Vec<String>)> = Vec::new();
        let mut singles: Vec<String> = Vec::new();
        for unit in units {
            match unit {
                AudiobookUnit::Single(file) => singles.push(file.path_string),
                AudiobookUnit::Folder {
                    directory_path,
                    tracks,
                    ..
                } => folders.push((
                    directory_path,
                    tracks.into_iter().map(|track| track.path_string).collect(),
                )),
            }
        }
        folders.sort();
        assert_eq!(
            folders,
            vec![
                (
                    "/library/Author/Other".to_owned(),
                    vec![
                        "/library/Author/Other/01.m4b".to_owned(),
                        "/library/Author/Other/02.m4b".to_owned(),
                    ],
                ),
                (
                    "/library/Author/Series".to_owned(),
                    vec![
                        "/library/Author/Series/01.m4b".to_owned(),
                        "/library/Author/Series/02.m4b".to_owned(),
                        "/library/Author/Series/disc2/03.m4b".to_owned(),
                        "/library/Author/Series/disc2/04.m4b".to_owned(),
                    ],
                ),
            ],
            "a directory with >=2 direct audio files owns its whole subtree (disc subdirs included)"
        );
        assert_eq!(
            singles,
            vec![
                "/library/root-a.m4b".to_owned(),
                "/library/root-b.m4b".to_owned(),
                "/library/Author/Book/solo.m4b".to_owned(),
            ],
            "root-level files and directories with exactly one audio file stay single-file books"
        );
    }

    #[tokio::test]
    async fn audiobooks_scan_single_m4b_uses_probe_chapters_and_duration() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("audiobook-single", LibraryRootKind::Audiobooks, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let book_dir = root_dir.join("Author");
        let book_path = book_dir.join("solo.m4b");
        let fixture = audiobook_m4b_fixture(60, &[(0, "Intro"), (500_000_000, "Credits")], &[]);
        write_file(&book_path, &fixture);
        write_file(
            &book_dir.join("solo.nfo"),
            br#"<movie><title>Ignored NFO title</title><year>1999</year><plot>A lone audiobook.</plot></movie>"#,
        );
        write_file(&book_dir.join("cover.jpg"), &[0xFF, 0xD8, 0xFF, 0xE0]);
        // `.strm` 在有声书库中必须完全忽略（有声书根目录不允许启用 strm，目录里的 .strm 候选也绝不入库）。
        write_file(
            &root_dir.join("remote.strm"),
            b"http://nas.local:8080/remote.m4b\n",
        );

        let first = scan_library_root(&library, &root)
            .await
            .expect("audiobook scan succeeds");
        assert_eq!(first.files_seen, 1);
        assert_eq!(first.files_scanned, 1);
        assert_eq!(first.skipped_unchanged, 0);
        assert_eq!(first.items_added, 1);
        assert_eq!(first.items_updated, 0);
        assert_eq!(first.items_removed, 0);
        assert_eq!(first.errors, 0);
        assert_eq!(first.file_errors, 0);
        assert!(!first.truncated);

        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1);
        let book = &items[0];
        assert_eq!(book.item_type, LibraryItemType::Audiobook);
        assert_eq!(book.path, canonical_string(&book_path));
        assert_eq!(book.parent_id, None);
        assert_eq!(book.title, "solo");
        assert_eq!(book.sort_title, "solo");
        assert_eq!(book.container.as_deref(), Some("m4b"));
        assert!(!book.is_strm);
        assert_eq!(
            book.file_size,
            Some(i64::try_from(fixture.len()).expect("fixture size fits i64"))
        );
        assert!(book.file_mtime.is_some());
        assert_eq!(book.duration_ticks, Some(600_000_000));
        assert_eq!(book.season_number, None);
        assert_eq!(book.episode_number, None);
        assert_eq!(book.overview.as_deref(), Some("A lone audiobook."));
        assert_eq!(
            book.year, None,
            "single-file year comes from tags; the sibling NFO only contributes the plot"
        );
        assert_eq!(book.narrator, None);
        assert_eq!(
            book.chapters,
            vec![
                Chapter {
                    start_ticks: 0,
                    end_ticks: Some(500_000_000),
                    title: "Intro".to_owned(),
                },
                Chapter {
                    start_ticks: 500_000_000,
                    end_ticks: Some(600_000_000),
                    title: "Credits".to_owned(),
                },
            ]
        );
        assert_eq!(
            book.markers,
            Markers {
                intro_start_ms: Some(0),
                intro_end_ms: Some(50_000),
                credits_start_ms: Some(50_000),
            }
        );
        assert_eq!(book.media_streams.len(), 1);
        assert_eq!(book.media_streams[0].stream_type, MediaStreamType::Audio);
        assert_eq!(book.media_streams[0].codec, "aac");
        assert_eq!(book.media_streams[0].channels, Some(2));
        assert_eq!(book.media_streams[0].sample_rate, Some(48_000));
        let expected_cover = format!("{}/cover.jpg", canonical_string(&book_dir));
        assert_eq!(book.poster_path.as_deref(), Some(expected_cover.as_str()));
        assert_eq!(book.etag.as_ref().map(String::len), Some(32));

        let second = scan_library_root(&library, &root)
            .await
            .expect("audiobook rescan succeeds");
        assert_eq!(second.files_seen, 1);
        assert_eq!(second.files_scanned, 0);
        assert_eq!(second.skipped_unchanged, 1);
        assert_eq!(second.items_added, 0);
        assert_eq!(second.items_updated, 0);
        assert_eq!(second.items_removed, 0);
        assert_eq!(second.errors, 0);
        let after = all_items(&library, &root).await;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, book.id);
    }

    #[tokio::test]
    async fn audiobooks_scan_multi_file_folder_creates_parent_and_ordered_children() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("audiobook-folder", LibraryRootKind::Audiobooks, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let book_dir = root_dir.join("My Book");
        let track_one = book_dir.join("01.m4b");
        let track_two = book_dir.join("02.m4b");
        let track_three = book_dir.join("03.m4b");
        let one_bytes = audiobook_m4b_fixture(60, &[(0, "Intro"), (300_000_000, "Middle")], &[]);
        let two_bytes = audiobook_m4b_fixture(40, &[], &[]);
        let three_bytes = audiobook_m4b_fixture(20, &[(0, "Ending")], &[]);
        write_file(&track_one, &one_bytes);
        write_file(&track_two, &two_bytes);
        write_file(&track_three, &three_bytes);
        write_file(&book_dir.join("cover.jpg"), &[0xFF, 0xD8, 0xFF, 0xE0]);
        // 根目录另有单文件书，保证删除整目录后 seen 非空、清理能发生。
        let standalone = root_dir.join("standalone.m4b");
        write_file(&standalone, &audiobook_m4b_fixture(10, &[], &[]));

        let first = scan_library_root(&library, &root)
            .await
            .expect("audiobook folder scan succeeds");
        assert_eq!(first.files_seen, 4);
        assert_eq!(first.files_scanned, 4);
        assert_eq!(first.items_added, 5, "parent + 3 tracks + standalone book");
        assert_eq!(first.items_updated, 0);
        assert_eq!(first.items_removed, 0);
        assert_eq!(first.errors, 0);

        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 5);
        let canonical_book_dir = canonical_string(&book_dir);
        let parent = items
            .iter()
            .find(|item| {
                item.item_type == LibraryItemType::Audiobook && item.path == canonical_book_dir
            })
            .expect("folder book parent exists");
        assert_eq!(parent.title, "My Book");
        assert_eq!(parent.sort_title, "my book");
        assert_eq!(parent.container, None);
        assert_eq!(parent.file_size, None);
        assert_eq!(parent.file_mtime, None);
        assert_eq!(parent.parent_id, None);
        assert_eq!(parent.season_number, None);
        assert_eq!(parent.episode_number, None);
        assert!(parent.media_streams.is_empty());
        assert_eq!(parent.duration_ticks, Some(1_200_000_000));
        assert_eq!(
            parent.chapters,
            vec![
                Chapter {
                    start_ticks: 0,
                    end_ticks: Some(300_000_000),
                    title: "Intro".to_owned(),
                },
                Chapter {
                    start_ticks: 300_000_000,
                    end_ticks: Some(600_000_000),
                    title: "Middle".to_owned(),
                },
                Chapter {
                    start_ticks: 600_000_000,
                    end_ticks: Some(1_000_000_000),
                    title: "02".to_owned(),
                },
                Chapter {
                    start_ticks: 1_000_000_000,
                    end_ticks: Some(1_200_000_000),
                    title: "Ending".to_owned(),
                },
            ],
            "embedded chapters are offset by cumulative durations; tracks without chapters get one fallback chapter"
        );
        assert_eq!(
            parent.markers,
            Markers {
                intro_start_ms: Some(0),
                intro_end_ms: Some(30_000),
                credits_start_ms: Some(100_000),
            }
        );
        let expected_cover = format!("{canonical_book_dir}/cover.jpg");
        assert_eq!(parent.poster_path.as_deref(), Some(expected_cover.as_str()));
        assert_eq!(parent.etag.as_ref().map(String::len), Some(32));

        let children: Vec<&LibraryItem> = items
            .iter()
            .filter(|item| item.item_type == LibraryItemType::Audio)
            .collect();
        assert_eq!(children.len(), 3);
        let child_one = children
            .iter()
            .find(|item| item.path == canonical_string(&track_one))
            .expect("track 01 exists");
        assert_eq!(child_one.parent_id, Some(parent.id));
        assert_eq!(child_one.title, "01");
        assert_eq!(child_one.container.as_deref(), Some("m4b"));
        assert_eq!(
            child_one.file_size,
            Some(i64::try_from(one_bytes.len()).expect("len fits i64"))
        );
        assert!(child_one.file_mtime.is_some());
        assert_eq!(child_one.duration_ticks, Some(600_000_000));
        assert_eq!(child_one.season_number, Some(1));
        assert_eq!(child_one.episode_number, Some(1));
        assert_eq!(child_one.chapters.len(), 2);
        assert_eq!(child_one.chapters[0].start_ticks, 0);
        assert_eq!(
            child_one.chapters[1].start_ticks, 300_000_000,
            "child chapters stay track-local"
        );
        assert_eq!(child_one.markers.intro_start_ms, Some(0));
        assert_eq!(
            child_one.poster_path.as_deref(),
            Some(expected_cover.as_str())
        );
        assert_eq!(child_one.etag.as_ref().map(String::len), Some(32));
        assert_eq!(child_one.media_streams.len(), 1);

        let child_two = children
            .iter()
            .find(|item| item.path == canonical_string(&track_two))
            .expect("track 02 exists");
        assert_eq!(child_two.parent_id, Some(parent.id));
        assert_eq!(child_two.title, "02");
        assert_eq!(child_two.duration_ticks, Some(400_000_000));
        assert_eq!(child_two.season_number, Some(1));
        assert_eq!(child_two.episode_number, Some(2));
        assert!(child_two.chapters.is_empty());
        assert_eq!(child_two.markers, Markers::default());

        let child_three = children
            .iter()
            .find(|item| item.path == canonical_string(&track_three))
            .expect("track 03 exists");
        assert_eq!(child_three.parent_id, Some(parent.id));
        assert_eq!(child_three.episode_number, Some(3));
        assert_eq!(child_three.duration_ticks, Some(200_000_000));
        assert_eq!(child_three.chapters.len(), 1);
        assert_eq!(child_three.chapters[0].start_ticks, 0);
        assert_eq!(
            child_three.markers.credits_start_ms,
            Some(0),
            "local track markers come from local chapters"
        );

        let ids_before: Vec<(String, i64)> = items
            .iter()
            .map(|item| (item.path.clone(), item.id))
            .collect();

        // 重扫：全部未变化，id 不变且无重复条目。
        let second = scan_library_root(&library, &root)
            .await
            .expect("audiobook folder rescan succeeds");
        assert_eq!(second.files_seen, 4);
        assert_eq!(second.files_scanned, 0);
        assert_eq!(second.skipped_unchanged, 4);
        assert_eq!(second.items_added, 0);
        assert_eq!(second.items_updated, 0);
        assert_eq!(second.items_removed, 0);
        assert_eq!(second.errors, 0);
        let after_rescan = all_items(&library, &root).await;
        assert_eq!(after_rescan.len(), 5);
        let ids_after: Vec<(String, i64)> = after_rescan
            .iter()
            .map(|item| (item.path.clone(), item.id))
            .collect();
        assert_eq!(
            ids_after, ids_before,
            "rescan preserves ids and creates no duplicates"
        );

        // 删除一首曲目：目录仍含 2 个音频文件 → 仍是目录书；父条目章节重算，被删曲目行清理。
        std::fs::remove_file(&track_three).expect("track 03 is removed");
        let third = scan_library_root(&library, &root)
            .await
            .expect("scan after removing one track succeeds");
        assert_eq!(third.files_seen, 3);
        assert_eq!(third.files_scanned, 2);
        assert_eq!(third.skipped_unchanged, 1);
        assert_eq!(third.items_added, 0);
        assert_eq!(third.items_updated, 1, "only the parent changes");
        assert_eq!(third.items_removed, 1, "the removed track row is pruned");
        assert_eq!(third.errors, 0);
        let after_removal = all_items(&library, &root).await;
        assert_eq!(after_removal.len(), 4);
        let parent_after = after_removal
            .iter()
            .find(|item| item.path == canonical_book_dir)
            .expect("parent preserved");
        assert_eq!(parent_after.id, parent.id);
        assert_eq!(parent_after.duration_ticks, Some(1_000_000_000));
        assert_eq!(parent_after.chapters.len(), 3);
        assert_eq!(parent_after.chapters[2].start_ticks, 600_000_000);
        assert_eq!(parent_after.chapters[2].end_ticks, Some(1_000_000_000));
        assert_eq!(parent_after.markers.credits_start_ms, None);
        assert_ne!(parent_after.etag, parent.etag);

        // 删除整个目录：父条目与全部曲目行一起清理（根目录仍有 standalone 书 → seen 非空）。
        std::fs::remove_dir_all(&book_dir).expect("book directory is removed");
        let fourth = scan_library_root(&library, &root)
            .await
            .expect("scan after removing the folder succeeds");
        assert_eq!(fourth.files_seen, 1);
        assert_eq!(fourth.skipped_unchanged, 1);
        assert_eq!(fourth.items_removed, 3);
        assert_eq!(fourth.errors, 0);
        let after_folder_removal = all_items(&library, &root).await;
        assert_eq!(after_folder_removal.len(), 1);
        assert_eq!(
            after_folder_removal[0].item_type,
            LibraryItemType::Audiobook
        );
        assert_eq!(after_folder_removal[0].path, canonical_string(&standalone));

        // 空挂载保护：最后一个文件被删除（seen 为空但仍有旧条目）时不清理。
        std::fs::remove_file(&standalone).expect("standalone book is removed");
        let fifth = scan_library_root(&library, &root)
            .await
            .expect("empty audiobook root scan succeeds");
        assert_eq!(fifth.files_seen, 0);
        assert_eq_empty_mount(&fifth);
        assert_eq!(all_items(&library, &root).await.len(), 1);
    }

    fn assert_eq_empty_mount(stats: &ScanStats) {
        assert!(stats.prune_skipped, "empty mount must skip pruning");
        assert_eq!(stats.items_removed, 0);
    }

    #[tokio::test]
    async fn audiobooks_scan_prefers_disc_track_tags_for_ordering_and_metadata() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("audiobook-tags", LibraryRootKind::Audiobooks, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let book_dir = root_dir.join("Folder Name");
        let first_bytes = audiobook_m4b_fixture(
            20,
            &[],
            &[
                mp4_text_atom(b"\xa9nam", "Chapter One"),
                mp4_text_atom(b"\xa9ART", "Author Name"),
                mp4_text_atom(b"aART", "Author Name"),
                mp4_text_atom(b"\xa9alb", "Tagged Book"),
                mp4_text_atom(b"\xa9gen", "Fantasy"),
                mp4_text_atom(b"\xa9day", "2020"),
                mp4_number_atom(b"trkn", 1, 2),
                mp4_number_atom(b"disk", 1, 1),
            ],
        );
        let second_bytes = audiobook_m4b_fixture(
            30,
            &[],
            &[
                mp4_text_atom(b"\xa9nam", "Chapter Two"),
                mp4_text_atom(b"\xa9ART", "Author Name"),
                mp4_text_atom(b"\xa9alb", "Tagged Book"),
                mp4_text_atom(b"\xa9gen", "Fantasy"),
                mp4_text_atom(b"\xa9day", "2020"),
                mp4_number_atom(b"trkn", 2, 2),
                mp4_number_atom(b"disk", 1, 1),
            ],
        );
        // 文件名顺序与 track 标签相反：b.m4b 是第 1 章、a.m4b 是第 2 章。
        write_file(&book_dir.join("b.m4b"), &first_bytes);
        write_file(&book_dir.join("a.m4b"), &second_bytes);
        write_file(
            &book_dir.join("folder.nfo"),
            br#"<movie><plot>Tagged plot.</plot></movie>"#,
        );

        let stats = scan_library_root(&library, &root)
            .await
            .expect("tagged audiobook scan succeeds");
        assert_eq!(stats.files_seen, 2);
        assert_eq!(stats.items_added, 3);
        assert_eq!(stats.errors, 0);

        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 3);
        let parent = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Audiobook)
            .expect("folder book parent exists");
        assert_eq!(parent.path, canonical_string(&book_dir));
        assert_eq!(
            parent.title, "Tagged Book",
            "tag album beats the folder name"
        );
        assert_eq!(parent.year, Some(2020));
        assert_eq!(parent.artist.as_deref(), Some("Author Name"));
        assert_eq!(parent.album_artist.as_deref(), Some("Author Name"));
        assert_eq!(parent.genre.as_deref(), Some("Fantasy"));
        assert_eq!(parent.overview.as_deref(), Some("Tagged plot."));
        assert_eq!(parent.narrator, None);
        assert_eq!(parent.duration_ticks, Some(500_000_000));
        assert_eq!(
            parent.chapters,
            vec![
                Chapter {
                    start_ticks: 0,
                    end_ticks: Some(200_000_000),
                    title: "Chapter One".to_owned(),
                },
                Chapter {
                    start_ticks: 200_000_000,
                    end_ticks: Some(500_000_000),
                    title: "Chapter Two".to_owned(),
                },
            ],
            "tracks are ordered by disc/track tags (b.m4b first), not by filename"
        );

        let child_one = items
            .iter()
            .find(|item| item.path == canonical_string(&book_dir.join("b.m4b")))
            .expect("b.m4b is indexed");
        assert_eq!(child_one.item_type, LibraryItemType::Audio);
        assert_eq!(child_one.parent_id, Some(parent.id));
        assert_eq!(child_one.title, "Chapter One");
        assert_eq!(child_one.season_number, Some(1));
        assert_eq!(child_one.episode_number, Some(1));
        assert_eq!(child_one.year, Some(2020));
        assert_eq!(child_one.artist.as_deref(), Some("Author Name"));
        assert_eq!(child_one.album_artist.as_deref(), Some("Author Name"));
        assert_eq!(child_one.genre.as_deref(), Some("Fantasy"));

        let child_two = items
            .iter()
            .find(|item| item.path == canonical_string(&book_dir.join("a.m4b")))
            .expect("a.m4b is indexed");
        assert_eq!(child_two.title, "Chapter Two");
        assert_eq!(child_two.season_number, Some(1));
        assert_eq!(child_two.episode_number, Some(2));

        let second = scan_library_root(&library, &root)
            .await
            .expect("tagged audiobook rescan succeeds");
        assert_eq!(second.files_scanned, 0);
        assert_eq!(second.skipped_unchanged, 2);
        assert_eq!(second.items_updated, 0);
    }

    #[tokio::test]
    async fn audiobooks_mixed_tagged_and_untagged_tracks_keep_child_order_aligned_with_chapters() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("audiobook-mixed", LibraryRootKind::Audiobooks, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let book_dir = root_dir.join("Mixed Book");
        write_file(
            &book_dir.join("a.m4b"),
            &audiobook_m4b_fixture(10, &[], &[]),
        );
        write_file(
            &book_dir.join("b.m4b"),
            &audiobook_m4b_fixture(10, &[], &[]),
        );
        write_file(
            &book_dir.join("c.m4b"),
            &audiobook_m4b_fixture(
                20,
                &[],
                &[
                    mp4_text_atom(b"\xa9nam", "Tagged Five"),
                    mp4_number_atom(b"trkn", 5, 7),
                    mp4_number_atom(b"disk", 1, 1),
                ],
            ),
        );

        let stats = scan_library_root(&library, &root)
            .await
            .expect("mixed-tag audiobook scan succeeds");
        assert_eq!(stats.items_added, 4);
        assert_eq!(stats.errors, 0);

        let items = all_items(&library, &root).await;
        let parent = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Audiobook)
            .expect("folder book parent exists");
        assert_eq!(parent.path, canonical_string(&book_dir));
        // 排序键 (disc, track 或 MAX, path)：已打标 track=5 的 c.m4b 在前，未打标的 a/b 按文件名在后。
        let chapter_titles: Vec<&str> = parent
            .chapters
            .iter()
            .map(|chapter| chapter.title.as_str())
            .collect();
        assert_eq!(chapter_titles, vec!["Tagged Five", "a", "b"]);
        assert_eq!(parent.chapters[0].start_ticks, 0);
        assert_eq!(parent.chapters[0].end_ticks, Some(200_000_000));
        assert_eq!(parent.chapters[1].start_ticks, 200_000_000);
        assert_eq!(parent.chapters[2].start_ticks, 300_000_000);
        assert_eq!(parent.duration_ticks, Some(400_000_000));

        // 模拟 ABS load_children 的排序：(season_number, episode_number, id)。
        let mut children: Vec<&LibraryItem> = items
            .iter()
            .filter(|item| item.item_type == LibraryItemType::Audio)
            .collect();
        assert_eq!(children.len(), 3);
        children.sort_by_key(|child| {
            (
                child.season_number.unwrap_or(0),
                child.episode_number.unwrap_or(0),
                child.id,
            )
        });
        let child_titles: Vec<&str> = children.iter().map(|child| child.title.as_str()).collect();
        assert_eq!(
            child_titles, chapter_titles,
            "ABS child order must equal parent chapter synthesis order"
        );
        let episodes: Vec<Option<i64>> =
            children.iter().map(|child| child.episode_number).collect();
        assert_eq!(
            episodes,
            vec![Some(1), Some(2), Some(3)],
            "episode numbers are unique sequential 1..=N in sorted order, not tag-derived"
        );
        assert!(
            children.iter().all(|child| child.season_number == Some(1)),
            "untagged tracks fall back to season 1"
        );
        assert_eq!(children[0].path, canonical_string(&book_dir.join("c.m4b")));
        assert_eq!(children[1].path, canonical_string(&book_dir.join("a.m4b")));
        assert_eq!(children[1].title, "a");
        assert_eq!(children[2].path, canonical_string(&book_dir.join("b.m4b")));
        assert_eq!(children[2].title, "b");
    }

    #[tokio::test]
    async fn audiobooks_folder_nfo_supplies_title_year_and_overview() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) =
            setup("audiobook-nfo", LibraryRootKind::Audiobooks, false, &[]).await;
        let root_dir = PathBuf::from(&root.path);
        let book_dir = root_dir.join("Nfo Folder");
        write_file(
            &book_dir.join("01.m4b"),
            &audiobook_m4b_fixture(10, &[], &[]),
        );
        write_file(
            &book_dir.join("02.m4b"),
            &audiobook_m4b_fixture(10, &[], &[]),
        );
        write_file(
            &book_dir.join("folder.nfo"),
            br#"<movie><title>NFO Title</title><year>1998</year><plot>NFO plot.</plot></movie>"#,
        );

        let stats = scan_library_root(&library, &root)
            .await
            .expect("audiobook NFO scan succeeds");
        assert_eq!(stats.items_added, 3);
        assert_eq!(stats.errors, 0);
        let items = all_items(&library, &root).await;
        let parent = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Audiobook)
            .expect("folder book parent exists");
        assert_eq!(parent.title, "NFO Title");
        assert_eq!(parent.sort_title, "nfo title");
        assert_eq!(parent.year, Some(1998));
        assert_eq!(parent.overview.as_deref(), Some("NFO plot."));
        assert_eq!(parent.narrator, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn audiobook_symlinked_files_and_directories_are_skipped() {
        use std::os::unix::fs::symlink;

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) = setup(
            "audiobook-symlinks",
            LibraryRootKind::Audiobooks,
            false,
            &[],
        )
        .await;
        let root_dir = PathBuf::from(&root.path);
        let outside_dir = dir.path().join("outside");
        write_file(
            &outside_dir.join("secret.m4b"),
            &audiobook_m4b_fixture(10, &[], &[]),
        );
        write_file(
            &root_dir.join("real.m4b"),
            &audiobook_m4b_fixture(10, &[], &[]),
        );
        symlink(outside_dir.join("secret.m4b"), root_dir.join("linked.m4b"))
            .expect("file symlink is created");
        symlink(&outside_dir, root_dir.join("linked-dir")).expect("dir symlink is created");

        let stats = scan_library_root(&library, &root)
            .await
            .expect("audiobook scan completes");
        assert_eq!(stats.files_seen, 1);
        assert_eq!(stats.files_scanned, 1);
        assert_eq!(stats.items_added, 1);
        assert!(
            stats.traversal_errors >= 1,
            "symlinked directories must be counted as traversal errors"
        );
        assert!(stats.prune_skipped);
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].path, canonical_string(&root_dir.join("real.m4b")));
        assert_eq!(items[0].title, "real");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn audiobook_symlink_root_is_rejected() {
        use std::os::unix::fs::symlink;
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, _root) = setup(
            "audiobook-root-link",
            LibraryRootKind::Audiobooks,
            false,
            &[],
        )
        .await;
        let real_root = dir.path().join("real-root");
        std::fs::create_dir_all(&real_root).expect("real root");
        let link = dir.path().join("link-root");
        symlink(&real_root, &link).expect("root symlink");
        let root = library
            .create_root(&NewLibraryRoot {
                name: "Symlinked Audiobook Root".to_owned(),
                kind: LibraryRootKind::Audiobooks,
                path: format!("{}/", link.display()),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root created");
        let result = scan_library_root(&library, &root).await;
        assert!(
            matches!(result, Err(EmbyError::Forbidden)),
            "trailing slash must not let O_NOFOLLOW follow a symlink root: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_audiobook_preserves_item_and_blocks_pruning() {
        use std::os::unix::fs::PermissionsExt as _;

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) = setup(
            "audiobook-unreadable",
            LibraryRootKind::Audiobooks,
            false,
            &[],
        )
        .await;
        let root_dir = PathBuf::from(&root.path);
        let book_path = root_dir.join("book.m4b");
        write_file(&book_path, &audiobook_m4b_fixture(30, &[(0, "Intro")], &[]));
        let first = scan_library_root(&library, &root)
            .await
            .expect("first audiobook scan");
        assert_eq!(first.errors, 0);
        assert_eq!(first.items_added, 1);
        let original = all_items(&library, &root)
            .await
            .into_iter()
            .next()
            .expect("audiobook indexed");
        assert!(original.duration_ticks.is_some());
        assert!(!original.chapters.is_empty());

        // touch：把 mtime 推到未来强制重新解析，再把文件权限改为 000（瞬时 I/O 错误）。
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(120);
        std::fs::File::options()
            .read(true)
            .open(&book_path)
            .expect("open for set_modified")
            .set_modified(future)
            .expect("touch mtime");
        std::fs::set_permissions(&book_path, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let restore = RestorePermissions(book_path.clone());
        if std::fs::File::open(&book_path).is_err() {
            let second = scan_library_root(&library, &root)
                .await
                .expect("scan with unreadable audiobook completes");
            assert!(second.errors >= 1);
            assert!(second.file_errors >= 1);
            assert!(second.prune_skipped);
            assert_eq!(second.items_removed, 0);
            assert_eq!(second.items_updated, 0);
            let after = all_items(&library, &root).await;
            assert_eq!(after.len(), 1);
            assert_eq!(after[0].id, original.id);
            assert_eq!(after[0].duration_ticks, original.duration_ticks);
            assert_eq!(after[0].chapters, original.chapters);
            assert_eq!(after[0].file_mtime, original.file_mtime);
        }
        drop(restore);

        let third = scan_library_root(&library, &root)
            .await
            .expect("scan after restoring permissions");
        assert_eq!(third.errors, 0);
        assert_eq!(third.file_errors, 0);
        let final_items = all_items(&library, &root).await;
        assert_eq!(final_items.len(), 1);
        assert_eq!(final_items[0].id, original.id);
    }

    #[test]
    fn tag_read_failure_classification_only_degrades_content_errors() {
        use omni_music::MusicError;

        for optional in [
            MusicError::InvalidInput("audio file exceeds 2 GiB read limit".to_owned()),
            MusicError::Tag("failed to read audio tags: corrupt ilst".to_owned()),
            MusicError::InvalidExtension,
        ] {
            assert!(
                tag_read_failure_is_optional(&optional),
                "content-level tag error must be optional: {optional:?}"
            );
        }
        for genuine in [
            MusicError::Io("permission denied".to_owned()),
            MusicError::InvalidPath("audio path must be a regular file".to_owned()),
            MusicError::NotFound("removed while scanning".to_owned()),
            MusicError::Busy,
            MusicError::RateLimited("slow down".to_owned()),
            MusicError::Scrape("remote".to_owned()),
            MusicError::Conflict("conflict".to_owned()),
        ] {
            assert!(
                !tag_read_failure_is_optional(&genuine),
                "genuine I/O/path/resource error must stay fatal: {genuine:?}"
            );
        }
    }

    /// 写入最小 M4B 并把逻辑大小扩展到 `len` 字节（稀疏文件，不实际占用磁盘；`moov`
    /// 位于扩展空洞之前，probe 仍能读到时长/章节，而标签读取会命中 2 GiB 上限）。
    fn write_sparse_oversize_m4b(
        path: &Path,
        len: u64,
        duration_secs: u32,
        chapters: &[(u64, &str)],
    ) {
        write_file(path, &audiobook_m4b_fixture(duration_secs, chapters, &[]));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("sparse audiobook fixture opens for set_len");
        file.set_len(len)
            .expect("sparse audiobook fixture extends past the 2 GiB tag read limit");
    }

    #[tokio::test]
    async fn audiobooks_scan_oversize_m4b_indexes_without_tags_and_keeps_pruning() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) = setup(
            "audiobook-oversize",
            LibraryRootKind::Audiobooks,
            false,
            &[],
        )
        .await;
        let root_dir = PathBuf::from(&root.path);
        let huge_path = root_dir.join("Huge Book.m4b");
        let huge_len = omni_music::MAX_AUDIO_FILE_BYTES + 1;
        write_sparse_oversize_m4b(
            &huge_path,
            huge_len,
            60,
            &[(0, "Intro"), (300_000_000, "Part Two")],
        );
        let small_path = root_dir.join("Small Book.m4b");
        write_file(&small_path, &audiobook_m4b_fixture(10, &[], &[]));

        let first = scan_library_root(&library, &root)
            .await
            .expect("oversize audiobook scan succeeds");
        assert_eq!(first.files_seen, 2);
        assert_eq!(first.files_scanned, 2);
        assert_eq!(first.items_added, 2);
        assert_eq!(first.errors, 0);
        assert_eq!(first.file_errors, 0);
        assert!(
            !first.prune_skipped,
            "tag fallback for an oversize book must not disable pruning"
        );

        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 2);
        let huge = items
            .iter()
            .find(|item| item.path == canonical_string(&huge_path))
            .expect("oversize audiobook is indexed");
        assert_eq!(huge.item_type, LibraryItemType::Audiobook);
        assert_eq!(
            huge.title, "Huge Book",
            "without tags the title falls back to the filename stem"
        );
        assert_eq!(huge.artist, None);
        assert_eq!(huge.narrator, None);
        assert_eq!(huge.season_number, None);
        assert_eq!(huge.episode_number, None);
        assert_eq!(
            huge.duration_ticks,
            Some(600_000_000),
            "duration still comes from the probe when tags are unreadable"
        );
        assert_eq!(
            huge.chapters,
            vec![
                Chapter {
                    start_ticks: 0,
                    end_ticks: Some(300_000_000),
                    title: "Intro".to_owned(),
                },
                Chapter {
                    start_ticks: 300_000_000,
                    end_ticks: Some(600_000_000),
                    title: "Part Two".to_owned(),
                },
            ],
            "probe chapters survive the tag fallback"
        );
        assert_eq!(
            huge.file_size,
            Some(i64::try_from(huge_len).expect("oversize len fits i64"))
        );
        assert_eq!(huge.media_streams.len(), 1);

        // 删除超大书后重扫：必须照常清理旧条目（若标签失败计入 file_errors，清理会被全局阻止）。
        std::fs::remove_file(&huge_path).expect("oversize audiobook is removed");
        let second = scan_library_root(&library, &root)
            .await
            .expect("rescan after removing the oversize book succeeds");
        assert_eq!(second.files_seen, 1);
        assert_eq!(second.errors, 0);
        assert_eq!(second.file_errors, 0);
        assert!(
            !second.prune_skipped,
            "a tag fallback must never disable pruning on later scans"
        );
        assert_eq!(
            second.items_removed, 1,
            "the oversize book is pruned like any other removed item"
        );
        let remaining = all_items(&library, &root).await;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].path, canonical_string(&small_path));
    }

    #[tokio::test]
    async fn audiobooks_scan_oversize_folder_tracks_fall_back_to_probe_metadata() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) = setup(
            "audiobook-oversize-folder",
            LibraryRootKind::Audiobooks,
            false,
            &[],
        )
        .await;
        let root_dir = PathBuf::from(&root.path);
        let book_dir = root_dir.join("Folder Book");
        let first_path = book_dir.join("01.m4b");
        let second_path = book_dir.join("02.m4b");
        write_sparse_oversize_m4b(&first_path, omni_music::MAX_AUDIO_FILE_BYTES + 1, 10, &[]);
        write_sparse_oversize_m4b(
            &second_path,
            omni_music::MAX_AUDIO_FILE_BYTES + 4096,
            10,
            &[],
        );

        let stats = scan_library_root(&library, &root)
            .await
            .expect("oversize folder audiobook scan succeeds");
        assert_eq!(stats.files_seen, 2);
        assert_eq!(stats.items_added, 3, "parent + 2 tracks");
        assert_eq!(stats.errors, 0);
        assert_eq!(stats.file_errors, 0);
        assert!(!stats.prune_skipped);

        let items = all_items(&library, &root).await;
        let parent = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Audiobook)
            .expect("folder book parent exists");
        assert_eq!(
            parent.title, "Folder Book",
            "without tags the title falls back to the folder name"
        );
        assert_eq!(parent.artist, None);
        assert_eq!(parent.narrator, None);
        assert_eq!(parent.duration_ticks, Some(200_000_000));
        let chapter_titles: Vec<&str> = parent
            .chapters
            .iter()
            .map(|chapter| chapter.title.as_str())
            .collect();
        assert_eq!(
            chapter_titles,
            vec!["01", "02"],
            "untagged tracks get one fallback chapter titled by filename stem"
        );

        // 模拟 ABS load_children 的排序：(season_number, episode_number, id)。
        let mut children: Vec<&LibraryItem> = items
            .iter()
            .filter(|item| item.item_type == LibraryItemType::Audio)
            .collect();
        children.sort_by_key(|child| {
            (
                child.season_number.unwrap_or(0),
                child.episode_number.unwrap_or(0),
                child.id,
            )
        });
        let child_titles: Vec<&str> = children.iter().map(|child| child.title.as_str()).collect();
        assert_eq!(
            child_titles, chapter_titles,
            "ABS child order must equal parent chapter synthesis order"
        );
        let episodes: Vec<Option<i64>> =
            children.iter().map(|child| child.episode_number).collect();
        assert_eq!(episodes, vec![Some(1), Some(2)]);
        assert!(children.iter().all(|child| child.season_number == Some(1)));
        assert_eq!(children[0].path, canonical_string(&first_path));
        assert_eq!(children[1].path, canonical_string(&second_path));
        assert_eq!(children[0].artist, None);
        assert_eq!(children[0].narrator, None);
        assert_eq!(children[0].duration_ticks, Some(100_000_000));
    }

    #[tokio::test]
    async fn audiobooks_duplicate_track_tags_get_unique_sequential_episode_numbers() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (_dir, _database, library, root) = setup(
            "audiobook-duplicate-tracks",
            LibraryRootKind::Audiobooks,
            false,
            &[],
        )
        .await;
        let root_dir = PathBuf::from(&root.path);
        let book_dir = root_dir.join("Duplicate Tracks Book");
        // 三首曲目都标 track=1：旧实现按标签编号会得到重复的 [1, 1, 1]。
        let first = audiobook_m4b_fixture(
            10,
            &[],
            &[
                mp4_text_atom(b"\xa9nam", "First"),
                mp4_number_atom(b"trkn", 1, 3),
                mp4_number_atom(b"disk", 1, 1),
            ],
        );
        let second = audiobook_m4b_fixture(
            20,
            &[],
            &[
                mp4_text_atom(b"\xa9nam", "Second"),
                mp4_number_atom(b"trkn", 1, 3),
                mp4_number_atom(b"disk", 1, 1),
            ],
        );
        let third = audiobook_m4b_fixture(
            30,
            &[],
            &[
                mp4_text_atom(b"\xa9nam", "Third"),
                mp4_number_atom(b"trkn", 1, 3),
                mp4_number_atom(b"disk", 1, 1),
            ],
        );
        write_file(&book_dir.join("a.m4b"), &first);
        write_file(&book_dir.join("b.m4b"), &second);
        write_file(&book_dir.join("c.m4b"), &third);

        let stats = scan_library_root(&library, &root)
            .await
            .expect("duplicate-track audiobook scan succeeds");
        assert_eq!(stats.items_added, 4, "parent + 3 tracks");
        assert_eq!(stats.errors, 0);
        assert_eq!(stats.file_errors, 0);

        let items = all_items(&library, &root).await;
        let parent = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Audiobook)
            .expect("folder book parent exists");
        let chapter_titles: Vec<&str> = parent
            .chapters
            .iter()
            .map(|chapter| chapter.title.as_str())
            .collect();
        assert_eq!(
            chapter_titles,
            vec!["First", "Second", "Third"],
            "duplicate track tags tie-break by path, so a.m4b/b.m4b/c.m4b keep their order"
        );
        assert_eq!(parent.duration_ticks, Some(600_000_000));

        // 模拟 ABS load_children 的排序：(season_number, episode_number, id)。
        let mut children: Vec<&LibraryItem> = items
            .iter()
            .filter(|item| item.item_type == LibraryItemType::Audio)
            .collect();
        assert_eq!(children.len(), 3);
        children.sort_by_key(|child| {
            (
                child.season_number.unwrap_or(0),
                child.episode_number.unwrap_or(0),
                child.id,
            )
        });
        let child_titles: Vec<&str> = children.iter().map(|child| child.title.as_str()).collect();
        assert_eq!(
            child_titles, chapter_titles,
            "ABS child order must equal parent chapter synthesis order"
        );
        let episodes: Vec<Option<i64>> =
            children.iter().map(|child| child.episode_number).collect();
        assert_eq!(
            episodes,
            vec![Some(1), Some(2), Some(3)],
            "duplicate track tags must not duplicate episode numbers"
        );
        assert!(
            children.iter().all(|child| child.season_number == Some(1)),
            "season_number stays the disc tag (default 1)"
        );
        let child_paths: Vec<String> = children.iter().map(|child| child.path.clone()).collect();
        assert_eq!(
            child_paths,
            vec![
                canonical_string(&book_dir.join("a.m4b")),
                canonical_string(&book_dir.join("b.m4b")),
                canonical_string(&book_dir.join("c.m4b")),
            ],
            "episode numbers follow the final (disc, track, path) sort order"
        );
    }
    #[tokio::test]
    async fn mixed_root_classifies_movies_virtual_tmdb_series_and_filters_downloads() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("mixed-classify", LibraryRootKind::Mixed, false, &[]).await;
        let root_dir = dir.path().join("library");

        let movie = root_dir.join("Movie (2020).mkv");
        write_file(&movie, b"movie bytes");

        // 同一部剧 S01 与 S02 散落在两个不同种子目录；series 级 tmdb_id 来自
        // tvshow.nfo（单集 NFO 的 tmdbid 不得拆剧/合并剧集）。
        write_file(
            &root_dir.join("packA/tvshow.nfo"),
            r#"<tvshow><title>Some Show</title><tmdbid>555</tmdbid></tvshow>"#.as_bytes(),
        );
        write_file(
            &root_dir.join("packB/tvshow.nfo"),
            r#"<tvshow><title>Some Show</title><tmdbid>555</tmdbid></tvshow>"#.as_bytes(),
        );
        let episode_s1 = root_dir.join("packA/Some.Show.S01E01.1080p.mkv");
        write_file(&episode_s1, b"episode s1 bytes");
        write_file(
            &root_dir.join("packA/Some.Show.S01E01.1080p.nfo"),
            r#"<episodedetails>
  <title>第一集</title>
  <plot>第一集简介</plot>
  <tmdbid>555</tmdbid>
  <season>1</season>
  <episode>1</episode>
</episodedetails>"#
                .as_bytes(),
        );
        let episode_s2 = root_dir.join("packB/Some.Show.S02E01.1080p.mkv");
        write_file(&episode_s2, b"episode s2 bytes");
        write_file(
            &root_dir.join("packB/Some.Show.S02E01.1080p.nfo"),
            r#"<episodedetails>
  <title>第二季第一集</title>
  <tmdbid>556</tmdbid>
  <season>2</season>
  <episode>1</episode>
</episodedetails>"#
                .as_bytes(),
        );
        // 无 NFO 的野生剧集文件：按 recognize_path 归为 Episode（沿用目录聚合）。
        let wild_episode = root_dir.join("packC/Another.Show.S03E02.mkv");
        write_file(&wild_episode, b"wild episode bytes");

        // 应被跳过的下载目录污染（位于已识别影视目录 packA 之下）。
        write_file(
            &root_dir.join("packA/Sample/Some.Show.S01E01.sample.mkv"),
            b"sample dir bytes",
        );
        write_file(
            &root_dir.join("packA/Extras/Some.Show.S01E02.mkv"),
            b"extras bytes",
        );
        write_file(
            &root_dir.join("packA/Some.Show.sample.mkv"),
            b"small sample bytes",
        );
        write_file(
            &root_dir.join("packA/Downloading.Movie.!qB"),
            b"unfinished bytes",
        );
        write_file(
            &root_dir.join("packA/Partial.Movie.part"),
            b"unfinished bytes",
        );

        let stats = scan_library_root(&library, &root)
            .await
            .expect("mixed scan succeeds");
        assert_eq!(stats.files_seen, 4);
        assert_eq!(stats.files_scanned, 4);
        assert_eq!(stats.errors, 0);
        assert!(!stats.truncated);

        let items = all_items(&library, &root).await;
        let movies: Vec<&LibraryItem> = items
            .iter()
            .filter(|item| item.item_type == LibraryItemType::Movie)
            .collect();
        assert_eq!(movies.len(), 1);
        assert_eq!(movies[0].path, canonical_string(&movie));

        let virtual_series: Vec<&LibraryItem> = items
            .iter()
            .filter(|item| {
                item.item_type == LibraryItemType::Series
                    && item.path == "virtual://series/tmdb/555"
            })
            .collect();
        assert_eq!(virtual_series.len(), 1, "one virtual series for tmdb 555");
        let series = virtual_series[0];
        assert_eq!(series.tmdb_id.as_deref(), Some("555"));
        assert_eq!(
            series.title, "Some Show",
            "series title must not be packA/packB"
        );

        let season_one = items
            .iter()
            .find(|item| {
                item.item_type == LibraryItemType::Season
                    && item.path == "virtual://season/tmdb/555/1"
            })
            .expect("virtual season 1");
        let season_two = items
            .iter()
            .find(|item| {
                item.item_type == LibraryItemType::Season
                    && item.path == "virtual://season/tmdb/555/2"
            })
            .expect("virtual season 2");
        assert_eq!(season_one.parent_id, Some(series.id));
        assert_eq!(season_two.parent_id, Some(series.id));

        let ep1 = items
            .iter()
            .find(|item| item.path == canonical_string(&episode_s1))
            .expect("episode s1");
        let ep2 = items
            .iter()
            .find(|item| item.path == canonical_string(&episode_s2))
            .expect("episode s2");
        assert_eq!(ep1.item_type, LibraryItemType::Episode);
        assert_eq!(ep1.parent_id, Some(season_one.id));
        assert_eq!(ep1.title, "第一集");
        assert_eq!(ep1.tmdb_id.as_deref(), Some("555"));
        assert_eq!(ep2.parent_id, Some(season_two.id));
        assert_eq!(ep2.title, "第二季第一集");
        assert_eq!(
            ep2.tmdb_id.as_deref(),
            Some("556"),
            "episode NFO tmdbid stays episode-level and must not split virtual series"
        );

        let wild = items
            .iter()
            .find(|item| item.path == canonical_string(&wild_episode))
            .expect("wild episode");
        assert_eq!(wild.item_type, LibraryItemType::Episode);
        assert_eq!(wild.season_number, Some(3));
        assert_eq!(wild.episode_number, Some(2));

        for item in &items {
            assert!(
                !item.path.contains("sample"),
                "sample leaked: {}",
                item.path
            );
            assert!(!item.path.ends_with("!qB"), "temp leaked: {}", item.path);
            assert!(!item.path.ends_with(".part"), "part leaked: {}", item.path);
            assert!(!item.path.contains("/Sample/"), "sample dir leaked");
            assert!(!item.path.contains("/Extras/"), "extras dir leaked");
        }

        // skip_paths：调用方传入未完成下载文件集合时跳过探测/入库。
        let skipped = root_dir.join("Skip Me (2021).mkv");
        write_file(&skipped, b"skip me bytes");
        let mut skip_paths = HashSet::new();
        skip_paths.insert(skipped.clone());
        let stats = scan_library_root_with_skip_paths(&library, &root, &skip_paths)
            .await
            .expect("skip scan succeeds");
        assert_eq!(stats.files_seen, 4);
        let items = all_items(&library, &root).await;
        assert!(
            !items
                .iter()
                .any(|item| item.path == canonical_string(&skipped)),
            "skip_paths file must not be ingested"
        );
    }

    #[tokio::test]
    async fn same_disk_rename_preserves_item_identity_locks_play_state_artwork_and_subtitles() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, database, library, root) =
            setup("inode-move", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = dir.path().join("library");
        let old_path = root_dir.join("Old Name (2020).mkv");
        write_file(&old_path, b"movie bytes");
        scan_library_root(&library, &root)
            .await
            .expect("first scan");
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert!(item.source_dev.is_some(), "source_dev recorded on unix");
        assert!(item.source_ino.is_some(), "source_ino recorded on unix");

        // 锁定元数据 + 托管封面路径 + 播放进度 + 托管字幕。
        let locked = library
            .update_identity_locked(
                item.id,
                &LibraryIdentityUpdate {
                    parent_id: None,
                    item_type: LibraryItemType::Movie,
                    title: "锁定标题".to_owned(),
                    sort_title: "锁定标题".to_owned(),
                    original_title: Some("Locked Original".to_owned()),
                    overview: Some("锁定简介".to_owned()),
                    year: Some(2020),
                    premiere_date: None,
                    season_number: None,
                    episode_number: None,
                    tmdb_id: Some("550".to_owned()),
                    imdb_id: None,
                    poster_path: Some("/managed/artwork/1/poster.jpg".to_owned()),
                    backdrop_path: Some("/managed/artwork/1/fanart.jpg".to_owned()),
                    poster_url: None,
                    backdrop_url: None,
                    metadata_locked: true,
                },
            )
            .await
            .expect("lock metadata")
            .expect("item exists");
        assert!(locked.metadata_locked);
        let vault = CredentialVault::generate().expect("vault");
        let users = UserRepo::new(database.pool().clone(), vault);
        let user = users
            .create(&NewUser {
                name: "alice".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user created");
        let play_states = PlayStateRepo::new(database.pool().clone());
        play_states
            .upsert_progress(user.id, item.id, Some(4321))
            .await
            .expect("progress recorded");
        let subtitles = LibrarySubtitleRepo::new(database.pool().clone());
        subtitles
            .create_subtitle(&NewLibrarySubtitle {
                item_id: item.id,
                stored_name: "managed-sub.srt".to_owned(),
                format: "srt".to_owned(),
                language: Some("zh".to_owned()),
                title: None,
                is_default: true,
                is_forced: false,
                file_size: 12,
            })
            .await
            .expect("subtitle recorded");

        // 同盘 rename（同一文件系统 inode 不变）。
        let new_path = root_dir.join("New Name (2020).mkv");
        std::fs::rename(&old_path, &new_path).expect("rename on same disk");
        let second = scan_library_root(&library, &root)
            .await
            .expect("rescan after rename");
        assert_eq!(second.files_seen, 1);
        assert_eq!(second.files_scanned, 1);
        assert_eq!(second.skipped_unchanged, 0);
        assert_eq!(second.items_added, 0);
        assert_eq!(second.items_updated, 1);
        assert_eq!(second.items_removed, 0);
        assert_eq!(second.errors, 0);

        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1, "rename must not duplicate item");
        let moved = &items[0];
        assert_eq!(moved.id, item.id, "item id preserved");
        assert_eq!(moved.path, canonical_string(&new_path));
        assert_eq!(moved.title, "锁定标题");
        assert!(moved.metadata_locked);
        assert_eq!(moved.tmdb_id.as_deref(), Some("550"));
        assert_eq!(
            moved.poster_path.as_deref(),
            Some("/managed/artwork/1/poster.jpg")
        );
        assert_eq!(
            moved.backdrop_path.as_deref(),
            Some("/managed/artwork/1/fanart.jpg")
        );
        let state = play_states
            .get(user.id, item.id)
            .await
            .expect("play state query")
            .expect("play state preserved");
        assert_eq!(state.position_ticks, 4321);
        let subtitle_rows = subtitles.list_subtitles(item.id).await.expect("subtitles");
        assert_eq!(subtitle_rows.len(), 1);
        assert_eq!(subtitle_rows[0].stored_name, "managed-sub.srt");
    }

    #[tokio::test]
    async fn unchanged_video_refreshes_local_subtitle_and_nfo_without_reprobe() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("sidecar-refresh", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = dir.path().join("library");
        let movie = root_dir.join("Movie (2020).mkv");
        write_file(&movie, b"movie bytes");
        let first = scan_library_root(&library, &root)
            .await
            .expect("first scan");
        assert_eq!(first.files_scanned, 1);
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1);
        assert!(
            items[0]
                .media_streams
                .iter()
                .all(|stream| !stream.is_external)
        );

        // 视频 (size, mtime) 不变，仅新增同目录本地 .ass 字幕。
        let subtitle_path = root_dir.join("Movie (2020).en.ass");
        write_file(&subtitle_path, b"[Script Info]\nTitle: English\n");
        let second = scan_library_root(&library, &root)
            .await
            .expect("subtitle refresh scan");
        assert_eq!(second.files_seen, 1);
        assert_eq!(second.items_updated, 1);
        let items = all_items(&library, &root).await;
        let movie_item = &items[0];
        let external: Vec<&MediaStream> = movie_item
            .media_streams
            .iter()
            .filter(|stream| stream.stream_type == MediaStreamType::Subtitle && stream.is_external)
            .collect();
        assert_eq!(external.len(), 1, "new local subtitle must be ingested");
        assert_eq!(
            external[0].external_path.as_deref(),
            Some(canonical_string(&subtitle_path).as_str())
        );
        assert_eq!(external[0].subtitle_format.as_deref(), Some("ass"));
        assert_eq!(external[0].language.as_deref(), Some("en"));

        // 视频仍未变化，仅新增同主干 .nfo。
        write_file(
            &root_dir.join("Movie (2020).nfo"),
            r#"<movie>
  <title>新标题</title>
  <plot>新简介</plot>
  <year>2021</year>
  <tmdbid>550</tmdbid>
</movie>"#
                .as_bytes(),
        );
        let third = scan_library_root(&library, &root)
            .await
            .expect("nfo refresh scan");
        assert_eq!(third.files_seen, 1);
        assert_eq!(third.items_updated, 1);
        let items = all_items(&library, &root).await;
        let movie_item = &items[0];
        assert_eq!(movie_item.title, "新标题");
        assert_eq!(movie_item.overview.as_deref(), Some("新简介"));
        assert_eq!(movie_item.year, Some(2021));
        assert_eq!(movie_item.tmdb_id.as_deref(), Some("550"));
        assert_eq!(movie_item.id, items[0].id);

        // 再次重扫：无变化时不重复更新。
        let fourth = scan_library_root(&library, &root)
            .await
            .expect("stable rescan");
        assert_eq!(fourth.skipped_unchanged, 1);
        assert_eq!(fourth.items_updated, 0);
    }

    #[tokio::test]
    async fn mixed_root_requires_concrete_episode_evidence() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("mixed-concrete", LibraryRootKind::Mixed, false, &[]).await;
        let root_dir = dir.path().join("library");
        let movie_paths = [
            root_dir.join("1917.mkv"),
            root_dir.join("300.mkv"),
            root_dir.join("1984.mkv"),
            root_dir.join("[Dune][2021][1080p].mkv"),
        ];
        for path in &movie_paths {
            write_file(path, b"movie bytes");
        }
        let episode_path = root_dir.join("pack/Show.1x02.mkv");
        write_file(&episode_path, b"episode bytes");
        let anime_episode = root_dir.join("[Group] Anime - 02 [1080p].mkv");
        write_file(&anime_episode, b"anime bytes");
        let commented_movie = root_dir.join("Comment Movie (2020).mkv");
        write_file(&commented_movie, b"comment movie bytes");
        write_file(
            &root_dir.join("Comment Movie (2020).nfo"),
            br#"<!--
  <episodedetails><title>not an episode</title></episodedetails>
-->
<movie><title>Comment Movie</title></movie>"#,
        );

        let stats = scan_library_root(&library, &root)
            .await
            .expect("mixed concrete scan");
        assert_eq!(stats.errors, 0, "no file should fail parsing");

        let items = all_items(&library, &root).await;
        for path in &movie_paths {
            let item = items
                .iter()
                .find(|item| item.path == canonical_string(path))
                .unwrap_or_else(|| panic!("missing movie {}", path.display()));
            assert_eq!(
                item.item_type,
                LibraryItemType::Movie,
                "{} must classify as Movie",
                path.display()
            );
        }
        let comment = items
            .iter()
            .find(|item| item.path == canonical_string(&commented_movie))
            .expect("commented movie");
        assert_eq!(comment.item_type, LibraryItemType::Movie);
        assert_eq!(comment.title, "Comment Movie");

        let episode = items
            .iter()
            .find(|item| item.path == canonical_string(&episode_path))
            .expect("1x02 episode");
        assert_eq!(episode.item_type, LibraryItemType::Episode);
        assert_eq!(episode.season_number, Some(1));
        assert_eq!(episode.episode_number, Some(2));
        let anime = items
            .iter()
            .find(|item| item.path == canonical_string(&anime_episode))
            .expect("explicit anime episode marker");
        assert_eq!(anime.item_type, LibraryItemType::Episode);
        assert_eq!(anime.season_number, Some(1));
        assert_eq!(anime.episode_number, Some(2));
        assert_eq!(
            items
                .iter()
                .filter(|item| item.item_type == LibraryItemType::Movie)
                .count(),
            5
        );
        assert_eq!(
            items
                .iter()
                .filter(|item| item.item_type == LibraryItemType::Episode)
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn root_auxiliary_directories_and_sample_named_features_are_not_skipped() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("aux-root", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = dir.path().join("library");
        let extras_movie = root_dir.join("Extras/Extras Movie (2020).mkv");
        let sample_movie = root_dir.join("The Sample (2019).mkv");
        let main_movie = root_dir.join("Movie/Movie (2020).mkv");
        write_file(&extras_movie, b"extras movie bytes");
        write_file(&sample_movie, b"the sample bytes");
        write_file(&main_movie, b"main movie bytes");
        write_file(&root_dir.join("Movie/Sample/sample.mkv"), b"sample bytes");
        write_file(&root_dir.join("Movie/Extras/trailer.mkv"), b"trailer bytes");

        let stats = scan_library_root(&library, &root)
            .await
            .expect("aux root scan");
        assert_eq!(
            stats.files_seen, 3,
            "only the three real movies are indexed"
        );
        assert_eq!(stats.errors, 0);

        let items = all_items(&library, &root).await;
        let paths: Vec<&str> = items.iter().map(|item| item.path.as_str()).collect();
        assert!(paths.contains(&canonical_string(&extras_movie).as_str()));
        assert!(paths.contains(&canonical_string(&sample_movie).as_str()));
        assert!(paths.contains(&canonical_string(&main_movie).as_str()));
        assert!(paths.iter().all(|path| !path.contains("/Movie/Sample/")));
        assert!(paths.iter().all(|path| !path.contains("/Movie/Extras/")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hardlink_shared_inode_does_not_hijack_active_link() {
        use std::os::unix::fs::MetadataExt as _;

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("hardlink-inode", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = dir.path().join("library");
        let link_a = root_dir.join("A (2020).mkv");
        let link_b = root_dir.join("B (2020).mkv");
        write_file(&link_a, b"shared inode bytes");
        std::fs::hard_link(&link_a, &link_b).expect("hard link created");
        let first = scan_library_root(&library, &root)
            .await
            .expect("initial hardlink scan");
        assert_eq!(first.files_seen, 2);
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 2);
        let b_before = items
            .iter()
            .find(|item| item.path == canonical_string(&link_b))
            .expect("B item")
            .clone();

        // 删除一个链接并新增同 inode 链接：绝不能把 B 条目劫持到 C。
        std::fs::remove_file(&link_a).expect("remove A link");
        let link_c = root_dir.join("C (2020).mkv");
        std::fs::hard_link(&link_b, &link_c).expect("C hard link created");
        let b_metadata = std::fs::metadata(&link_b).expect("B metadata");
        assert_eq!(
            b_metadata.ino(),
            std::fs::metadata(&link_c).expect("C metadata").ino()
        );
        let second = scan_library_root(&library, &root)
            .await
            .expect("hardlink rescan");
        assert_eq!(second.files_seen, 2);
        let items = all_items(&library, &root).await;
        let b_after = items
            .iter()
            .find(|item| item.path == canonical_string(&link_b))
            .expect("active hardlink B path must remain");
        assert_eq!(b_after.id, b_before.id, "active hardlink item id preserved");
        let c_item = items
            .iter()
            .find(|item| item.path == canonical_string(&link_c))
            .expect("new hardlink C gets its own item");
        assert_ne!(c_item.id, b_before.id);
        assert_eq!(c_item.item_type, LibraryItemType::Movie);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inode_reuse_with_changed_size_or_mtime_does_not_rebind() {
        use std::os::unix::fs::MetadataExt as _;

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("inode-reuse", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = dir.path().join("library");
        let old_path = root_dir.join("Old (2020).mkv");
        write_file(&old_path, b"old bytes");
        scan_library_root(&library, &root)
            .await
            .expect("initial scan");
        let old_item = all_items(&library, &root).await.remove(0);

        std::fs::remove_file(&old_path).expect("remove old file");
        let new_path = root_dir.join("New (2021).mkv");
        write_file(
            &new_path,
            b"new unrelated file with a deliberately different length and bytes",
        );
        let new_metadata = std::fs::metadata(&new_path).expect("new metadata");
        // 模拟文件系统复用了旧 inode：既有行记录了与新文件相同的 (dev, ino)，
        // 但 size/mtime 不一致，扫描器必须拒绝绑定。
        let mut reused = NewLibraryItem::new(
            root.id,
            LibraryItemType::Movie,
            old_item.title.clone(),
            old_item.path.clone(),
        );
        reused.source_dev = Some(i64::try_from(new_metadata.dev()).unwrap_or(i64::MAX));
        reused.source_ino = Some(i64::try_from(new_metadata.ino()).unwrap_or(i64::MAX));
        reused.file_size = old_item.file_size;
        reused.file_mtime = old_item.file_mtime;
        let updated = library
            .upsert_item(&reused)
            .await
            .expect("simulate inode reuse");
        assert_eq!(updated.id, old_item.id);

        let stats = scan_library_root(&library, &root)
            .await
            .expect("inode reuse rescan");
        assert_eq!(stats.errors, 0);
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].path, canonical_string(&new_path));
        assert_ne!(
            items[0].id, old_item.id,
            "size/mtime mismatch must not rebind old item to unrelated inode"
        );
    }

    #[tokio::test]
    async fn tv_same_disk_cross_season_move_updates_parent_and_preserves_episode() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("cross-season", LibraryRootKind::TvShows, false, &[]).await;
        let root_dir = dir.path().join("library");
        let show_dir = root_dir.join("Show");
        write_file(
            &show_dir.join("tvshow.nfo"),
            b"<tvshow><title>Show</title></tvshow>",
        );
        let old_path = show_dir.join("Season 1/Show.S01E02.mkv");
        write_file(&old_path, b"episode bytes");
        scan_library_root(&library, &root)
            .await
            .expect("initial tv scan");
        let items = all_items(&library, &root).await;
        let episode_before = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Episode)
            .expect("episode before")
            .clone();
        let series_before = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Series)
            .expect("series before")
            .clone();
        let season_one = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Season)
            .expect("season one")
            .clone();
        assert_eq!(episode_before.parent_id, Some(season_one.id));

        let new_path = show_dir.join("Season 2/Show.S02E02.mkv");
        std::fs::create_dir_all(new_path.parent().expect("season 2 dir")).expect("create season 2");
        std::fs::rename(&old_path, &new_path).expect("same disk cross-season rename");
        scan_library_root(&library, &root)
            .await
            .expect("cross-season rescan");

        let items = all_items(&library, &root).await;
        let episode = items
            .iter()
            .find(|item| item.path == canonical_string(&new_path))
            .expect("episode must survive old season prune");
        assert_eq!(episode.id, episode_before.id);
        assert_eq!(episode.item_type, LibraryItemType::Episode);
        assert_eq!(episode.season_number, Some(2));
        assert_eq!(episode.episode_number, Some(2));
        let season_two = items
            .iter()
            .find(|item| {
                item.item_type == LibraryItemType::Season
                    && item.path == canonical_string(&show_dir.join("Season 2"))
            })
            .expect("season two");
        assert_eq!(season_two.parent_id, Some(series_before.id));
        assert_eq!(episode.parent_id, Some(season_two.id));
        assert!(
            !items
                .iter()
                .any(|item| item.path == canonical_string(&show_dir.join("Season 1"))),
            "old season directory row may be pruned, but never its active episode"
        );
        assert_eq!(
            items
                .iter()
                .filter(|item| item.item_type == LibraryItemType::Episode)
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sidecar_nfo_read_failure_preserves_metadata_and_counts_file_errors() {
        use std::os::unix::fs::PermissionsExt as _;

        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("nfo-errors", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = dir.path().join("library");
        let movie = root_dir.join("Movie (2020).mkv");
        let nfo = root_dir.join("Movie (2020).nfo");
        write_file(&movie, b"movie bytes");
        write_file(
            &nfo,
            b"<movie><title>Old Title</title><plot>Old plot</plot></movie>",
        );
        scan_library_root(&library, &root)
            .await
            .expect("initial nfo scan");
        let item = all_items(&library, &root).await.remove(0);
        assert_eq!(item.title, "Old Title");

        std::fs::set_permissions(&nfo, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000 nfo");
        let unreadable = scan_library_root(&library, &root)
            .await
            .expect("unreadable nfo scan completes");
        assert!(unreadable.file_errors >= 1);
        assert!(unreadable.errors >= 1);
        assert!(unreadable.prune_skipped);
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Old Title");
        assert_eq!(items[0].overview.as_deref(), Some("Old plot"));

        std::fs::set_permissions(&nfo, std::fs::Permissions::from_mode(0o644))
            .expect("restore nfo mode");
        let mut oversized = String::from("<movie><title>Oversized</title></movie>");
        oversized.push_str(&" ".repeat(256 * 1024));
        write_file(&nfo, oversized.as_bytes());
        let too_large = scan_library_root(&library, &root)
            .await
            .expect("oversized nfo scan completes");
        assert!(too_large.file_errors >= 1);
        assert!(too_large.prune_skipped);
        let items = all_items(&library, &root).await;
        assert_eq!(items[0].title, "Old Title");

        write_file(&nfo, b"<movie><title>Recovered Title</title></movie>");
        let recovered = scan_library_root(&library, &root)
            .await
            .expect("recovered nfo scan");
        assert_eq!(recovered.file_errors, 0);
        let items = all_items(&library, &root).await;
        assert_eq!(items[0].title, "Recovered Title");
    }

    #[tokio::test]
    async fn incremental_sidecar_refresh_applies_episode_nfo_changes() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("episode-nfo-refresh", LibraryRootKind::TvShows, false, &[]).await;
        let root_dir = dir.path().join("library");
        let show_dir = root_dir.join("Show");
        write_file(
            &show_dir.join("tvshow.nfo"),
            b"<tvshow><title>Show</title></tvshow>",
        );
        let episode = show_dir.join("Season 1/Show.S01E01.mkv");
        let nfo = show_dir.join("Season 1/Show.S01E01.nfo");
        write_file(&episode, b"episode bytes");
        write_file(
            &nfo,
            b"<episodedetails><title>First</title><season>1</season><episode>1</episode></episodedetails>",
        );
        scan_library_root(&library, &root)
            .await
            .expect("initial episode scan");
        let before = all_items(&library, &root)
            .await
            .into_iter()
            .find(|item| item.item_type == LibraryItemType::Episode)
            .expect("episode exists");
        assert_eq!(before.title, "First");
        assert_eq!(before.episode_number, Some(1));

        write_file(
            &nfo,
            b"<episodedetails><title>Second</title><season>1</season><episode>2</episode><tmdbid>777</tmdbid></episodedetails>",
        );
        let stats = scan_library_root(&library, &root)
            .await
            .expect("episode nfo refresh");
        assert_eq!(stats.file_errors, 0);
        assert_eq!(stats.items_updated, 1);
        let after = all_items(&library, &root)
            .await
            .into_iter()
            .find(|item| item.item_type == LibraryItemType::Episode)
            .expect("episode still exists");
        assert_eq!(after.id, before.id);
        assert_eq!(after.title, "Second");
        assert_eq!(after.episode_number, Some(2));
        assert_eq!(after.tmdb_id.as_deref(), Some("777"));
        assert!(
            !all_items(&library, &root)
                .await
                .iter()
                .any(|item| item.path.starts_with("virtual://")),
            "episode-level tmdbid must not create a virtual series"
        );
    }

    #[tokio::test]
    async fn skip_paths_preserves_existing_items_and_resolves_relative_to_root() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("skip-existing", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = dir.path().join("library");
        let movie_a = root_dir.join("A (2020).mkv");
        let movie_b = root_dir.join("B (2020).mkv");
        write_file(&movie_a, b"movie a bytes");
        write_file(&movie_b, b"movie b bytes");
        scan_library_root(&library, &root)
            .await
            .expect("initial scan");
        let items = all_items(&library, &root).await;
        let a_before = items
            .iter()
            .find(|item| item.path == canonical_string(&movie_a))
            .expect("A item")
            .clone();
        let b_before = items
            .iter()
            .find(|item| item.path == canonical_string(&movie_b))
            .expect("B item")
            .clone();

        let mut skip_absolute = HashSet::new();
        skip_absolute.insert(movie_a.clone());
        let stats = scan_library_root_with_skip_paths(&library, &root, &skip_absolute)
            .await
            .expect("absolute skip scan");
        assert_eq!(stats.files_seen, 1);
        assert_eq!(stats.items_removed, 0);
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 2);
        assert!(
            items
                .iter()
                .any(|item| item.id == a_before.id && item.path == canonical_string(&movie_a))
        );

        let mut skip_relative = HashSet::new();
        skip_relative.insert(PathBuf::from("B (2020).mkv"));
        let stats = scan_library_root_with_skip_paths(&library, &root, &skip_relative)
            .await
            .expect("relative skip scan");
        assert_eq!(stats.files_seen, 1);
        assert_eq!(stats.items_removed, 0);
        let items = all_items(&library, &root).await;
        assert!(
            items
                .iter()
                .any(|item| item.id == b_before.id && item.path == canonical_string(&movie_b)),
            "relative skip_paths must resolve against the library root and preserve B"
        );

        // 即使被跳过文件已从磁盘消失，相对 skip_paths 仍必须按根目录归一化并命中
        // 既有 DB 路径，将其加入 seen，避免 prune 误删。
        let a_path = canonical_string(&movie_a);
        std::fs::remove_file(&movie_a).expect("remove A file");
        let mut skip_missing = HashSet::new();
        skip_missing.insert(PathBuf::from("A (2020).mkv"));
        let stats = scan_library_root_with_skip_paths(&library, &root, &skip_missing)
            .await
            .expect("missing relative skip scan");
        assert_eq!(stats.files_seen, 1);
        assert_eq!(stats.items_removed, 0);
        let items = all_items(&library, &root).await;
        assert!(
            items
                .iter()
                .any(|item| item.id == a_before.id && item.path == a_path),
            "skip_paths must preserve existing DB row even when skipped path is absent on disk"
        );
    }

    #[tokio::test]
    async fn locked_item_refreshes_source_local_artwork_after_same_disk_move() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("locked-local-art", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = dir.path().join("library");
        let old_dir = root_dir.join("Old");
        let new_dir = root_dir.join("New");
        let old_movie = old_dir.join("Name (2020).mkv");
        let old_poster = old_dir.join("poster.jpg");
        write_file(&old_movie, b"movie bytes");
        write_file(&old_poster, &[0xFF, 0xD8, 0xFF, 0xE0]);
        scan_library_root(&library, &root)
            .await
            .expect("initial scan");
        let item = all_items(&library, &root).await.remove(0);
        assert_eq!(
            item.poster_path.as_deref(),
            Some(canonical_string(&old_poster).as_str())
        );
        let locked = library
            .update_identity_locked(
                item.id,
                &LibraryIdentityUpdate {
                    parent_id: None,
                    item_type: LibraryItemType::Movie,
                    title: "Locked Movie".to_owned(),
                    sort_title: "locked movie".to_owned(),
                    original_title: item.original_title.clone(),
                    overview: item.overview.clone(),
                    year: item.year,
                    premiere_date: item.premiere_date.clone(),
                    season_number: None,
                    episode_number: None,
                    tmdb_id: item.tmdb_id.clone(),
                    imdb_id: item.imdb_id.clone(),
                    poster_path: item.poster_path.clone(),
                    backdrop_path: item.backdrop_path.clone(),
                    poster_url: None,
                    backdrop_url: None,
                    metadata_locked: true,
                },
            )
            .await
            .expect("lock update")
            .expect("item exists");
        assert!(locked.metadata_locked);

        // 模拟 identify(download_artwork=false, lock=true) 清除源目录本地封面路径后重扫：
        // 锁定只冻结托管封面，源目录本地封面仍应被重新发现。
        let cleared = library
            .update_identity_locked(
                item.id,
                &LibraryIdentityUpdate {
                    poster_path: None,
                    backdrop_path: None,
                    poster_url: None,
                    backdrop_url: None,
                    metadata_locked: true,
                    ..LibraryIdentityUpdate {
                        parent_id: None,
                        item_type: LibraryItemType::Movie,
                        title: "Locked Movie".to_owned(),
                        sort_title: "locked movie".to_owned(),
                        original_title: item.original_title.clone(),
                        overview: item.overview.clone(),
                        year: item.year,
                        premiere_date: item.premiere_date.clone(),
                        season_number: None,
                        episode_number: None,
                        tmdb_id: item.tmdb_id.clone(),
                        imdb_id: item.imdb_id.clone(),
                        poster_path: None,
                        backdrop_path: None,
                        poster_url: None,
                        backdrop_url: None,
                        metadata_locked: true,
                    }
                },
            )
            .await
            .expect("clear local artwork")
            .expect("exists");
        assert!(cleared.poster_path.is_none());
        scan_library_root(&library, &root)
            .await
            .expect("rescan restores local artwork");
        let restored = all_items(&library, &root).await.remove(0);
        assert_eq!(
            restored.poster_path.as_deref(),
            Some(canonical_string(&old_poster).as_str())
        );

        std::fs::create_dir_all(&new_dir).expect("new dir");
        let new_movie = new_dir.join("Name (2020).mkv");
        let new_poster = new_dir.join("poster.jpg");
        std::fs::rename(&old_movie, &new_movie).expect("rename movie");
        write_file(&new_poster, &[0xFF, 0xD8, 0xFF, 0xE0]);
        scan_library_root(&library, &root)
            .await
            .expect("rescan after move");
        let moved = all_items(&library, &root).await.remove(0);
        assert_eq!(moved.id, item.id);
        assert_eq!(moved.title, "Locked Movie");
        assert!(moved.metadata_locked);
        assert_eq!(
            moved.poster_path.as_deref(),
            Some(canonical_string(&new_poster).as_str()),
            "locked metadata must not freeze source-local artwork after move"
        );
    }

    #[tokio::test]
    async fn soft_missing_preserves_managed_artwork_and_subtitle_directories() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) = setup(
            "soft-missing-managed-preserve",
            LibraryRootKind::Movies,
            false,
            &[],
        )
        .await;
        let root_dir = dir.path().join("library");
        let keep = root_dir.join("Keep (2020).mkv");
        let remove = root_dir.join("Remove (2020).mkv");
        write_file(&keep, b"keep movie bytes");
        write_file(&remove, b"remove movie bytes");
        scan_library_root(&library, &root)
            .await
            .expect("initial scan");
        let remove_item = all_items(&library, &root)
            .await
            .into_iter()
            .find(|item| item.path == canonical_string(&remove))
            .expect("remove item");
        let managed = dir.path().join("data/media");
        let artwork_dir = managed.join("artwork").join(remove_item.id.to_string());
        let subtitle_dir = managed.join("subtitles").join(remove_item.id.to_string());
        write_file(&artwork_dir.join("poster.jpg"), b"poster");
        write_file(&subtitle_dir.join("sub.srt"), b"subtitle");

        std::fs::remove_file(&remove).expect("remove movie file");
        let stats = scan_library_root_with_managed_media(&library, &root, &managed)
            .await
            .expect("soft missing scan");
        assert_eq!(stats.items_removed, 1);
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1);
        assert_eq_keep_path(&items[0].path, &canonical_string(&keep));
        let missing = library
            .list_missing_items()
            .await
            .expect("missing items are listed");
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].id, remove_item.id);
        assert!(missing[0].missing_since.is_some());
        assert!(
            artwork_dir.exists(),
            "soft-missing item artwork dir must be preserved until explicit deletion"
        );
        assert!(
            subtitle_dir.exists(),
            "soft-missing item subtitle dir must be preserved until explicit deletion"
        );
    }

    fn assert_eq_keep_path(actual: &str, expected: &str) {
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn virtual_series_title_uses_filename_or_tvshow_and_updates_when_unlocked() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("virtual-title", LibraryRootKind::Mixed, false, &[]).await;
        let root_dir = dir.path().join("library");
        let pack_dir = root_dir.join("download-pack-dir");
        write_file(
            &pack_dir.join("tvshow.nfo"),
            b"<tvshow><tmdbid>555</tmdbid></tvshow>",
        );
        let episode = pack_dir.join("Some.Show.S01E01.mkv");
        write_file(&episode, b"episode bytes");
        scan_library_root(&library, &root)
            .await
            .expect("initial virtual title scan");
        let series = all_items(&library, &root)
            .await
            .into_iter()
            .find(|item| item.item_type == LibraryItemType::Series)
            .expect("virtual series");
        assert_eq!(series.path, "virtual://series/tmdb/555");
        assert_eq!(
            series.title, "Some Show",
            "series title must come from episode filename, never the download pack directory"
        );

        write_file(
            &pack_dir.join("tvshow.nfo"),
            b"<tvshow><title>Better Show</title><tmdbid>555</tmdbid></tvshow>",
        );
        scan_library_root(&library, &root)
            .await
            .expect("tvshow title refresh scan");
        let refreshed = all_items(&library, &root)
            .await
            .into_iter()
            .find(|item| item.item_type == LibraryItemType::Series)
            .expect("virtual series after refresh");
        assert_eq!(refreshed.id, series.id);
        assert_eq!(
            refreshed.title, "Better Show",
            "unlocked virtual series title should follow better tvshow metadata"
        );
    }

    #[tokio::test]
    async fn scanner_does_not_overwrite_scraped_virtual_series_title_with_filename() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("virtual-title-preserve", LibraryRootKind::Mixed, false, &[]).await;
        let root_dir = dir.path().join("library");
        let mut series = NewLibraryItem::new(
            root.id,
            LibraryItemType::Series,
            "Breaking Bad",
            virtual_series_path("555"),
        );
        series.tmdb_id = Some("555".to_owned());
        library
            .upsert_item(&series)
            .await
            .expect("seed scraped virtual series");
        let pack_dir = root_dir.join("download-pack-dir");
        write_file(
            &pack_dir.join("tvshow.nfo"),
            b"<tvshow><tmdbid>555</tmdbid></tvshow>",
        );
        write_file(&pack_dir.join("Wrong Show S01E01.mkv"), b"episode bytes");
        scan_library_root(&library, &root)
            .await
            .expect("scan with scraped virtual series");
        let refreshed = all_items(&library, &root)
            .await
            .into_iter()
            .find(|item| item.item_type == LibraryItemType::Series)
            .expect("series remains");
        assert_eq!(
            refreshed.title, "Breaking Bad",
            "unlocked virtual series TMDB title must not be overwritten by episode filename"
        );
        assert!(!refreshed.metadata_locked);
    }

    #[tokio::test]
    async fn scanner_preserves_persisted_local_subtitle_indexes_when_inserting_before() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("subtitle-index-stable", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = dir.path().join("library");
        let movie = root_dir.join("Movie (2020).mkv");
        let zh = root_dir.join("Movie (2020).zh.srt");
        write_file(&movie, b"movie bytes");
        write_file(&zh, b"1\n00:00:00,000 --> 00:00:01,000\nzh\n");
        scan_library_root(&library, &root)
            .await
            .expect("initial subtitle scan");
        let before = all_items(&library, &root).await.remove(0);
        let zh_path = canonical_string(&zh);
        let zh_before = before
            .media_streams
            .iter()
            .find(|stream| stream.external_path.as_deref() == Some(zh_path.as_str()))
            .expect("zh stream")
            .index;

        // 新增一个按字母序排在 zh 前的外挂字幕并重扫：既有 zh 索引不得漂移。
        let chs = root_dir.join("Movie (2020).chs.srt");
        write_file(&chs, b"1\n00:00:00,000 --> 00:00:01,000\nchs\n");
        let stats = scan_library_root(&library, &root)
            .await
            .expect("subtitle insert rescan");
        assert_eq!(stats.file_errors, 0);
        let after = all_items(&library, &root).await.remove(0);
        let zh_after = after
            .media_streams
            .iter()
            .find(|stream| stream.external_path.as_deref() == Some(zh_path.as_str()))
            .expect("zh stream after rescan")
            .index;
        assert_eq!(
            zh_after, zh_before,
            "existing zh subtitle index must stay stable"
        );
        let chs_path = canonical_string(&chs);
        let chs_after = after
            .media_streams
            .iter()
            .find(|stream| stream.external_path.as_deref() == Some(chs_path.as_str()))
            .expect("new chs stream")
            .index;
        assert_ne!(
            chs_after, zh_after,
            "new subtitle must get a distinct index"
        );
        let external_indexes: Vec<i64> = after
            .media_streams
            .iter()
            .filter(|stream| stream.is_external)
            .map(|stream| stream.index)
            .collect();
        let unique: HashSet<i64> = external_indexes.iter().copied().collect();
        assert_eq!(external_indexes.len(), unique.len());
    }

    #[tokio::test]
    async fn scanner_keeps_locked_episode_parent_and_season_despite_conflicting_nfo() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("locked-ep-nfo-conflict", LibraryRootKind::Mixed, false, &[]).await;
        let root_dir = dir.path().join("library");
        let ep_dir = root_dir.join("Show").join("Season 1");
        let ep_path = ep_dir.join("Show.S01E02.mkv");
        let ep_nfo = ep_dir.join("Show.S01E02.nfo");
        write_file(&ep_path, b"episode bytes");
        write_file(
            &ep_nfo,
            b"<episodedetails><title>NFO Ep</title><season>1</season><episode>2</episode></episodedetails>",
        );

        scan_library_root(&library, &root)
            .await
            .expect("initial scan");
        let episode = all_items(&library, &root)
            .await
            .into_iter()
            .find(|item| item.item_type == LibraryItemType::Episode)
            .expect("episode");

        // 模拟手动 identify 锁定到虚拟剧集 TMDB 1396 的 Season 2 / Episode 5。
        let mut series_draft = NewLibraryItem::new(
            root.id,
            LibraryItemType::Series,
            "Breaking Bad",
            "virtual://series/tmdb/1396",
        );
        series_draft.tmdb_id = Some("1396".to_owned());
        series_draft.metadata_locked = true;
        let locked_series = library
            .upsert_item(&series_draft)
            .await
            .expect("upsert locked series");
        let mut season_draft = NewLibraryItem::new(
            root.id,
            LibraryItemType::Season,
            "Season 2",
            "virtual://season/tmdb/1396/2",
        );
        season_draft.parent_id = Some(locked_series.id);
        season_draft.season_number = Some(2);
        season_draft.tmdb_id = Some("1396".to_owned());
        season_draft.metadata_locked = true;
        let locked_season = library
            .upsert_item(&season_draft)
            .await
            .expect("upsert locked season");
        library
            .update_identity_locked(
                episode.id,
                &omni_storage::LibraryIdentityUpdate {
                    parent_id: Some(locked_season.id),
                    item_type: LibraryItemType::Episode,
                    title: "Locked S02E05".to_owned(),
                    sort_title: "locked s02e05".to_owned(),
                    original_title: None,
                    overview: None,
                    year: Some(2009),
                    premiere_date: None,
                    season_number: Some(2),
                    episode_number: Some(5),
                    tmdb_id: Some("1396".to_owned()),
                    imdb_id: None,
                    poster_path: None,
                    backdrop_path: None,
                    poster_url: None,
                    backdrop_url: None,
                    metadata_locked: true,
                },
            )
            .await
            .expect("lock episode");

        // 重扫：同目录冲突的 <season>1</season><episode>2</episode> NFO 绝不能改挂 parent_id 或清理锁定 Season 2。
        let stats = scan_library_root(&library, &root)
            .await
            .expect("rescan with conflicting nfo");
        assert_eq!(stats.file_errors, 0);

        let items = all_items(&library, &root).await;
        let refreshed_ep = items
            .iter()
            .find(|item| item.id == episode.id)
            .expect("locked episode must remain");
        assert_eq!(refreshed_ep.parent_id, Some(locked_season.id));
        assert_eq!(refreshed_ep.season_number, Some(2));
        assert_eq!(refreshed_ep.episode_number, Some(5));
        assert!(refreshed_ep.metadata_locked);
        assert!(
            items.iter().any(|item| item.id == locked_season.id),
            "locked Season 2 must not be pruned"
        );
        assert!(
            !items
                .iter()
                .any(|item| item.path == "virtual://season/tmdb/1396/1"),
            "conflicting NFO must not spawn Season 1 for locked episode"
        );
    }

    #[tokio::test]
    async fn scanner_keeps_space_separated_the_sample_without_year() {
        let _scan_guard = SCAN_TEST_LOCK.lock().await;
        let (dir, _database, library, root) =
            setup("space-sample-title", LibraryRootKind::Movies, false, &[]).await;
        let root_dir = dir.path().join("library");
        write_file(&root_dir.join("The Sample.mkv"), b"small movie bytes");
        write_file(&root_dir.join("Movie.2020-sample.mkv"), b"sample clip");

        scan_library_root(&library, &root)
            .await
            .expect("scan space-separated sample title");
        let items = all_items(&library, &root).await;
        assert_eq!(items.len(), 1);
        assert!(items[0].path.ends_with("The Sample.mkv"));
    }
}

#[cfg(test)]
mod path_mapping_tests {
    use super::map_remote_path;
    use omni_storage::DownloaderPathMapping;

    fn mapping(remote_prefix: &str, local_prefix: &str) -> DownloaderPathMapping {
        DownloaderPathMapping {
            remote_prefix: remote_prefix.to_owned(),
            local_prefix: local_prefix.to_owned(),
        }
    }

    #[test]
    fn map_remote_path_uses_component_boundary_longest_prefix() {
        let mappings = vec![
            mapping("/downloads", "/media"),
            mapping("/downloads/movies", "/movies"),
        ];
        assert_eq!(
            map_remote_path("/downloads/movies/a.mkv", &mappings),
            "/movies/a.mkv"
        );
        assert_eq!(
            map_remote_path("/downloads/tv/a.mkv", &mappings),
            "/media/tv/a.mkv"
        );
        assert_eq!(
            map_remote_path("/downloads2/a.mkv", &mappings),
            "/downloads2/a.mkv",
            "/downloads must not match /downloads2"
        );
        assert_eq!(map_remote_path("/other/a.mkv", &mappings), "/other/a.mkv");
        assert_eq!(map_remote_path("/downloads", &mappings), "/media");
        assert_eq!(map_remote_path("/downloads/", &mappings), "/media");

        let windows = vec![mapping("C:\\Downloads\\", "D:\\Media\\")];
        assert_eq!(
            map_remote_path("C:\\Downloads\\movies\\a.mkv", &windows),
            "D:/Media/movies/a.mkv"
        );
        assert_eq!(
            map_remote_path("C:\\Downloads2\\a.mkv", &windows),
            "C:\\Downloads2\\a.mkv"
        );

        let root = vec![mapping("/", "/local")];
        assert_eq!(
            map_remote_path("/movies/a.mkv", &root),
            "/local/movies/a.mkv"
        );
    }
}
