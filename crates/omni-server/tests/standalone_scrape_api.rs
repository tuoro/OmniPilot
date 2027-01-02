//! 独立原地影视刮削 HTTP API 与 MCP 工具集成测试。

#![allow(missing_docs)]

mod common;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use common::{Auth, Session, TestApp};
use omni_storage::{LibraryItemFilter, LibraryItemType};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const JPEG_BYTES: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
    0x00, 0x01, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11,
    0x00, 0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0x12, 0x34, 0xFF, 0x00, 0x56,
    0xFF, 0xD9,
];
const PNG_BYTES: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60, 0x60, 0x60, 0x00,
    0x00, 0x00, 0x04, 0x00, 0x01, 0xF6, 0x17, 0x38, 0x55, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// 扫描互斥锁按 `root_id` 在进程内静态登记，而各测试的根 ID 都从 1 开始；
/// 串行化本文件内会触发根级扫描/重扫的用例，避免跨测试互相返回 409。
static SCAN_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-scrape-api-{}-{label}-{id}",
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

#[derive(Clone)]
struct Mock {
    base: String,
    poster_hits: Arc<AtomicUsize>,
    fanart_hits: Arc<AtomicUsize>,
    tmdb_hits: Arc<AtomicUsize>,
    detail_entered: Arc<AtomicUsize>,
    detail_gate: Option<Arc<tokio::sync::Semaphore>>,
    empty_detail: Arc<AtomicBool>,
}

async fn hold_detail_gate(mock: &Mock) {
    if let Some(gate) = &mock.detail_gate {
        mock.detail_entered.fetch_add(1, Ordering::SeqCst);
        if let Ok(permit) = gate.acquire().await {
            permit.forget();
        }
    }
}

fn movie_json(
    id: u64,
    title: &str,
    original_title: &str,
    date: &str,
    poster: Option<String>,
    backdrop: Option<String>,
) -> Value {
    json!({
        "id": id,
        "title": title,
        "original_title": original_title,
        "release_date": date,
        "overview": format!("{title} overview with <tags> & ampersands"),
        "poster_path": poster,
        "backdrop_path": backdrop,
        "vote_average": 8.4,
        "genres": [{"id": 18, "name": "Drama"}],
        "runtime": 139,
        "status": "Released"
    })
}

fn tv_json(id: u64, base: &str) -> Value {
    json!({
        "id": id,
        "name": "Breaking Bad",
        "original_name": "Breaking Bad Original",
        "first_air_date": "2008-01-20",
        "overview": "A chemistry teacher turns to crime",
        "poster_path": format!("{base}/poster.jpg"),
        "backdrop_path": format!("{base}/fanart.jpg"),
        "vote_average": 8.9,
        "genres": [{"id": 18, "name": "Drama"}, {"id": 80, "name": "Crime"}],
        "number_of_seasons": 5,
        "number_of_episodes": 62,
        "status": "Ended"
    })
}

async fn mock_search_movie(State(mock): State<Mock>) -> Json<Value> {
    mock.tmdb_hits.fetch_add(1, Ordering::SeqCst);
    let result = movie_json(
        550,
        "Fight Club",
        "Fight Club Original",
        "1999-10-15",
        Some(format!("{}/poster.jpg", mock.base)),
        Some(format!("{}/fanart.jpg", mock.base)),
    );
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [result]
    }))
}

async fn mock_search_tv(State(mock): State<Mock>) -> Json<Value> {
    mock.tmdb_hits.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [tv_json(1396, &mock.base)]
    }))
}

async fn mock_movie(State(mock): State<Mock>, AxumPath(id): AxumPath<String>) -> Response {
    mock.tmdb_hits.fetch_add(1, Ordering::SeqCst);
    hold_detail_gate(&mock).await;
    let poster = Some(format!("{}/poster.jpg", mock.base));
    let backdrop = Some(format!("{}/fanart.jpg", mock.base));
    if id == "550" && mock.empty_detail.load(Ordering::SeqCst) {
        return Json(json!({"id": 550, "overview": "no title"})).into_response();
    }
    let value = match id.as_str() {
        "550" => movie_json(
            550,
            "Fight Club",
            "Fight Club Original",
            "1999-10-15",
            poster,
            backdrop,
        ),
        "603" => movie_json(
            603,
            "The Matrix",
            "The Matrix Original",
            "1999-03-31",
            poster,
            backdrop,
        ),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(value).into_response()
}

async fn mock_tv(State(mock): State<Mock>, AxumPath(id): AxumPath<String>) -> Response {
    mock.tmdb_hits.fetch_add(1, Ordering::SeqCst);
    if id != "1396" {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(tv_json(1396, &mock.base)).into_response()
}

async fn mock_poster(State(mock): State<Mock>) -> Response {
    mock.poster_hits.fetch_add(1, Ordering::SeqCst);
    Bytes::from_static(JPEG_BYTES).into_response()
}

async fn mock_fanart(State(mock): State<Mock>) -> Response {
    mock.fanart_hits.fetch_add(1, Ordering::SeqCst);
    Bytes::from_static(PNG_BYTES).into_response()
}

async fn spawn_mock_with_addr() -> (SocketAddr, Mock) {
    spawn_mock_with_gate(false).await
}

async fn spawn_gated_mock_with_addr() -> (SocketAddr, Mock) {
    spawn_mock_with_gate(true).await
}

async fn spawn_mock_with_gate(gated: bool) -> (SocketAddr, Mock) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock listener binds");
    let addr = listener.local_addr().expect("mock addr");
    let mock = Mock {
        base: format!("http://{addr}"),
        poster_hits: Arc::new(AtomicUsize::new(0)),
        fanart_hits: Arc::new(AtomicUsize::new(0)),
        tmdb_hits: Arc::new(AtomicUsize::new(0)),
        detail_entered: Arc::new(AtomicUsize::new(0)),
        detail_gate: gated.then(|| Arc::new(tokio::sync::Semaphore::new(0))),
        empty_detail: Arc::new(AtomicBool::new(false)),
    };
    let router = Router::new()
        .route("/search/movie", get(mock_search_movie))
        .route("/search/tv", get(mock_search_tv))
        .route("/movie/{id}", get(mock_movie))
        .route("/tv/{id}", get(mock_tv))
        .route("/poster.jpg", get(mock_poster))
        .route("/fanart.jpg", get(mock_fanart))
        .with_state(mock.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (addr, mock)
}

async fn put_setting(app: &TestApp, session: &Session, key: &str, value: Value) {
    let response = app
        .request(
            Method::PUT,
            &format!("/api/v1/system/settings/{key}"),
            Auth::Bearer(&session.access_token),
            Some(&value),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::NO_CONTENT,
        "setting {key}: {}",
        response.text()
    );
}

async fn configure_tmdb(app: &TestApp, session: &Session, mock_addr: SocketAddr) {
    put_setting(app, session, "tmdb.api_key", json!("tmdb-test-key")).await;
    put_setting(
        app,
        session,
        "tmdb.base_url",
        json!(format!("http://{mock_addr}")),
    )
    .await;
    put_setting(app, session, "douban.enabled", json!(false)).await;
}

async fn create_library_root(
    app: &TestApp,
    session: &Session,
    name: &str,
    kind: &str,
    path: &Path,
) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(&session.access_token),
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

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent creates");
    }
    std::fs::write(path, bytes).expect("file writes");
}

async fn create_user(app: &TestApp, admin: &Session, name: &str, password: &str) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": name, "password": password})),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("user id")
}

async fn mcp_request(app: &TestApp, auth: Auth<'_>, body: Value) -> common::HttpResponse {
    app.request(Method::POST, "/api/v1/mcp", auth, Some(&body))
        .await
}

async fn mcp_initialize(app: &TestApp, raw_key: &str) {
    let initialized = mcp_request(
        app,
        Auth::Bearer(raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "scrape-test", "version": "1.0"}
            }
        }),
    )
    .await;
    assert_eq!(initialized.status, StatusCode::OK);
    assert!(initialized.json()["result"].is_object());
    let notification = mcp_request(
        app,
        Auth::Bearer(raw_key),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(notification.status, StatusCode::ACCEPTED);
}

async fn create_mcp_key(app: &TestApp, admin: &Session, scopes: Option<Vec<&str>>) -> String {
    let mut body = json!({"name": "scrape-key"});
    if let Some(scopes) = scopes {
        body["scopes"] = json!(scopes);
    }
    let response = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["raw_key"]
        .as_str()
        .expect("raw key")
        .to_owned()
}

#[tokio::test]
async fn scrape_path_auth_validation_and_movie_outputs() {
    let (mock_addr, mock) = spawn_mock_with_addr().await;
    let app = TestApp::new("scrape-api-path").await;
    app.state.scrape.set_allow_private_artwork_for_tests(true);
    let (admin, api_key) = app.bootstrap_admin("scrape-api-path").await;
    configure_tmdb(&app, &admin, mock_addr).await;

    let dir = TestDir::new("movie-root");
    let movie = dir.path().join("Fight Club (1999).mkv");
    write_file(&movie, b"video");
    let root_id = create_library_root(&app, &admin, "Movies", "movies", dir.path()).await;

    let _alice_id = create_user(&app, &admin, "alice", "ScrapeUser-Passw0rd!2026").await;
    let alice = app.login("alice", "ScrapeUser-Passw0rd!2026").await;
    let body = json!({"path": movie.to_string_lossy(), "storage_mode": "sidecar"});

    let anonymous = app
        .request(Method::POST, "/api/v1/scrape/path", Auth::None, Some(&body))
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

    let forbidden = app
        .request(
            Method::POST,
            "/api/v1/scrape/path",
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);

    let cookie = app
        .request(
            Method::POST,
            "/api/v1/scrape/path",
            Auth::Cookie(&admin.cookie),
            Some(&body),
        )
        .await;
    assert_eq!(cookie.status, StatusCode::UNAUTHORIZED);

    let api_key_preview = app
        .request(
            Method::POST,
            "/api/v1/scrape/path",
            Auth::ApiKey(&api_key),
            Some(&json!({"path": movie.to_string_lossy(), "dry_run": true, "storage_mode": "sidecar"})),
        )
        .await;
    assert_eq!(
        api_key_preview.status,
        StatusCode::OK,
        "{}",
        api_key_preview.text()
    );
    let preview = api_key_preview.json();
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["items"][0]["status"], "preview");
    assert!(!dir.path().join("Fight Club (1999).nfo").exists());
    assert!(!dir.path().join("poster.jpg").exists());

    let response = app
        .request(
            Method::POST,
            "/api/v1/scrape/path",
            Auth::Bearer(&admin.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let report = response.json();
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["root_id"], root_id);
    assert_eq!(report["target_path"], "Fight Club (1999).mkv");
    assert_eq!(report["total_scanned"], 1);
    assert_eq!(report["scraped"], 1);
    assert_eq!(report["skipped"], 0);
    assert_eq!(report["failed"], 0);
    assert_eq!(report["nfo_written_count"], 1);
    assert_eq!(report["artwork_written_count"], 2);
    assert_eq!(report["rescanned"], false);
    assert_eq!(report["truncated"], false);
    let item = &report["items"][0];
    assert_eq!(item["relative_path"], "Fight Club (1999).mkv");
    assert_eq!(item["status"], "scraped");
    assert_eq!(item["media_type"], "movie");
    assert_eq!(item["title"], "Fight Club");
    assert_eq!(item["year"], "1999");
    assert_eq!(item["tmdb_id"], 550);
    assert_eq!(item["nfo_written"], true);
    assert_eq!(item["tvshow_nfo_written"], false);
    assert_eq!(item["poster_written"], true);
    assert_eq!(item["fanart_written"], true);
    assert!(item["error"].is_null());
    let nfo = std::fs::read(dir.path().join("Fight Club (1999).nfo")).expect("nfo written");
    let parsed = omni_emby::parse_nfo_bytes(&nfo);
    assert_eq!(parsed.title.as_deref(), Some("Fight Club"));
    assert_eq!(parsed.tmdb_id.as_deref(), Some("550"));
    assert_eq!(
        std::fs::read(dir.path().join("poster.jpg")).expect("poster written"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(dir.path().join("fanart.jpg")).expect("fanart written"),
        PNG_BYTES
    );
    assert_eq!(mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.fanart_hits.load(Ordering::SeqCst), 1);

    let outside_dir = TestDir::new("outside");
    let outside = outside_dir.path().join("Outside (1999).mkv");
    write_file(&outside, b"outside");
    let outside_response = app
        .request(
            Method::POST,
            "/api/v1/scrape/path",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path": outside.to_string_lossy()})),
        )
        .await;
    assert_eq!(outside_response.status, StatusCode::FORBIDDEN);
    assert!(outside_response.text().contains("允许"));
    assert!(!outside_dir.path().join("Outside (1999).nfo").exists());

    let relative = app
        .request(
            Method::POST,
            "/api/v1/scrape/path",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path": "relative.mkv"})),
        )
        .await;
    assert_eq!(relative.status, StatusCode::UNPROCESSABLE_ENTITY);

    let bad_limit = app
        .request(
            Method::POST,
            "/api/v1/scrape/path",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path": movie.to_string_lossy(), "limit": 0})),
        )
        .await;
    assert_eq!(bad_limit.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(bad_limit.text().contains("limit"));
}

#[tokio::test]
async fn library_root_scrape_tv_rescans_emby_and_rejects_non_video_roots() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let (mock_addr, _mock) = spawn_mock_with_addr().await;
    let app = TestApp::new("scrape-api-tv").await;
    app.state.scrape.set_allow_private_artwork_for_tests(true);
    let (admin, _api_key) = app.bootstrap_admin("scrape-api-tv").await;
    configure_tmdb(&app, &admin, mock_addr).await;

    let dir = TestDir::new("tv-root");
    let show_dir = dir.path().join("Breaking Bad (2008)");
    let episode = show_dir.join("Season 01/Breaking Bad S01E01.mkv");
    write_file(&episode, &build_mkv_fixture());
    let root_id = create_library_root(&app, &admin, "TV Shows", "tvshows", dir.path()).await;

    let dry_run = app
        .request(
            Method::POST,
            &format!("/api/v1/library/roots/{root_id}/scrape"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"dry_run": true, "rescan_after": true, "storage_mode": "sidecar"})),
        )
        .await;
    assert_eq!(dry_run.status, StatusCode::OK, "{}", dry_run.text());
    let dry_report = dry_run.json();
    assert_eq!(dry_report["dry_run"], true);
    assert_eq!(dry_report["rescanned"], false);
    assert_eq!(dry_report["items"][0]["status"], "preview");
    assert!(!show_dir.join("tvshow.nfo").exists());
    assert!(!show_dir.join("poster.jpg").exists());
    let before = app
        .state
        .library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_id]),
            limit: Some(100),
            ..LibraryItemFilter::default()
        })
        .await
        .expect("list before");
    assert!(before.is_empty());

    // 显式 sidecar 模式验证 PR #24 原地写 NFO/图片能力（默认 managed 另见 managed 测试）。
    let scraped = app
        .request(
            Method::POST,
            &format!("/api/v1/library/roots/{root_id}/scrape"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"storage_mode": "sidecar"})),
        )
        .await;
    assert_eq!(scraped.status, StatusCode::OK, "{}", scraped.text());
    let report = scraped.json();
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["root_id"], root_id);
    assert_eq!(report["total_scanned"], 1);
    assert_eq!(report["scraped"], 1);
    assert_eq!(report["nfo_written_count"], 2);
    assert_eq!(report["artwork_written_count"], 2);
    assert_eq!(report["rescanned"], true);
    let item = &report["items"][0];
    assert_eq!(item["media_type"], "tv");
    assert_eq!(item["title"], "Breaking Bad");
    assert_eq!(item["year"], "2008");
    assert_eq!(item["tmdb_id"], 1396);
    assert_eq!(item["season"], 1);
    assert_eq!(item["episode"], 1);
    assert_eq!(item["nfo_written"], true);
    assert_eq!(item["tvshow_nfo_written"], true);
    assert_eq!(item["poster_written"], true);
    assert_eq!(item["fanart_written"], true);
    assert!(show_dir.join("tvshow.nfo").is_file());
    assert!(show_dir.join("poster.jpg").is_file());
    assert!(show_dir.join("fanart.jpg").is_file());
    assert!(show_dir.join("Season 01/Breaking Bad S01E01.nfo").is_file());

    let items = app
        .state
        .library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_id]),
            limit: Some(100),
            ..LibraryItemFilter::default()
        })
        .await
        .expect("list after");
    let series = items
        .iter()
        .find(|entry| entry.item_type == LibraryItemType::Series)
        .expect("series item after rescan");
    assert_eq!(series.title, "Breaking Bad");
    assert_eq!(
        series.overview.as_deref(),
        Some("A chemistry teacher turns to crime")
    );
    assert_eq!(series.year, Some(2008));
    assert_eq!(series.tmdb_id.as_deref(), Some("1396"));
    let poster = series.poster_path.as_deref().expect("local series poster");
    assert!(poster.ends_with("poster.jpg"));
    assert_eq!(
        Path::new(poster),
        std::fs::canonicalize(&show_dir)
            .expect("canonical show dir")
            .join("poster.jpg")
    );
    let backdrop = series
        .backdrop_path
        .as_deref()
        .expect("local series backdrop");
    assert!(backdrop.ends_with("fanart.jpg"));
    assert!(
        items
            .iter()
            .any(|entry| entry.item_type == LibraryItemType::Episode),
        "episode item after rescan"
    );

    let music_dir = TestDir::new("music-root");
    let music_id = create_library_root(&app, &admin, "Music", "music", music_dir.path()).await;
    let music = app
        .request(
            Method::POST,
            &format!("/api/v1/library/roots/{music_id}/scrape"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({})),
        )
        .await;
    assert_eq!(music.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(music.text().contains("音乐库请使用 /api/v1/music/* 接口"));

    let books_dir = TestDir::new("books-root");
    let books_id = create_library_root(&app, &admin, "Books", "audiobooks", books_dir.path()).await;
    let books = app
        .request(
            Method::POST,
            &format!("/api/v1/library/roots/{books_id}/scrape"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({})),
        )
        .await;
    assert_eq!(books.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(books.text().contains("音乐库请使用 /api/v1/music/* 接口"));

    let missing = app
        .request(
            Method::POST,
            "/api/v1/library/roots/99999/scrape",
            Auth::Bearer(&admin.access_token),
            Some(&json!({})),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn mcp_scrape_path_and_library_root_closed_loop() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let (mock_addr, _mock) = spawn_mock_with_addr().await;
    let app = TestApp::new("scrape-api-mcp").await;
    app.state.scrape.set_allow_private_artwork_for_tests(true);
    let (admin, _api_key) = app.bootstrap_admin("scrape-api-mcp").await;
    configure_tmdb(&app, &admin, mock_addr).await;

    let dir = TestDir::new("mcp-root");
    let movie = dir.path().join("Fight Club (1999).mkv");
    write_file(&movie, b"video");
    let second = dir.path().join("Fight Club 2 (2000).mkv");
    write_file(&second, b"video");
    let root_id = create_library_root(&app, &admin, "Movies", "movies", dir.path()).await;

    let raw_key = create_mcp_key(&app, &admin, Some(vec!["scrape:write"])).await;
    mcp_initialize(&app, &raw_key).await;

    let path_call = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "scrape_path",
                "arguments": {"path": movie.to_string_lossy(), "download_artwork": true, "storage_mode": "sidecar"}
            }
        }),
    )
    .await;
    assert_eq!(path_call.status, StatusCode::OK, "{}", path_call.text());
    let path_json = path_call.json();
    assert_eq!(path_json["result"]["isError"], false, "{path_json}");
    let path_text = path_json["result"]["content"][0]["text"]
        .as_str()
        .expect("scrape_path text");
    let path_report: Value = serde_json::from_str(path_text).expect("scrape_path report json");
    assert_eq!(path_report["root_id"], root_id);
    assert_eq!(path_report["target_path"], "Fight Club (1999).mkv");
    assert_ne!(path_report["target_path"], omni_core::REDACTED);
    let path_target = path_report["target_path"]
        .as_str()
        .expect("target_path is string");
    assert!(!path_target.contains(&*dir.path().to_string_lossy()));
    assert_eq!(path_report["items"][0]["status"], "scraped");
    assert_eq!(path_report["items"][0]["title"], "Fight Club");
    assert_eq!(path_report["items"][0]["nfo_written"], true);
    assert!(dir.path().join("Fight Club (1999).nfo").is_file());
    assert!(dir.path().join("poster.jpg").is_file());
    assert!(dir.path().join("fanart.jpg").is_file());

    let root_call = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "scrape_library_root",
                "arguments": {"root_id": root_id, "rescan_after": false, "storage_mode": "sidecar"}
            }
        }),
    )
    .await;
    assert_eq!(root_call.status, StatusCode::OK, "{}", root_call.text());
    let root_json = root_call.json();
    assert_eq!(root_json["result"]["isError"], false, "{root_json}");
    let root_text = root_json["result"]["content"][0]["text"]
        .as_str()
        .expect("scrape_library_root text");
    let root_report: Value =
        serde_json::from_str(root_text).expect("scrape_library_root report json");
    assert_eq!(root_report["root_id"], root_id);
    assert_eq!(root_report["target_path"], "Movies");
    assert_ne!(root_report["target_path"], omni_core::REDACTED);
    let root_target = root_report["target_path"]
        .as_str()
        .expect("root target_path is string");
    assert!(!root_target.contains(&*dir.path().to_string_lossy()));
    assert_eq!(root_report["total_scanned"], 2);
    assert_eq!(root_report["scraped"], 1);
    assert_eq!(root_report["skipped"], 1);
    assert_eq!(root_report["rescanned"], false);
    assert!(dir.path().join("Fight Club 2 (2000).nfo").is_file());

    let audit = app
        .request(
            Method::GET,
            "/api/v1/mcp/audit",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(audit.status, StatusCode::OK, "{}", audit.text());
    let audit_text = audit.text();
    assert!(audit_text.contains("scrape_path"));
    assert!(audit_text.contains("scrape_library_root"));

    let read_only_key = create_mcp_key(&app, &admin, None).await;
    mcp_initialize(&app, &read_only_key).await;
    let denied = mcp_request(
        &app,
        Auth::Bearer(&read_only_key),
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "scrape_path",
                "arguments": {"path": movie.to_string_lossy(), "storage_mode": "sidecar"}
            }
        }),
    )
    .await;
    assert_eq!(denied.status, StatusCode::OK);
    assert!(
        denied.json().get("error").is_some(),
        "scope-less key must be denied: {}",
        denied.text()
    );
}

// ---------------------------------------------------------------------------
// 最小可探测 MKV 夹具（复制自 Emby 扫描集成测试）
// ---------------------------------------------------------------------------

fn ebml_size(length: usize) -> Vec<u8> {
    if length < 0x7F {
        vec![0x80 | u8::try_from(length).unwrap_or(0)]
    } else {
        vec![
            0x40 | u8::try_from((length >> 8) & 0x3F).unwrap_or(0),
            u8::try_from(length & 0xFF).unwrap_or(0),
        ]
    }
}

fn ebml(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend(ebml_size(payload.len()));
    out.extend_from_slice(payload);
    out
}

fn ebml_uint(id: &[u8], value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(7);
    ebml(id, &bytes[start..])
}

fn ebml_float(id: &[u8], value: f64) -> Vec<u8> {
    ebml(id, &value.to_be_bytes())
}

fn ebml_text(id: &[u8], value: &str) -> Vec<u8> {
    ebml(id, value.as_bytes())
}

fn build_mkv_fixture() -> Vec<u8> {
    let mut info = Vec::new();
    info.extend(ebml_uint(&[0x2A, 0xD7, 0xB1], 1_000_000));
    info.extend(ebml_float(&[0x44, 0x89], 120_000.0));
    let info_element = ebml(&[0x15, 0x49, 0xA9, 0x66], &info);

    let mut video = Vec::new();
    video.extend(ebml_uint(&[0xD7], 1));
    video.extend(ebml_uint(&[0x83], 1));
    video.extend(ebml_text(&[0x86], "V_MPEG4/ISO/AVC"));
    let mut video_settings = Vec::new();
    video_settings.extend(ebml_uint(&[0xB0], 1920));
    video_settings.extend(ebml_uint(&[0xBA], 1080));
    video.extend(ebml(&[0xE0], &video_settings));
    let video_entry = ebml(&[0xAE], &video);

    let mut audio = Vec::new();
    audio.extend(ebml_uint(&[0xD7], 2));
    audio.extend(ebml_uint(&[0x83], 2));
    audio.extend(ebml_text(&[0x86], "A_AAC"));
    let mut audio_settings = Vec::new();
    audio_settings.extend(ebml_float(&[0xB5], 48_000.0));
    audio_settings.extend(ebml_uint(&[0x9F], 2));
    audio.extend(ebml(&[0xE1], &audio_settings));
    let audio_entry = ebml(&[0xAE], &audio);

    let mut tracks = Vec::new();
    tracks.extend(video_entry);
    tracks.extend(audio_entry);
    let tracks_element = ebml(&[0x16, 0x54, 0xAE, 0x6B], &tracks);

    let mut segment = Vec::new();
    segment.extend(info_element);
    segment.extend(tracks_element);

    let mut out = Vec::new();
    out.extend(ebml(&[0x1A, 0x45, 0xDF, 0xA3], &[]));
    out.extend([
        0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    ]);
    out.extend(segment);
    out.extend(ebml(&[0xEC], &[0u8; 64]));
    out
}

const ADMIN_EMBY_PW: &str = "AdminPass123!";

async fn emby_router_and_token(app: &TestApp) -> (Router, String) {
    let emby_state = omni_server::build_emby_state(&app.state);
    let router = omni_emby::build_emby_router(emby_state);
    let request = Request::builder()
        .method(Method::POST)
        .uri("/Users/AuthenticateByName")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"Username": "admin", "Pw": ADMIN_EMBY_PW}).to_string(),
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
    let token = value["AccessToken"]
        .as_str()
        .expect("access token")
        .to_owned();
    (router, token)
}

async fn emby_get(router: &Router, path: &str, token: &str) -> Response {
    let request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header("x-emby-token", token)
        .body(Body::empty())
        .expect("request builds");
    router
        .clone()
        .oneshot(request)
        .await
        .expect("emby response")
        .into_response()
}

#[tokio::test]
async fn managed_scrape_default_writes_db_and_artwork_without_touching_source() {
    let (mock_addr, mock) = spawn_mock_with_addr().await;
    let app = TestApp::new("managed-scrape-movie").await;
    app.state.scrape.set_allow_private_artwork_for_tests(true);
    let (admin, _api_key) = app.bootstrap_admin("managed-scrape-movie").await;
    configure_tmdb(&app, &admin, mock_addr).await;

    let dir = TestDir::new("managed-movie-root");
    let movie = dir.path().join("Fight Club (1999).mkv");
    write_file(&movie, b"video");
    let root_id = create_library_root(&app, &admin, "Movies", "movies", dir.path()).await;
    let before: Vec<String> = std::fs::read_dir(dir.path())
        .expect("source dir readable")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();

    // 不传 storage_mode：默认 managed，源目录零写入。
    let response = app
        .request(
            Method::POST,
            "/api/v1/scrape/path",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path": movie.to_string_lossy()})),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let report = response.json();
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["nfo_written_count"], 0);
    assert_eq!(report["artwork_written_count"], 2);
    let item_report = &report["items"][0];
    assert_eq!(item_report["status"], "scraped");
    assert_eq!(item_report["title"], "Fight Club");
    assert_eq!(item_report["tmdb_id"], 550);
    assert_eq!(item_report["nfo_written"], false);
    assert_eq!(item_report["tvshow_nfo_written"], false);
    assert_eq!(item_report["poster_written"], true);
    assert_eq!(item_report["fanart_written"], true);
    assert_eq!(item_report["metadata_written"], true);
    assert!(item_report["error"].is_null());

    let after: Vec<String> = std::fs::read_dir(dir.path())
        .expect("source dir readable")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        before, after,
        "managed mode must not create files in source dir"
    );
    assert!(!dir.path().join("Fight Club (1999).nfo").exists());
    assert!(!dir.path().join("poster.jpg").exists());
    assert!(!dir.path().join("fanart.jpg").exists());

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
    let item = &items[0];
    assert_eq!(item.title, "Fight Club");
    assert!(
        item.overview
            .as_deref()
            .is_some_and(|overview| overview.contains("overview with"))
    );
    assert_eq!(item.tmdb_id.as_deref(), Some("550"));
    assert!(item.metadata_locked);
    let managed_dir = &app.state.managed_media_dir;
    let expected_poster = managed_dir
        .join("artwork")
        .join(item.id.to_string())
        .join("poster.jpg");
    let expected_backdrop = managed_dir
        .join("artwork")
        .join(item.id.to_string())
        .join("fanart.jpg");
    assert_eq!(
        item.poster_path.as_deref(),
        Some(expected_poster.to_string_lossy().as_ref())
    );
    assert_eq!(
        item.backdrop_path.as_deref(),
        Some(expected_backdrop.to_string_lossy().as_ref())
    );
    assert_eq!(
        std::fs::read(&expected_poster).expect("managed poster"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(&expected_backdrop).expect("managed fanart"),
        PNG_BYTES
    );
    assert_eq!(mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.fanart_hits.load(Ordering::SeqCst), 1);

    // Emby 封面端点从托管目录返回 200（fd-relative containment）。
    let (router, token) = emby_router_and_token(&app).await;
    let cover = emby_get(
        &router,
        &format!("/Items/{}/Images/Primary", item.id),
        &token,
    )
    .await;
    assert_eq!(cover.status(), StatusCode::OK);
    assert_eq!(
        cover
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("image/jpeg")
    );
    let cover_bytes = axum::body::to_bytes(cover.into_body(), usize::MAX)
        .await
        .expect("cover body");
    assert_eq!(cover_bytes.as_ref(), JPEG_BYTES);
    let backdrop = emby_get(
        &router,
        &format!("/Items/{}/Images/Backdrop", item.id),
        &token,
    )
    .await;
    assert_eq!(backdrop.status(), StatusCode::OK);
    let backdrop_bytes = axum::body::to_bytes(backdrop.into_body(), usize::MAX)
        .await
        .expect("backdrop body");
    assert_eq!(backdrop_bytes.as_ref(), PNG_BYTES);
}

#[tokio::test]
async fn identify_library_item_binds_wild_file_locks_and_survives_rescan() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let (mock_addr, _mock) = spawn_mock_with_addr().await;
    let app = TestApp::new("identify-item").await;
    app.state.scrape.set_allow_private_artwork_for_tests(true);
    let (admin, _api_key) = app.bootstrap_admin("identify-item").await;
    configure_tmdb(&app, &admin, mock_addr).await;
    create_user(&app, &admin, "alice", "Passw0rd!123").await;
    let alice = app.login("alice", "Passw0rd!123").await;

    let dir = TestDir::new("identify-mixed-root");
    let wild = dir.path().join("01.mkv");
    write_file(&wild, b"video");
    let root_id = create_library_root(&app, &admin, "Mixed", "mixed", dir.path()).await;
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
    let leaf = items
        .iter()
        .find(|item| {
            matches!(
                item.item_type,
                LibraryItemType::Movie | LibraryItemType::Episode
            )
        })
        .expect("video leaf item");
    let item_id = leaf.id;

    let identify_path = format!("/api/v1/library/items/{item_id}/identify");
    let body = json!({
        "media_type": "tv",
        "tmdb_id": 1396,
        "season_number": 1,
        "episode_number": 1,
        "download_artwork": true
    });
    let anonymous = app
        .request(Method::PATCH, &identify_path, Auth::None, Some(&body))
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let forbidden = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    let cookie = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Cookie(&admin.cookie),
            Some(&body),
        )
        .await;
    assert_eq!(cookie.status, StatusCode::UNAUTHORIZED);
    let bad_tmdb = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"media_type": "movie", "tmdb_id": 0})),
        )
        .await;
    assert_eq!(bad_tmdb.status, StatusCode::UNPROCESSABLE_ENTITY);
    let unknown_field = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"media_type": "movie", "tmdb_id": 550, "bogus": true})),
        )
        .await;
    assert_eq!(unknown_field.status, StatusCode::UNPROCESSABLE_ENTITY);

    let identified = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(identified.status, StatusCode::OK, "{}", identified.text());
    let identified_text = identified.text();
    assert!(
        !identified_text.contains(app.state.managed_media_dir.to_string_lossy().as_ref()),
        "identify response must not leak the managed media dir: {identified_text}"
    );
    let identified_json = identified.json();
    assert_eq!(identified_json["id"], item_id);
    assert_eq!(identified_json["item_type"], "Episode");
    assert_eq!(identified_json["tmdb_id"], "1396");
    assert_eq!(identified_json["metadata_locked"], true);
    assert_eq!(identified_json["season_number"], 1);
    assert_eq!(identified_json["episode_number"], 1);
    assert_eq!(identified_json["title"], "Breaking Bad");
    assert_eq!(
        identified_json["overview"],
        "A chemistry teacher turns to crime"
    );
    let parent_id = identified_json["parent_id"].as_i64().expect("parent id");
    assert!(
        identified_json.get("poster_path").is_none(),
        "identify response must not expose host poster path: {identified_json}"
    );
    assert!(
        identified_json.get("backdrop_path").is_none(),
        "identify response must not expose host backdrop path: {identified_json}"
    );
    assert_eq!(identified_json["has_poster"], true);
    assert_eq!(identified_json["has_backdrop"], true);
    let artwork_dir = app
        .state
        .managed_media_dir
        .join("artwork")
        .join(item_id.to_string());
    assert!(
        artwork_dir.join("poster.jpg").is_file(),
        "managed poster must exist on disk"
    );
    assert!(
        artwork_dir.join("fanart.jpg").is_file(),
        "managed backdrop must exist on disk"
    );

    let episode = app
        .state
        .library
        .get_item(item_id)
        .await
        .expect("get")
        .expect("exists");
    assert!(episode.metadata_locked);
    assert_eq!(episode.parent_id, Some(parent_id));
    let season = app
        .state
        .library
        .get_item(parent_id)
        .await
        .expect("get season")
        .expect("season exists");
    assert_eq!(season.path, "virtual://season/tmdb/1396/1");
    assert_eq!(season.item_type, LibraryItemType::Season);
    let series = app
        .state
        .library
        .get_item(season.parent_id.expect("series id"))
        .await
        .expect("get series")
        .expect("series exists");
    assert_eq!(series.path, "virtual://series/tmdb/1396");
    assert_eq!(series.tmdb_id.as_deref(), Some("1396"));

    // 重扫：手动绑定与锁定元数据不被覆盖，源目录保持零污染。
    let rescan = app
        .request(
            Method::POST,
            &format!("/api/v1/library/roots/{root_id}/scan"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(rescan.status, StatusCode::OK, "{}", rescan.text());
    let after = app
        .state
        .library
        .get_item(item_id)
        .await
        .expect("get")
        .expect("exists");
    assert!(after.metadata_locked);
    assert_eq!(after.title, "Breaking Bad");
    assert_eq!(after.tmdb_id.as_deref(), Some("1396"));
    assert_eq!(after.item_type, LibraryItemType::Episode);
    assert_eq!(after.parent_id, Some(parent_id));
    assert_eq!(after.poster_path, episode.poster_path);
    let entries: Vec<String> = std::fs::read_dir(dir.path())
        .expect("source dir readable")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(entries, vec!["01.mkv".to_owned()]);
}

#[tokio::test]
async fn identify_tv_requires_or_inherits_season_and_episode_numbers() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let (mock_addr, _mock) = spawn_mock_with_addr().await;
    let app = TestApp::new("identify-tv-numbering").await;
    app.state.scrape.set_allow_private_artwork_for_tests(true);
    let (admin, _api_key) = app.bootstrap_admin("identify-tv-numbering").await;
    configure_tmdb(&app, &admin, mock_addr).await;

    let dir = TestDir::new("identify-tv-numbering-root");
    write_file(&dir.path().join("Movie (2020).mkv"), b"video");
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
    assert_eq!(items[0].season_number, None);
    assert_eq!(items[0].episode_number, None);

    let identify_path = format!("/api/v1/library/items/{item_id}/identify");

    // 条目没有季/集号，TV 识别又未提供 → 422，绝不静默生成 S00E00。
    let missing = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "media_type": "tv",
                "tmdb_id": 1396,
                "download_artwork": false
            })),
        )
        .await;
    assert_eq!(
        missing.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        missing.text()
    );
    let missing_json = missing.json();
    assert_eq!(missing_json["code"], "validation_error");
    assert!(
        missing_json["details"]
            .to_string()
            .contains("season_number"),
        "unexpected validation details: {missing_json}"
    );
    let unchanged = app
        .state
        .library
        .get_item(item_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(unchanged.item_type, LibraryItemType::Movie);
    assert_eq!(unchanged.season_number, None);
    assert_eq!(unchanged.episode_number, None);
    assert_eq!(unchanged.tmdb_id, None);
    assert!(!unchanged.metadata_locked);

    // 只缺集号同样拒绝。
    let missing_episode = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "media_type": "tv",
                "tmdb_id": 1396,
                "season_number": 2,
                "download_artwork": false
            })),
        )
        .await;
    assert_eq!(
        missing_episode.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        missing_episode.text()
    );
    assert!(
        missing_episode.json()["details"]
            .to_string()
            .contains("episode_number")
    );

    // 明确提供季/集号 → 正常识别为 Episode。
    let identified = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "media_type": "tv",
                "tmdb_id": 1396,
                "season_number": 2,
                "episode_number": 5,
                "download_artwork": false
            })),
        )
        .await;
    assert_eq!(identified.status, StatusCode::OK, "{}", identified.text());
    let identified_json = identified.json();
    assert_eq!(identified_json["item_type"], "Episode");
    assert_eq!(identified_json["season_number"], 2);
    assert_eq!(identified_json["episode_number"], 5);
    assert_eq!(identified_json["has_poster"], false);
    assert_eq!(identified_json["has_backdrop"], false);

    // 再次识别省略季/集号 → 沿用条目已有 2/5。
    let inherited = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "media_type": "tv",
                "tmdb_id": 1396,
                "download_artwork": false
            })),
        )
        .await;
    assert_eq!(inherited.status, StatusCode::OK, "{}", inherited.text());
    let inherited_json = inherited.json();
    assert_eq!(inherited_json["item_type"], "Episode");
    assert_eq!(inherited_json["season_number"], 2);
    assert_eq!(inherited_json["episode_number"], 5);

    // 回填/校验对所有现有条目类型统一生效（不限于 Movie / Episode）。
    let season_id = inherited_json["parent_id"].as_i64().expect("season id");
    let season = app
        .state
        .library
        .get_item(season_id)
        .await
        .expect("get season")
        .expect("season exists");
    assert_eq!(season.item_type, LibraryItemType::Season);
    assert_eq!(season.season_number, Some(2));
    assert_eq!(season.episode_number, None);
    let series_id = season.parent_id.expect("series id");
    let series = app
        .state
        .library
        .get_item(series_id)
        .await
        .expect("get series")
        .expect("series exists");
    assert_eq!(series.item_type, LibraryItemType::Series);
    assert_eq!(series.season_number, None);
    assert_eq!(series.episode_number, None);

    // Series 无季/集号 → 422 season_number（而非引擎的“仅视频条目”）。
    let series_missing = app
        .request(
            Method::PATCH,
            &format!("/api/v1/library/items/{series_id}/identify"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "media_type": "tv",
                "tmdb_id": 1396,
                "download_artwork": false
            })),
        )
        .await;
    assert_eq!(
        series_missing.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        series_missing.text()
    );
    assert!(
        series_missing.json()["details"]
            .to_string()
            .contains("season_number"),
        "series must fail the season_number check first: {}",
        series_missing.text()
    );

    // Season 已有季号 2、缺集号 → 沿用季号后仍因缺集号 422 episode_number。
    let season_missing_episode = app
        .request(
            Method::PATCH,
            &format!("/api/v1/library/items/{season_id}/identify"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "media_type": "tv",
                "tmdb_id": 1396,
                "download_artwork": false
            })),
        )
        .await;
    assert_eq!(
        season_missing_episode.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        season_missing_episode.text()
    );
    assert!(
        season_missing_episode.json()["details"]
            .to_string()
            .contains("episode_number"),
        "season must inherit its season_number and fail on episode_number: {}",
        season_missing_episode.text()
    );

    // Season 只补集号即可通过 API 季/集校验（季号沿用 2），随后由引擎以“非视频条目”拒绝。
    let season_episode_only = app
        .request(
            Method::PATCH,
            &format!("/api/v1/library/items/{season_id}/identify"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "media_type": "tv",
                "tmdb_id": 1396,
                "episode_number": 7,
                "download_artwork": false
            })),
        )
        .await;
    assert_eq!(
        season_episode_only.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        season_episode_only.text()
    );
    assert!(
        season_episode_only.json()["message"]
            .as_str()
            .unwrap_or_default()
            .contains("仅视频条目"),
        "expected engine non-video rejection, got {}",
        season_episode_only.text()
    );

    // 只提供季号 → 集号沿用已有 5。
    let season_only = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "media_type": "tv",
                "tmdb_id": 1396,
                "season_number": 3,
                "download_artwork": false
            })),
        )
        .await;
    assert_eq!(season_only.status, StatusCode::OK, "{}", season_only.text());
    let season_only_json = season_only.json();
    assert_eq!(season_only_json["season_number"], 3);
    assert_eq!(season_only_json["episode_number"], 5);
    let episode = app
        .state
        .library
        .get_item(item_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(episode.item_type, LibraryItemType::Episode);
    assert_eq!(episode.season_number, Some(3));
    assert_eq!(episode.episode_number, Some(5));

    // Movie 不受影响：无需季/集号，响应不包含宿主机路径且 has_* 正确。
    let movie = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "media_type": "movie",
                "tmdb_id": 550,
                "download_artwork": false
            })),
        )
        .await;
    assert_eq!(movie.status, StatusCode::OK, "{}", movie.text());
    let movie_json = movie.json();
    assert_eq!(movie_json["item_type"], "Movie");
    assert_eq!(movie_json["season_number"], Value::Null);
    assert_eq!(movie_json["episode_number"], Value::Null);
    assert_eq!(movie_json["has_poster"], false);
    assert_eq!(movie_json["has_backdrop"], false);
    assert!(movie_json.get("poster_path").is_none());
    assert!(movie_json.get("backdrop_path").is_none());
}

#[tokio::test]
async fn mcp_scrape_defaults_to_managed_and_identify_library_item_binds_tmdb() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let (mock_addr, _mock) = spawn_mock_with_addr().await;
    let app = TestApp::new("mcp-identify").await;
    app.state.scrape.set_allow_private_artwork_for_tests(true);
    let (admin, _api_key) = app.bootstrap_admin("mcp-identify").await;
    configure_tmdb(&app, &admin, mock_addr).await;

    let dir = TestDir::new("mcp-identify-root");
    let wild = dir.path().join("01.mkv");
    write_file(&wild, b"video");
    let root_id = create_library_root(&app, &admin, "Mixed", "mixed", dir.path()).await;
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
    let leaf = items
        .iter()
        .find(|item| {
            matches!(
                item.item_type,
                LibraryItemType::Movie | LibraryItemType::Episode
            )
        })
        .expect("video leaf item");
    let item_id = leaf.id;

    let raw_key = create_mcp_key(&app, &admin, Some(vec!["scrape:write"])).await;
    mcp_initialize(&app, &raw_key).await;
    let call = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 30,
            "method": "tools/call",
            "params": {
                "name": "scrape_path",
                "arguments": {"path": wild.to_string_lossy()}
            }
        }),
    )
    .await;
    let call_json = call.json();
    assert_eq!(call_json["result"]["isError"], false, "{call_json}");
    let report_text = call_json["result"]["content"][0]["text"]
        .as_str()
        .expect("scrape_path text");
    let report: Value = serde_json::from_str(report_text).expect("report json");
    assert_eq!(report["items"][0]["metadata_written"], true);
    assert_eq!(report["items"][0]["nfo_written"], false);
    assert_eq!(report["nfo_written_count"], 0);
    assert!(!dir.path().join("01.nfo").exists());
    assert!(!dir.path().join("poster.jpg").exists());

    let identify = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 31,
            "method": "tools/call",
            "params": {
                "name": "identify_library_item",
                "arguments": {
                    "item_id": item_id,
                    "media_type": "tv",
                    "tmdb_id": 1396,
                    "season_number": 1,
                    "episode_number": 1
                }
            }
        }),
    )
    .await;
    let identify_json = identify.json();
    assert_eq!(identify_json["result"]["isError"], false, "{identify_json}");
    let identify_text = identify_json["result"]["content"][0]["text"]
        .as_str()
        .expect("identify text");
    let identified: Value = serde_json::from_str(identify_text).expect("identify json");
    assert_eq!(identified["id"], item_id);
    assert_eq!(identified["metadata_locked"], true);
    assert_eq!(identified["tmdb_id"], "1396");
    assert_eq!(identified["item_type"], "Episode");
    assert_eq!(identified["season_number"], 1);
    assert_eq!(identified["episode_number"], 1);
    let stored = app
        .state
        .library
        .get_item(item_id)
        .await
        .expect("get")
        .expect("exists");
    assert!(stored.metadata_locked);
    assert_eq!(stored.tmdb_id.as_deref(), Some("1396"));
    assert!(stored.parent_id.is_some());

    // 无 scrape:write scope 的 Key 被拒绝。
    let read_only_key = create_mcp_key(&app, &admin, Some(vec!["media:read"])).await;
    mcp_initialize(&app, &read_only_key).await;
    let denied = mcp_request(
        &app,
        Auth::Bearer(&read_only_key),
        json!({
            "jsonrpc": "2.0",
            "id": 32,
            "method": "tools/call",
            "params": {
                "name": "identify_library_item",
                "arguments": {"item_id": item_id, "media_type": "movie", "tmdb_id": 550}
            }
        }),
    )
    .await;
    assert_eq!(denied.status, StatusCode::OK);
    assert!(
        denied.json().get("error").is_some(),
        "scope-less key must be denied: {}",
        denied.text()
    );
}

#[tokio::test]
async fn http_scrape_saturation_returns_429() {
    let (mock_addr, mock) = spawn_gated_mock_with_addr().await;
    let app = Arc::new(TestApp::new("scrape-api-busy-http").await);
    app.state.scrape.set_allow_private_artwork_for_tests(true);
    let (admin, _api_key) = app.bootstrap_admin("scrape-api-busy-http").await;
    configure_tmdb(&app, &admin, mock_addr).await;

    let dir = TestDir::new("busy-http-root");
    let mut files = Vec::new();
    for index in 0..3 {
        let file = dir.path().join(format!("Movie {index} (1999).mkv"));
        write_file(&file, b"video");
        files.push(file);
    }
    let _root_id = create_library_root(&app, &admin, "Movies", "movies", dir.path()).await;
    let admin_token = admin.access_token.clone();
    let body = |file: &Path, tmdb_id: i64| {
        json!({
            "path": file.to_string_lossy(),
            "tmdb_id": tmdb_id,
            "media_type": "movie",
            "download_artwork": false,
            "storage_mode": "sidecar"
        })
    };

    let first = {
        let app = Arc::clone(&app);
        let token = admin_token.clone();
        let body = body(&files[0], 550);
        tokio::spawn(async move {
            app.request(
                Method::POST,
                "/api/v1/scrape/path",
                Auth::Bearer(&token),
                Some(&body),
            )
            .await
        })
    };
    let second = {
        let app = Arc::clone(&app);
        let token = admin_token.clone();
        let body = body(&files[1], 603);
        tokio::spawn(async move {
            app.request(
                Method::POST,
                "/api/v1/scrape/path",
                Auth::Bearer(&token),
                Some(&body),
            )
            .await
        })
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        while mock.detail_entered.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("two HTTP tasks enter TMDB detail");

    let busy = app
        .request(
            Method::POST,
            "/api/v1/scrape/path",
            Auth::Bearer(&admin_token),
            Some(&body(&files[2], 550)),
        )
        .await;
    assert_eq!(
        busy.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        busy.text()
    );

    mock.detail_gate
        .as_ref()
        .expect("gated mock has a gate")
        .add_permits(2);
    let first = first.await.expect("first joins");
    let second = second.await.expect("second joins");
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn mcp_scrape_concurrency_is_capped_at_two_tasks() {
    let (mock_addr, mock) = spawn_gated_mock_with_addr().await;
    let app = Arc::new(TestApp::new("scrape-api-busy-mcp").await);
    app.state.scrape.set_allow_private_artwork_for_tests(true);
    let (admin, _api_key) = app.bootstrap_admin("scrape-api-busy-mcp").await;
    configure_tmdb(&app, &admin, mock_addr).await;

    let dir = TestDir::new("busy-mcp-root");
    let mut files = Vec::new();
    for index in 0..3 {
        let file = dir.path().join(format!("Movie {index} (1999).mkv"));
        write_file(&file, b"video");
        files.push(file);
    }
    let _root_id = create_library_root(&app, &admin, "Movies", "movies", dir.path()).await;
    let raw_key = create_mcp_key(&app, &admin, Some(vec!["scrape:write"])).await;
    mcp_initialize(&app, &raw_key).await;
    let call = |file: &Path, id: u64, tmdb_id: i64| {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": "scrape_path",
                "arguments": {
                    "path": file.to_string_lossy(),
                    "tmdb_id": tmdb_id,
                    "media_type": "movie",
                    "download_artwork": false,
                    "storage_mode": "sidecar"
                }
            }
        })
    };

    let first = {
        let app = Arc::clone(&app);
        let key = raw_key.clone();
        let body = call(&files[0], 21, 550);
        tokio::spawn(async move { mcp_request(&app, Auth::Bearer(&key), body).await })
    };
    let second = {
        let app = Arc::clone(&app);
        let key = raw_key.clone();
        let body = call(&files[1], 22, 603);
        tokio::spawn(async move { mcp_request(&app, Auth::Bearer(&key), body).await })
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        while mock.detail_entered.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("two MCP tasks enter TMDB detail");

    let busy = mcp_request(&app, Auth::Bearer(&raw_key), call(&files[2], 23, 550)).await;
    assert_eq!(busy.status, StatusCode::OK, "{}", busy.text());
    let busy_json = busy.json();
    assert_eq!(
        busy_json["result"]["isError"], true,
        "third MCP call must be rejected: {busy_json}"
    );
    let busy_message = busy_json["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        busy_message.contains("并发"),
        "unclear busy message: {busy_message}"
    );
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 2);

    mock.detail_gate
        .as_ref()
        .expect("gated mock has a gate")
        .add_permits(2);
    let first = first.await.expect("first joins").json();
    let second = second.await.expect("second joins").json();
    assert_eq!(first["result"]["isError"], false, "{first}");
    assert_eq!(second["result"]["isError"], false, "{second}");
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn identify_item_refetches_empty_detail_after_manual_reidentify() {
    let _scan_guard = SCAN_TEST_LOCK.lock().await;
    let (mock_addr, mock) = spawn_mock_with_addr().await;
    mock.empty_detail.store(true, Ordering::SeqCst);
    let app = TestApp::new("identify-empty-detail").await;
    let (admin, _api_key) = app.bootstrap_admin("identify-empty-detail").await;
    configure_tmdb(&app, &admin, mock_addr).await;

    let dir = TestDir::new("identify-empty-detail-root");
    write_file(&dir.path().join("01.mkv"), b"video");
    let root_id = create_library_root(&app, &admin, "Movies", "mixed", dir.path()).await;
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
    let leaf = items
        .iter()
        .find(|item| {
            matches!(
                item.item_type,
                LibraryItemType::Movie | LibraryItemType::Episode
            )
        })
        .expect("video leaf item");
    let identify_path = format!("/api/v1/library/items/{}/identify", leaf.id);
    let body = json!({
        "media_type": "movie",
        "tmdb_id": 550,
        "download_artwork": false,
        "lock": true
    });

    let first = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert_eq!(first.json()["title"], "01");
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);

    mock.empty_detail.store(false, Ordering::SeqCst);
    let second = app
        .request(
            Method::PATCH,
            &identify_path,
            Auth::Bearer(&admin.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    assert_eq!(second.json()["title"], "Fight Club");
    assert_eq!(
        mock.tmdb_hits.load(Ordering::SeqCst),
        2,
        "manual reidentify must clear empty L1 and refetch detail"
    );
}
