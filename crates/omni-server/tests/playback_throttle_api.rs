//! HTTP API 集成测试：播放智能限速四端点鉴权/契约与订阅 episode_offset 校验。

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

async fn mcp_create_subscription(
    app: &TestApp,
    raw_key: &str,
    arguments: Value,
) -> common::HttpResponse {
    app.request(
        Method::POST,
        "/api/v1/mcp",
        Auth::Bearer(raw_key),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "create_subscription", "arguments": arguments}
        })),
    )
    .await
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
        json!({"min_upload_floor_kib": 0}),
        json!({"total_upload_kib": -1}),
        json!({"downloader_ids": [999_999]}),
        json!({"enabled": true, "total_upload_kib": 1_000, "min_upload_floor_kib": 2_000}),
        json!({"enabled": false, "total_upload_kib": 1_000, "min_upload_floor_kib": 2_000}),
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
    // 不存在的下载器编号由存储事务拒绝，错误仍映射到 downloader_ids 字段并带编号。
    let response = app
        .request(
            Method::PATCH,
            "/api/v1/system/playback-throttle",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"downloader_ids": [999_999]})),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        response.text()
    );
    let body = response.json();
    assert_eq!(
        body["details"][0]["location"],
        json!(["body", "downloader_ids"]),
        "{body}"
    );
    let message = body["details"][0]["message"].as_str().expect("message");
    assert!(message.contains("999999"), "{message}");
    assert!(message.contains("不存在"), "{message}");
    // PATCH 合法更新与关闭。
    let response = app
        .request(
            Method::PATCH,
            "/api/v1/system/playback-throttle",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "enabled": true,
                "total_upload_kib": 5000,
                "wan_safety_factor": 1.5,
                "min_upload_floor_kib": 256,
                "lan_download_limit_kib": 0,
                "cooldown_secs": 30,
                "downloader_ids": [downloader_id]
            })),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let body = response.json();
    assert_eq!(body["config"]["enabled"], true);
    assert_eq!(body["config"]["total_upload_kib"], 5000);
    assert_eq!(body["config"]["downloader_ids"][0], downloader_id);
    assert_eq!(body["config"]["wan_safety_factor"], 1.5);
    assert_no_secret_leak(&response.text());
    let preflight = app
        .request(
            Method::POST,
            "/api/v1/system/playback-throttle/preflight",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"downloader_ids": [downloader_id, downloader_id]})),
        )
        .await;
    assert_eq!(preflight.status, StatusCode::OK, "{}", preflight.text());
    assert_eq!(
        preflight.json()["downloaders"].as_array().map(Vec::len),
        Some(1),
        "duplicate downloader_ids must be deduplicated"
    );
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
    // 空请求体 restore 允许并返回与 PATCH 相同的状态体。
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
    assert_eq_status_disabled(&body);
}

fn assert_eq_status_disabled(status: &Value) {
    assert_eq!(status["config"]["enabled"], false);
    assert!(status["downloaders"].is_array());
}

#[tokio::test]
async fn creating_downloader_clears_shared_rejected_marker() {
    let app = TestApp::new("prc-create-clears-rejected").await;
    let (admin, _api_key) = app.bootstrap_admin("prc-create").await;
    let first = app
        .state
        .downloaders
        .create(&NewDownloader {
            name: "first".to_owned(),
            kind: DownloaderKind::Qbittorrent,
            base_url: "http://127.0.0.1:9".to_owned(),
            username: Some("admin".to_owned()),
            password: Some("create-secret".to_owned()),
            default_save_path: None,
            default_category: None,
            default_tags: Vec::new(),
            path_mappings: Vec::new(),
            is_default: false,
            is_active: true,
            timeout_secs: 15,
        })
        .await
        .expect("first downloader");
    app.state
        .http
        .downloader_controls()
        .state(&first)
        .mark_credentials_rejected();
    let response = app
        .request(
            Method::POST,
            "/api/v1/downloaders",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "second",
                "kind": "qbittorrent",
                "base_url": "http://127.0.0.1:9",
                "username": "admin",
                "password": "create-secret"
            })),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    let second_id = response.json()["id"].as_i64().expect("second id");
    let second = app
        .state
        .downloaders
        .get_by_id(second_id)
        .await
        .expect("read")
        .expect("second exists");
    assert!(
        !app.state
            .http
            .downloader_controls()
            .state(&second)
            .credentials_rejected(),
        "creating a downloader must clear the shared rejected marker"
    );
}

#[tokio::test]
async fn throttle_changes_during_shutdown_return_service_unavailable() {
    let app = TestApp::new("prc-pt-stopping").await;
    let (admin, _api_key) = app.bootstrap_admin("prc-stopping").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/downloaders",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "stopping",
                "kind": "qbittorrent",
                "base_url": "http://127.0.0.1:9"
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let downloader = format!("/api/v1/downloaders/{}", created.json()["id"]);
    app.state.playback_throttle.shutdown().await;
    for (method, path, body) in [
        (
            Method::PATCH,
            "/api/v1/system/playback-throttle",
            Some(json!({"enabled": true})),
        ),
        (
            Method::PATCH,
            downloader.as_str(),
            Some(json!({"base_url": "http://127.0.0.1:10"})),
        ),
        (Method::DELETE, downloader.as_str(), None),
        (
            Method::POST,
            "/api/v1/system/playback-throttle/restore",
            Some(json!({})),
        ),
    ] {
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
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {path}: {}",
            response.text()
        );
        assert_eq!(response.json()["code"], "shutting_down");
    }
}

#[tokio::test]
async fn corrupt_throttle_config_returns_internal_error() {
    let mut app = TestApp::new("prc-corrupt-config").await;
    let (admin, _api_key) = app.bootstrap_admin("prc-corrupt").await;
    sqlx::query(
        "UPDATE playback_throttle_config SET downloader_ids_json = 'not-json' WHERE id = 1",
    )
    .execute(app.state.db.pool())
    .await
    .expect("corrupt config");
    app.state.playback_throttle = omni_engine::PlaybackThrottleService::new(
        omni_storage::PlaybackThrottleRepo::new(app.state.db.pool().clone()),
        app.state.downloaders.clone(),
        app.state.http.clone(),
        omni_core::PlaybackSessionTracker::new(),
    );
    app.app = omni_server::build_app(app.state.clone());
    let response = app
        .request(
            Method::GET,
            "/api/v1/system/playback-throttle",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        response.text()
    );
    let text = response.text();
    assert!(
        !text.contains("not-json"),
        "corrupt config must not leak into the response: {text}"
    );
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
        let body = response.json();
        assert_eq!(
            body["details"][0]["location"],
            json!(["body", "episode_offset"]),
            "create offset {offset}: {body}"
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

    let short_total = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "title": "Show",
                "media_type": "tv",
                "media_source": "tmdb",
                "media_id": "998",
                "season": 2,
                "episode_offset": 12,
                "total_episodes": 12
            })),
        )
        .await;
    assert_eq!(
        short_total.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        short_total.text()
    );
    let body = short_total.json();
    assert_eq!(
        body["details"][0]["location"],
        json!(["body", "total_episodes"]),
        "{body}"
    );
    assert!(
        body["details"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("偏移")),
        "{body}"
    );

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
        let body = response.json();
        assert_eq!(
            body["details"][0]["location"],
            json!(["body", "episode_offset"]),
            "patch offset {offset}: {body}"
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
    let short_total = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"total_episodes": 12})),
        )
        .await;
    assert_eq!(
        short_total.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        short_total.text()
    );
    let body = short_total.json();
    assert_eq!(
        body["details"][0]["location"],
        json!(["body", "total_episodes"]),
        "{body}"
    );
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

    let with_history = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"downloaded_episodes": [2]})),
        )
        .await;
    assert_eq!(
        with_history.status,
        StatusCode::OK,
        "{}",
        with_history.text()
    );
    let rejected = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"episode_offset": 11})),
        )
        .await;
    assert_eq!(
        rejected.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        rejected.text()
    );
    let body = rejected.json();
    assert_eq!(body["code"], "validation_error", "{body}");
    assert_eq!(
        body["details"][0]["location"],
        json!(["body", "downloaded_episodes"]),
        "{body}"
    );
    let message = body["details"][0]["message"].as_str().expect("message");
    assert!(
        message.contains("修改季、集数偏移、媒体类型、数据源或媒体 ID 时，请同时提交已下载集数"),
        "{message}"
    );
    assert!(message.contains("新的一季没下过就提交空列表"), "{message}");
    let accepted = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"episode_offset": 11, "downloaded_episodes": [1]})),
        )
        .await;
    assert_eq!(accepted.status, StatusCode::OK, "{}", accepted.text());
    assert_eq!(accepted.json()["episode_offset"], 11);
    assert_eq!(accepted.json()["downloaded_episodes"], json!([1]));

    let total_set = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"total_episodes": 20})),
        )
        .await;
    assert_eq!(total_set.status, StatusCode::OK, "{}", total_set.text());
    let both_missing = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"season": 3})),
        )
        .await;
    assert_eq!(
        both_missing.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        both_missing.text()
    );
    let body = both_missing.json();
    assert_eq!(
        body["details"][0]["location"],
        json!(["body", "downloaded_episodes"]),
        "{body}"
    );
    let message = body["details"][0]["message"].as_str().expect("message");
    assert!(message.contains("请同时提交已下载集数"), "{message}");
    assert!(message.contains("请同时提交总集数"), "{message}");
    assert!(
        !message.contains("total_episodes:"),
        "the second reason must not keep its field prefix: {message}"
    );

    let null_reset_response = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"episode_offset": null, "downloaded_episodes": [1]})),
        )
        .await;
    assert_eq!(
        null_reset_response.status,
        StatusCode::OK,
        "{}",
        null_reset_response.text()
    );
    assert_eq!(null_reset_response.json()["episode_offset"], 0);

    let huge: Vec<u32> = (1..=10_000).collect();
    let stored = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"downloaded_episodes": huge})),
        )
        .await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());
    assert_eq!(
        stored.json()["downloaded_episodes"]
            .as_array()
            .map(Vec::len),
        Some(10_000)
    );

    let key = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "offset-writer", "scopes": ["subscriptions:write"]})),
        )
        .await;
    assert_eq!(key.status, StatusCode::CREATED, "{}", key.text());
    let raw_key = key.json()["raw_key"].as_str().expect("raw key").to_owned();
    let mcp_created = mcp_create_subscription(
        &app,
        &raw_key,
        json!({
            "title": "MCP Show",
            "media_type": "tv",
            "media_source": "tmdb",
            "media_id": "1000",
            "season": 1,
            "episode_offset": -12
        }),
    )
    .await;
    assert_eq!(mcp_created.status, StatusCode::OK, "{}", mcp_created.text());
    let body = mcp_created.json();
    assert_eq!(body["result"]["isError"], false, "{body}");
    let payload: Value = serde_json::from_str(
        body["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text"),
    )
    .expect("record json");
    assert_eq!(payload["episode_offset"], -12);

    let duplicate = mcp_create_subscription(
        &app,
        &raw_key,
        json!({
            "title": "MCP Show",
            "media_type": "tv",
            "media_source": "tmdb",
            "media_id": "1000",
            "season": 1
        }),
    )
    .await;
    assert_eq!(duplicate.status, StatusCode::OK, "{}", duplicate.text());
    let duplicate_body = duplicate.json();
    assert_eq!(
        duplicate_body["result"]["isError"], true,
        "duplicate subscription must be an execution error: {duplicate_body}"
    );

    for offset in [2_001_i64, -2_001] {
        let response = mcp_create_subscription(
            &app,
            &raw_key,
            json!({
                "title": "MCP Bad",
                "media_type": "tv",
                "media_source": "tmdb",
                "media_id": "1001",
                "season": 1,
                "episode_offset": offset
            }),
        )
        .await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.text());
        let body = response.json();
        assert_eq!(body["error"]["code"], -32602, "offset {offset}: {body}");
    }

    for arguments in [
        json!({
            "title": "MCP Missing Season",
            "media_type": "tv",
            "media_source": "tmdb",
            "media_id": "1002"
        }),
        json!({
            "title": "MCP Short Total",
            "media_type": "tv",
            "media_source": "tmdb",
            "media_id": "1003",
            "season": 1,
            "episode_offset": 12,
            "total_episodes": 12
        }),
    ] {
        let response = mcp_create_subscription(&app, &raw_key, arguments).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.text());
        let body = response.json();
        assert_eq!(body["error"]["code"], -32602, "{body}");
        let message = body["error"]["message"]
            .as_str()
            .expect("error message must be a JSON string");
        assert!(
            !message.starts_with("storage error") && !message.contains("invalid data:"),
            "MCP message must not carry internal error prefixes, got: {message}"
        );
    }
    let missing_downloader = mcp_create_subscription(
        &app,
        &raw_key,
        json!({
            "title": "MCP Missing Downloader",
            "media_type": "tv",
            "media_source": "tmdb",
            "media_id": "1004",
            "season": 1,
            "downloader_id": 999_999
        }),
    )
    .await;
    assert_eq!(
        missing_downloader.status,
        StatusCode::OK,
        "{}",
        missing_downloader.text()
    );
    let body = missing_downloader.json();
    assert_eq!(body["error"]["code"], -32602, "{body}");
    assert_eq!(
        body["error"]["message"],
        json!("downloader_id: downloader does not exist"),
        "{body}"
    );
}

mod startup_recovery {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::header::SET_COOKIE;
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use omni_core::AppConfig;
    use omni_core::SpeedLimit;
    use omni_server::init_state;
    use omni_storage::{
        DownloaderKind, NewDownloader, PlaybackThrottleRepo, PlaybackThrottleState, ThrottleLedger,
    };
    use serde_json::Value;

    use super::common::{TempDir, spawn_router};

    #[derive(Clone)]
    struct Mock {
        requests: Arc<Mutex<Vec<String>>>,
        up_limit: Arc<Mutex<u64>>,
        dl_limit: Arc<Mutex<u64>>,
        fail_set_preferences: Arc<AtomicBool>,
    }

    impl Default for Mock {
        fn default() -> Self {
            Self {
                requests: Arc::new(Mutex::new(Vec::new())),
                up_limit: Arc::new(Mutex::new(307_200)),
                dl_limit: Arc::new(Mutex::new(1_024_000)),
                fail_set_preferences: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    async fn spawn_mock() -> (SocketAddr, Mock) {
        let mock = Mock::default();
        let router = Router::new()
            .route("/api/v2/auth/login", post(login))
            .route("/api/v2/transfer/info", get(transfer_info))
            .route("/api/v2/transfer/speedLimitsMode", get(speed_limits_mode))
            .route("/api/v2/app/preferences", get(preferences))
            .route("/api/v2/app/setPreferences", post(set_preferences))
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
        let up_limit = *mock.up_limit.lock().expect("mock lock");
        let dl_limit = *mock.dl_limit.lock().expect("mock lock");
        (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "up_info_speed": 0,
                "dl_info_speed": 0,
                "up_rate_limit": up_limit,
                "dl_rate_limit": dl_limit
            })),
        )
            .into_response()
    }

    async fn speed_limits_mode() -> Response {
        (StatusCode::OK, "0").into_response()
    }

    async fn preferences(State(mock): State<Mock>) -> Response {
        mock.requests
            .lock()
            .expect("mock lock")
            .push("GET /api/v2/app/preferences".to_owned());
        let up_limit = *mock.up_limit.lock().expect("mock lock");
        let dl_limit = *mock.dl_limit.lock().expect("mock lock");
        (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "limit_utp_rate": true,
                "limit_tcp_overhead": true,
                "up_limit": up_limit,
                "dl_limit": dl_limit,
                "alt_up_limit": 0,
                "alt_dl_limit": 0
            })),
        )
            .into_response()
    }

    fn set_preferences_json(request: &str) -> Option<Value> {
        let body = request.strip_prefix("POST /api/v2/app/setPreferences ")?;
        let raw = url::form_urlencoded::parse(body.as_bytes())
            .find_map(|(key, value)| (key == "json").then_some(value))?;
        serde_json::from_str(&raw).ok()
    }

    async fn set_preferences(State(mock): State<Mock>, body: Bytes) -> Response {
        let request = format!(
            "POST /api/v2/app/setPreferences {}",
            String::from_utf8_lossy(&body)
        );
        mock.requests
            .lock()
            .expect("mock lock")
            .push(request.clone());
        if mock.fail_set_preferences.load(Ordering::SeqCst) {
            return (StatusCode::INTERNAL_SERVER_ERROR, "fail").into_response();
        }
        if let Some(payload) = set_preferences_json(&request) {
            if let Some(value) = payload.get("up_limit").and_then(Value::as_u64) {
                *mock.up_limit.lock().expect("mock lock") = value;
            }
            if let Some(value) = payload.get("dl_limit").and_then(Value::as_u64) {
                *mock.dl_limit.lock().expect("mock lock") = value;
            }
        }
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

    async fn seed_stale_state(
        label: &str,
    ) -> (TempDir, AppConfig, i64, PlaybackThrottleRepo, Mock) {
        let dir = TempDir::new(label);
        let config = AppConfig {
            data_dir: dir.path.clone(),
            ..AppConfig::default()
        };
        let (addr, mock) = spawn_mock().await;
        mock.fail_set_preferences.store(true, Ordering::SeqCst);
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
        let mut ledger = PlaybackThrottleState::new(downloader.id);
        ledger.ledgers[0] = ThrottleLedger {
            baseline: Some(SpeedLimit {
                bytes: 512_000,
                enabled: true,
            }),
            written: vec![307_200],
        };
        repo.save_state(&ledger).await.expect("save state");
        drop(state);
        tokio::time::sleep(Duration::from_millis(100)).await;
        (dir, config, downloader.id, repo, mock)
    }

    #[tokio::test]
    async fn startup_recovers_stale_active_throttle_state() {
        let (_dir, config, downloader_id, _repo, mock) =
            seed_stale_state("prc-startup-recovery").await;
        mock.fail_set_preferences.store(false, Ordering::SeqCst);

        let recovered_state = init_state(config).await.expect("second init_state");
        let recovered_repo = PlaybackThrottleRepo::new(recovered_state.db.pool().clone());
        let deadline = Instant::now() + Duration::from_secs(8);
        while *mock.up_limit.lock().expect("mock lock") != 512_000 {
            assert!(
                Instant::now() < deadline,
                "background ticker must restore the residual limit"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        while recovered_repo
            .get_state(downloader_id)
            .await
            .expect("state")
            .is_some()
        {
            assert!(
                Instant::now() < deadline,
                "the next background check must confirm the restore"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let requests = mock.requests.lock().expect("mock lock").clone();
        assert!(
            requests.iter().any(|request| {
                set_preferences_json(request).is_some_and(|payload| {
                    payload.get("up_limit").and_then(Value::as_u64) == Some(512_000)
                        && payload.get("dl_limit").is_none()
                        && payload.get("alt_up_limit").is_none()
                        && payload.get("alt_dl_limit").is_none()
                })
            }),
            "startup must restore regular upload limit only: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.contains("transfer/setUploadLimit")
                    && !request.contains("transfer/setDownloadLimit")),
            "must never use mode-dependent transfer endpoints: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.contains("toggleSpeedLimitsMode")),
            "forbidden qB toggle endpoint must never be called"
        );
        assert!(
            recovered_repo
                .get_state(downloader_id)
                .await
                .expect("state")
                .is_none(),
            "recovered state row must be deleted after release"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serve_shutdown_restores_active_throttle_before_draining() {
        use std::process::Command;

        use omni_server::serve;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;
        use tokio::signal::unix::{SignalKind, signal};

        let (_dir, mut config, downloader_id, repo, mock) =
            seed_stale_state("prc-serve-shutdown").await;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("free port")
            .port();
        config.host = "127.0.0.1".to_owned();
        config.port = port;
        let attempts = || {
            let requests = mock.requests.lock().expect("mock lock");
            requests
                .iter()
                .filter(|request| set_preferences_json(request).is_some())
                .count()
        };
        let baseline_attempts = attempts();
        let steps = async {
            // 先占住信号：服务还没装好处理器时，信号会直接结束测试进程。
            let _term = signal(SignalKind::terminate()).expect("sigterm handler");
            let mut slow = loop {
                if let Ok(stream) = TcpStream::connect(("127.0.0.1", port)).await {
                    break stream;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            slow.write_all(
                b"POST /api/v1/auth/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100\r\nExpect: 100-continue\r\n\r\n",
            )
            .await
            .expect("slow request");
            // 收到 100 说明服务正在等正文，优雅停机会一直等这条连接。
            let mut interim = [0_u8; 12];
            slow.read_exact(&mut interim).await.expect("100 continue");
            assert_eq!(&interim, b"HTTP/1.1 100");
            while attempts() == baseline_attempts {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(*mock.up_limit.lock().expect("mock lock"), 307_200);
            mock.fail_set_preferences.store(false, Ordering::SeqCst);
            for _ in 0..2 {
                let status = Command::new("kill")
                    .args(["-TERM", &std::process::id().to_string()])
                    .status()
                    .expect("send SIGTERM");
                assert!(status.success());
            }
            // 后台检查失败后 5 秒才重试，2 秒内还原只能来自停机。
            let deadline = Instant::now() + Duration::from_secs(2);
            while *mock.up_limit.lock().expect("mock lock") != 512_000 {
                assert!(
                    Instant::now() < deadline,
                    "shutdown restore must not wait for the open connection"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            drop(slow);
        };
        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(serve(config), steps)
        })
        .await
        .expect("serve must stop after the connection closes");
        assert!(outcome.is_ok(), "{outcome:?}");
        let pending = repo
            .get_state(downloader_id)
            .await
            .expect("state")
            .expect("ledger kept until the next check");
        assert!(pending.ledgers[0].is_occupied());
    }
}
