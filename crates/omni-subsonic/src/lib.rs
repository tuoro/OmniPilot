//! OmniPilot 内置 OpenSubsonic（音乐）Direct Play 协议服务器。
//!
//! 纯 Rust：零 FFmpeg/ffprobe/转码；所有本地文件读取复用 `omni-emby` 的 fd-relative
//! containment 打开、`Range` 流式响应与登录限流原语。认证支持现代 `apiKey`、主登录
//! password/隔离 `app_password`（`u`+`p`，含 `enc:<hex>`）以及传统
//! `u`+`t`+`s`（MD5+salt，仅校验 AEAD 加密的隔离 `app_password`）。所有协议错误以
//! HTTP 200 的 `status:"failed"` 信封返回；登录限流与并发信号量繁忙返回 HTTP 429。
//!
//! 本 crate 不启动后台任务；仅由调用方在显式启用独立 Subsonic 监听端口时挂载。

mod auth;
mod cover;
mod dto;
mod error;
mod params;
mod response;
mod router;
mod util;

use std::sync::Arc;

use omni_core::{PlaybackSessionTracker, TrustedProxies};
use omni_emby::{CoverCache, EmbyAuth, LoginThrottle};
use omni_storage::{
    LibraryRepo, PlayStateRepo, SubsonicCredentialRepo, SubsonicStarRepo, UserRepo,
};
use tokio::sync::Semaphore;

pub use router::build_subsonic_router;

/// 内置 OpenSubsonic 路由器共享状态。
#[derive(Clone)]
pub struct SubsonicState {
    /// 用户仓储（用户名查询、启用状态与主登录password哈希）。
    pub users: UserRepo,
    /// 媒体库仓储（根目录、专辑与音频条目）。
    pub library: LibraryRepo,
    /// 播放状态仓储（`recent` 专辑列表与 scrobble）。
    pub play_states: PlayStateRepo,
    /// Subsonic 收藏仓储（严格按用户隔离）。
    pub stars: SubsonicStarRepo,
    /// Subsonic 隔离凭据仓储（API Key 摘要与 AEAD 加密的 app password）。
    pub credentials: SubsonicCredentialRepo,
    /// 主登录password校验实现（由宿主注入，复用 Argon2 有界校验）。
    pub auth: Arc<dyn EmbyAuth>,
    /// 登录失败限流器（与宿主 REST 登录共享同一实例）。
    pub login_throttle: Arc<LoginThrottle>,
    /// 可信反向代理集合（登录限流解析客户端 IP）。
    pub trusted_proxies: TrustedProxies,
    /// 服务器版本（写入响应信封 `serverVersion`）。
    pub server_version: String,
    /// 并发直连流数量上限。
    pub stream_semaphore: Arc<Semaphore>,
    /// 并发本地图片读取上限。
    pub file_read_semaphore: Arc<Semaphore>,
    /// 有界封面/ETag LRU 缓存（鉴权与可见性校验之后才查询）。
    pub cover_cache: Arc<CoverCache>,
    /// 可选活跃播放会话注册表（供播放智能限速引擎追踪 LAN/WAN 播放）。
    pub playback_sessions: Option<Arc<PlaybackSessionTracker>>,
}

impl SubsonicState {
    /// 使用必填依赖构造状态（默认限流器、空可信代理、默认并发上限）。
    pub fn new(
        users: UserRepo,
        library: LibraryRepo,
        play_states: PlayStateRepo,
        stars: SubsonicStarRepo,
        credentials: SubsonicCredentialRepo,
        auth: Arc<dyn EmbyAuth>,
    ) -> Self {
        Self {
            users,
            library,
            play_states,
            stars,
            credentials,
            auth,
            login_throttle: Arc::new(LoginThrottle::new()),
            trusted_proxies: TrustedProxies::empty(),
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
            stream_semaphore: Arc::new(Semaphore::new(32)),
            file_read_semaphore: Arc::new(Semaphore::new(4)),
            cover_cache: Arc::new(CoverCache::new()),
            playback_sessions: None,
        }
    }

    /// 注入登录失败限流器（与宿主 REST 登录共享同一实例）。
    #[must_use]
    pub fn with_login_throttle(mut self, throttle: Arc<LoginThrottle>) -> Self {
        self.login_throttle = throttle;
        self
    }

    /// 注入可信反向代理集合。
    #[must_use]
    pub fn with_trusted_proxies(mut self, trusted_proxies: TrustedProxies) -> Self {
        self.trusted_proxies = trusted_proxies;
        self
    }

    /// 注入服务器版本（写入响应信封 `serverVersion`）。
    #[must_use]
    pub fn with_server_version(mut self, version: impl Into<String>) -> Self {
        self.server_version = version.into();
        self
    }

    /// 注入并发直连流信号量（主要用于测试与容量调整）。
    #[must_use]
    pub fn with_stream_semaphore(mut self, semaphore: Arc<Semaphore>) -> Self {
        self.stream_semaphore = semaphore;
        self
    }

    /// 注入并发本地图片读取信号量（主要用于测试与容量调整）。
    #[must_use]
    pub fn with_file_read_semaphore(mut self, semaphore: Arc<Semaphore>) -> Self {
        self.file_read_semaphore = semaphore;
        self
    }

    /// 注入有界封面/ETag LRU 缓存（共享实例由宿主注入）。
    #[must_use]
    pub fn with_cover_cache(mut self, cover_cache: Arc<CoverCache>) -> Self {
        self.cover_cache = cover_cache;
        self
    }

    /// 注入活跃播放会话注册表（供播放智能限速引擎追踪）。
    #[must_use]
    pub fn with_playback_sessions(mut self, playback_sessions: PlaybackSessionTracker) -> Self {
        self.playback_sessions = Some(Arc::new(playback_sessions));
        self
    }
}
