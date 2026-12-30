//! OmniPilot HTTP 服务端（Route A：纯 REST + SSE）。
//!
//! 路由前缀默认 `/api/v1`，健康检查位于根路径 `/health/live` 与 `/health/ready`。
//! 成功响应直接返回资源体；创建返回 `201 Created`；删除与无响应体写操作返回
//! `204 No Content`；错误统一为 `{code,message,details?}` JSON（含 404/405 fallback）。

mod api;
mod auth;
mod error;
mod etag;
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
            &path("/library/items/{id}/markers"),
            patch(api::library::patch_markers),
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
                .map_err(|_| {
                    omni_emby::EmbyError::Internal("password verification failed".to_owned())
                })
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
            .map_err(|_| omni_emby::EmbyError::Internal("password verification failed".to_owned()))
        })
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
    .with_trusted_proxies(state.security.trusted_proxies.clone())
    .with_login_throttle(state.login_throttle.clone())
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
/// 返回的 `JoinHandle` 必须由调用方在 `serve` 返回前 `abort()`，避免嵌入场景下
/// 留下孤儿信号任务。
fn spawn_shutdown_signal_task(
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    })
}

/// 双服务同时运行时，一方退出后等待兄弟服务优雅收尾的最长宽限期。
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// 初始化数据库并启动 HTTP 服务，支持 `SIGINT`/`SIGTERM` 优雅停机。
///
/// 仅当 `config.emby_enabled` 为真时额外绑定 `config.emby_bind` 并挂载 Emby 路由；
/// 禁用时不绑定端口也不启动任何 Emby 任务（不额外 spawn 共享停机信号任务）。
/// 两个监听端口都在 `init_state` 之前绑定：任一绑定失败立即返回，不遗留任何后台服务。
pub async fn serve(config: AppConfig) -> Result<(), ServerError> {
    let host = config.host.clone();
    let port = config.port;
    let emby_enabled = config.emby_enabled;
    let emby_bind = config.emby_bind.clone();
    // 先绑定全部监听端口（失败即返回，尚未初始化数据库/后台任务）。
    let listener = TcpListener::bind((host.as_str(), port)).await?;
    let local_addr = listener.local_addr()?;
    let emby_listener = if emby_enabled {
        Some(TcpListener::bind(&emby_bind).await?)
    } else {
        None
    };
    let state = init_state(config).await?;
    println!("omnipilot listening on http://{local_addr}");
    let _ = std::io::stdout().flush();
    if let Some(listener) = &emby_listener {
        let addr = listener.local_addr()?;
        println!("omnipilot emby listening on http://{addr}");
        let _ = std::io::stdout().flush();
    }

    let app = build_app(state.clone());
    let main_service = app.into_make_service_with_connect_info::<SocketAddr>();
    let (main_result, emby_result) = match emby_listener {
        Some(emby_listener) => {
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let signal_tx = shutdown_tx.clone();
            let signal_task = spawn_shutdown_signal_task(signal_tx);
            let main_server = std::future::IntoFuture::into_future(
                axum::serve(listener, main_service)
                    .with_graceful_shutdown(wait_shutdown(shutdown_rx.clone())),
            );
            let emby_server = std::future::IntoFuture::into_future(
                axum::serve(
                    emby_listener,
                    build_emby_app(&state).into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(wait_shutdown(shutdown_rx)),
            );
            tokio::pin!(main_server, emby_server);
            // 任一服务先退出（含绑定后运行期错误）立即通知兄弟服务优雅停机，
            // 并在有界宽限期内等待其收尾，绝不在 `tokio::join!` 中无限挂起。
            let outcome = tokio::select! {
                result = &mut main_server => {
                    let _ = shutdown_tx.send(true);
                    let emby_result = tokio::time::timeout(SHUTDOWN_GRACE, emby_server)
                        .await
                        .unwrap_or_else(|_| {
                            tracing::warn!("emby server did not shut down within grace period");
                            Ok(())
                        });
                    (result, emby_result)
                }
                result = &mut emby_server => {
                    let _ = shutdown_tx.send(true);
                    let main_result = tokio::time::timeout(SHUTDOWN_GRACE, main_server)
                        .await
                        .unwrap_or_else(|_| {
                            tracing::warn!("main server did not shut down within grace period");
                            Ok(())
                        });
                    (main_result, result)
                }
            };
            // 服务结束（正常停机或嵌入方 drop）后中止共享信号任务，避免孤儿任务泄漏。
            signal_task.abort();
            let _ = signal_task.await;
            outcome
        }
        None => {
            // 未启用 Emby：不 spawn 共享停机任务，直接以信号 future 驱动优雅停机。
            let main_result = axum::serve(listener, main_service)
                .with_graceful_shutdown(shutdown_signal())
                .await;
            (main_result, Ok(()))
        }
    };
    state.subscription_scheduler.shutdown().await;
    state.module_runtime.shutdown().await;
    state.watcher.shutdown().await;
    state.db.close().await;
    if let Err(error) = main_result {
        return Err(ServerError::from(error));
    }
    emby_result.map_err(ServerError::from)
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
    use super::spawn_shutdown_signal_task;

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
}
