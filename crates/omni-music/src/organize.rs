//! 音乐文件整理：硬链接/符号链接/复制/移动，跨盘回退与安全文件名。

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::AUDIO_EXTENSIONS;
use crate::error::MusicError;
use crate::scan::{supported_audio_extension, validate_raw_path};
use crate::tag::read_tags_sync;

/// 单次整理的目标文件名最大 UTF-8 字节数（留出文件系统 255 字节余量）。
pub const MAX_FILENAME_BYTES: usize = 240;

/// 文件整理模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrganizeMode {
    /// 硬链接（跨盘回退为复制）。
    Hardlink,
    /// 符号链接（失败时回退为复制）。
    Symlink,
    /// 复制。
    Copy,
    /// 移动（跨盘回退为复制后删除源）。
    Move,
}

impl OrganizeMode {
    /// 稳定字符串表示。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hardlink => "hardlink",
            Self::Symlink => "symlink",
            Self::Copy => "copy",
            Self::Move => "move",
        }
    }
}

/// 整理请求。
#[derive(Debug, Clone)]
pub struct OrganizeRequest {
    /// 源音频文件。
    pub source: PathBuf,
    /// 目标目录。
    pub target_dir: PathBuf,
    /// 整理模式。
    pub mode: OrganizeMode,
    /// 可选目标文件名（不含路径分隔符；无扩展名时继承源扩展名）。
    pub filename: Option<String>,
}

/// 整理结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrganizeResult {
    /// 规范化后的源路径。
    pub source: String,
    /// 规范化后的目标路径。
    pub target: String,
    /// 使用的模式。
    pub mode: String,
    /// 文件字节数。
    pub bytes: u64,
    /// 是否触发了跨盘/失败回退。
    pub fallback: bool,
}

fn is_windows_reserved(stem: &str) -> bool {
    let first = stem.split('.').next().unwrap_or(stem);
    let upper = first.trim_end_matches(['.', ' ']).to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(rest) = upper.strip_prefix(prefix) {
            if rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit() && rest != "0" {
                return true;
            }
        }
    }
    false
}

fn sanitize_stem(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for character in raw.chars() {
        if character.is_control()
            || matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            )
        {
            cleaned.push('_');
        } else {
            cleaned.push(character);
        }
    }
    let cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_owned();
    if cleaned.is_empty() || cleaned.chars().all(|character| character == '_') {
        "untitled".to_owned()
    } else if is_windows_reserved(&cleaned) {
        format!("_{cleaned}")
    } else {
        cleaned
    }
}

fn truncate_stem(stem: &str, max_bytes: usize) -> String {
    if stem.len() <= max_bytes {
        return stem.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !stem.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = stem[..end].trim_end_matches(['.', ' ']).to_owned();
    if truncated.is_empty() {
        "untitled".to_owned()
    } else {
        truncated
    }
}

/// 构造安全文件名：清洗非法字符、Windows 保留名防御、按 stem 在 UTF-8 边界截断。
pub fn sanitize_audio_filename(
    raw_name: &str,
    source_extension: &str,
) -> Result<String, MusicError> {
    if raw_name.chars().any(char::is_control) {
        return Err(MusicError::InvalidInput(
            "filename must not contain control characters".to_owned(),
        ));
    }
    let source_extension = source_extension.to_ascii_lowercase();
    if !AUDIO_EXTENSIONS.contains(&source_extension.as_str()) {
        return Err(MusicError::InvalidExtension);
    }
    if raw_name.contains('/') || raw_name.contains('\\') {
        return Err(MusicError::InvalidPath(
            "filename must not contain path separators".to_owned(),
        ));
    }
    let trimmed = raw_name.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(MusicError::InvalidInput(
            "filename must not be empty".to_owned(),
        ));
    }
    let path = Path::new(trimmed);
    let (raw_stem, extension) = match path.extension().and_then(|value| value.to_str()) {
        Some(extension) => {
            let extension = extension.to_ascii_lowercase();
            if !AUDIO_EXTENSIONS.contains(&extension.as_str()) {
                return Err(MusicError::InvalidExtension);
            }
            let stem = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("untitled");
            (stem.to_owned(), extension)
        }
        None => (trimmed.to_owned(), source_extension.clone()),
    };
    let stem = sanitize_stem(&raw_stem);
    let max_stem_bytes = MAX_FILENAME_BYTES.saturating_sub(extension.len() + 1);
    let stem = truncate_stem(&stem, max_stem_bytes);
    if is_windows_reserved(&stem) {
        return Ok(format!("_{stem}.{extension}"));
    }
    Ok(format!("{stem}.{extension}"))
}

fn is_cross_device(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(18)
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(17)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
fn file_identity(metadata: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt as _;
    FileIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    }
}

#[cfg(not(unix))]
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity;

#[cfg(not(unix))]
fn file_identity(_metadata: &fs::Metadata) -> FileIdentity {
    FileIdentity
}

/// 从已打开并校验过的源句柄复制，禁止按路径二次打开，闭合源路径替换竞态。
fn copy_from_handle(source: &mut File, target: &Path) -> Result<u64, MusicError> {
    let mut target_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    let bytes = match io::copy(source, &mut target_file) {
        Ok(bytes) => bytes,
        Err(error) => {
            drop(target_file);
            let _ = fs::remove_file(target);
            return Err(MusicError::Io(error.to_string()));
        }
    };
    if let Err(error) = target_file.sync_all() {
        drop(target_file);
        let _ = fs::remove_file(target);
        return Err(MusicError::Io(error.to_string()));
    }
    Ok(bytes)
}

fn verify_linked_target(target: &Path, expected: FileIdentity) -> Result<(), MusicError> {
    let verified = crate::tag::open_regular_nofollow(target).and_then(|file| {
        let metadata = file
            .metadata()
            .map_err(|error| MusicError::Io(error.to_string()))?;
        if file_identity(&metadata) == expected {
            Ok(())
        } else {
            Err(MusicError::Conflict(
                "source changed during organize".to_owned(),
            ))
        }
    });
    if let Err(error) = verified {
        let _ = fs::remove_file(target);
        return Err(error);
    }
    Ok(())
}

fn verify_source_identity(source: &Path, expected: FileIdentity) -> Result<(), MusicError> {
    let metadata =
        fs::symlink_metadata(source).map_err(|error| MusicError::Io(error.to_string()))?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || file_identity(&metadata) != expected
    {
        return Err(MusicError::Conflict(
            "source changed during organize".to_owned(),
        ));
    }
    Ok(())
}

fn make_symlink(source: &Path, target: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source, target)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(source, target)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (source, target);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlink is unsupported on this platform",
        ))
    }
}

fn default_filename(source: &Path) -> Result<String, MusicError> {
    let extension = supported_audio_extension(source).ok_or(MusicError::InvalidExtension)?;
    let tags = read_tags_sync(source).ok();
    let stem = tags
        .as_ref()
        .and_then(
            |tags| match (tags.artist.as_deref(), tags.title.as_deref()) {
                (Some(artist), Some(title)) => Some(format!("{artist} - {title}")),
                (None, Some(title)) => Some(title.to_owned()),
                _ => None,
            },
        )
        .unwrap_or_else(|| {
            source
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("untitled")
                .to_owned()
        });
    let safe_stem = sanitize_stem(&stem);
    sanitize_audio_filename(&format!("{safe_stem}.{extension}"), &extension)
}

/// 同步整理实现；调用方必须持有文件 I/O 信号量并运行在 blocking 线程。
pub(crate) fn organize_sync(request: &OrganizeRequest) -> Result<OrganizeResult, MusicError> {
    validate_raw_path(&request.source)?;
    validate_raw_path(&request.target_dir)?;
    // 先检查父目录链（含所有用户目录层级），再做 canonicalize/创建目录，避免
    // 通过父目录 symlink 读写外部文件。
    crate::tag::validate_parent_chain(&request.source)?;
    crate::tag::validate_parent_chain(&request.target_dir)?;
    let source = fs::canonicalize(&request.source).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            MusicError::NotFound("source audio file".to_owned())
        } else {
            MusicError::InvalidPath(format!("invalid source path: {error}"))
        }
    })?;
    let source_meta = fs::symlink_metadata(&request.source)?;
    if source_meta.file_type().is_symlink() || !source_meta.is_file() {
        return Err(MusicError::InvalidPath(
            "source must be a regular audio file (symlinks rejected)".to_owned(),
        ));
    }
    let source_extension =
        supported_audio_extension(&source).ok_or(MusicError::InvalidExtension)?;
    let mut source_handle = crate::tag::open_regular_nofollow(&source)?;
    let source_metadata = source_handle
        .metadata()
        .map_err(|error| MusicError::Io(error.to_string()))?;
    if !source_metadata.is_file() {
        return Err(MusicError::InvalidPath(
            "source must be a regular audio file".to_owned(),
        ));
    }
    let source_identity = file_identity(&source_metadata);
    // 与 canonicalize 前取得的路径元数据比对，拒绝 open 前被替换的源文件。
    if file_identity(&source_meta) != source_identity {
        return Err(MusicError::Conflict(
            "source changed during organize".to_owned(),
        ));
    }
    let bytes = source_metadata.len();
    if request.target_dir.exists() {
        let meta = fs::symlink_metadata(&request.target_dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(MusicError::InvalidPath(
                "target_dir must be a real directory".to_owned(),
            ));
        }
    } else {
        fs::create_dir_all(&request.target_dir)?;
    }
    let target_dir = fs::canonicalize(&request.target_dir)?;
    // 双向重叠检测：源在目标内（含同目录）或目标在源内都拒绝。
    if source.starts_with(&target_dir) || target_dir.starts_with(&source) {
        return Err(MusicError::Conflict(
            "source and target directories must not overlap".to_owned(),
        ));
    }
    let filename = match request.filename.as_deref() {
        Some(raw) => sanitize_audio_filename(raw, &source_extension)?,
        None => default_filename(&source)?,
    };
    let target = target_dir.join(&filename);
    if target.exists() || fs::symlink_metadata(&target).is_ok() {
        return Err(MusicError::Conflict(
            "target file already exists".to_owned(),
        ));
    }
    let mut fallback = false;
    match request.mode {
        OrganizeMode::Hardlink => match fs::hard_link(&source, &target) {
            Ok(()) => verify_linked_target(&target, source_identity)?,
            Err(error) if is_cross_device(&error) => {
                fallback = true;
                copy_from_handle(&mut source_handle, &target)?;
            }
            Err(error) => return Err(MusicError::Io(error.to_string())),
        },
        OrganizeMode::Copy => {
            copy_from_handle(&mut source_handle, &target)?;
        }
        OrganizeMode::Move => match fs::hard_link(&source, &target) {
            Ok(()) => {
                verify_linked_target(&target, source_identity)?;
                if let Err(error) = verify_source_identity(&source, source_identity) {
                    let _ = fs::remove_file(&target);
                    return Err(error);
                }
                fs::remove_file(&source)?;
            }
            Err(error) if is_cross_device(&error) => {
                fallback = true;
                copy_from_handle(&mut source_handle, &target)?;
                if let Err(error) = verify_source_identity(&source, source_identity) {
                    let _ = fs::remove_file(&target);
                    return Err(error);
                }
                fs::remove_file(&source)?;
            }
            Err(error) => return Err(MusicError::Io(error.to_string())),
        },
        OrganizeMode::Symlink => match make_symlink(&source, &target) {
            Ok(()) => {}
            Err(_) => {
                fallback = true;
                copy_from_handle(&mut source_handle, &target)?;
            }
        },
    }
    Ok(OrganizeResult {
        source: source.to_string_lossy().into_owned(),
        target: target.to_string_lossy().into_owned(),
        mode: request.mode.as_str().to_owned(),
        bytes,
        fallback,
    })
}
