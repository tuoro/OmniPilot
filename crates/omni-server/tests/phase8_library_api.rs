//! Phase 8A 媒体库管理 API（根目录 CRUD、扫描触发与条目标记槽位）集成测试。

mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::http::{Method, StatusCode};
use common::{Auth, TestApp};
use omni_storage::{LibraryItemFilter, LibraryItemType, Markers, NewLibraryItem};
use serde_json::json;

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-library-api-{}-{label}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self(path)
    }

    fn as_string(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 扫描锁是进程级按 root_id 共享的；每个测试独立数据库的首个根目录 id 都是 1，
/// 因此并行测试必须像 phase8_emby 一样串行化扫描请求，避免误触发 409。
static SCAN_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn library_roots_crud_normalizes_hosts_and_validates_paths() {
    let app = TestApp::new("phase8-root-crud").await;
    let (session, _api_key) = app.bootstrap_admin("phase8-root-crud").await;
    let token = session.access_token.as_str();
    let roots_path = "/api/v1/library/roots";
    let dir = TestDir::new("root");
    let canonical = std::fs::canonicalize(&dir.0).expect("canonical temp dir");
    let canonical = canonical.to_string_lossy().into_owned();

    let anonymous = app.request(Method::GET, roots_path, Auth::None, None).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

    let created = app
        .request(
            Method::POST,
            roots_path,
            Auth::Bearer(token),
            Some(&json!({
                "name": "  Movies  ",
                "kind": "movies",
                "path": dir.as_string(),
                "strm_enabled": true,
                "strm_allowed_hosts": ["NAS.local", " nas.local ", "Other.Example:8443"],
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let root = created.json();
    assert_eq!(root["name"], "Movies");
    assert_eq!(root["kind"], "movies");
    assert_eq!(root["path"], canonical.as_str());
    assert_eq!(root["strm_enabled"], true);
    assert_eq!(root["enabled"], true);
    assert_eq!(
        root["strm_allowed_hosts"],
        json!(["nas.local", "other.example:8443"])
    );
    let root_id = root["id"].as_i64().expect("root id");

    let duplicate = app
        .request(
            Method::POST,
            roots_path,
            Auth::Bearer(token),
            Some(&json!({
                "name": "Duplicate",
                "kind": "tvshows",
                "path": dir.as_string(),
            })),
        )
        .await;
    assert_eq!(duplicate.status, StatusCode::CONFLICT);
    assert_eq!(duplicate.json()["code"], "library_root_conflict");

    let patched = app
        .request(
            Method::PATCH,
            &format!("{roots_path}/{root_id}"),
            Auth::Bearer(token),
            Some(&json!({
                "name": "Films",
                "strm_enabled": false,
                "strm_allowed_hosts": ["Example.COM"],
            })),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    let patched = patched.json();
    assert_eq!(patched["name"], "Films");
    assert_eq!(patched["kind"], "movies");
    assert_eq!(patched["strm_enabled"], false);
    assert_eq!(patched["strm_allowed_hosts"], json!(["example.com"]));
    assert_eq!(patched["enabled"], true);

    let listed = app
        .request(Method::GET, roots_path, Auth::Bearer(token), None)
        .await;
    assert_eq!(listed.status, StatusCode::OK);
    let roots = listed.json();
    assert_eq!(roots.as_array().map(Vec::len), Some(1));
    assert_eq!(roots[0]["id"], root_id);

    for bad_path in [
        dir.0.join("does-not-exist").to_string_lossy().into_owned(),
        "relative/library".to_owned(),
        "\\\\server\\share".to_owned(),
        format!("{canonical}/../elsewhere"),
    ] {
        let response = app
            .request(
                Method::POST,
                roots_path,
                Auth::Bearer(token),
                Some(&json!({
                    "name": "Bad",
                    "kind": "movies",
                    "path": bad_path,
                })),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "path: {bad_path}"
        );
        let body = response.json();
        assert_eq!(body["code"], "validation_error");
        assert_eq!(
            body["details"][0]["location"],
            json!(["body", "path"]),
            "path: {bad_path}"
        );
    }

    let bad_kind = app
        .request(
            Method::POST,
            roots_path,
            Auth::Bearer(token),
            Some(&json!({
                "name": "Bad",
                "kind": "photos",
                "path": canonical.as_str(),
            })),
        )
        .await;
    assert_eq!(bad_kind.status, StatusCode::UNPROCESSABLE_ENTITY);

    let unknown_field = app
        .request(
            Method::POST,
            roots_path,
            Auth::Bearer(token),
            Some(&json!({
                "name": "Bad",
                "kind": "movies",
                "path": canonical.as_str(),
                "unknown": true,
            })),
        )
        .await;
    assert_eq!(unknown_field.status, StatusCode::UNPROCESSABLE_ENTITY);

    for bad_host in [
        "http://nas.local",
        "nas.local/path",
        "user@nas.local",
        "bad host",
    ] {
        let response = app
            .request(
                Method::POST,
                roots_path,
                Auth::Bearer(token),
                Some(&json!({
                    "name": "Bad",
                    "kind": "movies",
                    "path": canonical.as_str(),
                    "strm_allowed_hosts": [bad_host],
                })),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "host: {bad_host}"
        );
        assert_eq!(
            response.json()["details"][0]["location"],
            json!(["body", "strm_allowed_hosts"])
        );
    }

    let missing = app
        .request(
            Method::PATCH,
            &format!("{roots_path}/999999"),
            Auth::Bearer(token),
            Some(&json!({"name": "Nope"})),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);

    let normal = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(token),
            Some(&json!({
                "name": "library-viewer",
                "password": "viewer-pass-12345678",
            })),
        )
        .await;
    assert_eq!(normal.status, StatusCode::CREATED, "{}", normal.text());
    let viewer = app.login("library-viewer", "viewer-pass-12345678").await;
    let forbidden = app
        .request(
            Method::GET,
            roots_path,
            Auth::Bearer(&viewer.access_token),
            None,
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);

    let deleted = app
        .request(
            Method::DELETE,
            &format!("{roots_path}/{root_id}"),
            Auth::Bearer(token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let empty = app
        .request(Method::GET, roots_path, Auth::Bearer(token), None)
        .await;
    assert_eq!(empty.json(), json!([]));
    let again = app
        .request(
            Method::DELETE,
            &format!("{roots_path}/{root_id}"),
            Auth::Bearer(token),
            None,
        )
        .await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn library_markers_merge_clear_and_validate() {
    let app = TestApp::new("phase8-markers").await;
    let (session, _api_key) = app.bootstrap_admin("phase8-markers").await;
    let token = session.access_token.as_str();
    let dir = TestDir::new("markers");

    let created = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(token),
            Some(&json!({
                "name": "Movies",
                "kind": "movies",
                "path": dir.as_string(),
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let root_id = created.json()["id"].as_i64().expect("root id");

    let item = app
        .state
        .library
        .upsert_item(&NewLibraryItem::new(
            root_id,
            LibraryItemType::Movie,
            "Marker Movie",
            "/tmp/phase8-markers.mkv",
        ))
        .await
        .expect("item inserts");
    let item_id = item.id;
    let markers_path = format!("/api/v1/library/items/{item_id}/markers");

    let set = app
        .request(
            Method::PATCH,
            &markers_path,
            Auth::Bearer(token),
            Some(&json!({
                "intro_start_ms": 1000,
                "intro_end_ms": 2000,
                "credits_start_ms": 5000,
            })),
        )
        .await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.text());
    assert_eq!(
        set.json(),
        json!({
            "id": item_id,
            "markers": {
                "intro_start_ms": 1000,
                "intro_end_ms": 2000,
                "credits_start_ms": 5000,
            },
        })
    );

    let partial = app
        .request(
            Method::PATCH,
            &markers_path,
            Auth::Bearer(token),
            Some(&json!({"intro_start_ms": 1500})),
        )
        .await;
    assert_eq!(partial.status, StatusCode::OK);
    assert_eq!(
        partial.json()["markers"],
        json!({
            "intro_start_ms": 1500,
            "intro_end_ms": 2000,
            "credits_start_ms": 5000,
        })
    );

    let invalid = app
        .request(
            Method::PATCH,
            &markers_path,
            Auth::Bearer(token),
            Some(&json!({"intro_start_ms": 2500, "intro_end_ms": 2000})),
        )
        .await;
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
    let body = invalid.json();
    assert_eq!(body["code"], "validation_error");
    assert_eq!(
        body["details"][0]["location"],
        json!(["body", "intro_start_ms"])
    );

    let stored = app
        .state
        .library
        .get_item(item_id)
        .await
        .expect("db")
        .expect("item exists");
    assert_eq!(
        stored.markers,
        Markers {
            intro_start_ms: Some(1500),
            intro_end_ms: Some(2000),
            credits_start_ms: Some(5000),
        },
        "rejected marker patch must not persist"
    );

    let cleared = app
        .request(
            Method::PATCH,
            &markers_path,
            Auth::Bearer(token),
            Some(&json!({"credits_start_ms": null})),
        )
        .await;
    assert_eq!(cleared.status, StatusCode::OK);
    assert_eq!(
        cleared.json()["markers"],
        json!({"intro_start_ms": 1500, "intro_end_ms": 2000})
    );

    let unknown = app
        .request(
            Method::PATCH,
            &markers_path,
            Auth::Bearer(token),
            Some(&json!({"unknown_ms": 1})),
        )
        .await;
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);

    let missing = app
        .request(
            Method::PATCH,
            "/api/v1/library/items/999999/markers",
            Auth::Bearer(token),
            Some(&json!({"intro_start_ms": 1})),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);

    let anonymous = app
        .request(
            Method::PATCH,
            &markers_path,
            Auth::None,
            Some(&json!({"intro_start_ms": 1})),
        )
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

    let persisted = app
        .state
        .library
        .get_item(item_id)
        .await
        .expect("db")
        .expect("item exists");
    assert_eq!(
        persisted.markers,
        Markers {
            intro_start_ms: Some(1500),
            intro_end_ms: Some(2000),
            credits_start_ms: None,
        }
    );
}

#[tokio::test]
async fn library_scan_requires_existing_root() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let app = TestApp::new("phase8-scan").await;
    let (session, _api_key) = app.bootstrap_admin("phase8-scan").await;
    let token = session.access_token.as_str();

    let missing = app
        .request(
            Method::POST,
            "/api/v1/library/roots/999999/scan",
            Auth::Bearer(token),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);

    let dir = TestDir::new("scan");
    let created = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(token),
            Some(&json!({
                "name": "Empty",
                "kind": "movies",
                "path": dir.as_string(),
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let root_id = created.json()["id"].as_i64().expect("root id");

    let scanned = app
        .request(
            Method::POST,
            &format!("/api/v1/library/roots/{root_id}/scan"),
            Auth::Bearer(token),
            None,
        )
        .await;
    assert_eq!(scanned.status, StatusCode::OK, "{}", scanned.text());
    let stats = scanned.json();
    assert!(stats.get("root_id").is_some(), "stats: {stats}");
    assert_eq!(stats["truncated"], false, "stats: {stats}");
}

#[tokio::test]
async fn strm_whitelist_fail_closed_shared_parser_and_ipv6_port_normalization() {
    let app = TestApp::new("phase8-strm-hosts").await;
    let (session, _api_key) = app.bootstrap_admin("phase8-strm-hosts").await;
    let token = session.access_token.as_str();
    let roots_path = "/api/v1/library/roots";
    let dir = TestDir::new("strm-hosts");
    let path = dir.as_string();

    // 启用 .strm 且白名单为空（缺省或显式 []）必须 422。
    for payload in [
        json!({"name": "A", "kind": "movies", "path": path, "strm_enabled": true}),
        json!({"name": "B", "kind": "movies", "path": path, "strm_enabled": true, "strm_allowed_hosts": []}),
    ] {
        let response = app
            .request(
                Method::POST,
                roots_path,
                Auth::Bearer(token),
                Some(&payload),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            response.text()
        );
        let body = response.json();
        assert_eq!(body["code"], "validation_error");
        assert_eq!(
            body["details"][0]["location"],
            json!(["body", "strm_allowed_hosts"])
        );
    }

    // 未启用时允许空白名单。
    let created = app
        .request(
            Method::POST,
            roots_path,
            Auth::Bearer(token),
            Some(&json!({
                "name": "Disabled",
                "kind": "movies",
                "path": path,
                "strm_enabled": false,
                "strm_allowed_hosts": [],
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let root_id = created.json()["id"].as_i64().expect("root id");
    let root_path = format!("{roots_path}/{root_id}");

    // 从禁用切换到启用但未配置主机 => 422。
    let response = app
        .request(
            Method::PATCH,
            &root_path,
            Auth::Bearer(token),
            Some(&json!({"strm_enabled": true})),
        )
        .await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);

    // 显式 "*" 才允许启用。
    let enabled = app
        .request(
            Method::PATCH,
            &root_path,
            Auth::Bearer(token),
            Some(&json!({"strm_enabled": true, "strm_allowed_hosts": ["*"]})),
        )
        .await;
    assert_eq!(enabled.status, StatusCode::OK, "{}", enabled.text());
    assert_eq!(enabled.json()["strm_allowed_hosts"], json!(["*"]));

    // 已启用时清空白名单 => 422；同时禁用则允许清空。
    let cleared = app
        .request(
            Method::PATCH,
            &root_path,
            Auth::Bearer(token),
            Some(&json!({"strm_allowed_hosts": []})),
        )
        .await;
    assert_eq!(cleared.status, StatusCode::UNPROCESSABLE_ENTITY);
    let disabled = app
        .request(
            Method::PATCH,
            &root_path,
            Auth::Bearer(token),
            Some(&json!({"strm_enabled": false, "strm_allowed_hosts": []})),
        )
        .await;
    assert_eq!(disabled.status, StatusCode::OK, "{}", disabled.text());
    assert_eq!(disabled.json()["strm_allowed_hosts"], json!([]));

    // 与 strm.rs 共用解析器：域名/IPv4/IPv6/端口均归一化并去重。
    let normalized = app
        .request(
            Method::PATCH,
            &root_path,
            Auth::Bearer(token),
            Some(&json!({
                "strm_enabled": true,
                "strm_allowed_hosts": [
                    "NAS.LOCAL:8080",
                    "nas.local:8080",
                    "::1",
                    "[::1]",
                    "[::1]:8080",
                    "192.168.1.10:5244",
                    " * "
                ],
            })),
        )
        .await;
    assert_eq!(normalized.status, StatusCode::OK, "{}", normalized.text());
    assert_eq!(
        normalized.json()["strm_allowed_hosts"],
        json!([
            "nas.local:8080",
            "[::1]",
            "[::1]:8080",
            "192.168.1.10:5244",
            "*"
        ])
    );

    for bad in [
        "[::1",
        "nas.local:99999",
        "nas.local:abc",
        "nas.local:",
        "nas.local\\evil",
        "http://nas.local",
        "user@nas.local",
    ] {
        let response = app
            .request(
                Method::PATCH,
                &root_path,
                Auth::Bearer(token),
                Some(&json!({"strm_allowed_hosts": [bad]})),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "host {bad:?}: {}",
            response.text()
        );
    }
}

#[tokio::test]
async fn rescan_preserves_admin_markers_and_item_identity() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let app = TestApp::new("phase8-markers-rescan").await;
    let (session, _api_key) = app.bootstrap_admin("phase8-markers-rescan").await;
    let token = session.access_token.as_str();
    let dir = TestDir::new("markers-rescan");
    let media = dir.0.join("Movie (2020).mkv");
    std::fs::write(&media, b"first version").expect("media writes");
    let created = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(token),
            Some(&json!({
                "name": "Movies",
                "kind": "movies",
                "path": dir.as_string(),
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let root_id = created.json()["id"].as_i64().expect("root id");
    let scan_path = format!("/api/v1/library/roots/{root_id}/scan");
    let first = app
        .request(Method::POST, &scan_path, Auth::Bearer(token), None)
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert_eq!(first.json()["items_added"], 1);
    let filter = LibraryItemFilter {
        root_ids: Some(vec![root_id]),
        ..LibraryItemFilter::default()
    };
    let items = app.state.library.list_items(&filter).await.expect("list");
    assert_eq!(items.len(), 1);
    let item_id = items[0].id;

    let markers_path = format!("/api/v1/library/items/{item_id}/markers");
    let set = app
        .request(
            Method::PATCH,
            &markers_path,
            Auth::Bearer(token),
            Some(&json!({
                "intro_start_ms": 1000,
                "intro_end_ms": 2000,
                "credits_start_ms": 5000,
            })),
        )
        .await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.text());

    // 修改媒体文件，迫使重扫重新处理该条目。
    std::fs::write(&media, b"second version with a different length").expect("media updates");
    let second = app
        .request(Method::POST, &scan_path, Auth::Bearer(token), None)
        .await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    let stats = second.json();
    assert_eq!(
        stats["items_updated"], 1,
        "rescan must update the item: {stats}"
    );

    let after = app.state.library.list_items(&filter).await.expect("list");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, item_id, "rescan must keep the same item id");
    assert_eq!(
        after[0].markers,
        Markers {
            intro_start_ms: Some(1000),
            intro_end_ms: Some(2000),
            credits_start_ms: Some(5000),
        }
    );
    assert!(after[0].markers_locked);
}

#[tokio::test]
async fn patch_root_rejects_kind_or_path_change_when_items_exist() {
    let app = TestApp::new("phase8-root-guard").await;
    let (session, _api_key) = app.bootstrap_admin("phase8-root-guard").await;
    let token = session.access_token.as_str();
    let dir = TestDir::new("root-guard");
    let moved = TestDir::new("root-guard-moved");
    let created = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(token),
            Some(&json!({
                "name": "Movies",
                "kind": "movies",
                "path": dir.as_string(),
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let root_id = created.json()["id"].as_i64().expect("root id");
    app.state
        .library
        .upsert_item(&NewLibraryItem::new(
            root_id,
            LibraryItemType::Movie,
            "Indexed Movie",
            "/tmp/phase8-root-guard.mkv",
        ))
        .await
        .expect("item inserts");

    let root_path = format!("/api/v1/library/roots/{root_id}");
    let kind_change = app
        .request(
            Method::PATCH,
            &root_path,
            Auth::Bearer(token),
            Some(&json!({"kind": "tvshows"})),
        )
        .await;
    assert_eq!(
        kind_change.status,
        StatusCode::CONFLICT,
        "{}",
        kind_change.text()
    );
    assert_eq!(kind_change.json()["code"], "library_root_conflict");
    let path_change = app
        .request(
            Method::PATCH,
            &root_path,
            Auth::Bearer(token),
            Some(&json!({"path": moved.as_string()})),
        )
        .await;
    assert_eq!(
        path_change.status,
        StatusCode::CONFLICT,
        "{}",
        path_change.text()
    );
    assert_eq!(path_change.json()["code"], "library_root_conflict");
    let rename = app
        .request(
            Method::PATCH,
            &root_path,
            Auth::Bearer(token),
            Some(&json!({"name": "Renamed"})),
        )
        .await;
    assert_eq!(rename.status, StatusCode::OK, "{}", rename.text());
    assert_eq!(rename.json()["name"], "Renamed");
}

#[tokio::test]
async fn raw_strm_host_list_is_capped_before_normalization() {
    let app = TestApp::new("phase8-host-cap").await;
    let (session, _api_key) = app.bootstrap_admin("phase8-host-cap").await;
    let token = session.access_token.as_str();
    let dir = TestDir::new("host-cap");
    let hosts: Vec<&str> = vec!["nas.local"; 65];
    let response = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(token),
            Some(&json!({
                "name": "Too Many",
                "kind": "movies",
                "path": dir.as_string(),
                "strm_enabled": true,
                "strm_allowed_hosts": hosts,
            })),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        response.text()
    );
    let body = response.json();
    assert_eq!(body["code"], "validation_error");
    assert_eq!(
        body["details"][0]["location"],
        json!(["body", "strm_allowed_hosts"])
    );
}
