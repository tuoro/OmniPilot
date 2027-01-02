//! Phase 5 服务端端到端测试：媒体服务器、目录监控、转移、订阅 API 与权限边界。

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use common::{Auth, TestApp, spawn_router};
use omni_engine::SubscriptionScheduler;
use omni_server::build_app;
use serde_json::{Value, json};

const ALICE_PASSWORD: &str = "alice-pass-123";
const BOB_PASSWORD: &str = "{{SECRET_j7b4s2ce}}";
const QB_PASSWORD: &str = "{{SECRET_8n4pe5mg}}";
const EMBY_KEY: &str = "emby-secret-key-123";
const PLEX_KEY: &str = "{{SECRET_f7c2n4sa}}";

fn write_file(path: &std::path::Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent creates");
    }
    std::fs::write(path, content).expect("file writes");
}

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

// ---------------------------------------------------------------------------
// 媒体服务器 mock
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct EmbyMock {
    refresh_hits: Arc<AtomicUsize>,
}

async fn spawn_emby_mock() -> (SocketAddr, EmbyMock) {
    let mock = EmbyMock {
        refresh_hits: Arc::new(AtomicUsize::new(0)),
    };
    let router = Router::new()
        .route(
            "/System/Info",
            get(|| async { Json(json!({"ServerName": "Mock Emby", "Version": "4.8.0"})) }),
        )
        .route("/Library/Refresh", post(emby_refresh))
        .route("/Items", get(|| async { Json(json!({"Items": []})) }))
        .with_state(mock.clone());
    let addr = spawn_router(router).await;
    (addr, mock)
}

async fn emby_refresh(State(mock): State<EmbyMock>) -> StatusCode {
    mock.refresh_hits.fetch_add(1, Ordering::SeqCst);
    StatusCode::NO_CONTENT
}

#[derive(Clone)]
struct PlexMock {
    refresh_hits: Arc<AtomicUsize>,
}

async fn spawn_plex_mock() -> (SocketAddr, PlexMock) {
    let mock = PlexMock {
        refresh_hits: Arc::new(AtomicUsize::new(0)),
    };
    let router = Router::new()
        .route(
            "/identity",
            get(|| async {
                Json(json!({"MediaContainer": {"friendlyName": "Mock Plex", "version": "1.40.0"}}))
            }),
        )
        .route(
            "/",
            get(|| async {
                Json(json!({"MediaContainer": {"friendlyName": "Mock Plex", "version": "1.40.0"}}))
            }),
        )
        .route("/library/sections/all/refresh", get(plex_refresh))
        .with_state(mock.clone());
    let addr = spawn_router(router).await;
    (addr, mock)
}

async fn plex_refresh(State(mock): State<PlexMock>) -> StatusCode {
    mock.refresh_hits.fetch_add(1, Ordering::SeqCst);
    StatusCode::NO_CONTENT
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_servers_crud_permissions_redaction_and_connectivity() {
    let app = TestApp::new("p5-media").await;
    let (admin, _api_key) = app.bootstrap_admin("p5media").await;
    let _alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let (emby_addr, emby) = spawn_emby_mock().await;
    let (plex_addr, plex) = spawn_plex_mock().await;

    // 普通用户无权管理媒体服务器。
    let denied = app
        .request(
            Method::POST,
            "/api/v1/media-servers",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "name": "Alice Emby",
                "kind": "emby",
                "base_url": format!("http://{emby_addr}"),
                "api_key": "alice-key"
            })),
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.text());

    // 创建 Emby。
    let created = app
        .request(
            Method::POST,
            "/api/v1/media-servers",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Home Emby",
                "kind": "emby",
                "base_url": format!("http://{emby_addr}"),
                "api_key": EMBY_KEY,
                "timeout_secs": 5
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let body = created.json();
    let emby_id = body["id"].as_i64().expect("emby id");
    assert_eq!(body["name"], "Home Emby");
    assert_eq!(body["kind"], "emby");
    let serialized_key = body["api_key"].as_str().unwrap_or_default().to_owned();
    assert!(
        !serialized_key.contains(EMBY_KEY),
        "key leaked: {serialized_key}"
    );
    assert!(
        serialized_key.starts_with("[REDACTED]"),
        "unexpected masked key: {serialized_key}"
    );
    assert!(!created.text().contains(EMBY_KEY));

    // 非法 URL、未知字段、过长名称均被拒绝。
    let bad_url = app
        .request(
            Method::POST,
            "/api/v1/media-servers",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Bad Url",
                "kind": "emby",
                "base_url": "http://user:pass@127.0.0.1:1",
                "api_key": "x"
            })),
        )
        .await;
    assert_eq!(
        bad_url.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_url.text()
    );
    let unknown = app
        .request(
            Method::POST,
            "/api/v1/media-servers",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Unknown",
                "kind": "emby",
                "base_url": format!("http://{emby_addr}"),
                "unexpected": true
            })),
        )
        .await;
    assert_eq!(
        unknown.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        unknown.text()
    );

    // 超管列表包含完整脱敏记录；普通用户只看到活跃选项。
    let admin_list = app
        .request(
            Method::GET,
            "/api/v1/media-servers?page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(admin_list.status, StatusCode::OK, "{}", admin_list.text());
    assert_eq!(admin_list.json()["total"], 1);
    assert!(!admin_list.text().contains(EMBY_KEY));
    let alice_list = app
        .request(
            Method::GET,
            "/api/v1/media-servers?page=1&page_size=20",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(alice_list.status, StatusCode::OK, "{}", alice_list.text());
    let options = alice_list.json();
    assert_eq!(options["total"], 1);
    let option = &options["items"][0];
    assert_eq!(option["id"], emby_id);
    assert_eq!(option["name"], "Home Emby");
    assert_eq!(option["kind"], "emby");
    assert!(option.get("base_url").is_none());
    assert!(option.get("api_key").is_none());
    assert!(option.get("timeout_secs").is_none());
    let alice_get = app
        .request(
            Method::GET,
            &format!("/api/v1/media-servers/{emby_id}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        alice_get.status,
        StatusCode::FORBIDDEN,
        "{}",
        alice_get.text()
    );

    // 连接测试与刷新（Emby）。
    let tested = app
        .request(
            Method::POST,
            &format!("/api/v1/media-servers/{emby_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(tested.status, StatusCode::OK, "{}", tested.text());
    let tested = tested.json();
    assert_eq!(tested["ok"], true);
    assert_eq!(tested["kind"], "emby");
    assert_eq!(tested["server_name"], "Mock Emby");
    assert_eq!(tested["version"], "4.8.0");
    assert!(tested["elapsed_ms"].is_u64());
    let refreshed = app
        .request(
            Method::POST,
            &format!("/api/v1/media-servers/{emby_id}/refresh"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        refreshed.status,
        StatusCode::NO_CONTENT,
        "{}",
        refreshed.text()
    );
    assert_eq!(emby.refresh_hits.load(Ordering::SeqCst), 1);

    // PATCH：`[REDACTED]` 保留原密钥，null 清空，明文替换；Debug 不泄露密钥。
    let retained = app
        .request(
            Method::PATCH,
            &format!("/api/v1/media-servers/{emby_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "Home Emby Renamed", "api_key": "[REDACTED]"})),
        )
        .await;
    assert_eq!(retained.status, StatusCode::OK, "{}", retained.text());
    assert_eq!(retained.json()["name"], "Home Emby Renamed");
    assert!(!retained.text().contains(EMBY_KEY));
    let stored = app
        .state
        .media_servers
        .get_by_id(emby_id)
        .await
        .expect("read")
        .expect("exists");
    assert_eq!(stored.api_key.as_deref(), Some(EMBY_KEY));
    let debug = format!("{stored:?}");
    assert!(!debug.contains(EMBY_KEY), "debug leaked key: {debug}");

    let cleared = app
        .request(
            Method::PATCH,
            &format!("/api/v1/media-servers/{emby_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"api_key": null})),
        )
        .await;
    assert_eq!(cleared.status, StatusCode::OK, "{}", cleared.text());
    let stored = app
        .state
        .media_servers
        .get_by_id(emby_id)
        .await
        .expect("read")
        .expect("exists");
    assert!(stored.api_key.is_none());

    let replaced = app
        .request(
            Method::PATCH,
            &format!("/api/v1/media-servers/{emby_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"api_key": "replacement-key"})),
        )
        .await;
    assert_eq!(replaced.status, StatusCode::OK, "{}", replaced.text());
    let stored = app
        .state
        .media_servers
        .get_by_id(emby_id)
        .await
        .expect("read")
        .expect("exists");
    assert_eq!(stored.api_key.as_deref(), Some("replacement-key"));
    let retested = app
        .request(
            Method::POST,
            &format!("/api/v1/media-servers/{emby_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(retested.status, StatusCode::OK, "{}", retested.text());
    assert_eq!(retested.json()["ok"], true);

    // Plex：identity 与 refresh 端点。
    let plex_created = app
        .request(
            Method::POST,
            "/api/v1/media-servers",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Home Plex",
                "kind": "plex",
                "base_url": format!("http://{plex_addr}"),
                "api_key": PLEX_KEY,
                "timeout_secs": 5
            })),
        )
        .await;
    assert_eq!(
        plex_created.status,
        StatusCode::CREATED,
        "{}",
        plex_created.text()
    );
    let plex_id = plex_created.json()["id"].as_i64().expect("plex id");
    let plex_tested = app
        .request(
            Method::POST,
            &format!("/api/v1/media-servers/{plex_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(plex_tested.status, StatusCode::OK, "{}", plex_tested.text());
    let plex_tested = plex_tested.json();
    assert_eq!(plex_tested["ok"], true);
    assert_eq!(plex_tested["kind"], "plex");
    assert_eq!(plex_tested["server_name"], "Mock Plex");
    assert_eq!(plex_tested["version"], "1.40.0");
    let plex_refreshed = app
        .request(
            Method::POST,
            &format!("/api/v1/media-servers/{plex_id}/refresh"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        plex_refreshed.status,
        StatusCode::NO_CONTENT,
        "{}",
        plex_refreshed.text()
    );
    assert_eq!(plex.refresh_hits.load(Ordering::SeqCst), 1);

    // 离线服务器：test 返回 200 + ok=false（不泄露密钥），refresh 返回 502。
    let offline_created = app
        .request(
            Method::POST,
            "/api/v1/media-servers",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Offline Plex",
                "kind": "plex",
                "base_url": "http://127.0.0.1:1",
                "api_key": "offline-secret-key",
                "timeout_secs": 1
            })),
        )
        .await;
    assert_eq!(
        offline_created.status,
        StatusCode::CREATED,
        "{}",
        offline_created.text()
    );
    let offline_id = offline_created.json()["id"].as_i64().expect("offline id");
    let offline_test = app
        .request(
            Method::POST,
            &format!("/api/v1/media-servers/{offline_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        offline_test.status,
        StatusCode::OK,
        "{}",
        offline_test.text()
    );
    let offline_test = offline_test.json();
    assert_eq!(offline_test["ok"], false);
    assert!(offline_test["server_name"].is_null());
    assert!(
        !offline_test["message"]
            .as_str()
            .unwrap_or_default()
            .contains("offline-secret-key")
    );
    assert!(!offline_test.to_string().contains("offline-secret-key"));
    let offline_refresh = app
        .request(
            Method::POST,
            &format!("/api/v1/media-servers/{offline_id}/refresh"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        offline_refresh.status,
        StatusCode::BAD_GATEWAY,
        "{}",
        offline_refresh.text()
    );
    assert!(!offline_refresh.text().contains("offline-secret-key"));

    // 删除与 404。
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/media-servers/{offline_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    let gone = app
        .request(
            Method::GET,
            &format!("/api/v1/media-servers/{offline_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.text());
    let alice_delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/media-servers/{emby_id}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        alice_delete.status,
        StatusCode::FORBIDDEN,
        "{}",
        alice_delete.text()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchers_and_transfers_lifecycle_and_permissions() {
    let app = TestApp::new("p5-watch").await;
    let (admin, _api_key) = app.bootstrap_admin("p5watch").await;
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let root = app._dir.path.clone();
    let src = root.join("watch-src");
    let dst = root.join("watch-dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(&src.join("Scanned Movie (2020).mkv"), b"scanned bytes");

    // 普通用户无权访问监控目录。
    let denied_list = app
        .request(
            Method::GET,
            "/api/v1/watchers",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        denied_list.status,
        StatusCode::FORBIDDEN,
        "{}",
        denied_list.text()
    );
    let denied_create = app
        .request(
            Method::POST,
            "/api/v1/watchers",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "name": "Alice Watch",
                "source_dir": src.to_string_lossy(),
                "target_dir": dst.to_string_lossy()
            })),
        )
        .await;
    assert_eq!(
        denied_create.status,
        StatusCode::FORBIDDEN,
        "{}",
        denied_create.text()
    );

    // 校验：相对路径、未知模板变量、未知字段。
    let relative = app
        .request(
            Method::POST,
            "/api/v1/watchers",
            Auth::Bearer(&admin.access_token),
            Some(
                &json!({"name": "Rel", "source_dir": "relative/src", "target_dir": "relative/dst"}),
            ),
        )
        .await;
    assert_eq!(
        relative.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        relative.text()
    );
    let bad_template = app
        .request(
            Method::POST,
            "/api/v1/watchers",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "BadTpl",
                "source_dir": src.to_string_lossy(),
                "target_dir": dst.to_string_lossy(),
                "rename_template": "{title}/{bogus}{ext}"
            })),
        )
        .await;
    assert_eq!(
        bad_template.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_template.text()
    );
    let unknown = app
        .request(
            Method::POST,
            "/api/v1/watchers",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Unknown",
                "source_dir": src.to_string_lossy(),
                "target_dir": dst.to_string_lossy(),
                "unexpected": 1
            })),
        )
        .await;
    assert_eq!(
        unknown.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        unknown.text()
    );

    let overlap = app
        .request(
            Method::POST,
            "/api/v1/watchers",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Overlap",
                "source_dir": src.to_string_lossy(),
                "target_dir": src.join("out").to_string_lossy()
            })),
        )
        .await;
    assert_eq!(
        overlap.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        overlap.text()
    );

    // 先以停用状态创建，验证 scan 与手动转移；再启用验证实时监听。
    let created = app
        .request(
            Method::POST,
            "/api/v1/watchers",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Main Watch",
                "source_dir": src.to_string_lossy(),
                "target_dir": dst.to_string_lossy(),
                "transfer_mode": "copy",
                "overwrite_mode": "skip",
                "rename_template": "{title} ({year})/{title} ({year}){ext}",
                "scrape_nfo": false,
                "download_artwork": false,
                "auto_refresh_media_servers": false,
                "is_active": false
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let watch = created.json();
    let watch_id = watch["id"].as_i64().expect("watch id");
    assert_eq!(watch["transfer_mode"], "copy");
    assert_eq!(watch["is_active"], false);

    let got = app
        .request(
            Method::GET,
            &format!("/api/v1/watchers/{watch_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text());
    assert_eq!(got.json()["name"], "Main Watch");
    let alice_get = app
        .request(
            Method::GET,
            &format!("/api/v1/watchers/{watch_id}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        alice_get.status,
        StatusCode::FORBIDDEN,
        "{}",
        alice_get.text()
    );

    // scan：统计 + 实际转移。
    let scan = app
        .request(
            Method::POST,
            &format!("/api/v1/watchers/{watch_id}/scan"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(scan.status, StatusCode::OK, "{}", scan.text());
    let scan = scan.json();
    assert_eq!(scan["watch_directory_id"], watch_id);
    assert_eq!(scan["scanned"], 1);
    assert_eq!(scan["completed"], 1);
    assert_eq!(scan["skipped"], 0);
    assert_eq!(scan["failed"], 0);
    assert_eq!(scan["truncated"], false);
    let target = dst.join("Scanned Movie (2020)/Scanned Movie (2020).mkv");
    assert_eq!(
        std::fs::read(&target).expect("target readable"),
        b"scanned bytes"
    );
    let alice_scan = app
        .request(
            Method::POST,
            &format!("/api/v1/watchers/{watch_id}/scan"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        alice_scan.status,
        StatusCode::FORBIDDEN,
        "{}",
        alice_scan.text()
    );

    // 手动转移 + 记录可见性 + 回滚。
    write_file(&src.join("Manual Movie (2021).mkv"), b"manual bytes");
    let run = app
        .request(
            Method::POST,
            "/api/v1/transfers/run",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "watch_directory_id": watch_id,
                "source_path": "Manual Movie (2021).mkv"
            })),
        )
        .await;
    assert_eq!(run.status, StatusCode::OK, "{}", run.text());
    let record = run.json();
    let record_id = record["id"].as_i64().expect("record id");
    assert_eq!(record["status"], "completed", "{record}");
    assert_eq!(record["user_id"], admin.user["id"]);
    assert_eq!(record["nfo_written"], false);
    assert_eq!(record["artwork_written"], false);
    let manual_target = dst.join("Manual Movie (2021)/Manual Movie (2021).mkv");
    assert!(manual_target.exists());
    let alice_run = app
        .request(
            Method::POST,
            "/api/v1/transfers/run",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "watch_directory_id": watch_id,
                "source_path": "Manual Movie (2021).mkv"
            })),
        )
        .await;
    assert_eq!(
        alice_run.status,
        StatusCode::FORBIDDEN,
        "{}",
        alice_run.text()
    );
    let bad_source = app
        .request(
            Method::POST,
            "/api/v1/transfers/run",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "watch_directory_id": watch_id,
                "source_path": "../outside.mkv"
            })),
        )
        .await;
    assert_eq!(
        bad_source.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_source.text()
    );

    let admin_list = app
        .request(
            Method::GET,
            "/api/v1/transfers?page=1&page_size=20&status=completed",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(admin_list.status, StatusCode::OK, "{}", admin_list.text());
    assert_eq!(admin_list.json()["total"], 2);
    let alice_list = app
        .request(
            Method::GET,
            "/api/v1/transfers?page=1&page_size=20",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(alice_list.status, StatusCode::OK, "{}", alice_list.text());
    assert_eq!(alice_list.json()["total"], 0);
    let bad_status = app
        .request(
            Method::GET,
            "/api/v1/transfers?status=bogus",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        bad_status.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_status.text()
    );
    let alice_rollback = app
        .request(
            Method::POST,
            &format!("/api/v1/transfers/{record_id}/rollback"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        alice_rollback.status,
        StatusCode::FORBIDDEN,
        "{}",
        alice_rollback.text()
    );
    let rollback = app
        .request(
            Method::POST,
            &format!("/api/v1/transfers/{record_id}/rollback"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(rollback.status, StatusCode::OK, "{}", rollback.text());
    assert_eq!(rollback.json()["status"], "rolled_back");
    assert!(!manual_target.exists());
    assert!(src.join("Manual Movie (2021).mkv").exists());
    let double = app
        .request(
            Method::POST,
            &format!("/api/v1/transfers/{record_id}/rollback"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(double.status, StatusCode::CONFLICT, "{}", double.text());

    // 启用后实时监听新文件（去抖 2s，轮询等待）。
    let enabled = app
        .request(
            Method::PATCH,
            &format!("/api/v1/watchers/{watch_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"is_active": true, "name": "Main Watch Live"})),
        )
        .await;
    assert_eq!(enabled.status, StatusCode::OK, "{}", enabled.text());
    assert_eq!(enabled.json()["is_active"], true);
    assert_eq!(enabled.json()["name"], "Main Watch Live");
    let duplicate_source = app
        .request(
            Method::POST,
            "/api/v1/watchers",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Duplicate Source",
                "source_dir": src.to_string_lossy(),
                "target_dir": dst.to_string_lossy(),
                "is_active": true
            })),
        )
        .await;
    assert_eq!(
        duplicate_source.status,
        StatusCode::CONFLICT,
        "{}",
        duplicate_source.text()
    );
    // 等待 FSEvents 监听流稳定建立，避免新建文件与监听启动竞态。
    tokio::time::sleep(Duration::from_millis(800)).await;
    write_file(&src.join("Realtime Movie (2022).mkv"), b"realtime bytes");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut realtime = false;
    let mut last_statuses: Vec<String> = Vec::new();
    while Instant::now() < deadline {
        let response = app
            .request(
                Method::GET,
                "/api/v1/transfers?page=1&page_size=20",
                Auth::Bearer(&admin.access_token),
                None,
            )
            .await;
        let body = response.json();
        let total = body["total"].as_u64().unwrap_or(0);
        let items = body["items"].as_array().cloned().unwrap_or_default();
        last_statuses = items
            .iter()
            .filter_map(|item| item["status"].as_str().map(str::to_owned))
            .collect();
        let realtime_completed = items.iter().any(|item| {
            item["status"] == "completed"
                && item["target_path"]
                    .as_str()
                    .is_some_and(|path| path.contains("Realtime Movie (2022)"))
        });
        let no_pending = items.iter().all(|item| item["status"] != "pending");
        if total >= 3 && realtime_completed && no_pending {
            realtime = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        realtime,
        "enabled watcher did not complete realtime transfer; statuses: {last_statuses:?}"
    );
    assert!(
        dst.join("Realtime Movie (2022)/Realtime Movie (2022).mkv")
            .exists()
    );

    let list = app
        .request(
            Method::GET,
            "/api/v1/watchers?page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.text());
    assert_eq!(list.json()["total"], 1);
    let alice_delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/watchers/{watch_id}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        alice_delete.status,
        StatusCode::FORBIDDEN,
        "{}",
        alice_delete.text()
    );
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/watchers/{watch_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    let gone = app
        .request(
            Method::GET,
            &format!("/api/v1/watchers/{watch_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.text());
    let scan_gone = app
        .request(
            Method::POST,
            &format!("/api/v1/watchers/{watch_id}/scan"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        scan_gone.status,
        StatusCode::NOT_FOUND,
        "{}",
        scan_gone.text()
    );
    // 删除监控目录后转移记录保留（user_id 仍为管理员），但不再属于任何目录。
    let after_delete = app
        .request(
            Method::GET,
            "/api/v1/transfers?page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(after_delete.json()["total"], 3);
    let _ = alice_id;
}

// ---------------------------------------------------------------------------
// 订阅闭环 mock：RSS + qBittorrent + Emby
// ---------------------------------------------------------------------------

const HASH_E1_1080: &str = "1111111111111111111111111111111111111111";
const HASH_E1_720: &str = "2222222222222222222222222222222222222222";
const HASH_E2_1080: &str = "3333333333333333333333333333333333333333";

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn multipart_field(body: &[u8], name: &str) -> Option<Vec<u8>> {
    let needle = format!("name=\"{name}\"");
    let position = find_subslice(body, needle.as_bytes())?;
    let after = position + needle.len();
    let header_end = find_subslice(&body[after..], b"\r\n\r\n")? + after + 4;
    let rest = &body[header_end..];
    let end = find_subslice(rest, b"\r\n--")?;
    Some(rest[..end].to_vec())
}

fn form_map(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .into_owned()
        .collect::<HashMap<_, _>>()
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn spawn_feed() -> SocketAddr {
    let items = [
        (
            "Show Name S02E01 1080p WEB-DL",
            HASH_E1_1080,
            100_u64,
            2_000_000_000_u64,
        ),
        (
            "Show Name S02E01 720p WEB-DL",
            HASH_E1_720,
            200,
            1_000_000_000,
        ),
        (
            "Show Name S02E02 1080p WEB-DL",
            HASH_E2_1080,
            50,
            2_100_000_000,
        ),
    ];
    let mut body = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Mock</title><link>http://mock.local/</link><description>mock</description>",
    );
    for (title, hash, seeders, size) in items {
        let link = format!("magnet:?xt=urn:btih:{hash}&dn=Mock");
        body.push_str(&format!(
            "<item><title>{}</title><description>{}</description><link>http://mock.local/details/{}</link><guid>http://mock.local/details/{}</guid><enclosure url=\"{}\" length=\"{}\" type=\"application/x-bittorrent\"/><pubDate>2024-01-01 00:00:00</pubDate><seeders>{}</seeders><peers>1</peers><grabs>2</grabs></item>",
            xml_escape(title),
            xml_escape(title),
            hash,
            hash,
            xml_escape(&link),
            size,
            seeders
        ));
    }
    body.push_str("</channel></rss>");
    let router = Router::new().route(
        "/feed.xml",
        get(move || {
            let body = body.clone();
            async move {
                (
                    [("content-type", "application/rss+xml; charset=utf-8")],
                    body,
                )
            }
        }),
    );
    spawn_router(router).await
}

#[derive(Clone)]
struct QbMock {
    inner: Arc<Mutex<QbInner>>,
}

struct QbInner {
    sid: String,
    torrents: Vec<Value>,
    added: Vec<String>,
}

async fn spawn_qb_mock() -> (SocketAddr, QbMock) {
    let mock = QbMock {
        inner: Arc::new(Mutex::new(QbInner {
            sid: "sid".to_owned(),
            torrents: Vec::new(),
            added: Vec::new(),
        })),
    };
    let router = Router::new()
        .route("/api/v2/auth/login", post(qb_login))
        .route("/api/v2/app/version", get(qb_version))
        .route("/api/v2/torrents/add", post(qb_add))
        .route("/api/v2/torrents/info", get(qb_info))
        .with_state(mock.clone());
    let addr = spawn_router(router).await;
    (addr, mock)
}

async fn qb_login(State(mock): State<QbMock>, body: Bytes) -> Response {
    let form = form_map(&body);
    let inner = mock.inner.lock().expect("qb lock");
    let ok = form.get("username").map(String::as_str) == Some("admin")
        && form.get("password").map(String::as_str) == Some(QB_PASSWORD);
    if !ok {
        return (StatusCode::FORBIDDEN, "Fails.").into_response();
    }
    let cookie = format!("SID={}; HttpOnly; Path=/", inner.sid);
    let mut headers = HeaderMap::new();
    headers.insert(
        SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("valid cookie header"),
    );
    (StatusCode::OK, headers, "Ok.").into_response()
}

fn qb_authorized(mock: &QbMock, headers: &HeaderMap) -> bool {
    let inner = mock.inner.lock().expect("qb lock");
    headers
        .get(COOKIE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == format!("SID={}", inner.sid))
}

async fn qb_version(State(mock): State<QbMock>, headers: HeaderMap) -> Response {
    if !qb_authorized(&mock, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    (StatusCode::OK, "v4.6.0").into_response()
}

async fn qb_add(State(mock): State<QbMock>, headers: HeaderMap, body: Bytes) -> Response {
    if !qb_authorized(&mock, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let link = if content_type.starts_with("multipart/form-data") {
        multipart_field(&body, "urls")
            .map(|value| String::from_utf8_lossy(&value).into_owned())
            .unwrap_or_default()
    } else {
        form_map(&body).get("urls").cloned().unwrap_or_default()
    };
    let hash = omni_clients::parse_magnet_infohash(&link).unwrap_or_default();
    let mut inner = mock.inner.lock().expect("qb lock");
    inner.added.push(link);
    if !inner
        .torrents
        .iter()
        .any(|item| item["hash"].as_str() == Some(hash.as_str()))
    {
        inner.torrents.push(json!({
            "hash": hash,
            "name": "Show Name",
            "state": "downloading",
            "progress": 0.25,
            "dlspeed": 1000,
            "upspeed": 200,
            "eta": 60,
            "size": 2048,
            "total_size": 2048,
            "save_path": "/downloads",
            "category": "",
            "tags": "",
            "ratio": 0.5,
            "num_seeds": 2,
            "num_leechs": 3,
            "added_on": 1_700_000_000,
            "completion_on": 0,
            "dl_limit": -1,
            "up_limit": -1
        }));
    }
    (StatusCode::OK, "Ok.").into_response()
}

async fn qb_info(State(mock): State<QbMock>, headers: HeaderMap, uri: Uri) -> Response {
    if !qb_authorized(&mock, &headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let torrents = mock.inner.lock().expect("qb lock").torrents.clone();
    let hashes = uri.query().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "hashes")
            .map(|(_, value)| value.into_owned())
    });
    let torrents = match hashes {
        Some(raw) => {
            let wanted: Vec<String> = raw
                .split('|')
                .map(|hash| hash.trim().to_ascii_lowercase())
                .filter(|hash| !hash.is_empty())
                .collect();
            torrents
                .into_iter()
                .filter(|item| {
                    let item_hash = item["hash"].as_str().unwrap_or("").to_ascii_lowercase();
                    wanted.iter().any(|hash| hash == &item_hash)
                })
                .collect()
        }
        None => torrents,
    };
    (StatusCode::OK, Json(Value::Array(torrents))).into_response()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscriptions_http_isolation_and_end_to_end_check() {
    let mut app = TestApp::new("p5-subs").await;
    let (admin, _api_key) = app.bootstrap_admin("p5subs").await;
    let _alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let _bob_id = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bob = app.login("bob", BOB_PASSWORD).await;
    let feed_addr = spawn_feed().await;
    let (qb_addr, qb) = spawn_qb_mock().await;

    // 站点（RSS）与下载器。
    let site = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "TvSite",
                "domain": "tvsite.example",
                "url": format!("http://{feed_addr}/"),
                "rss": format!("http://{feed_addr}/feed.xml"),
                "timeout": 5,
                "is_active": true
            })),
        )
        .await;
    assert_eq!(site.status, StatusCode::CREATED, "{}", site.text());
    let site_id = site.json()["id"].as_i64().expect("site id");
    let downloader = app
        .request(
            Method::POST,
            "/api/v1/downloaders",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "qb",
                "kind": "qbittorrent",
                "base_url": format!("http://{qb_addr}"),
                "username": "admin",
                "password": QB_PASSWORD,
                "default_save_path": "/downloads",
                "is_default": true,
                "is_active": true,
                "timeout_secs": 5
            })),
        )
        .await;
    assert_eq!(
        downloader.status,
        StatusCode::CREATED,
        "{}",
        downloader.text()
    );
    let downloader_id = downloader.json()["id"].as_i64().expect("downloader id");

    // 校验。
    for bad in [
        json!({"title": "X", "media_type": "music", "media_source": "tmdb", "media_id": "1"}),
        json!({"title": "X", "media_type": "movie", "media_source": "tmdb", "media_id": "1", "status": "completed"}),
        json!({"title": "X", "media_type": "movie", "media_source": "tmdb", "media_id": "1", "check_interval_secs": 10}),
        json!({"title": "X", "media_type": "movie", "media_source": "tmdb", "media_id": "1", "site_ids": [0]}),
        json!({"title": "X", "media_type": "movie", "media_source": "tmdb", "media_id": "1", "unexpected": true}),
        json!({"title": "X", "media_type": "movie", "media_source": "unknown", "media_id": "1"}),
    ] {
        let response = app
            .request(
                Method::POST,
                "/api/v1/subscriptions",
                Auth::Bearer(&alice.access_token),
                Some(&bad),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{} -> {}",
            bad,
            response.text()
        );
    }

    // alice 创建 TV 订阅。
    let created = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "title": "Show Name",
                "media_type": "tv",
                "media_source": "tmdb",
                "media_id": "999",
                "year": 2024,
                "season": 2,
                "total_episodes": 2,
                "site_ids": [site_id],
                "downloader_id": downloader_id,
                "save_path": "/downloads",
                "check_interval_secs": 300
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let record = created.json();
    let sub_id = record["id"].as_i64().expect("sub id");
    assert_eq!(record["user_id"], alice.user["id"]);
    assert_eq!(record["status"], "active");
    assert_eq!(record["downloaded_episodes"], json!([]));

    // bob 看不到也改不了 alice 的订阅。
    let bob_get = app
        .request(
            Method::GET,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&bob.access_token),
            None,
        )
        .await;
    assert_eq!(bob_get.status, StatusCode::NOT_FOUND, "{}", bob_get.text());
    let bob_patch = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&bob.access_token),
            Some(&json!({"title": "Hijacked"})),
        )
        .await;
    assert_eq!(
        bob_patch.status,
        StatusCode::NOT_FOUND,
        "{}",
        bob_patch.text()
    );
    let bob_delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&bob.access_token),
            None,
        )
        .await;
    assert_eq!(
        bob_delete.status,
        StatusCode::NOT_FOUND,
        "{}",
        bob_delete.text()
    );
    let bob_check = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{sub_id}/check"),
            Auth::Bearer(&bob.access_token),
            None,
        )
        .await;
    assert_eq!(
        bob_check.status,
        StatusCode::NOT_FOUND,
        "{}",
        bob_check.text()
    );
    let bob_pause = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{sub_id}/pause"),
            Auth::Bearer(&bob.access_token),
            None,
        )
        .await;
    assert_eq!(
        bob_pause.status,
        StatusCode::NOT_FOUND,
        "{}",
        bob_pause.text()
    );

    // 列表可见性 + 过滤。
    let alice_list = app
        .request(
            Method::GET,
            "/api/v1/subscriptions?page=1&page_size=20",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(alice_list.status, StatusCode::OK, "{}", alice_list.text());
    assert_eq!(alice_list.json()["total"], 1);
    let bob_list = app
        .request(
            Method::GET,
            "/api/v1/subscriptions?page=1&page_size=20",
            Auth::Bearer(&bob.access_token),
            None,
        )
        .await;
    assert_eq!(bob_list.status, StatusCode::OK, "{}", bob_list.text());
    assert_eq!(bob_list.json()["total"], 0);
    let admin_list = app
        .request(
            Method::GET,
            "/api/v1/subscriptions?page=1&page_size=20&media_type=tv&status=active",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(admin_list.status, StatusCode::OK, "{}", admin_list.text());
    assert_eq!(admin_list.json()["total"], 1);
    let bad_query = app
        .request(
            Method::GET,
            "/api/v1/subscriptions?status=bogus",
            Auth::Bearer(&alice_token(&alice)),
            None,
        )
        .await;
    assert_eq!(
        bad_query.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_query.text()
    );

    // 第一次检查：推 E01 1080p。
    let first = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{sub_id}/check"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    let first = first.json();
    assert_eq!(first["checked"], true, "{first}");
    assert_eq!(first["submitted"], true, "{first}");
    assert_eq!(first["completed"], false, "{first}");
    assert_eq!(first["new_episodes"], json!([1]));
    assert_eq!(first["info_hash"], HASH_E1_1080);
    assert_eq!(first["subscription"]["downloaded_episodes"], json!([1]));
    assert_eq!(first["subscription"]["status"], "active");
    let qb_added = qb.inner.lock().expect("qb lock").added.clone();
    assert_eq!(qb_added.len(), 1);
    assert!(qb_added[0].contains(HASH_E1_1080));

    // 第二次检查：推 E02 并完成。
    let second = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{sub_id}/check"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    let second = second.json();
    assert_eq!(second["submitted"], true, "{second}");
    assert_eq!(second["completed"], true, "{second}");
    assert_eq!(second["new_episodes"], json!([2]));
    assert_eq!(second["info_hash"], HASH_E2_1080);
    assert_eq!(second["subscription"]["downloaded_episodes"], json!([1, 2]));
    assert_eq!(second["subscription"]["status"], "completed");
    assert_eq!(qb.inner.lock().expect("qb lock").added.len(), 2);

    // 第三次：已完成，不再提交。
    let third = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{sub_id}/check"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(third.status, StatusCode::OK, "{}", third.text());
    let third = third.json();
    assert_eq!(third["checked"], false, "{third}");
    assert_eq!(third["message"], "already_completed");
    assert_eq!(qb.inner.lock().expect("qb lock").added.len(), 2);
    let resume_completed = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{sub_id}/resume"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        resume_completed.status,
        StatusCode::CONFLICT,
        "{}",
        resume_completed.text()
    );
    let pause_completed = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{sub_id}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        pause_completed.status,
        StatusCode::CONFLICT,
        "{}",
        pause_completed.text()
    );
    let resume_after_paused_attempt = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{sub_id}/resume"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        resume_after_paused_attempt.status,
        StatusCode::CONFLICT,
        "{}",
        resume_after_paused_attempt.text()
    );

    // 第二个订阅：暂停/恢复/校验/删除。
    let movie = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "title": "No Such Movie",
                "media_type": "movie",
                "media_source": "tmdb",
                "media_id": "555",
                "site_ids": [site_id],
                "downloader_id": downloader_id
            })),
        )
        .await;
    assert_eq!(movie.status, StatusCode::CREATED, "{}", movie.text());
    let movie_id = movie.json()["id"].as_i64().expect("movie id");
    let paused = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{movie_id}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(paused.status, StatusCode::NO_CONTENT, "{}", paused.text());
    let paused_check = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{movie_id}/check"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        paused_check.status,
        StatusCode::CONFLICT,
        "{}",
        paused_check.text()
    );
    let resumed = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{movie_id}/resume"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(resumed.status, StatusCode::NO_CONTENT, "{}", resumed.text());
    let no_candidates = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{movie_id}/check"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        no_candidates.status,
        StatusCode::OK,
        "{}",
        no_candidates.text()
    );
    let no_candidates = no_candidates.json();
    assert_eq!(no_candidates["checked"], true, "{no_candidates}");
    assert_eq!(no_candidates["submitted"], false, "{no_candidates}");
    assert_eq!(no_candidates["message"], "no_candidates");
    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{movie_id}"),
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "title": "Renamed Movie",
                "year": null,
                "downloaded_episodes": [1, 1, 2],
                "quality_filter": null
            })),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    let patched = patched.json();
    assert_eq!(patched["title"], "Renamed Movie");
    assert!(patched["year"].is_null());
    assert_eq!(patched["downloaded_episodes"], json!([1, 2]));
    let bad_patch = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{movie_id}"),
            Auth::Bearer(&alice.access_token),
            Some(&json!({"downloaded_episodes": [0]})),
        )
        .await;
    assert_eq!(
        bad_patch.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_patch.text()
    );
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/subscriptions/{movie_id}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    let gone = app
        .request(
            Method::GET,
            &format!("/api/v1/subscriptions/{movie_id}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.text());
    // 超管可查看任意订阅。
    let admin_get = app
        .request(
            Method::GET,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(admin_get.status, StatusCode::OK, "{}", admin_get.text());
    assert!(
        !app.state.subscription_scheduler.is_shutdown(),
        "HTTP requests must not cancel the shared scheduler"
    );
    let after_request = app
        .request(
            Method::GET,
            "/api/v1/subscriptions?page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        after_request.status,
        StatusCode::OK,
        "{}",
        after_request.text()
    );
    assert!(
        !app.state.subscription_scheduler.is_shutdown(),
        "dropping cloned state after a request must not cancel the scheduler"
    );

    // 替换为 50ms 节拍调度器并重建路由：验证经过 Axum HTTP 请求（state clone 被丢弃）
    // 后调度器仍持续 tick 并实际检查到期订阅。
    app.state.subscription_scheduler.shutdown().await;
    let replacement = SubscriptionScheduler::new(
        app.state.subscription_service.clone(),
        Duration::from_millis(50),
        16,
        2,
    );
    replacement.start();
    app.state.subscription_scheduler = replacement;
    app.app = build_app(app.state.clone());
    let scheduled = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "title": "Show Name",
                "media_type": "tv",
                "media_source": "tmdb",
                "media_id": "999",
                "year": 2024,
                "season": 2,
                "total_episodes": 2,
                "site_ids": [site_id],
                "downloader_id": downloader_id,
                "save_path": "/downloads",
                "check_interval_secs": 300
            })),
        )
        .await;
    assert_eq!(
        scheduled.status,
        StatusCode::CREATED,
        "{}",
        scheduled.text()
    );
    let scheduled_id = scheduled.json()["id"].as_i64().expect("scheduled id");
    // 一次普通 HTTP 请求会克隆并丢弃 AppState（旧缺陷会在此取消共享 token）。
    let unrelated = app
        .request(
            Method::GET,
            "/api/v1/subscriptions?page=1&page_size=20",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(unrelated.status, StatusCode::OK, "{}", unrelated.text());
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ticked = false;
    while Instant::now() < deadline {
        let current = app
            .request(
                Method::GET,
                &format!("/api/v1/subscriptions/{scheduled_id}"),
                Auth::Bearer(&alice.access_token),
                None,
            )
            .await;
        let downloaded = current.json()["downloaded_episodes"].clone();
        if downloaded != json!([]) {
            ticked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(ticked, "scheduler stopped ticking after an HTTP request");
    assert!(!app.state.subscription_scheduler.is_shutdown());
}

fn alice_token(session: &common::Session) -> String {
    session.access_token.clone()
}

#[test]
fn blocking_pool_headroom_keeps_argon2_login_responsive() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(16)
        .build()
        .expect("runtime builds");
    runtime.block_on(async {
        let app = TestApp::new("p5-blocking").await;
        let _ = app.bootstrap_admin("blocking").await;
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let started = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        // 用 16 个阻塞任务完全占满 Tokio blocking 池。
        for _ in 0..16 {
            let release = Arc::clone(&release);
            let started = Arc::clone(&started);
            handles.push(tokio::task::spawn_blocking(move || {
                started.fetch_add(1, Ordering::SeqCst);
                let (lock, cvar) = &*release;
                let guard = lock.lock().expect("blocking lock");
                let _guard = cvar
                    .wait_while(guard, |released| !*released)
                    .expect("blocking wait");
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) < 16 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            started.load(Ordering::SeqCst),
            16,
            "all 16 Tokio blocking threads must be occupied"
        );
        let login_started = Instant::now();
        let login =
            tokio::time::timeout(Duration::from_secs(5), app.login("admin", "AdminPass123!")).await;
        assert!(
            login.is_ok(),
            "Argon2 login starved by occupied blocking pool"
        );
        assert!(
            login_started.elapsed() < Duration::from_secs(3),
            "Argon2 login took too long: {:?}",
            login_started.elapsed()
        );
        {
            let (lock, cvar) = &*release;
            let mut released = lock.lock().expect("blocking lock");
            *released = true;
            cvar.notify_all();
        }
        for handle in handles {
            let _ = handle.await;
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_tv_requires_season_in_api_and_mcp() {
    let app = TestApp::new("season-required").await;
    let (admin, _api_key) = app.bootstrap_admin("season").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "title": "Show Name",
                "media_type": "tv",
                "media_source": "tmdb",
                "media_id": "999"
            })),
        )
        .await;
    assert_eq!(
        created.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        created.text()
    );
    let body = created.json();
    assert_eq!(body["details"][0]["location"], json!(["body", "season"]));
    assert!(
        body["details"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("剧集订阅必须指定季号")),
        "{body}"
    );

    let admin_id = admin.user["id"].as_i64().expect("admin id");
    sqlx::query(
        "INSERT INTO subscriptions \
         (user_id, title, media_type, media_source, media_id, season, status, \
          check_interval_secs, next_check_at, created_at, updated_at) \
         VALUES (?, 'Legacy Show', 'tv', 'tmdb', 'legacy-999', NULL, 'paused', 3600, 1, 1, 1)",
    )
    .bind(admin_id)
    .execute(app.state.db.pool())
    .await
    .expect("legacy subscription");
    let legacy_id: i64 =
        sqlx::query_scalar("SELECT id FROM subscriptions WHERE media_id = 'legacy-999'")
            .fetch_one(app.state.db.pool())
            .await
            .expect("legacy id");
    let resumed = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{legacy_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"status": "active"})),
        )
        .await;
    assert_eq!(
        resumed.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        resumed.text()
    );
    let body = resumed.json();
    assert_eq!(body["details"][0]["location"], json!(["body", "season"]));
    assert!(
        body["details"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("剧集订阅必须指定季号")),
        "{body}"
    );

    let resumed_endpoint = app
        .request(
            Method::POST,
            &format!("/api/v1/subscriptions/{legacy_id}/resume"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        resumed_endpoint.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        resumed_endpoint.text()
    );
    let body = resumed_endpoint.json();
    assert_eq!(body["details"][0]["location"], json!(["body", "season"]));

    let key = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "season-check", "scopes": ["subscriptions:write"]})),
        )
        .await;
    assert_eq!(key.status, StatusCode::CREATED, "{}", key.text());
    let raw_key = key.json()["raw_key"].as_str().expect("raw key").to_owned();
    let mcp = app
        .request(
            Method::POST,
            "/api/v1/mcp",
            Auth::Bearer(&raw_key),
            Some(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "create_subscription",
                    "arguments": {
                        "title": "MCP Show",
                        "media_type": "tv",
                        "media_source": "tmdb",
                        "media_id": "1000"
                    }
                }
            })),
        )
        .await;
    assert_eq!(mcp.status, StatusCode::OK, "{}", mcp.text());
    let body = mcp.json();
    assert_eq!(body["error"]["code"], -32602, "{body}");
    let text = body["error"]["message"].as_str().expect("error text");
    assert!(text.contains("剧集订阅必须指定季号"), "{text}");
}

#[tokio::test]
async fn movie_patch_accepts_null_season_and_storage_validation_keeps_fields() {
    let app = TestApp::new("movie-season-null").await;
    let (admin, _api_key) = app.bootstrap_admin("movie-season").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "title": "Movie Name",
                "media_type": "movie",
                "media_source": "tmdb",
                "media_id": "777"
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let id = created.json()["id"].as_i64().expect("subscription id");

    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"season": null})),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    assert_eq!(patched.json()["season"], Value::Null);

    for (body, field, message) in [
        (json!({"season": 1}), "season", "电影订阅不能指定季号"),
        (
            json!({"total_episodes": 0}),
            "total_episodes",
            "总集数必须在 1 到 10000 之间",
        ),
        (
            json!({"total_episodes": 10001}),
            "total_episodes",
            "总集数必须在 1 到 10000 之间",
        ),
    ] {
        let response = app
            .request(
                Method::PATCH,
                &format!("/api/v1/subscriptions/{id}"),
                Auth::Bearer(&admin.access_token),
                Some(&body),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body} -> {}",
            response.text()
        );
        let json = response.json();
        assert_eq!(
            json["details"][0]["location"],
            json!(["body", field]),
            "{body}"
        );
        let text = json["details"][0]["message"]
            .as_str()
            .expect("detail message");
        assert!(text.contains(message), "{body}: {text}");
    }

    let tv = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "title": "Show Name",
                "media_type": "tv",
                "media_source": "tmdb",
                "media_id": "778",
                "season": 2
            })),
        )
        .await;
    assert_eq!(tv.status, StatusCode::CREATED, "{}", tv.text());
    let tv_id = tv.json()["id"].as_i64().expect("tv id");
    let bad_season = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{tv_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"season": 10_001})),
        )
        .await;
    assert_eq!(
        bad_season.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_season.text()
    );
    let json = bad_season.json();
    assert_eq!(
        json["details"][0]["location"],
        json!(["body", "season"]),
        "{json}"
    );
    assert!(
        json["details"][0]["message"]
            .as_str()
            .is_some_and(|text| text.contains("季号必须在 0 到 10000 之间")),
        "{json}"
    );
}
