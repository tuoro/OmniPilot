//! 托管外挂字幕 CRUD + 内置 Emby 实时合并/下载/删除集成测试。

#![allow(missing_docs)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::IntoResponse;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::{Auth, TestApp};
use omni_storage::{LibraryItemFilter, LibraryItemType};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const ADMIN_PW: &str = "AdminPass123!";

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// 扫描锁按 `root_id` 全局登记（进程内静态），各测试的根 ID 都从 1 开始；
/// 串行化本文件内会触发扫描的用例，避免跨测试互相返回 409 `library_scan_in_progress`。
static SCAN_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-subtitle-api-{}-{label}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent creates");
    }
    std::fs::write(path, bytes).expect("file writes");
}

async fn create_library_root(
    app: &TestApp,
    admin: &common::Session,
    name: &str,
    kind: &str,
    path: &Path,
) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": name,
                "kind": kind,
                "path": path.to_string_lossy(),
                "strm_enabled": false,
                "strm_allowed_hosts": []
            })),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("root id")
}

async fn create_user(app: &TestApp, admin: &common::Session, name: &str, password: &str) {
    let response = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": name, "password": password})),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
}

struct EmbyResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl EmbyResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("emby json body")
    }
}

async fn emby_send(router: &Router, method: Method, path: &str, token: &str) -> EmbyResponse {
    let mut builder = Request::builder().method(method).uri(path);
    if !token.is_empty() {
        builder = builder.header("x-emby-token", token);
    }
    let request = builder.body(Body::empty()).expect("request builds");
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("emby response")
        .into_response();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    EmbyResponse {
        status,
        headers,
        body,
    }
}

async fn emby_login(router: &Router, username: &str, password: &str) -> String {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/Users/AuthenticateByName")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"Username": username, "Pw": password}).to_string(),
        ))
        .expect("request builds");
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("emby login response")
        .into_response();
    assert_eq!(response.status(), StatusCode::OK, "emby login must succeed");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("login body");
    let value: Value = serde_json::from_slice(&body).expect("login json");
    value["AccessToken"]
        .as_str()
        .expect("access token")
        .to_owned()
}

#[tokio::test]
async fn managed_subtitles_upload_merge_download_delete_and_auth() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let app = TestApp::new("managed-subtitles").await;
    let (admin, _api_key) = app.bootstrap_admin("managed-subtitles").await;
    create_user(&app, &admin, "alice", "Passw0rd!123").await;
    let alice = app.login("alice", "Passw0rd!123").await;

    let dir = TestDir::new("movies");
    let movie = dir.path().join("Sub Movie (2020).mkv");
    write_file(&movie, b"video bytes");
    let root_id = create_library_root(&app, &admin, "Movies", "movies", dir.path()).await;
    let scan = app
        .request(
            Method::POST,
            &format!("/api/v1/library/roots/{root_id}/scan"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(scan.status, StatusCode::OK, "{}", scan.text());
    let items = app
        .state
        .library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_id]),
            ..LibraryItemFilter::default()
        })
        .await
        .expect("items");
    assert_eq!(items.len(), 1);
    let item_id = items[0].id;
    assert_eq!(items[0].item_type, LibraryItemType::Movie);

    // 鉴权：未登录 401、普通用户 403、资源 Cookie 401。
    let subtitles_path = format!("/api/v1/library/items/{item_id}/subtitles");
    let unauth = app
        .request(Method::GET, &subtitles_path, Auth::None, None)
        .await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);
    let forbidden = app
        .request(
            Method::GET,
            &subtitles_path,
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    let cookie = app
        .request(
            Method::GET,
            &subtitles_path,
            Auth::Cookie(&admin.cookie),
            None,
        )
        .await;
    assert_eq!(cookie.status, StatusCode::UNAUTHORIZED);
    let unauth_post = app
        .request(
            Method::POST,
            &subtitles_path,
            Auth::None,
            Some(&json!({"file_name": "a.srt", "content_base64": ""})),
        )
        .await;
    assert_eq!(unauth_post.status, StatusCode::UNAUTHORIZED);

    let initial = app
        .request(
            Method::GET,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(initial.status, StatusCode::OK);
    let initial_json = initial.json();
    assert_eq!(initial_json["managed"], json!([]));
    assert_eq!(initial_json["local"], json!([]));

    // 上传第一个 SRT（默认字幕）。
    let srt_content = b"1\n00:00:00,000 --> 00:00:01,000\nhello\n";
    let srt_b64 = STANDARD.encode(srt_content);
    let created = app
        .request(
            Method::POST,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "file_name": "hello.srt",
                "content_base64": srt_b64,
                "language": "en",
                "title": "English",
                "is_default": true
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created_text = created.text();
    assert!(
        !created_text.contains(dir.path().to_string_lossy().as_ref()),
        "subtitle API must not leak host paths: {created_text}"
    );
    let created_json: Value = serde_json::from_str(&created_text).expect("created json");
    let first_id = created_json["id"].as_i64().expect("first id");
    let first_stored = created_json["stored_name"]
        .as_str()
        .expect("stored name")
        .to_owned();
    assert_eq!(created_json["format"], "srt");
    assert_eq!(created_json["file_size"], srt_content.len() as i64);
    assert_eq!(created_json["is_default"], true);
    assert!(!first_stored.contains('/') && !first_stored.contains(".."));

    // 上传第二个 ASS 并设为默认 → 第一个默认标记被取消。
    let ass_content = b"[Script Info]\nTitle: Japanese\n";
    let second = app
        .request(
            Method::POST,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "file_name": "second.ass",
                "content_base64": STANDARD.encode(ass_content),
                "language": "ja",
                "title": "Japanese",
                "is_default": true,
                "is_forced": false
            })),
        )
        .await;
    assert_eq!(second.status, StatusCode::CREATED, "{}", second.text());
    let second_json = second.json();
    let second_id = second_json["id"].as_i64().expect("second id");
    assert_eq!(second_json["format"], "ass");

    let list = app
        .request(
            Method::GET,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    let managed = list["managed"].as_array().expect("managed list");
    assert_eq!(managed.len(), 2);
    let first_entry = managed
        .iter()
        .find(|entry| entry["id"] == first_id)
        .expect("first entry");
    assert_eq!(first_entry["is_default"], false);
    let second_entry = managed
        .iter()
        .find(|entry| entry["id"] == second_id)
        .expect("second entry");
    assert_eq!(second_entry["is_default"], true);

    // PATCH：修改语言/标题并重新设为默认。
    let patch = app
        .request(
            Method::PATCH,
            &format!("{subtitles_path}/{first_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "language": "ja",
                "title": "日本語",
                "is_default": true,
                "is_forced": true
            })),
        )
        .await;
    assert_eq!(patch.status, StatusCode::OK, "{}", patch.text());
    let patch_json = patch.json();
    assert_eq!(patch_json["language"], "ja");
    assert_eq!(patch_json["title"], "日本語");
    assert_eq!(patch_json["is_default"], true);
    assert_eq!(patch_json["is_forced"], true);
    let list = app
        .request(
            Method::GET,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    let managed = list["managed"].as_array().expect("managed list");
    assert_eq!(
        managed
            .iter()
            .find(|entry| entry["id"] == second_id)
            .expect("second")["is_default"],
        false
    );

    // PATCH 校验：language <= 32 字符、title <= 128 字符、均不得含控制字符；
    // 边界值允许，`null` 清空也允许。
    let patch_path = format!("{subtitles_path}/{second_id}");
    for (field, value) in [
        ("language", json!("a".repeat(33))),
        ("language", json!("en\n")),
        ("title", json!("b".repeat(129))),
        ("title", json!("bad\u{0007}title")),
    ] {
        let invalid = app
            .request(
                Method::PATCH,
                &patch_path,
                Auth::Bearer(&admin.access_token),
                Some(&json!({ (field): value })),
            )
            .await;
        assert_eq!(
            invalid.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "PATCH {field} should be rejected: {}",
            invalid.text()
        );
        assert!(
            invalid.json()["details"].to_string().contains(field),
            "PATCH {field} error must point at the field: {}",
            invalid.text()
        );
    }
    let boundary = app
        .request(
            Method::PATCH,
            &patch_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "language": "a".repeat(32),
                "title": "b".repeat(128)
            })),
        )
        .await;
    assert_eq!(boundary.status, StatusCode::OK, "{}", boundary.text());
    let boundary_json = boundary.json();
    assert_eq!(boundary_json["language"], "a".repeat(32));
    assert_eq!(boundary_json["title"], "b".repeat(128));
    let cleared = app
        .request(
            Method::PATCH,
            &patch_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"language": null, "title": null})),
        )
        .await;
    assert_eq!(cleared.status, StatusCode::OK, "{}", cleared.text());
    let cleared_json = cleared.json();
    assert_eq!(cleared_json["language"], Value::Null);
    assert_eq!(cleared_json["title"], Value::Null);

    // 校验错误：非法扩展名 / 路径穿越 / NUL / 超 8 MiB / 元数据字段。
    let bad_ext = app
        .request(
            Method::POST,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"file_name": "evil.exe", "content_base64": STANDARD.encode(b"x")})),
        )
        .await;
    assert_eq!(bad_ext.status, StatusCode::UNPROCESSABLE_ENTITY);
    let traversal = app
        .request(
            Method::POST,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"file_name": "../evil.srt", "content_base64": STANDARD.encode(b"x")})),
        )
        .await;
    assert_eq!(traversal.status, StatusCode::UNPROCESSABLE_ENTITY);
    let nul = app
        .request(
            Method::POST,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"file_name": "nul.srt", "content_base64": STANDARD.encode(b"a\0b")})),
        )
        .await;
    assert_eq!(nul.status, StatusCode::UNPROCESSABLE_ENTITY);

    // POST 元数据字段校验：language <= 32 字符、title <= 128 字符、均不得含控制字符。
    for (field, value) in [
        ("language", json!("a".repeat(33))),
        ("language", json!("en\n")),
        ("title", json!("b".repeat(129))),
        ("title", json!("bad\u{0007}title")),
    ] {
        let mut payload = serde_json::Map::new();
        payload.insert("file_name".to_owned(), json!("meta.srt"));
        payload.insert("content_base64".to_owned(), json!(STANDARD.encode(b"1\n")));
        payload.insert(field.to_owned(), value);
        let invalid = app
            .request(
                Method::POST,
                &subtitles_path,
                Auth::Bearer(&admin.access_token),
                Some(&Value::Object(payload)),
            )
            .await;
        assert_eq!(
            invalid.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "POST {field} should be rejected: {}",
            invalid.text()
        );
        assert!(
            invalid.json()["details"].to_string().contains(field),
            "POST {field} error must point at the field: {}",
            invalid.text()
        );
    }
    let list = app
        .request(
            Method::GET,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(
        list["managed"].as_array().expect("managed").len(),
        2,
        "rejected uploads must not create subtitle rows"
    );

    let too_big = vec![b'a'; 8 * 1024 * 1024 + 1];
    let big = app
        .request(
            Method::POST,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "file_name": "big.srt",
                "content_base64": STANDARD.encode(&too_big)
            })),
        )
        .await;
    assert_eq!(big.status, StatusCode::UNPROCESSABLE_ENTITY);

    // 超过 11 MiB 的请求体在读取 body 阶段被路由限制拒绝（413），
    // 而不是完整解析 JSON/Base64 之后才返回 422。
    let oversized_raw = vec![b'a'; 9 * 1024 * 1024];
    let oversized_body = serde_json::to_vec(&json!({
        "file_name": "oversized.srt",
        "content_base64": STANDARD.encode(&oversized_raw)
    }))
    .expect("oversized body serializes");
    assert!(
        oversized_body.len() > 11 * 1024 * 1024 && oversized_body.len() < 16 * 1024 * 1024,
        "test body must sit between the new 11 MiB limit and the old 16 MiB limit: {}",
        oversized_body.len()
    );
    let mut oversized_request = app.build_request(
        Method::POST,
        &subtitles_path,
        Auth::Bearer(&admin.access_token),
        None,
    );
    *oversized_request.body_mut() = Body::from(oversized_body);
    let oversized = app.execute(oversized_request).await;
    assert_eq!(
        oversized.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        oversized.text()
    );
    assert_eq!(oversized.json()["code"], "payload_too_large");

    // 同目录本地字幕（无需重扫）与托管字幕实时合并。
    let local_path = dir.path().join("Sub Movie (2020).en.srt");
    write_file(&local_path, b"1\n00:00:00,000 --> 00:00:02,000\nlocal\n");

    let emby_state = omni_server::build_emby_state(&app.state);
    let router = omni_emby::build_emby_router(emby_state);
    let token = emby_login(&router, "admin", ADMIN_PW).await;
    let info = emby_send(
        &router,
        Method::GET,
        &format!("/Items/{item_id}/PlaybackInfo"),
        &token,
    )
    .await;
    assert_eq!(info.status, StatusCode::OK);
    let info_json = info.json();
    let streams = info_json["MediaSources"][0]["MediaStreams"]
        .as_array()
        .expect("media streams");
    let subtitle_streams: Vec<&Value> = streams
        .iter()
        .filter(|stream| stream["Type"] == "Subtitle")
        .collect();
    let managed_streams: Vec<&Value> = subtitle_streams
        .iter()
        .copied()
        .filter(|stream| stream["Index"].as_i64().unwrap_or_default() >= 1_000_000)
        .collect();
    let local_streams: Vec<&Value> = subtitle_streams
        .iter()
        .copied()
        .filter(|stream| {
            let index = stream["Index"].as_i64().unwrap_or_default();
            index < 1_000_000
        })
        .collect();
    assert_eq!(
        managed_streams.len(),
        2,
        "two managed subtitles merged live"
    );
    assert_eq!(local_streams.len(), 1, "one local subtitle merged live");
    assert_eq!(local_streams[0]["IsExternal"], true);
    assert!(
        local_streams[0]["Path"]
            .as_str()
            .is_some_and(|path| path.starts_with("/library/")),
        "local subtitle path must be virtualized"
    );
    let mut indexes: Vec<i64> = subtitle_streams
        .iter()
        .filter_map(|stream| stream["Index"].as_i64())
        .collect();
    indexes.sort_unstable();
    indexes.dedup();
    assert_eq!(
        indexes.len(),
        subtitle_streams.len(),
        "indexes must be unique"
    );
    let default_index = info_json["MediaSources"][0]["DefaultSubtitleStreamIndex"]
        .as_i64()
        .expect("default subtitle index");
    let default_stream = managed_streams
        .iter()
        .find(|stream| stream["Index"].as_i64() == Some(default_index))
        .expect("default is first managed subtitle");
    assert_eq!(default_stream["Language"], "ja");
    assert_eq!(default_stream["DisplayTitle"], "日本語");
    assert_eq!(default_stream["IsForced"], true);

    // 下载托管字幕：使用 PlaybackInfo 返回的索引，立即可用。
    let download = emby_send(
        &router,
        Method::GET,
        &format!("/Videos/{item_id}/{item_id}/Subtitles/{default_index}/stream.srt"),
        &token,
    )
    .await;
    assert_eq!(download.status, StatusCode::OK);
    assert_eq!(download.body.as_ref(), srt_content);
    assert_eq!(
        download
            .headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/x-subrip")
    );

    // 删除托管字幕：DB 记录与物理文件同时清除，Emby 立刻 404。
    let delete = app
        .request(
            Method::DELETE,
            &format!("{subtitles_path}/{first_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT, "{}", delete.text());
    let physical = app
        .state
        .managed_media_dir
        .join("subtitles")
        .join(item_id.to_string())
        .join(&first_stored);
    assert!(!physical.exists(), "physical subtitle file must be removed");
    let after_delete = emby_send(
        &router,
        Method::GET,
        &format!("/Videos/{item_id}/{item_id}/Subtitles/{default_index}/stream.srt"),
        &token,
    )
    .await;
    assert_eq!(after_delete.status, StatusCode::NOT_FOUND);
    let list = app
        .request(
            Method::GET,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(list["managed"].as_array().expect("managed").len(), 1);

    let info = emby_send(
        &router,
        Method::GET,
        &format!("/Items/{item_id}/PlaybackInfo"),
        &token,
    )
    .await;
    let info_json = info.json();
    let streams = info_json["MediaSources"][0]["MediaStreams"]
        .as_array()
        .expect("media streams");
    let managed_count = streams
        .iter()
        .filter(|stream| {
            stream["Type"] == "Subtitle"
                && stream["Index"].as_i64().unwrap_or_default() >= 1_000_000
        })
        .count();
    assert_eq!(managed_count, 1);
    let local_count = streams
        .iter()
        .filter(|stream| {
            stream["Type"] == "Subtitle" && stream["Index"].as_i64().unwrap_or_default() < 1_000_000
        })
        .count();
    assert_eq!(local_count, 1);
}

#[tokio::test]
async fn delete_subtitle_removes_db_row_before_best_effort_file_cleanup() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let app = TestApp::new("subtitle-delete-order").await;
    let (admin, _api_key) = app.bootstrap_admin("subtitle-delete-order").await;

    let dir = TestDir::new("subtitle-delete-order");
    let movie = dir.path().join("Delete Order (2020).mkv");
    write_file(&movie, b"video bytes");
    let root_id = create_library_root(&app, &admin, "Movies", "movies", dir.path()).await;
    let scan = app
        .request(
            Method::POST,
            &format!("/api/v1/library/roots/{root_id}/scan"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(scan.status, StatusCode::OK, "{}", scan.text());
    let items = app
        .state
        .library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_id]),
            ..LibraryItemFilter::default()
        })
        .await
        .expect("items");
    assert_eq!(items.len(), 1);
    let item_id = items[0].id;

    let subtitles_path = format!("/api/v1/library/items/{item_id}/subtitles");
    let created = app
        .request(
            Method::POST,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "file_name": "order.srt",
                "content_base64": STANDARD.encode(b"1\n00:00:00,000 --> 00:00:01,000\norder\n")
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created_json = created.json();
    let sub_id = created_json["id"].as_i64().expect("subtitle id");
    let stored_name = created_json["stored_name"]
        .as_str()
        .expect("stored name")
        .to_owned();
    let physical = app
        .state
        .managed_media_dir
        .join("subtitles")
        .join(item_id.to_string())
        .join(&stored_name);
    assert!(physical.is_file());

    // 让物理删除必然失败：把目标文件替换成同名目录。
    std::fs::remove_file(&physical).expect("physical file removes");
    std::fs::create_dir_all(&physical).expect("blocking directory creates");

    let delete = app
        .request(
            Method::DELETE,
            &format!("{subtitles_path}/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT, "{}", delete.text());

    // DB 行先被删除，物理清理失败只记日志，不再产生“有行缺文件”的幽灵 404。
    let remaining = omni_storage::LibrarySubtitleRepo::new(app.state.library.pools())
        .get_subtitle(sub_id)
        .await
        .expect("subtitle row lookup");
    assert!(
        remaining.is_none(),
        "DB row must be deleted even when physical cleanup fails"
    );
    assert!(
        physical.is_dir(),
        "failed physical cleanup is best-effort and leaves the blocker"
    );
    let list = app
        .request(
            Method::GET,
            &subtitles_path,
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(list["managed"], json!([]));
    let second_delete = app
        .request(
            Method::DELETE,
            &format!("{subtitles_path}/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(second_delete.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_root_cleans_managed_artwork_and_subtitle_dirs() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let app = TestApp::new("root-delete-managed-cleanup").await;
    let (admin, _api_key) = app.bootstrap_admin("root-delete-managed-cleanup").await;

    let root_a_dir = TestDir::new("root-delete-a");
    write_file(&root_a_dir.path().join("First Movie (2020).mkv"), b"video");
    write_file(&root_a_dir.path().join("Second Movie (2021).mkv"), b"video");
    let root_b_dir = TestDir::new("root-delete-b");
    write_file(&root_b_dir.path().join("Other Movie (2022).mkv"), b"video");

    let root_a = create_library_root(&app, &admin, "Delete Me", "movies", root_a_dir.path()).await;
    let root_b = create_library_root(&app, &admin, "Keep Me", "movies", root_b_dir.path()).await;
    for root_id in [root_a, root_b] {
        let scan = app
            .request(
                Method::POST,
                &format!("/api/v1/library/roots/{root_id}/scan"),
                Auth::Bearer(&admin.access_token),
                None,
            )
            .await;
        assert_eq!(scan.status, StatusCode::OK, "{}", scan.text());
    }

    let items_a = app
        .state
        .library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_a]),
            ..LibraryItemFilter::default()
        })
        .await
        .expect("root a items");
    let items_b = app
        .state
        .library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_b]),
            ..LibraryItemFilter::default()
        })
        .await
        .expect("root b items");
    assert_eq!(items_a.len(), 2);
    assert_eq!(items_b.len(), 1);
    let item_a_ids: Vec<i64> = items_a.iter().map(|item| item.id).collect();
    let item_b = items_b[0].id;

    // 被删根的每个条目都有托管封面目录与托管字幕目录。
    for item_id in &item_a_ids {
        let artwork = app
            .state
            .managed_media_dir
            .join("artwork")
            .join(item_id.to_string());
        std::fs::create_dir_all(&artwork).expect("artwork dir creates");
        std::fs::write(artwork.join("poster.jpg"), b"poster").expect("poster writes");
        std::fs::write(artwork.join("fanart.jpg"), b"backdrop").expect("backdrop writes");

        let upload = app
            .request(
                Method::POST,
                &format!("/api/v1/library/items/{item_id}/subtitles"),
                Auth::Bearer(&admin.access_token),
                Some(&json!({
                    "file_name": "a.srt",
                    "content_base64": STANDARD.encode(b"1\n")
                })),
            )
            .await;
        assert_eq!(upload.status, StatusCode::CREATED, "{}", upload.text());
        let stored = upload.json()["stored_name"]
            .as_str()
            .expect("stored name")
            .to_owned();
        let subtitle_dir = app
            .state
            .managed_media_dir
            .join("subtitles")
            .join(item_id.to_string());
        assert!(subtitle_dir.join(stored).is_file());
    }

    // 保留根的条目同样有封面与字幕目录，删除其他根不得误删。
    let artwork_b = app
        .state
        .managed_media_dir
        .join("artwork")
        .join(item_b.to_string());
    std::fs::create_dir_all(&artwork_b).expect("b artwork creates");
    std::fs::write(artwork_b.join("poster.jpg"), b"poster").expect("b poster writes");
    let upload_b = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{item_b}/subtitles"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "file_name": "b.srt",
                "content_base64": STANDARD.encode(b"1\n")
            })),
        )
        .await;
    assert_eq!(upload_b.status, StatusCode::CREATED, "{}", upload_b.text());
    let stored_b = upload_b.json()["stored_name"]
        .as_str()
        .expect("stored name")
        .to_owned();
    let subtitle_b_dir = app
        .state
        .managed_media_dir
        .join("subtitles")
        .join(item_b.to_string());
    assert!(subtitle_b_dir.join(&stored_b).is_file());

    let delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/library/roots/{root_a}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT, "{}", delete.text());

    for item_id in &item_a_ids {
        let artwork = app
            .state
            .managed_media_dir
            .join("artwork")
            .join(item_id.to_string());
        let subtitles = app
            .state
            .managed_media_dir
            .join("subtitles")
            .join(item_id.to_string());
        assert!(
            !artwork.exists(),
            "artwork dir for deleted-root item {item_id} must be removed"
        );
        assert!(
            !subtitles.exists(),
            "subtitle dir for deleted-root item {item_id} must be removed"
        );
        assert!(
            app.state
                .library
                .get_item(*item_id)
                .await
                .expect("item lookup")
                .is_none(),
            "items of the deleted root must be gone"
        );
    }
    assert!(
        app.state
            .library
            .get_root(root_a)
            .await
            .expect("root lookup")
            .is_none()
    );
    // 其他根的托管目录与条目不受影响。
    assert!(artwork_b.join("poster.jpg").is_file());
    assert!(subtitle_b_dir.join(&stored_b).is_file());
    let kept = app
        .state
        .library
        .get_item(item_b)
        .await
        .expect("item b lookup")
        .expect("item b exists");
    assert_eq!(kept.root_id, root_b);
}
