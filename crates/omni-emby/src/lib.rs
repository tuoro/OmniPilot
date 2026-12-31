//! OmniPilot 内置 Emby Direct Play 协议服务器。
//!
//! 100% 纯 Rust：零 `ffprobe`/`ffmpeg` 子进程、零外部转码依赖；所有文件 I/O 均以
//! `O_NOFOLLOW | O_NONBLOCK` + 根目录 containment 校验并受字节预算约束。
//! 本 crate 不启动任何后台任务；仅由调用方在显式启用独立 Emby 监听端口时挂载。

mod cover_cache;
mod etag;
mod managed;
mod nfo;
mod playback;
mod playback_stream;
mod probe;
mod router;
mod scanner;
mod stream;
mod strm;
mod subtitles;
mod throttle;

use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use omni_core::{PlaybackSessionTracker, TrustedProxies};
use omni_storage::{EmbySessionRepo, LibraryRepo, PlayStateRepo, StorageError, UserRepo};
use thiserror::Error;
use tokio::sync::Semaphore;

pub use cover_cache::{
    COVER_CACHE_MAX_BYTES, COVER_CACHE_MAX_ENTRIES, COVER_CACHE_MAX_ENTRY_BYTES, CoverCache,
    CoverCacheEntry, CoverCacheKey, CoverCandidateStamp, CoverCandidateState, CoverEmbeddedRead,
    CoverImageRead, CoverSourceStamp, MAX_CACHED_SKIPPED_CANDIDATES, cached_bytes_body, cover_etag,
    read_contained_image_candidate, read_embedded_cover_candidate,
};
pub use etag::{IF_NONE_MATCH_MAX_BYTES, if_none_match_matches};
pub use managed::{
    MANAGED_SUBTITLE_EXTENSIONS, MAX_MANAGED_IMAGE_BYTES, MAX_MANAGED_SUBTITLE_BYTES, artwork_dir,
    artwork_path, artwork_relative_path, ensure_managed_dirs, is_managed_artwork_path,
    is_managed_subtitle_path, managed_media_root, normalize_subtitle_extension, read_managed_file,
    remove_managed_file, remove_managed_item_dirs, subtitle_item_dir, subtitle_item_relative_dir,
    subtitle_path, subtitle_relative_path, subtitles_dir, validate_stored_name, write_managed_file,
};
pub use nfo::{
    MAX_NFO_BYTES, NfoKind, NfoMetadata, parse_nfo_bytes, read_nfo_file, read_nfo_file_contained,
};
pub use playback::{
    ANONYMOUS_CLIENT_IP, PlaybackReportMode, estimate_bitrate_bps, report_playback,
    resolve_client_ip, resolve_playback_client_ip,
};
pub use playback_stream::{
    PLAYBACK_STREAM_REFRESH_INTERVAL, PlaybackStreamGuard, wrap_playback_stream_body,
};
pub use probe::{
    MAX_EBML_DEPTH, MAX_EBML_ELEMENTS, MAX_MOOV_BYTES, MAX_MP4_BOXES, MAX_MP4_DEPTH,
    MAX_PROBE_BYTES, ProbeError, ProbeResult, detect_markers, parse_mkv, parse_mp4,
    probe_contained_file, probe_file,
};
pub use router::build_emby_router;
pub use scanner::{
    DownloaderScanState, MAX_SCAN_DEPTH, MAX_SCAN_DIRS, MAX_SCAN_ENTRIES, MAX_SCAN_FILES,
    ScanStats, TorrentScanEntry, TorrentScanFile, library_root_scan_lock, map_remote_path,
    scan_library_root, scan_library_root as scan_root, scan_library_root_with_downloader_state,
    scan_library_root_with_managed_media, scan_library_root_with_skip_paths,
};
pub use stream::{
    LocalMediaFile, RangeOutcome, build_stream_response, media_content_type, normalize_root_path,
    open_contained_file, open_contained_handle, permit_bytes_body, read_contained_bounded,
    resolve_range, sniff_image_mime,
};
pub use strm::{
    MAX_STRM_BYTES, StrmAllowedHost, StrmError, StrmTarget, normalize_strm_allowed_hosts,
    read_strm_file, read_strm_file_contained, validate_strm_text,
};
pub use subtitles::{
    ExternalSubtitle, discover_subtitles, subtitle_content_type, subtitle_format_from_extension,
};
pub use throttle::{AttemptGuard, LoginThrottle};

/// Emby 协议层统一错误类型（对外响应只输出稳定安全摘要，绝不回显路径/URL/token）。
#[derive(Debug, Error)]
pub enum EmbyError {
    /// 资源不存在。
    #[error("not found")]
    NotFound,
    /// 越权访问。
    #[error("forbidden")]
    Forbidden,
    /// 未认证或令牌已失效。
    #[error("unauthorized")]
    Unauthorized,
    /// 请求参数不合法。
    #[error("bad request")]
    BadRequest,
    /// 登录失败限流（附带建议重试秒数）。
    #[error("rate limited")]
    RateLimited(u64),
    /// 文件 I/O 并发已满。
    #[error("busy")]
    Busy,
    /// 同一根目录的扫描已在进行中。
    #[error("scan already in progress")]
    ScanInProgress,
    /// 持久化层错误。
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// 文件系统 I/O 错误。
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// 内部错误（仅日志使用，不回显给客户端）。
    #[error("internal error: {0}")]
    Internal(String),
}

/// Emby 登录所需的密码校验抽象。
///
/// 由宿主（`omni-server`）实现，复用现有的 Argon2 有界校验；登录限流器
/// [`LoginThrottle`] 由本 crate 提供并通过 [`EmbyState::login_throttle`] 与宿主共享，
/// 本 crate 不直接依赖 `omni-server`，避免循环依赖。
pub trait EmbyAuth: Send + Sync {
    /// 校验明文密码与已编码的 Argon2 哈希。
    fn verify_password<'a>(
        &'a self,
        password: String,
        encoded_hash: String,
    ) -> Pin<Box<dyn Future<Output = Result<bool, EmbyError>> + Send + 'a>>;
    /// 用户不存在/无密码哈希时执行恒定时间虚拟校验。
    fn dummy_verify<'a>(
        &'a self,
        password: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), EmbyError>> + Send + 'a>>;
}

/// 本地图片/外挂字幕整文件读取的默认并发上限。
pub const MAX_CONCURRENT_FILE_READS: usize = 4;

/// 并发直连流（`/Videos|/Audio/{id}/stream`）的默认上限。
pub const MAX_CONCURRENT_STREAMS: usize = 32;

/// 内置 Emby 路由器共享状态。
#[derive(Clone)]
pub struct EmbyState {
    /// 用户仓储（登录查询与密码哈希）。
    pub users: UserRepo,
    /// 媒体库仓储。
    pub library: LibraryRepo,
    /// 播放状态仓储。
    pub play_states: PlayStateRepo,
    /// Emby 会话仓储（仅存令牌摘要）。
    pub sessions: EmbySessionRepo,
    /// 密码校验实现。
    pub auth: Arc<dyn EmbyAuth>,
    /// 登录失败限流器（与宿主 REST 登录共享同一实例）。
    pub login_throttle: Arc<LoginThrottle>,
    /// 展示的服务器名称。
    pub server_name: String,
    /// 服务器唯一 ID。
    pub server_id: String,
    /// 服务器版本。
    pub server_version: String,
    /// 可信反向代理集合（登录限流解析客户端 IP）。
    pub trusted_proxies: TrustedProxies,
    /// 会话有效期（秒）。
    pub session_ttl_secs: i64,
    /// 约束本地图片与外挂字幕整文件读取并发，防止并发内存放大。
    pub file_read_semaphore: Arc<Semaphore>,
    /// 约束并发直连流数量（每个流持有打开的文件句柄与 256 KiB 缓冲区直到传输结束）。
    pub stream_semaphore: Arc<Semaphore>,
    /// 有界封面字节 + ETag 缓存（跨克隆共享；命中 304 时不触碰磁盘）。
    pub cover_cache: Arc<CoverCache>,
    /// 托管媒体数据根目录（`{data_dir}/media`，下含 `artwork/` 与 `subtitles/`）。
    pub managed_media_dir: Option<PathBuf>,
    /// 可选活跃播放会话注册表（供播放智能限速引擎追踪 LAN/WAN 播放）。
    pub playback_sessions: Option<Arc<PlaybackSessionTracker>>,
}

impl fmt::Debug for EmbyState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EmbyState")
            .field("server_name", &self.server_name)
            .field("server_id", &self.server_id)
            .field("server_version", &self.server_version)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("session_ttl_secs", &self.session_ttl_secs)
            .finish_non_exhaustive()
    }
}

impl EmbyState {
    /// 使用必填依赖构造状态（默认服务器名称/ID/版本与 30 天会话有效期）。
    #[must_use]
    pub fn new(
        users: UserRepo,
        library: LibraryRepo,
        play_states: PlayStateRepo,
        sessions: EmbySessionRepo,
        auth: Arc<dyn EmbyAuth>,
    ) -> Self {
        Self {
            users,
            library,
            play_states,
            sessions,
            auth,
            login_throttle: Arc::new(LoginThrottle::new()),
            server_name: "OmniPilot".to_owned(),
            server_id: "omnipilot".to_owned(),
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
            trusted_proxies: TrustedProxies::empty(),
            session_ttl_secs: omni_storage::DEFAULT_EMBY_SESSION_TTL_SECS,
            file_read_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_FILE_READS)),
            stream_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_STREAMS)),
            cover_cache: Arc::new(CoverCache::new()),
            managed_media_dir: None,
            playback_sessions: None,
        }
    }

    /// 注入登录失败限流器（与宿主 REST 登录共享同一实例）。
    #[must_use]
    pub fn with_login_throttle(mut self, login_throttle: Arc<LoginThrottle>) -> Self {
        self.login_throttle = login_throttle;
        self
    }

    /// 注入文件读取并发信号量（主要用于测试与容量调整）。
    #[must_use]
    pub fn with_file_read_semaphore(mut self, file_read_semaphore: Arc<Semaphore>) -> Self {
        self.file_read_semaphore = file_read_semaphore;
        self
    }

    /// 注入并发直连流信号量（主要用于测试与容量调整）。
    #[must_use]
    pub fn with_stream_semaphore(mut self, stream_semaphore: Arc<Semaphore>) -> Self {
        self.stream_semaphore = stream_semaphore;
        self
    }

    /// 注入封面缓存（主要用于测试与容量调整；克隆状态共享同一实例）。
    #[must_use]
    pub fn with_cover_cache(mut self, cover_cache: Arc<CoverCache>) -> Self {
        self.cover_cache = cover_cache;
        self
    }

    /// 注入托管媒体数据根目录（`{data_dir}/media`）。
    #[must_use]
    pub fn with_managed_media_dir(mut self, managed_media_dir: PathBuf) -> Self {
        self.managed_media_dir = Some(managed_media_dir);
        self
    }

    /// 注入可信反向代理集合。
    #[must_use]
    pub fn with_trusted_proxies(mut self, trusted_proxies: TrustedProxies) -> Self {
        self.trusted_proxies = trusted_proxies;
        self
    }

    /// 注入会话有效期（秒）。
    #[must_use]
    pub fn with_session_ttl_secs(mut self, session_ttl_secs: i64) -> Self {
        self.session_ttl_secs = session_ttl_secs;
        self
    }

    /// 注入活跃播放会话注册表（供播放智能限速引擎追踪）。
    #[must_use]
    pub fn with_playback_sessions(mut self, playback_sessions: PlaybackSessionTracker) -> Self {
        self.playback_sessions = Some(Arc::new(playback_sessions));
        self
    }
}
