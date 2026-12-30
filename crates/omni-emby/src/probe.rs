//! 纯 Rust 有界媒体头与章节解析：MKV/WebM（EBML）与 MP4/M4V/MOV/M4B（ISOBMFF）。
//!
//! 所有读取均受字节、深度与元素/盒数量上限约束；任何畸形输入都只返回错误或回退，
//! 绝不 panic。

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use omni_storage::{Chapter, Markers, MediaStream, MediaStreamType};
use thiserror::Error;

/// 单次探测最大读取字节数（1 MiB）。
pub const MAX_PROBE_BYTES: usize = 1024 * 1024;
/// EBML 最大嵌套深度。
pub const MAX_EBML_DEPTH: usize = 16;
/// EBML 最大元素数量。
pub const MAX_EBML_ELEMENTS: usize = 8192;
/// MP4 最大嵌套深度。
pub const MAX_MP4_DEPTH: usize = 16;
/// MP4 最大盒数量。
pub const MAX_MP4_BOXES: usize = 4096;
/// 单个 `moov` 最大读取字节数。
pub const MAX_MOOV_BYTES: u64 = 8 * 1024 * 1024;

/// 探测错误。
#[derive(Debug, Error)]
pub enum ProbeError {
    /// 容器数据不合法。
    #[error("invalid media data: {0}")]
    InvalidData(&'static str),
    /// I/O 错误。
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// 探测结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeResult {
    /// 容器扩展名。
    pub container: String,
    /// 时长（ticks）。
    pub duration_ticks: Option<i64>,
    /// 媒体流。
    pub streams: Vec<MediaStream>,
    /// 章节。
    pub chapters: Vec<Chapter>,
    /// 标记。
    pub markers: Markers,
    /// 是否成功解析容器头。
    pub parsed: bool,
}

/// 从章节名自动识别片头片尾标记。
#[must_use]
pub fn detect_markers(chapters: &[Chapter]) -> Markers {
    let mut markers = Markers::default();
    for chapter in chapters {
        let lower = chapter.title.to_lowercase();
        let tokens = || lower.split(|character: char| !character.is_alphanumeric());
        let is_intro = lower.contains("opening")
            || lower.contains("intro")
            || lower.contains("片头")
            || tokens().any(|token| token == "op");
        let is_credits = lower.contains("ending")
            || lower.contains("credits")
            || lower.contains("片尾")
            || tokens().any(|token| token == "ed");
        let start_ms = ticks_to_ms(chapter.start_ticks);
        if is_intro {
            if markers.intro_start_ms.is_none() {
                markers.intro_start_ms = Some(start_ms);
            }
            let end_ticks = chapter.end_ticks.unwrap_or(chapter.start_ticks);
            markers.intro_end_ms = Some(ticks_to_ms(end_ticks));
        }
        if is_credits && markers.credits_start_ms.is_none() {
            markers.credits_start_ms = Some(start_ms);
        }
    }
    markers
}

fn ticks_to_ms(ticks: i64) -> u64 {
    u64::try_from(ticks.max(0)).unwrap_or(0) / 10_000
}

/// 探测本地媒体文件；任何错误都优雅回退到文件名属性，不阻断播放。
#[must_use]
pub fn probe_file(path: &Path, container: &str) -> ProbeResult {
    let lower = container.to_lowercase();
    let fallback = ProbeResult {
        container: lower.clone(),
        ..ProbeResult::default()
    };
    let parsed = match lower.as_str() {
        "mkv" | "webm" => read_mkv_file(path),
        "mp4" | "m4v" | "mov" | "m4b" => read_mp4_file(path),
        _ => return fallback,
    };
    parsed.unwrap_or(fallback)
}

/// 探测根目录内媒体文件：通过 fd-relative `openat(O_NOFOLLOW)` 打开并复用同一
/// 句柄探测（根目录自身/中间目录/叶子为 symlink 均被拒绝），绝不按路径重开。
///
/// 错误语义拆分：
/// - 打开/读取/containment 失败返回 `Err(EmbyError)`（I/O、权限、symlink、非常规文件），
///   调用方必须保留既有条目并阻止清理，绝不把瞬时读取错误当成“空媒体文件”覆盖入库；
/// - 仅容器内容畸形（`ProbeError::InvalidData`）才回退到默认 [`ProbeResult`]，
///   保留 `container` 扩展名并交由播放端按扩展名直连。
pub fn probe_contained_file(
    root: &Path,
    path: &Path,
    container: &str,
) -> Result<ProbeResult, crate::EmbyError> {
    let lower = container.to_lowercase();
    let fallback = ProbeResult {
        container: lower.clone(),
        ..ProbeResult::default()
    };
    // 即使容器扩展名不在解析白名单内，也必须先通过 containment 打开校验，
    // 确保缺失/越权/symlink 文件统一返回 Err 而不是被当成空 ProbeResult。
    let file = crate::stream::open_contained_handle(root, path)?;
    let parsed = match lower.as_str() {
        "mkv" | "webm" => read_mkv_handle(file),
        "mp4" | "m4v" | "mov" | "m4b" => read_mp4_handle(file),
        _ => return Ok(fallback),
    };
    match parsed {
        Ok(result) => Ok(result),
        Err(ProbeError::InvalidData(_)) => Ok(fallback),
        Err(ProbeError::Io(error)) => Err(crate::EmbyError::Io(error)),
    }
}

fn open_probe_file(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        let link_metadata = std::fs::symlink_metadata(path)?;
        if link_metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || !link_metadata.is_file()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let metadata = file.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let file = File::open(path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }
}

fn read_mkv_file(path: &Path) -> Result<ProbeResult, ProbeError> {
    let file = open_probe_file(path)?;
    read_mkv_handle(file)
}

fn read_mkv_handle(file: File) -> Result<ProbeResult, ProbeError> {
    let mut data = Vec::new();
    file.take(MAX_PROBE_BYTES as u64).read_to_end(&mut data)?;
    parse_mkv(&data)
}

fn read_mp4_file(path: &Path) -> Result<ProbeResult, ProbeError> {
    let file = open_probe_file(path)?;
    read_mp4_handle(file)
}

fn read_mp4_handle(mut file: File) -> Result<ProbeResult, ProbeError> {
    let file_len = file.metadata()?.len();
    let mut pos: u64 = 0;
    let mut boxes = 0usize;
    let mut moov: Option<Vec<u8>> = None;
    while pos < file_len {
        if boxes >= MAX_MP4_BOXES {
            return Err(ProbeError::InvalidData("MP4 box limit exceeded"));
        }
        if file_len - pos < 8 {
            return Err(ProbeError::InvalidData("truncated MP4 box header"));
        }
        file.seek(SeekFrom::Start(pos))?;
        let mut header = [0u8; 16];
        file.read_exact(&mut header[..8])?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let fourcc = [header[4], header[5], header[6], header[7]];
        let (header_len, size) = if size32 == 1 {
            if file_len - pos < 16 {
                return Err(ProbeError::InvalidData("truncated MP4 box header"));
            }
            file.read_exact(&mut header[8..16])?;
            let mut large = [0u8; 8];
            large.copy_from_slice(&header[8..16]);
            (16u64, u64::from_be_bytes(large))
        } else if size32 == 0 {
            (8u64, file_len - pos)
        } else if size32 < 8 {
            return Err(ProbeError::InvalidData("invalid MP4 box size"));
        } else {
            (8u64, u64::from(size32))
        };
        if size < header_len {
            return Err(ProbeError::InvalidData("invalid MP4 box size"));
        }
        let Some(end) = pos.checked_add(size) else {
            return Err(ProbeError::InvalidData("invalid MP4 box size"));
        };
        if end > file_len {
            return Err(ProbeError::InvalidData("truncated MP4 box"));
        }
        boxes += 1;
        if fourcc == *b"moov" {
            if size > MAX_MOOV_BYTES {
                return Err(ProbeError::InvalidData("moov box exceeds size limit"));
            }
            let Ok(size_usize) = usize::try_from(size) else {
                return Err(ProbeError::InvalidData("moov box exceeds size limit"));
            };
            let mut buffer = vec![0u8; size_usize];
            file.seek(SeekFrom::Start(pos))?;
            file.read_exact(&mut buffer)?;
            moov = Some(buffer);
            break;
        }
        pos = end;
    }
    let Some(buffer) = moov else {
        return Err(ProbeError::InvalidData("missing moov box"));
    };
    parse_mp4(&buffer)
}

// ---------------------------------------------------------------------------
// MKV / WebM (EBML)
// ---------------------------------------------------------------------------

const EBML_HEADER_ID: u64 = 0x1A45_DFA3;
const SEGMENT_ID: u64 = 0x1853_8067;
const INFO_ID: u64 = 0x1549_A966;
const TIMESTAMP_SCALE_ID: u64 = 0x2A_D7_B1;
const DURATION_ID: u64 = 0x4489;
const TRACKS_ID: u64 = 0x1654_AE6B;
const TRACK_ENTRY_ID: u64 = 0xAE;
const TRACK_TYPE_ID: u64 = 0x83;
const CODEC_ID: u64 = 0x86;
const NAME_ID: u64 = 0x536E;
const LANGUAGE_ID: u64 = 0x22_B5_9C;
const LANGUAGE_IETF_ID: u64 = 0x22_B5_9D;
const FLAG_DEFAULT_ID: u64 = 0x88;
const FLAG_FORCED_ID: u64 = 0x55AA;
const VIDEO_ID: u64 = 0xE0;
const PIXEL_WIDTH_ID: u64 = 0xB0;
const PIXEL_HEIGHT_ID: u64 = 0xBA;
const COLOUR_ID: u64 = 0x55B0;
const TRANSFER_CHARACTERISTICS_ID: u64 = 0x55BA;
const BLOCK_ADDITION_MAPPING_ID: u64 = 0x41E4;
const BLOCK_ADD_ID_TYPE_ID: u64 = 0x41E7;
const BLOCK_ADD_ID_EXTRA_DATA_ID: u64 = 0x41E5;
const BLOCK_ADD_ID_EXTRA_DATA_LEGACY_ID: u64 = 0x41E6;
const AUDIO_ID: u64 = 0xE1;
const SAMPLING_FREQUENCY_ID: u64 = 0xB5;
const CHANNELS_ID: u64 = 0x9F;
const BIT_DEPTH_ID: u64 = 0x6264;
const CHAPTERS_ID: u64 = 0x1043_A129;
const EDITION_ENTRY_ID: u64 = 0x45B9;
const CHAPTER_ATOM_ID: u64 = 0xB6;
const CHAPTER_TIME_START_ID: u64 = 0x91;
const CHAPTER_TIME_END_ID: u64 = 0x92;
const CHAPTER_DISPLAY_ID: u64 = 0x80;
const CHAP_STRING_ID: u64 = 0x85;

const DEFAULT_TIMESTAMP_SCALE: u64 = 1_000_000;

#[derive(Default)]
struct RawTrack {
    track_type: Option<u64>,
    codec_id: String,
    name: Option<String>,
    language: Option<String>,
    language_ietf: Option<String>,
    flag_default: bool,
    flag_forced: bool,
    width: Option<u64>,
    height: Option<u64>,
    transfer: Option<u64>,
    dv: bool,
    dv_profile: Option<i64>,
    channels: Option<u64>,
    sample_rate: Option<f64>,
    bit_depth: Option<u64>,
}

#[derive(Default)]
struct RawChapter {
    start_ns: Option<u64>,
    end_ns: Option<u64>,
    title: Option<String>,
}

impl RawChapter {
    fn into_chapter(self) -> Chapter {
        let start_ticks = i64::try_from(self.start_ns.unwrap_or(0) / 100).unwrap_or(i64::MAX);
        let end_ticks = self
            .end_ns
            .map(|nanoseconds| i64::try_from(nanoseconds / 100).unwrap_or(i64::MAX));
        Chapter {
            start_ticks,
            end_ticks,
            title: self.title.unwrap_or_default(),
        }
    }
}

struct EbmlState {
    elements: usize,
    timestamp_scale: u64,
    duration: Option<f64>,
    tracks: Vec<RawTrack>,
    track_stack: Vec<RawTrack>,
    chapters: Vec<Chapter>,
    chapter_stack: Vec<RawChapter>,
}

impl EbmlState {
    fn new() -> Self {
        Self {
            elements: 0,
            timestamp_scale: DEFAULT_TIMESTAMP_SCALE,
            duration: None,
            tracks: Vec::new(),
            track_stack: Vec::new(),
            chapters: Vec::new(),
            chapter_stack: Vec::new(),
        }
    }

    fn finish(self) -> ProbeResult {
        let duration_ticks = self.duration.and_then(|duration| {
            if !duration.is_finite() || duration < 0.0 {
                return None;
            }
            let ticks = duration * (self.timestamp_scale as f64) / 100.0;
            if ticks.is_finite() && ticks >= 0.0 {
                Some(ticks.min(i64::MAX as f64) as i64)
            } else {
                None
            }
        });
        let mut streams: Vec<MediaStream> = Vec::new();
        for track in &self.tracks {
            let Some(stream_type) = track.track_type.and_then(mkv_stream_type) else {
                continue;
            };
            let mut stream = MediaStream::new(
                streams.len() as i64,
                stream_type,
                map_mkv_codec(&track.codec_id),
            );
            stream.language = track
                .language_ietf
                .as_deref()
                .filter(|value| !value.is_empty())
                .or(track.language.as_deref().filter(|value| !value.is_empty()))
                .map(str::to_lowercase);
            stream.title = track.name.clone().filter(|value| !value.is_empty());
            stream.is_default = track.flag_default;
            stream.is_forced = track.flag_forced;
            match stream_type {
                MediaStreamType::Video => {
                    stream.width = track
                        .width
                        .map(|value| i64::try_from(value).unwrap_or(i64::MAX));
                    stream.height = track
                        .height
                        .map(|value| i64::try_from(value).unwrap_or(i64::MAX));
                    let range = if track.dv {
                        "DOVI"
                    } else if track.transfer == Some(16) {
                        "HDR10"
                    } else if track.transfer == Some(18) {
                        "HLG"
                    } else {
                        "SDR"
                    };
                    stream.video_range = Some(range.to_owned());
                    stream.video_range_type = Some(range.to_owned());
                    if track.dv {
                        stream.dv_profile = track.dv_profile;
                    }
                }
                MediaStreamType::Audio => {
                    stream.channels = track
                        .channels
                        .map(|value| i64::try_from(value).unwrap_or(i64::MAX));
                    stream.sample_rate = track
                        .sample_rate
                        .filter(|value| value.is_finite() && *value > 0.0)
                        .map(|value| value.round() as i64);
                    stream.bit_depth = track
                        .bit_depth
                        .map(|value| i64::try_from(value).unwrap_or(i64::MAX));
                }
                MediaStreamType::Subtitle => {}
            }
            streams.push(stream);
        }
        for stream_type in [MediaStreamType::Video, MediaStreamType::Audio] {
            if streams
                .iter()
                .any(|stream| stream.stream_type == stream_type && stream.is_default)
            {
                continue;
            }
            if let Some(first) = streams
                .iter_mut()
                .find(|stream| stream.stream_type == stream_type)
            {
                first.is_default = true;
            }
        }
        let chapters = self.chapters;
        let markers = detect_markers(&chapters);
        ProbeResult {
            container: "mkv".to_owned(),
            duration_ticks,
            streams,
            chapters,
            markers,
            parsed: true,
        }
    }
}

fn mkv_stream_type(raw: u64) -> Option<MediaStreamType> {
    match raw {
        1 => Some(MediaStreamType::Video),
        2 => Some(MediaStreamType::Audio),
        17 => Some(MediaStreamType::Subtitle),
        _ => None,
    }
}

fn map_mkv_codec(codec_id: &str) -> String {
    match codec_id {
        "V_MPEG4/ISO/AVC" => "h264".to_owned(),
        "V_MPEGH/ISO/HEVC" => "hevc".to_owned(),
        "V_AV1" => "av1".to_owned(),
        "V_VP9" => "vp9".to_owned(),
        "V_VP8" => "vp8".to_owned(),
        "V_MPEG4/ISO/ASP" => "mpeg4".to_owned(),
        "V_MPEG2" => "mpeg2video".to_owned(),
        "A_AAC" => "aac".to_owned(),
        "A_AC3" => "ac3".to_owned(),
        "A_EAC3" => "eac3".to_owned(),
        "A_DTS" => "dts".to_owned(),
        "A_TRUEHD" => "truehd".to_owned(),
        "A_FLAC" => "flac".to_owned(),
        "A_OPUS" => "opus".to_owned(),
        "A_VORBIS" => "vorbis".to_owned(),
        "A_MPEG/L3" => "mp3".to_owned(),
        "S_TEXT/ASS" => "ass".to_owned(),
        "S_TEXT/SSA" => "ssa".to_owned(),
        "S_TEXT/UTF8" => "srt".to_owned(),
        "S_TEXT/WEBVTT" => "webvtt".to_owned(),
        "S_HDMV/PGS" => "pgssub".to_owned(),
        "S_VOBSUB" | "S_DVD" => "dvdsub".to_owned(),
        "" => "unknown".to_owned(),
        other => match other.rsplit_once('/') {
            Some((_, suffix)) => suffix.to_lowercase(),
            None => other.to_lowercase(),
        },
    }
}

fn is_ebml_container(id: u64) -> bool {
    matches!(
        id,
        EBML_HEADER_ID
            | SEGMENT_ID
            | INFO_ID
            | TRACKS_ID
            | TRACK_ENTRY_ID
            | VIDEO_ID
            | COLOUR_ID
            | AUDIO_ID
            | BLOCK_ADDITION_MAPPING_ID
            | CHAPTERS_ID
            | EDITION_ENTRY_ID
            | CHAPTER_ATOM_ID
            | CHAPTER_DISPLAY_ID
    )
}

fn read_ebml_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_end_matches('\0')
        .trim()
        .to_owned()
}

fn read_ebml_uint(bytes: &[u8]) -> Result<u64, ProbeError> {
    if bytes.len() > 8 {
        return Err(ProbeError::InvalidData("invalid EBML integer"));
    }
    let mut value = 0u64;
    for byte in bytes {
        value = (value << 8) | u64::from(*byte);
    }
    Ok(value)
}

fn read_ebml_float(bytes: &[u8]) -> Result<f64, ProbeError> {
    match bytes.len() {
        4 => Ok(f64::from(f32::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ]))),
        8 => {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(bytes);
            Ok(f64::from_be_bytes(raw))
        }
        _ => Err(ProbeError::InvalidData("invalid EBML float")),
    }
}

/// 读取 EBML 元素头，返回 `(id, size, header_len)`；`size == None` 表示未知长度。
fn read_ebml_header(
    data: &[u8],
    pos: usize,
    end: usize,
) -> Result<(u64, Option<u64>, usize), ProbeError> {
    if pos >= end || end > data.len() {
        return Err(ProbeError::InvalidData("truncated EBML element"));
    }
    let first = data[pos];
    if first == 0 {
        return Err(ProbeError::InvalidData("invalid EBML element id"));
    }
    let id_len = (first.leading_zeros() as usize) + 1;
    if id_len > 4 || end - pos < id_len + 1 {
        return Err(ProbeError::InvalidData("truncated EBML element"));
    }
    let mut id = 0u64;
    for byte in &data[pos..pos + id_len] {
        id = (id << 8) | u64::from(*byte);
    }
    let size_pos = pos + id_len;
    let size_first = data[size_pos];
    if size_first == 0 {
        return Err(ProbeError::InvalidData("invalid EBML element size"));
    }
    let size_len = (size_first.leading_zeros() as usize) + 1;
    if end - size_pos < size_len {
        return Err(ProbeError::InvalidData("truncated EBML element size"));
    }
    let mask = (1u64 << (7 * size_len)) - 1;
    let mut value = u64::from(size_first) & (0xFFu64 >> size_len);
    for byte in &data[size_pos + 1..size_pos + size_len] {
        value = (value << 8) | u64::from(*byte);
    }
    let size = if value == mask { None } else { Some(value) };
    Ok((id, size, id_len + size_len))
}

fn walk_ebml(
    data: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    state: &mut EbmlState,
    mut visit: impl FnMut(&mut EbmlState, u64, usize, usize, usize) -> Result<(), ProbeError>,
) -> Result<(), ProbeError> {
    let mut pos = start;
    while pos < end {
        if state.elements >= MAX_EBML_ELEMENTS {
            return Err(ProbeError::InvalidData("EBML element limit exceeded"));
        }
        let (id, size, header_len) = read_ebml_header(data, pos, end)?;
        state.elements += 1;
        if depth > MAX_EBML_DEPTH {
            return Err(ProbeError::InvalidData("EBML nesting too deep"));
        }
        let payload_start = pos + header_len;
        let next = match size {
            Some(size) => payload_start.saturating_add(usize::try_from(size).unwrap_or(usize::MAX)),
            None => end,
        };
        let payload_end = next.min(end);
        visit(state, id, payload_start, payload_end, depth)?;
        pos = payload_end;
    }
    Ok(())
}

fn visit_ebml(
    state: &mut EbmlState,
    data: &[u8],
    id: u64,
    start: usize,
    end: usize,
    depth: usize,
) -> Result<(), ProbeError> {
    let payload = data.get(start..end).unwrap_or(&[]);
    if is_ebml_container(id) {
        if id == TRACK_ENTRY_ID {
            state.track_stack.push(RawTrack::default());
        }
        if id == CHAPTER_ATOM_ID {
            state.chapter_stack.push(RawChapter::default());
        }
        let result = walk_ebml(
            data,
            start,
            end,
            depth + 1,
            state,
            |state, child_id, s, e, d| visit_ebml(state, data, child_id, s, e, d),
        );
        if id == TRACK_ENTRY_ID
            && let Some(track) = state.track_stack.pop()
        {
            state.tracks.push(track);
        }
        if id == CHAPTER_ATOM_ID
            && let Some(raw) = state.chapter_stack.pop()
        {
            state.chapters.push(raw.into_chapter());
        }
        return result;
    }
    match id {
        TIMESTAMP_SCALE_ID => state.timestamp_scale = read_ebml_uint(payload)?,
        DURATION_ID => state.duration = Some(read_ebml_float(payload)?),
        TRACK_TYPE_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.track_type = Some(read_ebml_uint(payload)?);
            }
        }
        CODEC_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.codec_id = read_ebml_string(payload);
            }
        }
        NAME_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.name = Some(read_ebml_string(payload));
            }
        }
        LANGUAGE_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.language = Some(read_ebml_string(payload));
            }
        }
        LANGUAGE_IETF_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.language_ietf = Some(read_ebml_string(payload));
            }
        }
        FLAG_DEFAULT_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.flag_default = read_ebml_uint(payload)? != 0;
            }
        }
        FLAG_FORCED_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.flag_forced = read_ebml_uint(payload)? != 0;
            }
        }
        PIXEL_WIDTH_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.width = Some(read_ebml_uint(payload)?);
            }
        }
        PIXEL_HEIGHT_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.height = Some(read_ebml_uint(payload)?);
            }
        }
        TRANSFER_CHARACTERISTICS_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.transfer = Some(read_ebml_uint(payload)?);
            }
        }
        BLOCK_ADD_ID_TYPE_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                let kind = read_ebml_string(payload);
                if kind == "dvcC" || kind == "dvvC" {
                    track.dv = true;
                }
            }
        }
        BLOCK_ADD_ID_EXTRA_DATA_ID | BLOCK_ADD_ID_EXTRA_DATA_LEGACY_ID => {
            if let Some(track) = state.track_stack.last_mut()
                && payload.len() >= 3
            {
                track.dv_profile = Some(i64::from((payload[2] >> 1) & 0x7F));
            }
        }
        SAMPLING_FREQUENCY_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.sample_rate = Some(read_ebml_float(payload)?);
            }
        }
        CHANNELS_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.channels = Some(read_ebml_uint(payload)?);
            }
        }
        BIT_DEPTH_ID => {
            if let Some(track) = state.track_stack.last_mut() {
                track.bit_depth = Some(read_ebml_uint(payload)?);
            }
        }
        CHAPTER_TIME_START_ID => {
            if let Some(chapter) = state.chapter_stack.last_mut() {
                chapter.start_ns = Some(read_ebml_uint(payload)?);
            }
        }
        CHAPTER_TIME_END_ID => {
            if let Some(chapter) = state.chapter_stack.last_mut() {
                chapter.end_ns = Some(read_ebml_uint(payload)?);
            }
        }
        CHAP_STRING_ID => {
            if let Some(chapter) = state.chapter_stack.last_mut()
                && chapter.title.is_none()
            {
                let title = read_ebml_string(payload);
                if !title.is_empty() {
                    chapter.title = Some(title);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// 解析 MKV/WebM 字节。
pub fn parse_mkv(data: &[u8]) -> Result<ProbeResult, ProbeError> {
    if data.len() < 2 {
        return Err(ProbeError::InvalidData("missing EBML header"));
    }
    let (first_id, first_size, first_header_len) = read_ebml_header(data, 0, data.len())?;
    if first_id != EBML_HEADER_ID {
        return Err(ProbeError::InvalidData("missing EBML header"));
    }
    let mut state = EbmlState::new();
    state.elements = 1;
    let first_start = first_header_len;
    let first_end = match first_size {
        Some(size) => first_start
            .saturating_add(usize::try_from(size).unwrap_or(usize::MAX))
            .min(data.len()),
        None => data.len(),
    };
    walk_ebml(
        data,
        first_start,
        first_end,
        2,
        &mut state,
        |_, _, _, _, _| Ok(()),
    )?;
    let mut pos = match first_size {
        Some(size) => first_start.saturating_add(usize::try_from(size).unwrap_or(usize::MAX)),
        None => data.len(),
    };
    let mut found_segment = false;
    while pos < data.len() {
        if state.elements >= MAX_EBML_ELEMENTS {
            return Err(ProbeError::InvalidData("EBML element limit exceeded"));
        }
        let (id, size, header_len) = read_ebml_header(data, pos, data.len())?;
        state.elements += 1;
        let start = pos + header_len;
        let end = match size {
            Some(size) => start
                .saturating_add(usize::try_from(size).unwrap_or(usize::MAX))
                .min(data.len()),
            None => data.len(),
        };
        if id == SEGMENT_ID {
            found_segment = true;
            walk_ebml(
                data,
                start,
                end,
                2,
                &mut state,
                |state, child_id, s, e, d| visit_ebml(state, data, child_id, s, e, d),
            )?;
            break;
        }
        pos = match size {
            Some(size) => start.saturating_add(usize::try_from(size).unwrap_or(usize::MAX)),
            None => break,
        };
    }
    if !found_segment {
        return Err(ProbeError::InvalidData("missing Segment"));
    }
    Ok(state.finish())
}

// ---------------------------------------------------------------------------
// MP4 / M4V / MOV / M4B (ISOBMFF)
// ---------------------------------------------------------------------------

const MP4_VIDEO_FOURCCS: [[u8; 4]; 6] =
    [*b"avc1", *b"hvc1", *b"hev1", *b"dvh1", *b"dvhe", *b"av01"];
const MP4_AUDIO_FOURCCS: [[u8; 4]; 6] =
    [*b"mp4a", *b"ec-3", *b"ac-3", *b"mlpa", *b"Opus", *b"fLaC"];

#[derive(Debug, Clone)]
struct Mp4SampleEntry {
    fourcc: [u8; 4],
    width: Option<u16>,
    height: Option<u16>,
    channels: Option<u16>,
    bit_depth: Option<u16>,
    sample_rate: Option<u32>,
}

#[derive(Debug, Default)]
struct Mp4Track {
    handler: Option<MediaStreamType>,
    language: Option<String>,
    sample_entry: Option<Mp4SampleEntry>,
}

#[derive(Debug, Default)]
struct Mp4Ctx {
    boxes: usize,
    duration_ticks: Option<i64>,
    tracks: Vec<Mp4Track>,
    chapters: Vec<Chapter>,
}

impl Mp4Ctx {
    fn finish(self) -> ProbeResult {
        let duration_ticks = self.duration_ticks;
        let mut streams: Vec<MediaStream> = Vec::new();
        let mut seen = [false; 3];
        for track in &self.tracks {
            let Some(stream_type) = track.handler else {
                continue;
            };
            let Some(entry) = &track.sample_entry else {
                continue;
            };
            let slot = match stream_type {
                MediaStreamType::Video => 0usize,
                MediaStreamType::Audio => 1,
                MediaStreamType::Subtitle => 2,
            };
            let mut stream = MediaStream::new(
                streams.len() as i64,
                stream_type,
                map_mp4_codec(&entry.fourcc),
            );
            stream.language = track.language.clone();
            match stream_type {
                MediaStreamType::Video => {
                    stream.width = entry.width.map(i64::from);
                    stream.height = entry.height.map(i64::from);
                    let range = if entry.fourcc == *b"dvh1" || entry.fourcc == *b"dvhe" {
                        "DOVI"
                    } else {
                        "SDR"
                    };
                    stream.video_range = Some(range.to_owned());
                    stream.video_range_type = Some(range.to_owned());
                }
                MediaStreamType::Audio => {
                    stream.channels = entry.channels.map(i64::from);
                    stream.bit_depth = entry.bit_depth.map(i64::from);
                    stream.sample_rate = entry.sample_rate.map(i64::from);
                }
                MediaStreamType::Subtitle => {}
            }
            stream.is_default = !seen[slot];
            seen[slot] = true;
            streams.push(stream);
        }
        let mut chapters = self.chapters;
        let mut next_end = duration_ticks;
        for chapter in chapters.iter_mut().rev() {
            chapter.end_ticks = next_end;
            next_end = Some(chapter.start_ticks);
        }
        let markers = detect_markers(&chapters);
        ProbeResult {
            container: "mp4".to_owned(),
            duration_ticks,
            streams,
            chapters,
            markers,
            parsed: true,
        }
    }
}

fn is_mp4_video_fourcc(fourcc: &[u8; 4]) -> bool {
    MP4_VIDEO_FOURCCS.contains(fourcc)
}

fn is_mp4_audio_fourcc(fourcc: &[u8; 4]) -> bool {
    MP4_AUDIO_FOURCCS.contains(fourcc)
}

fn map_mp4_codec(fourcc: &[u8; 4]) -> String {
    match fourcc {
        b"avc1" => "h264".to_owned(),
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => "hevc".to_owned(),
        b"av01" => "av1".to_owned(),
        b"mp4a" => "aac".to_owned(),
        b"ec-3" => "eac3".to_owned(),
        b"ac-3" => "ac3".to_owned(),
        b"mlpa" => "truehd".to_owned(),
        b"Opus" => "opus".to_owned(),
        b"fLaC" => "flac".to_owned(),
        b"tx3g" => "srt".to_owned(),
        _ => {
            let raw = String::from_utf8_lossy(fourcc);
            let trimmed = raw.trim_matches(|character: char| character == '\0' || character == ' ');
            if trimmed.is_empty() {
                "unknown".to_owned()
            } else {
                trimmed.to_lowercase()
            }
        }
    }
}

fn decode_mp4_language(raw: u16) -> Option<String> {
    if raw == 0 {
        return None;
    }
    let mut text = String::with_capacity(3);
    for shift in [10u16, 5, 0] {
        let byte = ((raw >> shift) & 0x1F) as u8 + 0x60;
        if !byte.is_ascii_lowercase() {
            return None;
        }
        text.push(char::from(byte));
    }
    if text == "und" { None } else { Some(text) }
}

fn parse_mvhd(payload: &[u8], ctx: &mut Mp4Ctx) -> Result<(), ProbeError> {
    if payload.len() < 4 {
        return Err(ProbeError::InvalidData("truncated mvhd box"));
    }
    let (timescale, duration, unknown_duration) = match payload[0] {
        1 => {
            if payload.len() < 32 {
                return Err(ProbeError::InvalidData("truncated mvhd box"));
            }
            let timescale =
                u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&payload[24..32]);
            (timescale, u64::from_be_bytes(raw), u64::MAX)
        }
        0 => {
            if payload.len() < 20 {
                return Err(ProbeError::InvalidData("truncated mvhd box"));
            }
            let timescale =
                u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
            let duration = u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]);
            (timescale, u64::from(duration), u64::from(u32::MAX))
        }
        _ => return Ok(()),
    };
    if timescale == 0 || duration == unknown_duration {
        return Ok(());
    }
    let ticks = u128::from(duration) * 10_000_000u128 / u128::from(timescale);
    ctx.duration_ticks = Some(i64::try_from(ticks).unwrap_or(i64::MAX));
    Ok(())
}

fn parse_mdhd(payload: &[u8], track: &mut Mp4Track) -> Result<(), ProbeError> {
    if payload.len() < 4 {
        return Err(ProbeError::InvalidData("truncated mdhd box"));
    }
    let language_offset = match payload[0] {
        0 => 20usize,
        1 => 32usize,
        _ => return Ok(()),
    };
    if payload.len() < language_offset + 2 {
        return Err(ProbeError::InvalidData("truncated mdhd box"));
    }
    let raw = u16::from_be_bytes([payload[language_offset], payload[language_offset + 1]]);
    track.language = decode_mp4_language(raw);
    Ok(())
}

fn parse_hdlr(payload: &[u8], track: &mut Mp4Track) -> Result<(), ProbeError> {
    if payload.len() < 12 {
        return Err(ProbeError::InvalidData("truncated hdlr box"));
    }
    let handler = [payload[8], payload[9], payload[10], payload[11]];
    track.handler = match &handler {
        b"vide" => Some(MediaStreamType::Video),
        b"soun" => Some(MediaStreamType::Audio),
        b"subt" | b"text" => Some(MediaStreamType::Subtitle),
        _ => None,
    };
    Ok(())
}

fn parse_sample_entry(
    fourcc: &[u8; 4],
    payload: &[u8],
    handler: Option<MediaStreamType>,
) -> Mp4SampleEntry {
    let mut entry = Mp4SampleEntry {
        fourcc: *fourcc,
        width: None,
        height: None,
        channels: None,
        bit_depth: None,
        sample_rate: None,
    };
    let kind = if is_mp4_video_fourcc(fourcc) {
        MediaStreamType::Video
    } else if is_mp4_audio_fourcc(fourcc) {
        MediaStreamType::Audio
    } else if fourcc == b"tx3g" {
        MediaStreamType::Subtitle
    } else {
        match handler {
            Some(kind) => kind,
            None => return entry,
        }
    };
    match kind {
        MediaStreamType::Video => {
            if payload.len() >= 20 {
                entry.width = Some(u16::from_be_bytes([payload[16], payload[17]]));
                entry.height = Some(u16::from_be_bytes([payload[18], payload[19]]));
            }
        }
        MediaStreamType::Audio => {
            if payload.len() >= 28 {
                entry.channels = Some(u16::from_be_bytes([payload[16], payload[17]]));
                entry.bit_depth = Some(u16::from_be_bytes([payload[18], payload[19]]));
                let rate = u32::from_be_bytes([payload[24], payload[25], payload[26], payload[27]]);
                entry.sample_rate = Some(rate >> 16);
            }
        }
        MediaStreamType::Subtitle => {}
    }
    entry
}

fn walk_boxes(
    data: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    ctx: &mut Mp4Ctx,
    mut visit: impl FnMut(&mut Mp4Ctx, &[u8; 4], usize, usize, usize) -> Result<(), ProbeError>,
) -> Result<(), ProbeError> {
    let mut pos = start;
    while pos < end {
        if ctx.boxes >= MAX_MP4_BOXES {
            return Err(ProbeError::InvalidData("MP4 box limit exceeded"));
        }
        if end - pos < 8 {
            return Err(ProbeError::InvalidData("truncated MP4 box header"));
        }
        let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let fourcc = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (header_len, size) = if size32 == 1 {
            if end - pos < 16 {
                return Err(ProbeError::InvalidData("truncated MP4 box header"));
            }
            let mut large = [0u8; 8];
            large.copy_from_slice(&data[pos + 8..pos + 16]);
            (16usize, u64::from_be_bytes(large))
        } else if size32 == 0 {
            (8usize, u64::try_from(end - pos).unwrap_or(u64::MAX))
        } else if size32 < 8 {
            return Err(ProbeError::InvalidData("invalid MP4 box size"));
        } else {
            (8usize, u64::from(size32))
        };
        let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
        if size_usize < header_len {
            return Err(ProbeError::InvalidData("invalid MP4 box size"));
        }
        let Some(box_end) = pos.checked_add(size_usize) else {
            return Err(ProbeError::InvalidData("invalid MP4 box size"));
        };
        if box_end > end {
            return Err(ProbeError::InvalidData("truncated MP4 box"));
        }
        ctx.boxes += 1;
        let child_depth = depth + 1;
        if child_depth > MAX_MP4_DEPTH {
            return Err(ProbeError::InvalidData("MP4 nesting too deep"));
        }
        visit(ctx, &fourcc, pos + header_len, box_end, child_depth)?;
        pos = box_end;
    }
    Ok(())
}

fn walk_moov(
    data: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    ctx: &mut Mp4Ctx,
) -> Result<(), ProbeError> {
    walk_boxes(
        data,
        start,
        end,
        depth,
        ctx,
        |ctx, fourcc, s, e, d| match fourcc {
            b"mvhd" => parse_mvhd(data.get(s..e).unwrap_or(&[]), ctx),
            b"trak" => {
                let mut track = Mp4Track::default();
                walk_trak(data, s, e, d, ctx, &mut track)?;
                ctx.tracks.push(track);
                Ok(())
            }
            b"udta" => walk_udta(data, s, e, d, ctx),
            b"moov" => walk_moov(data, s, e, d, ctx),
            _ => Ok(()),
        },
    )
}

fn walk_trak(
    data: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    ctx: &mut Mp4Ctx,
    track: &mut Mp4Track,
) -> Result<(), ProbeError> {
    walk_boxes(
        data,
        start,
        end,
        depth,
        ctx,
        |ctx, fourcc, s, e, d| match fourcc {
            b"mdia" => walk_mdia(data, s, e, d, ctx, track),
            _ => Ok(()),
        },
    )
}

fn walk_mdia(
    data: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    ctx: &mut Mp4Ctx,
    track: &mut Mp4Track,
) -> Result<(), ProbeError> {
    walk_boxes(
        data,
        start,
        end,
        depth,
        ctx,
        |ctx, fourcc, s, e, d| match fourcc {
            b"mdhd" => parse_mdhd(data.get(s..e).unwrap_or(&[]), track),
            b"hdlr" => parse_hdlr(data.get(s..e).unwrap_or(&[]), track),
            b"minf" => walk_minf(data, s, e, d, ctx, track),
            _ => Ok(()),
        },
    )
}

fn walk_minf(
    data: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    ctx: &mut Mp4Ctx,
    track: &mut Mp4Track,
) -> Result<(), ProbeError> {
    walk_boxes(
        data,
        start,
        end,
        depth,
        ctx,
        |ctx, fourcc, s, e, d| match fourcc {
            b"stbl" => walk_stbl(data, s, e, d, ctx, track),
            _ => Ok(()),
        },
    )
}

fn walk_stbl(
    data: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    ctx: &mut Mp4Ctx,
    track: &mut Mp4Track,
) -> Result<(), ProbeError> {
    walk_boxes(
        data,
        start,
        end,
        depth,
        ctx,
        |ctx, fourcc, s, e, d| match fourcc {
            b"stsd" => walk_stsd(data, s, e, d, ctx, track),
            _ => Ok(()),
        },
    )
}

fn walk_stsd(
    data: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    ctx: &mut Mp4Ctx,
    track: &mut Mp4Track,
) -> Result<(), ProbeError> {
    if end - start < 8 {
        return Err(ProbeError::InvalidData("truncated stsd box"));
    }
    walk_boxes(
        data,
        start + 8,
        end,
        depth,
        ctx,
        |_ctx, fourcc, s, e, _d| {
            if track.sample_entry.is_none() {
                let payload = data.get(s..e).unwrap_or(&[]);
                track.sample_entry = Some(parse_sample_entry(fourcc, payload, track.handler));
            }
            Ok(())
        },
    )
}

fn walk_udta(
    data: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    ctx: &mut Mp4Ctx,
) -> Result<(), ProbeError> {
    walk_boxes(
        data,
        start,
        end,
        depth,
        ctx,
        |ctx, fourcc, s, e, _d| match fourcc {
            b"chpl" => parse_chpl(data.get(s..e).unwrap_or(&[]), ctx),
            _ => Ok(()),
        },
    )
}

fn parse_chpl(payload: &[u8], ctx: &mut Mp4Ctx) -> Result<(), ProbeError> {
    if payload.len() < 5 {
        return Err(ProbeError::InvalidData("truncated chpl box"));
    }
    let version = payload[0];
    let mut pos = 4usize;
    if version == 1 {
        if payload.len() < 9 {
            return Err(ProbeError::InvalidData("truncated chpl box"));
        }
        pos = 8;
    }
    let count = usize::from(payload[pos]);
    pos += 1;
    let mut chapters = Vec::with_capacity(count);
    for _ in 0..count {
        if payload.len() - pos < 9 {
            return Err(ProbeError::InvalidData("truncated chpl entry"));
        }
        let mut raw_start = [0u8; 8];
        raw_start.copy_from_slice(&payload[pos..pos + 8]);
        pos += 8;
        let start = u64::from_be_bytes(raw_start);
        let title_len = usize::from(payload[pos]);
        pos += 1;
        if payload.len() - pos < title_len {
            return Err(ProbeError::InvalidData("truncated chpl entry"));
        }
        let title = String::from_utf8_lossy(&payload[pos..pos + title_len]).into_owned();
        pos += title_len;
        chapters.push(Chapter {
            start_ticks: i64::try_from(start).unwrap_or(i64::MAX),
            end_ticks: None,
            title,
        });
    }
    ctx.chapters = chapters;
    Ok(())
}

/// 解析 MP4/M4V/MOV/M4B 字节。
pub fn parse_mp4(data: &[u8]) -> Result<ProbeResult, ProbeError> {
    let mut ctx = Mp4Ctx::default();
    let mut saw_moov = false;
    walk_boxes(
        data,
        0,
        data.len(),
        0,
        &mut ctx,
        |ctx, fourcc, start, end, depth| {
            if fourcc == b"moov" {
                saw_moov = true;
                walk_moov(data, start, end, depth, ctx)?;
            }
            Ok(())
        },
    )?;
    if !saw_moov {
        return Err(ProbeError::InvalidData("missing moov box"));
    }
    Ok(ctx.finish())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use omni_storage::{Chapter, Markers, MediaStreamType};

    use super::{
        MAX_EBML_DEPTH, MAX_EBML_ELEMENTS, MAX_MP4_BOXES, MAX_MP4_DEPTH, ProbeError,
        decode_mp4_language, detect_markers, map_mkv_codec, parse_mkv, parse_mp4,
        probe_contained_file, probe_file,
    };

    // ---- EBML test builders -------------------------------------------------

    fn ebml_size(len: usize) -> Vec<u8> {
        for width in 1..=8 {
            let max = (1u64 << (7 * width)) - 1;
            let len = u64::try_from(len).expect("element length fits u64");
            if len < max {
                let mut out = vec![0u8; width];
                let mut value = len;
                for byte in out.iter_mut().rev() {
                    *byte = (value & 0xFF) as u8;
                    value >>= 8;
                }
                out[0] |= 1u8 << (8 - width);
                return out;
            }
        }
        panic!("element payload too large to encode");
    }

    fn ebml_element(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(id.len() + 9 + payload.len());
        out.extend_from_slice(id);
        out.extend_from_slice(&ebml_size(payload.len()));
        out.extend_from_slice(payload);
        out
    }

    fn ebml_uint_element(id: &[u8], value: u64) -> Vec<u8> {
        let bytes = value.to_be_bytes();
        let first = bytes.iter().position(|byte| *byte != 0).unwrap_or(7);
        ebml_element(id, &bytes[first..])
    }

    fn ebml_float_element(id: &[u8], value: f64) -> Vec<u8> {
        ebml_element(id, &value.to_be_bytes())
    }

    fn ebml_string_element(id: &[u8], value: &str) -> Vec<u8> {
        ebml_element(id, value.as_bytes())
    }

    fn ebml_header() -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend(ebml_string_element(&[0x42, 0x82], "matroska"));
        ebml_element(&[0x1A, 0x45, 0xDF, 0xA3], &payload)
    }

    fn ebml_chapter_atom(start_ns: u64, end_ns: u64, title: &str) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend(ebml_uint_element(&[0x91], start_ns));
        payload.extend(ebml_uint_element(&[0x92], end_ns));
        let mut display = Vec::new();
        display.extend(ebml_string_element(&[0x85], title));
        display.extend(ebml_string_element(&[0x43, 0x7C], "eng"));
        payload.extend(ebml_element(&[0x80], &display));
        ebml_element(&[0xB6], &payload)
    }

    /// 合成 MKV：视频（HDR10/DOVI/HLG 可选）+ 音频 + 字幕，两个章节。
    fn synthetic_mkv(unknown_segment_size: bool, transfer: u64, dolby_vision: bool) -> Vec<u8> {
        let mut info_payload = Vec::new();
        info_payload.extend(ebml_uint_element(&[0x2A, 0xD7, 0xB1], 1_000_000));
        info_payload.extend(ebml_float_element(&[0x44, 0x89], 120_000.0));
        let info = ebml_element(&[0x15, 0x49, 0xA9, 0x66], &info_payload);

        let mut video_payload = Vec::new();
        video_payload.extend(ebml_uint_element(&[0xD7], 1));
        video_payload.extend(ebml_uint_element(&[0x83], 1));
        video_payload.extend(ebml_string_element(&[0x86], "V_MPEG4/ISO/AVC"));
        video_payload.extend(ebml_string_element(&[0x22, 0xB5, 0x9C], "eng"));
        video_payload.extend(ebml_string_element(&[0x22, 0xB5, 0x9D], "en-US"));
        video_payload.extend(ebml_string_element(&[0x53, 0x6E], "Main"));
        if dolby_vision {
            let mut mapping = Vec::new();
            mapping.extend(ebml_string_element(&[0x41, 0xE7], "dvcC"));
            mapping.extend(ebml_element(&[0x41, 0xE5], &[1, 0, 0x10, 0]));
            video_payload.extend(ebml_element(&[0x41, 0xE4], &mapping));
        }
        let mut video = Vec::new();
        video.extend(ebml_uint_element(&[0xB0], 1920));
        video.extend(ebml_uint_element(&[0xBA], 1080));
        let colour = ebml_element(&[0x55, 0xB0], &ebml_uint_element(&[0x55, 0xBA], transfer));
        video.extend(colour);
        video_payload.extend(ebml_element(&[0xE0], &video));
        let video_track = ebml_element(&[0xAE], &video_payload);

        let mut audio_payload = Vec::new();
        audio_payload.extend(ebml_uint_element(&[0xD7], 2));
        audio_payload.extend(ebml_uint_element(&[0x83], 2));
        audio_payload.extend(ebml_string_element(&[0x86], "A_AAC"));
        audio_payload.extend(ebml_string_element(&[0x22, 0xB5, 0x9C], "eng"));
        let mut audio = Vec::new();
        audio.extend(ebml_float_element(&[0xB5], 48_000.0));
        audio.extend(ebml_uint_element(&[0x9F], 2));
        audio.extend(ebml_uint_element(&[0x62, 0x64], 16));
        audio_payload.extend(ebml_element(&[0xE1], &audio));
        let audio_track = ebml_element(&[0xAE], &audio_payload);

        let mut subtitle_payload = Vec::new();
        subtitle_payload.extend(ebml_uint_element(&[0xD7], 3));
        subtitle_payload.extend(ebml_uint_element(&[0x83], 17));
        subtitle_payload.extend(ebml_string_element(&[0x86], "S_TEXT/ASS"));
        subtitle_payload.extend(ebml_string_element(&[0x22, 0xB5, 0x9C], "eng"));
        subtitle_payload.extend(ebml_string_element(&[0x53, 0x6E], "English"));
        subtitle_payload.extend(ebml_uint_element(&[0x55, 0xAA], 1));
        let subtitle_track = ebml_element(&[0xAE], &subtitle_payload);

        let mut tracks_payload = Vec::new();
        tracks_payload.extend(video_track);
        tracks_payload.extend(audio_track);
        tracks_payload.extend(subtitle_track);
        let tracks = ebml_element(&[0x16, 0x54, 0xAE, 0x6B], &tracks_payload);

        let mut edition = Vec::new();
        edition.extend(ebml_chapter_atom(0, 60_000_000_000, "Opening"));
        edition.extend(ebml_chapter_atom(
            110_000_000_000,
            120_000_000_000,
            "Ending",
        ));
        let chapters = ebml_element(
            &[0x10, 0x43, 0xA1, 0x29],
            &ebml_element(&[0x45, 0xB9], &edition),
        );

        let mut segment_payload = Vec::new();
        segment_payload.extend(info);
        segment_payload.extend(tracks);
        segment_payload.extend(chapters);

        let mut data = ebml_header();
        data.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
        if unknown_segment_size {
            data.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        } else {
            data.extend_from_slice(&ebml_size(segment_payload.len()));
        }
        data.extend_from_slice(&segment_payload);
        data
    }

    // ---- MP4 test builders --------------------------------------------------

    fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 8).expect("box fits u32");
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    fn pack_language(code: &str) -> u16 {
        let bytes = code.as_bytes();
        let mut value = 0u16;
        for byte in &bytes[..3] {
            value = (value << 5) | u16::from(byte - 0x60);
        }
        value
    }

    fn synthetic_mvhd() -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&1_000u32.to_be_bytes());
        payload.extend_from_slice(&60_000u32.to_be_bytes());
        mp4_box(b"mvhd", &payload)
    }

    fn synthetic_mdhd(language: &str) -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&1_000u32.to_be_bytes());
        payload.extend_from_slice(&60_000u32.to_be_bytes());
        payload.extend_from_slice(&pack_language(language).to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes());
        mp4_box(b"mdhd", &payload)
    }

    fn synthetic_hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut payload = vec![0u8; 8];
        payload.extend_from_slice(handler);
        payload.extend_from_slice(&[0u8; 12]);
        mp4_box(b"hdlr", &payload)
    }

    fn synthetic_stsd(entry: &[u8]) -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.extend_from_slice(entry);
        mp4_box(b"stsd", &payload)
    }

    fn synthetic_avc1(width: u16, height: u16) -> Vec<u8> {
        let mut payload = vec![0u8; 16];
        payload.extend_from_slice(&width.to_be_bytes());
        payload.extend_from_slice(&height.to_be_bytes());
        payload.extend_from_slice(&[0u8; 8]);
        mp4_box(b"avc1", &payload)
    }

    fn synthetic_mp4a(channels: u16, sample_rate: u32) -> Vec<u8> {
        let mut payload = vec![0u8; 16];
        payload.extend_from_slice(&channels.to_be_bytes());
        payload.extend_from_slice(&16u16.to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.extend_from_slice(&(sample_rate << 16).to_be_bytes());
        mp4_box(b"mp4a", &payload)
    }

    fn synthetic_trak(handler: &[u8; 4], language: &str, entry: &[u8]) -> Vec<u8> {
        let stbl = mp4_box(b"stbl", &synthetic_stsd(entry));
        let minf = mp4_box(b"minf", &stbl);
        let mut mdia_payload = Vec::new();
        mdia_payload.extend(synthetic_mdhd(language));
        mdia_payload.extend(synthetic_hdlr(handler));
        mdia_payload.extend(minf);
        let mut trak_payload = Vec::new();
        trak_payload.extend(mp4_box(b"tkhd", &[0u8; 8]));
        trak_payload.extend(mp4_box(b"mdia", &mdia_payload));
        mp4_box(b"trak", &trak_payload)
    }

    fn synthetic_chpl() -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.push(2);
        for (start_ticks, title) in [(0u64, "Intro"), (500_000_000u64, "Credits")] {
            payload.extend_from_slice(&start_ticks.to_be_bytes());
            let bytes = title.as_bytes();
            payload.push(u8::try_from(bytes.len()).expect("title fits u8"));
            payload.extend_from_slice(bytes);
        }
        mp4_box(b"chpl", &payload)
    }

    fn synthetic_moov() -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend(synthetic_mvhd());
        payload.extend(synthetic_trak(b"vide", "eng", &synthetic_avc1(1280, 720)));
        payload.extend(synthetic_trak(b"soun", "jpn", &synthetic_mp4a(2, 48_000)));
        payload.extend(mp4_box(b"udta", &synthetic_chpl()));
        mp4_box(b"moov", &payload)
    }

    fn synthetic_ftyp() -> Vec<u8> {
        mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isommp41")
    }

    fn synthetic_mp4() -> Vec<u8> {
        let mut data = synthetic_ftyp();
        data.extend(synthetic_moov());
        data
    }

    // ---- Temp file helper ---------------------------------------------------

    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        fn write(extension: &str, bytes: &[u8]) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "omni-emby-probe-{}-{unique}-{nanos}.{extension}",
                std::process::id()
            ));
            fs::write(&path, bytes).expect("write temp probe file");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    // ---- MKV tests ----------------------------------------------------------

    #[test]
    fn mkv_parses_streams_duration_chapters_and_markers() {
        let data = synthetic_mkv(false, 16, false);
        let probe = parse_mkv(&data).expect("synthetic mkv parses");
        assert!(probe.parsed);
        assert_eq!(probe.container, "mkv");
        assert_eq!(probe.duration_ticks, Some(1_200_000_000));
        assert_eq!(probe.streams.len(), 3);

        let video = &probe.streams[0];
        assert_eq!(video.index, 0);
        assert_eq!(video.stream_type, MediaStreamType::Video);
        assert_eq!(video.codec, "h264");
        assert_eq!(video.width, Some(1920));
        assert_eq!(video.height, Some(1080));
        assert_eq!(video.video_range.as_deref(), Some("HDR10"));
        assert_eq!(video.video_range_type.as_deref(), Some("HDR10"));
        assert!(video.is_default);
        assert_eq!(video.language.as_deref(), Some("en-us"));
        assert_eq!(video.title.as_deref(), Some("Main"));

        let audio = &probe.streams[1];
        assert_eq!(audio.index, 1);
        assert_eq!(audio.stream_type, MediaStreamType::Audio);
        assert_eq!(audio.codec, "aac");
        assert_eq!(audio.channels, Some(2));
        assert_eq!(audio.sample_rate, Some(48_000));
        assert_eq!(audio.bit_depth, Some(16));
        assert!(audio.is_default);
        assert_eq!(audio.language.as_deref(), Some("eng"));

        let subtitle = &probe.streams[2];
        assert_eq!(subtitle.index, 2);
        assert_eq!(subtitle.stream_type, MediaStreamType::Subtitle);
        assert_eq!(subtitle.codec, "ass");
        assert_eq!(subtitle.language.as_deref(), Some("eng"));
        assert_eq!(subtitle.title.as_deref(), Some("English"));
        assert!(subtitle.is_forced);
        assert!(!subtitle.is_default);

        assert_eq!(probe.chapters.len(), 2);
        assert_eq!(
            probe.chapters[0],
            Chapter {
                start_ticks: 0,
                end_ticks: Some(600_000_000),
                title: "Opening".to_owned(),
            }
        );
        assert_eq!(
            probe.chapters[1],
            Chapter {
                start_ticks: 1_100_000_000,
                end_ticks: Some(1_200_000_000),
                title: "Ending".to_owned(),
            }
        );
        assert_eq!(
            probe.markers,
            Markers {
                intro_start_ms: Some(0),
                intro_end_ms: Some(60_000),
                credits_start_ms: Some(110_000),
            }
        );
    }

    #[test]
    fn mkv_handles_unknown_size_segment_and_dynamic_range_variants() {
        let unknown =
            parse_mkv(&synthetic_mkv(true, 16, false)).expect("unknown-size segment parses");
        assert!(unknown.parsed);
        assert_eq!(unknown.streams.len(), 3);
        assert_eq!(unknown.duration_ticks, Some(1_200_000_000));
        assert_eq!(unknown.chapters.len(), 2);

        let dovi = parse_mkv(&synthetic_mkv(false, 16, true)).expect("dovi parses");
        let video = &dovi.streams[0];
        assert_eq!(video.video_range.as_deref(), Some("DOVI"));
        assert_eq!(video.video_range_type.as_deref(), Some("DOVI"));
        assert_eq!(video.dv_profile, Some(8));

        let hlg = parse_mkv(&synthetic_mkv(false, 18, false)).expect("hlg parses");
        assert_eq!(hlg.streams[0].video_range.as_deref(), Some("HLG"));
        assert_eq!(hlg.streams[0].video_range_type.as_deref(), Some("HLG"));

        let sdr = parse_mkv(&synthetic_mkv(false, 1, false)).expect("sdr parses");
        assert_eq!(sdr.streams[0].video_range.as_deref(), Some("SDR"));
        assert_eq!(sdr.streams[0].video_range_type.as_deref(), Some("SDR"));
    }

    #[test]
    fn mkv_codec_mapping_covers_supported_ids() {
        for (raw, expected) in [
            ("V_MPEG4/ISO/AVC", "h264"),
            ("V_MPEGH/ISO/HEVC", "hevc"),
            ("V_AV1", "av1"),
            ("V_VP9", "vp9"),
            ("V_VP8", "vp8"),
            ("V_MPEG4/ISO/ASP", "mpeg4"),
            ("V_MPEG2", "mpeg2video"),
            ("A_AAC", "aac"),
            ("A_AC3", "ac3"),
            ("A_EAC3", "eac3"),
            ("A_DTS", "dts"),
            ("A_TRUEHD", "truehd"),
            ("A_FLAC", "flac"),
            ("A_OPUS", "opus"),
            ("A_VORBIS", "vorbis"),
            ("A_MPEG/L3", "mp3"),
            ("S_TEXT/ASS", "ass"),
            ("S_TEXT/SSA", "ssa"),
            ("S_TEXT/UTF8", "srt"),
            ("S_TEXT/WEBVTT", "webvtt"),
            ("S_HDMV/PGS", "pgssub"),
            ("S_VOBSUB", "dvdsub"),
            ("S_DVD", "dvdsub"),
            ("V_MPEG4/ISO/HEVC", "hevc"),
            ("S_TEXT/UNKNOWN", "unknown"),
            ("mystery", "mystery"),
            ("", "unknown"),
        ] {
            assert_eq!(map_mkv_codec(raw), expected, "mapping for {raw}");
        }
    }

    // ---- marker tests -------------------------------------------------------

    #[test]
    fn detect_markers_handles_cjk_tokens_and_false_positives() {
        let chapters = vec![
            Chapter {
                start_ticks: 0,
                end_ticks: Some(300_000_000),
                title: "片头".to_owned(),
            },
            Chapter {
                start_ticks: 400_000_000,
                end_ticks: Some(500_000_000),
                title: "Episode".to_owned(),
            },
            Chapter {
                start_ticks: 600_000_000,
                end_ticks: Some(700_000_000),
                title: "片尾".to_owned(),
            },
        ];
        assert_eq!(
            detect_markers(&chapters),
            Markers {
                intro_start_ms: Some(0),
                intro_end_ms: Some(30_000),
                credits_start_ms: Some(60_000),
            }
        );

        let tokens = vec![
            Chapter {
                start_ticks: 0,
                end_ticks: Some(10_000_000),
                title: "OP".to_owned(),
            },
            Chapter {
                start_ticks: 20_000_000,
                end_ticks: Some(30_000_000),
                title: "Episode".to_owned(),
            },
            Chapter {
                start_ticks: 40_000_000,
                end_ticks: Some(50_000_000),
                title: "ED".to_owned(),
            },
        ];
        assert_eq!(
            detect_markers(&tokens),
            Markers {
                intro_start_ms: Some(0),
                intro_end_ms: Some(1_000),
                credits_start_ms: Some(4_000),
            }
        );

        let open_ended = vec![Chapter {
            start_ticks: 10_000,
            end_ticks: None,
            title: "Intro".to_owned(),
        }];
        assert_eq!(
            detect_markers(&open_ended),
            Markers {
                intro_start_ms: Some(1),
                intro_end_ms: Some(1),
                credits_start_ms: None,
            }
        );
        assert_eq!(detect_markers(&[]), Markers::default());
    }

    // ---- MP4 tests ----------------------------------------------------------

    #[test]
    fn mp4_parses_streams_duration_chapters_and_markers() {
        let probe = parse_mp4(&synthetic_mp4()).expect("synthetic mp4 parses");
        assert!(probe.parsed);
        assert_eq!(probe.container, "mp4");
        assert_eq!(probe.duration_ticks, Some(600_000_000));
        assert_eq!(probe.streams.len(), 2);

        let video = &probe.streams[0];
        assert_eq!(video.index, 0);
        assert_eq!(video.stream_type, MediaStreamType::Video);
        assert_eq!(video.codec, "h264");
        assert_eq!(video.width, Some(1280));
        assert_eq!(video.height, Some(720));
        assert_eq!(video.video_range.as_deref(), Some("SDR"));
        assert_eq!(video.video_range_type.as_deref(), Some("SDR"));
        assert!(video.is_default);
        assert_eq!(video.language.as_deref(), Some("eng"));

        let audio = &probe.streams[1];
        assert_eq!(audio.index, 1);
        assert_eq!(audio.stream_type, MediaStreamType::Audio);
        assert_eq!(audio.codec, "aac");
        assert_eq!(audio.channels, Some(2));
        assert_eq!(audio.sample_rate, Some(48_000));
        assert_eq!(audio.bit_depth, Some(16));
        assert!(audio.is_default);
        assert_eq!(audio.language.as_deref(), Some("jpn"));

        assert_eq!(probe.chapters.len(), 2);
        assert_eq!(
            probe.chapters[0],
            Chapter {
                start_ticks: 0,
                end_ticks: Some(500_000_000),
                title: "Intro".to_owned(),
            }
        );
        assert_eq!(
            probe.chapters[1],
            Chapter {
                start_ticks: 500_000_000,
                end_ticks: Some(600_000_000),
                title: "Credits".to_owned(),
            }
        );
        assert_eq!(
            probe.markers,
            Markers {
                intro_start_ms: Some(0),
                intro_end_ms: Some(50_000),
                credits_start_ms: Some(50_000),
            }
        );
    }

    #[test]
    fn mp4_language_decoding_and_version_one_mvhd() {
        assert_eq!(
            decode_mp4_language(pack_language("eng")),
            Some("eng".to_owned())
        );
        assert_eq!(
            decode_mp4_language(pack_language("jpn")),
            Some("jpn".to_owned())
        );
        assert_eq!(decode_mp4_language(pack_language("und")), None);
        assert_eq!(decode_mp4_language(0), None);

        let mut mvhd = vec![1u8, 0, 0, 0];
        mvhd.extend_from_slice(&0u64.to_be_bytes());
        mvhd.extend_from_slice(&0u64.to_be_bytes());
        mvhd.extend_from_slice(&90_000u32.to_be_bytes());
        mvhd.extend_from_slice(&180_000u64.to_be_bytes());
        let moov = mp4_box(b"moov", &mp4_box(b"mvhd", &mvhd));
        let probe = parse_mp4(&moov).expect("version 1 mvhd parses");
        assert!(probe.parsed);
        assert_eq!(probe.duration_ticks, Some(20_000_000));
        assert!(probe.streams.is_empty());
    }

    #[test]
    fn probe_file_reads_mp4_with_moov_at_end() {
        let mut bytes = synthetic_ftyp();
        bytes.extend(mp4_box(b"mdat", &vec![0u8; 64 * 1024]));
        bytes.extend(synthetic_moov());
        let temp = TempFile::write("mp4", &bytes);
        let probe = probe_file(temp.path(), "mp4");
        assert!(probe.parsed);
        assert_eq!(probe.container, "mp4");
        assert_eq!(probe.duration_ticks, Some(600_000_000));
        assert_eq!(probe.streams.len(), 2);
        assert_eq!(probe.streams[0].codec, "h264");
        assert_eq!(probe.streams[1].codec, "aac");
        assert_eq!(probe.chapters.len(), 2);
        assert_eq!(probe.markers.intro_start_ms, Some(0));
        assert_eq!(probe.markers.intro_end_ms, Some(50_000));
        assert_eq!(probe.markers.credits_start_ms, Some(50_000));
        let path = temp.path().to_path_buf();
        drop(temp);
        assert!(!path.exists());
    }

    #[test]
    fn probe_file_reads_mkv_and_webm_prefix() {
        let bytes = synthetic_mkv(false, 16, false);
        let temp = TempFile::write("mkv", &bytes);
        let probe = probe_file(temp.path(), "mkv");
        assert!(probe.parsed);
        assert_eq!(probe.container, "mkv");
        assert_eq!(probe.duration_ticks, Some(1_200_000_000));
        assert_eq!(probe.streams.len(), 3);
        assert_eq!(probe.chapters.len(), 2);
        let webm = probe_file(temp.path(), "webm");
        assert!(webm.parsed);
        assert_eq!(webm.streams.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn probe_contained_file_rejects_symlinked_root_intermediate_and_leaf() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "omni-emby-probe-contained-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("real")).expect("root dirs");
        fs::create_dir_all(&outside).expect("outside dir");
        let bytes = synthetic_mkv(false, 16, false);
        fs::write(root.join("real").join("movie.mkv"), &bytes).expect("real file");
        fs::write(outside.join("movie.mkv"), &bytes).expect("outside file");

        // 合法路径作为对照：解析成功。
        let control = probe_contained_file(&root, &root.join("real").join("movie.mkv"), "mkv")
            .expect("contained probe succeeds");
        assert!(control.parsed);
        assert_eq!(control.streams.len(), 3);

        // 叶子 symlink：containment 错误必须返回 Err，而不是伪装成空 ProbeResult。
        symlink(outside.join("movie.mkv"), root.join("leaf.mkv")).expect("leaf symlink");
        assert!(
            probe_contained_file(&root, &root.join("leaf.mkv"), "mkv").is_err(),
            "symlinked leaf must be rejected with an error"
        );

        // 中间目录 symlink。
        symlink(&outside, root.join("alias")).expect("dir symlink");
        assert!(
            probe_contained_file(&root, &root.join("alias").join("movie.mkv"), "mkv").is_err(),
            "symlinked intermediate dir must be rejected with an error"
        );

        // 根目录自身被替换为指向 outside 的 symlink。
        let swapped_root = base.join("swapped-root");
        symlink(&outside, &swapped_root).expect("root symlink");
        assert!(
            probe_contained_file(&swapped_root, &swapped_root.join("movie.mkv"), "mkv").is_err(),
            "symlinked root must be rejected with an error"
        );

        // 不存在的文件同样是 I/O 错误（Err），不是默认 ProbeResult。
        assert!(probe_contained_file(&root, &root.join("missing.mkv"), "mkv").is_err());

        // 容器内容畸形仍然回退为带 container 的默认 ProbeResult（解析失败而非读取失败）。
        fs::write(root.join("corrupt.mkv"), b"not a matroska file").expect("corrupt file");
        let corrupt = probe_contained_file(&root, &root.join("corrupt.mkv"), "mkv")
            .expect("corrupt container degrades to fallback");
        assert!(!corrupt.parsed);
        assert_eq!(corrupt.container, "mkv");
        assert!(corrupt.streams.is_empty());

        fs::remove_dir_all(&base).expect("cleanup");
    }

    // ---- malformed / caps ---------------------------------------------------

    #[test]
    fn malformed_inputs_are_rejected_or_degrade_without_panicking() {
        assert!(parse_mkv(&[]).is_err());
        assert!(parse_mp4(&[]).is_err());
        assert!(parse_mkv(b"not an ebml file").is_err());
        assert!(parse_mp4(b"not an mp4 file at all").is_err());
        assert!(parse_mp4(&[0, 0, 0, 4, b'f', b'r', b'e', b'e']).is_err());

        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = Vec::with_capacity(2048);
        for _ in 0..2048 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            random.push((state >> 32) as u8);
        }
        let _ = parse_mkv(&random);
        let _ = parse_mp4(&random);

        let mkv = synthetic_mkv(false, 16, false);
        let _ = parse_mkv(&mkv[..mkv.len() / 2]);
        let mp4 = synthetic_mp4();
        let _ = parse_mp4(&mp4[..mp4.len() / 2]);

        let mut oversized_box = vec![0u8; 16];
        oversized_box[0..4].copy_from_slice(&1u32.to_be_bytes());
        oversized_box[4..8].copy_from_slice(b"moov");
        oversized_box[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(parse_mp4(&oversized_box).is_err());

        let mut oversized_ebml = ebml_header();
        oversized_ebml.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
        oversized_ebml.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE]);
        let _ = parse_mkv(&oversized_ebml);

        let fallback = probe_file(Path::new("/definitely/missing/probe-input.mkv"), "mkv");
        assert!(!fallback.parsed);
        assert_eq!(fallback.container, "mkv");
        assert!(fallback.streams.is_empty());
        assert!(fallback.chapters.is_empty());
        assert_eq!(fallback.markers, Markers::default());
    }

    #[test]
    fn ebml_element_and_depth_caps_are_enforced() {
        let mut data = ebml_header();
        data.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0xFF]);
        for _ in 0..=MAX_EBML_ELEMENTS {
            data.extend_from_slice(&[0xEC, 0x80]);
        }
        let error = parse_mkv(&data).expect_err("element cap must trigger");
        assert!(matches!(error, ProbeError::InvalidData(message) if message.contains("limit")));

        let mut nested = ebml_element(&[0xAE], &[]);
        for _ in 0..MAX_EBML_DEPTH + 4 {
            nested = ebml_element(&[0xAE], &nested);
        }
        let mut data = ebml_header();
        data.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0xFF]);
        data.extend_from_slice(&nested);
        let error = parse_mkv(&data).expect_err("depth cap must trigger");
        assert!(matches!(error, ProbeError::InvalidData(message) if message.contains("deep")));
    }

    #[test]
    fn mp4_box_count_and_depth_caps_are_enforced() {
        let mut data = Vec::new();
        for _ in 0..=MAX_MP4_BOXES {
            data.extend_from_slice(&mp4_box(b"free", &[]));
        }
        let error = parse_mp4(&data).expect_err("box count cap must trigger");
        assert!(matches!(error, ProbeError::InvalidData(message) if message.contains("limit")));

        let mut nested = mp4_box(b"moov", &[]);
        for _ in 0..MAX_MP4_DEPTH + 4 {
            nested = mp4_box(b"moov", &nested);
        }
        let error = parse_mp4(&nested).expect_err("depth cap must trigger");
        assert!(matches!(error, ProbeError::InvalidData(message) if message.contains("deep")));
    }

    #[test]
    fn unsupported_container_falls_back() {
        let result = probe_file(Path::new("/definitely/missing/video.avi"), "avi");
        assert!(!result.parsed);
        assert_eq!(result.container, "avi");
        assert_eq!(result.duration_ticks, None);
        assert!(result.streams.is_empty());
        assert!(result.chapters.is_empty());
        assert_eq!(result.markers, Markers::default());
    }
}
