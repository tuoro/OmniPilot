//! OmniPilot HTTP 服务端。
//!
//! 提供 Phase 1 最小核心 API：健康检查、首次初始化、登录令牌与资源 Cookie、
//! 鉴权 Extractor、用户管理和系统配置。路由前缀默认 `/api/v1`，健康检查位于根路径。

mod api;
mod auth;
mod error;
mod scraper_config;
mod state;
mod throttle;

pub use auth::{AuthUser, ResourceAuth, Superuser};
pub use error::ApiError;
pub use state::{
    AppState, SecurityConfig, ServerError, get_config_cached, init_state, invalidate_config_cache,
};

use std::io::Write as _;
use std::net::SocketAddr;

use axum::Router;
use axum::middleware;
use axum::routing::{MethodRouter, delete, get, post};
use mp_core::AppConfig;
use tokio::net::TcpListener;

/// 使用已初始化的应用状态构造 Axum 路由。
pub fn build_app(state: AppState) -> Router {
    let prefix = state.security.api_prefix.clone();
    let path = |suffix: &str| format!("{prefix}{suffix}");
    let user_collection: MethodRouter<AppState> = get(api::user::list_users)
        .post(api::user::create_user)
        .put(api::user::update_user);
    let site_collection: MethodRouter<AppState> = get(api::site::list_sites)
        .post(api::site::create_site)
        .put(api::site::update_site);
    let torrent_cache: MethodRouter<AppState> =
        get(api::torrent::list_torrent_cache).delete(api::torrent::clear_torrent_cache);
    let cookiecloud: MethodRouter<AppState> =
        get(api::site::sync_cookiecloud).post(api::site::sync_cookiecloud);

    let login_initialization = path("/login/initialization");
    let login_access_token = path("/login/access-token");
    let user_trailing_slash = path("/user/");
    let user_collection_path = path("/user");
    let user_current = path("/user/current");
    let user_by_id = path("/user/id/{user_id}");
    let system_global = path("/system/global");
    let system_setting = path("/system/setting/{key}");

    Router::new()
        .route("/health/live", get(api::health::live))
        .route("/health/ready", get(api::health::ready))
        .route(
            &login_initialization,
            get(api::login::get_initialization).post(api::login::post_initialization),
        )
        .route(&login_access_token, post(api::login::access_token))
        .route(&user_trailing_slash, user_collection.clone())
        .route(&user_collection_path, user_collection)
        .route(&user_current, get(api::user::current_user))
        .route(&user_by_id, delete(api::user::delete_user))
        .route(&system_global, get(api::system::global))
        .route(
            &system_setting,
            get(api::system::get_setting).post(api::system::set_setting),
        )
        .route(&path("/media/recognize"), get(api::media::recognize))
        .route(
            &path("/media/recognize_file"),
            get(api::media::recognize_file),
        )
        .route(&path("/media/search"), get(api::media::search))
        .route(&path("/media/{mediaid}"), get(api::media::detail))
        .route(&path("/tmdb/seasons/{tmdbid}"), get(api::tmdb::seasons))
        .route(
            &path("/tmdb/{tmdbid}/{season}"),
            get(api::tmdb::season_episodes),
        )
        .route(&path("/douban/{doubanid}"), get(api::douban::detail))
        .route(&path("/site/"), site_collection.clone())
        .route(&path("/site"), site_collection)
        .route(&path("/site/rss"), get(api::site::list_rss_sites))
        .route(&path("/site/statistic"), get(api::site::list_statistics))
        .route(
            &path("/site/statistic/{*site_url}"),
            get(api::site::get_statistic),
        )
        .route(
            &path("/site/domain/{site_url}"),
            get(api::site::get_site_by_domain),
        )
        .route(&path("/site/test/{site_id}"), get(api::site::test_site))
        .route(
            &path("/site/resource/{site_id}"),
            get(api::site::browse_site_resources),
        )
        .route(
            &path("/site/{site_id}"),
            get(api::site::get_site).delete(api::site::delete_site),
        )
        .route(
            &path("/site/priorities"),
            post(api::site::update_priorities),
        )
        .route(
            &path("/site/cookie/{site_id}/set"),
            post(api::site::set_site_cookie),
        )
        .route(&path("/site/cookiecloud"), cookiecloud)
        .route(&path("/search/title"), get(api::search::search_title))
        .route(
            &path("/search/title/stream"),
            get(api::search::stream_title),
        )
        .route(
            &path("/search/media/{media_id}"),
            get(api::search::search_media),
        )
        .route(
            &path("/search/media/{media_id}/stream"),
            get(api::search::stream_media),
        )
        .route(&path("/search/last"), get(api::search::last_results))
        .route(
            &path("/search/last/context"),
            get(api::search::last_context),
        )
        .route(&path("/torrent/cache"), torrent_cache)
        .route(
            &path("/torrent/cache/{domain}/{torrent_hash}"),
            delete(api::torrent::delete_torrent_cache_entry),
        )
        .route(
            &path("/torrent/cache/reidentify/{domain}/{torrent_hash}"),
            post(api::torrent::reidentify_torrent),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::refresh_resource_cookie,
        ))
        .with_state(state)
}

/// 初始化数据库并启动 HTTP 服务，支持 `SIGINT`/`SIGTERM` 优雅停机。
pub async fn serve(config: AppConfig) -> Result<(), ServerError> {
    let host = config.host.clone();
    let port = config.port;
    let state = init_state(config).await?;
    let listener = TcpListener::bind((host.as_str(), port)).await?;
    let local_addr = listener.local_addr()?;
    println!("omnipilot listening on http://{local_addr}");
    let _ = std::io::stdout().flush();

    let app = build_app(state.clone());
    let result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;
    state.db.close().await;
    result.map_err(ServerError::from)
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
            Err(error) => {
                eprintln!("failed to install SIGTERM handler: {error}");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
