//! 音频标签读取与安全写回（基于纯 Rust `lofty`）。

use std::fs::{self, File, OpenOptions};
use std::io::BufReader;
use std::path::{Component, Path, PathBuf};

use lofty::config::{GlobalOptions, ParseOptions, WriteOptions, apply_global_options};
use lofty::file::{AudioFile as _, TaggedFileExt as _};
use lofty::probe::Probe;
use lofty::tag::{Accessor as _, ItemKey, Tag};

use crate::error::MusicError;
use crate::{MAX_AUDIO_FILE_BYTES, MAX_TAG_TEXT_CHARS, MAX_TAG_WRITE_BYTES, is_audio_path};

const MAX_YEAR: u16 = 9_999;
const MAX_TRACK_NUMBER: u32 = 9_999;
const READ_ALLOCATION_LIMIT: usize = 256 * 1024;
const TEMP_CREATE_ATTEMPTS: usize = 32;

/// 音频标签快照。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MusicTag {
    /// 标题。
    pub title: Option<String>,
    /// 艺术家。
    pub artist: Option<String>,
    /// 专辑。
    pub album: Option<String>,
    /// 专辑艺术家。
    pub album_artist: Option<String>,
    /// 音轨号。
    pub track: Option<u32>,
    /// 碟号。
    pub disc: Option<u32>,
    /// 年份。
    pub year: Option<u16>,
    /// 流派。
    pub genre: Option<String>,
    /// 时长（秒）。
    pub duration_secs: Option<u64>,
    /// 音频码率（kbps）。
    pub bitrate_kbps: Option<u32>,
    /// 采样率（Hz）。
    pub sample_rate_hz: Option<u32>,
    /// 是否包含封面。
    pub has_cover: bool,
}

/// 标签写回补丁；`None` 保持原值，空字符串或 0 表示清除该字段。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MusicTagPatch {
    /// 标题。
    #[serde(default)]
    pub title: Option<String>,
    /// 艺术家。
    #[serde(default)]
    pub artist: Option<String>,
    /// 专辑。
    #[serde(default)]
    pub album: Option<String>,
    /// 专辑艺术家。
    #[serde(default)]
    pub album_artist: Option<String>,
    /// 音轨号；0 清除。
    #[serde(default)]
    pub track: Option<u32>,
    /// 碟号；0 清除。
    #[serde(default)]
    pub disc: Option<u32>,
    /// 年份；0 清除。
    #[serde(default)]
    pub year: Option<u16>,
    /// 流派。
    #[serde(default)]
    pub genre: Option<String>,
}

fn validate_text(field: &str, value: &str) -> Result<Option<String>, MusicError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_TAG_TEXT_CHARS {
        return Err(MusicError::InvalidInput(format!(
            "{field} exceeds {MAX_TAG_TEXT_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(MusicError::InvalidInput(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_number(field: &str, value: u32, max: u32) -> Result<Option<u32>, MusicError> {
    if value == 0 {
        return Ok(None);
    }
    if value > max {
        return Err(MusicError::InvalidInput(format!(
            "{field} must be between 0 and {max}"
        )));
    }
    Ok(Some(value))
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    raw.chars().take(max_chars).collect()
}

fn read_text(value: Option<std::borrow::Cow<'_, str>>) -> Option<String> {
    value.map(|cow| truncate_chars(cow.as_ref(), MAX_TAG_TEXT_CHARS))
}

fn allowed_root_alias(path: &Path) -> bool {
    matches!(path.to_str(), Some("/var" | "/tmp" | "/etc"))
}

/// 校验路径的所有父目录组件不得包含用户目录链 symlink。
///
/// 仅放行 macOS 根级系统别名 `/var`、`/tmp`、`/etc`（第 1 级组件）；其下任何层级
/// 出现 symlink 都拒绝，防止通过父目录 symlink 读写外部文件。路径本身的最终组件
/// 由调用方用 `O_NOFOLLOW`/`symlink_metadata` 单独校验。
pub(crate) fn validate_parent_chain(path: &Path) -> Result<(), MusicError> {
    let components: Vec<Component<'_>> = path.components().collect();
    if components.is_empty() {
        return Ok(());
    }
    let parent_count = components.len().saturating_sub(1);
    let mut prefix = PathBuf::new();
    let mut level = 0_usize;
    for component in components.iter().take(parent_count) {
        prefix.push(component.as_os_str());
        match component {
            Component::RootDir | Component::Prefix(_) => continue,
            Component::CurDir => continue,
            Component::ParentDir => {
                return Err(MusicError::InvalidPath(
                    "path must not contain . or .. components".to_owned(),
                ));
            }
            Component::Normal(_) => {
                level = level.saturating_add(1);
                match fs::symlink_metadata(&prefix) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        if level == 1 && allowed_root_alias(&prefix) {
                            continue;
                        }
                        return Err(MusicError::InvalidPath(
                            "path must not traverse a symlinked parent directory".to_owned(),
                        ));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(MusicError::InvalidPath(format!(
                            "cannot inspect parent directory: {error}"
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// 在 Unix 上使用 `O_NOFOLLOW` 打开，并通过已打开句柄的 metadata 校验普通文件，
/// 消除 check-then-open 的符号链接跟随窗口。
pub(crate) fn open_regular_nofollow(path: &Path) -> Result<File, MusicError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            MusicError::NotFound("audio file".to_owned())
        } else {
            MusicError::InvalidPath("audio path must be a regular file".to_owned())
        }
    })?;
    let metadata = file
        .metadata()
        .map_err(|error| MusicError::Io(error.to_string()))?;
    if !metadata.is_file() {
        return Err(MusicError::InvalidPath(
            "audio path must be a regular file".to_owned(),
        ));
    }
    Ok(file)
}

/// 读取音频标签；仅接受 [`crate::AUDIO_EXTENSIONS`] 白名单内的普通文件。
///
/// 读取使用受限的 lofty 分配上限（256 KiB）并关闭封面图片加载；所有文本字段截断到
/// [`MAX_TAG_TEXT_CHARS`] 字符，避免恶意大标签放大内存。
pub(crate) fn read_tags_sync(path: &Path) -> Result<MusicTag, MusicError> {
    if !is_audio_path(path) {
        return Err(MusicError::InvalidExtension);
    }
    validate_parent_chain(path)?;
    let file = open_regular_nofollow(path)?;
    let metadata = file
        .metadata()
        .map_err(|error| MusicError::Io(error.to_string()))?;
    if metadata.len() > MAX_AUDIO_FILE_BYTES {
        return Err(MusicError::InvalidInput(
            "audio file exceeds 2 GiB read limit".to_owned(),
        ));
    }
    apply_global_options(GlobalOptions::new().allocation_limit(READ_ALLOCATION_LIMIT));
    let parse_options = ParseOptions::new().read_cover_art(false);
    let parsed = Probe::new(BufReader::new(file))
        .guess_file_type()
        .map_err(|error| MusicError::Tag(format!("failed to read audio tags: {error}")))
        .and_then(|probe| {
            probe
                .options(parse_options)
                .read()
                .map_err(|error| MusicError::Tag(format!("failed to read audio tags: {error}")))
        });
    apply_global_options(GlobalOptions::new());
    let tagged = parsed?;
    let properties = tagged.properties();
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    Ok(MusicTag {
        title: tag.and_then(|tag| read_text(tag.title())),
        artist: tag.and_then(|tag| read_text(tag.artist())),
        album: tag.and_then(|tag| read_text(tag.album())),
        album_artist: tag.and_then(|tag| {
            tag.get_string(ItemKey::AlbumArtist)
                .map(|value| truncate_chars(value, MAX_TAG_TEXT_CHARS))
        }),
        track: tag.and_then(|tag| tag.track()),
        disc: tag.and_then(|tag| tag.disk()),
        year: tag.and_then(|tag| tag.date().map(|date| date.year)),
        genre: tag.and_then(|tag| read_text(tag.genre())),
        duration_secs: Some(properties.duration().as_secs()),
        bitrate_kbps: properties
            .audio_bitrate()
            .or_else(|| properties.overall_bitrate()),
        sample_rate_hz: properties.sample_rate(),
        // 关闭封面图片全量加载后不再把图片读入内存；保留写入路径对封面的原样保留。
        has_cover: false,
    })
}

fn create_temp_file(parent: &Path) -> Result<(PathBuf, File), MusicError> {
    for _ in 0..TEMP_CREATE_ATTEMPTS {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random)
            .map_err(|error| MusicError::Io(format!("random source unavailable: {error}")))?;
        let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let name = format!(".omnipilot-tag-{}-{suffix}.tmp", std::process::id());
        let path = parent.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(MusicError::Io(error.to_string())),
        }
    }
    Err(MusicError::Io(
        "unable to create unique tag temp file".to_owned(),
    ))
}

struct TempGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// 安全写回标签：限制源文件大小、复制到同目录独占临时文件、在临时文件上写标签并
/// `sync_all` 后原子 rename 替换；失败时清理临时文件，绝不原地截断原文件。
pub(crate) fn write_tags_sync(path: &Path, patch: &MusicTagPatch) -> Result<MusicTag, MusicError> {
    if !is_audio_path(path) {
        return Err(MusicError::InvalidExtension);
    }
    validate_parent_chain(path)?;
    let source_file = open_regular_nofollow(path)?;
    let metadata = source_file
        .metadata()
        .map_err(|error| MusicError::Io(error.to_string()))?;
    if metadata.len() > MAX_TAG_WRITE_BYTES {
        return Err(MusicError::InvalidInput(
            "audio file exceeds 32 MiB tag write limit".to_owned(),
        ));
    }
    let title = patch
        .title
        .as_deref()
        .map(|value| validate_text("title", value))
        .transpose()?;
    let artist = patch
        .artist
        .as_deref()
        .map(|value| validate_text("artist", value))
        .transpose()?;
    let album = patch
        .album
        .as_deref()
        .map(|value| validate_text("album", value))
        .transpose()?;
    let album_artist = patch
        .album_artist
        .as_deref()
        .map(|value| validate_text("album_artist", value))
        .transpose()?;
    let genre = patch
        .genre
        .as_deref()
        .map(|value| validate_text("genre", value))
        .transpose()?;
    let track = patch
        .track
        .map(|value| validate_number("track", value, MAX_TRACK_NUMBER))
        .transpose()?;
    let disc = patch
        .disc
        .map(|value| validate_number("disc", value, MAX_TRACK_NUMBER))
        .transpose()?;
    let year = patch
        .year
        .map(|value| validate_number("year", u32::from(value), u32::from(MAX_YEAR)))
        .transpose()?;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (temp_path, mut temp_file) = create_temp_file(parent)?;
    let mut guard = TempGuard {
        path: temp_path.clone(),
        armed: true,
    };
    {
        let mut source_reader = source_file;
        std::io::copy(&mut source_reader, &mut temp_file)
            .map_err(|error| MusicError::Io(error.to_string()))?;
        temp_file
            .sync_all()
            .map_err(|error| MusicError::Io(error.to_string()))?;
        let _ = temp_file.set_permissions(metadata.permissions());
    }
    drop(temp_file);

    let temp_reader = File::open(&temp_path).map_err(|error| MusicError::Io(error.to_string()))?;
    let mut tagged = Probe::new(BufReader::new(temp_reader))
        .guess_file_type()
        .map_err(|error| MusicError::Tag(format!("failed to read audio tags: {error}")))?
        .read()
        .map_err(|error| MusicError::Tag(format!("failed to read audio tags: {error}")))?;
    let primary_type = tagged.file_type().primary_tag_type();
    if !tagged.contains_tag_type(primary_type) {
        tagged.insert_tag(Tag::new(primary_type));
    }
    let tag = tagged
        .primary_tag_mut()
        .ok_or_else(|| MusicError::Tag("audio file has no writable primary tag".to_owned()))?;
    if let Some(value) = title {
        match value {
            Some(value) => tag.set_title(value),
            None => tag.remove_title(),
        }
    }
    if let Some(value) = artist {
        match value {
            Some(value) => tag.set_artist(value),
            None => tag.remove_artist(),
        }
    }
    if let Some(value) = album {
        match value {
            Some(value) => tag.set_album(value),
            None => tag.remove_album(),
        }
    }
    if let Some(value) = album_artist {
        match value {
            Some(value) => {
                tag.insert_text(ItemKey::AlbumArtist, value);
            }
            None => tag.remove_key(ItemKey::AlbumArtist),
        }
    }
    if let Some(value) = genre {
        match value {
            Some(value) => tag.set_genre(value),
            None => tag.remove_genre(),
        }
    }
    if let Some(value) = track {
        match value {
            Some(value) => tag.set_track(value),
            None => tag.remove_track(),
        }
    }
    if let Some(value) = disc {
        match value {
            Some(value) => tag.set_disk(value),
            None => tag.remove_disk(),
        }
    }
    if let Some(value) = year {
        match value {
            Some(value) => {
                tag.insert_text(ItemKey::RecordingDate, format!("{value:04}"));
            }
            None => {
                tag.remove_key(ItemKey::Year);
                tag.remove_key(ItemKey::RecordingDate);
            }
        }
    }
    tagged
        .save_to_path(&temp_path, WriteOptions::default())
        .map_err(|error| MusicError::Tag(format!("failed to write audio tags: {error}")))?;
    let sync_file = OpenOptions::new()
        .write(true)
        .open(&temp_path)
        .map_err(|error| MusicError::Io(error.to_string()))?;
    sync_file
        .sync_all()
        .map_err(|error| MusicError::Io(error.to_string()))?;
    drop(sync_file);
    fs::rename(&temp_path, path).map_err(|error| MusicError::Io(error.to_string()))?;
    guard.armed = false;
    read_tags_sync(path)
}
