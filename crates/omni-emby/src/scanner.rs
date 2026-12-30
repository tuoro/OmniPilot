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

use omni_storage::{
    Chapter, LibraryItem, LibraryItemFilter, LibraryItemType, LibraryRepo, LibraryRoot,
    LibraryRootKind, Markers, MediaStream, MediaStreamType, NewLibraryItem,
};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::EmbyError;
use crate::nfo::{NfoMetadata, read_nfo_file_contained};
use crate::probe::probe_contained_file;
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
}

/// 一次有界目录遍历的结果。
struct WalkOutcome {
    canonical_root: PathBuf,
    /// Unix：根目录 inode 身份，用于清理前复核根目录未被替换。
    #[cfg(unix)]
    root_identity: crate::stream::RootIdentity,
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
        LibraryRootKind::Movies | LibraryRootKind::TvShows => {
            VIDEO_EXTENSIONS.contains(&extension) || (strm_enabled && extension == "strm")
        }
        LibraryRootKind::Music => omni_music::AUDIO_EXTENSIONS.contains(&extension),
    }
}

/// 有界迭代遍历根目录：跳过全部符号链接、对每个目录重新 canonicalize 并做
/// containment 校验，命中任一预算上限即标记 `truncated` 并停止。
fn walk_library_root(
    root_path: &Path,
    kind: LibraryRootKind,
    strm_enabled: bool,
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
            files.push(ScannedFile {
                path_string: canonical.to_string_lossy().into_owned(),
                path: canonical,
                size: i64::try_from(metadata.len()).unwrap_or(i64::MAX),
                mtime: unix_mtime(&metadata),
                is_strm: extension == "strm",
                container: extension,
            });
        }
    }

    files.sort_by(|left, right| left.path_string.cmp(&right.path_string));
    Ok(WalkOutcome {
        canonical_root,
        #[cfg(unix)]
        root_identity,
        files,
        traversal_errors,
        truncated,
    })
}

/// 文件名中的 `SxxExx` / `NxM` 剧集标记（字节区间与季/集号）。
#[derive(Debug, Clone, Copy)]
struct EpisodeMarker {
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
    Some(TvFileInfo {
        season_number: marker.season,
        episode_number: marker.episode,
        fallback_episode_title,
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

fn series_metadata(series_dir: &Path, root: &Path) -> ItemMetadata {
    #[cfg(test)]
    TVSHOW_NFO_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nfo = read_nfo_file_contained(root, &series_dir.join("tvshow.nfo")).ok();
    let directory_name = series_dir
        .file_name()
        .map(|name| clean_name(&name.to_string_lossy()))
        .unwrap_or_default();
    let mut metadata = ItemMetadata {
        title: directory_name,
        ..ItemMetadata::default()
    };
    if let Some(nfo) = nfo.as_ref() {
        if let Some(value) = non_empty(nfo.title.clone()) {
            metadata.title = value;
        }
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
    metadata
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
    series_meta: Option<&ItemMetadata>,
    canonical_root: &Path,
    allowed_hosts: &[String],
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

    let mut next_stream_index = streams
        .iter()
        .map(|stream| stream.index)
        .max()
        .map_or(0, |index| index.saturating_add(1));
    for subtitle in discover_subtitles(&file.path, canonical_root) {
        let mut stream = MediaStream::new(
            next_stream_index,
            MediaStreamType::Subtitle,
            subtitle.format.clone(),
        );
        stream.language = subtitle.language;
        stream.title = subtitle.title;
        stream.is_default = subtitle.is_default;
        stream.is_forced = subtitle.is_forced;
        stream.is_external = true;
        stream.external_path = Some(subtitle.path);
        stream.subtitle_format = Some(subtitle.format);
        streams.push(stream);
        next_stream_index = next_stream_index.saturating_add(1);
    }

    let etag = compute_etag(&file.path_string, file.size, file.mtime);

    if let Some(tv) = tv {
        let episode_nfo =
            read_nfo_file_contained(canonical_root, &directory.join(format!("{stem}.nfo"))).ok();
        let metadata = episode_metadata(episode_nfo.as_ref(), tv);
        let series = series_meta
            .cloned()
            .unwrap_or_else(|| series_metadata(&tv.series_dir, canonical_root));
        let extras = TvExtras {
            series,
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
        });
    }

    let movie_nfo = read_nfo_file_contained(canonical_root, &directory.join(format!("{stem}.nfo")))
        .ok()
        .or_else(|| read_nfo_file_contained(canonical_root, &directory.join("movie.nfo")).ok());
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
    series_metadata_cache: HashMap<PathBuf, ItemMetadata>,
    stats: ScanStats,
}

impl ScanContext<'_> {
    /// upsert 一个条目并按「不存在 → added / 内容变化 → updated」计数。
    async fn upsert(&mut self, draft: &NewLibraryItem) -> Result<i64, EmbyError> {
        let previous = self.existing.get(&draft.path).cloned();
        let item = self.library.upsert_item(draft).await?;
        match previous {
            None => self.stats.items_added = self.stats.items_added.saturating_add(1),
            Some(previous) if previous != item => {
                self.stats.items_updated = self.stats.items_updated.saturating_add(1);
            }
            Some(_) => {}
        }
        let id = item.id;
        self.seen.insert(item.path.clone());
        self.existing.insert(item.path.clone(), item);
        Ok(id)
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

async fn process_video_candidate(
    context: &mut ScanContext<'_>,
    canonical_root: &Path,
    allowed_hosts: &[String],
    file: ScannedFile,
    tv: Option<TvFileInfo>,
) -> Result<(), EmbyError> {
    let series_path = tv
        .as_ref()
        .map(|info| info.series_dir.to_string_lossy().into_owned());
    let season_path = tv
        .as_ref()
        .map(|info| info.season_dir.to_string_lossy().into_owned());

    if video_is_unchanged(
        context,
        &file,
        tv.as_ref(),
        series_path.as_deref(),
        season_path.as_deref(),
    ) {
        context.stats.skipped_unchanged = context.stats.skipped_unchanged.saturating_add(1);
        context.seen.insert(file.path_string.clone());
        if let Some(path) = &series_path {
            context.seen.insert(path.clone());
        }
        if let Some(path) = &season_path {
            context.seen.insert(path.clone());
        }
        return Ok(());
    }
    context.stats.files_scanned = context.stats.files_scanned.saturating_add(1);

    // 同一剧集目录的 tvshow.nfo 只读取/解析一次，后续集复用缓存。
    let series_meta = if let Some(info) = tv.as_ref() {
        if !context.series_metadata_cache.contains_key(&info.series_dir) {
            let series_dir = info.series_dir.clone();
            let root = canonical_root.to_path_buf();
            let metadata =
                run_blocking(move || Ok::<_, EmbyError>(series_metadata(&series_dir, &root)))
                    .await?;
            context
                .series_metadata_cache
                .insert(info.series_dir.clone(), metadata);
        }
        context.series_metadata_cache.get(&info.series_dir).cloned()
    } else {
        None
    };

    let parse_file = file.clone();
    let parse_tv = tv.clone();
    let root = canonical_root.to_path_buf();
    let hosts = allowed_hosts.to_vec();
    let outcome = run_blocking(move || {
        Ok::<_, EmbyError>(parse_video_file(
            &parse_file,
            parse_tv.as_ref(),
            series_meta.as_ref(),
            &root,
            &hosts,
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
            if let Some(path) = &series_path {
                context.seen.insert(path.clone());
            }
            if let Some(path) = &season_path {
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

    if let (Some(tv), Some(series_path), Some(season_path)) =
        (tv.as_ref(), series_path.as_deref(), season_path.as_deref())
    {
        let extras = parsed
            .tv
            .as_ref()
            .ok_or_else(|| EmbyError::Internal("missing series metadata for episode".to_owned()))?;
        let series_id = match context.series_ids.get(series_path) {
            Some(id) => *id,
            None => {
                let draft = build_series_draft(
                    context.root_id,
                    series_path,
                    &extras.series,
                    extras.series_poster_path.as_deref(),
                    extras.series_backdrop_path.as_deref(),
                );
                let id = context.upsert(&draft).await?;
                context.series_ids.insert(series_path.to_owned(), id);
                id
            }
        };
        let season_id = match context.season_ids.get(season_path) {
            Some(id) => *id,
            None => {
                let draft = build_season_draft(
                    context.root_id,
                    season_path,
                    tv.season_number,
                    extras.season_poster_path.as_deref(),
                    series_id,
                );
                let id = context.upsert(&draft).await?;
                context.season_ids.insert(season_path.to_owned(), id);
                id
            }
        };
        let draft = build_episode_draft(
            context.root_id,
            &file.path_string,
            &parsed,
            &file,
            season_id,
            tv.season_number,
            tv.episode_number,
        );
        context.upsert(&draft).await?;
        return Ok(());
    }

    let draft = build_movie_draft(context.root_id, &file.path_string, &parsed, &file);
    context.upsert(&draft).await?;
    Ok(())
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
    context.upsert(&audio).await?;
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

/// 每个根目录一把扫描互斥锁：同一根目录并发扫描以 `try_lock` 快速返回
/// [`EmbyError::ScanInProgress`]，不同根目录互不阻塞。
fn scan_root_lock(root_id: i64) -> Arc<tokio::sync::Mutex<()>> {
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

/// 扫描单个媒体库根目录并增量入库。
///
/// 根目录不存在或不可 canonicalize 时返回 [`EmbyError::Io`]；不是目录时返回
/// [`EmbyError::BadRequest`]。即使 `root.enabled == false` 也允许显式扫描。
/// 同一根目录已有扫描进行中时立即返回 [`EmbyError::ScanInProgress`]。
pub async fn scan_library_root(
    library: &LibraryRepo,
    root: &LibraryRoot,
) -> Result<ScanStats, EmbyError> {
    let lock = scan_root_lock(root.id);
    let _scan_guard = lock.try_lock().map_err(|_| EmbyError::ScanInProgress)?;

    // 先取已有条目快照，再遍历/写入：并发新增的条目不会因为快照过旧被误清理。
    let existing_items = library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root.id]),
            limit: None,
            ..LibraryItemFilter::default()
        })
        .await?;

    let root_path = crate::stream::normalize_root_path(Path::new(&root.path));
    let kind = root.kind;
    let strm_enabled = root.strm_enabled;
    let walk_root = root_path.clone();
    let walk = run_blocking(move || walk_library_root(&walk_root, kind, strm_enabled)).await?;
    let WalkOutcome {
        canonical_root,
        #[cfg(unix)]
        root_identity,
        files,
        traversal_errors,
        truncated,
    } = walk;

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
        stats: ScanStats {
            root_id: root.id,
            files_seen: u64::try_from(files.len()).unwrap_or(u64::MAX),
            errors: traversal_errors,
            traversal_errors,
            truncated,
            ..ScanStats::default()
        },
    };

    let allowed_hosts = root.strm_allowed_hosts.clone();
    for file in files {
        match kind {
            LibraryRootKind::Music => {
                process_music_candidate(&mut context, &canonical_root, file).await?;
            }
            LibraryRootKind::Movies | LibraryRootKind::TvShows => {
                let tv = if kind == LibraryRootKind::TvShows {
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
                } else {
                    None
                };
                process_video_candidate(&mut context, &canonical_root, &allowed_hosts, file, tv)
                    .await?;
            }
        }
    }

    // 清理保护：截断、目录遍历错误（如无权限子目录/子目录被替换为 symlink）、任何
    // 单文件读取/解析错误或空挂载（root 为空但库里仍有条目，典型于 NFS/SMB 挂载
    // 掉线）时绝不删除任何条目与用户播放状态。
    let empty_mount = context.seen.is_empty() && !context.existing.is_empty();
    if !context.stats.truncated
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
        let stale: Vec<String> = context
            .existing
            .keys()
            .filter(|path| !context.seen.contains(path.as_str()))
            .cloned()
            .collect();
        for path in stale {
            library.delete_item_by_path(root.id, &path).await?;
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
            "library scan skipped stale item pruning"
        );
    }

    Ok(context.stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_storage::{Database, NewLibraryRoot};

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
        assert_eq!(series.path, canonical_show);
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
        assert_eq!(season_one_item.path, canonical_season_one);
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
        assert_eq!(season_two_item.path, canonical_string(&season_two));

        let specials_item = items
            .iter()
            .find(|item| item.item_type == LibraryItemType::Season && item.season_number == Some(0))
            .expect("specials exists");
        assert_eq!(specials_item.title, "Specials");
        assert_eq!(specials_item.parent_id, Some(series.id));
        assert_eq!(specials_item.path, canonical_string(&specials));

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
}
