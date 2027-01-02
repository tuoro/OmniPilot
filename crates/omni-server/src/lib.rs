//! OmniPilot HTTP 服务端（Route A：纯 REST + SSE）。
//!
//! 路由前缀默认 `/api/v1`，健康检查位于根路径 `/health/live` 与 `/health/ready`。
//! 成功响应直接返回资源体；创建返回 `201 Created`；删除与无响应体写操作返回
//! `204 No Content`；错误统一为 `{code,message,details?}` JSON（含 404/405 fallback）。

mod api;
mod auth;
mod error;
mod scraper_config;
mod state;
mod web_ui;

pub use auth::{AuthUser, ResourceAuth, ResourceCookieAuth, Superuser};
pub use error::{ApiError, ValidationIssue};
pub use state::{
    AppState, SecurityConfig, ServerError, get_setting_cached, init_state, invalidate_setting_cache,
};

use std::future::Future;
use std::io::Write as _;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use axum::Router;
use axum::middleware;
use axum::routing::{delete, get, patch, post, put};
use omni_core::AppConfig;
use tokio::net::TcpListener;

/// 使用已初始化的应用状态构造 Axum 路由。
pub fn build_app(state: AppState) -> Router {
    let prefix = state.security.api_prefix.clone();
    let path = |suffix: &str| format!("{prefix}{suffix}");
    Router::new()
        // 健康探针（根路径）
        .route("/health/live", get(api::health::live))
        .route("/health/ready", get(api::health::ready))
        // 认证
        .route(
            &path("/auth/initialization"),
            get(api::login::get_initialization).post(api::login::post_initialization),
        )
        .route(&path("/auth/login"), post(api::login::login))
        .route(&path("/auth/logout"), post(api::login::logout))
        // 系统信息与设置
        .route(&path("/system/info"), get(api::system::info))
        .route(&path("/system/metrics"), get(api::system::metrics))
        .route(&path("/system/settings"), get(api::system::list_settings))
        .route(
            &path("/system/settings/{key}"),
            get(api::system::get_setting)
                .put(api::system::put_setting)
                .delete(api::system::delete_setting),
        )
        // 可选播放智能限速（默认关闭，全部端点仅超级管理员）
        .route(
            &path("/system/playback-throttle"),
            get(api::playback_throttle::get_playback_throttle)
                .patch(api::playback_throttle::patch_playback_throttle),
        )
        .route(
            &path("/system/playback-throttle/preflight"),
            post(api::playback_throttle::preflight_playback_throttle),
        )
        .route(
            &path("/system/playback-throttle/restore"),
            post(api::playback_throttle::restore_playback_throttle),
        )
        // 用户
        .route(
            &path("/users"),
            get(api::user::list_users).post(api::user::create_user),
        )
        .route(&path("/users/me"), get(api::user::get_me))
        .route(
            &path("/users/{id}"),
            get(api::user::get_user)
                .patch(api::user::patch_user)
                .delete(api::user::delete_user),
        )
        // 媒体识别、搜索、详情与 TMDB 季信息
        .route(&path("/media/recognize"), get(api::media::recognize))
        .route(
            &path("/media/recognize-path"),
            get(api::media::recognize_path),
        )
        .route(&path("/media/search"), get(api::media::search))
        .route(&path("/media/tmdb/{id}/seasons"), get(api::tmdb::seasons))
        .route(
            &path("/media/tmdb/{id}/seasons/{season}"),
            get(api::tmdb::season_detail),
        )
        .route(&path("/media/{source}/{id}"), get(api::media::detail))
        // 站点
        .route(
            &path("/sites"),
            get(api::site::list_sites).post(api::site::create_site),
        )
        .route(
            &path("/sites/priorities"),
            put(api::site::update_priorities),
        )
        .route(&path("/sites/statistics"), get(api::site::list_statistics))
        .route(
            &path("/sites/statistics/{domain}"),
            get(api::site::get_statistics),
        )
        .route(
            &path("/sites/cookiecloud/sync"),
            post(api::site::cookiecloud_sync),
        )
        .route(
            &path("/sites/{id}"),
            get(api::site::get_site)
                .patch(api::site::patch_site)
                .delete(api::site::delete_site),
        )
        .route(&path("/sites/{id}/cookie"), put(api::site::set_cookie))
        .route(&path("/sites/{id}/test"), post(api::site::test_site))
        .route(
            &path("/sites/{id}/resources"),
            get(api::site::site_resources),
        )
        // 搜索
        .route(&path("/search/title"), get(api::search::search_title))
        .route(
            &path("/search/title/stream"),
            get(api::search::stream_title),
        )
        .route(
            &path("/search/media/{source}/{id}"),
            get(api::search::search_media),
        )
        .route(
            &path("/search/media/{source}/{id}/stream"),
            get(api::search::stream_media),
        )
        .route(&path("/search/last"), get(api::search::search_last))
        .route(
            &path("/search/last/context"),
            get(api::search::search_last_context),
        )
        // 资源优先级方案
        .route(
            &path("/priority-profiles"),
            get(api::priority_profile::list_priority_profiles)
                .post(api::priority_profile::create_priority_profile),
        )
        .route(
            &path("/priority-profiles/{id}"),
            get(api::priority_profile::get_priority_profile)
                .patch(api::priority_profile::patch_priority_profile)
                .delete(api::priority_profile::delete_priority_profile),
        )
        // 下载器管理
        .route(
            &path("/downloaders"),
            get(api::downloader::list_downloaders).post(api::downloader::create_downloader),
        )
        .route(
            &path("/downloaders/{id}"),
            get(api::downloader::get_downloader)
                .patch(api::downloader::patch_downloader)
                .delete(api::downloader::delete_downloader),
        )
        .route(
            &path("/downloaders/{id}/test"),
            post(api::downloader::test_downloader),
        )
        // 下载任务与 P0 闭环
        .route(
            &path("/downloads"),
            get(api::download::list_downloads).post(api::download::create_download),
        )
        .route(
            &path("/downloads/history"),
            get(api::download::list_download_history),
        )
        .route(
            &path("/downloads/{downloader_id}/{hash}"),
            patch(api::download::update_download).delete(api::download::delete_download),
        )
        .route(
            &path("/downloads/{downloader_id}/{hash}/pause"),
            post(api::download::pause_download),
        )
        .route(
            &path("/downloads/{downloader_id}/{hash}/resume"),
            post(api::download::resume_download),
        )
        // 种子缓存
        .route(
            &path("/torrents/cache"),
            get(api::torrent::list_torrent_cache).delete(api::torrent::clear_torrent_cache),
        )
        .route(
            &path("/torrents/cache/{domain}/{hash}"),
            delete(api::torrent::delete_torrent_cache_entry),
        )
        .route(
            &path("/torrents/cache/{domain}/{hash}/reidentify"),
            post(api::torrent::reidentify_torrent),
        )
        // 媒体服务器
        .route(
            &path("/media-servers"),
            get(api::media_server::list_media_servers).post(api::media_server::create_media_server),
        )
        .route(
            &path("/media-servers/{id}"),
            get(api::media_server::get_media_server)
                .patch(api::media_server::patch_media_server)
                .delete(api::media_server::delete_media_server),
        )
        .route(
            &path("/media-servers/{id}/test"),
            post(api::media_server::test_media_server),
        )
        .route(
            &path("/media-servers/{id}/refresh"),
            post(api::media_server::refresh_media_server),
        )
        // 媒体库管理（超管）
        .route(
            &path("/library/roots"),
            get(api::library::list_roots).post(api::library::create_root),
        )
        .route(
            &path("/library/roots/{id}"),
            patch(api::library::patch_root).delete(api::library::delete_root),
        )
        .route(
            &path("/library/roots/{id}/scan"),
            post(api::library::scan_root),
        )
        .route(
            &path("/library/roots/{id}/scrape"),
            post(api::scrape::scrape_library_root),
        )
        .route(&path("/scrape/path"), post(api::scrape::scrape_path))
        .route(
            &path("/library/items/{id}/markers"),
            patch(api::library::patch_markers),
        )
        .route(
            &path("/library/items/{id}/identify"),
            patch(api::library::identify_item),
        )
        .route(
            &path("/library/items/{id}/delete"),
            post(api::library_safety::delete_item),
        )
        .route(
            &path("/library/health/orphans"),
            get(api::library_safety::inspect_orphans),
        )
        .route(
            &path("/library/health/orphans/clean"),
            post(api::library_safety::clean_orphans),
        )
        .route(
            &path("/library/items/{id}/subtitles"),
            get(api::subtitles::list_subtitles)
                .post(api::subtitles::create_subtitle)
                .layer(axum::extract::DefaultBodyLimit::max(
                    api::subtitles::MAX_SUBTITLE_UPLOAD_BODY_BYTES,
                )),
        )
        .route(
            &path("/library/items/{id}/subtitles/{sub_id}"),
            patch(api::subtitles::patch_subtitle).delete(api::subtitles::delete_subtitle),
        )
        // Subsonic 隔离凭据（每用户仅管理自己的凭据）
        .route(
            &path("/subsonic/credentials"),
            get(api::subsonic::get_credentials)
                .post(api::subsonic::create_credentials)
                .delete(api::subsonic::delete_credentials),
        )
        // 监控目录（超管）
        .route(
            &path("/watchers"),
            get(api::watcher::list_watchers).post(api::watcher::create_watcher),
        )
        .route(
            &path("/watchers/{id}"),
            get(api::watcher::get_watcher)
                .patch(api::watcher::patch_watcher)
                .delete(api::watcher::delete_watcher),
        )
        .route(
            &path("/watchers/{id}/scan"),
            post(api::watcher::scan_watcher),
        )
        // 转移记录与手动转移
        .route(&path("/transfers"), get(api::transfer::list_transfers))
        .route(&path("/transfers/run"), post(api::transfer::run_transfer))
        .route(
            &path("/transfers/{id}/rollback"),
            post(api::transfer::rollback_transfer),
        )
        // 订阅管理
        .route(
            &path("/subscriptions"),
            get(api::subscription::list_subscriptions).post(api::subscription::create_subscription),
        )
        .route(
            &path("/subscriptions/{id}"),
            get(api::subscription::get_subscription)
                .patch(api::subscription::patch_subscription)
                .delete(api::subscription::delete_subscription),
        )
        .route(
            &path("/subscriptions/{id}/pause"),
            post(api::subscription::pause_subscription),
        )
        .route(
            &path("/subscriptions/{id}/resume"),
            post(api::subscription::resume_subscription),
        )
        .route(
            &path("/subscriptions/{id}/check"),
            post(api::subscription::check_subscription),
        )
        // 音乐库（登录用户搜索/发行版/封面；超管扫描/标签/整理）
        .route(&path("/music/search"), get(api::music::search_music))
        .route(&path("/music/cover"), get(api::music::music_cover))
        .route(
            &path("/music/releases/{mbid}"),
            get(api::music::get_release),
        )
        .route(&path("/music/scan"), post(api::music::scan_music))
        .route(&path("/music/tag"), post(api::music::tag_music))
        .route(&path("/music/organize"), post(api::music::organize_music))
        // 纯原生 MCP Server 与管理端点
        .route(&path("/mcp"), post(api::mcp::mcp_endpoint))
        .route(
            &path("/mcp/keys"),
            get(api::mcp::list_mcp_keys).post(api::mcp::create_mcp_key),
        )
        .route(&path("/mcp/keys/{id}"), delete(api::mcp::delete_mcp_key))
        .route(&path("/mcp/audit"), get(api::mcp::list_mcp_audit))
        // 内置模块（超管）
        .route(&path("/modules"), get(api::modules::list_modules))
        .route(
            &path("/modules/{id}"),
            get(api::modules::get_module).patch(api::modules::patch_module),
        )
        .route(&path("/modules/{id}/run"), post(api::modules::run_module))
        // 通知渠道（超管）
        .route(
            &path("/notifications"),
            get(api::notification::list_notifications).post(api::notification::create_notification),
        )
        .route(
            &path("/notifications/{id}"),
            get(api::notification::get_notification)
                .patch(api::notification::patch_notification)
                .delete(api::notification::delete_notification),
        )
        .route(
            &path("/notifications/{id}/test"),
            post(api::notification::test_notification),
        )
        // 外部 Webhook（超管）
        .route(
            &path("/webhooks"),
            get(api::webhook::list_webhooks).post(api::webhook::create_webhook),
        )
        .route(
            &path("/webhooks/{id}"),
            get(api::webhook::get_webhook)
                .patch(api::webhook::patch_webhook)
                .delete(api::webhook::delete_webhook),
        )
        .route(
            &path("/webhooks/{id}/test"),
            post(api::webhook::test_webhook),
        )
        .fallback(web_ui::fallback_handler)
        .method_not_allowed_fallback(error::method_not_allowed)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::refresh_resource_cookie,
        ))
        .with_state(state)
}

/// 复用现有 Argon2 有界校验与登录限流的 Emby 认证适配器。
struct ServerEmbyAuth {
    state: AppState,
}

impl omni_emby::EmbyAuth for ServerEmbyAuth {
    fn verify_password<'a>(
        &'a self,
        password: String,
        encoded_hash: String,
    ) -> Pin<Box<dyn Future<Output = Result<bool, omni_emby::EmbyError>> + Send + 'a>> {
        Box::pin(async move {
            crate::state::verify_password_bounded(&self.state, password, encoded_hash)
                .await
                .map_err(map_auth_backend_error)
        })
    }

    fn dummy_verify<'a>(
        &'a self,
        password: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), omni_emby::EmbyError>> + Send + 'a>> {
        Box::pin(async move {
            crate::state::verify_password_bounded(
                &self.state,
                password,
                (*self.state.dummy_password_hash).clone(),
            )
            .await
            .map(|_| ())
            .map_err(map_auth_backend_error)
        })
    }
}

/// 把宿主 Argon2 有界校验的失败映射为协议层错误：并发饱和/排队超时的 429 必须
/// 原样保留为 `RateLimited`，不得被压平成 500 内部错误。
fn map_auth_backend_error(error: ApiError) -> omni_emby::EmbyError {
    if error.status() == axum::http::StatusCode::TOO_MANY_REQUESTS {
        omni_emby::EmbyError::RateLimited(error.retry_after().unwrap_or(1))
    } else {
        omni_emby::EmbyError::Internal("password verification failed".to_owned())
    }
}

/// 使用已初始化的应用状态构造内置 Emby 共享状态。
pub fn build_emby_state(state: &AppState) -> omni_emby::EmbyState {
    omni_emby::EmbyState::new(
        state.users.clone(),
        state.library.clone(),
        state.play_states.clone(),
        state.emby_sessions.clone(),
        Arc::new(ServerEmbyAuth {
            state: state.clone(),
        }),
    )
    .with_managed_media_dir(state.managed_media_dir.clone())
    .with_trusted_proxies(state.security.trusted_proxies.clone())
    .with_login_throttle(state.login_throttle.clone())
    .with_playback_sessions(state.playback_throttle.sessions())
}

/// 构造共享的 Argon2 密码校验适配器（Emby / Subsonic / Audiobookshelf 复用）。
fn shared_emby_auth(state: &AppState) -> Arc<dyn omni_emby::EmbyAuth> {
    Arc::new(ServerEmbyAuth {
        state: state.clone(),
    })
}

/// 使用已初始化的应用状态构造内置 OpenSubsonic 共享状态。
pub fn build_subsonic_state(state: &AppState) -> omni_subsonic::SubsonicState {
    omni_subsonic::SubsonicState::new(
        state.users.clone(),
        state.library.clone(),
        state.play_states.clone(),
        state.subsonic_stars.clone(),
        state.subsonic_credentials.clone(),
        shared_emby_auth(state),
    )
    .with_trusted_proxies(state.security.trusted_proxies.clone())
    .with_login_throttle(state.login_throttle.clone())
    .with_playback_sessions(state.playback_throttle.sessions())
}

/// 使用已初始化的应用状态构造内置 OpenSubsonic 协议路由。
///
/// 仅在显式启用独立 Subsonic 监听端口时由 [`serve`] 挂载；不启动任何后台任务。
pub fn build_subsonic_app(state: &AppState) -> Router {
    omni_subsonic::build_subsonic_router(build_subsonic_state(state))
}

/// 使用已初始化的应用状态构造内置 Audiobookshelf 共享状态。
pub fn build_abs_state(state: &AppState) -> omni_audiobookshelf::AbsState {
    omni_audiobookshelf::AbsState::new(
        state.users.clone(),
        state.library.clone(),
        state.abs_sessions.clone(),
        state.audiobook_progress.clone(),
        shared_emby_auth(state),
    )
    .with_trusted_proxies(state.security.trusted_proxies.clone())
    .with_login_throttle(state.login_throttle.clone())
    .with_playback_sessions(state.playback_throttle.sessions())
}

/// 使用已初始化的应用状态构造内置 Audiobookshelf 协议路由。
///
/// 仅在显式启用独立 Audiobookshelf 监听端口时由 [`serve`] 挂载；不启动任何后台任务。
pub fn build_abs_app(state: &AppState) -> Router {
    omni_audiobookshelf::build_abs_router(build_abs_state(state))
}

/// 使用已初始化的应用状态构造内置 Emby 协议路由。
///
/// 仅在显式启用独立 Emby 监听端口时由 [`serve`] 挂载；不启动任何后台任务。
/// 生产挂载必须通过 `into_make_service_with_connect_info::<SocketAddr>()` 提供
/// `ConnectInfo<SocketAddr>`（[`serve`] 已强制如此）；缺失时 Emby 登录限流会回退到
/// 固定匿名 IP 哨兵 `0.0.0.0`，用户名级限流仍然生效。
pub fn build_emby_app(state: &AppState) -> Router {
    omni_emby::build_emby_router(build_emby_state(state))
}

/// 等待共享的优雅停机信号；发送端被丢弃时同样视为停机。
async fn wait_shutdown(mut receiver: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *receiver.borrow() {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

/// 启动共享停机信号任务：收到 `SIGINT`/`SIGTERM` 后通知所有服务优雅停机。
///
/// 返回的 `JoinHandle` 必须由调用方包装进 [`AbortOnDrop`]（或在返回前 `abort()`），
/// 避免嵌入场景下留下孤儿信号任务。
fn spawn_shutdown_signal_task(
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    })
}

/// 信号任务 `JoinHandle` 的 RAII 守卫：被丢弃时自动 `abort()` 后台任务。
///
/// 即使 `serve`/`run_servers` future 在启动或运行途中被取消（调用方 drop、启动失败），
/// 守卫的 `Drop` 也会中止信号任务，不会留下等待 `SIGINT`/`SIGTERM` 的孤儿任务。
/// 正常返回路径调用 [`AbortOnDrop::abort_and_wait`] 中止并等待任务结束。
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl AbortOnDrop {
    /// 中止被守卫的任务并等待其结束（正常返回路径使用）。
    async fn abort_and_wait(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 双服务同时运行时，一方退出后等待兄弟服务优雅收尾的最长宽限期。
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// 初始化数据库并启动 HTTP 服务，支持 `SIGINT`/`SIGTERM` 优雅停机。
///
/// 仅当对应的 `*_enabled` 为真时额外绑定 Emby / Subsonic / Audiobookshelf 监听端口
/// 并挂载各自路由；禁用时不绑定端口、不构造路由、不启动任何额外任务。所有监听端口
/// 都在 `init_state` 之前绑定：任一绑定失败立即返回，不遗留任何后台服务。所有已启用
/// 监听共享同一个优雅停机协调器；任一服务异常退出时立即通知兄弟服务并在有界宽限期
/// 内等待收尾，超时后中止。
pub async fn serve(config: AppConfig) -> Result<(), ServerError> {
    let host = config.host.clone();
    let port = config.port;
    let emby_enabled = config.emby_enabled;
    let emby_bind = config.emby_bind.clone();
    let subsonic_enabled = config.subsonic_enabled;
    let subsonic_bind = config.subsonic_bind.clone();
    let abs_enabled = config.abs_enabled;
    let abs_bind = config.abs_bind.clone();
    // 先绑定全部监听端口（失败即返回，尚未初始化数据库/后台任务）。
    let listener = TcpListener::bind((host.as_str(), port)).await?;
    let local_addr = listener.local_addr()?;
    let emby_listener = if emby_enabled {
        Some(TcpListener::bind(&emby_bind).await?)
    } else {
        None
    };
    let subsonic_listener = if subsonic_enabled {
        Some(TcpListener::bind(&subsonic_bind).await?)
    } else {
        None
    };
    let abs_listener = if abs_enabled {
        Some(TcpListener::bind(&abs_bind).await?)
    } else {
        None
    };
    let state = init_state(config).await?;
    println!("omnipilot listening on http://{local_addr}");
    let _ = std::io::stdout().flush();
    for (label, listener) in [
        ("emby", emby_listener.as_ref()),
        ("subsonic", subsonic_listener.as_ref()),
        ("audiobookshelf", abs_listener.as_ref()),
    ] {
        if let Some(listener) = listener {
            let addr = listener.local_addr()?;
            println!("omnipilot {label} listening on http://{addr}");
            let _ = std::io::stdout().flush();
        }
    }

    let mut servers: Vec<(&'static str, TcpListener, Router)> =
        vec![("main", listener, build_app(state.clone()))];
    if let Some(listener) = emby_listener {
        servers.push(("emby", listener, build_emby_app(&state)));
    }
    if let Some(listener) = subsonic_listener {
        servers.push(("subsonic", listener, build_subsonic_app(&state)));
    }
    if let Some(listener) = abs_listener {
        servers.push(("audiobookshelf", listener, build_abs_app(&state)));
    }
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let signal_task = AbortOnDrop(spawn_shutdown_signal_task(shutdown_tx.clone()));
    let serving = async {
        let outcome = run_servers(servers, &shutdown_tx).await;
        // 没收到信号、服务自己退出时，也要触发限速还原。
        let _ = shutdown_tx.send(true);
        outcome
    };
    // 限速还原不等播放连接收尾：有人在播时连接多半不会自己断。
    let restoring = async {
        wait_shutdown(shutdown_rx).await;
        state.playback_throttle.shutdown().await;
    };
    let (outcome, ()) = tokio::join!(serving, restoring);
    signal_task.abort_and_wait().await;
    state.subscription_scheduler.shutdown().await;
    state.module_runtime.shutdown().await;
    state.watcher.shutdown().await;
    state.db.close().await;
    outcome
}

/// 运行主服务与可选协议服务，共享单一优雅停机协调器。
///
/// 仅主服务时等它自己收尾；多服务时任一服务先退出（正常或错误）或停机信号到达，都会
/// 立即通知全部兄弟服务并在 [`SHUTDOWN_GRACE`] 内等待收尾，超时后 `abort_all` 并等待
/// 任务结束。
type ProtocolServiceFuture = Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>;

async fn run_servers(
    servers: Vec<(&'static str, TcpListener, Router)>,
    shutdown_tx: &tokio::sync::watch::Sender<bool>,
) -> Result<(), ServerError> {
    if servers.len() <= 1 {
        let Some((_, listener, router)) = servers.into_iter().next() else {
            return Ok(());
        };
        return axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(wait_shutdown(shutdown_tx.subscribe()))
        .await
        .map_err(ServerError::from);
    }
    let mut services: Vec<(&'static str, ProtocolServiceFuture)> =
        Vec::with_capacity(servers.len());
    for (name, listener, router) in servers {
        let receiver = shutdown_tx.subscribe();
        services.push((
            name,
            Box::pin(async move {
                axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(wait_shutdown(receiver))
                .await
            }),
        ));
    }
    drive_services(services, shutdown_tx, SHUTDOWN_GRACE).await
}

/// 驱动多个已启动的服务 future，共享同一个 watch 停机信号。
///
/// 任一服务先退出（正常或错误）或外部停机信号（`SIGINT`/`SIGTERM`）到达，都会立即
/// 向全部兄弟发送停机通知，并在 `grace` 内等待收尾；超时后 `abort_all` 并等待所有
/// 任务结束，确保不泄漏后台任务。只有首个退出的服务错误会向上传播；停机信号先到
/// 达时宽限期内的服务结果不再影响返回值。
pub async fn drive_services<F>(
    services: Vec<(&'static str, F)>,
    shutdown_tx: &tokio::sync::watch::Sender<bool>,
    grace: std::time::Duration,
) -> Result<(), ServerError>
where
    F: Future<Output = std::io::Result<()>> + Send + 'static,
{
    let mut set = tokio::task::JoinSet::new();
    for (name, future) in services {
        set.spawn(async move { (name, future.await) });
    }
    let shutdown_rx = shutdown_tx.subscribe();
    let mut first_error: Option<ServerError> = None;

    // 等待首个触发事件：任一服务退出，或外部停机信号到达。不能无条件阻塞在
    // `join_next()` 上：信号到达后若兄弟监听被慢速流式客户端卡在优雅停机里，
    // 永远不会启动宽限期计时器，进程将无限挂住。
    let first_exit = tokio::select! {
        joined = set.join_next() => joined,
        () = wait_shutdown(shutdown_rx) => None,
    };
    if let Some(joined) = first_exit {
        match joined {
            Ok((name, result)) => {
                if let Err(error) = result {
                    tracing::warn!(server = name, "protocol server exited with error");
                    first_error = Some(ServerError::from(error));
                }
            }
            Err(join_error) => {
                tracing::warn!("protocol server task failed");
                first_error = Some(ServerError::Task(join_error));
            }
        }
    }
    // 通知兄弟服务优雅停机，并在有界宽限期内等待收尾。
    let _ = shutdown_tx.send(true);
    let drained =
        tokio::time::timeout(grace, async { while set.join_next().await.is_some() {} }).await;
    if drained.is_err() {
        tracing::warn!("sibling servers did not shut down within grace period; aborting");
        set.abort_all();
        while set.join_next().await.is_some() {}
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{AbortOnDrop, drive_services, spawn_shutdown_signal_task};

    type ServiceFuture = super::ProtocolServiceFuture;

    #[tokio::test]
    async fn abort_on_drop_guard_aborts_signal_task_on_drop() {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let guard = AbortOnDrop(spawn_shutdown_signal_task(shutdown_tx));
        let abort_handle = guard.0.abort_handle();
        assert!(!abort_handle.is_finished());
        drop(guard);
        let finished = tokio::time::timeout(Duration::from_secs(1), async {
            while !abort_handle.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            finished.is_ok(),
            "dropping the guard must abort the spawned signal task"
        );
        assert!(
            !*shutdown_rx.borrow(),
            "aborted signal task must not send a shutdown notification"
        );
    }

    #[tokio::test]
    async fn shutdown_signal_task_can_be_aborted_and_does_not_leak() {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let handle = spawn_shutdown_signal_task(shutdown_tx);
        assert!(!handle.is_finished());
        handle.abort();
        let result = handle.await;
        assert!(matches!(result, Err(error) if error.is_cancelled()));
        assert!(
            !*shutdown_rx.borrow(),
            "aborted signal task must not send a shutdown notification"
        );
    }

    #[tokio::test]
    async fn shutdown_coordinator_notifies_and_joins_siblings_on_normal_exit() {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let services: Vec<(&'static str, ServiceFuture)> = vec![
            ("exits", Box::pin(async { Ok(()) })),
            (
                "observes",
                Box::pin(async move {
                    let mut receiver = shutdown_rx;
                    let _ = receiver.changed().await;
                    Ok(())
                }),
            ),
        ];
        let outcome = drive_services(services, &shutdown_tx, Duration::from_millis(500)).await;
        assert!(outcome.is_ok(), "normal exit must not be reported as error");
        assert!(
            *shutdown_tx.borrow(),
            "sibling shutdown notification must be sent when one server exits"
        );
    }

    #[tokio::test]
    async fn shutdown_coordinator_propagates_error_and_aborts_stuck_siblings() {
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let services: Vec<(&'static str, ServiceFuture)> = vec![
            (
                "failing",
                Box::pin(async { Err(std::io::Error::other("listener failed")) }),
            ),
            (
                "stuck",
                Box::pin(std::future::pending::<std::io::Result<()>>()),
            ),
        ];
        let started = std::time::Instant::now();
        let outcome = drive_services(services, &shutdown_tx, Duration::from_millis(50)).await;
        assert!(
            outcome.is_err(),
            "listener error must be propagated to the caller"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stuck sibling must be aborted after the bounded grace period"
        );
        assert!(
            *shutdown_tx.borrow(),
            "siblings must receive the shutdown notification before abort"
        );
    }

    #[test]
    fn auth_backend_429_is_preserved_as_emby_rate_limited() {
        let mapped = super::map_auth_backend_error(crate::error::ApiError::rate_limited(
            "argon2 saturated",
            Some(7),
        ));
        assert!(
            matches!(mapped, omni_emby::EmbyError::RateLimited(7)),
            "Argon2 saturation must surface as RateLimited with Retry-After, not 500: {mapped:?}"
        );
        let without_header = super::map_auth_backend_error(crate::error::ApiError::rate_limited(
            "argon2 saturated",
            None,
        ));
        assert!(
            matches!(without_header, omni_emby::EmbyError::RateLimited(1)),
            "429 without Retry-After must still map to RateLimited"
        );
        let internal = super::map_auth_backend_error(crate::error::ApiError::internal("boom"));
        assert!(
            matches!(internal, omni_emby::EmbyError::Internal(_)),
            "non-429 backend errors remain internal errors"
        );
    }
}
