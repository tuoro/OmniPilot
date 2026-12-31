//! PR C HTTP API 集成测试：播放智能限速四端点鉴权/契约与订阅 episode_offset 校验。

mod common;

use axum::http::{Method, StatusCode};
use common::{Auth, TestApp};
use omni_storage::{DownloaderKind, NewDownloader};
use serde_json::{Value, json};

async fn create_user(app: &TestApp, admin_token: &str, name: &str, password: &str) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(admin_token),
            Some(&json!({"name": name, "password": password})),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("user id")
}

fn assert_no_secret_leak(body: &str) {
    for needle in [
        "sup3r-secret-downloader-password",
        "/private/downloader/path",
        "http://127.0.0.1",
        "admin-api-key",
    ] {
        assert!(!body.contains(needle), "response leaked {needle}: {body}");
    }
}

#[tokio::test]
async fn playback_throttle_endpoints_require_superuser_and_reject_unknown_fields() {
    let app = TestApp::new("prc-pt-api").await;
    let (admin, api_key) = app.bootstrap_admin("prc-pt").await;
    let bob_id = create_user(&app, &admin.access_token, "bob", "bob-password-123").await;
    assert!(bob_id > 0);
    let bob = app.login("bob", "bob-password-123").await;

    // 创建带敏感字段的下载器，确保状态/预检响应不泄露。
    let downloader = app
        .state
        .downloaders
        .create(&NewDownloader {
            name: "private-downloader".to_owned(),
            kind: DownloaderKind::Qbittorrent,
            base_url: "http://127.0.0.1:9/private/downloader/path".to_owned(),
            username: Some("admin".to_owned()),
            password: Some("sup3r-secret-downloader-password".to_owned()),
            default_save_path: Some("/downloads/private".to_owned()),
            default_category: None,
            default_tags: Vec::new(),
            path_mappings: Vec::new(),
            is_default: false,
            is_active: true,
            timeout_secs: 1,
        })
        .await
        .expect("downloader creates");
    let downloader_id = downloader.id;

    let cases: [(&str, &str, Option<Value>); 4] = [
        ("GET", "/api/v1/system/playback-throttle", None),
        (
            "PATCH",
            "/api/v1/system/playback-throttle",
            Some(json!({"enabled": false})),
        ),
        (
            "POST",
            "/api/v1/system/playback-throttle/preflight",
            Some(json!({})),
        ),
        (
            "POST",
            "/api/v1/system/playback-throttle/restore",
            Some(json!({})),
        ),
    ];

    for (method, path, body) in &cases {
        let method = Method::from_bytes(method.as_bytes()).expect("method");
        // 未登录 401。
        let response = app
            .request(method.clone(), path, Auth::None, body.as_ref())
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "{method} {path} unauth: {}",
            response.text()
        );
        // 普通用户 403。
        let response = app
            .request(
                method.clone(),
                path,
                Auth::Bearer(&bob.access_token),
                body.as_ref(),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::FORBIDDEN,
            "{method} {path} bob: {}",
            response.text()
        );
        // 资源 Cookie 401（绝不接受资源 Cookie）。
        let response = app
            .request(
                method.clone(),
                path,
                Auth::Cookie(&admin.cookie),
                body.as_ref(),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "{method} {path} resource cookie: {}",
            response.text()
        );
        // 超管 Bearer 成功且无凭据/路径泄露。
        let response = app
            .request(
                method.clone(),
                path,
                Auth::Bearer(&admin.access_token),
                body.as_ref(),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "{method} {path} admin: {}",
            response.text()
        );
        assert_no_secret_leak(&response.text());
    }

    // 超管 X-API-Key 也允许。
    let response = app
        .request(
            Method::GET,
            "/api/v1/system/playback-throttle",
            Auth::ApiKey(&api_key),
            None,
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());

    // PATCH 未知字段 422。
    let response = app
        .request(
            Method::PATCH,
            "/api/v1/system/playback-throttle",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"enabled": true, "unexpected": true})),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        response.text()
    );
    // 数值范围校验 422。
    for bad in [
        json!({"cooldown_secs": 4}),
        json!({"cooldown_secs": 601}),
        json!({"wan_safety_factor": 0.9}),
        json!({"wan_safety_factor": 3.1}),
        json!({"min_upload_floor_kbps": 0}),
        json!({"total_upload_kbps": -1}),
        json!({"downloader_ids": [999_999]}),
        json!({"enabled": true, "total_upload_kbps": 1_000, "min_upload_floor_kbps": 2_000}),
    ] {
        let response = app
            .request(
                Method::PATCH,
                "/api/v1/system/playback-throttle",
                Auth::Bearer(&admin.access_token),
                Some(&bad),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad} -> {}",
            response.text()
        );
    }
    // PATCH 合法更新与关闭。
    let response = app
        .request(
            Method::PATCH,
            "/api/v1/system/playback-throttle",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "enabled": true,
                "total_upload_kbps": 5000,
                "wan_safety_factor": 1.5,
                "min_upload_floor_kbps": 256,
                "lan_pause_downloading": false,
                "cooldown_secs": 30,
                "downloader_ids": [downloader_id]
            })),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let body = response.json();
    assert_eq!(body["config"]["enabled"], true);
    assert_eq!(body["config"]["total_upload_kbps"], 5000);
    assert_eq!(body["config"]["downloader_ids"][0], downloader_id);
    assert_eq!(body["config"]["wan_safety_factor"], 1.5);
    assert_no_secret_leak(&response.text());
    let response = app
        .request(
            Method::PATCH,
            "/api/v1/system/playback-throttle",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"enabled": false})),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(response.json()["config"]["enabled"], false);

    // preflight / restore 未知字段 422。
    for path in [
        "/api/v1/system/playback-throttle/preflight",
        "/api/v1/system/playback-throttle/restore",
    ] {
        let response = app
            .request(
                Method::POST,
                path,
                Auth::Bearer(&admin.access_token),
                Some(&json!({"unexpected": true})),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path}: {}",
            response.text()
        );
    }
    // 空请求体 restore 允许并返回恢复列表。
    let response = app
        .request(
            Method::POST,
            "/api/v1/system/playback-throttle/restore",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let body = response.json();
    assert!(body["restored_downloader_ids"].is_array());
    assert_eq_status_disabled(&body["status"]);
}

fn assert_eq_status_disabled(status: &Value) {
    assert_eq!(status["config"]["enabled"], false);
    assert!(status["downloaders"].is_array());
}

#[tokio::test]
async fn subscription_episode_offset_is_exposed_and_validated() {
    let app = TestApp::new("prc-offset-api").await;
    let (admin, _api_key) = app.bootstrap_admin("prc-offset").await;

    for offset in [2_001_i64, -2_001] {
        let response = app
            .request(
                Method::POST,
                "/api/v1/subscriptions",
                Auth::Bearer(&admin.access_token),
                Some(&json!({
                    "title": "Show",
                    "media_type": "tv",
                    "media_source": "tmdb",
                    "media_id": "999",
                    "season": 2,
                    "episode_offset": offset
                })),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "create offset {offset}: {}",
            response.text()
        );
    }
    let created = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "title": "Show",
                "media_type": "tv",
                "media_source": "tmdb",
                "media_id": "999",
                "season": 2,
                "episode_offset": -12
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let record = created.json();
    assert_eq!(record["episode_offset"], -12);
    let sub_id = record["id"].as_i64().expect("sub id");

    let listed = app
        .request(
            Method::GET,
            "/api/v1/subscriptions?page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.text());
    assert_eq!(listed.json()["items"][0]["episode_offset"], -12);

    for offset in [2_001_i64, -2_001] {
        let response = app
            .request(
                Method::PATCH,
                &format!("/api/v1/subscriptions/{sub_id}"),
                Auth::Bearer(&admin.access_token),
                Some(&json!({"episode_offset": offset})),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "patch offset {offset}: {}",
            response.text()
        );
    }
    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"episode_offset": 12})),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    assert_eq!(patched.json()["episode_offset"], 12);
    let fetched = app
        .request(
            Method::GET,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(fetched.status, StatusCode::OK, "{}", fetched.text());
    assert_eq!(fetched.json()["episode_offset"], 12);
}

mod startup_recovery {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::header::SET_COOKIE;
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use omni_core::AppConfig;
    use omni_server::init_state;
    use omni_storage::{
        DownloaderKind, NewDownloader, PlaybackThrottleRepo, ThrottleOriginalLimits,
    };

    use super::common::{TempDir, spawn_router};

    #[derive(Clone, Default)]
    struct Mock {
        requests: Arc<Mutex<Vec<String>>>,
    }

    async fn spawn_mock() -> (SocketAddr, Mock) {
        let mock = Mock::default();
        let router = Router::new()
            .route("/api/v2/auth/login", post(login))
            .route("/api/v2/transfer/info", get(transfer_info))
            .route("/api/v2/transfer/setUploadLimit", post(set_upload))
            .route("/api/v2/transfer/setDownloadLimit", post(set_download))
            .route("/api/v2/torrents/resume", post(resume))
            .route("/api/v2/torrents/start", post(resume))
            .fallback(fallback)
            .with_state(mock.clone());
        (spawn_router(router).await, mock)
    }

    async fn login() -> Response {
        let mut headers = HeaderMap::new();
        headers.insert(SET_COOKIE, HeaderValue::from_static("SID=mock; Path=/"));
        (StatusCode::OK, headers, "Ok.").into_response()
    }

    async fn transfer_info(State(mock): State<Mock>) -> Response {
        mock.requests
            .lock()
            .expect("mock lock")
            .push("GET /api/v2/transfer/info".to_owned());
        (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "up_info_speed": 0,
                "dl_info_speed": 0,
                "up_rate_limit": 300_000,
                "dl_rate_limit": 1_000_000
            })),
        )
            .into_response()
    }

    async fn set_upload(State(mock): State<Mock>, body: Bytes) -> Response {
        mock.requests.lock().expect("mock lock").push(format!(
            "POST /api/v2/transfer/setUploadLimit {}",
            String::from_utf8_lossy(&body)
        ));
        (StatusCode::OK, "").into_response()
    }

    async fn set_download(State(mock): State<Mock>, body: Bytes) -> Response {
        mock.requests.lock().expect("mock lock").push(format!(
            "POST /api/v2/transfer/setDownloadLimit {}",
            String::from_utf8_lossy(&body)
        ));
        (StatusCode::OK, "").into_response()
    }

    async fn resume(State(mock): State<Mock>, body: Bytes) -> Response {
        mock.requests.lock().expect("mock lock").push(format!(
            "POST /api/v2/torrents/resume {}",
            String::from_utf8_lossy(&body)
        ));
        (StatusCode::OK, "").into_response()
    }

    async fn fallback(
        State(mock): State<Mock>,
        method: axum::http::Method,
        uri: axum::http::Uri,
    ) -> Response {
        mock.requests
            .lock()
            .expect("mock lock")
            .push(format!("{method} {}", uri.path()));
        (StatusCode::NOT_FOUND, "").into_response()
    }

    #[tokio::test]
    async fn startup_recovers_stale_active_throttle_state() {
        let dir = TempDir::new("prc-startup-recovery");
        let config = AppConfig {
            data_dir: dir.path.clone(),
            ..AppConfig::default()
        };
        let (addr, mock) = spawn_mock().await;
        let state = init_state(config.clone()).await.expect("first init_state");
        let downloader = state
            .downloaders
            .create(&NewDownloader {
                name: "qb-recovery".to_owned(),
                kind: DownloaderKind::Qbittorrent,
                base_url: format!("http://{addr}"),
                username: Some("admin".to_owned()),
                password: Some("recovery-secret".to_owned()),
                default_save_path: None,
                default_category: None,
                default_tags: Vec::new(),
                path_mappings: Vec::new(),
                is_default: true,
                is_active: true,
                timeout_secs: 5,
            })
            .await
            .expect("downloader creates");
        let repo = PlaybackThrottleRepo::new(state.db.pool().clone());
        repo.begin_active(
            downloader.id,
            &ThrottleOriginalLimits {
                download_limit_bytes: 1_000_000,
                download_limit_enabled: true,
                upload_limit_bytes: 500_000,
                upload_limit_enabled: true,
            },
            100,
        )
        .await
        .expect("begin active");
        repo.update_applied(
            downloader.id,
            Some(300_000),
            &[
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
            ],
            200,
        )
        .await
        .expect("update applied");
        drop(state);

        let recovered_state = init_state(config).await.expect("second init_state");
        let requests = mock.requests.lock().expect("mock lock").clone();
        assert!(
            requests
                .iter()
                .any(|request| request == "POST /api/v2/transfer/setUploadLimit limit=500000"),
            "startup must restore original upload limit: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.contains("/api/v2/transfer/setDownloadLimit")),
            "startup must never write the unmodified download direction: {requests:?}"
        );
        assert!(
            requests.iter().any(|request| {
                request
                    == "POST /api/v2/torrents/resume hashes=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa%7Cbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    || request
                        == "POST /api/v2/torrents/resume hashes=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            }),
            "startup must resume only persisted paused hashes: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.contains("toggleSpeedLimitsMode")),
            "forbidden qB toggle endpoint must never be called"
        );
        let recovered = PlaybackThrottleRepo::new(recovered_state.db.pool().clone())
            .get_state(downloader.id)
            .await
            .expect("state")
            .expect("state row");
        assert!(!recovered.active);
        assert!(recovered.paused_hashes.is_empty());
    }
}
