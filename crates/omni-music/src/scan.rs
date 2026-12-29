//! 有界目录扫描（严格 canonicalized root、拒绝符号链接越狱与 `..` 穿越）。

use std::path::{Path, PathBuf};

use crate::error::MusicError;
use crate::tag::{MusicTag, read_tags_sync};
use crate::{
    AUDIO_EXTENSIONS, MAX_AUDIO_FILE_BYTES, MAX_SCAN_DIRS, MAX_SCAN_ENTRIES, MAX_SCAN_FILES,
    MAX_SCAN_TAG_TEXT_BYTES, is_audio_path,
};

const MAX_SCAN_DEPTH: usize = 64;

/// 扫描到的单个音频文件。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScannedAudioFile {
    /// 规范化后的绝对路径。
    pub path: String,
    /// 相对扫描根的路径（`/` 分隔）。
    pub relative_path: String,
    /// 文件大小（字节）。
    pub size_bytes: u64,
    /// 标签快照；读取失败时为默认值。
    pub tags: MusicTag,
    /// 标签读取失败原因（成功时为 `None`）。
    pub tag_read_error: Option<String>,
}

/// 目录扫描结果。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScanResult {
    /// 规范化后的扫描根。
    pub root: String,
    /// 扫描到的音频文件（最多 [`MAX_SCAN_FILES`] 个）。
    pub files: Vec<ScannedAudioFile>,
    /// 实际返回的文件数。
    pub total_files: usize,
    /// 是否因达到单次上限而截断。
    pub truncated: bool,
    /// 跳过的非音频/符号链接/越界条目数。
    pub skipped: usize,
    /// 已纳入结果的标签文本总字节数（受 2 MiB 硬预算约束）。
    pub tag_text_bytes: usize,
}

fn estimate_tag_bytes(tags: &MusicTag, error: Option<&str>) -> usize {
    [
        tags.title.as_deref(),
        tags.artist.as_deref(),
        tags.album.as_deref(),
        tags.album_artist.as_deref(),
        tags.genre.as_deref(),
        error,
    ]
    .into_iter()
    .flatten()
    .map(str::len)
    .sum()
}

fn has_parent_component(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    })
}

/// 拒绝包含 `.`/`..` 的原始输入路径，避免在 canonicalize 前被解析到根外。
pub(crate) fn validate_raw_path(path: &Path) -> Result<(), MusicError> {
    if path.as_os_str().is_empty() {
        return Err(MusicError::InvalidPath("path must not be empty".to_owned()));
    }
    if path.to_string_lossy().chars().any(char::is_control) {
        return Err(MusicError::InvalidPath(
            "path must not contain control characters".to_owned(),
        ));
    }
    if has_parent_component(path) {
        return Err(MusicError::InvalidPath(
            "path must not contain . or .. components".to_owned(),
        ));
    }
    Ok(())
}

fn relative_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// 同步扫描实现；调用方必须持有文件 I/O 信号量并运行在 blocking 线程。
pub(crate) fn scan_directory_sync(root: &Path, max_files: usize) -> Result<ScanResult, MusicError> {
    validate_raw_path(root)?;
    let canonical_root = std::fs::canonicalize(root)
        .map_err(|error| MusicError::InvalidPath(format!("invalid scan root: {error}")))?;
    let root_meta = std::fs::metadata(&canonical_root)?;
    if !root_meta.is_dir() {
        return Err(MusicError::InvalidPath(
            "scan root must be a directory".to_owned(),
        ));
    }
    let limit = max_files.clamp(1, MAX_SCAN_FILES);
    let mut files = Vec::new();
    let mut skipped = 0_usize;
    let mut truncated = false;
    let mut tag_text_bytes = 0_usize;
    let mut entries_seen = 0_usize;
    let mut dirs_seen = 0_usize;
    let mut stack: Vec<(PathBuf, usize)> = vec![(canonical_root.clone(), 0)];
    while let Some((directory, depth)) = stack.pop() {
        if depth > MAX_SCAN_DEPTH || dirs_seen >= MAX_SCAN_DIRS {
            skipped = skipped.saturating_add(1);
            truncated = true;
            continue;
        }
        dirs_seen = dirs_seen.saturating_add(1);
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => {
                skipped = skipped.saturating_add(1);
                continue;
            }
        };
        let mut collected: Vec<_> = Vec::new();
        for entry in entries {
            entries_seen = entries_seen.saturating_add(1);
            if entries_seen > MAX_SCAN_ENTRIES {
                truncated = true;
                break;
            }
            if let Ok(entry) = entry {
                collected.push(entry);
            }
        }
        collected.sort_by_key(|entry| entry.file_name());
        for entry in collected {
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => {
                    skipped = skipped.saturating_add(1);
                    continue;
                }
            };
            if file_type.is_symlink() {
                skipped = skipped.saturating_add(1);
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                // 目录本身也做 canonicalize 校验，防止挂载点/竞态越狱。
                match std::fs::canonicalize(&path) {
                    Ok(canonical) if canonical.starts_with(&canonical_root) => {
                        if dirs_seen.saturating_add(stack.len()) >= MAX_SCAN_DIRS {
                            truncated = true;
                            break;
                        }
                        stack.push((canonical, depth + 1));
                    }
                    _ => skipped = skipped.saturating_add(1),
                }
                continue;
            }
            if !file_type.is_file() || !is_audio_path(&path) {
                skipped = skipped.saturating_add(1);
                continue;
            }
            if files.len() >= limit {
                truncated = true;
                break;
            }
            let canonical = match std::fs::canonicalize(&path) {
                Ok(canonical) if canonical.starts_with(&canonical_root) => canonical,
                _ => {
                    skipped = skipped.saturating_add(1);
                    continue;
                }
            };
            let metadata = match std::fs::metadata(&canonical) {
                Ok(metadata) if metadata.is_file() => metadata,
                _ => {
                    skipped = skipped.saturating_add(1);
                    continue;
                }
            };
            if metadata.len() > MAX_AUDIO_FILE_BYTES {
                skipped = skipped.saturating_add(1);
                continue;
            }
            let (tags, tag_read_error) = match read_tags_sync(&canonical) {
                Ok(tags) => (tags, None),
                Err(error) => (
                    MusicTag::default(),
                    Some(truncate_error(&error.to_string())),
                ),
            };
            let estimated = estimate_tag_bytes(&tags, tag_read_error.as_deref());
            if tag_text_bytes.saturating_add(estimated) > MAX_SCAN_TAG_TEXT_BYTES {
                truncated = true;
                break;
            }
            tag_text_bytes = tag_text_bytes.saturating_add(estimated);
            files.push(ScannedAudioFile {
                relative_path: relative_display(&canonical_root, &canonical),
                path: canonical.to_string_lossy().into_owned(),
                size_bytes: metadata.len(),
                tags,
                tag_read_error,
            });
        }
        if truncated {
            break;
        }
    }
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let total_files = files.len();
    Ok(ScanResult {
        root: canonical_root.to_string_lossy().into_owned(),
        files,
        total_files,
        truncated,
        skipped,
        tag_text_bytes,
    })
}

fn truncate_error(message: &str) -> String {
    message.chars().take(256).collect()
}

/// 白名单校验辅助：返回小写扩展名（仅用于测试/整理）。
#[must_use]
pub fn supported_audio_extension(path: &Path) -> Option<String> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    AUDIO_EXTENSIONS
        .contains(&extension.as_str())
        .then_some(extension)
}
