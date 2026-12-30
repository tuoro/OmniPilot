//! 音频标签读取与安全写回（基于纯 Rust `lofty`）。

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lofty::config::{GlobalOptions, ParseOptions, WriteOptions, apply_global_options};
use lofty::error::ErrorKind;
use lofty::file::{AudioFile as _, FileType, TaggedFile, TaggedFileExt as _};
use lofty::picture::PictureType;
use lofty::probe::Probe;
use lofty::tag::{Accessor as _, ItemKey, Tag, TagType};

use crate::error::MusicError;
use crate::{
    MAX_AUDIO_FILE_BYTES, MAX_COVER_BYTES, MAX_TAG_TEXT_CHARS, MAX_TAG_WRITE_BYTES, is_audio_path,
};

const MAX_YEAR: u16 = 9_999;
const MAX_TRACK_NUMBER: u32 = 9_999;
const READ_ALLOCATION_LIMIT: usize = 256 * 1024;
/// 封面读取/写回的 lofty 单项/整块分配上限：2 MiB 原图 + Vorbis base64 约 2.67 MiB 及容器头开销。
/// 只在单次 `read_cover_sync` 与 `write_tags_sync` 的解析窗口生效，由 [`GlobalOptionsGuard`]
/// 恢复默认值。
const COVER_READ_ALLOCATION_LIMIT: usize = 3 * 1024 * 1024;
/// 单次封面读取从文件累计读取的字节上限：容纳 2 MiB 原图、Vorbis base64 膨胀与容器/其他
/// 标签开销；同时阻断流式 ID3v2 APIC 绕过单项分配上限、以及多封面累计导致的内存放大。
const COVER_READ_TOTAL_BUDGET: u64 = 4 * 1024 * 1024;
/// `read_tags_sync` 的基础实际读取预算。预检会额外返回一个不超过
/// [`COVER_READ_ALLOCATION_LIMIT`] 的 allowance，用于抵消 lofty 在
/// `read_cover_art(false)` 下仍会顺序读过的 APIC 帧 / Vorbis 注释块（含 base64 封面）。
/// 因而无封面载荷的恶意超大帧（如 64 MiB PRIV）会在 2 MiB 处被立即截断。
const TAG_READ_TOTAL_BUDGET: u64 = 2 * 1024 * 1024;
const TEMP_CREATE_ATTEMPTS: usize = 32;

/// 容器预检的递归/数量上限与逻辑读取预算。
const MP4_MAX_DEPTH: usize = 16;
const MP4_MAX_BOXES: usize = 4096;
const MP4_MAX_SAMPLE_ENTRIES: usize = 128;
const MAX_ID3V2_TAGS: usize = 8;
const MAX_ID3V2_FRAMES: usize = 4096;
/// 单个 Opus 注释包最多扫描的 Ogg 页数。lofty 写出的页每页最多 32*255 字节，
/// 2 MiB 封面 base64 后约 2.67 MiB（约 335 页），两张封面的既有回归用例约 670 页，
/// 因此这里留出足够余量，同时用读取预算限制总工作量。
const OGG_MAX_PAGES: usize = 4096;
const FLAC_MAX_BLOCKS: usize = 256;
const CONTAINER_PRECHECK_BUDGET: u64 = 16 * 1024 * 1024;
/// 单个 Vorbis 注释头的最大条目数；先于 lofty 分配 `Vec::with_capacity` 拒绝。
const MAX_VORBIS_COMMENTS: usize = 2048;
/// Vorbis vendor 字符串的防御性上限；正常编码器字符串远小于该值。
const MAX_VORBIS_VENDOR_BYTES: usize = 64 * 1024;
const OGG_ID_PREFIX_CAP: usize = 32;
const OGG_COMMENT_PREFIX_CAP: usize = MAX_VORBIS_VENDOR_BYTES + 32;
const OGG_SETUP_PREFIX_CAP: usize = 16;
const OGG_HEADER_PACKET_CAP: u64 = 256 * 1024;
/// Vorbis/Opus 注释包（含 base64 封面）上限：2 MiB 原图 base64 后约 2.67 MiB。
const OGG_COMMENT_PACKET_CAP: u64 = COVER_READ_ALLOCATION_LIMIT as u64;
const FLAC_COMMENT_PREFIX_CAP: usize = MAX_VORBIS_VENDOR_BYTES + 16;

#[derive(Debug)]
enum PrecheckError {
    InvalidMp4,
    InvalidOgg,
    InvalidFlac,
    InvalidId3v2,
    InvalidOpusHeader,
    InvalidVorbisComments,
    VendorTooLong,
    TooManyVorbisComments,
    CoverTooLarge,
    Io(String),
}

impl From<PrecheckError> for MusicError {
    fn from(error: PrecheckError) -> Self {
        match error {
            PrecheckError::InvalidMp4 => {
                MusicError::Tag("invalid mp4 container structure".to_owned())
            }
            PrecheckError::InvalidOgg => {
                MusicError::Tag("invalid ogg container structure".to_owned())
            }
            PrecheckError::InvalidFlac => {
                MusicError::Tag("invalid flac container structure".to_owned())
            }
            PrecheckError::InvalidId3v2 => {
                MusicError::Tag("invalid id3v2 tag structure".to_owned())
            }
            PrecheckError::InvalidOpusHeader => MusicError::Tag("invalid opus header".to_owned()),
            PrecheckError::InvalidVorbisComments => {
                MusicError::Tag("invalid vorbis comment header".to_owned())
            }
            PrecheckError::VendorTooLong => {
                MusicError::Tag("vorbis vendor string too long".to_owned())
            }
            PrecheckError::TooManyVorbisComments => {
                MusicError::InvalidInput("too many vorbis comments".to_owned())
            }
            PrecheckError::CoverTooLarge => cover_tag_too_large_error(),
            PrecheckError::Io(message) => MusicError::Io(message),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OggFormat {
    Vorbis,
    Opus,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mp4Scope {
    TopLevel,
    Normal,
    IlstChildren,
    IlstItemChildren,
}

/// 预检期间的有界随机读取器：所有读取都按绝对偏移进行并计入读取预算。
struct PrecheckIo<'a> {
    file: &'a mut File,
    file_len: u64,
    consumed: u64,
}

impl<'a> PrecheckIo<'a> {
    fn new(file: &'a mut File) -> Result<Self, PrecheckError> {
        let file_len = file
            .metadata()
            .map_err(|error| PrecheckError::Io(error.to_string()))?
            .len();
        Ok(Self {
            file,
            file_len,
            consumed: 0,
        })
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), ()> {
        let len = buf.len() as u64;
        let Some(end) = offset.checked_add(len) else {
            return Err(());
        };
        if end > self.file_len {
            return Err(());
        }
        if self.consumed.saturating_add(len) > CONTAINER_PRECHECK_BUDGET {
            return Err(());
        }
        self.file.seek(SeekFrom::Start(offset)).map_err(|_| ())?;
        self.file.read_exact(buf).map_err(|_| ())?;
        self.consumed = self.consumed.saturating_add(len);
        Ok(())
    }
}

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

/// 按需读取的专辑封面；`mime` 只来自真实文件头魔数嗅探。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicCover {
    /// 嗅探得到的 MIME 类型（仅 `image/jpeg`、`image/png`、`image/webp`、`image/gif`）。
    pub mime: &'static str,
    /// 原始图片字节。
    pub bytes: Vec<u8>,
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

/// 拒绝 UNC/设备路径（组件级：Windows 放行 `Prefix::VerbatimDisk`，仅拒绝
/// `UNC`、`VerbatimUNC`、`DeviceNS` 及非 VerbatimDisk 的 `\\`/`//` 原始前缀）。
fn is_unc_or_device_path(path: &Path) -> bool {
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

/// 校验路径的所有父目录组件不得包含用户目录链 symlink。
///
/// 仅放行 macOS 根级系统别名 `/var`、`/tmp`、`/etc`（第 1 级组件）；其下任何层级
/// 出现 symlink 都拒绝，防止通过父目录 symlink 读写外部文件。路径本身的最终组件
/// 由调用方用 `O_NOFOLLOW`/`symlink_metadata` 单独校验。
pub(crate) fn validate_parent_chain(path: &Path) -> Result<(), MusicError> {
    if is_unc_or_device_path(path) {
        return Err(MusicError::InvalidPath(
            "UNC and device paths are not allowed".to_owned(),
        ));
    }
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

/// 在 Unix 上使用 `O_NOFOLLOW | O_NONBLOCK` 打开，并通过已打开句柄的 metadata 校验普通文件，
/// 消除 check-then-open 的符号链接跟随窗口；`O_NONBLOCK` 同时避免 `mkfifo` 命名管道在
/// `open()` 阶段阻塞文件 I/O 信号量。Windows 上使用 `FILE_FLAG_OPEN_REPARSE_POINT` 并校验
/// 重解析点属性，拒绝最终组件的 symlink/junction。
pub(crate) fn open_regular_nofollow(path: &Path) -> Result<File, MusicError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        let link_metadata = fs::symlink_metadata(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                MusicError::NotFound("audio file".to_owned())
            } else {
                MusicError::InvalidPath("audio path must be a regular file".to_owned())
            }
        })?;
        if link_metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(MusicError::InvalidPath(
                "audio path must be a regular file".to_owned(),
            ));
        }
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
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(MusicError::InvalidPath(
                "audio path must be a regular file".to_owned(),
            ));
        }
    }
    if !metadata.is_file() {
        return Err(MusicError::InvalidPath(
            "audio path must be a regular file".to_owned(),
        ));
    }
    Ok(file)
}

/// RAII 守卫：把 lofty 的线程局部全局配置恢复为默认值，覆盖提前返回与 panic 路径。
struct GlobalOptionsGuard;

impl GlobalOptionsGuard {
    fn apply(options: GlobalOptions) -> Self {
        apply_global_options(options);
        Self
    }
}

impl Drop for GlobalOptionsGuard {
    fn drop(&mut self) {
        apply_global_options(GlobalOptions::new());
    }
}

/// 读取路径共用的安全打开流程：扩展名白名单、父目录 symlink 拒绝、`O_NOFOLLOW`
/// 打开、常规文件校验与 2 GiB 文件大小上限。
fn open_readable_audio_file(path: &Path) -> Result<File, MusicError> {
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
    Ok(file)
}

/// 有界读取适配器：限制单次解析累计从文件读取的字节数，命中预算后以 I/O 错误中止，
/// 用于兜底 lofty 中不经过 `allocation_limit` 的流式读取（如 MP3 的 ID3v2 APIC）。
struct BoundedReader<R> {
    inner: R,
    budget: u64,
    consumed: u64,
    exceeded: Arc<AtomicBool>,
}

impl<R> BoundedReader<R> {
    fn new(inner: R, budget: u64) -> (Self, Arc<AtomicBool>) {
        let exceeded = Arc::new(AtomicBool::new(false));
        (
            Self {
                inner,
                budget,
                consumed: 0,
                exceeded: Arc::clone(&exceeded),
            },
            exceeded,
        )
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.consumed >= self.budget {
            self.exceeded.store(true, Ordering::Relaxed);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "cover read budget exceeded",
            ));
        }
        let remaining = usize::try_from(self.budget - self.consumed).unwrap_or(usize::MAX);
        let limit = buf.len().min(remaining);
        let read = self.inner.read(&mut buf[..limit])?;
        self.consumed += read as u64;
        Ok(read)
    }
}

impl<R: Seek> Seek for BoundedReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// 解析文件开头 ID3v2 header 的 syncsafe 标签大小（不含 10 字节 header）。
fn parse_id3v2_size(header: &[u8]) -> Option<usize> {
    if header.len() < 10 || !header.starts_with(b"ID3") {
        return None;
    }
    let size_bytes = &header[6..10];
    if size_bytes.iter().any(|byte| byte & 0x80 != 0) {
        return None;
    }
    Some(
        (usize::from(size_bytes[0]) << 21)
            | (usize::from(size_bytes[1]) << 14)
            | (usize::from(size_bytes[2]) << 7)
            | usize::from(size_bytes[3]),
    )
}

/// ID3v2 标签的总字节数（10 字节 header + 声明的 syncsafe body + footer）。
///
/// ID3v2.3 与 ID3v2.4 的 footer flag（`0x10`）都按 lofty 的判定各追加 10 字节。
fn id3v2_total_bytes(header: &[u8]) -> Option<u64> {
    let body = parse_id3v2_size(header)?;
    let footer = if header.get(3).is_some_and(|major| matches!(*major, 3 | 4))
        && header.get(5).is_some_and(|flags| flags & 0x10 != 0)
    {
        10_u64
    } else {
        0_u64
    };
    10_u64.checked_add(body as u64)?.checked_add(footer)
}

/// 读取连续前导 ID3v2 标签声明的总字节数（最多 [`MAX_ID3V2_TAGS`] 个），并把文件指针复位。
///
/// 这里只读取每个标签的 10 字节 header，不读取 body；声明的长度可以超过文件实际长度，
/// 以便 `read_cover_sync` 在进入 lofty 之前就对超大标签返回 422。
fn leading_id3v2_total_bytes(file: &mut File) -> Result<u64, MusicError> {
    let file_len = file
        .metadata()
        .map_err(|error| MusicError::Io(error.to_string()))?
        .len();
    let mut total = 0_u64;
    let mut offset = 0_u64;
    let mut tags = 0_usize;
    while tags < MAX_ID3V2_TAGS && offset.saturating_add(10) <= file_len {
        let mut header = [0_u8; 10];
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| MusicError::Io(error.to_string()))?;
        file.read_exact(&mut header)
            .map_err(|error| MusicError::Io(error.to_string()))?;
        if !header.starts_with(b"ID3") {
            break;
        }
        let Some(tag_total) = id3v2_total_bytes(&header) else {
            break;
        };
        total = total.saturating_add(tag_total);
        offset = offset.saturating_add(tag_total);
        tags += 1;
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|error| MusicError::Io(error.to_string()))?;
    Ok(total)
}

/// 共用 Probe 流程；`max_junk_bytes` 保持 lofty 默认 1024 的有界搜索窗口。
fn probe_audio_file<R: Read + Seek>(
    reader: R,
    parse_options: ParseOptions,
) -> Result<TaggedFile, lofty::error::LoftyError> {
    Probe::new(reader)
        .guess_file_type()?
        .options(parse_options)
        .read()
}

fn cover_tag_too_large_error() -> MusicError {
    MusicError::InvalidInput(format!(
        "cover image exceeds {MAX_COVER_BYTES} bytes limit or audio tag data is too large"
    ))
}

/// 以 lofty `Probe::guess_file_type()` 的最终判定为准，并只放行白名单容器类型。
///
/// 这里绝不按扩展名或固定偏移猜测容器；`Speex`/`Ape`/`Aac`/`Mpc`/`Aiff`/`WavPack`/
/// `Custom` 以及 `None` 一律在进入 lofty 解析器之前拒绝。
fn detect_audio_file_type(file: &mut File) -> Result<FileType, MusicError> {
    let probe = Probe::new(BufReader::new(&mut *file))
        .guess_file_type()
        .map_err(|error| MusicError::Tag(format!("failed to read audio tags: {error}")))?;
    let file_type = probe.file_type();
    drop(probe);
    match file_type {
        Some(
            file_type @ (FileType::Mp4
            | FileType::Flac
            | FileType::Mpeg
            | FileType::Opus
            | FileType::Vorbis
            | FileType::Wav),
        ) => Ok(file_type),
        _ => Err(MusicError::Tag("unsupported audio container".to_owned())),
    }
}

/// 在进入 lofty 前按 `FileType` 分派有界结构预检，成功后把文件指针复位到开头，
/// 返回 `read_tags_sync` 可额外使用的读取 allowance（只覆盖 lofty 在关闭封面加载时
/// 仍会顺序读过的原始封面载荷，最多 [`COVER_READ_ALLOCATION_LIMIT`]）。
///
/// 该预检覆盖 lofty 0.24 中会 panic/大额预分配的结构：
/// - MP4 所有作用域（含顶层与 `mdat`）一律要求标准 8 字节头且 `size32 >= 8`，
///   禁止 `size32 == 0/1`（64 位扩展长度或延伸至文件尾）；`----` 仅允许出现在
///   `ilst` 子项中，且其内部只允许 `mean`/`name`/`data` 叶子 atom；不足 8 字节的
///   `meta` 拒绝；`stsd` 的每个 sample entry 及 `mp4a`/`fLaC`/`alac` 会再次
///   `next()` 的子 atom 位置都要求有界且不含 `----`；
/// - Ogg 全部 Vorbis 头包（含 setup 包）/Opus 头包与注释包、声道数与注释条目数；
/// - FLAC 的 ID3v2 前缀（含 v2.3/v2.4 footer）、每个 metadata block 与注释条目数；
/// - MPEG/FLAC 的连续 ID3v2 标签总长度（封面读取预算）与 APIC 载荷 allowance。
fn precheck_container(file: &mut File, read_cover: bool) -> Result<u64, MusicError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|error| MusicError::Io(error.to_string()))?;
    let file_type = detect_audio_file_type(file)?;
    file.seek(SeekFrom::Start(0))
        .map_err(|error| MusicError::Io(error.to_string()))?;
    let result = {
        let mut io = PrecheckIo::new(file)?;
        match file_type {
            FileType::Mp4 => precheck_mp4(&mut io).map(|()| 0_u64),
            FileType::Flac => precheck_flac(&mut io, read_cover),
            FileType::Vorbis => precheck_ogg(&mut io, OggFormat::Vorbis, read_cover),
            FileType::Opus => precheck_ogg(&mut io, OggFormat::Opus, read_cover),
            FileType::Mpeg => precheck_mpeg(&mut io, read_cover),
            FileType::Wav => Ok(0_u64),
            _ => Err(PrecheckError::Io("unsupported audio container".to_owned())),
        }
    };
    file.seek(SeekFrom::Start(0))
        .map_err(|error| MusicError::Io(error.to_string()))?;
    result.map_err(MusicError::from)
}

/// 连续跳过前导 ID3v2 标签（最多 [`MAX_ID3V2_TAGS`] 个），返回
/// `(total_id3v2_bytes, next_offset)`；任何结构错误或超过上限都返回 `Err(())`。
fn skip_leading_id3v2(io: &mut PrecheckIo<'_>) -> Result<(u64, u64), ()> {
    let mut total = 0_u64;
    let mut offset = 0_u64;
    let mut tags = 0_usize;
    loop {
        if tags >= MAX_ID3V2_TAGS {
            if io.file_len.saturating_sub(offset) >= 10 {
                let mut header = [0_u8; 10];
                if io.read_exact_at(offset, &mut header).is_ok() && header.starts_with(b"ID3") {
                    return Err(());
                }
            }
            break;
        }
        if io.file_len.saturating_sub(offset) < 10 {
            break;
        }
        let mut header = [0_u8; 10];
        io.read_exact_at(offset, &mut header)?;
        if !header.starts_with(b"ID3") {
            break;
        }
        let tag_total = id3v2_total_bytes(&header).ok_or(())?;
        let next = offset.checked_add(tag_total).ok_or(())?;
        if next > io.file_len {
            return Err(());
        }
        total = total.checked_add(tag_total).ok_or(())?;
        offset = next;
        tags += 1;
    }
    Ok((total, offset))
}

/// 预检 MPEG/ID3v2 前导链：`read_cover` 下限制全部 ID3v2 标签总长度；并扫描 APIC 帧
/// 总大小作为 `read_tags_sync` 的额外读取 allowance（lofty 关闭封面加载后仍会顺序读过 APIC）。
fn precheck_mpeg(io: &mut PrecheckIo<'_>, read_cover: bool) -> Result<u64, PrecheckError> {
    let mut total_id3v2 = 0_u64;
    let mut allowance = 0_u64;
    let mut offset = 0_u64;
    let mut tags = 0_usize;
    loop {
        if tags >= MAX_ID3V2_TAGS {
            if io.file_len.saturating_sub(offset) >= 10 {
                let mut header = [0_u8; 10];
                if io.read_exact_at(offset, &mut header).is_ok() && header.starts_with(b"ID3") {
                    return Err(PrecheckError::InvalidId3v2);
                }
            }
            break;
        }
        if io.file_len.saturating_sub(offset) < 10 {
            break;
        }
        let mut header = [0_u8; 10];
        io.read_exact_at(offset, &mut header)
            .map_err(|()| PrecheckError::InvalidId3v2)?;
        if !header.starts_with(b"ID3") {
            break;
        }
        let tag_total = id3v2_total_bytes(&header).ok_or(PrecheckError::InvalidId3v2)?;
        let next = offset
            .checked_add(tag_total)
            .ok_or(PrecheckError::InvalidId3v2)?;
        if next > io.file_len {
            return Err(PrecheckError::InvalidId3v2);
        }
        total_id3v2 = total_id3v2
            .checked_add(tag_total)
            .ok_or(PrecheckError::InvalidId3v2)?;
        if read_cover && total_id3v2 > COVER_READ_ALLOCATION_LIMIT as u64 {
            return Err(PrecheckError::CoverTooLarge);
        }
        let body_size = parse_id3v2_size(&header).ok_or(PrecheckError::InvalidId3v2)?;
        allowance = allowance.saturating_add(scan_id3v2_apic_bytes(
            io,
            offset + 10,
            body_size as u64,
            header[3],
        ));
        offset = next;
        tags += 1;
    }
    Ok(allowance.min(COVER_READ_ALLOCATION_LIMIT as u64))
}

/// 只读 ID3v2 帧头，累加 APIC/PIC 帧的总字节数；遇到填充或畸形帧头即停止扫描。
fn scan_id3v2_apic_bytes(
    io: &mut PrecheckIo<'_>,
    body_start: u64,
    body_size: u64,
    major: u8,
) -> u64 {
    let tag_end = body_start.saturating_add(body_size);
    let (header_len, id_len) = match major {
        2 => (6_u64, 3_usize),
        3 | 4 => (10_u64, 4_usize),
        _ => return 0,
    };
    let mut allowance = 0_u64;
    let mut pos = body_start;
    let mut frames = 0_usize;
    while frames < MAX_ID3V2_FRAMES && pos.saturating_add(header_len) <= tag_end {
        let mut header = [0_u8; 10];
        let header_slice = &mut header[..header_len as usize];
        if io.read_exact_at(pos, header_slice).is_err() {
            break;
        }
        frames += 1;
        let id = &header[..id_len];
        if !id.iter().all(|byte| byte.is_ascii_alphanumeric()) {
            break;
        }
        let size = match major {
            2 => (u64::from(header[3]) << 16) | (u64::from(header[4]) << 8) | u64::from(header[5]),
            4 => {
                let bytes = &header[4..8];
                if bytes.iter().any(|byte| byte & 0x80 != 0) {
                    break;
                }
                (u64::from(bytes[0]) << 21)
                    | (u64::from(bytes[1]) << 14)
                    | (u64::from(bytes[2]) << 7)
                    | u64::from(bytes[3])
            }
            _ => u64::from(u32::from_be_bytes([
                header[4], header[5], header[6], header[7],
            ])),
        };
        if size == 0 {
            break;
        }
        let frame_total = header_len.saturating_add(size);
        let Some(frame_end) = pos.checked_add(frame_total) else {
            break;
        };
        if frame_end > tag_end {
            break;
        }
        let is_apic = if major == 2 {
            id == b"PIC"
        } else {
            id == b"APIC"
        };
        if is_apic {
            allowance = allowance.saturating_add(frame_total);
        }
        pos = frame_end;
    }
    allowance
}

fn precheck_mp4(io: &mut PrecheckIo<'_>) -> Result<(), PrecheckError> {
    if io.file_len < 8 {
        return Err(PrecheckError::InvalidMp4);
    }
    let mut boxes = 0_usize;
    parse_mp4_boxes(io, 0, io.file_len, 0, Mp4Scope::TopLevel, &mut boxes)
}

fn parse_mp4_boxes(
    io: &mut PrecheckIo<'_>,
    start: u64,
    end: u64,
    depth: usize,
    scope: Mp4Scope,
    boxes: &mut usize,
) -> Result<(), PrecheckError> {
    if depth > MP4_MAX_DEPTH || start > end {
        return Err(PrecheckError::InvalidMp4);
    }
    let mut pos = start;
    while pos < end {
        let remaining = end - pos;
        if remaining < 8 {
            return Err(PrecheckError::InvalidMp4);
        }
        let mut header = [0_u8; 8];
        io.read_exact_at(pos, &mut header)
            .map_err(|()| PrecheckError::InvalidMp4)?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let box_type = [header[4], header[5], header[6], header[7]];
        if size32 < 8 {
            // 硬规则：所有作用域（含顶层 `mdat`）统一禁止 `size32 == 0`（延伸至文件尾）
            // 与 `size32 == 1`（64 位扩展长度）。2 GiB 音频文件上限内不存在任何需要
            // 64 位 atom 的合规 `.m4a`，从根上杜绝 lofty `skip_atom` 的 extended +8
            // 偏移 bug 与 `AtomReader` size32==0 偏移 bug。
            return Err(PrecheckError::InvalidMp4);
        }
        if &box_type == b"----" && scope != Mp4Scope::IlstChildren {
            // `lofty::AtomInfo::read` 遇到任意位置的 `----` 都会无深度上限地递归
            // `parse_freeform`；`----` 只允许作为 `ilst` 的直接子项出现。
            return Err(PrecheckError::InvalidMp4);
        }
        let box_size = u64::from(size32);
        let header_size = 8_u64;
        if box_size > remaining {
            return Err(PrecheckError::InvalidMp4);
        }
        let box_end = pos.checked_add(box_size).ok_or(PrecheckError::InvalidMp4)?;
        if box_end > end || box_end <= pos {
            return Err(PrecheckError::InvalidMp4);
        }
        *boxes = boxes.checked_add(1).ok_or(PrecheckError::InvalidMp4)?;
        if *boxes > MP4_MAX_BOXES {
            return Err(PrecheckError::InvalidMp4);
        }
        let payload_start = pos + header_size;
        match scope {
            Mp4Scope::TopLevel | Mp4Scope::Normal => {
                if &box_type == b"meta" {
                    let children_start = mp4_meta_children_start(io, payload_start, box_end)?;
                    parse_mp4_boxes(
                        io,
                        children_start,
                        box_end,
                        depth + 1,
                        Mp4Scope::Normal,
                        boxes,
                    )?;
                } else if &box_type == b"ilst" {
                    parse_mp4_boxes(
                        io,
                        payload_start,
                        box_end,
                        depth + 1,
                        Mp4Scope::IlstChildren,
                        boxes,
                    )?;
                } else if &box_type == b"stsd" {
                    parse_mp4_stsd(io, payload_start, box_end, boxes)?;
                } else if &box_type == b"stts" {
                    validate_mp4_stts(io, payload_start, box_size)?;
                } else if is_mp4_container(&box_type) {
                    parse_mp4_boxes(
                        io,
                        payload_start,
                        box_end,
                        depth + 1,
                        Mp4Scope::Normal,
                        boxes,
                    )?;
                }
            }
            Mp4Scope::IlstChildren => {
                if &box_type == b"----" {
                    parse_mp4_freeform(io, payload_start, box_end, boxes)?;
                } else if &box_type != b"free" && &box_type != b"skip" {
                    parse_mp4_boxes(
                        io,
                        payload_start,
                        box_end,
                        depth + 1,
                        Mp4Scope::IlstItemChildren,
                        boxes,
                    )?;
                }
            }
            Mp4Scope::IlstItemChildren => {
                // 镜像 lofty `parse_data_inner`：只允许合规 `data`（长度 >= 16 且
                // well-known type_set == 0），从根上杜绝短 atom 提前 break、非 data
                // skip_atom 或未知 type_set 少计 9 字节引起的 reader 位置漂移。
                if &box_type != b"data" {
                    return Err(PrecheckError::InvalidMp4);
                }
                validate_mp4_data_atom(io, payload_start, box_size)?;
            }
        }
        pos = box_end;
    }
    Ok(())
}

/// 校验 `ilst` 内 `data` atom：强制 `size >= 16` 且 `type_set == 0`（well-known），
/// 确保 lofty `parse_data_inner` 每次严格前进 `next_atom.len`，杜绝 reader 位置漂移。
fn validate_mp4_data_atom(
    io: &mut PrecheckIo<'_>,
    payload_start: u64,
    box_size: u64,
) -> Result<(), PrecheckError> {
    if box_size < 16 {
        return Err(PrecheckError::InvalidMp4);
    }
    let mut type_set = [0_u8; 1];
    io.read_exact_at(payload_start, &mut type_set)
        .map_err(|()| PrecheckError::InvalidMp4)?;
    if type_set[0] != 0 {
        return Err(PrecheckError::InvalidMp4);
    }
    Ok(())
}

/// 严格校验 `ilst -> ----` freeform atom：`mean`(>=12) → `name`(>=12) → 零或多个合规 `data`。
fn parse_mp4_freeform(
    io: &mut PrecheckIo<'_>,
    payload_start: u64,
    box_end: u64,
    boxes: &mut usize,
) -> Result<(), PrecheckError> {
    let mut pos = payload_start;
    for expected in [b"mean", b"name"] {
        if box_end - pos < 12 {
            return Err(PrecheckError::InvalidMp4);
        }
        let mut header = [0_u8; 8];
        io.read_exact_at(pos, &mut header)
            .map_err(|()| PrecheckError::InvalidMp4)?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let kind = [header[4], header[5], header[6], header[7]];
        if &kind != expected || size32 < 12 {
            return Err(PrecheckError::InvalidMp4);
        }
        let size = u64::from(size32);
        let next = pos.checked_add(size).ok_or(PrecheckError::InvalidMp4)?;
        if next > box_end {
            return Err(PrecheckError::InvalidMp4);
        }
        *boxes = boxes.checked_add(1).ok_or(PrecheckError::InvalidMp4)?;
        if *boxes > MP4_MAX_BOXES {
            return Err(PrecheckError::InvalidMp4);
        }
        pos = next;
    }
    while pos < box_end {
        if box_end - pos < 16 {
            return Err(PrecheckError::InvalidMp4);
        }
        let mut header = [0_u8; 8];
        io.read_exact_at(pos, &mut header)
            .map_err(|()| PrecheckError::InvalidMp4)?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let kind = [header[4], header[5], header[6], header[7]];
        if &kind != b"data" || size32 < 16 {
            return Err(PrecheckError::InvalidMp4);
        }
        let size = u64::from(size32);
        let next = pos.checked_add(size).ok_or(PrecheckError::InvalidMp4)?;
        if next > box_end {
            return Err(PrecheckError::InvalidMp4);
        }
        *boxes = boxes.checked_add(1).ok_or(PrecheckError::InvalidMp4)?;
        if *boxes > MP4_MAX_BOXES {
            return Err(PrecheckError::InvalidMp4);
        }
        validate_mp4_data_atom(io, pos + 8, size)?;
        pos = next;
    }
    Ok(())
}

/// 校验 `stts` FullBox：lofty `Stts::parse` 会无条件读取 `8 + entry_count * 8` 字节，
/// 若声明的 `box_size` 与实际条目数不一致会导致 reader 越界落入后续不透明载荷。
/// 强制 `box_size == 16 + entry_count * 8` 且限制条目数，彻底阻断位置漂移。
fn validate_mp4_stts(
    io: &mut PrecheckIo<'_>,
    payload_start: u64,
    box_size: u64,
) -> Result<(), PrecheckError> {
    const MAX_STTS_ENTRIES: u32 = 32_768;
    if box_size < 16 {
        return Err(PrecheckError::InvalidMp4);
    }
    let mut header = [0_u8; 8];
    io.read_exact_at(payload_start, &mut header)
        .map_err(|()| PrecheckError::InvalidMp4)?;
    let entry_count = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if entry_count > MAX_STTS_ENTRIES {
        return Err(PrecheckError::InvalidMp4);
    }
    let expected = 16_u64
        .checked_add(u64::from(entry_count).saturating_mul(8))
        .ok_or(PrecheckError::InvalidMp4)?;
    if box_size != expected {
        return Err(PrecheckError::InvalidMp4);
    }
    Ok(())
}

/// 校验 `stsd` FullBox 及其 sample entry 内部会被 lofty `AtomReader::next()` 读取的位置。
///
/// `read_stsd` 会对每个 sample entry 调用 `next()`；`mp4a`/`fLaC` 跳过 28 字节
/// AudioSampleEntry 固定头后再次 `next()`；长度为 80 的 `stsd` 中 `alac` 会直接
/// `seek(Start(44))` 后 `next()`。任意位置出现 `----` 都会进入 lofty 无深度上限的
/// `parse_freeform` 递归，因此这里对所有可达位置统一拒绝 `----`、非法 size 与越界。
fn parse_mp4_stsd(
    io: &mut PrecheckIo<'_>,
    payload_start: u64,
    box_end: u64,
    boxes: &mut usize,
) -> Result<(), PrecheckError> {
    let payload_len = box_end - payload_start;
    if payload_len < 8 {
        return Err(PrecheckError::InvalidMp4);
    }
    let mut header = [0_u8; 8];
    io.read_exact_at(payload_start, &mut header)
        .map_err(|()| PrecheckError::InvalidMp4)?;
    let num_sample_entries = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if num_sample_entries > MP4_MAX_SAMPLE_ENTRIES as u32 {
        return Err(PrecheckError::InvalidMp4);
    }
    let mut pos = payload_start
        .checked_add(8)
        .ok_or(PrecheckError::InvalidMp4)?;
    for _ in 0..num_sample_entries {
        let (fourcc, _size, entry_end) = mp4_atom_header(io, pos, box_end, boxes)?;
        let entry_payload_start = pos.checked_add(8).ok_or(PrecheckError::InvalidMp4)?;
        let entry_payload_len = entry_end - entry_payload_start;
        match &fourcc {
            b"mp4a" | b"fLaC" => {
                let child_start = entry_payload_start
                    .checked_add(28)
                    .ok_or(PrecheckError::InvalidMp4)?;
                if entry_payload_len > 28 {
                    parse_mp4_sample_entry_children(io, child_start, entry_end, boxes)?;
                } else if box_end.saturating_sub(child_start) >= 8 {
                    // 即使 entry 声明长度不足 36，lofty 仍会从 entry_payload_start + 28
                    // 调用 `stsd.next()`（按 stsd 载荷末尾约束），必须同样校验该 atom 头。
                    let (child_fourcc, child_size, _child_end) =
                        mp4_atom_header(io, child_start, box_end, boxes)?;
                    if &child_fourcc == b"dfLa" && child_size < 12 {
                        return Err(PrecheckError::InvalidMp4);
                    }
                }
            }
            b"alac" if payload_len == 80 => {
                // lofty 在 `stsd_data`（即 stsd payload）上直接 `seek(Start(44))`。
                let inner = payload_start
                    .checked_add(44)
                    .ok_or(PrecheckError::InvalidMp4)?;
                let _ = mp4_atom_header(io, inner, box_end, boxes)?;
            }
            _ => {}
        }
        pos = entry_end;
    }
    Ok(())
}

/// 校验 `mp4a`/`fLaC` sample entry 在 28 字节固定头之后的子 atom，严格受 entry 末尾约束。
fn parse_mp4_sample_entry_children(
    io: &mut PrecheckIo<'_>,
    start: u64,
    end: u64,
    boxes: &mut usize,
) -> Result<(), PrecheckError> {
    let mut pos = start;
    while pos < end {
        let (fourcc, size, child_end) = mp4_atom_header(io, pos, end, boxes)?;
        if &fourcc == b"dfLa" && size < 12 {
            // lofty 的 `flac_properties` 会执行 `dfla.len - 12`，8..11 会下溢 panic。
            return Err(PrecheckError::InvalidMp4);
        }
        pos = child_end;
    }
    Ok(())
}

/// 读取并校验一个 atom 头（标准 8 字节头），返回 `(fourcc, size32, atom_end)`。
fn mp4_atom_header(
    io: &mut PrecheckIo<'_>,
    pos: u64,
    end: u64,
    boxes: &mut usize,
) -> Result<([u8; 4], u32, u64), PrecheckError> {
    if pos > end || end - pos < 8 {
        return Err(PrecheckError::InvalidMp4);
    }
    let mut header = [0_u8; 8];
    io.read_exact_at(pos, &mut header)
        .map_err(|()| PrecheckError::InvalidMp4)?;
    let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let fourcc = [header[4], header[5], header[6], header[7]];
    if size32 < 8 || &fourcc == b"----" {
        return Err(PrecheckError::InvalidMp4);
    }
    let size = u64::from(size32);
    if size > end - pos {
        return Err(PrecheckError::InvalidMp4);
    }
    let atom_end = pos.checked_add(size).ok_or(PrecheckError::InvalidMp4)?;
    if atom_end > end || atom_end <= pos {
        return Err(PrecheckError::InvalidMp4);
    }
    *boxes = boxes.checked_add(1).ok_or(PrecheckError::InvalidMp4)?;
    if *boxes > MP4_MAX_BOXES {
        return Err(PrecheckError::InvalidMp4);
    }
    Ok((fourcc, size32, atom_end))
}

fn mp4_meta_children_start(
    io: &mut PrecheckIo<'_>,
    payload_start: u64,
    box_end: u64,
) -> Result<u64, PrecheckError> {
    let payload_len = box_end - payload_start;
    if payload_len < 8 {
        // lofty 的 `meta_is_full` 固定探测 8 字节；0..7 字节 payload 会让预检偏移与
        // lofty 实际执行的 fullbox/non-full 路径产生分歧（甚至越界读），必须直接拒绝。
        return Err(PrecheckError::InvalidMp4);
    }
    let mut probe = [0_u8; 8];
    io.read_exact_at(payload_start, &mut probe)
        .map_err(|()| PrecheckError::InvalidMp4)?;
    let next = &probe[4..8];
    let non_full = next == b"hdlr".as_slice()
        || next == b"ilst".as_slice()
        || next == b"mhdr".as_slice()
        || next == b"ctry".as_slice()
        || next == b"lang".as_slice();
    if non_full {
        Ok(payload_start)
    } else {
        Ok(payload_start + 4)
    }
}

fn is_mp4_container(box_type: &[u8; 4]) -> bool {
    const CONTAINERS: [[u8; 4]; 16] = [
        *b"moov", *b"udta", *b"trak", *b"mdia", *b"minf", *b"stbl", *b"dinf", *b"edts", *b"mvex",
        *b"moof", *b"traf", *b"mfra", *b"tref", *b"ipro", *b"sinf", *b"schi",
    ];
    CONTAINERS.contains(box_type)
}

fn precheck_ogg(
    io: &mut PrecheckIo<'_>,
    format: OggFormat,
    read_cover: bool,
) -> Result<u64, PrecheckError> {
    let packet_count = match format {
        OggFormat::Vorbis => 3,
        OggFormat::Opus => 2,
    };
    let mut prefixes: Vec<Vec<u8>> = (0..packet_count).map(|_| Vec::new()).collect();
    let mut lengths = vec![0_u64; packet_count];
    let mut packet_index = 0_usize;
    let mut pages = 0_usize;
    let mut pos = 0_u64;
    let mut total_required_bytes = 0_u64;
    let operation_budget = if read_cover {
        COVER_READ_TOTAL_BUDGET
    } else {
        TAG_READ_TOTAL_BUDGET.saturating_add(OGG_COMMENT_PACKET_CAP)
    };
    while packet_index < packet_count {
        if pages >= OGG_MAX_PAGES {
            return Err(PrecheckError::InvalidOgg);
        }
        if io.file_len.saturating_sub(pos) < 27 {
            return Err(PrecheckError::InvalidOgg);
        }
        let mut header = [0_u8; 27];
        io.read_exact_at(pos, &mut header)
            .map_err(|()| PrecheckError::InvalidOgg)?;
        if &header[0..4] != b"OggS" || header[4] != 0 {
            return Err(PrecheckError::InvalidOgg);
        }
        let segment_count = usize::from(header[26]);
        if segment_count == 0 {
            return Err(PrecheckError::InvalidOgg);
        }
        let header_len = 27_u64 + segment_count as u64;
        if io.file_len.saturating_sub(pos) < header_len {
            return Err(PrecheckError::InvalidOgg);
        }
        let mut segments = vec![0_u8; segment_count];
        io.read_exact_at(pos + 27, &mut segments)
            .map_err(|()| PrecheckError::InvalidOgg)?;
        let content_len: u64 = segments.iter().map(|&segment| u64::from(segment)).sum();
        let page_end = pos
            .checked_add(header_len)
            .and_then(|value| value.checked_add(content_len))
            .ok_or(PrecheckError::InvalidOgg)?;
        if page_end > io.file_len || page_end > operation_budget {
            return Err(PrecheckError::InvalidOgg);
        }
        let content_start = pos + header_len;
        let mut content_offset = 0_u64;
        for &segment_len in &segments {
            if packet_index >= packet_count {
                break;
            }
            let segment_len_u64 = u64::from(segment_len);
            let cap = ogg_packet_cap(format, packet_index);
            let new_len = lengths[packet_index].saturating_add(segment_len_u64);
            if new_len > cap {
                return Err(if packet_index == 1 {
                    PrecheckError::CoverTooLarge
                } else {
                    PrecheckError::InvalidOgg
                });
            }
            total_required_bytes = total_required_bytes.saturating_add(segment_len_u64);
            if total_required_bytes > operation_budget {
                return Err(PrecheckError::InvalidOgg);
            }
            let prefix_cap = ogg_packet_prefix_cap(format, packet_index);
            let prefix = &mut prefixes[packet_index];
            if prefix.len() < prefix_cap {
                let take = segment_len_u64.min((prefix_cap - prefix.len()) as u64) as usize;
                if take > 0 {
                    let mut buf = vec![0_u8; take];
                    io.read_exact_at(content_start + content_offset, &mut buf)
                        .map_err(|()| PrecheckError::InvalidOgg)?;
                    prefix.extend_from_slice(&buf);
                }
            }
            lengths[packet_index] = new_len;
            content_offset = content_offset.saturating_add(segment_len_u64);
            if segment_len < 255 {
                validate_ogg_packet(
                    format,
                    packet_index,
                    &prefixes[packet_index],
                    lengths[packet_index],
                    true,
                )?;
                packet_index += 1;
                if packet_index == packet_count {
                    break;
                }
            } else {
                validate_ogg_packet(
                    format,
                    packet_index,
                    &prefixes[packet_index],
                    lengths[packet_index],
                    false,
                )?;
            }
        }
        if packet_index < packet_count {
            validate_ogg_packet(
                format,
                packet_index,
                &prefixes[packet_index],
                lengths[packet_index],
                false,
            )?;
        }
        pos = page_end;
        pages += 1;
    }
    Ok(lengths[1].min(COVER_READ_ALLOCATION_LIMIT as u64))
}

fn ogg_packet_prefix_cap(format: OggFormat, index: usize) -> usize {
    match index {
        0 => OGG_ID_PREFIX_CAP,
        1 => OGG_COMMENT_PREFIX_CAP,
        _ => match format {
            OggFormat::Vorbis => OGG_SETUP_PREFIX_CAP,
            OggFormat::Opus => OGG_ID_PREFIX_CAP,
        },
    }
}

fn ogg_packet_cap(_format: OggFormat, index: usize) -> u64 {
    if index == 1 {
        OGG_COMMENT_PACKET_CAP
    } else {
        OGG_HEADER_PACKET_CAP
    }
}

fn check_signature_prefix(
    prefix: &[u8],
    signature: &[u8],
    complete: bool,
    error: PrecheckError,
) -> Result<(), PrecheckError> {
    let compared = prefix.len().min(signature.len());
    if prefix[..compared] != signature[..compared] {
        return Err(error);
    }
    if complete && prefix.len() < signature.len() {
        return Err(error);
    }
    Ok(())
}

fn validate_ogg_packet(
    format: OggFormat,
    index: usize,
    prefix: &[u8],
    packet_len: u64,
    complete: bool,
) -> Result<(), PrecheckError> {
    match format {
        OggFormat::Vorbis => match index {
            0 => validate_vorbis_ident(prefix, packet_len, complete),
            1 => validate_ogg_vorbis_comment(prefix, packet_len, complete),
            _ => validate_vorbis_setup(prefix, packet_len, complete),
        },
        OggFormat::Opus => match index {
            0 => validate_opus_head(prefix, packet_len, complete),
            _ => validate_opus_tags(prefix, packet_len, complete),
        },
    }
}

fn validate_vorbis_ident(
    prefix: &[u8],
    packet_len: u64,
    complete: bool,
) -> Result<(), PrecheckError> {
    check_signature_prefix(prefix, b"\x01vorbis", complete, PrecheckError::InvalidOgg)?;
    if complete && packet_len < 28 {
        return Err(PrecheckError::InvalidOgg);
    }
    Ok(())
}

fn validate_vorbis_setup(
    prefix: &[u8],
    packet_len: u64,
    complete: bool,
) -> Result<(), PrecheckError> {
    check_signature_prefix(prefix, b"\x05vorbis", complete, PrecheckError::InvalidOgg)?;
    if complete && packet_len < 7 {
        return Err(PrecheckError::InvalidOgg);
    }
    Ok(())
}

fn validate_opus_head(prefix: &[u8], packet_len: u64, complete: bool) -> Result<(), PrecheckError> {
    const OPUS_HEAD: &[u8] = b"OpusHead";
    check_signature_prefix(
        prefix,
        OPUS_HEAD,
        complete,
        PrecheckError::InvalidOpusHeader,
    )?;
    if complete && (packet_len < 19 || prefix.len() < 19) {
        return Err(PrecheckError::InvalidOpusHeader);
    }
    if prefix.len() < 19 {
        return Ok(());
    }
    let channels = prefix[9];
    let mapping_family = prefix[18];
    // RFC 7845：family 0 仅允许 1/2 声道；lofty 的 ChannelMask 仅支持 1..=8，
    // 因此对所有 family 拒绝 0 与 >8，避免其 `expect` 路径 panic。
    if channels == 0 || channels > 8 || (mapping_family == 0 && channels > 2) {
        return Err(PrecheckError::InvalidOpusHeader);
    }
    Ok(())
}

fn validate_ogg_vorbis_comment(
    prefix: &[u8],
    packet_len: u64,
    complete: bool,
) -> Result<(), PrecheckError> {
    const VORBIS_COMMENT: &[u8] = b"\x03vorbis";
    check_signature_prefix(
        prefix,
        VORBIS_COMMENT,
        complete,
        PrecheckError::InvalidVorbisComments,
    )?;
    if complete && packet_len < 7 {
        return Err(PrecheckError::InvalidVorbisComments);
    }
    let total_len = packet_len.saturating_sub(7);
    let data = prefix.get(7..).unwrap_or(&[]);
    validate_vorbis_comment_bytes(data, total_len, complete)
}

fn validate_opus_tags(prefix: &[u8], packet_len: u64, complete: bool) -> Result<(), PrecheckError> {
    const OPUS_TAGS: &[u8] = b"OpusTags";
    check_signature_prefix(
        prefix,
        OPUS_TAGS,
        complete,
        PrecheckError::InvalidVorbisComments,
    )?;
    if complete && packet_len < 8 {
        return Err(PrecheckError::InvalidVorbisComments);
    }
    let total_len = packet_len.saturating_sub(8);
    let data = prefix.get(8..).unwrap_or(&[]);
    validate_vorbis_comment_bytes(data, total_len, complete)
}

fn validate_vorbis_comment_bytes(
    data: &[u8],
    total_len: u64,
    complete: bool,
) -> Result<(), PrecheckError> {
    let Some(vendor_bytes) = data.get(..4) else {
        return if complete {
            Err(PrecheckError::InvalidVorbisComments)
        } else {
            Ok(())
        };
    };
    let vendor_len = u32::from_le_bytes([
        vendor_bytes[0],
        vendor_bytes[1],
        vendor_bytes[2],
        vendor_bytes[3],
    ]);
    if vendor_len as usize > MAX_VORBIS_VENDOR_BYTES {
        return Err(PrecheckError::VendorTooLong);
    }
    let vendor_len_u64 = u64::from(vendor_len);
    if complete && total_len < 8 + vendor_len_u64 {
        return Err(PrecheckError::InvalidVorbisComments);
    }
    let count_offset = 4_usize + vendor_len as usize;
    let Some(count_bytes) = data.get(count_offset..count_offset + 4) else {
        return if complete {
            Err(PrecheckError::InvalidVorbisComments)
        } else {
            Ok(())
        };
    };
    let count = u32::from_le_bytes([
        count_bytes[0],
        count_bytes[1],
        count_bytes[2],
        count_bytes[3],
    ]);
    if count as usize > MAX_VORBIS_COMMENTS {
        return Err(PrecheckError::TooManyVorbisComments);
    }
    if complete {
        let remaining = total_len.saturating_sub(8 + vendor_len_u64);
        if u64::from(count) > remaining / 4 {
            return Err(PrecheckError::InvalidVorbisComments);
        }
    }
    Ok(())
}

fn precheck_flac(io: &mut PrecheckIo<'_>, read_cover: bool) -> Result<u64, PrecheckError> {
    let (total_id3v2, start) = skip_leading_id3v2(io).map_err(|()| PrecheckError::InvalidFlac)?;
    if read_cover && total_id3v2 > COVER_READ_ALLOCATION_LIMIT as u64 {
        return Err(PrecheckError::CoverTooLarge);
    }
    let mut marker = [0_u8; 4];
    io.read_exact_at(start, &mut marker)
        .map_err(|()| PrecheckError::InvalidFlac)?;
    if &marker != b"fLaC" {
        return Err(PrecheckError::InvalidFlac);
    }
    let mut pos = start + 4;
    let mut blocks = 0_usize;
    let mut allowance = 0_u64;
    loop {
        if blocks >= FLAC_MAX_BLOCKS {
            return Err(PrecheckError::InvalidFlac);
        }
        if io.file_len.saturating_sub(pos) < 4 {
            return Err(PrecheckError::InvalidFlac);
        }
        let mut block_header = [0_u8; 4];
        io.read_exact_at(pos, &mut block_header)
            .map_err(|()| PrecheckError::InvalidFlac)?;
        let last = block_header[0] & 0x80 != 0;
        let block_type = block_header[0] & 0x7F;
        let block_size = (u64::from(block_header[1]) << 16)
            | (u64::from(block_header[2]) << 8)
            | u64::from(block_header[3]);
        let content_start = pos + 4;
        let block_end = content_start
            .checked_add(block_size)
            .ok_or(PrecheckError::InvalidFlac)?;
        if block_end > io.file_len {
            return Err(PrecheckError::InvalidFlac);
        }
        if blocks == 0 && (block_type != 0 || block_size < 18) {
            return Err(PrecheckError::InvalidFlac);
        }
        if block_type == 6 {
            // 所有路径（read_tags / read_cover / write_tags）都限制 PICTURE block 长度；
            // 15 MiB 封面在 write 路径会被直接拒绝，避免 45–90 MiB 的解析/写回放大。
            if block_size > COVER_READ_ALLOCATION_LIMIT as u64 {
                return Err(PrecheckError::CoverTooLarge);
            }
            allowance = allowance
                .saturating_add(block_size)
                .min(COVER_READ_ALLOCATION_LIMIT as u64);
        }
        if block_type == 4 {
            if block_size > COVER_READ_ALLOCATION_LIMIT as u64 {
                return Err(if read_cover {
                    PrecheckError::CoverTooLarge
                } else {
                    PrecheckError::InvalidFlac
                });
            }
            allowance = allowance
                .saturating_add(block_size)
                .min(COVER_READ_ALLOCATION_LIMIT as u64);
            let prefix_len = block_size.min(FLAC_COMMENT_PREFIX_CAP as u64) as usize;
            let mut prefix = vec![0_u8; prefix_len];
            if prefix_len > 0 {
                io.read_exact_at(content_start, &mut prefix)
                    .map_err(|()| PrecheckError::InvalidFlac)?;
            }
            validate_vorbis_comment_bytes(&prefix, block_size, true)?;
        }
        blocks += 1;
        pos = block_end;
        if last {
            break;
        }
    }
    Ok(allowance)
}

/// 从已解析的 `TaggedFile` 提取标签快照；所有文本字段截断到 [`MAX_TAG_TEXT_CHARS`] 字符。
fn music_tag_from_tagged(tagged: &TaggedFile) -> MusicTag {
    let properties = tagged.properties();
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    MusicTag {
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
    }
}

/// 校验已打开音频句柄：扩展名白名单、常规文件与 2 GiB 大小上限。
///
/// 不重新打开路径、不检查父目录 symlink（这些由调用方的安全打开流程负责）。
fn validate_opened_audio_file(file: File, path_for_meta: &Path) -> Result<File, MusicError> {
    if !is_audio_path(path_for_meta) {
        return Err(MusicError::InvalidExtension);
    }
    let metadata = file
        .metadata()
        .map_err(|error| MusicError::Io(error.to_string()))?;
    if !metadata.is_file() {
        return Err(MusicError::InvalidPath(
            "audio path must be a regular file".to_owned(),
        ));
    }
    if metadata.len() > MAX_AUDIO_FILE_BYTES {
        return Err(MusicError::InvalidInput(
            "audio file exceeds 2 GiB read limit".to_owned(),
        ));
    }
    Ok(file)
}

/// 读取音频标签；仅接受 [`crate::AUDIO_EXTENSIONS`] 白名单内的普通文件，并先按 lofty
/// `Probe::guess_file_type()` 的最终 [`FileType`] 做容器白名单与有界预检。
///
/// 解析关闭封面图片加载，并套上 [`BoundedReader`]：基础预算 2 MiB，加上预检确认的
/// 封面载荷 allowance（最多 3 MiB）；lofty allocation_limit 全格式统一为 256 KiB
/// （不再对 FLAC/Ogg 放宽），大文本 comment 与超大帧因此都受严格约束。所有文本字段
/// 截断到 [`MAX_TAG_TEXT_CHARS`] 字符，避免恶意大标签放大内存。
pub(crate) fn read_tags_sync(path: &Path) -> Result<MusicTag, MusicError> {
    let file = open_readable_audio_file(path)?;
    read_tags_from_file(file, path)
}

/// 从**已打开**的音频文件句柄读取标签（不重新按路径打开）。
///
/// 复用与 [`read_tags_sync`] 完全相同的扩展名校验、文件大小上限、容器
/// `FileType` 白名单、有界预检与 [`BoundedReader`] 预算；`path_for_meta` 仅用于
/// 扩展名校验，不会再次打开该路径。调用方（如 Emby 扫描器）可先以
/// `O_NOFOLLOW | O_NONBLOCK` 打开根目录内的句柄，再把同一句柄传入，避免
/// check-then-open 的 TOCTOU 窗口。
pub fn read_tags_from_file(file: File, path_for_meta: &Path) -> Result<MusicTag, MusicError> {
    let mut file = validate_opened_audio_file(file, path_for_meta)?;
    let tag_read_allowance = precheck_container(&mut file, false)?;
    let options_guard =
        GlobalOptionsGuard::apply(GlobalOptions::new().allocation_limit(READ_ALLOCATION_LIMIT));
    let parse_options = ParseOptions::new().read_cover_art(false);
    let budget = TAG_READ_TOTAL_BUDGET.saturating_add(tag_read_allowance);
    let (reader, budget_exceeded) = BoundedReader::new(file, budget);
    let parsed = probe_audio_file(BufReader::new(reader), parse_options);
    drop(options_guard);
    if budget_exceeded.load(Ordering::Relaxed) {
        return Err(MusicError::Tag(
            "failed to read audio tags: audio tag data exceeds read budget".to_owned(),
        ));
    }
    let tagged =
        parsed.map_err(|error| MusicError::Tag(format!("failed to read audio tags: {error}")))?;
    Ok(music_tag_from_tagged(&tagged))
}

/// 按需读取音频内嵌封面：优先 `CoverFront`，否则取第一张魔数受支持的有效图片；MIME 仅由
/// 真实文件头魔数决定，绝不信任标签自报值。不缓存图片字节。
pub(crate) fn read_cover_sync(path: &Path) -> Result<MusicCover, MusicError> {
    let file = open_readable_audio_file(path)?;
    read_cover_from_file(file, path)
}

/// 从**已打开**的音频文件句柄读取内嵌封面（不重新按路径打开）。
///
/// 复用与 [`read_cover_sync`] 完全相同的扩展名校验、文件大小上限、ID3v2 总长度
/// 预检、容器 `FileType` 白名单与 [`BoundedReader`] 预算；`path_for_ext` 仅用于
/// 扩展名校验，不会再次打开该路径。调用方应传入以 `O_NOFOLLOW | O_NONBLOCK`
/// 校验并打开的句柄，确保读取的正是已通过 containment 校验的文件。
pub fn read_cover_from_file(file: File, path_for_ext: &Path) -> Result<MusicCover, MusicError> {
    let mut file = validate_opened_audio_file(file, path_for_ext)?;
    // 在 FileType 探测/预检之前先按精确 ID3v2 头（含 v2.3/v2.4 footer 与多标签）累计标签总长度；
    // 声明的 64 MiB 标签即使文件被截断也必须直接 422，而不是落入容器探测。
    if leading_id3v2_total_bytes(&mut file)? > COVER_READ_ALLOCATION_LIMIT as u64 {
        return Err(cover_tag_too_large_error());
    }
    precheck_container(&mut file, true)?;
    // 只放宽到 3 MiB：既能容纳 Vorbis 中 2 MiB 封面的 base64 膨胀（约 2.67 MiB），
    // 也能让 lofty 在恶意超大标签分配前以 TooMuchData 拒绝。
    let options_guard = GlobalOptionsGuard::apply(
        GlobalOptions::new().allocation_limit(COVER_READ_ALLOCATION_LIMIT),
    );
    let parse_options = ParseOptions::new()
        .read_properties(false)
        .read_cover_art(true);
    let (reader, budget_exceeded) = BoundedReader::new(file, COVER_READ_TOTAL_BUDGET);
    let parsed = probe_audio_file(BufReader::new(reader), parse_options);
    drop(options_guard);
    if budget_exceeded.load(Ordering::Relaxed) {
        return Err(cover_tag_too_large_error());
    }
    let mut tagged = parsed.map_err(|error| {
        if matches!(error.kind(), ErrorKind::TooMuchData) {
            cover_tag_too_large_error()
        } else {
            MusicError::Tag(format!("failed to read audio cover: {error}"))
        }
    })?;
    let tag_types: Vec<TagType> = tagged
        .tags()
        .iter()
        .map(lofty::tag::Tag::tag_type)
        .collect();
    let mut front: Option<(TagType, usize, &'static str)> = None;
    let mut first: Option<(TagType, usize, &'static str)> = None;
    let mut oversized = false;
    let mut saw_picture = false;
    for tag_type in tag_types {
        let Some(tag) = tagged.tag_mut(tag_type) else {
            continue;
        };
        for (index, picture) in tag.pictures().iter().enumerate() {
            let bytes = picture.data();
            if bytes.is_empty() {
                continue;
            }
            saw_picture = true;
            if bytes.len() > MAX_COVER_BYTES {
                oversized = true;
                continue;
            }
            let Some(mime) = sniff_cover_mime(bytes) else {
                continue;
            };
            if picture.pic_type() == PictureType::CoverFront {
                if front.is_none() {
                    front = Some((tag_type, index, mime));
                }
            } else if first.is_none() {
                first = Some((tag_type, index, mime));
            }
        }
    }
    if let Some((tag_type, index, mime)) = front.or(first) {
        // 从 Tag 中移出选中的 Picture 并消费 `into_data()`，避免 `to_vec()` 在
        // TaggedFile 仍持有全部封面时额外复制 2 MiB 图片字节。
        let picture = tagged
            .tag_mut(tag_type)
            .map(|tag| tag.remove_picture(index))
            .ok_or_else(|| MusicError::Tag("failed to read audio cover: missing tag".to_owned()))?;
        return Ok(MusicCover {
            mime,
            bytes: picture.into_data(),
        });
    }
    if oversized {
        return Err(MusicError::InvalidInput(format!(
            "cover image exceeds {MAX_COVER_BYTES} bytes limit"
        )));
    }
    if !saw_picture {
        return Err(MusicError::NotFound("no cover art".to_owned()));
    }
    Err(MusicError::NotFound("不支持的封面格式".to_owned()))
}

/// 仅按真实文件头魔数嗅探允许的位图格式；SVG/HTML/未知字节一律返回 `None`。
fn sniff_cover_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.len() >= 12
        && bytes.starts_with(b"RIFF")
        && bytes.get(8..12) == Some(b"WEBP".as_slice())
    {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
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

    let mut temp_reader =
        File::open(&temp_path).map_err(|error| MusicError::Io(error.to_string()))?;
    let options_guard = GlobalOptionsGuard::apply(
        GlobalOptions::new().allocation_limit(COVER_READ_ALLOCATION_LIMIT),
    );
    precheck_container(&mut temp_reader, false)?;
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
    drop(options_guard);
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
    // 直接复用写回前已按 3 MiB allocation limit 解析出的标签，避免再次以
    // `read_tags_sync` 的 256 KiB 契约读取大封面文件（否则 Opus 封面写回会
    // 在 rename 成功后返回失败）。
    Ok(music_tag_from_tagged(&tagged))
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read as _, Seek as _, SeekFrom, Write as _};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use super::{
        BoundedReader, MusicCover, MusicTagPatch, PrecheckError, PrecheckIo, id3v2_total_bytes,
        parse_id3v2_size, precheck_flac, precheck_mp4, read_cover_from_file, read_cover_sync,
        read_tags_from_file, read_tags_sync, sniff_cover_mime, validate_parent_chain,
        write_tags_sync,
    };
    use crate::MAX_COVER_BYTES;
    use crate::error::MusicError;

    const JPEG: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xD9,
    ];
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R',
    ];

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "omnipilot-cover-unit-{}-{label}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn syncsafe_size(size: usize) -> [u8; 4] {
        [
            ((size >> 21) & 0x7F) as u8,
            ((size >> 14) & 0x7F) as u8,
            ((size >> 7) & 0x7F) as u8,
            (size & 0x7F) as u8,
        ]
    }

    fn apic_frame(mime: &str, picture_type: u8, data: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(0); // ISO-8859-1
        body.extend_from_slice(mime.as_bytes());
        body.push(0);
        body.push(picture_type);
        body.push(0); // empty description
        body.extend_from_slice(data);

        let mut frame = Vec::new();
        frame.extend_from_slice(b"APIC");
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&body);
        frame
    }

    fn id3v2_tag(frames: &[Vec<u8>]) -> Vec<u8> {
        let frames_len: usize = frames.iter().map(Vec::len).sum();
        let mut tag = Vec::with_capacity(10 + frames_len);
        tag.extend_from_slice(b"ID3");
        tag.extend_from_slice(&[3, 0, 0]);
        tag.extend_from_slice(&syncsafe_size(frames_len));
        for frame in frames {
            tag.extend_from_slice(frame);
        }
        tag
    }

    fn id3v2_4_tag(frames: &[Vec<u8>]) -> Vec<u8> {
        let frames_len: usize = frames.iter().map(Vec::len).sum();
        let mut tag = Vec::with_capacity(10 + frames_len);
        tag.extend_from_slice(b"ID3");
        tag.extend_from_slice(&[4, 0, 0]);
        tag.extend_from_slice(&syncsafe_size(frames_len));
        for frame in frames {
            tag.extend_from_slice(frame);
        }
        tag
    }

    fn apic_frame_v24(mime: &str, picture_type: u8, data: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(0);
        body.extend_from_slice(mime.as_bytes());
        body.push(0);
        body.push(picture_type);
        body.push(0);
        body.extend_from_slice(data);

        let mut frame = Vec::new();
        frame.extend_from_slice(b"APIC");
        frame.extend_from_slice(&syncsafe_size(body.len()));
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&body);
        frame
    }

    fn tit2_frame_v24(title: &str) -> Vec<u8> {
        let mut body = vec![0_u8];
        body.extend_from_slice(title.as_bytes());
        let mut frame = Vec::new();
        frame.extend_from_slice(b"TIT2");
        frame.extend_from_slice(&syncsafe_size(body.len()));
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&body);
        frame
    }

    fn write_wav(path: &Path, tag: Option<&[u8]>) {
        let sample_rate: u32 = 8_000;
        let samples: u32 = 8;
        let data_len = samples * 2;
        let mut chunks = Vec::new();
        chunks.extend_from_slice(b"fmt ");
        chunks.extend_from_slice(&16_u32.to_le_bytes());
        chunks.extend_from_slice(&1_u16.to_le_bytes());
        chunks.extend_from_slice(&1_u16.to_le_bytes());
        chunks.extend_from_slice(&sample_rate.to_le_bytes());
        chunks.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        chunks.extend_from_slice(&2_u16.to_le_bytes());
        chunks.extend_from_slice(&16_u16.to_le_bytes());
        chunks.extend_from_slice(b"data");
        chunks.extend_from_slice(&data_len.to_le_bytes());
        chunks.extend(std::iter::repeat_n(0_u8, data_len as usize));
        if let Some(tag) = tag {
            chunks.extend_from_slice(b"ID3 ");
            chunks.extend_from_slice(&(tag.len() as u32).to_le_bytes());
            chunks.extend_from_slice(tag);
            if tag.len() % 2 == 1 {
                chunks.push(0);
            }
        }

        let mut bytes = Vec::with_capacity(12 + chunks.len());
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&((4 + chunks.len()) as u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(&chunks);
        std::fs::write(path, bytes).expect("write wav");
    }

    #[test]
    fn sniff_cover_mime_only_accepts_supported_magic() {
        assert_eq!(sniff_cover_mime(JPEG), Some("image/jpeg"));
        assert_eq!(sniff_cover_mime(PNG), Some("image/png"));
        assert_eq!(
            sniff_cover_mime(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(
            sniff_cover_mime(b"GIF87a\x01\x00\x01\x00"),
            Some("image/gif")
        );
        assert_eq!(
            sniff_cover_mime(b"GIF89a\x01\x00\x01\x00"),
            Some("image/gif")
        );
    }

    #[test]
    fn sniff_cover_mime_rejects_svg_html_unknown_and_truncated_headers() {
        let rejected: &[&[u8]] = &[
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
            b"<?xml version=\"1.0\"?><svg></svg>",
            b"<!DOCTYPE html><html><body>cover</body></html>",
            b"<html><img src=x></html>",
            b"RIFF\x24\x00\x00\x00WEBXVP8 ",
            b"RIFF\x24\x00\x00\x00WEB",
            b"RIFF",
            &[0xFF, 0xD8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A],
            b"GIF87",
            b"GIF89",
            b"",
        ];
        for bytes in rejected {
            assert_eq!(sniff_cover_mime(bytes), None, "{bytes:?}");
        }
    }

    #[test]
    fn from_file_helpers_read_the_already_opened_handle_without_reopening() {
        let dir = TempDir::new("from-file");
        let path = dir.path.join("song.wav");
        let tag = id3v2_tag(&[
            tit2_frame_v24("Opened Handle"),
            apic_frame("image/png", 3, PNG),
        ]);
        write_wav(&path, Some(&tag));

        let file = std::fs::File::open(&path).expect("open fixture");
        let metadata = read_tags_from_file(file, &path).expect("tags from opened handle");
        assert_eq!(metadata.title.as_deref(), Some("Opened Handle"));

        let file = std::fs::File::open(&path).expect("open fixture again");
        let cover = read_cover_from_file(file, &path).expect("cover from opened handle");
        assert_eq!(cover.mime, "image/png");
        assert_eq!(cover.bytes, PNG.to_vec());

        // 非音频扩展名仍按 path_for_meta 校验，不依赖容器嗅探。
        let file = std::fs::File::open(&path).expect("open fixture third time");
        assert!(matches!(
            read_tags_from_file(file, &dir.path.join("song.bin")),
            Err(MusicError::InvalidExtension)
        ));

        // 路径从磁盘删除后，已打开句柄仍可读取：helper 绝不重新打开 path_for_meta。
        let file = std::fs::File::open(&path).expect("open before delete");
        std::fs::remove_file(&path).expect("remove fixture");
        let metadata = read_tags_from_file(file, &path).expect("opened handle survives deletion");
        assert_eq!(metadata.title.as_deref(), Some("Opened Handle"));
    }

    #[test]
    fn read_cover_prefers_front_cover_and_sniffs_magic() {
        let dir = TempDir::new("front");
        let path = dir.path.join("song.wav");
        let tag = id3v2_tag(&[
            apic_frame("image/png", 4, PNG),
            // 标签自报 SVG，但真实字节是 JPEG：必须按魔数返回 image/jpeg。
            apic_frame("image/svg+xml", 3, JPEG),
        ]);
        write_wav(&path, Some(&tag));

        let cover = read_cover_sync(&path).expect("cover reads");
        assert_eq!(
            cover,
            MusicCover {
                mime: "image/jpeg",
                bytes: JPEG.to_vec(),
            }
        );

        // 无 CoverFront 时回退到第一张非空图片。
        let fallback_path = dir.path.join("fallback.wav");
        let fallback_tag = id3v2_tag(&[
            apic_frame("image/jpeg", 0, PNG),
            apic_frame("image/jpeg", 4, JPEG),
        ]);
        write_wav(&fallback_path, Some(&fallback_tag));
        let fallback = read_cover_sync(&fallback_path).expect("fallback cover");
        assert_eq!(fallback.mime, "image/png");
        assert_eq!(fallback.bytes, PNG.to_vec());
    }

    #[test]
    fn read_cover_rejects_missing_unsupported_and_oversized_covers() {
        let dir = TempDir::new("errors");
        let plain = dir.path.join("plain.wav");
        write_wav(&plain, None);
        assert!(matches!(
            read_cover_sync(&plain),
            Err(MusicError::NotFound(message)) if message == "no cover art"
        ));

        let svg = dir.path.join("svg.wav");
        write_wav(
            &svg,
            Some(&id3v2_tag(&[apic_frame(
                "image/jpeg",
                3,
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
            )])),
        );
        assert!(matches!(
            read_cover_sync(&svg),
            Err(MusicError::NotFound(message)) if message == "不支持的封面格式"
        ));

        let html = dir.path.join("html.wav");
        write_wav(
            &html,
            Some(&id3v2_tag(&[apic_frame(
                "image/png",
                3,
                b"<!DOCTYPE html><html></html>",
            )])),
        );
        assert!(matches!(
            read_cover_sync(&html),
            Err(MusicError::NotFound(message)) if message == "不支持的封面格式"
        ));

        // 刚好超过 2 MiB：lofty 解析成功，由业务上限拒绝。
        let mut over_limit = vec![0xFF, 0xD8, 0xFF, 0xE0];
        over_limit.resize(MAX_COVER_BYTES + 1, 0);
        let oversized = dir.path.join("oversized.wav");
        write_wav(
            &oversized,
            Some(&id3v2_tag(&[apic_frame("image/jpeg", 3, &over_limit)])),
        );
        assert!(matches!(
            read_cover_sync(&oversized),
            Err(MusicError::InvalidInput(message)) if message.contains("exceeds")
        ));

        // 远超上限：lofty allocation_limit 在分配前拒绝并映射为清晰错误，不 OOM。
        let mut huge = vec![0xFF, 0xD8, 0xFF, 0xE0];
        huge.resize(MAX_COVER_BYTES + 3 * 1024 * 1024, 0);
        let huge_path = dir.path.join("huge.wav");
        write_wav(
            &huge_path,
            Some(&id3v2_tag(&[apic_frame("image/jpeg", 3, &huge)])),
        );
        assert!(matches!(
            read_cover_sync(&huge_path),
            Err(MusicError::InvalidInput(message)) if message.contains("exceeds")
        ));
    }

    #[test]
    fn read_cover_rejects_non_audio_extension_and_symlinks() {
        let dir = TempDir::new("paths");
        let valid = dir.path.join("valid.wav");
        write_wav(
            &valid,
            Some(&id3v2_tag(&[apic_frame("image/jpeg", 3, JPEG)])),
        );

        let disguised = dir.path.join("cover.png");
        std::fs::copy(&valid, &disguised).expect("copy disguised");
        assert!(matches!(
            read_cover_sync(&disguised),
            Err(MusicError::InvalidExtension)
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let link = dir.path.join("link.wav");
            symlink(&valid, &link).expect("symlink");
            assert!(matches!(
                read_cover_sync(&link),
                Err(MusicError::InvalidPath(_))
            ));

            let parent = dir.path.join("parent");
            std::fs::create_dir_all(&parent).expect("parent dir");
            let outside = dir.path.join("outside");
            std::fs::create_dir_all(&outside).expect("outside dir");
            let outside_wav = outside.join("secret.wav");
            std::fs::copy(&valid, &outside_wav).expect("copy outside");
            let linked_parent = parent.join("linked");
            symlink(&outside, &linked_parent).expect("parent symlink");
            assert!(matches!(
                read_cover_sync(&linked_parent.join("secret.wav")),
                Err(MusicError::InvalidPath(_))
            ));
        }
    }

    #[test]
    fn bounded_reader_stops_after_budget_and_flags_exceeded() {
        let (mut reader, exceeded) = BoundedReader::new(Cursor::new(vec![7_u8; 32]), 16);
        let mut chunk = [0_u8; 8];
        reader.read_exact(&mut chunk).expect("first read");
        reader.read_exact(&mut chunk).expect("second read");
        assert!(!exceeded.load(Ordering::Relaxed));
        let error = reader.read(&mut chunk).expect_err("budget exceeded");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(exceeded.load(Ordering::Relaxed));
        assert_eq!(reader.read(&mut []).expect("empty read"), 0);
    }

    #[test]
    fn parse_id3v2_size_reads_syncsafe_and_rejects_invalid_headers() {
        let mut header = [0_u8; 10];
        header[..3].copy_from_slice(b"ID3");
        header[3] = 4;
        header[6..10].copy_from_slice(&syncsafe_size(6 * 1024 * 1024));
        assert_eq!(parse_id3v2_size(&header), Some(6 * 1024 * 1024));
        assert_eq!(parse_id3v2_size(&header[..9]), None);
        assert_eq!(parse_id3v2_size(b"NOTID3xxxx"), None);
        header[9] = 0x80;
        assert_eq!(parse_id3v2_size(&header), None);
    }

    #[test]
    fn read_cover_rejects_leading_id3v2_tag_over_budget_before_reading_body() {
        let dir = TempDir::new("id3-budget");
        let path = dir.path.join("huge-id3.mp3");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"ID3");
        bytes.extend_from_slice(&[4, 0, 0]);
        bytes.extend_from_slice(&syncsafe_size(64 * 1024 * 1024));
        bytes.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        std::fs::write(&path, bytes).expect("write header only");

        assert!(matches!(
            read_cover_sync(&path),
            Err(MusicError::InvalidInput(message)) if message.contains("exceeds")
        ));
    }

    #[test]
    fn read_tags_keeps_256_kib_limit_while_cover_reads_larger_cover() {
        let dir = TempDir::new("tag-limit");
        let path = dir.path.join("large-cover.wav");
        let mut image = vec![0xFF, 0xD8, 0xFF, 0xE0];
        image.resize(300 * 1024, 0x11);
        write_wav(
            &path,
            Some(&id3v2_tag(&[apic_frame("image/jpeg", 3, &image)])),
        );

        assert!(matches!(
            read_tags_sync(&path),
            Err(MusicError::Tag(message)) if message.contains("failed to read audio tags")
        ));

        let cover = read_cover_sync(&path).expect("cover path has a larger allocation limit");
        assert_eq!(cover.mime, "image/jpeg");
        assert_eq!(cover.bytes, image);
    }

    #[test]
    fn read_cover_skips_unsupported_picture_and_uses_next_valid() {
        let dir = TempDir::new("skip-invalid");
        let path = dir.path.join("mixed.wav");
        let tag = id3v2_tag(&[
            apic_frame(
                "image/png",
                0,
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
            ),
            apic_frame("image/jpeg", 0, JPEG),
        ]);
        write_wav(&path, Some(&tag));

        let cover = read_cover_sync(&path).expect("valid fallback");
        assert_eq!(cover.mime, "image/jpeg");
        assert_eq!(cover.bytes, JPEG.to_vec());
    }

    fn mp4_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8 + payload.len());
        bytes.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        bytes.extend_from_slice(box_type);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn ogg_page(header_type: u8, sequence: u32, packet: &[u8]) -> Vec<u8> {
        assert!(packet.len() <= 255);
        let mut page = Vec::with_capacity(28 + packet.len());
        page.extend_from_slice(b"OggS");
        page.push(0);
        page.push(header_type);
        page.extend_from_slice(&0_u64.to_le_bytes());
        page.extend_from_slice(&1_u32.to_le_bytes());
        page.extend_from_slice(&sequence.to_le_bytes());
        page.extend_from_slice(&0_u32.to_le_bytes());
        page.push(1);
        page.push(packet.len() as u8);
        page.extend_from_slice(packet);
        page
    }

    fn opus_head(channels: u8, mapping_family: u8) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(19);
        bytes.extend_from_slice(b"OpusHead");
        bytes.push(1);
        bytes.push(channels);
        bytes.extend_from_slice(&312_u16.to_le_bytes());
        bytes.extend_from_slice(&48_000_u32.to_le_bytes());
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        bytes.push(mapping_family);
        bytes
    }

    fn opus_tags(vendor: &[u8], count: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"OpusTags");
        bytes.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        bytes.extend_from_slice(vendor);
        bytes.extend_from_slice(&count.to_le_bytes());
        bytes
    }

    fn flac_block(block_type: u8, last: bool, content: &[u8]) -> Vec<u8> {
        let mut block = Vec::with_capacity(4 + content.len());
        let first = (if last { 0x80 } else { 0 }) | (block_type & 0x7F);
        block.push(first);
        let size = content.len() as u32;
        block.push(((size >> 16) & 0xFF) as u8);
        block.push(((size >> 8) & 0xFF) as u8);
        block.push((size & 0xFF) as u8);
        block.extend_from_slice(content);
        block
    }

    fn flac_with_comment(vendor: &[u8], count: u32) -> Vec<u8> {
        let mut bytes = b"fLaC".to_vec();
        bytes.extend_from_slice(&flac_block(0, false, &[0_u8; 34]));
        let mut comment = Vec::new();
        comment.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        comment.extend_from_slice(vendor);
        comment.extend_from_slice(&count.to_le_bytes());
        bytes.extend_from_slice(&flac_block(4, true, &comment));
        bytes
    }

    fn id3v2_with_footer(major: u8, body: &[u8]) -> Vec<u8> {
        let size = syncsafe_size(body.len());
        let mut tag = Vec::new();
        tag.extend_from_slice(b"ID3");
        tag.extend_from_slice(&[major, 0, 0x10]);
        tag.extend_from_slice(&size);
        tag.extend_from_slice(body);
        tag.extend_from_slice(b"3DI");
        tag.extend_from_slice(&[major, 0, 0x10]);
        tag.extend_from_slice(&size);
        tag
    }

    fn id3v2_4_with_footer(body: &[u8]) -> Vec<u8> {
        id3v2_with_footer(4, body)
    }

    fn tit2_frame(title: &str) -> Vec<u8> {
        let mut body = vec![0_u8];
        body.extend_from_slice(title.as_bytes());
        let mut frame = Vec::new();
        frame.extend_from_slice(b"TIT2");
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&body);
        frame
    }

    fn mpeg_frames() -> Vec<u8> {
        let mut bytes = Vec::new();
        for _ in 0..2 {
            let mut frame = vec![0_u8; 417];
            frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            bytes.extend_from_slice(&frame);
        }
        bytes
    }

    fn mp4_extended_atom(box_type: &[u8; 4], declared_len: u64, payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&1_u32.to_be_bytes());
        bytes.extend_from_slice(box_type);
        bytes.extend_from_slice(&declared_len.to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    /// 116 字节的 C-1 回归夹具：`ilst -> ---- -> mean/name(size32=1, len=16)`；
    /// `----` 声明 48 字节而实际子 atom 消费 56 字节，修复前 lofty 会触发
    /// `uncaught size mismatch` 断言 panic。
    fn mp4_freeform_extended_fixture() -> Vec<u8> {
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\0\0");
        let mut freeform_body = Vec::new();
        freeform_body.extend_from_slice(&mp4_extended_atom(b"mean", 16, &[0_u8; 8]));
        freeform_body.extend_from_slice(&mp4_extended_atom(b"name", 16, &[0_u8; 8]));
        freeform_body.extend_from_slice(&[0_u8; 8]);
        let mut freeform = Vec::new();
        freeform.extend_from_slice(&48_u32.to_be_bytes());
        freeform.extend_from_slice(b"----");
        freeform.extend_from_slice(&freeform_body);
        let ilst = mp4_box(b"ilst", &freeform);
        let mut meta_payload = vec![0_u8; 4];
        meta_payload.extend_from_slice(&ilst);
        let meta = mp4_box(b"meta", &meta_payload);
        let udta = mp4_box(b"udta", &meta);
        let moov = mp4_box(b"moov", &udta);
        let mut bytes = ftyp;
        bytes.extend_from_slice(&moov);
        assert_eq!(bytes.len(), 116);
        bytes
    }

    /// C-R3-1 回归夹具（92 字节）：`ilst` 内 extended `free` 后接伪造 extended `data`。
    fn mp4_ilst_extended_free_fixture() -> Vec<u8> {
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\0\0");
        let mut ilst_body = Vec::new();
        ilst_body.extend_from_slice(&mp4_extended_atom(b"free", 16, &[]));
        ilst_body.extend_from_slice(&mp4_extended_atom(b"data", 24, &[0_u8; 8]));
        let ilst = mp4_box(b"ilst", &ilst_body);
        let mut meta_payload = vec![0_u8; 4];
        meta_payload.extend_from_slice(&ilst);
        let meta = mp4_box(b"meta", &meta_payload);
        let udta = mp4_box(b"udta", &meta);
        let moov = mp4_box(b"moov", &udta);
        let mut bytes = ftyp;
        bytes.extend_from_slice(&moov);
        assert_eq!(bytes.len(), 92);
        bytes
    }

    /// C-R3-3 回归夹具（32 字节）：`moov` 内子 atom 使用 `size32 == 0`。
    fn mp4_moov_inner_zero_size_fixture() -> Vec<u8> {
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\0\0");
        let mut zero_free = Vec::new();
        zero_free.extend_from_slice(&0_u32.to_be_bytes());
        zero_free.extend_from_slice(b"free");
        let moov = mp4_box(b"moov", &zero_free);
        let mut bytes = ftyp;
        bytes.extend_from_slice(&moov);
        assert_eq!(bytes.len(), 32);
        bytes
    }

    /// C-2/C-R3-2 夹具：`meta` payload 为 0..7 字节，随后是伪造超大尺寸的 `ilst` 兄弟 box。
    fn mp4_short_meta_fixture(meta_payload_len: usize) -> Vec<u8> {
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\0\0");
        let meta = mp4_box(b"meta", &vec![0_u8; meta_payload_len]);
        let mut forged_ilst = Vec::new();
        forged_ilst.extend_from_slice(&0x7FFF_FFFF_u32.to_be_bytes());
        forged_ilst.extend_from_slice(b"ilst");
        forged_ilst.extend_from_slice(&[0_u8; 8]);
        let mut udta_payload = meta;
        udta_payload.extend_from_slice(&forged_ilst);
        let udta = mp4_box(b"udta", &udta_payload);
        let moov = mp4_box(b"moov", &udta);
        let mut bytes = ftyp;
        bytes.extend_from_slice(&moov);
        bytes
    }

    /// 红队 140 字节夹具：`ftyp + extended mdat + free(伪 moov)`；利用 lofty
    /// `skip_atom` 的 extended +8 偏移把 `free` 载荷里的伪 `moov` 当成真实 atom。
    fn mp4_red_team_extended_mdat_fixture() -> Vec<u8> {
        let mut bytes = mp4_box(b"ftyp", b"isom\0\0\0\0");
        bytes.extend_from_slice(&mp4_extended_atom(b"mdat", 64, &[0_u8; 48]));
        let pseudo_moov = mp4_box(b"moov", &[0_u8; 44]);
        bytes.extend_from_slice(&mp4_box(b"free", &pseudo_moov));
        assert_eq!(bytes.len(), 140);
        bytes
    }

    /// 红队 4,824 字节夹具：24 字节 ftyp + 600 层嵌套的顶层 `----`（每层 8 字节头）。
    fn mp4_top_level_nested_freeform_fixture() -> Vec<u8> {
        let mut bytes = mp4_box(b"ftyp", b"isom\0\0\0\0isommp41");
        let mut nested = Vec::new();
        for _ in 0..600 {
            nested = mp4_box(b"----", &nested);
        }
        bytes.extend_from_slice(&nested);
        assert_eq!(bytes.len(), 4_824);
        bytes
    }

    fn mp4_with_ilst_freeform_payload(payload: &[u8]) -> Vec<u8> {
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\0\0");
        let freeform = mp4_box(b"----", payload);
        let ilst = mp4_box(b"ilst", &freeform);
        let mut meta_payload = vec![0_u8; 4];
        meta_payload.extend_from_slice(&ilst);
        let meta = mp4_box(b"meta", &meta_payload);
        let udta = mp4_box(b"udta", &meta);
        let moov = mp4_box(b"moov", &udta);
        let mut bytes = ftyp;
        bytes.extend_from_slice(&moov);
        bytes
    }

    fn mp4_ilst_nested_freeform_fixture() -> Vec<u8> {
        mp4_with_ilst_freeform_payload(&mp4_box(b"----", &mp4_box(b"mean", &[0_u8; 8])))
    }

    fn mp4_moov_freeform_fixture() -> Vec<u8> {
        let mut bytes = mp4_box(b"ftyp", b"isom\0\0\0\0");
        let freeform = mp4_box(b"----", &mp4_box(b"mean", &[0_u8; 8]));
        bytes.extend_from_slice(&mp4_box(b"moov", &freeform));
        bytes
    }

    fn mp4_ilst_item_freeform_fixture() -> Vec<u8> {
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\0\0");
        let item = mp4_box(b"covr", &mp4_box(b"----", &mp4_box(b"mean", &[0_u8; 8])));
        let ilst = mp4_box(b"ilst", &item);
        let mut meta_payload = vec![0_u8; 4];
        meta_payload.extend_from_slice(&ilst);
        let meta = mp4_box(b"meta", &meta_payload);
        let udta = mp4_box(b"udta", &meta);
        let moov = mp4_box(b"moov", &udta);
        let mut bytes = ftyp;
        bytes.extend_from_slice(&moov);
        bytes
    }

    /// 构造 `depth` 层嵌套的 `----` atom（每层仅 8 字节头，最内层为空载荷）。
    fn mp4_nested_freeform(depth: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; depth * 8];
        for index in 0..depth {
            let start = index * 8;
            let size = ((depth - index) * 8) as u32;
            bytes[start..start + 4].copy_from_slice(&size.to_be_bytes());
            bytes[start + 4..start + 8].copy_from_slice(b"----");
        }
        bytes
    }

    fn mp4_stsd_payload(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut payload = vec![0_u8; 4];
        payload.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for entry in entries {
            payload.extend_from_slice(entry);
        }
        payload
    }

    /// 构造 `ftyp/moov/trak/mdia(minf(stbl(stsd)))` 的最小 MP4 容器；
    /// `title` 存在时追加 `udta/meta/ilst` 以便验证标签读取。
    fn mp4_fixture(stsd_payload: &[u8], title: Option<&str>) -> Vec<u8> {
        let ftyp = mp4_box(b"ftyp", b"M4A \0\0\0\0isommp42");
        let stsd = mp4_box(b"stsd", stsd_payload);
        let stbl = mp4_box(b"stbl", &stsd);
        let minf = mp4_box(b"minf", &stbl);

        let mut mdhd_payload = vec![0_u8; 12];
        mdhd_payload.extend_from_slice(&44_100_u32.to_be_bytes());
        mdhd_payload.extend_from_slice(&0_u32.to_be_bytes());
        let mdhd = mp4_box(b"mdhd", &mdhd_payload);

        let mut hdlr_payload = vec![0_u8; 8];
        hdlr_payload.extend_from_slice(b"soun");
        hdlr_payload.extend_from_slice(&[0_u8; 12]);
        let hdlr = mp4_box(b"hdlr", &hdlr_payload);

        let mut mdia_payload = mdhd;
        mdia_payload.extend_from_slice(&hdlr);
        mdia_payload.extend_from_slice(&minf);
        let mdia = mp4_box(b"mdia", &mdia_payload);
        let trak = mp4_box(b"trak", &mdia);
        let mut moov_payload = trak;

        if let Some(title) = title {
            let mut data_payload = vec![0, 0, 0, 1, 0, 0, 0, 0];
            data_payload.extend_from_slice(title.as_bytes());
            let data = mp4_box(b"data", &data_payload);
            let title_atom = mp4_box(&[0xA9, b'n', b'a', b'm'], &data);
            let ilst = mp4_box(b"ilst", &title_atom);
            let mut meta_payload = vec![0_u8; 4];
            meta_payload.extend_from_slice(&ilst);
            let meta = mp4_box(b"meta", &meta_payload);
            let udta = mp4_box(b"udta", &meta);
            moov_payload.extend_from_slice(&udta);
        }

        let moov = mp4_box(b"moov", &moov_payload);
        let mut bytes = ftyp;
        bytes.extend_from_slice(&moov);
        bytes
    }

    fn mp4a_esds_atom() -> Vec<u8> {
        let mut payload = vec![0_u8; 4]; // version/flags
        payload.extend_from_slice(&[0x03, 0x19]); // ES_Descriptor
        payload.extend_from_slice(&[0x00, 0x00, 0x00]); // ES_ID + flags
        payload.extend_from_slice(&[0x04, 0x11]); // DecoderConfigDescriptor
        payload.push(0x40); // AAC
        payload.push(0x15); // stream type
        payload.extend_from_slice(&[0, 0, 0]); // buffer size
        payload.extend_from_slice(&[0, 0, 0, 0]); // max bitrate
        payload.extend_from_slice(&[0, 0, 0, 0]); // avg bitrate
        payload.extend_from_slice(&[0x05, 0x02, 0x12, 0x10]); // AudioSpecificConfig
        payload.extend_from_slice(&[0x06, 0x01, 0x02]); // SLConfigDescriptor
        mp4_box(b"esds", &payload)
    }

    fn mp4a_stsd_payload() -> Vec<u8> {
        let mut entry_payload = vec![0_u8; 28];
        entry_payload.extend_from_slice(&mp4a_esds_atom());
        let entry = mp4_box(b"mp4a", &entry_payload);
        mp4_stsd_payload(&[entry])
    }

    fn alac_stsd_payload() -> Vec<u8> {
        let mut alac_payload = vec![0_u8; 28];
        alac_payload[9] = 16; // sample size
        alac_payload[10] = 40; // rice history mult
        alac_payload[11] = 10; // rice initial history
        alac_payload[12] = 14; // rice parameter limit
        alac_payload[13] = 2; // channels
        alac_payload[24..28].copy_from_slice(&44_100_u32.to_be_bytes());
        let inner_alac = mp4_box(b"alac", &alac_payload);
        let mut entry_payload = vec![0_u8; 28];
        entry_payload.extend_from_slice(&inner_alac);
        let entry = mp4_box(b"alac", &entry_payload);
        let stsd_payload = mp4_stsd_payload(&[entry]);
        assert_eq!(stsd_payload.len(), 80);
        stsd_payload
    }

    fn mp4_flac_streaminfo() -> [u8; 34] {
        let mut info = [0_u8; 34];
        info[0..4].copy_from_slice(&[0x10, 0x00, 0x10, 0x00]); // block sizes 4096
        // sample rate 44100 (20 bits) | channels-1=1 (3 bits) | bits-1=15 (5 bits)
        info[10..14].copy_from_slice(&[0x0A, 0xC4, 0x42, 0xF0]);
        info[14..18].copy_from_slice(&44_100_u32.to_be_bytes()); // total samples
        info
    }

    fn flac_stsd_payload() -> Vec<u8> {
        let mut dfla_payload = vec![0_u8; 4]; // version/flags
        dfla_payload.extend_from_slice(&flac_block(0, true, &mp4_flac_streaminfo()));
        let dfla = mp4_box(b"dfLa", &dfla_payload);
        let mut entry_payload = vec![0_u8; 28];
        entry_payload.extend_from_slice(&dfla);
        let entry = mp4_box(b"fLaC", &entry_payload);
        mp4_stsd_payload(&[entry])
    }

    fn flac_with_text_comment(comment: &[u8]) -> Vec<u8> {
        let mut bytes = b"fLaC".to_vec();
        bytes.extend_from_slice(&flac_block(0, false, &[0_u8; 34]));
        let mut body = Vec::new();
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&1_u32.to_le_bytes());
        body.extend_from_slice(&(comment.len() as u32).to_le_bytes());
        body.extend_from_slice(comment);
        bytes.extend_from_slice(&flac_block(4, true, &body));
        bytes
    }

    /// 把任意长度 packet 拆成带正确 lacing 的 Ogg 页序列。
    fn ogg_packet_pages(sequence_start: u32, packet: &[u8]) -> Vec<u8> {
        let mut lacing = Vec::new();
        let mut remaining = packet.len();
        while remaining >= 255 {
            lacing.push(255_u8);
            remaining -= 255;
        }
        lacing.push(remaining as u8);

        let mut out = Vec::new();
        let mut offset = 0_usize;
        for (page_index, chunk) in lacing.chunks(255).enumerate() {
            let content_len: usize = chunk.iter().map(|&len| usize::from(len)).sum();
            let mut page = Vec::with_capacity(27 + chunk.len() + content_len);
            page.extend_from_slice(b"OggS");
            page.push(0);
            page.push(if page_index == 0 { 0x02 } else { 0x00 });
            page.extend_from_slice(&0_u64.to_le_bytes());
            page.extend_from_slice(&1_u32.to_le_bytes());
            page.extend_from_slice(&(sequence_start + page_index as u32).to_le_bytes());
            page.extend_from_slice(&0_u32.to_le_bytes());
            page.push(chunk.len() as u8);
            page.extend_from_slice(chunk);
            page.extend_from_slice(&packet[offset..offset + content_len]);
            offset += content_len;
            out.extend_from_slice(&page);
        }
        assert_eq!(offset, packet.len());
        out
    }

    fn opus_tags_with_comment(comment: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"OpusTags");
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        bytes.extend_from_slice(&(comment.len() as u32).to_le_bytes());
        bytes.extend_from_slice(comment);
        bytes
    }

    fn vorbis_ident() -> Vec<u8> {
        let mut packet = b"\x01vorbis".to_vec();
        packet.extend_from_slice(&0_u32.to_le_bytes());
        packet.push(2);
        packet.extend_from_slice(&44_100_u32.to_le_bytes());
        packet.extend_from_slice(&0_i32.to_le_bytes());
        packet.extend_from_slice(&0_i32.to_le_bytes());
        packet.extend_from_slice(&0_i32.to_le_bytes());
        packet.push(0xB8);
        packet.push(1);
        assert_eq!(packet.len(), 30);
        packet
    }

    fn vorbis_comment_packet() -> Vec<u8> {
        let mut packet = b"\x03vorbis".to_vec();
        packet.extend_from_slice(&0_u32.to_le_bytes());
        packet.extend_from_slice(&0_u32.to_le_bytes());
        packet
    }

    fn vorbis_setup_packet() -> Vec<u8> {
        b"\x05vorbis".to_vec()
    }

    /// 生成一个永远不结束的超大 Ogg 包（所有 lacing 值均为 255），用于验证第三包预检。
    fn ogg_huge_packet(sequence_start: u32, prefix: &[u8], total_len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut remaining = total_len;
        let mut sequence = sequence_start;
        let mut first = true;
        while remaining > 0 {
            let segment_count = remaining.div_ceil(255).min(255);
            let page_content_len = segment_count * 255;
            let mut page = Vec::with_capacity(27 + segment_count + page_content_len);
            page.extend_from_slice(b"OggS");
            page.push(0);
            page.push(0);
            page.extend_from_slice(&0_u64.to_le_bytes());
            page.extend_from_slice(&1_u32.to_le_bytes());
            page.extend_from_slice(&sequence.to_le_bytes());
            page.extend_from_slice(&0_u32.to_le_bytes());
            page.push(segment_count as u8);
            page.extend(std::iter::repeat_n(255_u8, segment_count));
            let content_start = page.len();
            page.resize(content_start + page_content_len, 0);
            if first {
                let copy_len = prefix.len().min(page_content_len);
                page[content_start..content_start + copy_len].copy_from_slice(&prefix[..copy_len]);
                first = false;
            }
            out.extend_from_slice(&page);
            remaining = remaining.saturating_sub(page_content_len);
            sequence += 1;
        }
        out
    }

    fn speex_page() -> Vec<u8> {
        let mut packet = b"Speex   ".to_vec();
        packet.resize(80, 0);
        ogg_page(0x02, 0, &packet)
    }

    fn write_mp3_with_cover(path: &Path, image: &[u8], title: &str) {
        let tag = id3v2_tag(&[apic_frame("image/jpeg", 3, image), tit2_frame(title)]);
        let mut bytes = tag;
        bytes.extend_from_slice(&mpeg_frames());
        std::fs::write(path, bytes).expect("write mp3");
    }

    fn write_flac_with_cover(path: &Path, image: &[u8]) {
        use lofty::config::WriteOptions;
        use lofty::file::{AudioFile as _, TaggedFileExt as _};
        use lofty::picture::{MimeType, Picture, PictureType};
        use lofty::probe::Probe;
        use lofty::tag::{Tag, TagType};

        let mut bytes = b"fLaC".to_vec();
        bytes.extend_from_slice(&flac_block(0, true, &[0_u8; 34]));
        std::fs::write(path, bytes).expect("write minimal flac");
        let mut tagged = Probe::open(path)
            .expect("open flac")
            .guess_file_type()
            .expect("guess flac")
            .read()
            .expect("read flac");
        if !tagged.contains_tag_type(TagType::VorbisComments) {
            tagged.insert_tag(Tag::new(TagType::VorbisComments));
        }
        let tag = tagged.primary_tag_mut().expect("flac tag");
        tag.push_picture(
            Picture::unchecked(image.to_vec())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .build(),
        );
        tagged
            .save_to_path(path, WriteOptions::default())
            .expect("save flac");
    }

    fn write_opus_with_cover(path: &Path, image: &[u8]) {
        use lofty::config::WriteOptions;
        use lofty::file::{AudioFile as _, TaggedFileExt as _};
        use lofty::picture::{MimeType, Picture, PictureType};
        use lofty::probe::Probe;

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.opus");
        std::fs::copy(fixture, path).expect("copy tiny opus");
        let mut tagged = Probe::open(path)
            .expect("open opus")
            .guess_file_type()
            .expect("guess opus")
            .read()
            .expect("read opus");
        let tag = tagged.primary_tag_mut().expect("opus tag");
        tag.push_picture(
            Picture::unchecked(image.to_vec())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .build(),
        );
        tagged
            .save_to_path(path, WriteOptions::default())
            .expect("save opus");
    }

    fn write_mp3_with_huge_priv(path: &Path) {
        const PRIV_BODY_BYTES: usize = 64 * 1024 * 1024 - 64;
        let mut frame_header = Vec::new();
        frame_header.extend_from_slice(b"PRIV");
        frame_header.extend_from_slice(&(PRIV_BODY_BYTES as u32).to_be_bytes());
        frame_header.extend_from_slice(&[0, 0]);
        let tag_body_len = frame_header.len() + PRIV_BODY_BYTES;
        let frames = mpeg_frames();
        let mut file = std::fs::File::create(path).expect("create huge priv mp3");
        file.write_all(b"ID3").expect("write id3 magic");
        file.write_all(&[3, 0, 0]).expect("write id3 version");
        file.write_all(&syncsafe_size(tag_body_len))
            .expect("write id3 size");
        file.write_all(&frame_header).expect("write priv header");
        let total_len = 10 + tag_body_len + frames.len();
        file.set_len(total_len as u64).expect("sparse file len");
        file.seek(SeekFrom::Start((10 + tag_body_len) as u64))
            .expect("seek to mpeg frames");
        file.write_all(&frames).expect("write mpeg frames");
        file.sync_all().expect("sync huge priv mp3");
    }

    #[test]
    fn malformed_extended_size_m4a_is_rejected_before_lofty() {
        let dir = TempDir::new("mp4-extended");
        let path = dir.path.join("malformed.m4a");
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\0\0");
        let mut covr = Vec::new();
        covr.extend_from_slice(&1_u32.to_be_bytes());
        covr.extend_from_slice(b"covr");
        covr.extend_from_slice(&8_u64.to_be_bytes());
        let ilst = mp4_box(b"ilst", &covr);
        let mut meta_payload = vec![0_u8; 4];
        meta_payload.extend_from_slice(&ilst);
        let meta = mp4_box(b"meta", &meta_payload);
        let udta = mp4_box(b"udta", &meta);
        let moov = mp4_box(b"moov", &udta);
        let mut bytes = ftyp;
        bytes.extend_from_slice(&moov);
        assert_eq!(
            bytes.len(),
            68,
            "regression fixture must stay exactly 68 bytes"
        );
        std::fs::write(&path, &bytes).expect("write malformed m4a");

        let tags = read_tags_sync(&path).expect_err("malformed m4a tags must be rejected");
        let cover = read_cover_sync(&path).expect_err("malformed m4a cover must be rejected");
        for error in [tags, cover] {
            assert!(
                matches!(error, MusicError::Tag(ref message) if message == "invalid mp4 container structure"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn malformed_opus_channels_zero_is_rejected_before_lofty() {
        let dir = TempDir::new("opus-channels");
        let path = dir.path.join("malformed.opus");
        let mut bytes = ogg_page(0x02, 0, &opus_head(0, 0));
        bytes.extend_from_slice(&ogg_page(0x00, 1, &opus_tags(b"", 0)));
        assert_eq!(
            bytes.len(),
            91,
            "regression fixture must stay exactly 91 bytes"
        );
        std::fs::write(&path, &bytes).expect("write malformed opus");

        let tags = read_tags_sync(&path).expect_err("malformed opus tags must be rejected");
        let cover = read_cover_sync(&path).expect_err("malformed opus cover must be rejected");
        for error in [tags, cover] {
            assert!(
                matches!(error, MusicError::Tag(ref message) if message == "invalid opus header"),
                "{error:?}"
            );
        }
    }

    fn assert_too_many_comments(path: &Path) {
        let started = Instant::now();
        let tags = read_tags_sync(path).expect_err("excessive comments must be rejected");
        let cover = read_cover_sync(path).expect_err("excessive comments must be rejected");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "excessive comment rejection must be immediate: {:?}",
            started.elapsed()
        );
        for error in [tags, cover] {
            assert!(
                matches!(error, MusicError::InvalidInput(ref message) if message == "too many vorbis comments"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn excessive_vorbis_comment_count_is_rejected_fast_for_opus_and_flac() {
        let dir = TempDir::new("comment-count");
        for count in [100_000_u32, 1_190_000_u32] {
            let opus_path = dir.path.join(format!("comments-{count}.opus"));
            let mut opus = ogg_page(0x02, 0, &opus_head(1, 0));
            opus.extend_from_slice(&ogg_page(0x00, 1, &opus_tags(b"", count)));
            std::fs::write(&opus_path, opus).expect("write excessive opus comments");
            assert_too_many_comments(&opus_path);

            let flac_path = dir.path.join(format!("comments-{count}.flac"));
            let flac = flac_with_comment(b"", count);
            std::fs::write(&flac_path, flac).expect("write excessive flac comments");
            assert_too_many_comments(&flac_path);
        }
    }

    #[test]
    fn mp4_freeform_extended_size_children_are_rejected_for_both_extensions() {
        let dir = TempDir::new("mp4-freeform");
        let bytes = mp4_freeform_extended_fixture();
        assert_eq!(bytes.len(), 116);
        for name in ["freeform.m4a", "freeform.mp3"] {
            let path = dir.path.join(name);
            std::fs::write(&path, &bytes).expect("write freeform mp4");
            let tags = read_tags_sync(&path).expect_err("freeform extended size must be rejected");
            let cover =
                read_cover_sync(&path).expect_err("freeform extended size must be rejected");
            let write = write_tags_sync(&path, &MusicTagPatch::default())
                .expect_err("freeform extended size must be rejected");
            for error in [tags, cover, write] {
                assert!(
                    matches!(error, MusicError::Tag(ref message) if message == "invalid mp4 container structure"),
                    "{error:?}"
                );
            }
            assert_eq!(std::fs::read(&path).expect("read freeform"), bytes);
        }
    }

    #[test]
    fn mp4_short_meta_payload_is_rejected_for_0_to_7_bytes() {
        let dir = TempDir::new("mp4-short-meta");
        for payload_len in 0..=7_usize {
            let bytes = mp4_short_meta_fixture(payload_len);
            for name in ["short.m4a", "short.mp3"] {
                let path = dir.path.join(name);
                std::fs::write(&path, &bytes).expect("write short meta mp4");
                let tags = read_tags_sync(&path).expect_err("short meta must be rejected");
                let cover = read_cover_sync(&path).expect_err("short meta must be rejected");
                let write = write_tags_sync(&path, &MusicTagPatch::default())
                    .expect_err("short meta must be rejected");
                for error in [tags, cover, write] {
                    assert!(
                        matches!(error, MusicError::Tag(ref message) if message == "invalid mp4 container structure"),
                        "{error:?}"
                    );
                }
                assert_eq!(std::fs::read(&path).expect("read short meta"), bytes);
            }
        }
    }

    #[test]
    fn mp4_ilst_extended_free_is_rejected_for_read_cover_and_write() {
        let dir = TempDir::new("mp4-ilst-extended-free");
        let bytes = mp4_ilst_extended_free_fixture();
        assert_eq!(bytes.len(), 92);
        for name in ["extended-free.m4a", "extended-free.mp3"] {
            let path = dir.path.join(name);
            std::fs::write(&path, &bytes).expect("write extended free fixture");
            let tags = read_tags_sync(&path).expect_err("extended ilst free must be rejected");
            let cover = read_cover_sync(&path).expect_err("extended ilst free must be rejected");
            let write = write_tags_sync(&path, &MusicTagPatch::default())
                .expect_err("extended ilst free must be rejected");
            for error in [tags, cover, write] {
                assert!(
                    matches!(error, MusicError::Tag(ref message) if message == "invalid mp4 container structure"),
                    "{error:?}"
                );
            }
            assert_eq!(std::fs::read(&path).expect("read fixture"), bytes);
        }
    }

    #[test]
    fn mp4_moov_inner_zero_size_is_rejected_for_read_cover_and_write() {
        let dir = TempDir::new("mp4-moov-zero");
        let bytes = mp4_moov_inner_zero_size_fixture();
        assert_eq!(bytes.len(), 32);
        for name in ["zero-size.m4a", "zero-size.mp3"] {
            let path = dir.path.join(name);
            std::fs::write(&path, &bytes).expect("write zero-size fixture");
            let tags = read_tags_sync(&path).expect_err("moov inner size32==0 must be rejected");
            let cover = read_cover_sync(&path).expect_err("moov inner size32==0 must be rejected");
            let write = write_tags_sync(&path, &MusicTagPatch::default())
                .expect_err("moov inner size32==0 must be rejected");
            for error in [tags, cover, write] {
                assert!(
                    matches!(error, MusicError::Tag(ref message) if message == "invalid mp4 container structure"),
                    "{error:?}"
                );
            }
            assert_eq!(std::fs::read(&path).expect("read fixture"), bytes);
        }
    }

    #[test]
    fn mp4_top_level_mdat_extended_and_zero_size_are_rejected() {
        let dir = TempDir::new("mp4-top-level-mdat");
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\0\0");

        let mut extended = ftyp.clone();
        extended.extend_from_slice(&mp4_extended_atom(b"mdat", 32, &[0_u8; 16]));
        let mut zero = ftyp;
        zero.extend_from_slice(&0_u32.to_be_bytes());
        zero.extend_from_slice(b"mdat");
        zero.extend_from_slice(&[0_u8; 16]);

        let cases = [
            ("extended", extended),
            ("zero", zero),
            ("red-team-140", mp4_red_team_extended_mdat_fixture()),
        ];
        for (label, bytes) in cases {
            for name in ["mdat.m4a", "mdat.mp3"] {
                let path = dir.path.join(format!("{label}-{name}"));
                std::fs::write(&path, &bytes).expect("write mdat fixture");

                let mut file = std::fs::File::open(&path).expect("open mdat fixture");
                let mut io = PrecheckIo::new(&mut file).expect("precheck io");
                assert!(
                    matches!(precheck_mp4(&mut io), Err(PrecheckError::InvalidMp4)),
                    "top-level {label} mdat must be rejected by precheck"
                );

                let tags = read_tags_sync(&path)
                    .expect_err("top-level extended/zero mdat must be rejected");
                let cover = read_cover_sync(&path)
                    .expect_err("top-level extended/zero mdat must be rejected");
                let write = write_tags_sync(&path, &MusicTagPatch::default())
                    .expect_err("top-level extended/zero mdat must be rejected");
                for error in [tags, cover, write] {
                    assert!(
                        matches!(error, MusicError::Tag(ref message) if message == "invalid mp4 container structure"),
                        "{label} {name}: {error:?}"
                    );
                }
                assert_eq!(std::fs::read(&path).expect("read mdat fixture"), bytes);
            }
        }
    }

    #[test]
    fn mp4_freeform_outside_ilst_or_nested_is_rejected_without_stack_overflow() {
        let dir = TempDir::new("mp4-freeform-scopes");
        let top_level = mp4_top_level_nested_freeform_fixture();
        assert_eq!(top_level.len(), 4_824);
        let cases = [
            ("top-level-600", top_level),
            ("moov-normal", mp4_moov_freeform_fixture()),
            ("ilst-item", mp4_ilst_item_freeform_fixture()),
            ("ilst-nested", mp4_ilst_nested_freeform_fixture()),
            (
                "ilst-unknown",
                mp4_with_ilst_freeform_payload(&mp4_box(b"free", &[0_u8; 8])),
            ),
            (
                "ilst-container",
                mp4_with_ilst_freeform_payload(&mp4_box(b"moov", &mp4_box(b"mean", &[0_u8; 8]))),
            ),
        ];
        for (label, bytes) in cases {
            for name in ["freeform.m4a", "freeform.mp3"] {
                let path = dir.path.join(format!("{label}-{name}"));
                std::fs::write(&path, &bytes).expect("write freeform fixture");
                let tags = read_tags_sync(&path).expect_err("invalid freeform must be rejected");
                let cover = read_cover_sync(&path).expect_err("invalid freeform must be rejected");
                let write = write_tags_sync(&path, &MusicTagPatch::default())
                    .expect_err("invalid freeform must be rejected");
                for error in [tags, cover, write] {
                    assert!(
                        matches!(error, MusicError::Tag(ref message) if message == "invalid mp4 container structure"),
                        "{label} {name}: {error:?}"
                    );
                }
                assert_eq!(std::fs::read(&path).expect("read freeform fixture"), bytes);
            }
        }

        // 正对照：`ilst -> ----` 内只含 mean/name/data 叶子 atom 必须通过预检。
        let mut leaf_payload = Vec::new();
        leaf_payload.extend_from_slice(&mp4_box(b"mean", &[0_u8; 8]));
        leaf_payload.extend_from_slice(&mp4_box(b"name", &[0_u8; 8]));
        leaf_payload.extend_from_slice(&mp4_box(b"data", &[0_u8; 8]));
        let valid = mp4_with_ilst_freeform_payload(&leaf_payload);
        let valid_path = dir.path.join("valid-freeform.m4a");
        std::fs::write(&valid_path, &valid).expect("write valid freeform");
        let mut file = std::fs::File::open(&valid_path).expect("open valid freeform");
        let mut io = PrecheckIo::new(&mut file).expect("precheck io");
        precheck_mp4(&mut io).expect("freeform leaf atoms must pass precheck");
    }

    #[test]
    fn mp4_stsd_nested_freeform_is_rejected_without_stack_overflow() {
        let dir = TempDir::new("mp4-stsd-freeform");
        for depth in [600_usize, 10_000] {
            let entry = mp4_nested_freeform(depth);
            let stsd_payload = mp4_stsd_payload(&[entry]);
            let bytes = mp4_fixture(&stsd_payload, None);
            let path = dir.path.join(format!("nested-{depth}.m4a"));
            std::fs::write(&path, &bytes).expect("write nested stsd fixture");

            let started = Instant::now();
            let tags = read_tags_sync(&path).expect_err("nested stsd freeform must be rejected");
            let cover = read_cover_sync(&path).expect_err("nested stsd freeform must be rejected");
            let write = write_tags_sync(&path, &MusicTagPatch::default())
                .expect_err("nested stsd freeform must be rejected");
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "stsd freeform rejection must be immediate: {:?}",
                started.elapsed()
            );
            for error in [tags, cover, write] {
                assert!(
                    matches!(error, MusicError::Tag(ref message) if message == "invalid mp4 container structure"),
                    "depth {depth}: {error:?}"
                );
            }
            assert_eq!(std::fs::read(&path).expect("read nested fixture"), bytes);
        }
    }

    #[test]
    fn mp4_stsd_sample_entry_children_nested_freeform_is_rejected() {
        let dir = TempDir::new("mp4-stsd-entries");
        let nested = mp4_nested_freeform(600);

        let mut mp4a_entry_payload = vec![0_u8; 28];
        mp4a_entry_payload.extend_from_slice(&nested);
        let mp4a_entry = mp4_box(b"mp4a", &mp4a_entry_payload);

        let mut flac_entry_payload = vec![0_u8; 28];
        flac_entry_payload.extend_from_slice(&nested);
        let flac_entry = mp4_box(b"fLaC", &flac_entry_payload);

        // alac 的 stsd payload 必须恰好 80 字节，嵌套 `----` 位于 offset 44。
        let inner_nested = mp4_box(b"----", &[0_u8; 20]); // size 28
        let outer_nested = mp4_box(b"----", &inner_nested); // size 36
        assert_eq!(outer_nested.len(), 36);
        let mut alac_entry_payload = vec![0_u8; 28];
        alac_entry_payload.extend_from_slice(&outer_nested);
        let alac_entry = mp4_box(b"alac", &alac_entry_payload);
        let alac_stsd = mp4_stsd_payload(&[alac_entry]);
        assert_eq!(alac_stsd.len(), 80);
        assert_eq!(&alac_stsd[44..48], &outer_nested[..4]);

        let short_entry_nested = mp4_nested_freeform(600);
        let cases = [
            ("mp4a", mp4_stsd_payload(&[mp4a_entry])),
            ("fLaC", mp4_stsd_payload(&[flac_entry])),
            ("alac", alac_stsd),
            ("mp4a-short-entry", {
                // entry 声明长度不足 36 字节，但 lofty 仍会从 offset 44 调用 next()。
                let mut payload = vec![0_u8; 4];
                payload.extend_from_slice(&1_u32.to_be_bytes());
                payload.extend_from_slice(&mp4_box(b"mp4a", &[0_u8; 8]));
                payload.extend_from_slice(&[0_u8; 20]);
                assert_eq!(payload.len(), 44);
                payload.extend_from_slice(&short_entry_nested);
                payload
            }),
        ];
        for (label, stsd_payload) in cases {
            let bytes = mp4_fixture(&stsd_payload, None);
            let path = dir.path.join(format!("{label}.m4a"));
            std::fs::write(&path, &bytes).expect("write sample entry fixture");

            let started = Instant::now();
            let tags = read_tags_sync(&path).expect_err("nested sample entry must be rejected");
            let cover = read_cover_sync(&path).expect_err("nested sample entry must be rejected");
            let write = write_tags_sync(&path, &MusicTagPatch::default())
                .expect_err("nested sample entry must be rejected");
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "{label} rejection must be immediate: {:?}",
                started.elapsed()
            );
            for error in [tags, cover, write] {
                assert!(
                    matches!(error, MusicError::Tag(ref message) if message == "invalid mp4 container structure"),
                    "{label}: {error:?}"
                );
            }
            assert_eq!(
                std::fs::read(&path).expect("read sample entry fixture"),
                bytes
            );
        }
    }

    #[test]
    fn mp4_stsd_short_payload_excessive_entries_and_bad_children_are_rejected() {
        let dir = TempDir::new("mp4-stsd-invalid");
        let mut excessive = vec![0_u8; 4];
        excessive.extend_from_slice(&129_u32.to_be_bytes());
        let mut short_size_entry = vec![0_u8; 4];
        short_size_entry.extend_from_slice(b"free");
        let short_child = {
            let mut payload = vec![0_u8; 4];
            payload.extend_from_slice(&1_u32.to_be_bytes());
            let mut entry_payload = vec![0_u8; 28];
            entry_payload.extend_from_slice(&short_size_entry);
            payload.extend_from_slice(&mp4_box(b"mp4a", &entry_payload));
            payload
        };
        let short_dfla = {
            let mut entry_payload = vec![0_u8; 28];
            entry_payload.extend_from_slice(&8_u32.to_be_bytes());
            entry_payload.extend_from_slice(b"dfLa");
            mp4_stsd_payload(&[mp4_box(b"fLaC", &entry_payload)])
        };
        let cases = [
            ("short-payload", vec![0_u8; 7]),
            ("excessive-entries", excessive),
            ("short-child", short_child),
            ("short-dfla", short_dfla),
        ];
        for (label, stsd_payload) in cases {
            let bytes = mp4_fixture(&stsd_payload, None);
            let path = dir.path.join(format!("{label}.m4a"));
            std::fs::write(&path, &bytes).expect("write invalid stsd fixture");

            let mut file = std::fs::File::open(&path).expect("open invalid stsd fixture");
            let mut io = PrecheckIo::new(&mut file).expect("precheck io");
            assert!(
                matches!(precheck_mp4(&mut io), Err(PrecheckError::InvalidMp4)),
                "{label} must fail precheck"
            );
            let tags = read_tags_sync(&path).expect_err("invalid stsd must be rejected");
            let cover = read_cover_sync(&path).expect_err("invalid stsd must be rejected");
            let write = write_tags_sync(&path, &MusicTagPatch::default())
                .expect_err("invalid stsd must be rejected");
            for error in [tags, cover, write] {
                assert!(
                    matches!(error, MusicError::Tag(ref message) if message == "invalid mp4 container structure"),
                    "{label}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn valid_mp4a_alac_and_flac_m4a_pass_precheck_and_tag_reads() {
        let dir = TempDir::new("mp4-valid-stsd");
        let cases = [
            ("mp4a", mp4a_stsd_payload()),
            ("alac", alac_stsd_payload()),
            ("fLaC", flac_stsd_payload()),
        ];
        for (label, stsd_payload) in cases {
            let bytes = mp4_fixture(&stsd_payload, Some("m4a-title"));
            let path = dir.path.join(format!("valid-{label}.m4a"));
            std::fs::write(&path, &bytes).expect("write valid m4a");

            let mut file = std::fs::File::open(&path).expect("open valid m4a");
            let mut io = PrecheckIo::new(&mut file).expect("precheck io");
            precheck_mp4(&mut io).unwrap_or_else(|error| panic!("{label}: {error:?}"));

            let tags = read_tags_sync(&path).unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert_eq!(tags.title.as_deref(), Some("m4a-title"), "{label}");
            assert!(tags.duration_secs.is_some(), "{label}");
        }
    }

    #[test]
    fn unc_and_device_paths_are_rejected_before_filesystem_access() {
        for raw in [
            r"\\attacker\share\x.wav",
            "//attacker/share/x.wav",
            r"\\?\UNC\a\b\x.wav",
        ] {
            let path = Path::new(raw);
            let error = validate_parent_chain(path).expect_err("UNC/device path must be rejected");
            assert!(
                matches!(error, MusicError::InvalidPath(_)),
                "{raw}: {error:?}"
            );
            let tags = read_tags_sync(path).expect_err("UNC/device path must be rejected");
            let cover = read_cover_sync(path).expect_err("UNC/device path must be rejected");
            let write = write_tags_sync(path, &MusicTagPatch::default())
                .expect_err("UNC/device path must be rejected");
            for error in [tags, cover, write] {
                assert!(
                    matches!(error, MusicError::InvalidPath(_)),
                    "{raw}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn read_cover_accepts_exactly_two_mib_and_rejects_one_byte_over() {
        let dir = TempDir::new("cover-limit");
        let mut compliant = vec![0xFF, 0xD8, 0xFF, 0xE0];
        compliant.resize(MAX_COVER_BYTES, 0x11);
        let path = dir.path.join("max.wav");
        write_wav(
            &path,
            Some(&id3v2_tag(&[apic_frame("image/jpeg", 3, &compliant)])),
        );
        let cover = read_cover_sync(&path).expect("2 MiB cover must pass");
        assert_eq!(cover.mime, "image/jpeg");
        assert_eq!(cover.bytes, compliant);

        let mut oversized = compliant;
        oversized.push(0x11);
        let over_path = dir.path.join("over.wav");
        write_wav(
            &over_path,
            Some(&id3v2_tag(&[apic_frame("image/jpeg", 3, &oversized)])),
        );
        let error = read_cover_sync(&over_path).expect_err(">2 MiB cover must be rejected");
        assert!(
            matches!(error, MusicError::InvalidInput(ref message) if message.contains("exceeds")),
            "{error:?}"
        );
    }

    #[test]
    fn read_tags_rejects_large_text_comments_under_256_kib_limit_for_flac_and_ogg() {
        let dir = TempDir::new("large-comment");
        let mut comment = b"COMMENT=".to_vec();
        comment.resize(300 * 1024, b'a');

        let flac = dir.path.join("large-comment.flac");
        std::fs::write(&flac, flac_with_text_comment(&comment)).expect("write flac");
        let error = read_tags_sync(&flac).expect_err("flac large comment must be rejected");
        assert!(
            matches!(error, MusicError::Tag(ref message) if message.contains("failed to read audio tags")),
            "{error:?}"
        );

        let opus = dir.path.join("large-comment.opus");
        let mut bytes = ogg_packet_pages(0, &opus_head(1, 0));
        bytes.extend_from_slice(&ogg_packet_pages(1, &opus_tags_with_comment(&comment)));
        std::fs::write(&opus, bytes).expect("write opus");
        let error = read_tags_sync(&opus).expect_err("opus large comment must be rejected");
        assert!(
            matches!(error, MusicError::Tag(ref message) if message.contains("failed to read audio tags")),
            "{error:?}"
        );
    }

    #[test]
    fn flac_picture_block_over_three_mib_is_rejected_for_read_cover_and_write() {
        let dir = TempDir::new("flac-huge-picture");
        let path = dir.path.join("huge-picture.flac");
        let mut bytes = b"fLaC".to_vec();
        bytes.extend_from_slice(&flac_block(0, false, &[0_u8; 34]));
        bytes.extend_from_slice(&flac_block(6, true, &vec![0_u8; 3 * 1024 * 1024 + 1]));
        std::fs::write(&path, &bytes).expect("write huge picture flac");

        let tags = read_tags_sync(&path).expect_err("huge FLAC picture must be rejected");
        let cover = read_cover_sync(&path).expect_err("huge FLAC picture must be rejected");
        let write = write_tags_sync(&path, &MusicTagPatch::default())
            .expect_err("huge FLAC picture must be rejected on write");
        for error in [tags, cover, write] {
            assert!(
                matches!(error, MusicError::InvalidInput(ref message) if message.contains("exceeds")),
                "{error:?}"
            );
        }
        assert_eq!(std::fs::read(&path).expect("read flac"), bytes);
    }

    #[test]
    fn id3v2_footer_flag_is_skipped_for_v2_3_and_v2_4() {
        for major in [3_u8, 4] {
            let mut header = [0_u8; 10];
            header[..3].copy_from_slice(b"ID3");
            header[3] = major;
            header[5] = 0x10;
            header[6..10].copy_from_slice(&syncsafe_size(32));
            assert_eq!(id3v2_total_bytes(&header), Some(10 + 32 + 10));
        }

        let dir = TempDir::new("id3v2-3-footer");
        let path = dir.path.join("footer-v3.flac");
        let mut bytes = id3v2_with_footer(3, &[0_u8; 32]);
        bytes.extend_from_slice(&flac_with_comment(b"", 100_000));
        std::fs::write(&path, &bytes).expect("write v3 footer flac");
        let mut file = std::fs::File::open(&path).expect("open footer flac");
        let mut io = PrecheckIo::new(&mut file).expect("precheck io");
        let error = precheck_flac(&mut io, false).expect_err("fake flac block must be rejected");
        assert!(
            matches!(error, PrecheckError::TooManyVorbisComments),
            "{error:?}"
        );

        let valid_path = dir.path.join("valid-footer-v3.flac");
        let mut valid = id3v2_with_footer(3, &[0_u8; 32]);
        valid.extend_from_slice(&flac_with_comment(b"", 0));
        std::fs::write(&valid_path, &valid).expect("write valid v3 footer flac");
        let mut file = std::fs::File::open(&valid_path).expect("open valid footer flac");
        let mut io = PrecheckIo::new(&mut file).expect("precheck io");
        precheck_flac(&mut io, false).expect("v3 footer layout must pass precheck");
    }

    #[test]
    fn disguised_speex_ogg_is_rejected_by_file_type_whitelist() {
        let dir = TempDir::new("speex-disguised");
        let path = dir.path.join("speex.mp3");
        std::fs::write(&path, speex_page()).expect("write speex");
        let started = Instant::now();
        let tags = read_tags_sync(&path).expect_err("speex must be rejected");
        let cover = read_cover_sync(&path).expect_err("speex must be rejected");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "speex must be rejected before lofty: {:?}",
            started.elapsed()
        );
        for error in [tags, cover] {
            assert!(
                matches!(error, MusicError::Tag(ref message) if message == "unsupported audio container"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn disguised_vorbis_huge_setup_packet_is_rejected_before_lofty() {
        let dir = TempDir::new("vorbis-setup");
        let path = dir.path.join("vorbis.mp3");
        let mut bytes = ogg_page(0x02, 0, &vorbis_ident());
        bytes.extend_from_slice(&ogg_page(0x00, 1, &vorbis_comment_packet()));
        bytes.extend_from_slice(&ogg_huge_packet(2, &vorbis_setup_packet(), 300 * 1024));
        std::fs::write(&path, &bytes).expect("write vorbis");
        let started = Instant::now();
        let tags = read_tags_sync(&path).expect_err("huge vorbis setup must be rejected");
        let cover = read_cover_sync(&path).expect_err("huge vorbis setup must be rejected");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "vorbis setup precheck must be immediate: {:?}",
            started.elapsed()
        );
        for error in [tags, cover] {
            assert!(
                matches!(error, MusicError::Tag(ref message) if message == "invalid ogg container structure"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn id3v2_prefixed_flac_disguised_as_mp3_is_prechecked() {
        let dir = TempDir::new("id3-flac");
        let path = dir.path.join("flac.mp3");
        let mut bytes = id3v2_tag(&[]);
        bytes.extend_from_slice(&flac_with_comment(b"", 1_190_000));
        std::fs::write(&path, &bytes).expect("write id3+flac");
        assert_too_many_comments(&path);
    }

    #[test]
    fn flac_id3v2_4_footer_is_skipped_before_marker_validation() {
        let dir = TempDir::new("flac-id3v2-footer");
        let path = dir.path.join("footer.flac");
        let mut bytes = id3v2_4_with_footer(&[0_u8; 32]);
        bytes.extend_from_slice(&flac_with_comment(b"", 100_000));
        std::fs::write(&path, &bytes).expect("write footer flac");

        let started = Instant::now();
        let _tags = read_tags_sync(&path).expect_err("fake flac block must be rejected");
        let _cover = read_cover_sync(&path).expect_err("fake flac block must be rejected");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "footer flac rejection must be immediate: {:?}",
            started.elapsed()
        );

        // 直接调用预检：必须跳过 ID3v2.4 footer 后才读取 fLaC 魔数并校验 metadata block。
        let mut file = std::fs::File::open(&path).expect("open footer flac");
        let mut io = PrecheckIo::new(&mut file).expect("precheck io");
        let error = precheck_flac(&mut io, false).expect_err("fake flac block must be rejected");
        assert!(
            matches!(error, PrecheckError::TooManyVorbisComments),
            "{error:?}"
        );

        // 正对照：符合规范的 footer 布局 + 合法 FLAC block 必须能通过预检。
        let valid_path = dir.path.join("valid-footer.flac");
        let mut valid = id3v2_4_with_footer(&[0_u8; 32]);
        valid.extend_from_slice(&flac_with_comment(b"", 0));
        std::fs::write(&valid_path, &valid).expect("write valid footer flac");
        let mut file = std::fs::File::open(&valid_path).expect("open valid footer flac");
        let mut io = PrecheckIo::new(&mut file).expect("precheck io");
        precheck_flac(&mut io, false).expect("valid footer layout must pass precheck");
    }

    #[test]
    fn mp3_with_large_priv_frame_is_stopped_by_bounded_reader() {
        let dir = TempDir::new("mp3-priv");
        let path = dir.path.join("priv.mp3");
        write_mp3_with_huge_priv(&path);
        let started = Instant::now();
        let error = read_tags_sync(&path).expect_err("huge PRIV must be bounded");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "bounded PRIV read must stop immediately: {:?}",
            started.elapsed()
        );
        assert!(
            matches!(error, MusicError::Tag(ref message) if message.contains("read budget")),
            "{error:?}"
        );
    }

    #[test]
    fn read_tags_succeeds_with_id3v2_4_large_cover_mp3() {
        let dir = TempDir::new("mp3-id3v24-cover");
        let path = dir.path.join("cover24.mp3");
        let mut image = vec![0_u8; MAX_COVER_BYTES];
        image[..4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
        let tag = id3v2_4_tag(&[
            apic_frame_v24("image/jpeg", 3, &image),
            tit2_frame_v24("v24-title"),
        ]);
        let mut bytes = tag;
        bytes.extend_from_slice(&mpeg_frames());
        std::fs::write(&path, &bytes).expect("write id3v24 mp3");
        let tags = read_tags_sync(&path).expect("id3v24 large cover tags");
        assert_eq!(tags.title.as_deref(), Some("v24-title"));
    }

    #[test]
    fn read_tags_accepts_valid_vorbis_headers() {
        let dir = TempDir::new("vorbis-valid");
        let path = dir.path.join("valid.ogg");
        let mut bytes = ogg_page(0x02, 0, &vorbis_ident());
        bytes.extend_from_slice(&ogg_page(0x00, 1, &vorbis_comment_packet()));
        bytes.extend_from_slice(&ogg_page(0x00, 2, &vorbis_setup_packet()));
        std::fs::write(&path, &bytes).expect("write valid vorbis");
        read_tags_sync(&path).expect("valid vorbis tags");
    }

    #[test]
    fn read_tags_handles_max_cover_within_allocation_contract() {
        let dir = TempDir::new("large-cover-tags");
        let mut image = vec![0_u8; MAX_COVER_BYTES];
        image[..4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);

        // MP3 的 APIC 以流式方式跳过，预算由 APIC allowance 覆盖。
        let mp3 = dir.path.join("cover.mp3");
        write_mp3_with_cover(&mp3, &image, "cover-title");
        let tags = read_tags_sync(&mp3).expect("mp3 large cover tags");
        assert_eq!(tags.title.as_deref(), Some("cover-title"));

        // FLAC PICTURE block 在 read_cover_art(false) 下按 seek 跳过，仍受 3 MiB 预检约束。
        let flac = dir.path.join("cover.flac");
        write_flac_with_cover(&flac, &image);
        read_tags_sync(&flac).expect("flac large cover tags");

        // Opus 的 Vorbis comment 必须整块读入，超过 256 KiB allocation limit 必须拒绝。
        let opus = dir.path.join("cover.opus");
        write_opus_with_cover(&opus, &image);
        let error = read_tags_sync(&opus).expect_err("opus large comment must be rejected");
        assert!(
            matches!(error, MusicError::Tag(ref message) if message.contains("failed to read audio tags")),
            "{error:?}"
        );
        let cover = read_cover_sync(&opus).expect("opus 2 MiB cover must still be readable");
        assert_eq!(cover.bytes, image);
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_nofollow_rejects_fifo_without_blocking() {
        use std::process::Command;
        use std::sync::mpsc;

        let dir = TempDir::new("fifo");
        let path = dir.path.join("pipe.wav");
        let status = Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo command");
        assert!(status.success(), "mkfifo failed");

        let (sender, receiver) = mpsc::channel();
        let worker_path = path.clone();
        std::thread::spawn(move || {
            let tags = read_tags_sync(&worker_path);
            let cover = read_cover_sync(&worker_path);
            let _ = sender.send((tags, cover));
        });
        let (tags, cover) = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("opening a fifo must not block");
        assert!(matches!(tags, Err(MusicError::InvalidPath(_))), "{tags:?}");
        assert!(
            matches!(cover, Err(MusicError::InvalidPath(_))),
            "{cover:?}"
        );
    }

    #[test]
    fn mp4_ilst_data_type_set_drift_and_short_data_are_rejected() {
        let dir = TempDir::new("mp4-ilst-drift");
        let wrap_ilst = |ilst_body: &[u8]| -> Vec<u8> {
            let mut meta_payload = vec![0_u8; 4];
            meta_payload.extend_from_slice(&mp4_box(b"ilst", ilst_body));
            let udta = mp4_box(b"udta", &mp4_box(b"meta", &meta_payload));
            let mut out = mp4_box(b"ftyp", b"isom\0\0\0\0");
            out.extend_from_slice(&mp4_box(b"moov", &udta));
            out
        };

        // 构造红队 F1 夹具：©nam(data type_set=1) + 合法 ---- + ©alb(内藏深层嵌套 ---- 链)。
        let mut drift_data = vec![0_u8; 16];
        drift_data[0] = 0x01; // 非 well-known type_set
        let item_a = mp4_box(b"\xa9nam", &mp4_box(b"data", &drift_data));

        let mut ff_payload = Vec::new();
        ff_payload.extend_from_slice(&mp4_box(b"mean", &[0_u8; 4]));
        ff_payload.extend_from_slice(&mp4_box(b"name", &[0_u8; 4]));
        let item_b = mp4_box(b"----", &ff_payload);

        let depth = 600_usize;
        let mut nested_payload = vec![0_u8; 8 + depth * 8];
        for i in 0..depth {
            let sz = u32::try_from((depth - i) * 8).expect("u32");
            let off = 8 + i * 8;
            nested_payload[off..off + 4].copy_from_slice(&sz.to_be_bytes());
            nested_payload[off + 4..off + 8].copy_from_slice(b"----");
        }
        let mut item_c_data = vec![0_u8; 8];
        item_c_data.extend_from_slice(&nested_payload);
        let item_c = mp4_box(b"\xa9alb", &mp4_box(b"data", &item_c_data));

        let mut ilst_payload = Vec::new();
        ilst_payload.extend_from_slice(&item_a);
        ilst_payload.extend_from_slice(&item_b);
        ilst_payload.extend_from_slice(&item_c);
        let f1_fixture = wrap_ilst(&ilst_payload);

        // 短 data (< 16 字节) 与非 data 子项同样必须拒绝。
        let short_data_fixture = wrap_ilst(&mp4_box(b"\xa9nam", &mp4_box(b"data", &[0_u8; 4])));
        let non_data_child_fixture = wrap_ilst(&mp4_box(b"\xa9nam", &mp4_box(b"free", &[0_u8; 8])));

        for (label, bytes) in [
            ("f1-type-set-drift", f1_fixture),
            ("short-data", short_data_fixture),
            ("non-data-child", non_data_child_fixture),
        ] {
            let path = dir.path.join(format!("{label}.m4a"));
            std::fs::write(&path, &bytes).expect("write drift fixture");
            let tags = read_tags_sync(&path).expect_err("must reject drift fixture");
            let cover = read_cover_sync(&path).expect_err("must reject drift fixture");
            let write =
                write_tags_sync(&path, &MusicTagPatch::default()).expect_err("must reject drift");
            for error in [tags, cover, write] {
                assert!(
                    matches!(error, MusicError::Tag(ref m) if m == "invalid mp4 container structure"),
                    "{label}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn mp4_stts_length_mismatch_drift_is_rejected() {
        let dir = TempDir::new("mp4-stts-drift");

        // 构造红队 F2 夹具：stts(size=16, entry_count=1) + free(内藏深层嵌套 ----)。
        let mut stts_payload = [0_u8; 8];
        stts_payload[4..8].copy_from_slice(&1_u32.to_be_bytes());
        let stts = mp4_box(b"stts", &stts_payload);
        assert_eq!(stts.len(), 16);

        let depth = 600_usize;
        let mut nested = vec![0_u8; depth * 8];
        for i in 0..depth {
            let off = i * 8;
            nested[off..off + 4].copy_from_slice(&32_u32.to_be_bytes());
            nested[off + 4..off + 8].copy_from_slice(b"----");
        }
        let free = mp4_box(b"free", &nested);

        let mut stbl_payload = Vec::new();
        stbl_payload.extend_from_slice(&stts);
        stbl_payload.extend_from_slice(&free);

        let mut hdlr_payload = vec![0_u8; 16];
        hdlr_payload[8..12].copy_from_slice(b"soun");
        let mdhd_payload = vec![0_u8; 24];

        let mut mdia_payload = Vec::new();
        mdia_payload.extend_from_slice(&mp4_box(b"hdlr", &hdlr_payload));
        mdia_payload.extend_from_slice(&mp4_box(b"mdhd", &mdhd_payload));
        mdia_payload.extend_from_slice(&mp4_box(b"minf", &mp4_box(b"stbl", &stbl_payload)));

        let mut bytes = mp4_box(b"ftyp", b"isom\0\0\0\0");
        bytes.extend_from_slice(&mp4_box(
            b"moov",
            &mp4_box(b"trak", &mp4_box(b"mdia", &mdia_payload)),
        ));

        let path = dir.path.join("stts-drift.m4a");
        std::fs::write(&path, &bytes).expect("write stts drift fixture");
        for error in [
            read_tags_sync(&path).expect_err("must reject stts drift"),
            read_cover_sync(&path).expect_err("must reject stts drift"),
            write_tags_sync(&path, &MusicTagPatch::default()).expect_err("must reject stts drift"),
        ] {
            assert!(
                matches!(error, MusicError::Tag(ref m) if m == "invalid mp4 container structure"),
                "{error:?}"
            );
        }
    }
}
