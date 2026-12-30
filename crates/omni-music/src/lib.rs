//! OmniPilot 音乐库：纯 Rust 音频标签、目录扫描、文件整理与刮削客户端。
//!
//! 所有文件 I/O 都经过共享 `Semaphore(2)` + `spawn_blocking`，满载立即返回
//! [`MusicError::Busy`]（API 映射 429）；扫描/整理严格 canonicalize 根目录并拒绝
//! 符号链接越狱与 `..` 穿越。音乐库本身不启动任何后台任务，未使用时 0 空闲开销。

mod error;
mod organize;
mod scan;
mod scrape;
mod service;
mod tag;

pub use error::MusicError;
pub use organize::{
    MAX_FILENAME_BYTES, OrganizeMode, OrganizeRequest, OrganizeResult, sanitize_audio_filename,
};
pub use scan::{ScanResult, ScannedAudioFile, supported_audio_extension};
pub use scrape::{
    AudioDbAlbum, AudioDbArtist, MUSIC_CACHE_MAX_ENTRIES, MUSIC_CACHE_TTL, MUSIC_CACHE_TTL_SECS,
    MUSICBRAINZ_MAX_WAITERS, MUSICBRAINZ_MIN_INTERVAL, MUSICBRAINZ_USER_AGENT, MusicBrainzClient,
    MusicRelease, MusicReleaseTrack, MusicSearchItem, MusicSearchKind, MusicSearchResponse,
    THEAUDIODB_DEFAULT_KEY, TheAudioDbClient, validate_music_base_url,
};
pub use service::{
    MusicClients, MusicService, organize, read_cover, read_tags, scan_directory, write_tags,
};
pub use tag::{MusicCover, MusicTag, MusicTagPatch, read_cover_from_file, read_tags_from_file};

use std::path::Path;

/// 支持的音频扩展名白名单（小写）。
pub const AUDIO_EXTENSIONS: [&str; 7] = ["flac", "mp3", "m4a", "m4b", "opus", "ogg", "wav"];
/// 单次目录扫描最多返回的音频文件数。
pub const MAX_SCAN_FILES: usize = 2000;
/// 单次目录扫描最多访问的目录条目数。
pub const MAX_SCAN_ENTRIES: usize = 10_000;
/// 单次目录扫描最多访问的目录数。
pub const MAX_SCAN_DIRS: usize = 500;
/// 扫描结果中所有标签文本的总字节预算。
pub const MAX_SCAN_TAG_TEXT_BYTES: usize = 2 * 1024 * 1024;
/// 单个音频文件读取上限（2 GiB）。
pub const MAX_AUDIO_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// 单张封面图片读取上限（2 MiB）。
pub const MAX_COVER_BYTES: usize = 2 * 1024 * 1024;
/// 单个音频文件标签写回上限（32 MiB）。
pub const MAX_TAG_WRITE_BYTES: u64 = 32 * 1024 * 1024;
/// 单个标签文本字段最大字符数。
pub const MAX_TAG_TEXT_CHARS: usize = 512;
/// 音频文件 I/O 并发上限。
pub const FILE_IO_CONCURRENCY: usize = 2;

/// 判断路径是否具有白名单内的音频扩展名（大小写不敏感）。
#[must_use]
pub fn is_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            AUDIO_EXTENSIONS
                .iter()
                .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
}
