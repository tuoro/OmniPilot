//! OmniPilot 内置 Audiobookshelf（有声书）Direct Play 协议服务器。
//!
//! 100% 纯 Rust：不调用 `ffmpeg`/`ffprobe`、不做任何转码；本地文件 I/O 复用
//! `omni-emby` 的根目录 containment 校验、Range 解析与有界读取。ABS 会话令牌只以
//! SHA-256 摘要持久化，明文仅在登录响应中出现一次；本 crate 不启动任何后台任务。

mod auth;
mod dto;
mod error;
mod router;
mod util;

use std::sync::Arc;

use axum::Router;
use omni_core::{PlaybackSessionTracker, TrustedProxies};
use omni_emby::{CoverCache, EmbyAuth, LoginThrottle};
use omni_storage::{AbsSessionRepo, AudiobookProgressRepo, LibraryRepo, UserRepo};
use tokio::sync::Semaphore;

/// 内置 Audiobookshelf 路由器共享状态。
#[derive(Clone)]
pub struct AbsState {
    /// 用户仓储（登录查询与密码哈希）。
    pub users: UserRepo,
    /// 媒体库仓储。
    pub library: LibraryRepo,
    /// ABS 会话仓储（仅存令牌摘要）。
    pub sessions: AbsSessionRepo,
    /// 有声书精确秒级进度仓储。
    pub progress: AudiobookProgressRepo,
    /// 密码校验实现（与 Emby/Subsonic 共用宿主适配器）。
    pub auth: Arc<dyn EmbyAuth>,
    /// 登录失败限流器（与宿主 REST 登录共享同一实例）。
    pub login_throttle: Arc<LoginThrottle>,
    /// 可信反向代理集合（登录限流解析客户端 IP）。
    pub trusted_proxies: TrustedProxies,
    /// 展示的服务器版本。
    pub server_version: String,
    /// 约束并发直连流数量（每个流持有打开的文件句柄与 256 KiB 缓冲区直到传输结束）。
    pub stream_semaphore: Arc<Semaphore>,
    /// 约束封面整文件读取并发，防止并发内存放大。
    pub file_read_semaphore: Arc<Semaphore>,
    /// 有界封面字节 + ETag 缓存（跨克隆共享；命中 304 时不触碰磁盘）。
    pub cover_cache: Arc<CoverCache>,
    /// 会话有效期（秒）。
    pub session_ttl_secs: i64,
    /// 可选活跃播放会话注册表（供播放智能限速引擎追踪 LAN/WAN 播放）。
    pub playback_sessions: Option<Arc<PlaybackSessionTracker>>,
}

impl AbsState {
    /// 使用必填依赖构造状态（默认服务器版本、32 路直连流、4 路文件读取与 30 天会话）。
    #[must_use]
    pub fn new(
        users: UserRepo,
        library: LibraryRepo,
        sessions: AbsSessionRepo,
        progress: AudiobookProgressRepo,
        auth: Arc<dyn EmbyAuth>,
    ) -> Self {
        Self {
            users,
            library,
            sessions,
            progress,
            auth,
            login_throttle: Arc::new(LoginThrottle::new()),
            trusted_proxies: TrustedProxies::empty(),
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
            stream_semaphore: Arc::new(Semaphore::new(32)),
            file_read_semaphore: Arc::new(Semaphore::new(4)),
            cover_cache: Arc::new(CoverCache::new()),
            session_ttl_secs: 30 * 24 * 60 * 60,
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

    /// 注入展示的服务器版本。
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

    /// 注入文件读取并发信号量（主要用于测试与容量调整）。
    #[must_use]
    pub fn with_file_read_semaphore(mut self, semaphore: Arc<Semaphore>) -> Self {
        self.file_read_semaphore = semaphore;
        self
    }

    /// 注入封面缓存（主要用于测试与容量调整；克隆状态共享同一实例）。
    #[must_use]
    pub fn with_cover_cache(mut self, cover_cache: Arc<CoverCache>) -> Self {
        self.cover_cache = cover_cache;
        self
    }

    /// 注入会话有效期（秒）。
    #[must_use]
    pub fn with_session_ttl_secs(mut self, ttl_secs: i64) -> Self {
        self.session_ttl_secs = ttl_secs;
        self
    }

    /// 注入活跃播放会话注册表（供播放智能限速引擎追踪）。
    #[must_use]
    pub fn with_playback_sessions(mut self, playback_sessions: PlaybackSessionTracker) -> Self {
        self.playback_sessions = Some(Arc::new(playback_sessions));
        self
    }
}

/// 构建 Audiobookshelf 路由器。
///
/// 路由直接挂在根路径（`/status`、`/login`、`/api/...`）。生产挂载应使用
/// `into_make_service_with_connect_info::<SocketAddr>()` 提供 `ConnectInfo`；
/// 缺失时登录限流回退到固定匿名 IP 哨兵 `0.0.0.0`，用户名级限流仍然生效。
pub fn build_abs_router(state: AbsState) -> Router {
    router::build_router(state)
}
